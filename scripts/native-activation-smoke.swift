import ApplicationServices
import Foundation

@main
struct NativeActivationSmoke {
    static func rejects(_ body: () throws -> Void) {
        do { try body(); fatalError("Expected native activation refusal") } catch {}
    }

    static func main() async throws {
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
        }
    }
}
