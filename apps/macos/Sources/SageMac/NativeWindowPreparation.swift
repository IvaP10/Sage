import AppKit
import ApplicationServices
import CryptoKit
import Foundation

enum NativeWindowOperation: String, Codable, CaseIterable, Sendable {
    case minimize, restore
    var minimized: Bool { self == .minimize }
}
struct NativeWindowState: Codable, Equatable, Sendable { let minimized: Bool }
struct NativeWindowAnchor: Codable, Equatable, Sendable {
    let bindingID: String
    let processID: UInt32
    let windowID: String
    let windowTitle: String
    let operation: NativeWindowOperation
    let expiresAtUnixMs: Int64
    let requiresForeground: Bool
    let before: NativeWindowState
    let expected: NativeWindowState
    enum CodingKeys: String, CodingKey {
        case bindingID = "binding_id", processID = "process_id", windowID = "window_id", windowTitle = "window_title"
        case operation, expiresAtUnixMs = "expires_at_unix_ms", requiresForeground = "requires_foreground", before, expected
    }
    func confirms(_ state: NativeWindowState) -> Bool { expected.minimized == operation.minimized && state == expected }
}
struct NativeWindowPermit: Sendable {
    let anchor: NativeWindowAnchor
    private(set) var attempted = false
    func validate(processID: pid_t, anchor: NativeWindowAnchor, attempted: Bool, now: Date = Date()) throws {
        guard processID > 0, UInt32(exactly: processID) == self.anchor.processID,
              anchor == self.anchor, self.attempted == attempted,
              anchor.expiresAtUnixMs > Int64(now.timeIntervalSince1970 * 1000) else { throw NativeWindowError.changed }
    }
    mutating func consume(processID: pid_t, anchor: NativeWindowAnchor) throws {
        try validate(processID: processID, anchor: anchor, attempted: false)
        attempted = true
    }
}
enum NativeWindowError: LocalizedError {
    case permission, unavailable, ambiguous, changed, unverified
    var errorDescription: String? {
        switch self {
        case .permission: "Enable Accessibility for Sage before controlling application windows."
        case .unavailable: "The application does not expose a writable standard window."
        case .ambiguous: "Specify one exact window title; the requested window is ambiguous."
        case .changed: "The prepared process, window, title or minimized state changed."
        case .unverified: "The window operation was attempted, but its result could not be verified."
        }
    }
}

enum NativeWindowReadbackPolicy {
    static func deadline(request: Date, now: Date = Date()) -> Date {
        min(request, now.addingTimeInterval(0.75))
    }
    static func isTransient(_ status: AXError) -> Bool { status == .cannotComplete }
}

enum NativeFolderReadbackPolicy {
    static func matches(document: String, expected: URL) -> Bool {
        guard document.utf8.count <= 4096, let observed = URL(string: document),
              observed.isFileURL, observed.user == nil, observed.password == nil,
              observed.port == nil, observed.query == nil, observed.fragment == nil,
              observed.host == nil || observed.host == "" || observed.host == "localhost" else { return false }
        return observed.resolvingSymlinksInPath().standardizedFileURL.path
            == expected.resolvingSymlinksInPath().standardizedFileURL.path
    }
}

