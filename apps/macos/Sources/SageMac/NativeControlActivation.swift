@preconcurrency import ApplicationServices
import CryptoKit
import Foundation

struct NativeActivationSelector: Codable, Equatable, Sendable {
    let role: String
    let label: String

    static let activationRoles: Set<String> = ["button", "menu_item", "menu_button", "popup_button", "tab"]
    static let observationRoles = activationRoles.union([
        "dialog", "sheet", "window", "group", "static_text", "text_field", "text_area",
        "checkbox", "radio_button", "slider", "switch",
    ])

    func validate(activation: Bool) throws {
        guard (activation ? Self.activationRoles : Self.observationRoles).contains(role),
              !label.isEmpty, label.utf8.count <= 160,
              label == label.split(whereSeparator: \.isWhitespace).joined(separator: " "),
              !label.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
            throw NativeActivationError.invalidSelector
        }
    }
}

struct NativeActivationAnchor: Codable, Equatable, Sendable {
    let bindingID: String
    let processID: UInt32
    let windowID: String
    let windowTitle: String
    let controlID: String
    let expiresAtUnixMs: Int64
    let beforeVisible: Bool

    enum CodingKeys: String, CodingKey {
        case bindingID = "binding_id"
        case processID = "process_id"
        case windowID = "window_id"
        case windowTitle = "window_title"
        case controlID = "control_id"
        case expiresAtUnixMs = "expires_at_unix_ms"
        case beforeVisible = "before_visible"
    }
}

struct NativeActivationIntent: Equatable, Sendable {
    let selector: NativeActivationSelector
    let expectedSelector: NativeActivationSelector
    let expectedVisible: Bool

    func validate() throws {
        try selector.validate(activation: true)
        try expectedSelector.validate(activation: false)
    }
}

struct NativeActivationReadback: Sendable {
    let bindingID: String
    let selector: NativeActivationSelector
    let visible: Bool
    let observedAt: Date
}

/// This state is separate from AX object lookup so expiry, substitution and
/// replay rules can be exercised without changing platform permissions.
struct NativeActivationPermit: Sendable {
    let anchor: NativeActivationAnchor
    let intent: NativeActivationIntent
    private(set) var attempted = false

    func validate(processID: pid_t, anchor: NativeActivationAnchor, intent: NativeActivationIntent, attempted: Bool, now: Date = Date()) throws {
        try intent.validate()
        guard processID > 0, UInt32(processID) == anchor.processID,
              self.anchor == anchor, self.intent == intent, self.attempted == attempted,
              anchor.beforeVisible != intent.expectedVisible,
              anchor.expiresAtUnixMs > Int64(now.timeIntervalSince1970 * 1000) else {
            throw NativeActivationError.consumed
        }
    }

    mutating func consume(now: Date = Date()) throws {
        guard let processID = pid_t(exactly: anchor.processID) else { throw NativeActivationError.consumed }
        try validate(processID: processID, anchor: anchor, intent: intent, attempted: false, now: now)
        attempted = true
    }
}

struct NativeToggleAnchor: Codable, Equatable, Sendable {
    let bindingID: String
    let processID: UInt32
    let windowID: String
    let windowTitle: String
    let controlID: String
    let expiresAtUnixMs: Int64
    let beforeValue: Bool

    enum CodingKeys: String, CodingKey {
        case bindingID = "binding_id", processID = "process_id"
        case windowID = "window_id", windowTitle = "window_title"
        case controlID = "control_id", expiresAtUnixMs = "expires_at_unix_ms"
        case beforeValue = "before_value"
    }
}

struct NativeToggleIntent: Equatable, Sendable {
    let selector: NativeActivationSelector
    let value: Bool

    func validate() throws {
        try selector.validate(activation: false)
        guard ["checkbox", "switch"].contains(selector.role) else {
            throw NativeActivationError.invalidSelector
        }
    }
}

struct NativeToggleReadback: Sendable {
    let bindingID: String
    let controlID: String
    let selector: NativeActivationSelector
    let value: Bool
    let observedAt: Date
}

struct NativeTogglePermit: Sendable {
    let anchor: NativeToggleAnchor
    let intent: NativeToggleIntent
    private(set) var attempted = false

