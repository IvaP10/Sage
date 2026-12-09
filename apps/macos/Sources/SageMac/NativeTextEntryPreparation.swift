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
    let selectionEdit: Bool?
    let windowTitle: String?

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
        case selectionEdit = "selection_edit"
        case windowTitle = "window_title"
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

    static func decode(_ value: Any?) throws -> Self? {
        guard let value, !(value is NSNull) else { return nil }
        guard let raw = value as? [String: Any],
              Set(raw.keys).isSubset(of: ["role", "label", "automation_id", "browser_selector"]),
              raw["automation_id"] == nil || raw["automation_id"] is NSNull,
              raw["browser_selector"] == nil || raw["browser_selector"] is NSNull,
              let role = raw["role"] as? String, ["text_field", "text_area"].contains(role),
              let label = raw["label"] as? String,
              !label.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              label.utf8.count <= 160,
              !label.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
            throw NativeTextEntryError.invalidSelector
        }
        return Self(role: role, label: label)
    }
}

/// Keeps an attempt spent even if the value/caret write or final read fails.
/// The request text is represented by a digest, never retained in the permit.
struct NativeTextEntryPermit: Sendable {
    let anchor: NativeTextEntryAnchor
    let textSHA256: String
    let expiresAt: Date
    private(set) var attempted = false

    static func textDigest(_ text: String) -> String {
        SHA256.hash(data: Data(text.utf8)).map { String(format: "%02x", $0) }.joined()
    }

    func validate(processID: pid_t, anchor: NativeTextEntryAnchor, text: String, now: Date = Date()) throws {
        guard processID > 0, UInt32(processID) == self.anchor.processID,
              self.anchor == anchor, textSHA256 == Self.textDigest(text),
              !attempted, expiresAt > now else { throw NativeTextEntryError.targetChanged }
    }

    mutating func consume(processID: pid_t, anchor: NativeTextEntryAnchor, text: String, now: Date = Date()) throws {
        try validate(processID: processID, anchor: anchor, text: text, now: now)
        attempted = true
    }
}

