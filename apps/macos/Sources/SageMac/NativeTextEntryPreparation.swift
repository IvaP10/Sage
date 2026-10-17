import ApplicationServices
import CryptoKit
import Foundation

struct NativeTextEntryAnchor: Codable, Equatable, Sendable {
    let bindingID: String
    let processID: UInt32
    let controlID: String
    let role: String
    let label: String
    let originalValueSHA256: String
    let expectedValueSHA256: String
    let selectionLocation: UInt64
    let selectionLength: UInt64
    let expectedSelectionLocation: UInt64

    enum CodingKeys: String, CodingKey {
        case bindingID = "binding_id"
        case processID = "process_id"
        case controlID = "control_id"
        case role
        case label
        case originalValueSHA256 = "original_value_sha256"
        case expectedValueSHA256 = "expected_value_sha256"
        case selectionLocation = "selection_location"
        case selectionLength = "selection_length"
        case expectedSelectionLocation = "expected_selection_location"
    }
}

struct NativeTextEntryReadback: Sendable {
    let controlID: String
    let role: String
    let label: String
    let valueSHA256: String
    let selectionLocation: UInt64
    let selectionLength: UInt64
    let observedAt: Date
}

struct NativeTextEntrySelector: Sendable {
    let role: String
    let label: String
}

enum NativeTextEntryError: LocalizedError {
    case accessibilityRequired
    case noFocusedField
    case unsupportedField
    case sensitiveField
    case targetChanged
    case fieldChanged
    case invalidSelection
    case textTooLong
    case insertionFailed

    var errorDescription: String? {
        switch self {
        case .accessibilityRequired:
            "Enable Accessibility for Sage before using native text entry."
        case .noFocusedField:
            "Focus an editable text field in the requested application first."
        case .unsupportedField:
            "The focused field does not expose a labeled, writable text value and cursor."
        case .sensitiveField:
            "Sage will not enter text into password, credential, payment, or protected fields."
        case .targetChanged:
            "The focused application or field changed after approval. Nothing else was typed."
        case .fieldChanged:
            "The field value changed after approval. Nothing else was typed."
        case .invalidSelection:
            "The field cursor or selection is no longer at the approved position."
        case .textTooLong:
            "Native text entry is limited to 4 KiB per action."
        case .insertionFailed:
            "Sage could not independently read back the approved text and cursor position."
        }
    }
}

