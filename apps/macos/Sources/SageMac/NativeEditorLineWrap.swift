import AppKit
import ApplicationServices
import Foundation

struct NativeLineWrapAnchor: Codable, Equatable, Sendable {
    let bindingID: UUID
    let processID: UInt32
    let windowTitle: String
    let menuPath: [String]
    let before: Bool
    let enabled: Bool
    let beforeLayout: EditorLineWitness?
    let expiresAtUnixMs: Int64

    enum CodingKeys: String, CodingKey {
        case bindingID = "binding_id", processID = "process_id", windowTitle = "window_title", menuPath = "menu_path"
        case before, enabled, beforeLayout = "before_layout", expiresAtUnixMs = "expires_at_unix_ms"
    }
}

struct NativeLineWrapReadback: Codable, Sendable {
    let bindingID: UUID
    let menuPath: [String]
    let enabled: Bool
    let layout: EditorLineWitness?

    enum CodingKeys: String, CodingKey {
        case bindingID = "binding_id", menuPath = "menu_path", enabled, layout
    }
}

enum NativeLineWrapError: LocalizedError {
    case unavailable, changed, unverified

    var errorDescription: String? {
        switch self {
        case .unavailable: "Focus a text editor that exposes one checkable line-wrapping menu command."
        case .changed: "The reviewed editor, window, menu command or wrapping state changed."
        case .unverified: "Sage could not verify the wrapping setting in the reviewed editor."
        }
    }
}

