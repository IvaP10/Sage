import ApplicationServices
import Foundation

enum ApplicationMenu {
    static let feature = "application_menu_observation_v1"
    static let operation = "read_application_menu"

    struct Entry: Encodable {
        let path: [String]
        let enabled: Bool?
    }

    struct Snapshot: Encodable {
        let entries: [Entry]
        let truncated: Bool
    }

    struct Item {
        let role: String
        let title: String?
        let enabled: Bool?
    }

    struct ChildPage<Node> {
        let nodes: [Node]
        var omitted = false
    }

    struct CheckedCommand {
        let path: [String]
        let container: AXUIElement
        let item: AXUIElement
        let checked: Bool
    }

    /// Locate one checkable top-level command by its current semantic label.
    /// Walk each menu's direct children, leaving submenus and context menus closed.
    static func checkedCommand(processID: pid_t, deadline: Date, matching: (String) -> Bool) throws -> CheckedCommand {
        guard AXIsProcessTrusted(), processID > 0 else { throw ReadError.unavailable }
        let root = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(root, 0.08)
        guard let bar = try element(root, kAXMenuBarAttribute), belongs(bar, to: processID) else { throw ReadError.unavailable }
        var matches: [(container: AXUIElement, item: AXUIElement, path: [String])] = []
        var inspected = 0
        for container in try children(bar, processID: processID, limit: 32, deadline: deadline) {
            let top = try roleAndTitle(container, deadline: deadline)
            guard top.role == kAXMenuBarItemRole else { continue }
            let menus = try children(container, processID: processID, limit: 8, deadline: deadline)
            for menu in menus {
                let group = try roleAndTitle(menu, deadline: deadline)
                guard group.role == kAXMenuRole else { continue }
                let items = try children(menu, processID: processID, limit: 512 - inspected, deadline: deadline)
                inspected += items.count
                for item in items {
                    let candidate = try roleAndTitle(item, deadline: deadline)
                    if candidate.role == kAXMenuItemRole, let title = candidate.title, matching(title), let parent = top.title {
                        matches.append((container, item, [parent, title]))
                    }
                }
            }
        }
        guard Date() < deadline, matches.count == 1, let command = matches.first else { throw ReadError.unavailable }
        let checked = try checkmark(command.item, deadline: deadline)
        return CheckedCommand(path: command.path, container: command.container, item: command.item, checked: checked)
    }

    static func checkmark(_ item: AXUIElement, deadline: Date) throws -> Bool {
        try checkDeadline(deadline)
        var names: CFArray?
        let attribute = kAXMenuItemMarkCharAttribute
        guard AXUIElementCopyAttributeNames(item, &names) == .success,
              (names as? [String])?.contains(attribute) == true else { throw ReadError.unavailable }
        var value: CFTypeRef?
        try checkDeadline(deadline)
        switch AXUIElementCopyAttributeValue(item, attribute as CFString, &value) {
        case .noValue: return false
        case .success:
            guard let mark = value as? String else { throw ReadError.unavailable }
            return try decodeCheckmark(mark)
        default: throw ReadError.unavailable
        }
    }

    static func decodeCheckmark(_ mark: String) throws -> Bool {
        switch mark.trimmingCharacters(in: .whitespacesAndNewlines) {
        case "": false
        case "✓", "✔": true
        default: throw ReadError.unavailable
        }
    }

    static func requireEnabledPress(_ item: AXUIElement, deadline: Date) throws {
        try checkDeadline(deadline)
        var value: CFTypeRef?
        var actions: CFArray?
        guard AXUIElementCopyAttributeValue(item, kAXEnabledAttribute as CFString, &value) == .success,
              let enabled = value as? NSNumber, CFGetTypeID(enabled) == CFBooleanGetTypeID(), enabled.boolValue,
              AXUIElementCopyActionNames(item, &actions) == .success,
              (actions as? [String])?.contains(kAXPressAction) == true else { throw ReadError.unavailable }
        try checkDeadline(deadline)
    }

    private static func checkDeadline(_ deadline: Date) throws {
        try Task.checkCancellation()
        guard Date() < deadline else { throw ReadError.changed }
    }