/// Uses an exact retained AX window. No activation, global keys, coordinates,
/// menu dispatch, document changes or application closure is exposed.
actor NativeWindowPreparation {
    private struct Snapshot { let window: AXUIElement; let title: String; let context: String; let state: NativeWindowState }
    private struct Binding { var permit: NativeWindowPermit; let window: AXUIElement; let context: String; let focused: Bool }
    private var bindings: [String: Binding] = [:]
    private var expiryTasks: [String: Task<Void,Never>] = [:]
    private var queryDeadline: ContinuousClock.Instant?
    private var transientQueryFailure = false

    /// Read only the focused window's location, never folder contents. A
    /// running Finder or a successful launch response is insufficient.
    func observeFolder(processID: pid_t, expected: URL, deadline: Date) async throws -> String {
        try await observeDocument(processID: processID, deadline: deadline) { document in
            guard NativeFolderReadbackPolicy.matches(document: document, expected: expected) else { return nil }
            return Self.digest(expected.resolvingSymlinksInPath().standardizedFileURL.absoluteString)
        }
    }

    func observeLocalItem(processID: pid_t, expected: URL, deadline: Date) async throws -> String {
        try await observeDocument(processID: processID, deadline: deadline) {
            LocalItemOpening.documentPathDigest($0, expected: expected)
        }
    }

    private func observeDocument(processID: pid_t, deadline: Date,
                                 match: @Sendable (String) -> String?) async throws -> String {
        let until = min(deadline, Date().addingTimeInterval(2))
        repeat {
            try Task.checkCancellation()
            guard Date() < until else { throw NativeWindowError.unverified }
            do { return try documentSnapshot(processID: processID, match: match) }
            catch NativeWindowError.unverified {
                // A newly opened Finder window can appear after launch returns.
                // Retry only bounded reads; never repeat the open operation.
                guard Date() < until else { throw NativeWindowError.unverified }
                try await Task.sleep(for: .milliseconds(25))
            }
        } while true
    }

    private func documentSnapshot(processID: pid_t, match: (String) -> String?) throws -> String {
        try requirePermission()
        queryDeadline = ContinuousClock().now.advanced(by: .milliseconds(200))
        defer { queryDeadline = nil }
        let app = AXUIElementCreateApplication(processID)
        guard processID > 0, let window = element(kAXFocusedWindowAttribute, from: app),
              let windows = attribute(kAXWindowsAttribute, from: app) as? [AXUIElement],
              windows.count <= 64, windows.contains(where: { CFEqual($0, window) }),
              string(kAXRoleAttribute, from: window) == (kAXWindowRole as String),
              string(kAXSubroleAttribute, from: window) == (kAXStandardWindowSubrole as String),
              let minimized = attribute(kAXMinimizedAttribute, from: window) as? NSNumber,
              CFGetTypeID(minimized) == CFBooleanGetTypeID(), !minimized.boolValue,
              let document = windowDocument(window), let digest = match(document) else {
            throw NativeWindowError.unverified
        }
        var owner: pid_t = 0
        guard AXUIElementGetPid(window, &owner) == .success, owner == processID,
              let focused = element(kAXFocusedWindowAttribute, from: app), CFEqual(focused, window),
              windowDocument(window) == document else {
            throw NativeWindowError.changed
        }
        return digest
    }

    private func windowDocument(_ window: AXUIElement) -> String? {
        let value = attribute(kAXDocumentAttribute, from: window)
        return (value as? URL)?.absoluteString ?? (value as? String)
    }

    func prepare(processID: pid_t, operation: NativeWindowOperation, windowTitle: String?, requiresForeground: Bool) throws -> NativeWindowAnchor {
        try requirePermission()
        queryDeadline = ContinuousClock().now.advanced(by: .milliseconds(200))
        defer { queryDeadline = nil }
        let app = AXUIElementCreateApplication(processID)
        guard processID > 0, let windows = attribute(kAXWindowsAttribute, from: app) as? [AXUIElement], windows.count <= 64 else { throw NativeWindowError.unavailable }
        let candidates = windows.filter { string(kAXSubroleAttribute, from: $0) == (kAXStandardWindowSubrole as String) }
        let selectedWindow: AXUIElement
        var focused = false
        if let windowTitle {
            let matches = candidates.filter { string(kAXTitleAttribute,from:$0) == windowTitle }
            guard matches.count == 1, let match = matches.first else { throw NativeWindowError.ambiguous }
            selectedWindow = match
        } else if operation == .restore {
            let minimized = try candidates.filter { window in
                guard let value = attribute(kAXMinimizedAttribute,from:window) as? NSNumber,CFGetTypeID(value)==CFBooleanGetTypeID() else {throw NativeWindowError.ambiguous}
                return value.boolValue
            }
            let matches = minimized.isEmpty ? candidates : minimized
            guard matches.count == 1, let match = matches.first else { throw NativeWindowError.ambiguous }
            selectedWindow = match
        } else if let current = element(kAXFocusedWindowAttribute, from: app),
                  let match = candidates.first(where: { CFEqual($0, current) }) {
            selectedWindow = match
            focused = true
        } else {
            guard candidates.count == 1, let match = candidates.first else { throw NativeWindowError.ambiguous }
            selectedWindow = match
        }
        let selected = try snapshot(selectedWindow,processID:processID)
        for id in bindings.compactMap({ $0.value.permit.anchor.expiresAtUnixMs <= Int64(Date().timeIntervalSince1970 * 1000) ? $0.key : nil }) { expire(id) }
        guard bindings.count < 64 else { throw NativeWindowError.unavailable }
        let id = UUID().uuidString.lowercased()
        let anchor = NativeWindowAnchor(bindingID: id, processID: UInt32(processID), windowID: Self.digest(id + "|" + selected.context), windowTitle: selected.title,
            operation: operation, expiresAtUnixMs: Int64(Date().addingTimeInterval(120).timeIntervalSince1970 * 1000), requiresForeground: requiresForeground,
            before: selected.state, expected: NativeWindowState(minimized: operation.minimized))
        bindings[id] = Binding(permit: NativeWindowPermit(anchor: anchor), window: selected.window, context: selected.context, focused: focused && requiresForeground)
        expiryTasks[id] = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(120)) } catch { return }
            await self?.expire(id)
        }
        return anchor
    }
    func refresh(processID: pid_t, anchor: NativeWindowAnchor) throws -> NativeWindowAnchor {
        try requirePermission()
        guard let binding = bindings[anchor.bindingID] else { throw NativeWindowError.changed }
        try binding.permit.validate(processID: processID, anchor: anchor, attempted: false)
        _ = try revalidate(binding, processID: processID, before: true)
        return anchor
    }
    func execute(processID: pid_t, anchor: NativeWindowAnchor, deadline: Date) throws -> Bool {
        try requirePermission()
        guard var binding = bindings[anchor.bindingID] else { throw NativeWindowError.changed }
        try binding.permit.consume(processID: processID, anchor: anchor)
        bindings[anchor.bindingID] = binding
        let current = try revalidate(binding, processID: processID, before: true)
        try Task.checkCancellation()
        guard deadline > Date() else { throw NativeWindowError.changed }
        if current.state == anchor.expected { return false }
        let result = AXUIElementSetAttributeValue(binding.window, kAXMinimizedAttribute as CFString, anchor.expected.minimized ? kCFBooleanTrue : kCFBooleanFalse)
        guard result == .success else { throw NativeWindowError.unavailable }
        return true
    }
    func read(processID: pid_t, anchor: NativeWindowAnchor, deadline: Date) async throws -> NativeWindowState {
        try requirePermission()
        guard let binding = bindings[anchor.bindingID] else { throw NativeWindowError.changed }
        try binding.permit.validate(processID: processID, anchor: anchor, attempted: true)
        let until = NativeWindowReadbackPolicy.deadline(request: deadline)
        repeat {
            guard Date() < until else { throw NativeWindowError.unverified }
            try binding.permit.validate(processID: processID, anchor: anchor, attempted: true)
            do {
                let current = try revalidate(binding, processID: processID, before: false, deadline: until)
                if anchor.confirms(current.state) { return current.state }
            } catch {
                // Window animations can briefly stop AX replies. Only reads
                // are retried; every attempt rechecks the retained window,
                // process, context and state. Writes remain one-use.
                guard transientQueryFailure else { throw error }
            }
            guard Date() < until else { throw NativeWindowError.unverified }
            try await Task.sleep(for: .milliseconds(10))
        } while true
    }
    private func revalidate(_ binding: Binding, processID: pid_t, before: Bool, deadline: Date? = nil) throws -> Snapshot {
        transientQueryFailure = false
        let remaining = min(0.15, deadline?.timeIntervalSinceNow ?? 0.15)
        guard remaining > 0 else { transientQueryFailure = true; throw NativeWindowError.unverified }
        queryDeadline = ContinuousClock().now.advanced(by: .seconds(remaining))
        defer { queryDeadline = nil }
        let app = AXUIElementCreateApplication(processID)
        guard let windows = attribute(kAXWindowsAttribute, from: app) as? [AXUIElement], windows.count <= 64,
              windows.contains(where: { CFEqual($0,binding.window) }) else { throw NativeWindowError.changed }
        let current = try snapshot(binding.window, processID: processID)
        guard current.context == binding.context else { throw NativeWindowError.changed }
        if before {
            guard current.state == binding.permit.anchor.before else { throw NativeWindowError.changed }
            if binding.focused {
                guard let focused = element(kAXFocusedWindowAttribute, from: app), CFEqual(focused,binding.window) else { throw NativeWindowError.changed }
            }
        }
        return current
    }
    private func snapshot(_ window: AXUIElement, processID: pid_t) throws -> Snapshot {
        try Task.checkCancellation()
        var owner: pid_t = 0
        guard AXUIElementGetPid(window,&owner) == .success, owner == processID,
              string(kAXRoleAttribute,from:window) == (kAXWindowRole as String),
              string(kAXSubroleAttribute,from:window) == (kAXStandardWindowSubrole as String),
              let minimized = attribute(kAXMinimizedAttribute,from:window) as? NSNumber,
              CFGetTypeID(minimized) == CFBooleanGetTypeID() else { throw NativeWindowError.unavailable }
        var writable = DarwinBoolean(false)
        guard configureQuery(window) else { throw NativeWindowError.unavailable }
        let status = AXUIElementIsAttributeSettable(window,kAXMinimizedAttribute as CFString,&writable)
        if NativeWindowReadbackPolicy.isTransient(status) { transientQueryFailure = true }
        guard status == .success, writable.boolValue else { throw NativeWindowError.unavailable }
        let title = string(kAXTitleAttribute,from:window) ?? ""
        let document = string(kAXDocumentAttribute,from:window) ?? ""
        guard title.utf8.count <= 512, document.utf8.count <= 4096,
              !title.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains), !document.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else { throw NativeWindowError.unavailable }
        return Snapshot(window:window,title:title,context:Self.digest(title+"\u{1f}"+document),state:NativeWindowState(minimized:minimized.boolValue))
    }
    private func requirePermission() throws { guard AXIsProcessTrusted() else { throw NativeWindowError.permission } }
    private func configureQuery(_ element: AXUIElement) -> Bool {
        var timeout: Double = 0.05
        if let deadline = queryDeadline {
            let now = ContinuousClock().now
            guard now < deadline else { transientQueryFailure = true; return false }
            let remaining = now.duration(to: deadline).components
            timeout = min(timeout, Double(remaining.seconds) + Double(remaining.attoseconds) / 1e18)
        }
        AXUIElementSetMessagingTimeout(element, Float(timeout))
        return true
    }
    private func attribute(_ name: String,from element: AXUIElement)->CFTypeRef? {
        guard configureQuery(element) else { return nil }
        var value:CFTypeRef?
        let status = AXUIElementCopyAttributeValue(element,name as CFString,&value)
        if NativeWindowReadbackPolicy.isTransient(status) { transientQueryFailure = true }
        return status == .success ? value : nil
    }
    private func string(_ name:String,from element:AXUIElement)->String? {
        let value=attribute(name,from:element)
        return (value as? String) ?? (value as? URL)?.absoluteString
    }
    private func element(_ name:String,from element:AXUIElement)->AXUIElement? {
        guard let value=attribute(name,from:element),CFGetTypeID(value)==AXUIElementGetTypeID() else {return nil}
        return unsafeDowncast(value,to:AXUIElement.self)
    }
    private static func digest(_ value:String)->String {SHA256.hash(data:Data(value.utf8)).map{String(format:"%02x",$0)}.joined()}
    private func expire(_ id:String) {bindings.removeValue(forKey:id);expiryTasks.removeValue(forKey:id)?.cancel()}
}
