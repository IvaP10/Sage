import ApplicationServices
import Foundation

@main
struct NativeActivationSmoke {
    static func rejects(file: StaticString = #filePath, line: UInt = #line, _ body: () throws -> Void) {
        do { try body(); fatalError("Expected native control refusal", file: file, line: line) } catch {}
    }

    static func main() async throws {
        // Rust's ElementSelector serializes its unused optional fields as null.
        // The native boundary accepts those nulls, while refusing extra authority.
        for role in ["text_field", "text_area"] {
            let value: [String: Any] = ["role": role, "label": "Draft", "automation_id": NSNull(), "browser_selector": NSNull()]
            let selector = try NativeTextEntrySelector.decode(value)
            precondition(selector?.role == role && selector?.label == "Draft")
        }
        let absentSelector = try NativeTextEntrySelector.decode(NSNull())
        precondition(absentSelector == nil)
        for value in [
            ["role": "text_field", "label": "Draft", "automation_id": "other"],
            ["role": "text_field", "label": "Draft", "browser_selector": "#field"],
            ["role": "text_field", "label": "Draft", "unknown": NSNull()],
            ["role": "button", "label": "Draft"],
            ["role": "text_area", "label": ""],
            ["role": "text_area", "label": "Draft\n"],
            ["role": "text_area", "label": String(repeating: "é", count: 81)],
        ] as [[String: Any]] { rejects { _ = try NativeTextEntrySelector.decode(value) } }
        let now = Date(timeIntervalSince1970: 1_000)
        let intent = NativeActivationIntent(
            selector: NativeActivationSelector(role: "button", label: "Preferences"),
            expectedSelector: NativeActivationSelector(role: "group", label: "Fixture settings"),
            expectedVisible: true
        )
        try intent.validate()
        for selector in [
            NativeActivationSelector(role: "raw_selector", label: "#settings"),
            NativeActivationSelector(role: "button", label: " Preferences"),
            NativeActivationSelector(role: "button", label: "Preferences\n"),
            NativeActivationSelector(role: "button", label: String(repeating: "x", count: 161)),
            NativeActivationSelector(role: "button", label: ""),
        ] { rejects { try selector.validate(activation: true) } }
        try NativeActivationSelector(role: "button", label: "Einstellungen öffnen").validate(activation: true)
        rejects { try intent.expectedSelector.validate(activation: true) }

        let anchor = NativeActivationAnchor(
            bindingID: UUID().uuidString.lowercased(), processID: 42,
            windowID: String(repeating: "b", count: 64), windowTitle: "Fixture document",
            controlID: String(repeating: "c", count: 64),
            expiresAtUnixMs: 1_120_000, beforeVisible: false
        )
        let data = try JSONEncoder().encode(anchor)
        let decoded = try JSONDecoder().decode(NativeActivationAnchor.self, from: data)
        precondition(decoded == anchor)
        let fields = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        precondition(fields["binding_id"] as? String == anchor.bindingID)
        precondition(fields["expires_at_unix_ms"] as? Int64 == anchor.expiresAtUnixMs)
        var permit = NativeActivationPermit(anchor: anchor, intent: intent)
        try permit.validate(processID: 42, anchor: anchor, intent: intent, attempted: false, now: now)
        rejects { try permit.validate(processID: 43, anchor: anchor, intent: intent, attempted: false, now: now) }
        rejects { try permit.validate(processID: 42, anchor: anchor, intent: intent, attempted: true, now: now) }
        rejects { try permit.validate(processID: 42, anchor: anchor, intent: intent, attempted: false, now: now.addingTimeInterval(120)) }
        let changed = NativeActivationAnchor(
            bindingID: anchor.bindingID, processID: 42,
            windowID: String(repeating: "d", count: 64), windowTitle: anchor.windowTitle,
            controlID: anchor.controlID,
            expiresAtUnixMs: anchor.expiresAtUnixMs, beforeVisible: false
        )
        rejects { try permit.validate(processID: 42, anchor: changed, intent: intent, attempted: false, now: now) }
        let differentIntent = NativeActivationIntent(
            selector: NativeActivationSelector(role: "button", label: "Publish"),
            expectedSelector: intent.expectedSelector, expectedVisible: true
        )
        rejects { try permit.validate(processID: 42, anchor: anchor, intent: differentIntent, attempted: false, now: now) }
        try permit.consume(now: now)
        rejects { try permit.consume(now: now) }
        rejects { try permit.validate(processID: 42, anchor: anchor, intent: intent, attempted: false, now: now) }
        try permit.validate(processID: 42, anchor: anchor, intent: intent, attempted: true, now: now)
        print("Native activation selector, serialization, identity, expiry and one-use permit checks passed.")

        let toggleIntent = NativeToggleIntent(selector: NativeActivationSelector(role: "checkbox", label: "Show grid"), value: true)
        try toggleIntent.validate()
        try NativeToggleIntent(selector: NativeActivationSelector(role: "switch", label: "Animate"), value: false).validate()
        for role in ["button", "radio_button", "slider", "text_field"] {
            rejects { try NativeToggleIntent(selector: NativeActivationSelector(role: role, label: "Show grid"), value: true).validate() }
        }
        let toggleAnchor = NativeToggleAnchor(
            bindingID: UUID().uuidString.lowercased(), processID: 42,
            windowID: String(repeating: "b", count: 64), windowTitle: "Fixture document",
            controlID: String(repeating: "c", count: 64), expiresAtUnixMs: 1_120_000, beforeValue: false
        )
        let toggleData = try JSONEncoder().encode(toggleAnchor)
        let decodedToggle = try JSONDecoder().decode(NativeToggleAnchor.self, from: toggleData)
        precondition(decodedToggle == toggleAnchor)
        let toggleFields = try JSONSerialization.jsonObject(with: toggleData) as! [String: Any]
        precondition(toggleFields["before_value"] as? Bool == false && toggleFields["before_visible"] == nil)
        rejects { _ = try JSONDecoder().decode(NativeActivationAnchor.self, from: toggleData) }
        rejects { _ = try JSONDecoder().decode(NativeToggleAnchor.self, from: data) }
        var togglePermit = NativeTogglePermit(anchor: toggleAnchor, intent: toggleIntent)
        try togglePermit.validate(processID: 42, anchor: toggleAnchor, intent: toggleIntent, attempted: false, now: now)
        rejects { try togglePermit.validate(processID: 43, anchor: toggleAnchor, intent: toggleIntent, attempted: false, now: now) }
        rejects { try togglePermit.validate(processID: 42, anchor: toggleAnchor, intent: toggleIntent, attempted: true, now: now) }
        rejects { try togglePermit.validate(processID: 42, anchor: toggleAnchor, intent: toggleIntent, attempted: false, now: now.addingTimeInterval(120)) }
        rejects { try togglePermit.validate(processID: 42, anchor: toggleAnchor, intent: NativeToggleIntent(selector: toggleIntent.selector, value: false), attempted: false, now: now) }
        rejects { try togglePermit.validate(processID: 42, anchor: toggleAnchor, intent: NativeToggleIntent(selector: NativeActivationSelector(role: "checkbox", label: "Other"), value: true), attempted: false, now: now) }
        try togglePermit.consume(now: now)
        rejects { try togglePermit.consume(now: now) }
        rejects { try togglePermit.validate(processID: 42, anchor: toggleAnchor, intent: toggleIntent, attempted: false, now: now) }
        try togglePermit.validate(processID: 42, anchor: toggleAnchor, intent: toggleIntent, attempted: true, now: now)
        for (raw, expected) in [(NSNumber(value: false), false), (NSNumber(value: true), true), (NSNumber(value: 0), false), (NSNumber(value: 1), true)] {
            let actual = try NativeToggleValue.decode(raw)
            precondition(actual == expected)
        }
        for raw: CFTypeRef? in [nil, "1" as CFString, NSNumber(value: 2), NSNumber(value: -1), NSNumber(value: 0.5), NSNumber(value: Double.nan), NSNumber(value: Double.infinity)] {
            rejects { _ = try NativeToggleValue.decode(raw) }
        }
        print("Native toggle serialization, role/value bounds, cross-operation refusal, expiry and one-use permit checks passed.")

        let textAnchor = NativeTextEntryAnchor(
            bindingID: UUID().uuidString.lowercased(), processID: 42,
            controlID: String(repeating: "c", count: 64), role: "text_field", label: "Draft",
            originalValueSHA256: String(repeating: "b", count: 64), expectedValueSHA256: String(repeating: "e", count: 64),
            selectionLocation: 0, selectionLength: 0, expectedSelectionLocation: 5
        )
        var textPermit = NativeTextEntryPermit(anchor: textAnchor, textSHA256: NativeTextEntryPermit.textDigest("hello"), expiresAt: now.addingTimeInterval(300))
        try textPermit.validate(processID: 42, anchor: textAnchor, text: "hello", now: now)
        rejects { try textPermit.validate(processID: 43, anchor: textAnchor, text: "hello", now: now) }
        rejects { try textPermit.validate(processID: 42, anchor: textAnchor, text: "different", now: now) }
        rejects { try textPermit.validate(processID: 42, anchor: textAnchor, text: "hello", now: now.addingTimeInterval(300)) }
        let otherField = NativeTextEntryAnchor(
            bindingID: textAnchor.bindingID, processID: 42, controlID: String(repeating: "d", count: 64),
            role: "text_field", label: "Other", originalValueSHA256: textAnchor.originalValueSHA256,
            expectedValueSHA256: textAnchor.expectedValueSHA256, selectionLocation: 0, selectionLength: 0, expectedSelectionLocation: 5
        )
        rejects { try textPermit.validate(processID: 42, anchor: otherField, text: "hello", now: now) }
        try textPermit.consume(processID: 42, anchor: textAnchor, text: "hello", now: now)
        precondition(textPermit.attempted)
        // A failed caller cannot restore the permit to its pre-effect state.
        rejects { try textPermit.consume(processID: 42, anchor: textAnchor, text: "hello", now: now) }
        rejects { try textPermit.validate(processID: 42, anchor: textAnchor, text: "hello", now: now) }
        let textPlan = try NativeTextEntryPreparation.insertionPlan(original: "A🐈B", selection: CFRange(location: 3, length: 1), text: "xy")
        precondition(textPlan.updated == "A🐈xy" && textPlan.caret == 5)
        rejects { _ = try NativeTextEntryPreparation.insertionPlan(original: "abc", selection: CFRange(location: 3, length: 1), text: "x") }
        rejects { _ = try NativeTextEntryPreparation.insertionPlan(original: "A🐈B", selection: CFRange(location: 2, length: 0), text: "x") }
        rejects { _ = try NativeTextEntryPreparation.insertionPlan(original: "A🐈B", selection: CFRange(location: 1, length: 1), text: "x") }
        let emojiPlan = try NativeTextEntryPreparation.insertionPlan(original: "A🐈B", selection: CFRange(location: 1, length: 2), text: "x")
        precondition(emojiPlan.updated == "AxB" && emojiPlan.caret == 2)
        rejects { _ = try NativeTextEntryPreparation.insertionPlan(original: "abc", selection: CFRange(location: 1, length: 0), text: String(repeating: "x", count: 4_097)) }
        precondition(NativeTextEntryPreparation.canTypeText(role: kAXTextFieldRole as String, subrole: nil, protected: false, label: "Draft"))
        for label in ["Password", "API key", "PIN", "One-time verification code", " "] {
            precondition(!NativeTextEntryPreparation.canTypeText(role: kAXTextFieldRole as String, subrole: nil, protected: false, label: label))
        }
        print("Native text permits: sealed field/text, expiry, consumption before failure, Unicode selection and sensitive-field refusal passed.")
        print("This runner's Accessibility permission: \(AXIsProcessTrusted()). No UI effect was dispatched.")
        if !AXIsProcessTrusted() {
            do {
                _ = try await NativeControlActivation().prepare(
                    processID: ProcessInfo.processInfo.processIdentifier, intent: intent
                )
                fatalError("Native activation bypassed missing Accessibility permission")
            } catch NativeActivationError.permissionRequired {
                print("The production native actor refused preparation without Accessibility permission.")
            }
            do {
                _ = try await NativeControlActivation().prepareToggle(processID: ProcessInfo.processInfo.processIdentifier, intent: toggleIntent)
                fatalError("Native toggle bypassed missing Accessibility permission")
            } catch NativeActivationError.permissionRequired {
                print("The production toggle actor refused preparation without Accessibility permission.")
            }
            do {
                _ = try await NativeTextEntryPreparation().prepare(processID: ProcessInfo.processInfo.processIdentifier,
                    selector: NativeTextEntrySelector(role: "text_field", label: "Draft"), text: "hello")
                fatalError("Native text entry bypassed missing Accessibility permission")
            } catch NativeTextEntryError.accessibilityRequired {
                print("The production text actor refused preparation without Accessibility permission.")
            }
        }
    }
}
