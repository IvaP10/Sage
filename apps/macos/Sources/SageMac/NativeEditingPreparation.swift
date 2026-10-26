import AppKit
import ApplicationServices
import CryptoKit
import Foundation

enum NativeEditingOperation: String, Codable, CaseIterable, Sendable {
    case copy, paste, selectAll = "select_all", undo, redo, save

    var menuTitle: String { self == .save ? "file" : "edit" }

    func matchesMenu(character: String, modifiers: UInt32) -> Bool {
        let character = character.lowercased()
        switch self {
        case .copy: return character == "c" && modifiers == 0
        case .paste: return character == "v" && modifiers == 0
        case .selectAll: return character == "a" && modifiers == 0
        case .undo: return character == "z" && modifiers == 0
        case .redo: return (character == "z" && modifiers == AXMenuItemModifiers.shift.rawValue) || (character == "y" && modifiers == 0)
        case .save: return character == "s" && modifiers == 0
        }
    }

    func matchesTitle(_ title: String) -> Bool {
        let title = title.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        switch self {
        case .copy: return ["copy", "copy text"].contains(title)
        case .paste: return title == "paste"
        case .selectAll: return title == "select all"
        case .undo: return title == "undo" || title.hasPrefix("undo ")
        case .redo: return title == "redo" || title.hasPrefix("redo ")
        case .save: return ["save", "save…", "save...", "save document"].contains(title)
        }
    }
}

struct NativeEditingState: Codable, Equatable, Sendable {
    var valueSHA256: String?
    var selectionLocation: UInt64?
    var selectionLength: UInt64?
    var clipboardSHA256: String?
    var clipboardChangeCount: Int64?
    var documentURL: String?
    var documentEdited: Bool?

    enum CodingKeys: String, CodingKey {
        case valueSHA256 = "value_sha256", selectionLocation = "selection_location", selectionLength = "selection_length"
        case clipboardSHA256 = "clipboard_sha256", clipboardChangeCount = "clipboard_change_count"
        case documentURL = "document_url", documentEdited = "document_edited"
    }
    func fieldMatches(_ other: Self) -> Bool {
        valueSHA256 != nil && selectionLocation != nil && selectionLength != nil
            && valueSHA256 == other.valueSHA256 && selectionLocation == other.selectionLocation && selectionLength == other.selectionLength
    }
}

struct NativeEditingAnchor: Codable, Equatable, Sendable {
    let bindingID: String
    let processID: UInt32
    let windowID: String
    let windowTitle: String
    let controlID: String
    let label: String
    let operation: NativeEditingOperation
    let fieldUTF16Length: UInt64
    let expiresAtUnixMs: Int64
    let before: NativeEditingState
    let expected: NativeEditingState

    enum CodingKeys: String, CodingKey {
        case bindingID = "binding_id", processID = "process_id", windowID = "window_id", windowTitle = "window_title"
        case controlID = "control_id", label, operation, fieldUTF16Length = "field_utf16_length", expiresAtUnixMs = "expires_at_unix_ms", before, expected
    }
    func confirms(_ state: NativeEditingState) -> Bool {
        switch operation {
        case .copy:
            return state.fieldMatches(expected) && state.clipboardSHA256 == expected.clipboardSHA256
                && (state.clipboardChangeCount ?? -1) > (before.clipboardChangeCount ?? Int64.max)
        case .paste:
            return state.fieldMatches(expected) && state.clipboardSHA256 == before.clipboardSHA256 && state.clipboardChangeCount == before.clipboardChangeCount
        case .selectAll: return state.fieldMatches(expected)
        case .undo, .redo:
            return state.valueSHA256 != nil && state.selectionLocation != nil && state.selectionLength != nil
                && state.valueSHA256 != before.valueSHA256
        case .save: return state.documentURL == before.documentURL && state.documentEdited == false
        }
    }
}

struct NativeEditingPermit: Sendable {
    let anchor: NativeEditingAnchor
    private(set) var attempted = false