/// This adapter is deliberately limited to the current focused text field.
/// It never returns or persists the field's pre-existing text.
actor NativeTextEntryPreparation {
    private struct PreparedAXBinding {
        let element: AXUIElement
        let processID: pid_t
        let expiresAt: Date
        var inserted: Bool
    }

    private struct FocusedField {
        let element: AXUIElement
        let processID: pid_t
        let role: String
        let axRole: String
        let label: String
        let identity: String
        let value: String
        let selection: CFRange
    }

    private var preparedBindings: [String: PreparedAXBinding] = [:]

    static func canTypeText(role: String, subrole: String?, protected: Bool, label: String) -> Bool {
        guard role == (kAXTextFieldRole as String) || role == (kAXTextAreaRole as String),
              subrole != (kAXSecureTextFieldSubrole as String),
              !protected,
              !label.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return false }
        let normalized = label.folding(options: [.caseInsensitive, .diacriticInsensitive], locale: .current)
        let sensitiveLabels = [
            "password", "passcode", "pass phrase", "one-time code", "one time code",
            "verification code", "security code", "recovery code", "credit card", "card number",
            "social security", "account number", "routing number", "security answer",
            "recovery phrase", "seed phrase", "secret key", "private key", "api key", "access token",
        ]
        guard !sensitiveLabels.contains(where: { normalized.contains($0) }) else { return false }
        let tokens = Set(normalized.split(whereSeparator: { !$0.isLetter && !$0.isNumber }).map(String.init))
        return tokens.isDisjoint(with: ["pin", "otp", "ssn", "cvv", "cvc"])
    }

    static func insertionPlan(original: String, selection: CFRange, text: String) throws -> (updated: String, caret: UInt64) {
        guard !text.isEmpty, text.utf8.count <= 4_096, !text.contains("\0") else {
            throw NativeTextEntryError.textTooLong
        }
        let source = original as NSString
        guard selection.location >= 0,
              selection.length >= 0,
              selection.location <= source.length,
              selection.length <= source.length - selection.location else {
            throw NativeTextEntryError.invalidSelection
        }
        let updated = source.replacingCharacters(
            in: NSRange(location: selection.location, length: selection.length),
            with: text
        )
        return (updated, UInt64(selection.location + (text as NSString).length))
    }

    func prepare(processID: pid_t, selector: NativeTextEntrySelector?, text: String) throws -> NativeTextEntryAnchor {
        guard AXIsProcessTrusted() else { throw NativeTextEntryError.accessibilityRequired }
        let field = try focusedField(expectedProcessID: processID)
        try requireEligible(field)
        if let selector {
            guard selector.role == field.role,
                  selector.label == field.label else {
                throw NativeTextEntryError.targetChanged
            }
        }
        guard field.value.utf8.count <= 1_048_576 else { throw NativeTextEntryError.unsupportedField }
        guard isSettable(kAXValueAttribute as CFString, on: field.element),
              isSettable(kAXSelectedTextRangeAttribute as CFString, on: field.element) else {
            throw NativeTextEntryError.unsupportedField
        }
        let plan = try Self.insertionPlan(original: field.value, selection: field.selection, text: text)
        preparedBindings = preparedBindings.filter { $0.value.expiresAt > Date() }
        guard preparedBindings.count < 64 else {
            throw NativeTextEntryError.unsupportedField
        }
        let bindingID = UUID().uuidString.lowercased()
        preparedBindings[bindingID] = PreparedAXBinding(
            element: field.element,
            processID: processID,
            expiresAt: Date().addingTimeInterval(300),
            inserted: false
        )
        return NativeTextEntryAnchor(
            bindingID: bindingID,
            processID: UInt32(processID),
            controlID: digest(field.identity),
            role: field.role,
            label: field.label,
            originalValueSHA256: digest(field.value),
            expectedValueSHA256: digest(plan.updated),
            selectionLocation: UInt64(field.selection.location),
            selectionLength: UInt64(field.selection.length),
            expectedSelectionLocation: plan.caret
        )
    }

    func refresh(
        processID: pid_t,
        selector: NativeTextEntrySelector?,
        anchor: NativeTextEntryAnchor,
        text: String
    ) throws -> NativeTextEntryAnchor {
        guard AXIsProcessTrusted(),
              let binding = preparedBindings[anchor.bindingID],
              !binding.inserted,
              binding.expiresAt > Date(),
              binding.processID == processID,
              UInt32(processID) == anchor.processID else {
            throw NativeTextEntryError.targetChanged
        }
        let field = try focusedField(expectedProcessID: processID)
        try requireEligible(field)
        guard CFEqual(binding.element, field.element),
              digest(field.identity) == anchor.controlID,
              field.role == anchor.role,
              field.label == anchor.label else {
            throw NativeTextEntryError.targetChanged
        }
        if let selector {
            guard selector.role == field.role, selector.label == field.label else {
                throw NativeTextEntryError.targetChanged
            }
        }
        guard digest(field.value) == anchor.originalValueSHA256 else {
            throw NativeTextEntryError.fieldChanged
        }
        guard UInt64(field.selection.location) == anchor.selectionLocation,
              UInt64(field.selection.length) == anchor.selectionLength else {
            throw NativeTextEntryError.invalidSelection
        }
        let plan = try Self.insertionPlan(original: field.value, selection: field.selection, text: text)
        guard digest(plan.updated) == anchor.expectedValueSHA256,
              plan.caret == anchor.expectedSelectionLocation else {
            throw NativeTextEntryError.targetChanged
        }
        return anchor
    }

    func insert(processID: pid_t, anchor: NativeTextEntryAnchor, text: String) throws {
        guard AXIsProcessTrusted(),
              UInt32(processID) == anchor.processID,
              let binding = preparedBindings[anchor.bindingID],
              !binding.inserted,
              binding.expiresAt > Date(),
              binding.processID == processID else {
            throw NativeTextEntryError.targetChanged
        }
        let field = try focusedField(expectedProcessID: processID)
        try requireEligible(field)
        guard CFEqual(binding.element, field.element),
              digest(field.identity) == anchor.controlID,
              field.role == anchor.role,
              field.label == anchor.label else {
            throw NativeTextEntryError.targetChanged
        }
        guard digest(field.value) == anchor.originalValueSHA256 else {
            throw NativeTextEntryError.fieldChanged
        }
        guard UInt64(field.selection.location) == anchor.selectionLocation,
              UInt64(field.selection.length) == anchor.selectionLength else {
            throw NativeTextEntryError.invalidSelection
        }
        let plan = try Self.insertionPlan(original: field.value, selection: field.selection, text: text)
        guard digest(plan.updated) == anchor.expectedValueSHA256,
              plan.caret == anchor.expectedSelectionLocation else {
            throw NativeTextEntryError.targetChanged
        }

        if anchor.expectedValueSHA256 != anchor.originalValueSHA256 {
            _ = AXUIElementSetAttributeValue(
                field.element,
                kAXValueAttribute as CFString,
                plan.updated as CFString
            )
        }
        guard string(kAXValueAttribute as CFString, from: field.element) == plan.updated else {
            throw NativeTextEntryError.insertionFailed
        }
        var caret = CFRange(location: Int(anchor.expectedSelectionLocation), length: 0)
        guard let caretValue = AXValueCreate(.cfRange, &caret),
              AXUIElementSetAttributeValue(
                field.element,
                kAXSelectedTextRangeAttribute as CFString,
                caretValue
              ) == .success else {
            throw NativeTextEntryError.insertionFailed
        }
        let readback = try focusedField(expectedProcessID: processID)
        guard CFEqual(readback.element, field.element),
              digest(readback.identity) == anchor.controlID,
              digest(readback.value) == anchor.expectedValueSHA256,
              readback.selection.location == Int(anchor.expectedSelectionLocation),
              readback.selection.length == 0 else {
            throw NativeTextEntryError.insertionFailed
        }
        if var consumed = preparedBindings[anchor.bindingID] {
            consumed.inserted = true
            preparedBindings[anchor.bindingID] = consumed
        }
    }

    func read(processID: pid_t, controlID: String, bindingID: String) throws -> NativeTextEntryReadback {
        guard AXIsProcessTrusted(),
              let binding = preparedBindings[bindingID],
              binding.inserted,
              binding.expiresAt > Date(),
              binding.processID == processID else {
            throw NativeTextEntryError.targetChanged
        }
        let field = try focusedField(expectedProcessID: processID)
        try requireEligible(field)
        guard CFEqual(binding.element, field.element),
              digest(field.identity) == controlID else {
            throw NativeTextEntryError.targetChanged
        }
        return NativeTextEntryReadback(
            controlID: controlID,
            role: field.role,
            label: field.label,
            valueSHA256: digest(field.value),
            selectionLocation: UInt64(field.selection.location),
            selectionLength: UInt64(field.selection.length),
            observedAt: Date()
        )
    }

    private func focusedField(expectedProcessID: pid_t) throws -> FocusedField {
        let application = AXUIElementCreateApplication(expectedProcessID)
        AXUIElementSetMessagingTimeout(application, 0.5)
        guard let element = axElement(kAXFocusedUIElementAttribute as CFString, from: application) else {
            throw NativeTextEntryError.noFocusedField
        }
        AXUIElementSetMessagingTimeout(element, 0.5)
        var processID: pid_t = 0
        guard AXUIElementGetPid(element, &processID) == .success, processID == expectedProcessID else {
            throw NativeTextEntryError.targetChanged
        }
        guard let role = string(kAXRoleAttribute as CFString, from: element) else {
            throw NativeTextEntryError.unsupportedField
        }
        let label = [
            string(kAXTitleAttribute as CFString, from: element),
            string(kAXDescriptionAttribute as CFString, from: element),
            string(kAXPlaceholderValueAttribute as CFString, from: element),
        ].compactMap { $0 }.first(where: { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }) ?? ""
        let subrole = string(kAXSubroleAttribute as CFString, from: element)
        let protected = (attribute("AXProtectedContent" as CFString, from: element) as? NSNumber)?.boolValue ?? false
        guard role == (kAXTextFieldRole as String) || role == (kAXTextAreaRole as String) else {
            throw NativeTextEntryError.unsupportedField
        }
        guard subrole != (kAXSecureTextFieldSubrole as String), !protected else {
            throw NativeTextEntryError.sensitiveField
        }
        guard !label.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              label.utf8.count <= 256,
              !label.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
            throw NativeTextEntryError.unsupportedField
        }
        guard Self.canTypeText(role: role, subrole: subrole, protected: protected, label: label) else {
            throw NativeTextEntryError.sensitiveField
        }
        guard isSettable(kAXValueAttribute as CFString, on: element),
              isSettable(kAXSelectedTextRangeAttribute as CFString, on: element),
              (attribute(kAXEnabledAttribute as CFString, from: element) as? NSNumber)?.boolValue != false,
              (attribute("AXVisible" as CFString, from: element) as? NSNumber)?.boolValue != false else {
            throw NativeTextEntryError.unsupportedField
        }
        guard let value = string(kAXValueAttribute as CFString, from: element),
              value.utf8.count <= 1_048_576,
              let selection = selectedRange(from: element) else {
            throw NativeTextEntryError.unsupportedField
        }
        let semanticRole = role == (kAXTextFieldRole as String) ? "text_field" : "text_area"
        var ancestors: [String] = []
        var current = element
        for _ in 0..<8 {
            guard let parent = axElement(kAXParentAttribute as CFString, from: current) else { break }
            let parentLabel = [
                string(kAXTitleAttribute as CFString, from: parent),
                string(kAXDescriptionAttribute as CFString, from: parent),
            ].compactMap { $0 }.first(where: { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty })
            if let parentLabel { ancestors.append(String(parentLabel.prefix(128))) }
            current = parent
        }
        let automationID = string(kAXIdentifierAttribute as CFString, from: element) ?? ""
        let identity = automationID.isEmpty
            ? (Array(ancestors.reversed().suffix(4)) + [role, label]).joined(separator: "|")
            : [automationID, role, label].joined(separator: "|")
        return FocusedField(
            element: element,
            processID: processID,
            role: semanticRole,
            axRole: role,
            label: String(label.prefix(256)),
            identity: identity,
            value: value,
            selection: selection
        )
    }

    private func requireEligible(_ field: FocusedField) throws {
        let subrole = string(kAXSubroleAttribute as CFString, from: field.element)
        let protected = (attribute("AXProtectedContent" as CFString, from: field.element) as? NSNumber)?.boolValue ?? false
        guard Self.canTypeText(role: field.axRole, subrole: subrole, protected: protected, label: field.label) else {
            throw NativeTextEntryError.sensitiveField
        }
        guard !field.label.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              field.label.utf8.count <= 256,
              !field.label.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains),
              (attribute(kAXEnabledAttribute as CFString, from: field.element) as? NSNumber)?.boolValue != false,
              (attribute("AXVisible" as CFString, from: field.element) as? NSNumber)?.boolValue != false else {
            throw NativeTextEntryError.unsupportedField
        }
    }

    private func selectedRange(from element: AXUIElement) -> CFRange? {
        guard let value = attribute(kAXSelectedTextRangeAttribute as CFString, from: element),
              CFGetTypeID(value) == AXValueGetTypeID() else { return nil }
        let axValue = unsafeDowncast(value, to: AXValue.self)
        var range = CFRange()
        return AXValueGetValue(axValue, .cfRange, &range) ? range : nil
    }

    private func isSettable(_ name: CFString, on element: AXUIElement) -> Bool {
        var settable = DarwinBoolean(false)
        return AXUIElementIsAttributeSettable(element, name, &settable) == .success && settable.boolValue
    }

    private func axElement(_ name: CFString, from element: AXUIElement) -> AXUIElement? {
        guard let value = attribute(name, from: element), CFGetTypeID(value) == AXUIElementGetTypeID() else {
            return nil
        }
        return unsafeDowncast(value, to: AXUIElement.self)
    }

    private func attribute(_ name: CFString, from element: AXUIElement) -> CFTypeRef? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, name, &value) == .success else { return nil }
        return value
    }

    private func string(_ name: CFString, from element: AXUIElement) -> String? {
        attribute(name, from: element) as? String
    }

    private func digest(_ value: String) -> String {
        SHA256.hash(data: Data(value.utf8)).map { String(format: "%02x", $0) }.joined()
    }
}