actor NativeEditorLineWrap {
    static let feature = "editor_line_wrap_v1"
    static let action = "set_editor_line_wrap"
    static let prepareOperation = "prepare_editor_line_wrap"
    static let recheckOperation = "recheck_editor_line_wrap"
    static let observeOperation = "observe_editor_line_wrap"

    private struct Binding {
        let anchor: NativeLineWrapAnchor
        let target: Sage_Ipc_V2_ApplicationTarget
        let root: AXUIElement
        let window: AXUIElement
        let editor: AXUIElement
        let document: String?
        let sample: EditorLineLayout.Sample?
        var attempted = false
    }

    private var bindings: [UUID: Binding] = [:]

    static func isWrapCommand(_ label: String) -> Bool {
        let words = label.lowercased().split { !$0.isLetter }.joined(separator: " ")
        return ["word wrap", "toggle word wrap", "soft wrap", "toggle soft wrap", "soft wrapping",
                "line wrap", "line wrapping", "toggle line wrap", "wrap lines", "wrap long lines"].contains(words)
    }

    func prepare(target: Sage_Ipc_V2_ApplicationTarget, processID: pid_t, enabled: Bool, deadline: Date) throws -> NativeLineWrapAnchor {
        let now = Self.now
        bindings = bindings.filter { $0.value.anchor.expiresAtUnixMs > now }
        guard AXIsProcessTrusted(), processID > 0, bindings.count < 24, Date() < deadline else { throw NativeLineWrapError.unavailable }
        let root = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(root, 0.08)
        guard let window = element(root, kAXFocusedWindowAttribute), let editor = element(root, kAXFocusedUIElementAttribute),
              let title = (attribute(window, kAXTitleAttribute) as? String).flatMap({ ApplicationMenu.boundedTitle($0, maxBytes: 256) }),
              eligible(editor, window: window, processID: processID) else { throw NativeLineWrapError.unavailable }
        let document = attribute(window, kAXDocumentAttribute) as? String
        let command = try menu(processID, deadline: deadline)
        let id = UUID()
        let sample = EditorLineLayout.sample(editor, window: window, matching: command.checked, salt: id)
        let anchor = NativeLineWrapAnchor(bindingID: id, processID: UInt32(processID), windowTitle: title,
                                         menuPath: command.path, before: command.checked, enabled: enabled,
                                         beforeLayout: sample?.1, expiresAtUnixMs: Self.now + 120_000)
        let binding = Binding(anchor: anchor, target: target, root: root, window: window, editor: editor,
                              document: document, sample: sample?.0)
        try validateEditor(binding, deadline: deadline)
        let refreshed = try menu(processID, deadline: deadline)
        guard refreshed.path == command.path, refreshed.checked == command.checked else {
            throw NativeLineWrapError.changed
        }
        bindings[id] = binding
        return anchor
    }

    func recheck(_ anchor: NativeLineWrapAnchor, target: Sage_Ipc_V2_ApplicationTarget,
                 processID: pid_t, deadline: Date) throws {
        let bound = try binding(anchor, target: target, processID: processID, attempted: false)
        _ = try preDispatch(bound, deadline: deadline)
        if anchor.before == anchor.enabled { bindings.removeValue(forKey: anchor.bindingID) }
    }

    func execute(_ anchor: NativeLineWrapAnchor, target: Sage_Ipc_V2_ApplicationTarget,
                 processID: pid_t, deadline: Date,
                 markDispatch: @escaping @MainActor @Sendable () throws -> Void) async throws {
        var bound = try binding(anchor, target: target, processID: processID, attempted: false)
        guard anchor.enabled != anchor.before, isForeground(processID) else { throw NativeLineWrapError.changed }
        let command = try preDispatch(bound, deadline: deadline)
        try ApplicationMenu.requireEnabledPress(command.container, deadline: deadline)
        guard AXUIElementPerformAction(command.container, kAXPressAction as CFString) == .success else {
            throw NativeLineWrapError.unavailable
        }
        var menuOpen = true
        defer { if menuOpen { _ = AXUIElementPerformAction(command.container, kAXCancelAction as CFString) } }
        let open = try menu(processID, deadline: deadline)
        guard open.path == anchor.menuPath, open.checked == anchor.before,
              CFEqual(open.container, command.container), isForeground(processID) else { throw NativeLineWrapError.changed }
        try validateWindow(bound, deadline: deadline)
        try ApplicationMenu.requireEnabledPress(open.item, deadline: deadline)
        bound.attempted = true
        bindings[anchor.bindingID] = bound
        try await markDispatch()
        try validateWindow(bound, deadline: deadline)
        guard isForeground(processID), try ApplicationMenu.checkmark(open.item, deadline: deadline) == anchor.before,
              AXUIElementPerformAction(open.item, kAXPressAction as CFString) == .success else {
            throw NativeLineWrapError.unverified
        }
        menuOpen = false
    }

    func observe(_ anchor: NativeLineWrapAnchor, target: Sage_Ipc_V2_ApplicationTarget,
                 processID: pid_t, deadline: Date) async throws -> NativeLineWrapReadback {
        let bound = try binding(anchor, target: target, processID: processID, attempted: true)
        let settle = min(deadline, Date().addingTimeInterval(1.8))
        repeat {
            try validateEditor(bound, deadline: deadline)
            let command = try menu(processID, deadline: deadline)
            guard command.path == anchor.menuPath else { throw NativeLineWrapError.changed }
            if command.checked == anchor.enabled {
                var layout: EditorLineWitness?
                if let sample = bound.sample, let before = anchor.beforeLayout,
                   let observed = EditorLineLayout.observe(sample, editor: bound.editor, window: bound.window),
                   observed.matchesScope(before), observed.wraps == anchor.enabled {
                    layout = observed
                }
                if layout != nil || bound.sample == nil || Date() >= settle {
                    try validateEditor(bound, deadline: deadline)
                    bindings.removeValue(forKey: anchor.bindingID)
                    return NativeLineWrapReadback(bindingID: anchor.bindingID, menuPath: command.path,
                                                 enabled: command.checked, layout: layout)
                }
            }
            try Task.checkCancellation()
            guard Date() < settle else { throw NativeLineWrapError.unverified }
            try await Task.sleep(for: .milliseconds(75))
        } while true
    }

    private func binding(_ anchor: NativeLineWrapAnchor, target: Sage_Ipc_V2_ApplicationTarget,
                         processID: pid_t, attempted: Bool) throws -> Binding {
        guard let known = bindings[anchor.bindingID], known.anchor == anchor, known.target == target,
              anchor.processID == UInt32(exactly: processID), known.attempted == attempted,
              anchor.expiresAtUnixMs > Self.now else { throw NativeLineWrapError.changed }
        return known
    }

    private func preDispatch(_ bound: Binding, deadline: Date) throws -> ApplicationMenu.CheckedCommand {
        try validateEditor(bound, deadline: deadline)
        let command = try menu(pid_t(bound.anchor.processID), deadline: deadline)
        guard command.path == bound.anchor.menuPath, command.checked == bound.anchor.before else { throw NativeLineWrapError.changed }
        if let sample = bound.sample, let before = bound.anchor.beforeLayout {
            guard let current = EditorLineLayout.observe(sample, editor: bound.editor, window: bound.window),
                  current.matchesScope(before), current.wraps == bound.anchor.before else { throw NativeLineWrapError.changed }
        }
        try validateEditor(bound, deadline: deadline)
        return command
    }

    private func menu(_ processID: pid_t, deadline: Date) throws -> ApplicationMenu.CheckedCommand {
        try ApplicationMenu.checkedCommand(processID: processID, deadline: min(deadline, Date().addingTimeInterval(1.25)),
                                           matching: Self.isWrapCommand)
    }

    private func validateWindow(_ bound: Binding, deadline: Date) throws {
        try Task.checkCancellation()
        guard Date() < deadline, bound.anchor.expiresAtUnixMs > Self.now, AXIsProcessTrusted(),
              let window = element(bound.root, kAXFocusedWindowAttribute), CFEqual(window, bound.window),
              (attribute(window, kAXDocumentAttribute) as? String) == bound.document,
              (attribute(window, kAXMinimizedAttribute) as? NSNumber)?.boolValue != true,
              (attribute(window, kAXTitleAttribute) as? String).flatMap({ ApplicationMenu.boundedTitle($0, maxBytes: 256) }) == bound.anchor.windowTitle else {
            throw NativeLineWrapError.changed
        }
    }

    private func validateEditor(_ bound: Binding, deadline: Date) throws {
        try validateWindow(bound, deadline: deadline)
        guard let editor = element(bound.root, kAXFocusedUIElementAttribute), CFEqual(editor, bound.editor),
              eligible(editor, window: bound.window, processID: pid_t(bound.anchor.processID)) else { throw NativeLineWrapError.changed }
    }

    private func eligible(_ editor: AXUIElement, window: AXUIElement, processID: pid_t) -> Bool {
        var owner: pid_t = 0
        guard AXUIElementGetPid(editor, &owner) == .success, owner == processID,
              attribute(editor, kAXRoleAttribute) as? String == kAXTextAreaRole,
              let owningWindow = element(editor, kAXWindowAttribute), CFEqual(owningWindow, window) else { return false }
        let subrole = (attribute(editor, kAXSubroleAttribute) as? String ?? "").lowercased()
        return !subrole.contains("secure") && !subrole.contains("password")
    }

    private func isForeground(_ processID: pid_t) -> Bool {
        let system = AXUIElementCreateSystemWide()
        AXUIElementSetMessagingTimeout(system, 0.08)
        guard let active = element(system, kAXFocusedApplicationAttribute) else { return false }
        var owner: pid_t = 0
        return AXUIElementGetPid(active, &owner) == .success && owner == processID
            && (attribute(active, kAXFrontmostAttribute) as? NSNumber)?.boolValue == true
    }

    private func element(_ item: AXUIElement, _ name: String) -> AXUIElement? {
        guard let value = attribute(item, name), CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        let result = value as! AXUIElement
        AXUIElementSetMessagingTimeout(result, 0.08)
        return result
    }

    private func attribute(_ item: AXUIElement, _ name: String) -> CFTypeRef? {
        var value: CFTypeRef?
        return AXUIElementCopyAttributeValue(item, name as CFString, &value) == .success ? value : nil
    }

    private static var now: Int64 { Int64(Date().timeIntervalSince1970 * 1_000) }
}