    func validate(processID: pid_t, anchor: NativeEditingAnchor, operation: NativeEditingOperation, attempted: Bool, now: Date = Date()) throws {
        guard processID > 0, UInt32(exactly: processID) == self.anchor.processID,
              self.anchor == anchor, operation == anchor.operation, self.attempted == attempted,
              anchor.expiresAtUnixMs > Int64(now.timeIntervalSince1970 * 1000) else { throw NativeEditingError.changed }
    }
    mutating func consume(processID: pid_t, anchor: NativeEditingAnchor, now: Date = Date()) throws {
        try validate(processID: processID, anchor: anchor, operation: anchor.operation, attempted: false, now: now)
        attempted = true
    }
}

enum NativeEditingError: LocalizedError {
    case permission, unavailable, changed, clipboard, document, ambiguous, unverified, foreground
    case menuInvocation(Int32)
    var errorDescription: String? {
        switch self {
        case .permission: "Enable Accessibility for Sage before using standard editing operations."
        case .unavailable: "The current field or standard editing menu operation is unavailable."
        case .changed: "The prepared application, document, field, selection or clipboard changed."
        case .clipboard: "The operation needs nonempty clipboard text of at most 4 KiB."
        case .document: "Save needs a current file document with an observable saved state. Choose a file name and destination for an untitled document first."
        case .ambiguous: "The application does not expose one unambiguous standard editing menu action within the inspection bounds."
        case .unverified: "The standard editing operation was attempted, but its result could not be independently verified."
        case .foreground: "The prepared editing application is not the current foreground application."
        case .menuInvocation(let code): "The standard editing menu could not be invoked (Accessibility error \(code))."
        }
    }
}