enum NativeTextEntryError: LocalizedError {
    case invalidSelector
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
        case .invalidSelector:
            "Focused text-entry selector is malformed."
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
        let window: AXUIElement
        let windowContext: String
        var permit: NativeTextEntryPermit
    }

    private struct FocusedField {
        let element: AXUIElement
        let processID: pid_t
        let role: String
        let axRole: String
        let label: String
        let identity: String
        let window: AXUIElement
        let windowContext: String
        let windowTitle: String
        let value: String
        let selection: CFRange
    }

    private var preparedBindings: [String: PreparedAXBinding] = [:]
    private var expiryTasks: [String: Task<Void, Never>] = [:]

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

    static func insertionPlan(original: String, selection: CFRange, text: String,
                              insertOnly: Bool = false) throws -> (updated: String, caret: UInt64) {
        guard !text.isEmpty, text.utf8.count <= 4_096, !text.contains("\0") else {
            throw NativeTextEntryError.textTooLong
        }
        let source = original as NSString
        guard selection.location >= 0,
              selection.length >= 0,
              !insertOnly || selection.length == 0,
              selection.location <= source.length,
              selection.length <= source.length - selection.location else {
            throw NativeTextEntryError.invalidSelection
        }
        for boundary in [selection.location, selection.location + selection.length]
            where boundary > 0 && boundary < source.length {
            let before = source.character(at: boundary - 1)
            let after = source.character(at: boundary)
            guard !(0xD800...0xDBFF).contains(before) || !(0xDC00...0xDFFF).contains(after) else {
                throw NativeTextEntryError.invalidSelection
            }
        }
        let updated = source.replacingCharacters(
            in: NSRange(location: selection.location, length: selection.length),
            with: text
        )
        return (updated, UInt64(selection.location + (text as NSString).length))
    }

    func prepare(processID: pid_t, selector: NativeTextEntrySelector?, text: String,
                 selectionEdit: Bool = false) throws -> NativeTextEntryAnchor {
        try Task.checkCancellation()
        guard AXIsProcessTrusted() else { throw NativeTextEntryError.accessibilityRequired }
        let field = try focusedField(expectedProcessID: processID, selectionEdit: selectionEdit)
        try requireEligible(field)
        if let selector {
            guard selector.role == field.role,
                  selector.label == field.label else {
                throw NativeTextEntryError.targetChanged
            }
        }
        let plan = try Self.insertionPlan(original: field.value, selection: field.selection, text: text,
                                          insertOnly: selectionEdit)
        for id in preparedBindings.compactMap({ $0.value.permit.expiresAt <= Date() ? $0.key : nil }) { expire(id) }
        guard preparedBindings.count < 64 else {
            throw NativeTextEntryError.unsupportedField
        }
        let bindingID = UUID().uuidString.lowercased()
        let anchor = NativeTextEntryAnchor(
            bindingID: bindingID,
            processID: UInt32(processID),
            controlID: controlIdentity(field, bindingID: bindingID),
            role: field.role,
            label: field.label,
            originalValueSHA256: digest(field.value),
            expectedValueSHA256: digest(plan.updated),
            selectionLocation: UInt64(field.selection.location),
            selectionLength: UInt64(field.selection.length),
            expectedSelectionLocation: plan.caret,
            selectionEdit: selectionEdit ? true : nil,
            windowTitle: selectionEdit && !field.windowTitle.isEmpty ? field.windowTitle : nil
        )
        preparedBindings[bindingID] = PreparedAXBinding(
            element: field.element, window: field.window, windowContext: field.windowContext,
            permit: NativeTextEntryPermit(anchor: anchor, textSHA256: NativeTextEntryPermit.textDigest(text), expiresAt: Date().addingTimeInterval(300))
        )
        expiryTasks[bindingID] = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(300)) } catch { return }
            await self?.expire(bindingID)
        }
        return anchor
    }

    func refresh(
        processID: pid_t,
        selector: NativeTextEntrySelector?,
        anchor: NativeTextEntryAnchor,
        text: String
    ) throws -> NativeTextEntryAnchor {
        try Task.checkCancellation()
        guard AXIsProcessTrusted(),
              let binding = preparedBindings[anchor.bindingID] else {
            throw NativeTextEntryError.targetChanged
        }
        try binding.permit.validate(processID: processID, anchor: anchor, text: text)
        let field = try focusedField(expectedProcessID: processID, selectionEdit: anchor.selectionEdit == true)
        try requireEligible(field)
        guard CFEqual(binding.element, field.element),
              CFEqual(binding.window, field.window), binding.windowContext == field.windowContext,
              controlIdentity(field, bindingID: anchor.bindingID) == anchor.controlID,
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
        let plan = try Self.insertionPlan(original: field.value, selection: field.selection, text: text,
                                          insertOnly: anchor.selectionEdit == true)
        guard digest(plan.updated) == anchor.expectedValueSHA256,
              plan.caret == anchor.expectedSelectionLocation else {
            throw NativeTextEntryError.targetChanged
        }
        return anchor
    }

    func insert(processID: pid_t, anchor: NativeTextEntryAnchor, text: String, deadline: Date) throws {
        guard AXIsProcessTrusted(),
              var binding = preparedBindings[anchor.bindingID] else {
            throw NativeTextEntryError.targetChanged
        }
        try binding.permit.consume(processID: processID, anchor: anchor, text: text)
        preparedBindings[anchor.bindingID] = binding
        try Task.checkCancellation()
        let selectionEdit = anchor.selectionEdit == true
        let field = try focusedField(expectedProcessID: processID, selectionEdit: selectionEdit)
        try requireEligible(field)
        guard CFEqual(binding.element, field.element),
              CFEqual(binding.window, field.window), binding.windowContext == field.windowContext,
              controlIdentity(field, bindingID: anchor.bindingID) == anchor.controlID,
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
        let plan = try Self.insertionPlan(original: field.value, selection: field.selection, text: text,
                                          insertOnly: selectionEdit)
        guard digest(plan.updated) == anchor.expectedValueSHA256,
              plan.caret == anchor.expectedSelectionLocation else {
            throw NativeTextEntryError.targetChanged
        }

        try Task.checkCancellation()
        guard deadline > Date() else { throw NativeTextEntryError.targetChanged }
        if selectionEdit {
            guard field.selection.length == 0,
                  AXUIElementSetAttributeValue(field.element, kAXSelectedTextAttribute as CFString,
                                               text as CFString) == .success else {
                throw NativeTextEntryError.insertionFailed
            }
        } else if anchor.expectedValueSHA256 != anchor.originalValueSHA256 {
            _ = AXUIElementSetAttributeValue(
                field.element,
                kAXValueAttribute as CFString,
                plan.updated as CFString
            )
        }
        guard fieldValue(field.element, selectionEdit: selectionEdit) == plan.updated else {
            throw NativeTextEntryError.insertionFailed
        }
        try Task.checkCancellation()
        guard deadline > Date() else { throw NativeTextEntryError.targetChanged }
        var caret = CFRange(location: Int(anchor.expectedSelectionLocation), length: 0)
        guard let caretValue = AXValueCreate(.cfRange, &caret),
              AXUIElementSetAttributeValue(
                field.element,
                kAXSelectedTextRangeAttribute as CFString,
                caretValue
              ) == .success else {
            throw NativeTextEntryError.insertionFailed
        }
        let readback = try focusedField(expectedProcessID: processID, selectionEdit: selectionEdit)
        guard CFEqual(readback.element, field.element),
              CFEqual(binding.window, readback.window), binding.windowContext == readback.windowContext,
              controlIdentity(readback, bindingID: anchor.bindingID) == anchor.controlID,
              digest(readback.value) == anchor.expectedValueSHA256,
              readback.selection.location == Int(anchor.expectedSelectionLocation),
              readback.selection.length == 0 else {
            throw NativeTextEntryError.insertionFailed
        }
    }

    func read(processID: pid_t, controlID: String, bindingID: String) throws -> NativeTextEntryReadback {
        try Task.checkCancellation()
        guard AXIsProcessTrusted(),
              let binding = preparedBindings[bindingID],
              binding.permit.attempted,
              binding.permit.expiresAt > Date(),
              binding.permit.anchor.processID == UInt32(exactly: processID),
              binding.permit.anchor.controlID == controlID else {
            throw NativeTextEntryError.targetChanged
        }
        let field = try focusedField(expectedProcessID: processID, selectionEdit: binding.permit.anchor.selectionEdit == true)
        try requireEligible(field)
        guard CFEqual(binding.element, field.element),
              CFEqual(binding.window, field.window), binding.windowContext == field.windowContext,
              controlIdentity(field, bindingID: bindingID) == controlID else {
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

    private func focusedField(expectedProcessID: pid_t, selectionEdit: Bool) throws -> FocusedField {
        let application = AXUIElementCreateApplication(expectedProcessID)
        AXUIElementSetMessagingTimeout(application, 0.5)
        guard let window = axElement(kAXFocusedWindowAttribute as CFString, from: application),
              (attribute(kAXMinimizedAttribute as CFString, from: window) as? NSNumber)?.boolValue != true else {
            throw NativeTextEntryError.targetChanged
        }
        AXUIElementSetMessagingTimeout(window, 0.5)
        let title = string(kAXTitleAttribute as CFString, from: window) ?? ""
        let document = string(kAXDocumentAttribute as CFString, from: window) ?? ""
        guard title.utf8.count <= 512, document.utf8.count <= 4_096,
              !title.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains),
              !document.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
            throw NativeTextEntryError.unsupportedField
        }
        guard let element = axElement(kAXFocusedUIElementAttribute as CFString, from: application) else {
            throw NativeTextEntryError.noFocusedField
        }
        guard let elementWindow = axElement(kAXWindowAttribute as CFString, from: element), CFEqual(elementWindow, window) else {
            throw NativeTextEntryError.targetChanged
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
        let editAttribute = selectionEdit ? kAXSelectedTextAttribute : kAXValueAttribute
        guard isSettable(editAttribute as CFString, on: element),
              isSettable(kAXSelectedTextRangeAttribute as CFString, on: element),
              (attribute(kAXEnabledAttribute as CFString, from: element) as? NSNumber)?.boolValue != false,
              (attribute("AXVisible" as CFString, from: element) as? NSNumber)?.boolValue != false else {
            throw NativeTextEntryError.unsupportedField
        }
        guard let value = fieldValue(element, selectionEdit: selectionEdit),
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
            window: window,
            windowContext: digest(title + "\u{1f}" + document),
            windowTitle: title,
            value: value,
            selection: selection
        )
    }

    private func fieldValue(_ element: AXUIElement, selectionEdit: Bool) -> String? {
        let raw = attribute(kAXValueAttribute as CFString, from: element)
        return (raw as? String) ?? (selectionEdit ? (raw as? NSAttributedString)?.string : nil)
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

    private func controlIdentity(_ field: FocusedField, bindingID: String) -> String {
        digest([String(field.processID), field.identity, field.windowContext, bindingID].joined(separator: "\u{1f}"))
    }

    private func expire(_ bindingID: String) {
        preparedBindings.removeValue(forKey: bindingID)
        expiryTasks.removeValue(forKey: bindingID)?.cancel()
    }
}