    func validate(processID: pid_t, anchor: NativeToggleAnchor, intent: NativeToggleIntent, attempted: Bool, now: Date = Date()) throws {
        try intent.validate()
        guard processID > 0, UInt32(processID) == anchor.processID,
              self.anchor == anchor, self.intent == intent, self.attempted == attempted,
              anchor.beforeValue != intent.value,
              anchor.expiresAtUnixMs > Int64(now.timeIntervalSince1970 * 1000) else {
            throw NativeActivationError.consumed
        }
    }

    mutating func consume(now: Date = Date()) throws {
        guard let processID = pid_t(exactly: anchor.processID) else { throw NativeActivationError.consumed }
        try validate(processID: processID, anchor: anchor, intent: intent, attempted: false, now: now)
        attempted = true
    }
}

enum NativeToggleValue {
    /// AX checkboxes may expose CFBoolean or numeric 0/1. Mixed state (2),
    /// strings, missing values and nonfinite numbers are not Boolean evidence.
    static func decode(_ value: CFTypeRef?) throws -> Bool {
        guard let value,
              CFGetTypeID(value) == CFBooleanGetTypeID() || CFGetTypeID(value) == CFNumberGetTypeID(),
              let number = value as? NSNumber,
              number.doubleValue == 0 || number.doubleValue == 1 else {
            throw NativeActivationError.unsupportedValue
        }
        return number.doubleValue == 1
    }
}

enum NativeActivationError: LocalizedError {
    case invalidSelector, permissionRequired, targetChanged, unavailable, unsupportedValue, ambiguous, scanIncomplete, alreadySatisfied, consumed

    var errorDescription: String? {
        switch self {
        case .invalidSelector: "Use an exact native accessibility role and label."
        case .permissionRequired: "Enable Accessibility for Sage before controlling native UI."
        case .targetChanged: "The prepared application, window, focus or control changed."
        case .unavailable: "The control is hidden, covered, protected, disabled or does not expose a press action."
        case .unsupportedValue: "The checkbox or switch does not expose an unambiguous on or off value."
        case .ambiguous: "More than one visible native element has this role and label."
        case .scanIncomplete: "The native interface could not be completely inspected within its bounds."
        case .alreadySatisfied: "The requested UI condition is already satisfied; no activation is needed."
        case .consumed: "The prepared native control expired or was already attempted."
        }
    }
}

