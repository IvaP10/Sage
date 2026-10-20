@preconcurrency import ApplicationServices
import Foundation

enum AccessibilityDictationError: LocalizedError {
    case accessibilityPermissionRequired
    case noFocusedControl
    case unsupportedControl
    case secureControl
    case focusChanged
    case textChanged
    case transcriptionTooLong
    case insertionFailed

    var errorDescription: String? {
        switch self {
        case .accessibilityPermissionRequired:
            "Allow Sage under System Settings → Privacy & Security → Accessibility, then start dictation again."
        case .noFocusedControl:
            "Sage could not find a focused text field. Click an editable field and try again."
        case .unsupportedControl:
            "This field does not expose safe text insertion through macOS Accessibility."
        case .secureControl:
            "Sage will not dictate into password or secure text fields."
        case .focusChanged:
            "The focused app or field changed while Sage was listening. Nothing was inserted."
        case .textChanged:
            "The field changed while Sage was listening. Nothing was inserted."
        case .transcriptionTooLong:
            "This dictation is too long to insert safely. Nothing was inserted."
        case .insertionFailed:
            "Sage could not verify that the dictated text was inserted."
        }
    }
}

struct AccessibilityDictationInsertion {
    let characterCount: Int
    let cursorRestored: Bool
}

@MainActor
struct AccessibilityDictationTarget {
    let roleLabel: String

    private let processID: pid_t
    private let element: AXUIElement
    private let originalValue: String
    private let selection: CFRange

    static var isAccessibilityTrusted: Bool {
        AccessibilityPermissionRequest().currentStatus { AXIsProcessTrusted() }
    }

    static var accessibilityWasRequested: Bool {
        AccessibilityPermissionRequest().wasRequested
    }

    /// Only explicit setup or first feature use calls this. Subsequent attempts
    /// check the OS grant without repeating its permission prompt.
    static func requestAccessibilityAccess() -> Bool {
        AccessibilityPermissionRequest().request(isTrusted: { AXIsProcessTrusted() }) {
            AXIsProcessTrustedWithOptions([
                kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true,
            ] as CFDictionary)
        }
    }

    nonisolated static func canDictateInto(role: String, subrole: String?) -> Bool {
        guard subrole != (kAXSecureTextFieldSubrole as String) else { return false }
        return [kAXTextFieldRole as String, kAXTextAreaRole as String].contains(role)
    }

    func matches(_ field: DictationFieldAnchor) -> Bool {
        field.matches(processID: processID, element: element)
    }

    static func captureFocusedTextField(
        expectedField: DictationFieldAnchor? = nil
    ) throws -> AccessibilityDictationTarget {
        guard requestAccessibilityAccess() else {
            throw AccessibilityDictationError.accessibilityPermissionRequired
        }

        let system = AXUIElementCreateSystemWide()
        _ = AXUIElementSetMessagingTimeout(system, 1.0)
        let (element, processID) = try focusedElement(in: system)
        if let expectedField {
            guard expectedField.permitsCapture(processID: processID, element: element) else {
                throw AccessibilityDictationError.focusChanged
            }
        }
        _ = AXUIElementSetMessagingTimeout(element, 1.0)
        let role = stringAttribute(kAXRoleAttribute as CFString, from: element)
        let subrole = stringAttribute(kAXSubroleAttribute as CFString, from: element)
        guard subrole != (kAXSecureTextFieldSubrole as String) else {
            throw AccessibilityDictationError.secureControl
        }
        guard let role, canDictateInto(role: role, subrole: subrole) else {
            throw AccessibilityDictationError.unsupportedControl
        }

        if let enabled = attribute(kAXEnabledAttribute as CFString, from: element) as? Bool, !enabled {
            throw AccessibilityDictationError.unsupportedControl
        }
        guard let value = stringAttribute(kAXValueAttribute as CFString, from: element) else {
            throw AccessibilityDictationError.unsupportedControl
        }
        guard value.utf8.count <= 1_048_576 else {
            throw AccessibilityDictationError.unsupportedControl
        }
        guard isSettable(kAXValueAttribute as CFString, on: element),
              isSettable(kAXSelectedTextRangeAttribute as CFString, on: element) else {
            throw AccessibilityDictationError.unsupportedControl
        }

        let selection = try selectedRange(from: element)
        let valueLength = (value as NSString).length
        guard selection.location >= 0,
              selection.length >= 0,
              selection.location <= valueLength,
              selection.length <= valueLength - selection.location else {
            throw AccessibilityDictationError.unsupportedControl
        }

        return AccessibilityDictationTarget(
            roleLabel: role == (kAXTextAreaRole as String) ? "text area" : "text field",
            processID: processID,
            element: element,
            originalValue: value,
            selection: selection
        )
    }