/// Only typed standard menu operations are exposed. AX objects and clipboard
/// contents remain in this actor; Core receives hashes and bounded identity.
actor NativeEditingPreparation {
    private struct PreparedMenu {
        let item: AXUIElement
        let container: AXUIElement
    }
    private struct Snapshot {
        let window: AXUIElement
        let field: AXUIElement?
        let context: String
        let title: String
        let label: String
        let text: String?
        let selection: CFRange?
        var state: NativeEditingState
    }
    private struct Binding {
        var permit: NativeEditingPermit
        let window: AXUIElement
        let field: AXUIElement?
        let context: String
        let menu: PreparedMenu?
    }
    private var bindings: [String: Binding] = [:]
    private var expiryTasks: [String: Task<Void, Never>] = [:]
    private var queryDeadline: ContinuousClock.Instant?

    static func digest(_ text: String) -> String { SHA256.hash(data: Data(text.utf8)).map { String(format: "%02x", $0) }.joined() }

    static func selectedText(_ text: String, range: CFRange) throws -> String {
        let source = text as NSString
        guard range.location >= 0, range.length > 0, range.location <= source.length, range.length <= source.length - range.location else { throw NativeEditingError.unavailable }
        for boundary in [range.location, range.location + range.length] where boundary > 0 && boundary < source.length {
            guard !(0xD800...0xDBFF).contains(source.character(at: boundary - 1)) || !(0xDC00...0xDFFF).contains(source.character(at: boundary)) else { throw NativeEditingError.unavailable }
        }
        let result = source.substring(with: NSRange(location: range.location, length: range.length))
        guard result.utf8.count <= 4_096, !result.contains("\0") else { throw NativeEditingError.clipboard }
        return result
    }

    func prepare(processID: pid_t, operation: NativeEditingOperation) throws -> NativeEditingAnchor {
        try requirePermission()
        let snapshot = try snapshot(processID: processID, operation: operation, after: false)
        var expected = snapshot.state
        switch operation {
        case .copy:
            guard let text = snapshot.text, let range = snapshot.selection else { throw NativeEditingError.unavailable }
            expected.clipboardSHA256 = Self.digest(try Self.selectedText(text, range: range))
            expected.clipboardChangeCount = nil
        case .paste:
            guard let text = snapshot.text, let range = snapshot.selection else { throw NativeEditingError.unavailable }
            let clipboard = try clipboardText()
            guard Self.digest(clipboard) == snapshot.state.clipboardSHA256 else { throw NativeEditingError.changed }
            let plan = try NativeTextEntryPreparation.insertionPlan(original: text, selection: range, text: clipboard)
            expected.valueSHA256 = Self.digest(plan.updated)
            expected.selectionLocation = plan.caret
            expected.selectionLength = 0
        case .selectAll:
            expected.selectionLocation = 0
            expected.selectionLength = UInt64((snapshot.text! as NSString).length)
        case .undo, .redo: expected = NativeEditingState()
        case .save: expected.documentEdited = false
        }
        let alreadySaved = operation == .save && snapshot.state.documentEdited == false
        let menu = alreadySaved ? nil : try standardMenu(processID: processID, operation: operation)
        for id in bindings.compactMap({ $0.value.permit.anchor.expiresAtUnixMs <= Int64(Date().timeIntervalSince1970 * 1000) ? $0.key : nil }) { expire(id) }
        guard bindings.count < 64 else { throw NativeEditingError.unavailable }
        let id = UUID().uuidString.lowercased()
        let anchor = NativeEditingAnchor(
            bindingID: id, processID: UInt32(processID), windowID: Self.digest("\(id)|\(snapshot.context)"), windowTitle: snapshot.title,
            controlID: Self.digest("\(id)|\(snapshot.label)|\(snapshot.context)"), label: snapshot.label, operation: operation,
            fieldUTF16Length: UInt64((snapshot.text as NSString?)?.length ?? 0), expiresAtUnixMs: Int64(Date().addingTimeInterval(120).timeIntervalSince1970 * 1000),
            before: snapshot.state, expected: expected
        )
        bindings[id] = Binding(permit: NativeEditingPermit(anchor: anchor), window: snapshot.window, field: snapshot.field, context: snapshot.context, menu: menu)
        expiryTasks[id] = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(120)) } catch { return }
            await self?.expire(id)
        }
        return anchor
    }

    func refresh(processID: pid_t, anchor: NativeEditingAnchor, operation: NativeEditingOperation) throws -> NativeEditingAnchor {
        try requirePermission()
        guard let binding = bindings[anchor.bindingID] else { throw NativeEditingError.changed }
        try binding.permit.validate(processID: processID, anchor: anchor, operation: operation, attempted: false)
        try revalidate(binding, processID: processID, before: true)
        return anchor
    }

    func execute(processID: pid_t, anchor: NativeEditingAnchor, deadline: Date) async throws -> Bool {
        try requirePermission()
        guard var binding = bindings[anchor.bindingID] else { throw NativeEditingError.changed }
        try binding.permit.consume(processID: processID, anchor: anchor)
        bindings[anchor.bindingID] = binding
        let foregroundID = await MainActor.run { NSWorkspace.shared.frontmostApplication?.processIdentifier }
        guard foregroundID == processID, isForeground(processID) else { throw NativeEditingError.foreground }
        try revalidate(binding, processID: processID, before: true)
        try Task.checkCancellation()
        guard deadline > Date() else { throw NativeEditingError.changed }
        if anchor.operation == .save && anchor.before.documentEdited == false { return false }
        guard let menu = binding.menu else { throw NativeEditingError.unavailable }
        // Cocoa validates dynamic items, including Undo/Redo, when their menu
        // opens. Refresh that state only after the approved app is foreground.
        let opened = AXUIElementPerformAction(menu.container, kAXPressAction as CFString)
        guard opened == .success else { throw NativeEditingError.menuInvocation(opened.rawValue) }
        var menuOpen = true
        defer { if menuOpen { _ = AXUIElementPerformAction(menu.item, kAXCancelAction as CFString) } }
        try revalidate(binding, processID: processID, before: true)
        try Task.checkCancellation()
        guard deadline > Date(), isForeground(processID) else { throw NativeEditingError.changed }
        try requireMenu(menu.item, operation: anchor.operation, requiresEnabled: true)
        let result = AXUIElementPerformAction(menu.item, kAXPressAction as CFString)
        guard result == .success else { throw NativeEditingError.menuInvocation(result.rawValue) }
        menuOpen = false
        return true
    }

    func read(processID: pid_t, anchor: NativeEditingAnchor, deadline: Date) async throws -> NativeEditingState {
        try requirePermission()
        guard let binding = bindings[anchor.bindingID] else { throw NativeEditingError.changed }
        try binding.permit.validate(processID: processID, anchor: anchor, operation: anchor.operation, attempted: true)
        let limit = min(deadline, Date().addingTimeInterval(0.3))
        repeat {
            try Task.checkCancellation()
            let current = try revalidate(binding, processID: processID, before: false)
            if anchor.confirms(current.state) { return current.state }
            guard Date() < limit else { throw NativeEditingError.unverified }
            try await Task.sleep(for: .milliseconds(10))
        } while true
    }

    @discardableResult
    private func revalidate(_ binding: Binding, processID: pid_t, before: Bool) throws -> Snapshot {
        let anchor = binding.permit.anchor
        let current = try snapshot(processID: processID, operation: anchor.operation, after: !before)
        guard CFEqual(current.window, binding.window), current.context == binding.context,
              (current.field == nil && binding.field == nil) || (current.field != nil && binding.field != nil && CFEqual(current.field!, binding.field!)) else { throw NativeEditingError.changed }
        if before {
            guard current.state == anchor.before else { throw NativeEditingError.changed }
            if let menu = binding.menu { try requireMenu(menu.item, operation: anchor.operation, requiresEnabled: false) }
        }
        return current
    }

    private func snapshot(processID: pid_t, operation: NativeEditingOperation, after: Bool) throws -> Snapshot {
        try Task.checkCancellation()
        queryDeadline = ContinuousClock().now.advanced(by: .milliseconds(200))
        defer { queryDeadline = nil }
        let app = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(app, 0.05)
        guard let window = element(kAXFocusedWindowAttribute, from: app), (attribute(kAXMinimizedAttribute, from: window) as? NSNumber)?.boolValue != true else { throw NativeEditingError.changed }
        let title = string(kAXTitleAttribute, from: window) ?? ""
        let document = string(kAXDocumentAttribute, from: window) ?? ""
        guard title.utf8.count <= 512, document.utf8.count <= 4096,
              !title.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains), !document.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else { throw NativeEditingError.unavailable }
        if operation == .save {
            guard let url = URL(string: document), url.isFileURL, url.query == nil, url.fragment == nil,
                  let file = try? url.resourceValues(forKeys: [.isRegularFileKey, .isSymbolicLinkKey]),
                  file.isRegularFile == true, file.isSymbolicLink == false,
                  let edited = documentEdited(window) else { throw NativeEditingError.document }
            return Snapshot(window: window, field: nil, context: Self.digest(document), title: title, label: title.isEmpty ? "Current document" : title, text: nil, selection: nil, state: NativeEditingState(documentURL: document, documentEdited: edited))
        }
        guard let field = element(kAXFocusedUIElementAttribute, from: app), pid(field) == processID,
              let ownerWindow = element(kAXWindowAttribute, from: field), CFEqual(ownerWindow, window),
              let role = string(kAXRoleAttribute, from: field) else { throw NativeEditingError.unavailable }
        let rawLabel = [string(kAXTitleAttribute, from: field), string(kAXDescriptionAttribute, from: field), string(kAXPlaceholderValueAttribute, from: field)].compactMap { $0 }.first { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }
        let label = rawLabel ?? "Focused text field"
        guard label.utf8.count <= 256, !label.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains),
              NativeTextEntryPreparation.canTypeText(role: role, subrole: string(kAXSubroleAttribute, from: field), protected: (attribute("AXProtectedContent", from: field) as? NSNumber)?.boolValue == true, label: label),
              (attribute(kAXEnabledAttribute, from: field) as? NSNumber)?.boolValue != false,
              let text = string(kAXValueAttribute, from: field), text.utf8.count <= 1_048_576,
              let rangeValue = attribute(kAXSelectedTextRangeAttribute, from: field), CFGetTypeID(rangeValue) == AXValueGetTypeID() else { throw NativeEditingError.unavailable }
        var range = CFRange()
        guard AXValueGetValue(unsafeDowncast(rangeValue, to: AXValue.self), .cfRange, &range), range.location >= 0, range.length >= 0,
              range.location <= (text as NSString).length, range.length <= (text as NSString).length - range.location else { throw NativeEditingError.unavailable }
        var state = NativeEditingState(valueSHA256: Self.digest(text), selectionLocation: UInt64(range.location), selectionLength: UInt64(range.length))
        if operation == .copy || operation == .paste {
            let count = NSPasteboard.general.changeCount
            if operation == .paste || after { state.clipboardSHA256 = Self.digest(try clipboardText()) }
            guard NSPasteboard.general.changeCount == count else { throw NativeEditingError.changed }
            state.clipboardChangeCount = Int64(count)
        }
        return Snapshot(window: window, field: field, context: Self.digest(title + "\u{1f}" + document), title: title, label: label, text: text, selection: range, state: state)
    }

    private func clipboardText() throws -> String {
        guard let text = NSPasteboard.general.string(forType: .string), !text.isEmpty, text.utf8.count <= 4_096, !text.contains("\0") else { throw NativeEditingError.clipboard }
        return text
    }

    private func documentEdited(_ window: AXUIElement) -> Bool? {
        // Cocoa can expose the document's edited flag on its close button.
        // A missing flag never implies a saved document.
        let sources = [window, element(kAXCloseButtonAttribute, from: window)].compactMap { $0 }
        let flags = sources.compactMap { source -> Bool? in
            guard let value = attribute(kAXEditedAttribute, from: source) as? NSNumber,
                  CFGetTypeID(value) == CFBooleanGetTypeID() else { return nil }
            return value.boolValue
        }
        guard let first = flags.first, flags.allSatisfy({ $0 == first }) else { return nil }
        return first
    }

    private func standardMenu(processID: pid_t, operation: NativeEditingOperation) throws -> PreparedMenu {
        let app = AXUIElementCreateApplication(processID)
        guard let bar = element(kAXMenuBarAttribute, from: app) else { throw NativeEditingError.unavailable }
        let clock = ContinuousClock()
        let deadline = clock.now.advanced(by: .milliseconds(250))
        queryDeadline = deadline
        defer { queryDeadline = nil }
        guard let topLevel = attribute(kAXChildrenAttribute, from: bar) as? [AXUIElement], topLevel.count <= 64 else { throw NativeEditingError.ambiguous }
        let containers = topLevel.filter { item in
            guard let values = attributes([kAXRoleAttribute, kAXTitleAttribute], from: item) else { return false }
            return (values[0] as? String) == (kAXMenuBarItemRole as String)
                && (values[1] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() == operation.menuTitle
        }
        guard containers.count == 1 else { throw NativeEditingError.ambiguous }
        // Standard editing actions are direct items of Edit or File. Inspect
        // that menu only, without walking unrelated dynamic menus or submenus.
        var queue = [(containers[0], 0)], index = 0, matches: [AXUIElement] = []
        while index < queue.count {
            try Task.checkCancellation()
            guard index < 256, clock.now < deadline else { throw NativeEditingError.ambiguous }
            let (item, depth) = queue[index]; index += 1
            guard let values = menuAttributes(item) else { throw NativeEditingError.ambiguous }
            if matchesMenu(values, operation: operation, requiresEnabled: false) { matches.append(item) }
            if depth < 2, let children = values[5] as? [AXUIElement] {
                guard queue.count + children.count <= 256 else { throw NativeEditingError.ambiguous }
                queue.append(contentsOf: children.map { ($0, depth + 1) })
            }
        }
        guard matches.count == 1, let menu = matches.first else { throw NativeEditingError.ambiguous }
        try requireMenu(menu, operation: operation, requiresEnabled: false)
        return PreparedMenu(item: menu, container: containers[0])
    }

    private func requireMenu(_ menu: AXUIElement, operation: NativeEditingOperation, requiresEnabled: Bool) throws {
        guard let values = menuAttributes(menu), matchesMenu(values, operation: operation, requiresEnabled: requiresEnabled) else { throw NativeEditingError.changed }
    }

    private func menuAttributes(_ item: AXUIElement) -> [Any]? {
        attributes([kAXRoleAttribute, kAXMenuItemCmdCharAttribute, kAXTitleAttribute, kAXMenuItemCmdModifiersAttribute, kAXEnabledAttribute, kAXChildrenAttribute], from: item)
    }

    private func matchesMenu(_ values: [Any], operation: NativeEditingOperation, requiresEnabled: Bool) -> Bool {
        guard (values[0] as? String) == (kAXMenuItemRole as String),
              let character = values[1] as? String, let title = values[2] as? String, operation.matchesTitle(title),
              let modifiers = values[3] as? NSNumber,
              let mask = UInt32(exactly: modifiers.int64Value), operation.matchesMenu(character: character, modifiers: mask) else { return false }
        return !requiresEnabled || (values[4] as? NSNumber)?.boolValue == true
    }

    private func requirePermission() throws { guard AXIsProcessTrusted() else { throw NativeEditingError.permission } }
    private func isForeground(_ processID: pid_t) -> Bool {
        // Workspace and per-app AX state can remain stale behind the lock
        // screen. A fresh system-wide focused application is also required.
        let system = AXUIElementCreateSystemWide()
        guard let focused = element(kAXFocusedApplicationAttribute, from: system), pid(focused) == processID else { return false }
        return (attribute(kAXFrontmostAttribute, from: AXUIElementCreateApplication(processID)) as? NSNumber)?.boolValue == true
    }
    private func queryTimeout() -> Float? {
        var timeout: Float = 0.05
        if let deadline = queryDeadline {
            let now = ContinuousClock().now
            guard now < deadline else { return nil }
            let remaining = now.duration(to: deadline).components
            timeout = Float(min(0.05, Double(remaining.seconds) + Double(remaining.attoseconds) / 1e18))
        }
        return timeout
    }
    private func attributes(_ names: [String], from element: AXUIElement) -> [Any]? {
        guard let timeout = queryTimeout() else { return nil }
        AXUIElementSetMessagingTimeout(element, timeout)
        var values: CFArray?
        guard AXUIElementCopyMultipleAttributeValues(element, names as CFArray, [], &values) == .success,
              let result = values as? [Any], result.count == names.count else { return nil }
        return result
    }
    private func attribute(_ name: String, from element: AXUIElement) -> CFTypeRef? {
        guard let timeout = queryTimeout() else { return nil }
        AXUIElementSetMessagingTimeout(element, timeout)
        var result: CFTypeRef?
        return AXUIElementCopyAttributeValue(element, name as CFString, &result) == .success ? result : nil
    }
    private func string(_ name: String, from element: AXUIElement) -> String? {
        let value = attribute(name, from: element)
        if let text = value as? String { return text }
        return (value as? URL)?.absoluteString
    }
    private func element(_ name: String, from parent: AXUIElement) -> AXUIElement? {
        guard let value = attribute(name, from: parent), CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        return unsafeDowncast(value, to: AXUIElement.self)
    }
    private func pid(_ element: AXUIElement) -> pid_t { var result: pid_t = 0; _ = AXUIElementGetPid(element, &result); return result }
    private func expire(_ id: String) { bindings.removeValue(forKey: id); expiryTasks.removeValue(forKey: id)?.cancel() }
}