/// Actual AX objects stay on this serial actor. No coordinate click or generic
/// keystroke is used. A consumed record is retained only for independent reads.
actor NativeControlActivation {
    private struct Binding {
        var permit: NativeActivationPermit
        let window: AXUIElement
        let windowContext: String
        let element: AXUIElement
        let initiallyVisibleExpectedElement: AXUIElement?
        let focusedElement: AXUIElement?

        var anchor: NativeActivationAnchor { permit.anchor }
        var intent: NativeActivationIntent { permit.intent }
    }

    private struct ToggleBinding {
        var permit: NativeTogglePermit
        let window: AXUIElement
        let windowContext: String
        let element: AXUIElement
        let focusedElement: AXUIElement?

        var anchor: NativeToggleAnchor { permit.anchor }
        var intent: NativeToggleIntent { permit.intent }
    }

    private var bindings: [String: Binding] = [:]
    private var toggleBindings: [String: ToggleBinding] = [:]
    private var expiryTasks: [String: Task<Void, Never>] = [:]
    private let maximumNodes = 512

    func prepare(processID: pid_t, intent: NativeActivationIntent) throws -> NativeActivationAnchor {
        try intent.validate()
        try requirePermission()
        let app = application(processID)
        try requireNonSecureFocus(app)
        let window = try focusedWindow(app)
        let context = try windowContext(window)
        let nodes = try visibleNodes(app)
        let element = try unique(intent.selector, in: nodes.filter { belongsToContext($0, window: window, app: app) }, allowSageCover: true)
        guard let element, belongsToContext(element, window: window, app: app) else { throw NativeActivationError.unavailable }
        try requirePressable(element, allowSageCover: true)
        let expected = try unique(intent.expectedSelector, in: nodes, allowSageCover: true)
        let before = expected != nil
        guard before != intent.expectedVisible else { throw NativeActivationError.alreadySatisfied }
        pruneExpired()
        guard bindings.count + toggleBindings.count < 64 else { throw NativeActivationError.unavailable }
        let bindingID = UUID().uuidString.lowercased()
        let anchor = NativeActivationAnchor(
            bindingID: bindingID,
            processID: UInt32(processID),
            windowID: digest("\(processID)|window|\(bindingID)|\(context.digest)"),
            windowTitle: context.title,
            controlID: digest("\(processID)|\(intent.selector.role)|\(intent.selector.label)|\(bindingID)"),
            expiresAtUnixMs: Int64(Date().addingTimeInterval(120).timeIntervalSince1970 * 1000),
            beforeVisible: before
        )
        bindings[bindingID] = Binding(
            permit: NativeActivationPermit(anchor: anchor, intent: intent), window: window,
            windowContext: context.digest, element: element,
            initiallyVisibleExpectedElement: expected,
            focusedElement: axElement(kAXFocusedUIElementAttribute, from: app)
        )
        expiryTasks[bindingID] = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(120)) } catch { return }
            await self?.expire(bindingID)
        }
        return anchor
    }

    func refresh(processID: pid_t, anchor: NativeActivationAnchor, intent: NativeActivationIntent) throws -> NativeActivationAnchor {
        let binding = try bound(processID, anchor, intent, attempted: false)
        try revalidate(binding, processID: processID, allowSageCover: true)
        return anchor
    }

    func activate(processID: pid_t, anchor: NativeActivationAnchor, intent: NativeActivationIntent, deadline: Date) throws {
        var binding = try bound(processID, anchor, intent, attempted: false)
        // Consume before any final check or OS call. Failure cannot replay it.
        try binding.permit.consume()
        bindings[anchor.bindingID] = binding
        try revalidate(binding, processID: processID, allowSageCover: false)
        try Task.checkCancellation()
        guard deadline > Date() else { throw NativeActivationError.consumed }
        guard AXUIElementPerformAction(binding.element, kAXPressAction as CFString) == .success else {
            throw NativeActivationError.unavailable
        }
    }

    func read(processID: pid_t, anchor: NativeActivationAnchor, intent: NativeActivationIntent) async throws -> NativeActivationReadback {
        let deadline = Date().addingTimeInterval(2)
        while true {
            let binding = try bound(processID, anchor, intent, attempted: true)
            let app = application(processID)
            try requireNonSecureFocus(app, allowSageForeground: false)
            if let expected = binding.initiallyVisibleExpectedElement, protected(expected) {
                throw NativeActivationError.unavailable
            }
            let visible = try visibility(intent.expectedSelector, in: visibleNodes(app))
            if visible == intent.expectedVisible || Date() >= deadline {
                return NativeActivationReadback(
                    bindingID: anchor.bindingID, selector: intent.expectedSelector,
                    visible: visible, observedAt: Date()
                )
            }
            try await Task.sleep(for: .milliseconds(75))
        }
    }

    func prepareToggle(processID: pid_t, intent: NativeToggleIntent) throws -> NativeToggleAnchor {
        try intent.validate()
        try requirePermission()
        guard processID > 0 else { throw NativeActivationError.targetChanged }
        let app = application(processID)
        try requireNonSecureFocus(app)
        let window = try focusedWindow(app)
        let context = try windowContext(window)
        let nodes = try visibleNodes(app, within: window).filter { belongs($0, to: window) }
        guard let element = try unique(intent.selector, in: nodes, allowSageCover: true) else {
            throw NativeActivationError.unavailable
        }
        try requirePressable(element, allowSageCover: true)
        let before = try NativeToggleValue.decode(attribute(kAXValueAttribute, from: element))
        guard before != intent.value else { throw NativeActivationError.alreadySatisfied }
        pruneExpired()
        guard bindings.count + toggleBindings.count < 64 else { throw NativeActivationError.unavailable }
        let identifier = UUID().uuidString.lowercased()
        let anchor = NativeToggleAnchor(
            bindingID: identifier, processID: UInt32(processID),
            windowID: digest("\(processID)|toggle-window|\(identifier)|\(context.digest)"),
            windowTitle: context.title,
            controlID: digest("\(processID)|toggle|\(intent.selector.role)|\(intent.selector.label)|\(identifier)"),
            expiresAtUnixMs: Int64(Date().addingTimeInterval(120).timeIntervalSince1970 * 1000),
            beforeValue: before
        )
        toggleBindings[identifier] = ToggleBinding(
            permit: NativeTogglePermit(anchor: anchor, intent: intent), window: window,
            windowContext: context.digest, element: element,
            focusedElement: axElement(kAXFocusedUIElementAttribute, from: app)
        )
        expiryTasks[identifier] = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(120)) } catch { return }
            await self?.expire(identifier)
        }
        return anchor
    }

    func refreshToggle(processID: pid_t, anchor: NativeToggleAnchor, intent: NativeToggleIntent) throws -> NativeToggleAnchor {
        let binding = try boundToggle(processID, anchor, intent, attempted: false)
        try revalidateToggle(binding, processID: processID, beforeDispatch: true, allowSageCover: true)
        return anchor
    }

    func setToggle(processID: pid_t, anchor: NativeToggleAnchor, intent: NativeToggleIntent, deadline: Date) throws {
        var binding = try boundToggle(processID, anchor, intent, attempted: false)
        try binding.permit.consume()
        toggleBindings[anchor.bindingID] = binding
        try revalidateToggle(binding, processID: processID, beforeDispatch: true, allowSageCover: false)
        try Task.checkCancellation()
        guard deadline > Date() else { throw NativeActivationError.consumed }
        // Exactly one press, even when the call fails or readback does not settle.
        guard AXUIElementPerformAction(binding.element, kAXPressAction as CFString) == .success else {
            throw NativeActivationError.unavailable
        }
    }

    func readToggle(processID: pid_t, anchor: NativeToggleAnchor, intent: NativeToggleIntent) async throws -> NativeToggleReadback {
        let deadline = Date().addingTimeInterval(2)
        while true {
            let binding = try boundToggle(processID, anchor, intent, attempted: true)
            try revalidateToggle(binding, processID: processID, beforeDispatch: false, allowSageCover: false)
            let value = try NativeToggleValue.decode(attribute(kAXValueAttribute, from: binding.element))
            if value == intent.value || Date() >= deadline {
                return NativeToggleReadback(
                    bindingID: anchor.bindingID, controlID: anchor.controlID,
                    selector: intent.selector, value: value, observedAt: Date()
                )
            }
            try await Task.sleep(for: .milliseconds(75))
        }
    }

    private func boundToggle(_ processID: pid_t, _ anchor: NativeToggleAnchor, _ intent: NativeToggleIntent, attempted: Bool) throws -> ToggleBinding {
        try Task.checkCancellation()
        try intent.validate()
        try requirePermission()
        guard let binding = toggleBindings[anchor.bindingID] else { throw NativeActivationError.consumed }
        try binding.permit.validate(processID: processID, anchor: anchor, intent: intent, attempted: attempted)
        return binding
    }

    private func revalidateToggle(_ binding: ToggleBinding, processID: pid_t, beforeDispatch: Bool, allowSageCover: Bool) throws {
        let app = application(processID)
        try requireNonSecureFocus(app, allowSageForeground: allowSageCover)
        let window = try focusedWindow(app)
        guard CFEqual(window, binding.window), try windowContext(window).digest == binding.windowContext,
              !beforeDispatch || same(axElement(kAXFocusedUIElementAttribute, from: app), binding.focusedElement) else {
            throw NativeActivationError.targetChanged
        }
        let nodes = try visibleNodes(app, within: window).filter { belongs($0, to: window) }
        guard let element = try unique(binding.intent.selector, in: nodes, allowSageCover: allowSageCover),
              CFEqual(element, binding.element) else { throw NativeActivationError.targetChanged }
        if beforeDispatch {
            try requirePressable(element, allowSageCover: allowSageCover)
            guard try NativeToggleValue.decode(attribute(kAXValueAttribute, from: element)) == binding.anchor.beforeValue else {
                throw NativeActivationError.targetChanged
            }
        }
    }

    private func bound(_ processID: pid_t, _ anchor: NativeActivationAnchor, _ intent: NativeActivationIntent, attempted: Bool) throws -> Binding {
        try Task.checkCancellation()
        try intent.validate()
        try requirePermission()
        guard let binding = bindings[anchor.bindingID] else {
            throw NativeActivationError.consumed
        }
        try binding.permit.validate(processID: processID, anchor: anchor, intent: intent, attempted: attempted)
        return binding
    }

    private func revalidate(_ binding: Binding, processID: pid_t, allowSageCover: Bool) throws {
        let app = application(processID)
        try requireNonSecureFocus(app, allowSageForeground: allowSageCover)
        let window = try focusedWindow(app)
        let focus = axElement(kAXFocusedUIElementAttribute, from: app)
        guard CFEqual(window, binding.window), same(focus, binding.focusedElement),
              try windowContext(window).digest == binding.windowContext else {
            throw NativeActivationError.targetChanged
        }
        let nodes = try visibleNodes(app)
        guard let element = try unique(binding.intent.selector, in: nodes.filter { belongsToContext($0, window: window, app: app) }, allowSageCover: allowSageCover),
              CFEqual(element, binding.element), belongsToContext(element, window: window, app: app),
              try visibility(binding.intent.expectedSelector, in: nodes, allowSageCover: allowSageCover) == binding.anchor.beforeVisible else {
            throw NativeActivationError.targetChanged
        }
        try requirePressable(element, allowSageCover: allowSageCover)
    }

    private func requirePermission() throws {
        guard AXIsProcessTrusted() else { throw NativeActivationError.permissionRequired }
    }

    private func application(_ processID: pid_t) -> AXUIElement {
        let app = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(app, 0.05)
        return app
    }

    private func requireNonSecureFocus(_ app: AXUIElement, allowSageForeground: Bool = true) throws {
        var targetProcess: pid_t = 0
        var foregroundProcess: pid_t = 0
        let system = AXUIElementCreateSystemWide()
        AXUIElementSetMessagingTimeout(system, 0.05)
        guard AXUIElementGetPid(app, &targetProcess) == .success,
              let foreground = axElement(kAXFocusedApplicationAttribute, from: system),
              AXUIElementGetPid(foreground, &foregroundProcess) == .success,
              foregroundProcess == targetProcess || (allowSageForeground && foregroundProcess == ProcessInfo.processInfo.processIdentifier) else {
            throw NativeActivationError.targetChanged
        }
        if let focus = axElement(kAXFocusedUIElementAttribute, from: app), protected(focus) {
            throw NativeActivationError.unavailable
        }
    }

    private func focusedWindow(_ app: AXUIElement) throws -> AXUIElement {
        guard let window = axElement(kAXFocusedWindowAttribute, from: app),
              !boolean(kAXMinimizedAttribute, from: window, default: false) else {
            throw NativeActivationError.targetChanged
        }
        return window
    }

    private func windowContext(_ window: AXUIElement) throws -> (title: String, digest: String) {
        let title = string(kAXTitleAttribute, from: window) ?? ""
        let document = string(kAXDocumentAttribute, from: window) ?? ""
        guard title.utf8.count <= 512, document.utf8.count <= 4096,
              !title.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains),
              !document.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
            throw NativeActivationError.unavailable
        }
        return (title, digest([title, document].joined(separator: "\u{1f}")))
    }

    private func requirePressable(_ element: AXUIElement, allowSageCover: Bool) throws {
        var names: CFArray?
        guard !protected(element), boolean(kAXEnabledAttribute, from: element, default: false),
              uncovered(element, allowSageCover: allowSageCover),
              AXUIElementCopyActionNames(element, &names) == .success,
              let actions = names as? [String], actions.count <= 64,
              actions.contains(kAXPressAction as String) else {
            throw NativeActivationError.unavailable
        }
    }

    private func visibleNodes(_ app: AXUIElement, within window: AXUIElement? = nil) throws -> [AXUIElement] {
        let deadline = Date().addingTimeInterval(1.5)
        var roots: [AXUIElement]
        if let window {
            roots = [window]
        } else {
            roots = try elements(kAXWindowsAttribute, from: app, maximum: 32)
                .filter { !boolean(kAXMinimizedAttribute, from: $0, default: false) }
            if let menu = axElement(kAXMenuBarAttribute, from: app) { roots.append(menu) }
        }
        var queue = roots.map { ($0, 0) }
        var visited: [AXUIElement] = []
        var visible: [AXUIElement] = []
        var index = 0
        while index < queue.count {
            try Task.checkCancellation()
            guard Date() < deadline, visited.count < maximumNodes else { throw NativeActivationError.scanIncomplete }
            let (element, depth) = queue[index]
            index += 1
            if visited.contains(where: { CFEqual($0, element) }) { continue }
            visited.append(element)
            AXUIElementSetMessagingTimeout(element, 0.05)
            if protected(element) { continue }
            if boolean("AXHidden", from: element, default: false)
                || !boolean("AXVisible", from: element, default: true) { continue }
            if role(element) != nil, frame(element) != nil { visible.append(element) }
            let children = try elements(kAXChildrenAttribute, from: element, maximum: maximumNodes - visited.count)
            guard depth < 16 || children.isEmpty,
                  queue.count - index + children.count <= maximumNodes - visited.count else {
                throw NativeActivationError.scanIncomplete
            }
            queue.append(contentsOf: children.map { ($0, depth + 1) })
        }
        return visible
    }

    private func unique(_ selector: NativeActivationSelector, in nodes: [AXUIElement], allowSageCover: Bool = false) throws -> AXUIElement? {
        let matches = nodes.filter { role($0) == selector.role && label($0) == selector.label && uncovered($0, allowSageCover: allowSageCover) }
        guard matches.count <= 1 else { throw NativeActivationError.ambiguous }
        return matches.first
    }

    private func visibility(_ selector: NativeActivationSelector, in nodes: [AXUIElement], allowSageCover: Bool = false) throws -> Bool {
        try unique(selector, in: nodes, allowSageCover: allowSageCover) != nil
    }

    private func uncovered(_ element: AXUIElement, allowSageCover: Bool) -> Bool {
        guard let rect = frame(element), !rect.isEmpty else { return false }
        var hit: AXUIElement?
        let system = AXUIElementCreateSystemWide()
        AXUIElementSetMessagingTimeout(system, 0.05)
        let x = Float(rect.midX)
        let y = Float(rect.midY)
        guard x.isFinite, y.isFinite,
              AXUIElementCopyElementAtPosition(system, x, y, &hit) == .success,
              let hit else { return false }
        if belongs(hit, to: element) { return true }
        // Sage's own input/approval UI can temporarily cover a prepared target.
        // Execution requires the approved application to be foreground again.
        var hitProcess: pid_t = 0
        return allowSageCover && AXUIElementGetPid(hit, &hitProcess) == .success
            && hitProcess == ProcessInfo.processInfo.processIdentifier
    }

    private func belongs(_ child: AXUIElement, to ancestor: AXUIElement) -> Bool {
        var current = child
        for _ in 0..<18 {
            if CFEqual(current, ancestor) { return true }
            if let parent = axElement(kAXParentAttribute, from: current) {
                current = parent
            } else { return false }
        }
        return false
    }

    private func belongsToContext(_ element: AXUIElement, window: AXUIElement, app: AXUIElement) -> Bool {
        if belongs(element, to: window) { return true }
        if ["menu_item", "menu_button"].contains(role(element)),
           let menu = axElement(kAXMenuBarAttribute, from: app) {
            return belongs(element, to: menu)
        }
        return false
    }

    private func role(_ element: AXUIElement) -> String? {
        switch string(kAXRoleAttribute, from: element) {
        case "AXButton": return "button"
        case "AXMenuItem": return "menu_item"
        case "AXMenuButton", "AXMenuBarItem": return "menu_button"
        case "AXPopUpButton": return "popup_button"
        case "AXTab": return "tab"
        case "AXWindow": return string(kAXSubroleAttribute, from: element) == "AXDialog" ? "dialog" : "window"
        case "AXSheet": return "sheet"
        case "AXGroup": return "group"
        case "AXStaticText": return "static_text"
        case "AXTextField": return "text_field"
        case "AXTextArea": return "text_area"
        case "AXCheckBox": return "checkbox"
        case "AXRadioButton":
            if let parent = axElement(kAXParentAttribute, from: element), string(kAXRoleAttribute, from: parent) == "AXTabGroup" {
                return "tab"
            }
            return "radio_button"
        case "AXSlider": return "slider"
        case "AXSwitch": return "switch"
        default: return nil
        }
    }

    private func label(_ element: AXUIElement) -> String {
        for name in [kAXTitleAttribute, kAXDescriptionAttribute, kAXValueAttribute] {
            if let value = string(name, from: element), !value.isEmpty, value.utf8.count <= 160 { return value }
        }
        return ""
    }

    private func protected(_ element: AXUIElement) -> Bool {
        string(kAXSubroleAttribute, from: element) == kAXSecureTextFieldSubrole as String
            || boolean("AXProtectedContent", from: element, default: false)
    }

    private func elements(_ name: String, from element: AXUIElement, maximum: Int) throws -> [AXUIElement] {
        var count: CFIndex = 0
        let status = AXUIElementGetAttributeValueCount(element, name as CFString, &count)
        if status == .attributeUnsupported || status == .noValue { return [] }
        guard status == .success, count >= 0, count <= maximum else { throw NativeActivationError.scanIncomplete }
        if count == 0 { return [] }
        var values: CFArray?
        guard AXUIElementCopyAttributeValues(element, name as CFString, 0, count, &values) == .success,
              let elements = values as? [AXUIElement], elements.count == count else {
            throw NativeActivationError.scanIncomplete
        }
        return elements
    }

    private func frame(_ element: AXUIElement) -> CGRect? {
        guard let position = attribute(kAXPositionAttribute, from: element),
              let size = attribute(kAXSizeAttribute, from: element),
              CFGetTypeID(position) == AXValueGetTypeID(), CFGetTypeID(size) == AXValueGetTypeID() else { return nil }
        var point = CGPoint.zero
        var dimensions = CGSize.zero
        guard AXValueGetValue(unsafeDowncast(position, to: AXValue.self), .cgPoint, &point),
              AXValueGetValue(unsafeDowncast(size, to: AXValue.self), .cgSize, &dimensions),
              [point.x, point.y, dimensions.width, dimensions.height].allSatisfy(\.isFinite),
              dimensions.width > 0, dimensions.height > 0 else { return nil }
        return CGRect(origin: point, size: dimensions)
    }

    private func attribute(_ name: String, from element: AXUIElement) -> CFTypeRef? {
        var value: CFTypeRef?
        return AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success ? value : nil
    }

    private func axElement(_ name: String, from element: AXUIElement) -> AXUIElement? {
        guard let value = attribute(name, from: element), CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        return unsafeDowncast(value, to: AXUIElement.self)
    }

    private func string(_ name: String, from element: AXUIElement) -> String? { attribute(name, from: element) as? String }
    private func boolean(_ name: String, from element: AXUIElement, default fallback: Bool) -> Bool {
        (attribute(name, from: element) as? NSNumber)?.boolValue ?? fallback
    }
    private func same(_ first: AXUIElement?, _ second: AXUIElement?) -> Bool {
        switch (first, second) {
        case (nil, nil): true
        case let (first?, second?): CFEqual(first, second)
        default: false
        }
    }
    private func digest(_ text: String) -> String {
        SHA256.hash(data: Data(text.utf8)).map { String(format: "%02x", $0) }.joined()
    }
    private func expire(_ bindingID: String) {
        bindings.removeValue(forKey: bindingID)
        toggleBindings.removeValue(forKey: bindingID)
        expiryTasks.removeValue(forKey: bindingID)?.cancel()
    }
    private func pruneExpired() {
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        for id in bindings.compactMap({ $0.value.anchor.expiresAtUnixMs <= now ? $0.key : nil }) { expire(id) }
        for id in toggleBindings.compactMap({ $0.value.anchor.expiresAtUnixMs <= now ? $0.key : nil }) { expire(id) }
    }
}