    private static func children(_ node: AXUIElement, processID: pid_t, limit: Int, deadline: Date) throws -> [AXUIElement] {
        try checkDeadline(deadline)
        var count: CFIndex = 0
        switch AXUIElementGetAttributeValueCount(node, kAXChildrenAttribute as CFString, &count) {
        case .noValue, .attributeUnsupported: return []
        case .success: break
        default: throw ReadError.unavailable
        }
        guard (0...limit).contains(count) else { throw ReadError.unavailable }
        if count == 0 { return [] }
        try checkDeadline(deadline)
        var values: CFArray?
        guard AXUIElementCopyAttributeValues(node, kAXChildrenAttribute as CFString, 0, count, &values) == .success,
              let children = values as? [AXUIElement], children.count == count,
              children.allSatisfy({ belongs($0, to: processID) }) else { throw ReadError.changed }
        return children
    }

    private static func roleAndTitle(_ node: AXUIElement, deadline: Date) throws -> (role: String, title: String?) {
        try checkDeadline(deadline)
        AXUIElementSetMessagingTimeout(node, 0.08)
        var raw: CFArray?
        guard AXUIElementCopyMultipleAttributeValues(node, [kAXRoleAttribute, kAXTitleAttribute] as CFArray, [], &raw) == .success,
              let fields = raw as? [Any], fields.count == 2, let role = fields[0] as? String else { throw ReadError.unavailable }
        return (role, (fields[1] as? String).flatMap { boundedTitle($0) })
    }

    enum ReadError: LocalizedError {
        case unavailable, protectedFocus, changed

        var errorDescription: String? {
            switch self {
            case .unavailable: "The active application does not expose a readable menu bar."
            case .protectedFocus: "Menu observation is unavailable while a protected field has focus."
            case .changed: "The active application's menu context changed during observation."
            }
        }
    }

    /// Read only menu labels and enabled flags. NSAccessibility actions,
    /// menu expansion, keyboard events, and window activation are unnecessary.
    static func read(processID: pid_t, deadline: Date) throws -> Snapshot {
        guard AXIsProcessTrusted(), deadline > Date() else { throw ReadError.unavailable }
        let root = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(root, 0.12)
        let window = try element(root, kAXFocusedWindowAttribute)
        let focus = try element(root, kAXFocusedUIElementAttribute)
        try requireUnprotected(focus)
        guard let menu = try element(root, kAXMenuBarAttribute), belongs(menu, to: processID) else {
            throw ReadError.unavailable
        }
        let snapshot = try collect(
            root: menu, deadline: min(deadline, Date().addingTimeInterval(1.25)),
            describe: { node in
                guard belongs(node, to: processID) else { return nil }
                AXUIElementSetMessagingTimeout(node, 0.12)
                var values: CFArray?
                let keys = [kAXRoleAttribute, kAXTitleAttribute, kAXEnabledAttribute]
                guard AXUIElementCopyMultipleAttributeValues(node, keys as CFArray, [], &values) == .success,
                      let fields = values as? [Any], fields.count == keys.count,
                      let role = fields[0] as? String else { return nil }
                let enabled = (fields[2] as? NSNumber).flatMap {
                    CFGetTypeID($0) == CFBooleanGetTypeID() ? $0.boolValue : nil
                }
                return Item(role: role, title: fields[1] as? String, enabled: enabled)
            },
            children: { node, limit in
                // Limit the allocation even when an app exposes a large list.
                var values: CFArray?
                switch AXUIElementCopyAttributeValues(node, kAXChildrenAttribute as CFString, 0, limit + 1, &values) {
                case .success:
                    guard let children = values as? [AXUIElement] else {
                        return ChildPage(nodes: [], omitted: true)
                    }
                    return ChildPage(nodes: Array(children.prefix(limit)), omitted: children.count > limit)
                case .noValue, .attributeUnsupported:
                    return ChildPage(nodes: [])
                default:
                    return ChildPage(nodes: [], omitted: true)
                }
            }
        )
        try Task.checkCancellation()
        let currentWindow = try element(root, kAXFocusedWindowAttribute)
        let currentFocus = try element(root, kAXFocusedUIElementAttribute)
        try requireUnprotected(currentFocus)
        guard Date() < deadline,
              equal(window, currentWindow), equal(focus, currentFocus),
              equal(menu, try element(root, kAXMenuBarAttribute)) else { throw ReadError.changed }
        return snapshot
    }