    func insert(_ text: String) throws -> AccessibilityDictationInsertion {
        let insertion = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !insertion.isEmpty else {
            return AccessibilityDictationInsertion(characterCount: 0, cursorRestored: true)
        }
        guard insertion.utf8.count <= 4_096 else {
            throw AccessibilityDictationError.transcriptionTooLong
        }

        let system = AXUIElementCreateSystemWide()
        _ = AXUIElementSetMessagingTimeout(system, 1.0)
        let (currentElement, currentProcessID) = try Self.focusedElement(in: system)
        guard currentProcessID == processID, CFEqual(element, currentElement) else {
            throw AccessibilityDictationError.focusChanged
        }

        guard let currentValue = Self.stringAttribute(kAXValueAttribute as CFString, from: element),
              currentValue == originalValue else {
            throw AccessibilityDictationError.textChanged
        }
        let currentSelection = try Self.selectedRange(from: element)
        guard currentSelection.location == selection.location,
              currentSelection.length == selection.length else {
            throw AccessibilityDictationError.focusChanged
        }

        let range = NSRange(location: selection.location, length: selection.length)
        let updatedValue = (originalValue as NSString).replacingCharacters(in: range, with: insertion)
        guard AXUIElementSetAttributeValue(
            element,
            kAXValueAttribute as CFString,
            updatedValue as CFString
        ) == .success else {
            throw AccessibilityDictationError.insertionFailed
        }
        guard Self.stringAttribute(kAXValueAttribute as CFString, from: element) == updatedValue else {
            throw AccessibilityDictationError.insertionFailed
        }

        var caret = CFRange(
            location: selection.location + (insertion as NSString).length,
            length: 0
        )
        guard let caretValue = AXValueCreate(.cfRange, &caret) else {
            return AccessibilityDictationInsertion(
                characterCount: insertion.count,
                cursorRestored: false
            )
        }
        let cursorRestored = AXUIElementSetAttributeValue(
            element,
            kAXSelectedTextRangeAttribute as CFString,
            caretValue
        ) == .success
        return AccessibilityDictationInsertion(
            characterCount: insertion.count,
            cursorRestored: cursorRestored
        )
    }

    private static func focusedElement(in system: AXUIElement) throws -> (AXUIElement, pid_t) {
        guard let rawElement = attribute(kAXFocusedUIElementAttribute as CFString, from: system),
              CFGetTypeID(rawElement) == AXUIElementGetTypeID() else {
            throw AccessibilityDictationError.noFocusedControl
        }
        let element = unsafeBitCast(rawElement, to: AXUIElement.self)
        _ = AXUIElementSetMessagingTimeout(element, 1.0)
        var processID: pid_t = 0
        guard AXUIElementGetPid(element, &processID) == .success else {
            throw AccessibilityDictationError.noFocusedControl
        }
        return (element, processID)
    }

    private static func attribute(_ name: CFString, from element: AXUIElement) -> CFTypeRef? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, name, &value) == .success else { return nil }
        return value
    }

    private static func stringAttribute(_ name: CFString, from element: AXUIElement) -> String? {
        attribute(name, from: element) as? String
    }

    private static func isSettable(_ name: CFString, on element: AXUIElement) -> Bool {
        var settable = DarwinBoolean(false)
        return AXUIElementIsAttributeSettable(element, name, &settable) == .success && settable.boolValue
    }

    private static func selectedRange(from element: AXUIElement) throws -> CFRange {
        guard let rawValue = attribute(kAXSelectedTextRangeAttribute as CFString, from: element),
              CFGetTypeID(rawValue) == AXValueGetTypeID() else {
            throw AccessibilityDictationError.unsupportedControl
        }
        let value = unsafeBitCast(rawValue, to: AXValue.self)
        var range = CFRange()
        guard AXValueGetValue(value, .cfRange, &range) else {
            throw AccessibilityDictationError.unsupportedControl
        }
        return range
    }
}
