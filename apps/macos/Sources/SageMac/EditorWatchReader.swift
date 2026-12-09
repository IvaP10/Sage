import AppKit
import ApplicationServices
import Foundation

struct EditorWatchAnchor: Codable, Equatable, Sendable {
    let binding_id: UUID
    let process_id: pid_t
    let document_path: String
    let application_name: String
}

enum EditorWatchError: LocalizedError {
    case unavailable, changed

    var errorDescription: String? {
        switch self {
        case .unavailable: "Focus an accessible editor window with a saved local document."
        case .changed: "The reviewed editor changed."
        }
    }
}

/// Keeps exact AX objects for this native connection. Only an approved
/// watch can read text, and every read is pulled by Core.
actor EditorWatchReader {
    struct Scope: Sendable {
        let anchor: EditorWatchAnchor
        let application: Sage_Ipc_V2_ApplicationTarget
        let expiresAt: Date
    }

    enum Sample: Sendable {
        case paused, ended, expired
        case visible(offset: Int, text: String, observedAt: Int64)

        var json: [String: Any] {
            switch self {
            case .paused: ["state": "paused"]
            case .ended: ["state": "ended"]
            case .expired: ["state": "expired"]
            case .visible(let offset, let text, let time):
                ["state": "visible", "offset": offset, "text": text, "observed_at_unix_ms": time]
            }
        }
    }

    private struct Binding {
        let anchor: EditorWatchAnchor
        let root: AXUIElement
        let window: AXUIElement
        let editor: AXUIElement
        let expiresAt: Date
    }

    private struct Active {
        let id: UUID
        let binding: Binding
        let scope: Scope
    }

    private var prepared: [UUID: Binding] = [:]
    private var active: Active?

    func prepare(processID: pid_t, name: String, deadline: Date) throws -> EditorWatchAnchor {
        guard AXIsProcessTrusted(), processID > 0, !name.isEmpty,
              name.utf8.count <= 256, !Task.isCancelled, Date() < deadline else {
            throw EditorWatchError.unavailable
        }
        let root = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(root, 0.12)
        guard let window = element(root, kAXFocusedWindowAttribute),
              let editor = element(root, kAXFocusedUIElementAttribute),
              let document = documentPath(window),
              eligible(editor, in: window, processID: processID),
              range(editor, kAXVisibleCharacterRangeAttribute) != nil else {
            throw EditorWatchError.unavailable
        }
        var parameters: CFArray?
        guard AXUIElementCopyParameterizedAttributeNames(editor, &parameters) == .success,
              (parameters as? [String])?.contains(kAXStringForRangeParameterizedAttribute) == true,
              !Task.isCancelled, Date() < deadline else { throw EditorWatchError.unavailable }
        let anchor = EditorWatchAnchor(
            binding_id: UUID(), process_id: processID, document_path: document, application_name: name
        )
        let binding = Binding(anchor: anchor, root: root, window: window, editor: editor,
                              expiresAt: Date().addingTimeInterval(300))
        guard matches(binding) else { throw EditorWatchError.changed }
        prepared = prepared.filter { $0.value.expiresAt > Date() }
        if prepared.count >= 12, let oldest = prepared.min(by: { $0.value.expiresAt < $1.value.expiresAt }) {
            prepared.removeValue(forKey: oldest.key)
        }
        prepared[anchor.binding_id] = binding
        return anchor
    }

    func refresh(_ anchor: EditorWatchAnchor, deadline: Date) throws {
        guard !Task.isCancelled, Date() < deadline, let binding = prepared[anchor.binding_id],
              binding.anchor == anchor, binding.expiresAt > Date(), matches(binding),
              !Task.isCancelled, Date() < deadline else { throw EditorWatchError.changed }
    }

    func begin(
        _ anchor: EditorWatchAnchor, application: Sage_Ipc_V2_ApplicationTarget,
        seconds: Int, grantExpiry: Date, deadline: Date
    ) throws -> UUID {
        try refresh(anchor, deadline: deadline)
        guard (15...240).contains(seconds), grantExpiry > Date(),
              let binding = prepared.removeValue(forKey: anchor.binding_id) else {
            throw EditorWatchError.changed
        }
        let id = UUID()
        let scope = Scope(anchor: anchor, application: application,
                          expiresAt: min(grantExpiry, Date().addingTimeInterval(Double(seconds))))
        active = Active(id: id, binding: binding, scope: scope)
        return id
    }

    func scope(for id: UUID) -> Scope? {
        active?.id == id ? active?.scope : nil
    }

    func finish(_ id: UUID) {
        if active?.id == id { active = nil }
    }

    func read(_ id: UUID, deadline: Date) async throws -> Sample {
        guard let active, active.id == id else { return .ended }
        let binding = active.binding
        if Date() >= active.scope.expiresAt { finish(id); return .expired }
        guard await isForeground(binding.anchor.process_id) else { return .paused }
        try Task.checkCancellation()
        guard Date() < deadline, self.active?.id == id else { throw EditorWatchError.changed }
        guard matches(binding),
              let visible = range(binding.editor, kAXVisibleCharacterRangeAttribute) else {
            finish(id)
            return .ended
        }
        let selection = visible.length > 1_300
            ? range(binding.editor, kAXSelectedTextRangeAttribute)?.location : nil
        let excerpt = Self.excerptRange(visible: visible, caret: selection)
        guard await isForeground(binding.anchor.process_id) else { return .paused }
        try Task.checkCancellation()
        guard Date() < min(deadline, active.scope.expiresAt), self.active?.id == id,
              matches(binding) else { throw EditorWatchError.changed }
        let source = try text(binding.editor, in: excerpt)
        guard await isForeground(binding.anchor.process_id) else { return .paused }
        try Task.checkCancellation()
        guard Date() < min(deadline, active.scope.expiresAt), self.active?.id == id,
              matches(binding) else { throw EditorWatchError.changed }
        return .visible(offset: excerpt.location, text: source,
                        observedAt: Int64(Date().timeIntervalSince1970 * 1_000))
    }

    private func isForeground(_ processID: pid_t) async -> Bool {
        await MainActor.run { NSWorkspace.shared.frontmostApplication?.processIdentifier == processID }
    }

    private func matches(_ binding: Binding) -> Bool {
        guard AXIsProcessTrusted(), let window = element(binding.root, kAXFocusedWindowAttribute),
              CFEqual(window, binding.window), documentPath(window) == binding.anchor.document_path,
              let editor = element(binding.root, kAXFocusedUIElementAttribute),
              CFEqual(editor, binding.editor) else { return false }
        return eligible(editor, in: window, processID: binding.anchor.process_id)
    }

    private func eligible(_ editor: AXUIElement, in window: AXUIElement, processID: pid_t) -> Bool {
        var owner: pid_t = 0
        guard AXUIElementGetPid(editor, &owner) == .success, owner == processID,
              attribute(editor, kAXRoleAttribute) as? String == kAXTextAreaRole,
              let editorWindow = element(editor, kAXWindowAttribute), CFEqual(editorWindow, window),
              (attribute(window, kAXMinimizedAttribute) as? NSNumber)?.boolValue != true else { return false }
        let subrole = (attribute(editor, kAXSubroleAttribute) as? String ?? "").lowercased()
        return !subrole.contains("secure") && !subrole.contains("password")
    }

    private func documentPath(_ window: AXUIElement) -> String? {
        guard let raw = attribute(window, kAXDocumentAttribute) as? String,
              !raw.isEmpty, raw.utf8.count <= 4_096 else { return nil }
        let url = raw.hasPrefix("/") ? URL(fileURLWithPath: raw) : URL(string: raw)
        guard let url, url.isFileURL, url.host == nil || url.host == "" || url.host == "localhost",
              url.query == nil, url.fragment == nil else { return nil }
        let path = url.standardizedFileURL.path(percentEncoded: false)
        guard path.hasPrefix("/"), path.count > 1,
              !path.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else { return nil }
        return path
    }

    static func excerptRange(visible: CFRange, caret: Int?) -> CFRange {
        let maximumUnits = 1_300
        guard visible.length > maximumUnits else { return visible }
        let end = visible.location + visible.length
        let near = max(visible.location, min(end, caret ?? visible.location))
        let start = min(end - maximumUnits, max(visible.location, near - maximumUnits / 2))
        return CFRange(location: start, length: maximumUnits)
    }

    private func text(_ editor: AXUIElement, in excerpt: CFRange) throws -> String {
        if excerpt.length == 0 { return "" }
        var bounds = excerpt
        guard let parameter = AXValueCreate(.cfRange, &bounds) else { throw EditorWatchError.unavailable }
        var value: CFTypeRef?
        guard AXUIElementCopyParameterizedAttributeValue(
            editor, kAXStringForRangeParameterizedAttribute as CFString, parameter, &value
        ) == .success, let text = value as? String, text.utf16.count == excerpt.length,
              text.utf8.count <= 4_096 else { throw EditorWatchError.unavailable }
        return text
    }

    private func range(_ editor: AXUIElement, _ name: String) -> CFRange? {
        guard let raw = attribute(editor, name), CFGetTypeID(raw) == AXValueGetTypeID() else { return nil }
        var range = CFRange()
        guard AXValueGetValue(raw as! AXValue, .cfRange, &range), range.location >= 0,
              range.location <= Int(UInt32.max), range.length >= 0,
              range.length <= Int(UInt32.max) - range.location else { return nil }
        return range
    }

    private func element(_ editor: AXUIElement, _ name: String) -> AXUIElement? {
        guard let raw = attribute(editor, name), CFGetTypeID(raw) == AXUIElementGetTypeID() else { return nil }
        let element = raw as! AXUIElement
        AXUIElementSetMessagingTimeout(element, 0.12)
        return element
    }

    private func attribute(_ editor: AXUIElement, _ name: String) -> CFTypeRef? {
        var raw: CFTypeRef?
        guard AXUIElementCopyAttributeValue(editor, name as CFString, &raw) == .success else { return nil }
        return raw
    }
}