    /// The traversal also supports generated trees in headless qualification.
    static func collect<Node>(
        root: Node, deadline: Date,
        describe: (Node) -> Item?,
        children: (Node, Int) -> ChildPage<Node>
    ) throws -> Snapshot {
        let maxNodes = 256
        let maxEntries = 128
        let maxPath = 5
        let maxTreeDepth = 12
        // JSON escaping can double this count. Leave space for the envelope.
        var titleBudget = 12 * 1024
        var queue = [(node: root, path: [String](), disabled: false, depth: 0)]
        var entries: [Entry] = []
        var truncated = false
        var index = 0
        while index < queue.count, entries.count < maxEntries, Date() < deadline {
            try Task.checkCancellation()
            let next = queue[index]
            index += 1
            guard let item = describe(next.node) else {
                truncated = true
                continue
            }
            var path = next.path
            let disabled = next.disabled || item.enabled == false
            switch item.role {
            case kAXMenuBarRole, kAXMenuRole:
                break
            case kAXMenuBarItemRole, kAXMenuItemRole:
                guard let raw = item.title,
                      let title = boundedTitle(raw) else {
                    // Untitled leaves include ordinary menu separators.
                    let page = children(next.node, 1)
                    truncated = truncated || page.omitted || !page.nodes.isEmpty
                    continue
                }
                guard path.count < maxPath else {
                    truncated = true
                    continue
                }
                path.append(title)
                let bytes = path.reduce(0) { $0 + $1.utf8.count }
                guard bytes <= titleBudget else {
                    truncated = true
                    continue
                }
                titleBudget -= bytes
                entries.append(Entry(path: path, enabled: disabled ? false : item.enabled))
            default:
                truncated = true
                continue
            }
            let limit = next.depth < maxTreeDepth ? maxNodes - queue.count : 0
            let page = children(next.node, limit)
            truncated = truncated || page.omitted
            queue.append(contentsOf: page.nodes.map { ($0, path, disabled, next.depth + 1) })
        }
        return Snapshot(entries: entries, truncated: truncated || index < queue.count)
    }

    static func boundedTitle(_ raw: String, maxBytes: Int = 128) -> String? {
        let title = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !title.isEmpty, title.utf8.count <= maxBytes,
              !title.unicodeScalars.contains(where: { scalar in
                  CharacterSet.controlCharacters.contains(scalar)
                      || (0x202A...0x202E).contains(scalar.value)
                      || (0x2066...0x2069).contains(scalar.value)
              }) else { return nil }
        return title
    }

    private static func element(_ node: AXUIElement, _ name: String) throws -> AXUIElement? {
        var value: CFTypeRef?
        switch AXUIElementCopyAttributeValue(node, name as CFString, &value) {
        case .success:
            guard let value, CFGetTypeID(value) == AXUIElementGetTypeID() else {
                throw ReadError.unavailable
            }
            // The CF type ID establishes the concrete Core Foundation type.
            return (value as! AXUIElement)
        case .noValue, .attributeUnsupported: return nil
        default: throw ReadError.unavailable
        }
    }

    private static func belongs(_ element: AXUIElement, to processID: pid_t) -> Bool {
        var actual: pid_t = 0
        return AXUIElementGetPid(element, &actual) == .success && actual == processID
    }

    private static func requireUnprotected(_ focus: AXUIElement?) throws {
        guard let focus else { return }
        AXUIElementSetMessagingTimeout(focus, 0.12)
        for name in [kAXRoleAttribute, kAXSubroleAttribute] {
            var value: CFTypeRef?
            switch AXUIElementCopyAttributeValue(focus, name as CFString, &value) {
            case .success:
                guard let label = value as? String else { throw ReadError.unavailable }
                if label.localizedCaseInsensitiveContains("secure")
                    || label.localizedCaseInsensitiveContains("password") {
                    throw ReadError.protectedFocus
                }
            case .noValue, .attributeUnsupported: continue
            default: throw ReadError.unavailable
            }
        }
    }

    private static func equal(_ left: AXUIElement?, _ right: AXUIElement?) -> Bool {
        switch (left, right) {
        case (nil, nil): true
        case let (left?, right?): CFEqual(left, right)
        default: false
        }
    }
}
