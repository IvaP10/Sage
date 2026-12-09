import AppKit
import ApplicationServices
import CryptoKit
import Foundation

private struct FocusedReferenceObservation: Sendable {
    var accessibilityAvailable: Bool
    var hasWindow: Bool
    var windowTitle: String
    var resource: String
    var hasFocusedElement: Bool
    var focusedElementSecure: Bool
    var selectedText: String
    var role: String
    var label: String
}

private enum NativeShareReference: Equatable, Sendable {
    case file(String)
    case httpsLink(String)

    init?(_ raw: Any?) {
        guard let text = (raw as? URL)?.absoluteString ?? (raw as? String),
              !text.isEmpty, text.utf8.count <= 8192,
              !text.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else { return nil }
        if text.hasPrefix("/"), text.utf8.count <= 4096 {
            self = .file(text)
            return
        }
        guard let components = URLComponents(string: text),
              components.user == nil, components.password == nil else { return nil }
        switch components.scheme?.lowercased() {
        case "file":
            guard components.host == nil || components.host == "" || components.host == "localhost",
                  components.port == nil, components.query == nil, components.fragment == nil,
                  components.path.hasPrefix("/"), components.path.utf8.count <= 4096 else { return nil }
            self = .file(components.path)
        case "https":
            guard components.host?.isEmpty == false, !text.contains(where: \.isWhitespace) else { return nil }
            self = .httpsLink(text)
        default: return nil
        }
    }

    var json: [String: String] {
        switch self {
        case .file(let path): ["kind": "file", "path": path]
        case .httpsLink(let url): ["kind": "https_link", "url": url]
        }
    }

    func matches(_ source: String) -> Bool {
        switch (self, source) {
        case (_, "foreground"), (.file, "file"), (.httpsLink, "https_link"): true
        default: false
        }
    }
}

private enum InterfaceControlValue: Sendable, Equatable {
    case boolean(Bool)
    case number(Double)
}

private struct InterfaceControlObservation: Sendable {
    var identifier: String
    var role: String
    var label: String
    var enabled: Bool
    var ancestors: [String]
    var bounds: NormalizedControlBounds?
    var screenFrame: AccessibilityFrame?
    var value: InterfaceControlValue?
    var step: Double?
    var minimum: Double?
    var maximum: Double?
}

private struct NormalizedControlBounds: Sendable {
    var x: Double
    var y: Double
    var width: Double
    var height: Double

    var json: [String: Double] {
        ["x": x, "y": y, "width": width, "height": height]
    }
}

private struct AccessibilityFrame: Sendable {
    var x: CGFloat
    var y: CGFloat
    var width: CGFloat
    var height: CGFloat

    var rect: CGRect { CGRect(x: x, y: y, width: width, height: height) }
}

private func accessibilityFrame(_ element: AXUIElement) -> AccessibilityFrame? {
    var rawPosition: CFTypeRef?
    var rawSize: CFTypeRef?
    guard AXUIElementCopyAttributeValue(element, kAXPositionAttribute as CFString, &rawPosition) == .success,
          AXUIElementCopyAttributeValue(element, kAXSizeAttribute as CFString, &rawSize) == .success,
          let rawPosition, let rawSize,
          CFGetTypeID(rawPosition) == AXValueGetTypeID(),
          CFGetTypeID(rawSize) == AXValueGetTypeID() else { return nil }
    let position = unsafeDowncast(rawPosition, to: AXValue.self)
    let size = unsafeDowncast(rawSize, to: AXValue.self)
    var point = CGPoint.zero
    var dimensions = CGSize.zero
    guard AXValueGetValue(position, .cgPoint, &point),
          AXValueGetValue(size, .cgSize, &dimensions),
          point.x.isFinite, point.y.isFinite,
          dimensions.width.isFinite, dimensions.height.isFinite,
          dimensions.width > 0, dimensions.height > 0 else { return nil }
    return AccessibilityFrame(
        x: point.x,
        y: point.y,
        width: dimensions.width,
        height: dimensions.height
    )
}

private func normalizedControlBounds(
    _ target: AccessibilityFrame,
    within window: AccessibilityFrame
) -> NormalizedControlBounds? {
    let targetRect = target.rect
    let windowRect = window.rect
    let intersection = targetRect.intersection(windowRect)
    guard !intersection.isNull,
          !intersection.isInfinite,
          window.width.isFinite,
          window.height.isFinite,
          window.width > 0,
          window.height > 0,
          intersection.width > 0,
          intersection.height > 0 else { return nil }
    let x = Double((intersection.minX - windowRect.minX) / window.width)
    let y = Double((intersection.minY - windowRect.minY) / window.height)
    let width = Double(intersection.width / window.width)
    let height = Double(intersection.height / window.height)
    guard [x, y, width, height].allSatisfy(\.isFinite),
          x >= 0, y >= 0, width > 0, height > 0,
          x + width <= 1.000_001, y + height <= 1.000_001 else { return nil }
    return NormalizedControlBounds(x: x, y: y, width: width, height: height)
}

private func clippedAccessibilityFrame(
    _ target: AccessibilityFrame,
    within window: AccessibilityFrame
) -> AccessibilityFrame? {
    let clipped = target.rect.intersection(window.rect)
    guard !clipped.isNull, !clipped.isInfinite,
          [clipped.minX, clipped.minY, clipped.width, clipped.height].allSatisfy(\.isFinite),
          clipped.width > 0, clipped.height > 0 else { return nil }
    return AccessibilityFrame(x: clipped.minX, y: clipped.minY, width: clipped.width, height: clipped.height)
}

private func guidanceControlMatches(_ control: InterfaceControlObservation, query: String) -> Bool {
    func words(_ value: String) -> [String] {
        let folded = value.folding(options: [.caseInsensitive, .diacriticInsensitive], locale: .current)
        return folded.split(whereSeparator: { !$0.isLetter && !$0.isNumber }).map(String.init)
    }
    let requested = words(query)
    guard !requested.isEmpty, requested.count <= 6 else { return false }
    let available = Set(words(([control.label] + control.ancestors).joined(separator: " ")))
    return requested.allSatisfy { term in
        available.contains { candidate in
            candidate == term
                || (term.count >= 4 && candidate.hasPrefix(term))
                || (candidate.count >= 4 && term.hasPrefix(candidate))
        }
    }
}

private struct InterfaceDiscoveryObservation: Sendable {
    var accessibilityAvailable: Bool
    var windowTitle: String
    var controls: [InterfaceControlObservation]
    var truncated: Bool
}

private enum NativeProbeKind: String, Sendable {
    case restoreSliderValue = "restore_slider_value"
    case restoreToggleState = "restore_toggle_state"
}

private let maxInterfaceDiscoveryNodes = 512

private struct InterfaceProbeReadback: Sendable {
    var value: InterfaceControlValue
    var observedAt: Date
}

private struct InterfaceProbeReceipt: Sendable {
    var controlID: String
    var observations: [InterfaceProbeReadback]
    var restorationVerified: Bool
}

private struct InterfaceControlReadback: Sendable {
    var controlID: String
    var role: String
    var label: String
    var ancestors: [String]
    var enabled: Bool
    var value: InterfaceControlValue
    var observedAt: Date
}

/// Accessibility calls can block while another app is slow to answer. Keep
/// them off SwiftUI's main actor and serialize the OS queries.
private actor FocusedReferencePreparation {
    private var queryDeadline: ContinuousClock.Instant?

    func inspect(processID: pid_t, referenceKind: String) -> FocusedReferenceObservation {
        guard AXIsProcessTrusted() else {
            return FocusedReferenceObservation(
                accessibilityAvailable: false, hasWindow: false, windowTitle: "", resource: "",
                hasFocusedElement: false, focusedElementSecure: false,
                selectedText: "", role: "", label: ""
            )
        }
        let root = AXUIElementCreateApplication(processID)
        let window = element(root, kAXFocusedWindowAttribute)
        let focused = ["selection", "screen"].contains(referenceKind)
            ? element(root, kAXFocusedUIElementAttribute)
            : nil
        let focusedIsSecure = focused.map(secure) ?? false
        let safeFocus = focused.flatMap { secure($0) ? nil : $0 }
        return FocusedReferenceObservation(
            accessibilityAvailable: true,
            hasWindow: window != nil,
            windowTitle: window.map { string($0, kAXTitleAttribute) } ?? "",
            resource: referenceKind == "file"
                ? (window.map { string($0, kAXDocumentAttribute) } ?? "")
                : "",
            hasFocusedElement: referenceKind == "selection" && safeFocus != nil,
            focusedElementSecure: focusedIsSecure,
            selectedText: referenceKind == "selection"
                ? (safeFocus.map { string($0, kAXSelectedTextAttribute) } ?? "")
                : "",
            role: referenceKind == "selection" ? (safeFocus.map { string($0, kAXRoleAttribute) } ?? "") : "",
            label: referenceKind == "selection" ? (safeFocus.map(label) ?? "") : ""
        )
    }

    private struct FormulaText: Equatable {
        let source: ScreenFormula.Source
        let text: String
        let location: Int?
        let length: Int?
    }

    private struct FocusedView {
        let window: AXUIElement
        let focus: AXUIElement
        let title: String
        let text: FormulaText?

        func matches(_ other: Self) -> Bool {
            CFEqual(window, other.window) && CFEqual(focus, other.focus)
                && title.utf8.elementsEqual(other.title.utf8) && text == other.text
        }
    }

    func currentFormula(
        processID: pid_t, scope: ScreenFormula.Scope, allowOCR: Bool, ocr: ScreenTextOCR, deadline: Date
    ) async throws -> (ScreenFormula.Evidence, ScreenFormula.Source) {
        let root = AXUIElementCreateApplication(processID)
        let first = try focusedView(root, processID: processID, formulaScope: scope, deadline: deadline)
        if let text = first.text, let evidence = try ScreenFormula.fromText(text.text) {
            guard first.matches(try focusedView(root, processID: processID, formulaScope: scope, deadline: deadline)) else {
                throw ScreenFormula.Refusal.changed
            }
            return (evidence, text.source)
        }
        if scope == .selection { throw ScreenFormula.Refusal.noSelection }
        if first.text?.source == .selection || !allowOCR { throw ScreenFormula.Refusal.noFormula }
        guard let recognized = try await ocr.formulaFrame(processID: processID, windowTitle: first.title) else {
            throw ScreenFormula.Refusal.noFormula
        }
        guard first.matches(try focusedView(root, processID: processID, formulaScope: scope, deadline: deadline)),
              let repeated = try await ocr.formulaFrame(processID: processID, windowTitle: first.title),
              repeated == recognized,
              first.matches(try focusedView(root, processID: processID, formulaScope: scope, deadline: deadline)) else {
            throw ScreenFormula.Refusal.changed
        }
        return (recognized, .screenOCR)
    }

    func currentDiagram(processID: pid_t, ocr: ScreenTextOCR, deadline: Date) async throws -> ScreenDiagram.Snapshot {
        let root = AXUIElementCreateApplication(processID)
        let first = try focusedView(root, processID: processID, formulaScope: nil, deadline: deadline)
        let diagram = try await ocr.diagramFrame(processID: processID, windowTitle: first.title)
        guard first.matches(try focusedView(root, processID: processID, formulaScope: nil, deadline: deadline)) else {
            throw ScreenDiagram.Refusal.changed
        }
        return diagram
    }

    private func focusedView(
        _ root: AXUIElement, processID: pid_t, formulaScope: ScreenFormula.Scope?, deadline: Date
    ) throws -> FocusedView {
        try Task.checkCancellation()
        let remaining = min(0.85, deadline.timeIntervalSinceNow)
        guard processID > 0, AXIsProcessTrusted(), remaining > 0 else {
            throw ScreenFormula.Refusal.accessUnavailable
        }
        queryDeadline = ContinuousClock.now.advanced(by: .seconds(remaining))
        defer { queryDeadline = nil }
        guard let window = element(root, kAXFocusedWindowAttribute), hasOwner(window, processID: processID),
              string(window, kAXRoleAttribute) == kAXWindowRole,
              (attribute(window, kAXMinimizedAttribute) as? NSNumber)?.boolValue != true,
              let focus = element(root, kAXFocusedUIElementAttribute), hasOwner(focus, processID: processID) else {
            throw ScreenFormula.Refusal.accessUnavailable
        }
        guard !secure(focus), !secure(window) else { throw ScreenFormula.Refusal.protected }
        let focusRole = string(focus, kAXRoleAttribute)
        guard !focusRole.isEmpty,
              CFEqual(window, focus) || [kAXWindowAttribute, kAXTopLevelUIElementAttribute]
                .contains(where: { element(focus, $0).map { CFEqual($0, window) } == true }) else {
            throw ScreenFormula.Refusal.accessUnavailable
        }
        let title = string(window, kAXTitleAttribute)
        let text = try formulaScope.flatMap { try formulaText(focus, scope: $0) }
        try Task.checkCancellation()
        guard Date() < deadline, let current = element(root, kAXFocusedWindowAttribute), CFEqual(window, current),
              let currentFocus = element(root, kAXFocusedUIElementAttribute), CFEqual(focus, currentFocus),
              !secure(currentFocus) else { throw ScreenFormula.Refusal.changed }
        return FocusedView(window: window, focus: focus, title: title, text: text)
    }

    private func formulaText(_ focus: AXUIElement, scope: ScreenFormula.Scope) throws -> FormulaText? {
        let selectedRange = formulaRange(focus, kAXSelectedTextRangeAttribute)
        if let selectedRange, selectedRange.length > ScreenFormula.maximumVisibleUnits {
            throw ScreenFormula.Refusal.uncertain
        }
        if let selected = attribute(focus, kAXSelectedTextAttribute) as? String, !selected.isEmpty {
            guard selected.utf8.count <= ScreenFormula.maximumSelectionBytes,
                  selectedRange.map({ $0.length == selected.utf16.count }) ?? true else {
                throw ScreenFormula.Refusal.uncertain
            }
            return FormulaText(source: .selection, text: selected, location: selectedRange?.location,
                               length: selectedRange?.length)
        }
        if selectedRange.map({ $0.length > 0 }) == true { throw ScreenFormula.Refusal.uncertain }
        guard scope == .current, var visible = formulaRange(focus, kAXVisibleCharacterRangeAttribute),
              (1...ScreenFormula.maximumVisibleUnits).contains(visible.length),
              let parameter = AXValueCreate(.cfRange, &visible),
              let excerpt = formulaParameter(focus, kAXStringForRangeParameterizedAttribute, parameter) as? String,
              excerpt.utf16.count == visible.length else { return nil }
        let end = visible.location + visible.length
        let count = (attribute(focus, kAXNumberOfCharactersAttribute) as? NSNumber)?.intValue
        let startIsComplete = visible.location == 0 || visibleLine(focus, at: visible.location)?.location == visible.location
        let endIsComplete = count == end || visibleLine(focus, at: end - 1).map({ $0.location + $0.length <= end }) == true
        let text = ScreenFormula.completeVisibleLines(
            excerpt, startsAtLineBoundary: startIsComplete, endsAtLineBoundary: endIsComplete
        )
        return FormulaText(source: .visibleText, text: text, location: visible.location, length: visible.length)
    }

    private func formulaRange(_ focus: AXUIElement, _ name: String) -> CFRange? {
        decodeFormulaRange(attribute(focus, name) as CFTypeRef?)
    }

    private func visibleLine(_ focus: AXUIElement, at offset: Int) -> CFRange? {
        guard let line = formulaParameter(focus, kAXLineForIndexParameterizedAttribute, NSNumber(value: offset)) as? NSNumber,
              line.intValue >= 0,
              let range = decodeFormulaRange(formulaParameter(focus, kAXRangeForLineParameterizedAttribute, line)),
              range.location <= offset, offset < range.location + range.length else { return nil }
        return range
    }

    private func formulaParameter(_ focus: AXUIElement, _ name: String, _ parameter: CFTypeRef) -> CFTypeRef? {
        guard configureQuery(focus) else { return nil }
        var value: CFTypeRef?
        return AXUIElementCopyParameterizedAttributeValue(focus, name as CFString, parameter, &value) == .success
            ? value : nil
    }

    private func decodeFormulaRange(_ raw: CFTypeRef?) -> CFRange? {
        guard let raw, CFGetTypeID(raw) == AXValueGetTypeID() else { return nil }
        let value = unsafeDowncast(raw, to: AXValue.self)
        var range = CFRange()
        guard AXValueGetType(value) == .cfRange, AXValueGetValue(value, .cfRange, &range),
              range.location >= 0, range.length >= 0, range.location <= Int.max - range.length else { return nil }
        return range
    }

    /// Only the item's path or address. No window contents, selected text,
    /// clipboard, screen capture or application action is needed.
    func shareItem(processID: pid_t, finderSelection: Bool) -> NativeShareReference? {
        guard AXIsProcessTrusted(), !Task.isCancelled else { return nil }
        let root = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(root, 0.12)
        guard let window = element(root, kAXFocusedWindowAttribute),
              (attribute(window, kAXMinimizedAttribute) as? NSNumber)?.boolValue != true else { return nil }
        let before = observedShareItem(root: root, window: window, finderSelection: finderSelection)
        guard let before, !Task.isCancelled,
              let current = element(root, kAXFocusedWindowAttribute), CFEqual(current, window),
              observedShareItem(root: root, window: current, finderSelection: finderSelection) == before else {
            return nil
        }
        return before
    }

    /// A navigable reference is a single saved local PDF exposed by the
    /// focused window. Finder supplies it through the actual selected row.
    func pdfPath(processID: pid_t, finderSelection: Bool, deadline: Date) throws -> String? {
        try Task.checkCancellation()
        let remaining = min(0.6, deadline.timeIntervalSinceNow)
        guard remaining > 0, processID > 0, AXIsProcessTrusted() else { return nil }
        queryDeadline = ContinuousClock.now.advanced(by: .seconds(remaining))
        defer { queryDeadline = nil }
        let root = AXUIElementCreateApplication(processID)
        guard let window = element(root, kAXFocusedWindowAttribute),
              hasOwner(window, processID: processID),
              string(window, kAXRoleAttribute) == (kAXWindowRole as String),
              string(window, kAXSubroleAttribute) == (kAXStandardWindowSubrole as String),
              let minimized = attribute(window, kAXMinimizedAttribute) as? NSNumber,
              CFGetTypeID(minimized) == CFBooleanGetTypeID(), !minimized.boolValue,
              let first = observedPDF(root: root, window: window, finderSelection: finderSelection, processID: processID),
              let focused = element(root, kAXFocusedWindowAttribute), CFEqual(window, focused),
              let second = observedPDF(root: root, window: focused, finderSelection: finderSelection, processID: processID),
              second.utf8.elementsEqual(first.utf8),
              let current = element(root, kAXFocusedWindowAttribute), CFEqual(window, current),
              let minimizedAfter = attribute(current, kAXMinimizedAttribute) as? NSNumber,
              CFGetTypeID(minimizedAfter) == CFBooleanGetTypeID(), !minimizedAfter.boolValue else { return nil }
        try Task.checkCancellation()
        return first
    }

    func finderSelection(processID: pid_t, deadline: Date) throws -> [String]? {
        try Task.checkCancellation()
        let remaining = min(1.25, deadline.timeIntervalSinceNow)
        guard remaining > 0, processID > 0, AXIsProcessTrusted() else { return nil }
        queryDeadline = ContinuousClock.now.advanced(by: .seconds(remaining))
        defer { queryDeadline = nil }
        let root = AXUIElementCreateApplication(processID)
        guard let window = element(root, kAXFocusedWindowAttribute),
              hasOwner(window, processID: processID),
              string(window, kAXRoleAttribute) == (kAXWindowRole as String),
              string(window, kAXSubroleAttribute) == (kAXStandardWindowSubrole as String),
              let first = try selectedFinderPaths(root: root, window: window, processID: processID),
              let focused = element(root, kAXFocusedWindowAttribute), CFEqual(window, focused),
              let second = try selectedFinderPaths(root: root, window: focused, processID: processID),
              first.map({ Data($0.utf8) }) == second.map({ Data($0.utf8) }),
              let current = element(root, kAXFocusedWindowAttribute), CFEqual(window, current) else { return nil }
        try Task.checkCancellation()
        return first
    }

    private func selectedFinderPaths(root: AXUIElement, window: AXUIElement,
                                     processID: pid_t) throws -> [String]? {
        guard let minimized = attribute(window, kAXMinimizedAttribute) as? NSNumber,
              CFGetTypeID(minimized) == CFBooleanGetTypeID(), !minimized.boolValue else { return nil }
        var node = element(root, kAXFocusedUIElementAttribute) ?? window
        var paths: [String]?
        for _ in 0..<12 {
            try Task.checkCancellation()
            guard hasOwner(node, processID: processID) else { return nil }
            if paths == nil {
                paths = try selectedFilePaths(node, processID: processID)
            }
            if CFEqual(node, window) { return paths }
            guard let parent = element(node, kAXParentAttribute) else { return nil }
            node = parent
        }
        return nil
    }

    /// Read paths from the focused standard window without reading document contents.
    func workSessionPaths(processID: pid_t, finder: Bool, deadline: Date) throws -> (paths: [String], omitted: Int) {
        let remaining = min(1.25, deadline.timeIntervalSinceNow)
        guard remaining > 0, processID > 0, AXIsProcessTrusted() else {
            throw SageClientError.protocolError("The active workspace needs Accessibility access.")
        }
        try Task.checkCancellation()
        queryDeadline = ContinuousClock.now.advanced(by: .seconds(remaining))
        defer { queryDeadline = nil }
        let root = AXUIElementCreateApplication(processID)
        let changed = SageClientError.protocolError("The active workspace window could not be verified.")
        func focusedWindow() throws -> AXUIElement? {
            guard configureQuery(root) else { throw changed }
            var raw: CFTypeRef?
            let status = AXUIElementCopyAttributeValue(root, kAXFocusedWindowAttribute as CFString, &raw)
            if status == .noValue || status == .attributeUnsupported { return nil }
            guard status == .success, let raw, CFGetTypeID(raw) == AXUIElementGetTypeID() else { throw changed }
            let window = unsafeDowncast(raw, to: AXUIElement.self)
            guard hasOwner(window, processID: processID) else { throw changed }
            return window
        }
        func paths(in window: AXUIElement) throws -> (paths: [String], omitted: Int) {
            guard string(window, kAXRoleAttribute) == (kAXWindowRole as String),
                  string(window, kAXSubroleAttribute) == (kAXStandardWindowSubrole as String),
                  let minimized = attribute(window, kAXMinimizedAttribute) as? NSNumber,
                  CFGetTypeID(minimized) == CFBooleanGetTypeID(), !minimized.boolValue else { return ([], 0) }
            if finder {
                return (try selectedFinderPaths(root: root, window: window, processID: processID) ?? [], 0)
            }
            guard case .file(let path)? = NativeShareReference(attribute(window, kAXDocumentAttribute)) else { return ([], 0) }
            guard !windowHasUnsavedChanges(window), LocalItemOpening.validPath(path) else { return ([], 1) }
            return ([path], 0)
        }
        guard let window = try focusedWindow() else {
            guard try focusedWindow() == nil else { throw changed }
            return ([], 0)
        }
        let first = try paths(in: window)
        guard let secondWindow = try focusedWindow(), CFEqual(window, secondWindow) else { throw changed }
        let second = try paths(in: secondWindow)
        try Task.checkCancellation()
        guard let finalWindow = try focusedWindow(), CFEqual(window, finalWindow),
              first.paths.map({ Data($0.utf8) }) == second.paths.map({ Data($0.utf8) }),
              first.omitted == second.omitted else { throw changed }
        return first
    }

    private func selectedFilePaths(_ node: AXUIElement, processID: pid_t) throws -> [String]? {
        let children = try selectedElements(node, kAXSelectedChildrenAttribute)
        let rows = try selectedElements(node, kAXSelectedRowsAttribute)
        let selected = rows.isEmpty ? children : rows
        if selected.isEmpty { return nil }
        if !rows.isEmpty, !children.isEmpty {
            guard rows.count == children.count,
                  rows.allSatisfy({ row in children.contains(where: { CFEqual(row, $0) }) }) else {
                throw SageClientError.protocolError("Finder returned conflicting selection evidence")
            }
        }
        let paths = selected.compactMap { item -> String? in
            guard hasOwner(item, processID: processID),
                  case .file(let path)? = NativeShareReference(attribute(item, kAXURLAttribute)) else {
                return nil
            }
            return path
        }
        guard paths.count == selected.count, let validated = FinderSelection.paths(paths) else {
            throw SageClientError.protocolError("Every selected Finder item must expose an exact local path")
        }
        return validated
    }

    private func selectedElements(_ element: AXUIElement, _ name: String) throws -> [AXUIElement] {
        guard configureQuery(element) else { throw SageClientError.protocolError("The Finder selection request expired") }
        var count: CFIndex = 0
        let status = AXUIElementGetAttributeValueCount(element, name as CFString, &count)
        if status == .noValue || status == .attributeUnsupported { return [] }
        guard status == .success, (0...FinderSelection.maximumItems).contains(count) else {
            throw SageClientError.protocolError("Finder must expose a stable selection of up to 64 local items")
        }
        if count == 0 { return [] }
        guard configureQuery(element) else { throw SageClientError.protocolError("The Finder selection request expired") }
        var values: CFArray?
        guard AXUIElementCopyAttributeValues(element, name as CFString, 0, count, &values) == .success,
              let selection = values as? [AXUIElement], selection.count == count else {
            throw SageClientError.protocolError("Finder’s selection changed while it was being read")
        }
        return selection
    }

    private func observedPDF(root: AXUIElement, window: AXUIElement,
                             finderSelection: Bool, processID: pid_t) -> String? {
        let document: NativeShareReference?
        if finderSelection {
            document = observedShareItem(root: root, window: window, finderSelection: true, processID: processID)
        } else {
            guard !windowHasUnsavedChanges(window) else { return nil }
            document = NativeShareReference(attribute(window, kAXDocumentAttribute))
        }
        guard case .file(let path)? = document,
              LocalItemOpening.validPath(path),
              URL(fileURLWithPath: path).pathExtension.lowercased() == "pdf" else { return nil }
        return path
    }

    private func hasOwner(_ element: AXUIElement, processID: pid_t) -> Bool {
        var owner: pid_t = 0
        return AXUIElementGetPid(element, &owner) == .success && owner == processID
    }

    private func windowHasUnsavedChanges(_ window: AXUIElement) -> Bool {
        let sources = [window, element(window, kAXCloseButtonAttribute)].compactMap { $0 }
        return sources.contains { element in
            guard let value = attribute(element, kAXEditedAttribute) as? NSNumber,
                  CFGetTypeID(value) == CFBooleanGetTypeID() else { return false }
            return value.boolValue
        }
    }

    private func observedShareItem(root: AXUIElement, window: AXUIElement, finderSelection: Bool,
                                   processID: pid_t? = nil) -> NativeShareReference? {
        let deadline = Date().addingTimeInterval(0.5)
        if !finderSelection, let document = NativeShareReference(attribute(window, kAXDocumentAttribute)) {
            if case .file = document, windowHasUnsavedChanges(window) { return nil }
            return document
        }
        // Finder lists and icon views expose their selection on a container.
        // An exact AX URL is required. A row label or a folder title cannot
        // establish the selected item's path.
        var node = element(root, kAXFocusedUIElementAttribute) ?? window
        var webDocument: NativeShareReference?
        for _ in 0..<12 {
            guard Date() < deadline, !Task.isCancelled,
                  processID.map({ hasOwner(node, processID: $0) }) ?? true else { return nil }
            if finderSelection {
                let selections = [kAXSelectedChildrenAttribute, kAXSelectedRowsAttribute].compactMap {
                    attribute(node, $0) as? [AXUIElement]
                }.filter { !$0.isEmpty }
                if !selections.isEmpty {
                    guard selections.allSatisfy({ $0.count == 1 }),
                          let picked = selections.first?.first,
                          selections.allSatisfy({ CFEqual($0[0], picked) }),
                          processID.map({ hasOwner(picked, processID: $0) }) ?? true,
                          let chosen = NativeShareReference(attribute(picked, kAXURLAttribute)),
                          case .file = chosen else { return nil }
                    return chosen
                }
            } else if string(node, kAXRoleAttribute) == "AXWebArea" {
                webDocument = NativeShareReference(attribute(node, kAXURLAttribute))
            }
            if CFEqual(node, window) {
                guard case .httpsLink? = webDocument else { return nil }
                return webDocument
            }
            guard let parent = element(node, kAXParentAttribute) else { break }
            node = parent
        }
        return nil
    }

    private func attribute(_ element: AXUIElement, _ name: String) -> Any? {
        guard configureQuery(element) else { return nil }
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success else {
            return nil
        }
        return value
    }

    private func element(_ root: AXUIElement, _ name: String) -> AXUIElement? {
        guard configureQuery(root) else { return nil }
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(root, name as CFString, &value) == .success,
              let value,
              CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        return unsafeDowncast(value, to: AXUIElement.self)
    }

    private func configureQuery(_ element: AXUIElement) -> Bool {
        guard let queryDeadline else { return true }
        let remaining = ContinuousClock.now.duration(to: queryDeadline).components
        let seconds = Double(remaining.seconds) + Double(remaining.attoseconds) / 1e18
        guard seconds > 0, !Task.isCancelled else { return false }
        return AXUIElementSetMessagingTimeout(element, Float(min(0.05, seconds))) == .success
    }

    private func string(_ element: AXUIElement, _ name: String) -> String {
        String((attribute(element, name) as? String ?? "").prefix(4000))
    }

    private func label(_ element: AXUIElement) -> String {
        let title = string(element, kAXTitleAttribute)
        return title.isEmpty ? string(element, kAXDescriptionAttribute) : title
    }

    private func secure(_ element: AXUIElement) -> Bool {
        string(element, kAXSubroleAttribute).localizedCaseInsensitiveContains("secure")
            || string(element, kAXRoleAttribute).localizedCaseInsensitiveContains("password")
    }
}

/// Bounded, read-only accessibility discovery. It never invokes a control,
/// reads secure descendants, selection contents, or non-visible elements.
private actor InterfaceDiscoveryPreparation {
    func inspect(processID: pid_t) -> InterfaceDiscoveryObservation {
        guard AXIsProcessTrusted() else {
            return InterfaceDiscoveryObservation(
                accessibilityAvailable: false,
                windowTitle: "",
                controls: [],
                truncated: false
            )
        }
        let root = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(root, 0.25)
        guard let window = element(root, kAXFocusedWindowAttribute) else {
            return InterfaceDiscoveryObservation(
                accessibilityAvailable: true,
                windowTitle: "",
                controls: [],
                truncated: false
            )
        }
        AXUIElementSetMessagingTimeout(window, 0.25)
        let windowFrame = accessibilityFrame(window)
        let deadline = Date().addingTimeInterval(1.0)
        var queue: [(AXUIElement, [String], Int)] = [(window, [], 0)]
        var controls: [InterfaceControlObservation] = []
        var discoveredCount = 1
        while !queue.isEmpty && controls.count < 48
                && discoveredCount <= maxInterfaceDiscoveryNodes && Date() < deadline {
            let (item, ancestors, depth) = queue.removeFirst()
            if secure(item) { continue }
            let role = string(item, kAXRoleAttribute)
            let name = label(item)
            let semanticRole = discoverableRole(role)
            let visible = (attribute(item, "AXVisible") as? NSNumber)?.boolValue
            if visible == true, !name.isEmpty, let semanticRole {
                let identifier = string(item, kAXIdentifierAttribute)
                let semanticIdentity = identifier.isEmpty
                    ? (ancestors + [role, name]).joined(separator: "|")
                    : identifier
                let enabled = (attribute(item, "AXEnabled") as? NSNumber)?.boolValue ?? false
                let value = ["switch", "checkbox", "slider"].contains(semanticRole)
                    ? attribute(item, "AXValue").flatMap { raw -> InterfaceControlValue? in
                    guard let number = raw as? NSNumber else { return nil }
                    if CFGetTypeID(number) == CFBooleanGetTypeID() {
                        return semanticRole == "switch" || semanticRole == "checkbox"
                            ? .boolean(number.boolValue) : nil
                    }
                    if semanticRole == "checkbox" || semanticRole == "switch" {
                        guard number.intValue == 0 || number.intValue == 1 else { return nil }
                        return .boolean(number.intValue == 1)
                    }
                    guard semanticRole == "slider" else { return nil }
                    let value = number.doubleValue
                    return value.isFinite ? .number(value) : nil
                } : nil
                let stepValue = semanticRole == "slider"
                    ? (attribute(item, "AXValueIncrement") as? NSNumber)?.doubleValue : nil
                let step = stepValue.flatMap { $0.isFinite && $0 > 0 ? $0 : nil }
                let minimumValue = semanticRole == "slider"
                    ? (attribute(item, "AXMinValue") as? NSNumber)?.doubleValue : nil
                let minimum = minimumValue.flatMap { $0.isFinite ? $0 : nil }
                let maximumValue = semanticRole == "slider"
                    ? (attribute(item, "AXMaxValue") as? NSNumber)?.doubleValue : nil
                let maximum = maximumValue.flatMap { $0.isFinite ? $0 : nil }
                let visibleFrame = windowFrame.flatMap { frame in
                    accessibilityFrame(item).flatMap { clippedAccessibilityFrame($0, within: frame) }
                }
                controls.append(InterfaceControlObservation(
                    identifier: controlIdentityDigest(semanticIdentity),
                    role: semanticRole,
                    label: String(name.prefix(256)),
                    enabled: enabled,
                    ancestors: ancestors.suffix(4).map { String($0.prefix(64)) },
                    bounds: windowFrame.flatMap { frame in
                        visibleFrame.flatMap { normalizedControlBounds($0, within: frame) }
                    },
                    screenFrame: visibleFrame,
                    value: value,
                    step: step,
                    minimum: minimum,
                    maximum: maximum
                ))
            }
            guard depth < 8,
                  let children = attribute(item, kAXChildrenAttribute) as? [AXUIElement] else { continue }
            let ancestorNames = (ancestors + [String(name.prefix(64))]).suffix(4)
            for child in children.prefix(max(0, maxInterfaceDiscoveryNodes - discoveredCount)) {
                queue.append((child, Array(ancestorNames), depth + 1))
                discoveredCount += 1
            }
        }
        return InterfaceDiscoveryObservation(
            accessibilityAvailable: true,
            windowTitle: String(string(window, kAXTitleAttribute).prefix(256)),
            controls: controls,
            truncated: !queue.isEmpty || controls.count >= 48
                || discoveredCount >= maxInterfaceDiscoveryNodes
        )
    }

    func highlightFrame(
        processID: pid_t,
        windowTitle expectedWindowTitle: String,
        controlID: String,
        role expectedRole: String,
        label expectedLabel: String
    ) -> CGRect? {
        guard AXIsProcessTrusted(), controlID.count == 64 else { return nil }
        let root = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(root, 0.25)
        guard let window = element(root, kAXFocusedWindowAttribute),
              string(window, kAXTitleAttribute) == expectedWindowTitle,
              let windowFrame = accessibilityFrame(window) else { return nil }
        AXUIElementSetMessagingTimeout(window, 0.25)
        let deadline = Date().addingTimeInterval(0.75)
        var queue: [(AXUIElement, [String], Int)] = [(window, [], 0)]
        var visited = 0
        var matches: [CGRect] = []
        while !queue.isEmpty, visited < maxInterfaceDiscoveryNodes, Date() < deadline {
            let (item, ancestors, depth) = queue.removeFirst()
            visited += 1
            AXUIElementSetMessagingTimeout(item, 0.25)
            if !secure(item) {
                let rawRole = string(item, kAXRoleAttribute)
                let name = label(item)
                if (attribute(item, "AXVisible") as? NSNumber)?.boolValue == true,
                   discoverableRole(rawRole) == expectedRole,
                   name == expectedLabel, !name.isEmpty {
                    let identifier = string(item, kAXIdentifierAttribute)
                    let semanticIdentity = identifier.isEmpty
                        ? (ancestors + [rawRole, name]).joined(separator: "|")
                        : identifier
                    if controlIdentityDigest(semanticIdentity) == controlID,
                       let frame = accessibilityFrame(item).flatMap({ clippedAccessibilityFrame($0, within: windowFrame) }) {
                        matches.append(frame.rect)
                    }
                }
            }
            guard depth < 8,
                  let children = attribute(item, kAXChildrenAttribute) as? [AXUIElement] else { continue }
            let ancestorNames = (ancestors + [String(label(item).prefix(64))]).suffix(4)
            for child in children.prefix(max(0, maxInterfaceDiscoveryNodes - visited)) {
                queue.append((child, Array(ancestorNames), depth + 1))
            }
        }
        guard Date() < deadline, queue.isEmpty, matches.count == 1 else { return nil }
        return matches.first
    }

    private func discoverableRole(_ role: String) -> String? {
        switch role {
        case "AXSlider": "slider"
        case "AXCheckBox": "checkbox"
        case "AXSwitch": "switch"
        case "AXButton": "button"
        case "AXRadioButton": "radio_button"
        case "AXPopUpButton": "popup_button"
        case "AXMenuButton": "menu_button"
        case "AXMenuItem": "menu_item"
        case "AXTab": "tab"
        case "AXLink": "link"
        case "AXDisclosureTriangle": "disclosure_triangle"
        case "AXTextField": "text_field"
        case "AXTextArea": "text_area"
        default: nil
        }
    }

    /// Rebind one reviewed semantic anchor in the focused window, make a
    /// bounded reversible change, and restore the exact captured AXValue.
    /// This method intentionally contains no suspension point after dispatch:
    /// task cancellation cannot interrupt the required restoration attempt.
    func probe(processID: pid_t, controlID: String, kind: NativeProbeKind) throws -> InterfaceProbeReceipt {
        try Task.checkCancellation()
        guard AXIsProcessTrusted() else { throw probeFailure("Accessibility access is required for a learning probe") }
        guard controlID.count == 64,
              controlID.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) }) else {
            throw probeFailure("The semantic control identity is invalid")
        }
        let root = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(root, 0.25)
        guard let window = element(root, kAXFocusedWindowAttribute) else {
            throw probeFailure("The approved application's focused window is unavailable")
        }
        AXUIElementSetMessagingTimeout(window, 0.25)
        let deadline = Date().addingTimeInterval(1.0)
        var queue: [(AXUIElement, [String], Int)] = [(window, [], 0)]
        var matches: [(AXUIElement, String, String)] = []
        var visited = 0
        while !queue.isEmpty && visited < 512 && Date() < deadline {
            let (item, ancestors, depth) = queue.removeFirst()
            visited += 1
            AXUIElementSetMessagingTimeout(item, 0.25)
            if !secure(item) {
                let role = string(item, kAXRoleAttribute)
                let name = label(item)
                let visible = (attribute(item, "AXVisible") as? NSNumber)?.boolValue == true
                if visible, !name.isEmpty,
                   ["AXSlider", "AXCheckBox", "AXSwitch"].contains(role) {
                    let automationID = string(item, kAXIdentifierAttribute)
                    let semanticIdentity = automationID.isEmpty
                        ? (ancestors + [role, name]).joined(separator: "|")
                        : automationID
                    if controlIdentityDigest(semanticIdentity) == controlID {
                        matches.append((item, role, name))
                    }
                }
            }
            guard depth < 8,
                  let children = attribute(item, kAXChildrenAttribute) as? [AXUIElement] else { continue }
            let ancestorNames = Array((ancestors + [label(item)]).suffix(6))
            for child in children.prefix(max(0, 512 - visited)) {
                queue.append((child, ancestorNames, depth + 1))
            }
        }
        guard Date() < deadline, matches.count == 1, let (control, role, controlLabel) = matches.first else {
            throw probeFailure("The approved control is missing, ambiguous, or the interface changed")
        }
        guard safeProbeLabel(controlLabel),
              (attribute(control, "AXEnabled") as? NSNumber)?.boolValue == true else {
            throw probeFailure("The approved control is disabled or outside the reversible probe policy")
        }
        let expectedRoleMatches = (kind == .restoreSliderValue && role == "AXSlider")
            || (kind == .restoreToggleState && (role == "AXCheckBox" || role == "AXSwitch"))
        guard expectedRoleMatches else { throw probeFailure("The approved probe kind no longer matches this control") }
        var settable = DarwinBoolean(false)
        guard AXUIElementIsAttributeSettable(control, kAXValueAttribute as CFString, &settable) == .success,
              settable.boolValue,
              let original = probeValue(attribute(control, kAXValueAttribute), role: role) else {
            throw probeFailure("The approved control does not expose a writable, typed value")
        }
        let beforeTime = Date()

        let initialValue: InterfaceControlValue
        let changedValue: InterfaceControlValue
        switch (kind, original) {
        case (.restoreToggleState, .boolean(let value)):
            initialValue = .boolean(value)
            changedValue = .boolean(!value)
        case (.restoreSliderValue, .number(let value)):
            guard let increment = (attribute(control, "AXValueIncrement") as? NSNumber)?.doubleValue,
                  let minimum = (attribute(control, "AXMinValue") as? NSNumber)?.doubleValue,
                  let maximum = (attribute(control, "AXMaxValue") as? NSNumber)?.doubleValue,
                  value.isFinite, increment.isFinite, increment > 0, increment <= 1,
                  minimum.isFinite, maximum.isFinite, minimum < maximum,
                  value >= minimum, value <= maximum else {
                throw probeFailure("The slider does not expose a bounded step of at most one unit")
            }
            let next = value + increment <= maximum ? value + increment : value - increment
            guard next.isFinite, next >= minimum, next <= maximum, next != value else {
                throw probeFailure("The slider has no safe adjacent value to test")
            }
            initialValue = .number(value)
            changedValue = .number(next)
        default:
            throw probeFailure("The approved control value type is not reversible")
        }

        try Task.checkCancellation()
        var restorationStillRequired = false
        defer {
            if restorationStillRequired {
                _ = AXUIElementSetAttributeValue(control, kAXValueAttribute as CFString, axValue(initialValue))
            }
        }
        restorationStillRequired = true
        let setStatus = AXUIElementSetAttributeValue(control, kAXValueAttribute as CFString, axValue(changedValue))
        let changedReadback = probeValue(attribute(control, kAXValueAttribute), role: role)
        let changedTime = monotonicTimestamp(after: beforeTime)

        // Restoration runs even when the attempted mutation returned an AX
        // error; that return can be uncertain after an accessibility timeout.
        let restoreStatus = AXUIElementSetAttributeValue(control, kAXValueAttribute as CFString, axValue(initialValue))
        let restoredReadback = probeValue(attribute(control, kAXValueAttribute), role: role)
        let restoredTime = monotonicTimestamp(after: changedTime)
        let restorationVerified = restoreStatus == .success && restoredReadback == initialValue
        if restorationVerified { restorationStillRequired = false }
        guard setStatus == .success,
              let changedReadback,
              let restoredReadback,
              changedReadback == changedValue,
              changedReadback != initialValue,
              restorationVerified else {
            throw probeFailure("The control change or exact restoration could not be independently verified")
        }
        return InterfaceProbeReceipt(
            controlID: controlID,
            observations: [
                InterfaceProbeReadback(value: initialValue, observedAt: beforeTime),
                InterfaceProbeReadback(value: changedReadback, observedAt: changedTime),
                InterfaceProbeReadback(value: restoredReadback, observedAt: restoredTime),
            ],
            restorationVerified: true
        )
    }

    private func probeValue(_ raw: CFTypeRef?, role: String) -> InterfaceControlValue? {
        guard let number = raw as? NSNumber else { return nil }
        if role == "AXCheckBox" || role == "AXSwitch" {
            if CFGetTypeID(number) == CFBooleanGetTypeID() { return .boolean(number.boolValue) }
            guard number.intValue == 0 || number.intValue == 1 else { return nil }
            return .boolean(number.intValue == 1)
        }
        let value = number.doubleValue
        return value.isFinite ? .number(value) : nil
    }

    func readControl(processID: pid_t, controlID: String) throws -> InterfaceControlReadback {
        let (control, role, name, ancestors) = try exactControl(processID: processID, controlID: controlID)
        guard let value = probeValue(attribute(control, kAXValueAttribute), role: axRole(for: role)) else {
            throw probeFailure("The learned control no longer exposes a supported typed value")
        }
        return InterfaceControlReadback(
            controlID: controlID,
            role: role,
            label: name,
            ancestors: ancestors,
            enabled: (attribute(control, "AXEnabled") as? NSNumber)?.boolValue ?? false,
            value: value,
            observedAt: Date()
        )
    }

    /// Apply one exact typed value through the reviewed accessibility anchor.
    /// The caller performs an additional, separate read request for verification.
    func setControlValue(
        processID: pid_t,
        controlID: String,
        expectedRole: String,
        expectedLabel: String,
        expectedAncestors: [String],
        value: InterfaceControlValue
    ) throws -> Bool {
        let (control, role, name, ancestors) = try exactControl(processID: processID, controlID: controlID)
        guard role == expectedRole,
              name == expectedLabel,
              ancestors == expectedAncestors,
              safeProbeLabel(name),
              (attribute(control, "AXEnabled") as? NSNumber)?.boolValue == true else {
            throw probeFailure("The learned control no longer matches its approved semantic anchor")
        }
        switch (role, value) {
        case ("slider", .number(let requested)):
            guard requested.isFinite,
                  let current = (attribute(control, kAXValueAttribute) as? NSNumber)?.doubleValue,
                  current.isFinite,
                  let step = (attribute(control, "AXValueIncrement") as? NSNumber)?.doubleValue,
                  step.isFinite, step > 0, step <= 1,
                  let minimum = (attribute(control, "AXMinValue") as? NSNumber)?.doubleValue,
                  minimum.isFinite,
                  let maximum = (attribute(control, "AXMaxValue") as? NSNumber)?.doubleValue,
                  maximum.isFinite, minimum < maximum,
                  requested >= minimum, requested <= maximum else {
                throw probeFailure("The current slider range does not support the requested value")
            }
            let grid = (requested - minimum) / step
            guard grid.isFinite, abs(grid - grid.rounded()) <= 1e-7 * max(abs(grid), 1) else {
                throw probeFailure("The requested slider value is outside its current step grid")
            }
        case ("checkbox", .boolean), ("switch", .boolean):
            break
        default:
            throw probeFailure("The requested value type does not match the learned control role")
        }
        var settable = DarwinBoolean(false)
        guard AXUIElementIsAttributeSettable(control, kAXValueAttribute as CFString, &settable) == .success,
              settable.boolValue else {
            throw probeFailure("The learned control is no longer writable")
        }
        // This return code is diagnostic only. The Rust verifier makes a new
        // adapter request and independently reads the post-dispatch value.
        return AXUIElementSetAttributeValue(
            control,
            kAXValueAttribute as CFString,
            axValue(value)
        ) == .success
    }

    private func exactControl(
        processID: pid_t,
        controlID: String
    ) throws -> (AXUIElement, String, String, [String]) {
        guard AXIsProcessTrusted(), controlID.count == 64,
              controlID.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) }) else {
            throw probeFailure("Accessibility permission or learned control identity is invalid")
        }
        let root = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(root, 0.25)
        guard let window = element(root, kAXFocusedWindowAttribute) else {
            throw probeFailure("The signed application's focused window is unavailable")
        }
        AXUIElementSetMessagingTimeout(window, 0.25)
        let deadline = Date().addingTimeInterval(1)
        var queue: [(AXUIElement, [String], Int)] = [(window, [], 0)]
        var matches: [(AXUIElement, String, String, [String])] = []
        var visited = 0
        while !queue.isEmpty && visited < maxInterfaceDiscoveryNodes && Date() < deadline {
            let (item, ancestors, depth) = queue.removeFirst()
            visited += 1
            AXUIElementSetMessagingTimeout(item, 0.25)
            if !secure(item), let role = discoverableRole(string(item, kAXRoleAttribute)) {
                let name = label(item)
                let visible = (attribute(item, "AXVisible") as? NSNumber)?.boolValue == true
                if visible, !name.isEmpty, ["slider", "checkbox", "switch"].contains(role) {
                    let identifier = string(item, kAXIdentifierAttribute)
                    let identity = identifier.isEmpty
                        ? (ancestors + [string(item, kAXRoleAttribute), name]).joined(separator: "|")
                        : identifier
                    if controlIdentityDigest(identity) == controlID {
                        matches.append((item, role, String(name.prefix(256)), Array(ancestors.suffix(4))))
                    }
                }
            }
            guard depth < 8,
                  let children = attribute(item, kAXChildrenAttribute) as? [AXUIElement] else { continue }
            let ancestorNames = Array((ancestors + [String(label(item).prefix(64))]).suffix(4))
            for child in children.prefix(max(0, maxInterfaceDiscoveryNodes - visited)) {
                queue.append((child, ancestorNames, depth + 1))
            }
        }
        guard Date() < deadline, matches.count == 1, let exact = matches.first else {
            throw probeFailure("The learned control is missing or ambiguous in the focused window")
        }
        return exact
    }

    private func axRole(for semanticRole: String) -> String {
        switch semanticRole {
        case "checkbox": "AXCheckBox"
        case "switch": "AXSwitch"
        default: "AXSlider"
        }
    }

    private func axValue(_ value: InterfaceControlValue) -> CFTypeRef {
        switch value {
        case .boolean(let value): NSNumber(value: value)
        case .number(let value): NSNumber(value: value)
        }
    }

    private func safeProbeLabel(_ label: String) -> Bool {
        let normalized = label.lowercased()
        let denied = [
            "send", "submit", "delete", "remove", "purchase", "buy", "pay", "publish",
            "security", "password", "privacy", "account", "install", "uninstall", "reset",
            "erase", "wipe", "logout", "sign out", "share", "connect", "disconnect",
            "microphone", "camera", "location", "firewall", "encryption",
        ]
        return !label.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !denied.contains(where: normalized.contains)
    }

    private func monotonicTimestamp(after previous: Date) -> Date {
        let current = Date()
        return current > previous.addingTimeInterval(0.002)
            ? current
            : previous.addingTimeInterval(0.002)
    }

    private func probeFailure(_ message: String) -> Error {
        SageClientError.protocolError(message)
    }

    private func controlIdentityDigest(_ identity: String) -> String {
        SHA256.hash(data: Data(identity.utf8))
            .map { String(format: "%02x", $0) }
            .joined()
    }

    private func attribute(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success else { return nil }
        return value
    }

    private func element(_ root: AXUIElement, _ name: String) -> AXUIElement? {
        guard let value = attribute(root, name), CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        return unsafeDowncast(value, to: AXUIElement.self)
    }

    private func string(_ element: AXUIElement, _ name: String) -> String {
        String((attribute(element, name) as? String ?? "").prefix(512))
    }

    private func label(_ element: AXUIElement) -> String {
        let title = string(element, kAXTitleAttribute)
        if !title.isEmpty { return title }
        let description = string(element, kAXDescriptionAttribute)
        if !description.isEmpty { return description }
        return string(element, kAXPlaceholderValueAttribute)
    }

    private func secure(_ element: AXUIElement) -> Bool {
        string(element, kAXSubroleAttribute).localizedCaseInsensitiveContains("secure")
            || string(element, kAXRoleAttribute).localizedCaseInsensitiveContains("password")
    }
}

/// Native OS access lives in the client; only an authenticated core request can
/// reach this adapter. It never plans, approves, or grants filesystem access.
@MainActor
final class PlatformAdapter {
    private var previousApplication: NSRunningApplication?
    private var activationObserver: NSObjectProtocol?
    private var usedGrants: [String: Date] = [:]
    private var dispatchedExecutionRequests: Set<String> = []
    private struct CloseAnchor: Codable, Equatable {
        let binding_id: String
        let process_id: UInt32
        let expires_at_unix_ms: Int64
    }
    private struct PreparedClose {
        let app: NSRunningApplication
        let target: Sage_Ipc_V2_ApplicationTarget
        let anchor: CloseAnchor
        var dispatched = false
    }
    private var preparedCloses: [String: PreparedClose] = [:]
    private let applicationPreparation = ApplicationIdentityPreparation()
    private let referencePreparation = FocusedReferencePreparation()
    private let editorWatch = EditorWatchReader()
    private let discoveryPreparation = InterfaceDiscoveryPreparation()
    private let controlHighlightOverlay = ControlHighlightOverlayController()
    private let textEntryPreparation = NativeTextEntryPreparation()
    private let editingPreparation = NativeEditingPreparation()
    private let documentImages = NativeDocumentImagePreparation()
    private let lineWrap = NativeEditorLineWrap()
    private let windowPreparation = NativeWindowPreparation()
    private let pdfNavigation = PDFNavigationController()
    private let controlActivation = NativeControlActivation()
    private let screenTextOCR = ScreenTextOCR()

    init() {
        previousApplication = NSWorkspace.shared.frontmostApplication
        activationObserver = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didActivateApplicationNotification, object: nil, queue: .main
        ) { [weak self] note in
            guard let app = note.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication,
                  app.processIdentifier != ProcessInfo.processInfo.processIdentifier else { return }
            MainActor.assumeIsolated { self?.previousApplication = app }
        }
    }

    func handle(_ request: Sage_Ipc_V2_AdapterRequest) async -> Sage_Ipc_V2_AdapterResult {
        var result = Sage_Ipc_V2_AdapterResult()
        result.requestID = request.requestID
        do {
            try Task.checkCancellation()
            guard request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else { throw failure("Adapter request expired") }
            let decoded = try JSONSerialization.jsonObject(with: Data(request.json.utf8)) as? [String: Any]
            let payload = decoded ?? [:]
            let data: [String: Any]
            switch request.operation {
            case "readiness":
                data = ["accessibility_allowed": AXIsProcessTrusted()]
            case "reference": data = try await reference(payload)
            case ScreenDiagram.operation:
                guard !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget,
                      decoded?.isEmpty == true else { throw failure("Invalid current diagram request.") }
                data = try await currentDiagram(deadline: requestDeadline(request))
            case ApplicationMenu.operation:
                guard !request.hasGrant, !request.hasBrowserTarget, decoded?.isEmpty == true,
                      let app = currentExternalApplication(), !app.isTerminated, !app.isHidden,
                      app.processIdentifier > 0, app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
                      excludedReference(app) == nil, let bundle = app.bundleURL,
                      let rawName = app.localizedName, let name = ApplicationMenu.boundedTitle(rawName) else {
                    throw ApplicationMenu.ReadError.unavailable
                }
                let target = if request.hasApplicationTarget { request.applicationTarget }
                    else { try await applicationPreparation.inspect(bundle) }
                try await validateControlApplication(app, target: target)
                let processID = app.processIdentifier
                let deadline = requestDeadline(request)
                let scanner = Task.detached(priority: .utility) {
                    try ApplicationMenu.read(processID: processID, deadline: deadline)
                }
                let snapshot = try await withTaskCancellationHandler {
                    try await scanner.value
                } onCancel: { scanner.cancel() }
                let observedAt = Date()
                try await validateControlApplication(app, target: target)
                guard !app.isHidden, Date() < deadline else { throw ApplicationMenu.ReadError.changed }
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
                result.effectState = .notDispatched
                let entries = snapshot.entries.map { entry in
                    var row: [String: Any] = ["path": entry.path]
                    if let enabled = entry.enabled { row["enabled"] = enabled }
                    return row
                }
                data = ["application_name": name, "truncated": snapshot.truncated, "entries": entries,
                        "observed_at_unix_ms": Int64(observedAt.timeIntervalSince1970 * 1_000)]
            case "read_current_formula":
                guard !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget,
                      Set(payload.keys) == ["scope"], let raw = payload["scope"] as? String,
                      let scope = ScreenFormula.Scope(rawValue: raw) else {
                    throw failure("Invalid current formula request.")
                }
                data = try await currentFormula(scope, deadline: requestDeadline(request))
            case "prepare_editor_watch":
                guard !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget,
                      decoded?.isEmpty == true, AXIsProcessTrusted(),
                      let app = currentExternalApplication(), !app.isTerminated,
                      app.processIdentifier > 0,
                      app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
                      let bundle = app.bundleURL, let name = app.localizedName,
                      excludedReference(app) == nil else { throw EditorWatchError.unavailable }
                let target = try await applicationPreparation.inspect(bundle)
                try await validateControlApplication(app, target: target)
                let anchor = try await editorWatch.prepare(
                    processID: app.processIdentifier, name: name, deadline: requestDeadline(request)
                )
                try Task.checkCancellation()
                guard currentExternalApplication()?.processIdentifier == app.processIdentifier,
                      Date() < requestDeadline(request), excludedReference(app) == nil else {
                    throw EditorWatchError.changed
                }
                result.applicationTarget = target
                result.observedProcessID = UInt32(app.processIdentifier)
                data = ["anchor": try JSONSerialization.jsonObject(with: JSONEncoder().encode(anchor))]
            case "refresh_editor_watch":
                guard !request.hasGrant, request.hasApplicationTarget, !request.hasBrowserTarget,
                      Set(payload.keys) == ["anchor"] else { throw EditorWatchError.changed }
                let anchor = try decodeEditorAnchor(payload)
                guard let app = currentExternalApplication(), app.processIdentifier == anchor.process_id else {
                    throw EditorWatchError.changed
                }
                try await validateControlApplication(app, target: request.applicationTarget)
                try await editorWatch.refresh(anchor, deadline: requestDeadline(request))
                try Task.checkCancellation()
                guard currentExternalApplication()?.processIdentifier == anchor.process_id,
                      Date() < requestDeadline(request) else { throw EditorWatchError.changed }
                data = ["bound": true]
            case "sample_editor_watch", "finish_editor_watch":
                guard !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget,
                      Set(payload.keys) == ["watch_id"], let raw = payload["watch_id"] as? String,
                      let id = UUID(uuidString: raw) else { throw EditorWatchError.changed }
                if request.operation == "finish_editor_watch" {
                    await editorWatch.finish(id)
                    data = [:]
                } else {
                    data = try await sampleEditorWatch(id, deadline: requestDeadline(request)).json
                }
            case "resolve_pdf_reference":
                guard !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget,
                      decoded?.isEmpty == true else { throw failure("Invalid current PDF request") }
                data = try await resolvePDFReference(deadline: Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000))
            case "resolve_finder_selection":
                guard !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget,
                      payload.isEmpty else { throw failure("Invalid Finder selection request") }
                data = try await resolveFinderSelection(
                    deadline: Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000)
                )
            case NativeDocumentImagePreparation.prepareOperation:
                guard !request.hasGrant, request.hasApplicationTarget, !request.hasBrowserTarget,
                      decoded?.isEmpty == true else { throw DocumentImageError.changed }
                let target = request.applicationTarget
                let app = try documentImageApplication(target)
                let deadline = requestDeadline(request)
                let anchor = try await documentImages.prepare(target: target, processID: app.processIdentifier, deadline: deadline)
                try Task.checkCancellation()
                guard Date() < deadline, try documentImageApplication(target).isEqual(app) else {
                    throw DocumentImageError.changed
                }
                result.applicationTarget = target
                result.observedProcessID = UInt32(app.processIdentifier)
                data = ["anchor": try JSONSerialization.jsonObject(with: JSONEncoder().encode(anchor))]
            case NativeDocumentImagePreparation.recheckOperation, NativeDocumentImagePreparation.observeOperation:
                let observing = request.operation == NativeDocumentImagePreparation.observeOperation
                guard !request.hasGrant, request.hasApplicationTarget, !request.hasBrowserTarget,
                      Set(payload.keys) == (observing ? ["anchor", "review_digest"] : ["anchor"]),
                      let raw = payload["anchor"] else { throw DocumentImageError.changed }
                let target = request.applicationTarget
                let app = try documentImageApplication(target)
                let deadline = requestDeadline(request)
                let anchor = try JSONDecoder().decode(NativeDocumentImageAnchor.self, from: JSONSerialization.data(withJSONObject: raw))
                if observing {
                    guard let digest = payload["review_digest"] as? String,
                          LocalItemOpening.validDigest(digest) else { throw DocumentImageError.changed }
                    let proof = try await documentImages.observe(anchor, target: target, processID: app.processIdentifier,
                                                                reviewDigest: digest, deadline: deadline)
                    data = ["review_digest": digest, "document_id_sha256": anchor.documentIDSHA256,
                            "source_sha256": proof.sha256, "image_count": proof.count]
                } else {
                    try await documentImages.recheck(anchor, target: target, processID: app.processIdentifier, deadline: deadline)
                    data = ["bound": true]
                }
                try Task.checkCancellation()
                guard Date() < deadline, try documentImageApplication(target).isEqual(app) else {
                    throw DocumentImageError.changed
                }
                result.applicationTarget = target
                result.observedProcessID = UInt32(app.processIdentifier)
            case NativeEditorLineWrap.prepareOperation:
                guard !request.hasGrant, request.hasApplicationTarget, !request.hasBrowserTarget,
                      Set(payload.keys) == ["enabled"], let enabled = payload["enabled"] as? NSNumber,
                      CFGetTypeID(enabled) == CFBooleanGetTypeID() else { throw NativeLineWrapError.changed }
                let target = request.applicationTarget
                let app = try await controlApplication(target)
                let anchor = try await lineWrap.prepare(target: target, processID: app.processIdentifier,
                                                        enabled: enabled.boolValue, deadline: requestDeadline(request))
                try await validateControlApplication(app, target: target)
                result.applicationTarget = target
                result.observedProcessID = UInt32(app.processIdentifier)
                data = ["anchor": try JSONSerialization.jsonObject(with: JSONEncoder().encode(anchor))]
            case NativeEditorLineWrap.recheckOperation, NativeEditorLineWrap.observeOperation:
                guard !request.hasGrant, request.hasApplicationTarget, !request.hasBrowserTarget,
                      Set(payload.keys) == ["anchor"], let raw = payload["anchor"] else { throw NativeLineWrapError.changed }
                let target = request.applicationTarget
                let app = try await controlApplication(target)
                let anchor = try JSONDecoder().decode(NativeLineWrapAnchor.self, from: JSONSerialization.data(withJSONObject: raw))
                let deadline = requestDeadline(request)
                if request.operation == NativeEditorLineWrap.observeOperation {
                    let readback = try await lineWrap.observe(anchor, target: target, processID: app.processIdentifier, deadline: deadline)
                    data = ["readback": try JSONSerialization.jsonObject(with: JSONEncoder().encode(readback))]
                } else {
                    try await lineWrap.recheck(anchor, target: target, processID: app.processIdentifier, deadline: deadline)
                    data = ["bound": true]
                }
                try await validateControlApplication(app, target: target)
                result.applicationTarget = target
                result.observedProcessID = UInt32(app.processIdentifier)
            case "observe_pdf_navigation":
                guard !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget else {
                    throw failure("Invalid PDF view observation request")
                }
                data = try await pdfNavigation.observe(request: request, payload: payload)
            case "resolve_share_reference":
                guard !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget,
                      Set(payload.keys) == ["source"], let source = payload["source"] as? String,
                      ["foreground", "file", "https_link"].contains(source),
                      let app = currentExternalApplication(), !app.isTerminated,
                      app.processIdentifier > 0,
                      app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
                      let identifier = app.bundleIdentifier, !identifier.isEmpty,
                      excludedReference(app) == nil else {
                    throw failure("The current item is unavailable or excluded from observation")
                }
                let processID = app.processIdentifier
                let item = await referencePreparation.shareItem(processID: processID,
                    finderSelection: identifier.lowercased() == "com.apple.finder")
                try Task.checkCancellation()
                guard request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000),
                      !app.isTerminated, currentExternalApplication()?.processIdentifier == processID,
                      excludedReference(app) == nil, let item, item.matches(source) else {
                    throw failure("Identify one current file or HTTPS page, or supply its exact path or link")
                }
                data = ["application_id": identifier, "process_id": processID, "content": item.json]
            case "observe": data = try observe(payload)
            case "read_application_capabilities", "verify_application_capabilities":
                guard !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget,
                      Set(payload.keys) == ["query", "learned"], request.json.utf8.count <= 24 * 1024 else {
                    throw failure("Invalid installed app capability request")
                }
                let lookup = try JSONDecoder().decode(InstalledApplicationCapabilities.Request.self, from: Data(request.json.utf8))
                let deadline = requestDeadline(request)
                let scanner = Task.detached(priority: .utility) {
                    try InstalledApplicationCapabilities.search(lookup, deadline: deadline)
                }
                let report = try await withTaskCancellationHandler {
                    try await scanner.value
                } onCancel: { scanner.cancel() }
                try Task.checkCancellation()
                data = try JSONSerialization.jsonObject(with: JSONEncoder().encode(report)) as? [String: Any] ?? [:]
            case "foreground_application_context":
                guard payload.isEmpty,
                      let app = currentExternalApplication(), !app.isTerminated,
                      app.processIdentifier > 0,
                      app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
                      excludedReference(app) == nil,
                      let identifier = app.bundleIdentifier, !identifier.isEmpty,
                      let name = app.localizedName, !name.isEmpty,
                      name.utf8.count <= 256, identifier.utf8.count <= 256,
                      !name.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains),
                      currentExternalApplication()?.processIdentifier == app.processIdentifier else {
                    throw failure("The current application is unavailable, changed or excluded from observation")
                }
                // NSWorkspace metadata only: no AX tree, window title, content,
                // screenshot, signature preparation, launch or activation.
                // This observation is never an application execution target.
                data = ["available":true, "application_name":name, "application_identifier":identifier,
                        "process_id":app.processIdentifier, "foreground_unchanged":true,
                        "observed_at_unix_ms":Int64(Date().timeIntervalSince1970 * 1000)]
            case "observe_work_session_application":
                guard !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget,
                      decoded?.isEmpty == true, let app = currentExternalApplication(),
                      !app.isTerminated, !app.isHidden, app.processIdentifier > 0,
                      app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
                      excludedReference(app) == nil, let bundle = app.bundleURL else {
                    throw failure("An eligible active app is unavailable.")
                }
                let target = try await applicationPreparation.inspect(bundle)
                try await validateControlApplication(app, target: target)
                let deadline = requestDeadline(request)
                let processID = app.processIdentifier
                let focused = try await referencePreparation.workSessionPaths(
                    processID: processID, finder: target.identifier == "com.apple.finder", deadline: deadline
                )
                try Task.checkCancellation()
                guard Date() < deadline, !app.isTerminated, !app.isHidden, excludedReference(app) == nil,
                      currentExternalApplication()?.processIdentifier == processID else {
                    throw failure("The active application changed during workspace capture.")
                }
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
                data = ["paths": focused.paths, "omitted": focused.omitted]
            case "application_identity":
                let identifier = payload["application"] as? String ?? ""
                do {
                    let url = try resolveApplication(identifier)
                    result.applicationTarget = try await applicationPreparation.inspect(url)
                    data = [:]
                } catch InstalledApplicationResolver.ResolutionError.unavailable
                    where payload["allow_missing"] as? Bool == true {
                    // Name lookup only. A missing app lets Core decide whether
                    // the literal grammar applies before it creates any action.
                    // Ambiguous names and signature failures remain failures.
                    data = ["resolution": "not_found"]
                }
            case ScreenshotLocation.operation:
                guard payload.isEmpty, !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget else {
                    throw ScreenshotLocation.LocationError.invalid
                }
                data = ["root": try ScreenshotLocation.directory()]
            case "prepare_local_item":
                guard !request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget else {
                    throw LocalItemOpenError.invalidReview
                }
                let (target, metadata) = try await prepareLocalItem(payload)
                result.applicationTarget = target
                data = metadata
            case "observe_local_item":
                guard !request.hasGrant, request.hasApplicationTarget, !request.hasBrowserTarget,
                      Set(payload.keys) == ["review_json", "process_id"],
                      let processID = payload["process_id"] as? UInt32, let pid = pid_t(exactly: processID), pid > 0 else {
                    throw LocalItemOpenError.invalidReview
                }
                let target = request.applicationTarget
                let (review, digest) = try LocalItemOpenReview.decode(payload["review_json"], application: target)
                let app = try exactRunning(target)
                guard app.processIdentifier == pid else { throw LocalItemOpenError.changed }
                try await Task.detached(priority: .userInitiated) {
                    try SignedApplicationIdentity.validateProcess(pid, target: target)
                    try review.revalidate()
                }.value
                let deadline = Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000)
                let observedPath = try await windowPreparation.observeLocalItem(processID: pid, expected: review.url, deadline: deadline)
                try await validateControlApplication(app, target: target)
                try await Task.detached(priority: .userInitiated) { try review.revalidate() }.value
                try Task.checkCancellation()
                guard Date() < deadline, !app.isTerminated,
                      NSWorkspace.shared.frontmostApplication?.processIdentifier == pid else { throw LocalItemOpenError.changed }
                result.applicationTarget = target
                result.observedProcessID = processID
                data = ["review_digest": digest, "path_sha256": observedPath]
            case "foreground_application_identity":
                guard let app = currentExternalApplication(), !app.isTerminated,
                      app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
                      excludedReference(app) == nil, let bundle = app.bundleURL else { throw failure("No current external application is available for editing") }
                let target = try await applicationPreparation.inspect(bundle)
                try await validateControlApplication(app, target: target)
                result.applicationTarget = target
                result.observedProcessID = UInt32(app.processIdentifier)
                data = [:]
            case "prepare_application_window", "refresh_application_window", "observe_application_window":
                guard request.hasApplicationTarget else { throw NativeWindowError.changed }
                let target = request.applicationTarget
                let app = try await windowControlApplication(target)
                let processID = app.processIdentifier
                if request.operation == "observe_application_window" {
                    guard let raw = payload["anchor"] else { throw NativeWindowError.changed }
                    let anchor = try JSONDecoder().decode(NativeWindowAnchor.self, from: JSONSerialization.data(withJSONObject: raw))
                    let state = try await windowPreparation.read(processID: processID, anchor: anchor, deadline: Date(timeIntervalSince1970: Double(request.expiresAtUnixMs)/1000))
                    data = ["binding_id":anchor.bindingID,"window_id":anchor.windowID,"state":try JSONSerialization.jsonObject(with: JSONEncoder().encode(state))]
                } else {
                    guard let value = payload["operation"] as? String, let operation = NativeWindowOperation(rawValue: value),
                          let requiresForeground = payload["requires_foreground"] as? Bool else { throw NativeWindowError.changed }
                    if requiresForeground { guard currentExternalApplication()?.processIdentifier == processID else { throw NativeWindowError.changed } }
                    let title = payload["window_title"] as? String
                    let anchor: NativeWindowAnchor
                    if request.operation == "refresh_application_window" {
                        guard let raw = payload["anchor"], !(raw is NSNull) else { throw NativeWindowError.changed }
                        let previous = try JSONDecoder().decode(NativeWindowAnchor.self, from: JSONSerialization.data(withJSONObject: raw))
                        guard previous.operation == operation, previous.requiresForeground == requiresForeground,
                              title == nil || title == previous.windowTitle else { throw NativeWindowError.changed }
                        anchor = try await windowPreparation.refresh(processID: processID, anchor: previous)
                    } else {
                        guard payload["anchor"] == nil || payload["anchor"] is NSNull else { throw NativeWindowError.changed }
                        try requireAccessibility(firstUse: request)
                        anchor = try await windowPreparation.prepare(processID: processID, operation: operation, windowTitle: title, requiresForeground: requiresForeground)
                    }
                    data = ["anchor":try JSONSerialization.jsonObject(with: JSONEncoder().encode(anchor))]
                }
                _ = try await windowControlApplication(target)
                guard request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970*1000) else { throw NativeWindowError.changed }
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
            case "prepare_application_edit", "refresh_application_edit", "observe_application_edit":
                guard request.hasApplicationTarget else { throw failure("Missing signed editing target") }
                let target = request.applicationTarget
                let app = try await controlApplication(target)
                let processID = app.processIdentifier
                if request.operation == "observe_application_edit" {
                    guard let raw = payload["anchor"] else { throw NativeEditingError.changed }
                    let anchor = try JSONDecoder().decode(NativeEditingAnchor.self, from: JSONSerialization.data(withJSONObject: raw))
                    let state = try await editingPreparation.read(processID: processID, anchor: anchor, deadline: Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000))
                    data = ["binding_id":anchor.bindingID,"state":try JSONSerialization.jsonObject(with: JSONEncoder().encode(state))]
                } else {
                    guard let value = payload["operation"] as? String, let operation = NativeEditingOperation(rawValue: value) else { throw NativeEditingError.unavailable }
                    let anchor: NativeEditingAnchor
                    if request.operation == "refresh_application_edit" {
                        guard let raw = payload["anchor"], !(raw is NSNull) else { throw NativeEditingError.changed }
                        let prior = try JSONDecoder().decode(NativeEditingAnchor.self, from: JSONSerialization.data(withJSONObject: raw))
                        anchor = try await editingPreparation.refresh(processID: processID, anchor: prior, operation: operation)
                    } else {
                        guard payload["anchor"] == nil || payload["anchor"] is NSNull else { throw NativeEditingError.changed }
                        try requireAccessibility(firstUse: request)
                        anchor = try await editingPreparation.prepare(processID: processID, operation: operation)
                    }
                    data = ["anchor":try JSONSerialization.jsonObject(with: JSONEncoder().encode(anchor))]
                }
                try await validateControlApplication(app, target: target)
                guard request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else { throw NativeEditingError.changed }
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
            case "observe_application":
                guard request.hasApplicationTarget else { throw failure("Missing typed application identity") }
                let target = request.applicationTarget
                let app = try exactRunning(target)
                let pid = app.processIdentifier
                try await Task.detached(priority: .userInitiated) { try SignedApplicationIdentity.validateProcess(pid, target: target) }.value
                result.applicationTarget = target
                result.observedProcessID = UInt32(pid)
                if let folder = payload["user_folder"] as? String {
                    guard target.identifier == "com.apple.finder" else { throw failure("The folder observer requires signed Finder") }
                    let location = try standardUserFolderURL(folder)
                    let digest = try await windowPreparation.observeFolder(processID: pid, expected: location,
                        deadline: Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000))
                    try await validateControlApplication(app, target: target)
                    data = ["folder": folder, "folder_url_sha256": digest]
                } else {
                    data = [:]
                }
            case "prepare_application_close":
                guard request.hasApplicationTarget else { throw failure("Missing typed application identity") }
                let target = request.applicationTarget
                let app = try exactRunning(target)
                guard app.activationPolicy == .regular else { throw failure("Only a regular user application can be quit") }
                let pid = app.processIdentifier
                try await Task.detached(priority: .userInitiated) { try SignedApplicationIdentity.validateProcess(pid, target: target) }.value
                guard !app.isTerminated, try exactRunning(target).processIdentifier == pid else { throw failure("Application changed during quit preparation") }
                let now = Int64(Date().timeIntervalSince1970 * 1000)
                preparedCloses = preparedCloses.filter { $0.value.anchor.expires_at_unix_ms > now }
                guard preparedCloses.count < 64 else { throw failure("Too many pending application quit requests") }
                let anchor = CloseAnchor(binding_id: UUID().uuidString.lowercased(), process_id: UInt32(pid), expires_at_unix_ms: now + 120_000)
                preparedCloses[anchor.binding_id] = PreparedClose(app: app, target: target, anchor: anchor)
                result.applicationTarget = target
                result.observedProcessID = UInt32(pid)
                data = ["anchor": try JSONSerialization.jsonObject(with: JSONEncoder().encode(anchor))]
            case "observe_application_close":
                guard request.hasApplicationTarget, let raw = payload["anchor"] else { throw failure("Missing application quit binding") }
                let anchor = try JSONDecoder().decode(CloseAnchor.self, from: JSONSerialization.data(withJSONObject: raw))
                guard let prepared = preparedCloses[anchor.binding_id], prepared.anchor == anchor,
                      prepared.target == request.applicationTarget, prepared.dispatched,
                      anchor.expires_at_unix_ms > Int64(Date().timeIntervalSince1970 * 1000),
                      prepared.app.isTerminated,
                      NSRunningApplication.runningApplications(withBundleIdentifier: prepared.target.identifier).isEmpty else {
                    throw failure("The approved application has not exited, or a replacement is running")
                }
                result.applicationTarget = prepared.target
                result.observedProcessID = anchor.process_id
                data = ["closed":true, "binding_id":anchor.binding_id]
            case "observe_application_control":
                guard request.hasApplicationTarget else { throw failure("Missing typed application identity") }
                let target = request.applicationTarget
                let controlID = payload["control_id"] as? String ?? ""
                guard let active = currentExternalApplication(),
                      active.bundleIdentifier == target.identifier,
                      active.processIdentifier > 0 else {
                    throw failure("The learned application's foreground target changed before readback")
                }
                let app = try exactRunning(target)
                let processID = app.processIdentifier
                guard active.processIdentifier == processID else {
                    throw failure("The learned application's process changed before readback")
                }
                try await Task.detached(priority: .userInitiated) {
                    try SignedApplicationIdentity.validateProcess(processID, target: target)
                }.value
                let readback = try await discoveryPreparation.readControl(
                    processID: processID,
                    controlID: controlID
                )
                guard currentExternalApplication()?.processIdentifier == processID,
                      NSRunningApplication(processIdentifier: processID)?.isTerminated == false else {
                    throw failure("The learned foreground target changed before readback completed")
                }
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
                let formatter = ISO8601DateFormatter()
                formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
                data = [
                    "control_id": readback.controlID,
                    "role": readback.role,
                    "label": readback.label,
                    "ancestors": readback.ancestors,
                    "enabled": readback.enabled,
                    "value": interfaceValueJSON(readback.value),
                    "observed_at": formatter.string(from: readback.observedAt),
                ]
            case "prepare_application_toggle", "refresh_application_toggle", "observe_application_toggle":
                guard request.hasApplicationTarget else { throw failure("Missing signed application target") }
                let target = request.applicationTarget
                let app = try await controlApplication(target)
                let processID = app.processIdentifier
                let intent = try nativeToggleIntent(payload["action"] as? [String: Any] ?? payload)
                if request.operation == "observe_application_toggle" {
                    guard let value = payload["toggle_anchor"] else { throw failure("Missing native toggle binding") }
                    let anchor = try decodeToggleAnchor(value)
                    let readback = try await controlActivation.readToggle(processID: processID, anchor: anchor, intent: intent)
                    try await validateControlApplication(app, target: target)
                    let formatter = ISO8601DateFormatter()
                    formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
                    data = [
                        "binding_id": readback.bindingID, "control_id": readback.controlID,
                        "selector": ["role": readback.selector.role, "label": readback.selector.label],
                        "value": readback.value, "observed_at": formatter.string(from: readback.observedAt),
                    ]
                } else {
                    let prior = payload["prior_anchor"]
                    let anchor: NativeToggleAnchor
                    if request.operation == "refresh_application_toggle" {
                        guard let prior, !(prior is NSNull) else { throw failure("Missing prior native toggle binding") }
                        anchor = try await controlActivation.refreshToggle(
                            processID: processID, anchor: decodeToggleAnchor(prior), intent: intent
                        )
                    } else {
                        guard prior == nil || prior is NSNull else { throw failure("Initial toggle cannot reuse a binding") }
                        try requireAccessibility(firstUse: request)
                        anchor = try await controlActivation.prepareToggle(processID: processID, intent: intent)
                    }
                    try await validateControlApplication(app, target: target)
                    guard request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else {
                        throw failure("Native toggle preparation expired")
                    }
                    data = ["toggle_anchor": try JSONSerialization.jsonObject(with: JSONEncoder().encode(anchor))]
                }
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
            case "prepare_application_activation", "refresh_application_activation", "observe_application_activation":
                guard request.hasApplicationTarget else { throw failure("Missing signed application target") }
                let target = request.applicationTarget
                let app = try await controlApplication(target)
                let processID = app.processIdentifier
                let intent = try nativeActivationIntent(payload["action"] as? [String: Any] ?? payload)
                if request.operation == "observe_application_activation" {
                    guard let value = payload["activation_anchor"] else { throw failure("Missing native activation binding") }
                    let anchor = try decodeActivationAnchor(value)
                    let readback = try await controlActivation.read(processID: processID, anchor: anchor, intent: intent)
                    try await validateControlApplication(app, target: target)
                    let formatter = ISO8601DateFormatter()
                    formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
                    data = [
                        "binding_id": readback.bindingID,
                        "selector": ["role": readback.selector.role, "label": readback.selector.label],
                        "visible": readback.visible,
                        "observed_at": formatter.string(from: readback.observedAt),
                    ]
                } else {
                    let prior = payload["prior_anchor"]
                    let anchor: NativeActivationAnchor
                    if request.operation == "refresh_application_activation" {
                        guard let prior, !(prior is NSNull) else { throw failure("Missing prior native activation binding") }
                        anchor = try await controlActivation.refresh(
                            processID: processID, anchor: decodeActivationAnchor(prior), intent: intent
                        )
                    } else {
                        guard prior == nil || prior is NSNull else { throw failure("Initial activation cannot reuse a binding") }
                        try requireAccessibility(firstUse: request)
                        anchor = try await controlActivation.prepare(processID: processID, intent: intent)
                    }
                    try await validateControlApplication(app, target: target)
                    guard request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else {
                        throw failure("Native activation preparation expired")
                    }
                    data = ["activation_anchor": try JSONSerialization.jsonObject(with: JSONEncoder().encode(anchor))]
                }
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
            case "prepare_application_text_entry":
                guard request.hasApplicationTarget else { throw failure("Missing signed application target") }
                let target = request.applicationTarget
                let app = try await controlApplication(target)
                let processID = app.processIdentifier
                guard payload["prior_anchor"] == nil || payload["prior_anchor"] is NSNull else {
                    throw failure("Initial focused text-entry preparation cannot reuse a prior binding")
                }
                let selector = try nativeTextEntrySelector(payload["selector"])
                let text = payload["text"] as? String ?? ""
                let selectionEdit = try textEntrySelectionEdit(payload)
                try requireAccessibility(firstUse: request)
                let anchor = try await textEntryPreparation.prepare(
                    processID: processID,
                    selector: selector,
                    text: text,
                    selectionEdit: selectionEdit
                )
                try await validateControlApplication(app, target: target)
                guard request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else { throw failure("Native text preparation expired") }
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
                data = ["text_entry_anchor": try textEntryAnchorJSON(anchor)]
            case "refresh_application_text_entry":
                guard request.hasApplicationTarget else { throw failure("Missing signed application target") }
                let target = request.applicationTarget
                let app = try await controlApplication(target)
                let processID = app.processIdentifier
                guard let priorValue = payload["prior_anchor"], !(priorValue is NSNull) else {
                    throw failure("Focused text-entry refresh omitted the original binding")
                }
                let priorData = try JSONSerialization.data(withJSONObject: priorValue)
                let priorAnchor = try JSONDecoder().decode(NativeTextEntryAnchor.self, from: priorData)
                try validateTextEntryAnchor(priorAnchor)
                guard try textEntrySelectionEdit(payload) == (priorAnchor.selectionEdit == true) else {
                    throw failure("The selected-text edit differs from the reviewed mode")
                }
                let selector = try nativeTextEntrySelector(payload["selector"])
                let text = payload["text"] as? String ?? ""
                let anchor = try await textEntryPreparation.refresh(
                    processID: processID,
                    selector: selector,
                    anchor: priorAnchor,
                    text: text
                )
                try await validateControlApplication(app, target: target)
                guard request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else { throw failure("Native text preparation expired") }
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
                data = ["text_entry_anchor": try textEntryAnchorJSON(anchor)]
            case "observe_application_text_entry":
                guard request.hasApplicationTarget else { throw failure("Missing signed application target") }
                let target = request.applicationTarget
                let controlID = payload["control_id"] as? String ?? ""
                let bindingID = payload["binding_id"] as? String ?? ""
                let app = try await controlApplication(target)
                let processID = app.processIdentifier
                let readback = try await textEntryPreparation.read(
                    processID: processID,
                    controlID: controlID,
                    bindingID: bindingID
                )
                try await validateControlApplication(app, target: target)
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
                let formatter = ISO8601DateFormatter()
                formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
                data = [
                    "control_id": readback.controlID,
                    "role": readback.role,
                    "label": readback.label,
                    "value_sha256": readback.valueSHA256,
                    "selection_location": readback.selectionLocation,
                    "selection_length": readback.selectionLength,
                    "observed_at": formatter.string(from: readback.observedAt),
                ]
            case "discover_interface":
                let app = currentExternalApplication()
                guard let app,
                      app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
                      !app.isTerminated,
                      excludedReference(app) == nil,
                      let bundleURL = app.bundleURL else {
                    throw failure("There is no current external application to inspect")
                }
                let processID = app.processIdentifier
                let target = try await applicationPreparation.inspect(bundleURL)
                try await Task.detached(priority: .userInitiated) {
                    try SignedApplicationIdentity.validateProcess(processID, target: target)
                }.value
                let observation = await discoveryPreparation.inspect(processID: processID)
                try await Task.detached(priority: .userInitiated) {
                    try SignedApplicationIdentity.validateProcess(processID, target: target)
                }.value
                let visibleApp = NSWorkspace.shared.frontmostApplication
                let stillCurrent = visibleApp?.processIdentifier == processID
                    || (visibleApp?.processIdentifier == ProcessInfo.processInfo.processIdentifier
                        && previousApplication?.processIdentifier == processID)
                guard stillCurrent,
                      excludedReference(app) == nil,
                      NSRunningApplication(processIdentifier: processID)?.isTerminated == false else {
                    throw failure("The foreground application changed during passive discovery")
                }
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
                data = [
                    "application_name": app.localizedName ?? target.identifier,
                    "bundle_identifier": target.identifier,
                    "accessibility_available": observation.accessibilityAvailable,
                    "active_window": observation.windowTitle,
                    "truncated": observation.truncated,
                    "controls": observation.controls.map { control in
                        var value: [String: Any] = [
                            "id": control.identifier,
                            "role": control.role,
                            "label": control.label,
                            "enabled": control.enabled,
                            "ancestors": control.ancestors,
                        ]
                        if let controlValue = control.value {
                            switch controlValue {
                            case .boolean(let boolean): value["value"] = boolean
                            case .number(let number): value["value"] = number
                            }
                        }
                        if let step = control.step { value["step"] = step }
                        if let minimum = control.minimum { value["minimum"] = minimum }
                        if let maximum = control.maximum { value["maximum"] = maximum }
                        return value
                    },
                ]
            case "probe_control":
                guard request.hasApplicationTarget else { throw failure("Missing signed application identity for learning probe") }
                let target = request.applicationTarget
                let lease = payload["probe_lease"] as? [String: Any] ?? [:]
                let leaseID = lease["id"] as? String ?? ""
                let sessionID = lease["session_id"] as? String ?? ""
                let systemID = lease["system_id"] as? String ?? ""
                let workerSession = lease["worker_session"] as? String ?? ""
                let fingerprint = lease["system_fingerprint"] as? String ?? ""
                let controlID = lease["control_id"] as? String ?? ""
                let kindText = lease["kind"] as? String ?? ""
                let expectedProcessID = (payload["expected_process_id"] as? NSNumber)?.int32Value
                let leasedProcessID = (lease["expected_process_id"] as? NSNumber)?.int32Value
                let issuedAt = parseDate(lease["issued_at"] as? String ?? "")
                let expiresAt = parseDate(lease["expires_at"] as? String ?? "")
                guard UUID(uuidString: leaseID) != nil,
                      UUID(uuidString: sessionID) != nil,
                      UUID(uuidString: systemID) != nil,
                      !workerSession.isEmpty,
                      fingerprint == target.codeDigest,
                      controlID.count == 64,
                      controlID.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) }),
                      let kind = NativeProbeKind(rawValue: kindText),
                      let expectedProcessID, expectedProcessID > 0,
                      let leasedProcessID,
                      expectedProcessID == leasedProcessID,
                      let issuedAt, let expiresAt,
                      issuedAt <= Date(), expiresAt > Date(),
                      request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else {
                    throw failure("Learning probe lease is malformed, expired, or bound to a different app")
                }
                guard let activeApp = currentExternalApplication(),
                      activeApp.processIdentifier != ProcessInfo.processInfo.processIdentifier,
                      activeApp.bundleIdentifier == target.identifier,
                      activeApp.processIdentifier == expectedProcessID else {
                    throw failure("The approved application is no longer the current foreground target")
                }
                let app = try exactRunning(target)
                let processID = app.processIdentifier
                guard activeApp.processIdentifier == processID,
                      processID == expectedProcessID else {
                    throw failure("The approved application process changed before the probe")
                }
                try await Task.detached(priority: .userInitiated) {
                    try SignedApplicationIdentity.validateProcess(processID, target: target)
                }.value
                try Task.checkCancellation()
                let receipt = try await discoveryPreparation.probe(
                    processID: processID,
                    controlID: controlID,
                    kind: kind
                )
                try await Task.detached(priority: .userInitiated) {
                    try SignedApplicationIdentity.validateProcess(processID, target: target)
                }.value
                guard currentExternalApplication()?.processIdentifier == processID,
                      NSRunningApplication(processIdentifier: processID)?.isTerminated == false else {
                    throw failure("The foreground application changed while the probe was settling")
                }
                result.applicationTarget = target
                result.observedProcessID = UInt32(processID)
                let formatter = ISO8601DateFormatter()
                formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
                data = [
                    "control_id": receipt.controlID,
                    "restoration_verified": receipt.restorationVerified,
                    "observations": receipt.observations.map { readback in
                        let value: Any
                        switch readback.value {
                        case .boolean(let boolean): value = boolean
                        case .number(let number): value = number
                        }
                        return [
                            "value": value,
                            "observed_at": formatter.string(from: readback.observedAt),
                        ]
                    },
                ]
            case "execute":
                let action = payload["action"] as? [String: Any]
                if action?["type"] as? String == "show_pdf_match" {
                    guard !request.hasApplicationTarget, !request.hasBrowserTarget else {
                        throw failure("PDF navigation targets the reviewed Sage viewer")
                    }
                    data = try await pdfNavigation.execute(request: request, payload: payload) {
                        _ = self.dispatchedExecutionRequests.insert(request.requestID)
                    }
                } else {
                    let (app, output) = try await execute(request, payload)
                    result.applicationTarget = request.applicationTarget
                    result.observedProcessID = UInt32(app.processIdentifier)
                    data = output
                }
            default: throw failure("Unknown adapter operation")
            }
            let encoding: JSONSerialization.WritingOptions = request.operation == ScreenDiagram.operation
                ? [.withoutEscapingSlashes] : []
            result.json = String(decoding: try JSONSerialization.data(withJSONObject: data, options: encoding), as: UTF8.self)
            result.success = true
        } catch { result.error = error.localizedDescription }
        if request.operation == "execute" {
            result.effectState = dispatchedExecutionRequests.remove(request.requestID) == nil
                ? .notDispatched : .dispatched
        }
        return result
    }

    private func currentExternalApplication() -> NSRunningApplication? {
        let frontmost = NSWorkspace.shared.frontmostApplication
        return frontmost?.processIdentifier == ProcessInfo.processInfo.processIdentifier
            ? previousApplication
            : frontmost
    }

    private func currentDiagram(deadline: Date) async throws -> [String: Any] {
        do {
            guard UserDefaults.standard.bool(forKey: "screenTextObservationEnabled") else {
                throw ScreenDiagram.Refusal.disabled
            }
            guard let app = currentExternalApplication(), !app.isTerminated, !app.isHidden,
                  app.processIdentifier > 0, app.processIdentifier != ProcessInfo.processInfo.processIdentifier else {
                throw ScreenDiagram.Refusal.accessUnavailable
            }
            guard excludedReference(app) == nil else { throw ScreenDiagram.Refusal.excluded }
            let foreground = NSWorkspace.shared.frontmostApplication?.processIdentifier
            let diagram = try await referencePreparation.currentDiagram(
                processID: app.processIdentifier, ocr: screenTextOCR, deadline: deadline
            )
            try Task.checkCancellation()
            guard Date() < deadline, !app.isTerminated, !app.isHidden,
                  NSWorkspace.shared.frontmostApplication?.processIdentifier == foreground,
                  currentExternalApplication()?.processIdentifier == app.processIdentifier else {
                throw ScreenDiagram.Refusal.changed
            }
            guard excludedReference(app) == nil else { throw ScreenDiagram.Refusal.excluded }
            guard UserDefaults.standard.bool(forKey: "screenTextObservationEnabled") else {
                throw ScreenDiagram.Refusal.disabled
            }
            return diagram.json(processID: app.processIdentifier)
        } catch let reason as ScreenDiagram.Refusal {
            return reason.json
        } catch let reason as ScreenFormula.Refusal {
            switch reason {
            case .protected: return ScreenDiagram.Refusal.protected.json
            case .changed: return ScreenDiagram.Refusal.changed.json
            default: return ScreenDiagram.Refusal.accessUnavailable.json
            }
        }
    }

    private func currentFormula(_ scope: ScreenFormula.Scope, deadline: Date) async throws -> [String: Any] {
        do {
            guard let app = currentExternalApplication(), !app.isTerminated, !app.isHidden,
                  app.processIdentifier > 0, app.processIdentifier != ProcessInfo.processInfo.processIdentifier else {
                throw ScreenFormula.Refusal.accessUnavailable
            }
            guard excludedReference(app) == nil else { throw ScreenFormula.Refusal.excluded }
            let foreground = NSWorkspace.shared.frontmostApplication?.processIdentifier
            let allowOCR = scope == .current && UserDefaults.standard.bool(forKey: "screenTextObservationEnabled")
            let (evidence, source) = try await referencePreparation.currentFormula(
                processID: app.processIdentifier, scope: scope, allowOCR: allowOCR, ocr: screenTextOCR,
                deadline: deadline
            )
            try Task.checkCancellation()
            guard Date() < deadline, !app.isTerminated, !app.isHidden,
                  NSWorkspace.shared.frontmostApplication?.processIdentifier == foreground,
                  currentExternalApplication()?.processIdentifier == app.processIdentifier else {
                throw ScreenFormula.Refusal.changed
            }
            guard excludedReference(app) == nil else { throw ScreenFormula.Refusal.excluded }
            if source == .screenOCR && !UserDefaults.standard.bool(forKey: "screenTextObservationEnabled") {
                throw ScreenFormula.Refusal.changed
            }
            return evidence.json(source: source, processID: app.processIdentifier)
        } catch let refusal as ScreenFormula.Refusal {
            return refusal.json
        }
    }

    private func requestDeadline(_ request: Sage_Ipc_V2_AdapterRequest) -> Date {
        Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1_000)
    }

    private func decodeEditorAnchor(_ payload: [String: Any]) throws -> EditorWatchAnchor {
        guard let value = payload["anchor"] else { throw EditorWatchError.changed }
        return try JSONDecoder().decode(EditorWatchAnchor.self, from: JSONSerialization.data(withJSONObject: value))
    }

    private func sampleEditorWatch(_ id: UUID, deadline: Date) async throws -> EditorWatchReader.Sample {
        guard let scope = await editorWatch.scope(for: id) else { return .ended }
        guard Date() < scope.expiresAt else { await editorWatch.finish(id); return .expired }
        let processID = scope.anchor.process_id
        guard let app = NSRunningApplication(processIdentifier: processID), !app.isTerminated,
              app.bundleIdentifier == scope.application.identifier, excludedReference(app) == nil else {
            await editorWatch.finish(id)
            return .ended
        }
        guard NSWorkspace.shared.frontmostApplication?.processIdentifier == processID else { return .paused }
        let target = scope.application
        try await Task.detached(priority: .utility) {
            try SignedApplicationIdentity.validateProcess(processID, target: target)
        }.value
        try Task.checkCancellation()
        guard Date() < deadline, !app.isTerminated, excludedReference(app) == nil else { throw EditorWatchError.changed }
        guard NSWorkspace.shared.frontmostApplication?.processIdentifier == processID else { return .paused }
        let reading = try await editorWatch.read(id, deadline: deadline)
        try Task.checkCancellation()
        guard Date() < deadline, !app.isTerminated, excludedReference(app) == nil else { throw EditorWatchError.changed }
        guard NSWorkspace.shared.frontmostApplication?.processIdentifier == processID else { return .paused }
        return reading
    }

    private func resolvePDFReference(deadline: Date) async throws -> [String: Any] {
        if let path = pdfNavigation.currentPDFPath() {
            try Task.checkCancellation()
            guard Date() < deadline else { throw failure("The current PDF request expired") }
            return ["path": path]
        }
        guard AXIsProcessTrusted(), let app = currentExternalApplication(), !app.isTerminated,
              app.processIdentifier > 0,
              app.processIdentifier != ProcessInfo.processInfo.processIdentifier,
              let identifier = app.bundleIdentifier, !identifier.isEmpty, let bundle = app.bundleURL,
              excludedReference(app) == nil else {
            throw failure("Select a local PDF in Finder, focus its document window, or supply its path")
        }
        let target = try await applicationPreparation.inspect(bundle)
        let processID = app.processIdentifier
        guard target.identifier == identifier, Date() < deadline,
              currentExternalApplication()?.processIdentifier == processID,
              excludedReference(app) == nil else { throw failure("The application for the current PDF changed") }
        try await validateControlApplication(app, target: target)
        guard let path = try await referencePreparation.pdfPath(
            processID: processID, finderSelection: identifier.lowercased() == "com.apple.finder", deadline: deadline
        ) else { throw failure("Select one saved local PDF in Finder or focus its document window") }
        try Task.checkCancellation()
        guard Date() < deadline, currentExternalApplication()?.processIdentifier == processID,
              !app.isTerminated, excludedReference(app) == nil else {
            throw failure("The application for the current PDF changed")
        }
        return ["path": path]
    }

    private func resolveFinderSelection(deadline: Date) async throws -> [String: Any] {
        guard Date() < deadline, AXIsProcessTrusted(),
              let app = currentExternalApplication(), !app.isTerminated,
              app.processIdentifier > 0, app.bundleIdentifier == "com.apple.finder",
              let bundle = app.bundleURL, excludedReference(app) == nil else {
            throw failure("Select the intended files in an accessible Finder window")
        }
        let processID = app.processIdentifier
        let target = try await applicationPreparation.inspect(bundle)
        guard target.identifier == "com.apple.finder", target.signer == "APPLE", Date() < deadline,
              currentExternalApplication()?.processIdentifier == processID,
              excludedReference(app) == nil else { throw failure("Finder changed during selection capture") }
        try await validateControlApplication(app, target: target)
        guard let paths = try await referencePreparation.finderSelection(processID: processID, deadline: deadline) else {
            throw failure("Finder did not expose a stable selection of local files")
        }
        try Task.checkCancellation()
        guard Date() < deadline, currentExternalApplication()?.processIdentifier == processID,
              !app.isTerminated, excludedReference(app) == nil else {
            throw failure("Finder changed during selection capture")
        }
        return ["process_id": processID, "paths": paths]
    }

    private func parseDate(_ value: String) -> Date? {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.calendar = Calendar(identifier: .gregorian)
        formatter.timeZone = TimeZone(secondsFromGMT: 0)
        for suffix in [".SSSSSSSSSXXXXX", ".SSSXXXXX", "XXXXX"] {
            formatter.dateFormat = "yyyy-MM-dd'T'HH:mm:ss\(suffix)"
            if let date = formatter.date(from: value) { return date }
        }
        return nil
    }

    /// Scoped foreground fields and (only for screen/window/app requests) a
    /// bounded interactive-control summary. Called only for explicit references.
    private func reference(_ payload: [String: Any]) async throws -> [String: Any] {
        if payload["highlight_query"] != nil { controlHighlightOverlay.hide() }
        let referenceKind = payload["reference_kind"] as? String ?? "selection"
        guard ["selection", "file", "page", "window", "application", "screen"].contains(referenceKind) else {
            return ["available": false, "reason": "The requested current-reference scope is invalid."]
        }
        let app = currentExternalApplication()
        guard let app else { return ["available": false, "reason": "No foreground application is available."] }
        if let excluded = excludedReference(app) { return excluded }
        var result: [String: Any] = [
            "active_application": app.bundleIdentifier ?? "",
            "application_name": app.localizedName ?? "Current app",
            "available": referenceKind == "application",
        ]
        let processID = app.processIdentifier
        let observation = await referencePreparation.inspect(
            processID: processID,
            referenceKind: referenceKind
        )
        if let excluded = excludedReference(app) { return excluded }
        result["accessibility_available"] = observation.accessibilityAvailable
        if !observation.accessibilityAvailable && referenceKind != "application" {
            result["available"] = false
            result["reason"] = "Accessibility access is off."
            return result
        }
        if observation.hasWindow {
            result["active_window"] = observation.windowTitle
            if referenceKind == "file" { result["current_resource"] = observation.resource }
            result["available"] = true
        }
        if referenceKind == "selection", observation.hasFocusedElement {
            result["selected_text"] = observation.selectedText
            result["selection"] = [
                "role": observation.role,
                "label": observation.label,
            ]
            result["available"] = true
        }
        if ["screen", "window", "application"].contains(referenceKind), observation.hasWindow {
            let controls = await discoveryPreparation.inspect(processID: processID)
            let stillForeground = currentExternalApplication()?.processIdentifier == processID
                && NSRunningApplication(processIdentifier: processID)?.isTerminated == false
            guard stillForeground else {
                return [
                    "available": false,
                    "target_changed": true,
                    "reason": "The foreground application changed during observation.",
                ]
            }
            if let excluded = excludedReference(app) { return excluded }
            result["accessibility_available"] = controls.accessibilityAvailable
            result["observation_truncated"] = controls.truncated
            result["visible_controls"] = controls.controls.map { control in
                var value: [String: Any] = [
                    "id": control.identifier,
                    "role": control.role,
                    "label": control.label,
                    "enabled": control.enabled,
                    "ancestors": control.ancestors,
                ]
                if let bounds = control.bounds {
                    value["bounds"] = bounds.json
                }
                return value
            }
            result["control_coordinate_space"] = "window_normalized_top_left"
            if referenceKind == "screen",
               let query = payload["highlight_query"] as? String,
               !query.isEmpty {
                let target = controls.truncated || controls.windowTitle != observation.windowTitle
                    ? []
                    : controls.controls.filter {
                        control in
                        control.bounds != nil
                            && control.screenFrame != nil
                            && guidanceControlMatches(control, query: query)
                    }
                if !observation.focusedElementSecure, target.count == 1,
                   let matched = target.first, let frame = matched.screenFrame?.rect {
                    let targetID = matched.identifier
                    let targetRole = matched.role
                    let targetLabel = matched.label
                    let windowTitle = controls.windowTitle
                    controlHighlightOverlay.show(accessibilityFrame: frame, label: targetLabel) { [weak self] in
                        await self?.freshHighlightFrame(
                            processID: processID,
                            windowTitle: windowTitle,
                            controlID: targetID,
                            role: targetRole,
                            label: targetLabel
                        )
                    }
                    result["visual_guidance"] = [
                        "status": "shown",
                        "target_label": targetLabel,
                        "target_role": targetRole,
                        "expires_in_ms": 12_000,
                        "coordinate_space": "accessibility_screen_top_left",
                    ]
                } else {
                    result["visual_guidance"] = [
                        "status": "unavailable",
                        "reason": observation.focusedElementSecure
                            ? "Visual guidance is disabled while a secure field has focus."
                            : "No unique visible accessibility control matched the requested location.",
                    ]
                    controlHighlightOverlay.hide()
                }
            }
        }
        if referenceKind == "screen",
           UserDefaults.standard.bool(forKey: "screenTextObservationEnabled") {
            if let excluded = excludedReference(app) { return excluded }
            let capture = try await screenTextOCR.inspect(
                processID: processID,
                windowTitle: observation.hasWindow ? observation.windowTitle : "",
                focusedElementSecure: observation.focusedElementSecure
            )
            guard UserDefaults.standard.bool(forKey: "screenTextObservationEnabled") else {
                result["screen_text_available"] = false
                result["screen_text_truncated"] = false
                result["screen_text_reason"] = "Local screen OCR was turned off during observation."
                return result
            }
            let refreshedWindow = await referencePreparation.inspect(
                processID: processID,
                referenceKind: "screen"
            )
            guard refreshedWindow.accessibilityAvailable,
                  refreshedWindow.hasWindow == observation.hasWindow,
                  refreshedWindow.windowTitle == observation.windowTitle,
                  !refreshedWindow.focusedElementSecure,
                  currentExternalApplication()?.processIdentifier == processID,
                  NSRunningApplication(processIdentifier: processID)?.isTerminated == false else {
                return [
                    "available": false,
                    "target_changed": true,
                    "reason": "The foreground application changed during screen OCR.",
                ]
            }
            if let excluded = excludedReference(app) { return excluded }
            result["screen_text_available"] = capture.available
            result["screen_text_truncated"] = capture.truncated
            if capture.available {
                result["screen_text"] = capture.text
                result["screen_text_coordinate_space"] = "captured_window_image_normalized_bottom_left"
                result["screen_text_regions"] = capture.regions.map { region in
                    [
                        "text": region.text,
                        "confidence": region.confidence,
                        "x": region.x,
                        "y": region.y,
                        "width": region.width,
                        "height": region.height,
                    ] as [String: Any]
                }
                result["available"] = true
            } else if let reason = capture.reason {
                result["screen_text_reason"] = reason
            }
        }
        return excludedReference(app) ?? result
    }

    private func freshHighlightFrame(
        processID: pid_t,
        windowTitle: String,
        controlID: String,
        role: String,
        label: String
    ) async -> CGRect? {
        guard let app = currentExternalApplication(),
              app.processIdentifier == processID,
              !app.isTerminated,
              excludedReference(app) == nil else { return nil }
        let frame = await discoveryPreparation.highlightFrame(
            processID: processID,
            windowTitle: windowTitle,
            controlID: controlID,
            role: role,
            label: label
        )
        guard let frame,
              currentExternalApplication()?.processIdentifier == processID,
              NSRunningApplication(processIdentifier: processID)?.isTerminated == false,
              let current = currentExternalApplication(), excludedReference(current) == nil else { return nil }
        return frame
    }

    private func excludedReference(_ app: NSRunningApplication) -> [String: Any]? {
        let configuration = UserDefaults.standard.string(
            forKey: ScreenObservationExclusionPolicy.settingsKey
        ) ?? ""
        guard ScreenObservationExclusionPolicy.excludes(
            identifier: app.bundleIdentifier,
            configuration: configuration
        ) else { return nil }
        return [
            "available": false,
            "active_application": app.bundleIdentifier ?? "",
            "application_name": app.localizedName ?? "Current app",
            "screen_observation_excluded": true,
            "reason": "Context observation is disabled for this application.",
        ]
    }

    private func observe(_ payload: [String: Any]) throws -> [String: Any] {
        let condition = payload["condition"] as? [String: Any] ?? [:]
        switch condition["kind"] as? String {
        case "application_running":
            let identifier = condition["application"] as? String ?? ""
            return ["running": running(identifier) != nil]
        case "element_present":
            try requireAccessibility()
            let identifier = payload["application"] as? String ?? previousApplication?.bundleIdentifier ?? ""
            guard let app = running(identifier) else { return ["present": false] }
            let matches = try matching(app, condition["selector"] as? [String: Any] ?? [:])
            return ["present": matches.count == 1]
        default: throw failure("Observation is not supported by the native adapter")
        }
    }

    private func resolveApplication(_ identifier: String) throws -> URL {
        try InstalledApplicationResolver.resolve(identifier)
    }

    private func standardUserFolderURL(_ folder: String) throws -> URL {
        let home = FileManager.default.homeDirectoryForCurrentUser
            .resolvingSymlinksInPath().standardizedFileURL
        let candidate: URL
        if folder == "trash" {
            candidate = home.appendingPathComponent(".Trash", isDirectory: true)
        } else {
            let directory: FileManager.SearchPathDirectory
            switch folder {
            case "applications": directory = .applicationDirectory
            case "desktop": directory = .desktopDirectory
            case "documents": directory = .documentDirectory
            case "downloads": directory = .downloadsDirectory
            case "movies": directory = .moviesDirectory
            case "music": directory = .musicDirectory
            case "pictures": directory = .picturesDirectory
            case "public": directory = .sharedPublicDirectory
            default: throw failure("The requested standard folder is not supported")
            }
            candidate = try FileManager.default.url(
                for: directory,
                in: folder == "applications" ? .localDomainMask : .userDomainMask,
                appropriateFor: nil,
                create: false
            )
        }
        let resolved = candidate.resolvingSymlinksInPath().standardizedFileURL
        let homePrefix = home.path.hasSuffix("/") ? home.path : home.path + "/"
        var isDirectory: ObjCBool = false
        guard (folder == "applications" || resolved.path.hasPrefix(homePrefix)),
              FileManager.default.fileExists(atPath: resolved.path, isDirectory: &isDirectory),
              isDirectory.boolValue else {
            throw failure("The requested OS-defined standard folder is unavailable")
        }
        return resolved
    }

    private func exactRunning(_ target: Sage_Ipc_V2_ApplicationTarget) throws -> NSRunningApplication {
        let candidates = NSRunningApplication.runningApplications(withBundleIdentifier: target.identifier)
        guard candidates.count == 1, let app = candidates.first,
              app.bundleURL?.resolvingSymlinksInPath().standardizedFileURL.path == target.bundlePath,
              app.processIdentifier != ProcessInfo.processInfo.processIdentifier, !app.isTerminated else {
            throw failure("Running application is missing, ambiguous or differs from the approved bundle")
        }
        return app
    }

    private func documentImageApplication(_ target: Sage_Ipc_V2_ApplicationTarget) throws -> NSRunningApplication {
        let app = try exactRunning(target)
        guard excludedReference(app) == nil else { throw DocumentImageError.unavailable }
        return app
    }

    private func insertDocumentImage(
        _ request: Sage_Ipc_V2_AdapterRequest, _ payload: [String: Any]
    ) async throws -> (NSRunningApplication, [String: Any]) {
        let now = Int64(Date().timeIntervalSince1970 * 1_000)
        let (review, digest, source) = try NativeDocumentImageReview.authorize(request, payload: payload, now: now)
        let grant = request.grant
        usedGrants = usedGrants.filter { $0.value > Date() }
        guard usedGrants[grant.grantID] == nil else { throw DocumentImageError.changed }
        let expires = Date(timeIntervalSince1970: Double(grant.expiresAtUnixMs) / 1_000)
        usedGrants[grant.grantID] = expires
        let target = request.applicationTarget
        let app = try documentImageApplication(target)
        let deadline = min(expires, requestDeadline(request))
        try await documentImages.execute(review, target: target, processID: app.processIdentifier,
                                         reviewDigest: digest, sourceSHA256: source, deadline: deadline) { [self] in
            try Task.checkCancellation()
            guard Date() < deadline, try documentImageApplication(target).isEqual(app) else {
                throw DocumentImageError.changed
            }
            _ = dispatchedExecutionRequests.insert(request.requestID)
        }
        return (app, ["review_digest": digest, "source_sha256": source])
    }

    private func prepareLocalItem(_ payload: [String: Any]) async throws -> (Sage_Ipc_V2_ApplicationTarget, [String: Any]) {
        guard AXIsProcessTrusted(), Set(payload.keys) == ["path", "application"],
              let path = payload["path"] as? String,
              payload["application"] is NSNull || payload["application"] is String else {
            throw LocalItemOpenError.unavailable
        }
        let application = payload["application"] as? String
        let (stamp, contentType) = try await Task.detached(priority: .userInitiated) {
            try LocalItemOpening.inspect(path: path)
        }.value
        let item = URL(fileURLWithPath: path, isDirectory: stamp.directory)
        let applicationURL: URL
        if let application {
            applicationURL = try resolveApplication(application)
        } else {
            guard let handler = await Task.detached(priority: .userInitiated, operation: {
                LocalItemOpening.defaultHandler(item, directory: stamp.directory)
            }).value else { throw LocalItemOpenError.handler }
            applicationURL = handler
        }
        let target = try await applicationPreparation.inspect(applicationURL)
        guard target.identifier != Bundle.main.bundleIdentifier else { throw LocalItemOpenError.handler }
        try await Task.detached(priority: .userInitiated) {
            guard LocalItemOpening.handlerMatches(target, item: item, directory: stamp.directory, useDefault: application == nil) else {
                throw LocalItemOpenError.handler
            }
            let (fresh, type) = try LocalItemOpening.inspect(path: path)
            guard fresh == stamp, type == contentType else { throw LocalItemOpenError.changed }
        }.value
        try Task.checkCancellation()
        return (target, ["stamp": try JSONSerialization.jsonObject(with: JSONEncoder().encode(stamp)), "content_type": contentType])
    }

    private func openLocalItem(_ request: Sage_Ipc_V2_AdapterRequest, _ payload: [String: Any]) async throws -> (NSRunningApplication, [String: Any]) {
        let now = Date()
        let target = request.applicationTarget
        let grant = request.grant
        let (review, digest) = try LocalItemOpenReview.authorize(request, payload: payload,
            now: Int64(now.timeIntervalSince1970 * 1000))
        usedGrants = usedGrants.filter { $0.value > now }
        guard usedGrants[grant.grantID] == nil, target.identifier != Bundle.main.bundleIdentifier else {
            throw LocalItemOpenError.invalidReview
        }
        let deadline = Date(timeIntervalSince1970: Double(min(grant.expiresAtUnixMs, request.expiresAtUnixMs)) / 1000)
        usedGrants[grant.grantID] = Date(timeIntervalSince1970: Double(grant.expiresAtUnixMs) / 1000)
        try requireAccessibility(firstUse: request)
        let existing = NSRunningApplication.runningApplications(withBundleIdentifier: target.identifier).isEmpty
            ? nil : try exactRunning(target).processIdentifier
        try await Task.detached(priority: .userInitiated) {
            try SignedApplicationIdentity.validate(target)
            if let existing { try SignedApplicationIdentity.validateProcess(existing, target: target) }
            guard LocalItemOpening.handlerMatches(target, item: review.url, directory: review.stamp.directory, useDefault: review.defaultHandler) else {
                throw LocalItemOpenError.changed
            }
            try review.revalidate()
        }.value
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.activates = true
        configuration.createsNewApplicationInstance = false
        configuration.allowsRunningApplicationSubstitution = false
        try Task.checkCancellation()
        guard Date() < deadline else { throw LocalItemOpenError.invalidReview }
        dispatchedExecutionRequests.insert(request.requestID)
        let opened = try await NSWorkspace.shared.open([review.url],
            withApplicationAt: URL(fileURLWithPath: target.bundlePath), configuration: configuration)
        try Task.checkCancellation()
        guard Date() < deadline, try exactRunning(target).isEqual(opened),
              existing == nil || existing == opened.processIdentifier else { throw LocalItemOpenError.changed }
        let pid = opened.processIdentifier
        try await Task.detached(priority: .userInitiated) { try SignedApplicationIdentity.validateProcess(pid, target: target) }.value
        try Task.checkCancellation()
        guard Date() < deadline, !opened.isTerminated else { throw LocalItemOpenError.changed }
        // Only dispatch evidence here. The broker requests a separate focused
        // window observation for this signed process and exact item.
        return (opened, ["review_digest": digest])
    }

    private func execute(
        _ request: Sage_Ipc_V2_AdapterRequest,
        _ payload: [String: Any]
    ) async throws -> (NSRunningApplication, [String: Any]) {
        let action = payload["action"] as? [String: Any] ?? [:]
        let grant = request.grant
        let target = request.applicationTarget
        let actionKind = action["type"] as? String ?? ""
        if actionKind == "open_local_item" { return try await openLocalItem(request, payload) }
        if actionKind == NativeDocumentImagePreparation.action { return try await insertDocumentImage(request, payload) }
        let expectedOperations: Set<String> = ["inspect_application", "watch_editor"].contains(actionKind)
            ? ["observe"] : ["observe", "control"]
        guard request.hasGrant, request.hasApplicationTarget, grant.policyVersion == 2, grant.domain == "native",
              UUID(uuidString: grant.grantID) != nil, UUID(uuidString: grant.runID) != nil,
              UUID(uuidString: grant.actionID) != nil, UUID(uuidString: grant.workerSession) != nil,
              grant.operations.count == expectedOperations.count, Set(grant.operations) == expectedOperations,
              grant.actionDigest.utf8.count == 64,
              grant.actionDigest.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) }),
              ["open_application", "close_application", "open_user_folder", "inspect_application", "watch_editor", "set_application_control", "type_text", "activate_application_control", "set_application_toggle", "edit_application", "control_application_window", NativeEditorLineWrap.action].contains(actionKind),
              actionKind == "watch_editor" || action["application"] as? String == target.identifier,
              target.identifier != Bundle.main.bundleIdentifier,
              case .application(let identifier) = grant.resource, identifier == target.identifier else {
            throw failure("Typed application grant does not match the prepared action")
        }
        let expires = Date(timeIntervalSince1970: Double(grant.expiresAtUnixMs) / 1000)
        usedGrants = usedGrants.filter { $0.value > Date() }
        guard expires > Date(), usedGrants[grant.grantID] == nil else { throw failure("Application grant expired or was already used") }
        // Consume before validation or dispatch. A failed attempt needs a fresh grant.
        usedGrants[grant.grantID] = expires
        try await Task.detached(priority: .userInitiated) { try SignedApplicationIdentity.validate(target) }.value
        guard !Task.isCancelled, expires > Date(), request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else {
            throw failure("Application grant expired during validation")
        }
        if actionKind == "watch_editor" {
            guard !request.hasBrowserTarget, Set(payload.keys) == ["action", "anchor"],
                  let seconds = action["seconds"] as? Int else { throw EditorWatchError.changed }
            let anchor = try decodeEditorAnchor(payload)
            guard let app = currentExternalApplication(), app.processIdentifier == anchor.process_id else {
                throw EditorWatchError.changed
            }
            try await validateControlApplication(app, target: target)
            let watch = try await editorWatch.begin(
                anchor, application: target, seconds: seconds, grantExpiry: expires,
                deadline: requestDeadline(request)
            )
            if Task.isCancelled || currentExternalApplication()?.processIdentifier != anchor.process_id {
                await editorWatch.finish(watch)
                throw EditorWatchError.changed
            }
            dispatchedExecutionRequests.insert(request.requestID)
            return (app, ["watch_id": watch.uuidString])
        }
        if actionKind == "close_application" {
            guard let raw = payload["application_close_anchor"] else { throw failure("Missing application quit binding") }
            let anchor = try JSONDecoder().decode(CloseAnchor.self, from: JSONSerialization.data(withJSONObject: raw))
            guard let prepared = preparedCloses[anchor.binding_id], prepared.anchor == anchor,
                  prepared.target == target, !prepared.dispatched, !prepared.app.isTerminated,
                  anchor.expires_at_unix_ms > Int64(Date().timeIntervalSince1970 * 1000),
                  prepared.app.processIdentifier == pid_t(anchor.process_id),
                  try exactRunning(target).isEqual(prepared.app) else {
                throw failure("Application quit binding expired, was used, or the process changed")
            }
            let app = prepared.app
            let pid = app.processIdentifier
            try await Task.detached(priority: .userInitiated) { try SignedApplicationIdentity.validateProcess(pid, target: target) }.value
            let deadline = min(expires, Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000),
                               Date(timeIntervalSince1970: Double(anchor.expires_at_unix_ms) / 1000), Date().addingTimeInterval(5))
            try Task.checkCancellation()
            guard Date() < deadline, !app.isTerminated,
                  try exactRunning(target).isEqual(app) else { throw failure("Application changed before quit dispatch") }
            preparedCloses[anchor.binding_id]?.dispatched = true
            dispatchedExecutionRequests.insert(request.requestID)
            // Normal termination allows the application to save or show its
            // own confirmation. Never force termination or dismiss a prompt.
            guard app.terminate() else { throw failure("The application declined a normal quit request") }
            while !app.isTerminated {
                try Task.checkCancellation()
                guard Date() < deadline else { throw failure("The application is still open; a save or confirmation prompt may need attention") }
                try await Task.sleep(for: .milliseconds(25))
            }
            return (app, ["attempted":true,"binding_id":anchor.binding_id])
        }
        if actionKind == "inspect_application" {
            try requireAccessibility(firstUse: request)
            let app = try await controlApplication(target)
            let observation = try await reference(["reference_kind": "application"])
            try await validateControlApplication(app, target: target)
            guard observation["active_application"] as? String == target.identifier,
                  observation["available"] as? Bool == true,
                  let controls = observation["visible_controls"] as? [[String: Any]], controls.count <= 128,
                  try JSONSerialization.data(withJSONObject: observation).count <= 32 * 1024 else {
                throw failure("The named application does not expose a bounded foreground interface snapshot")
            }
            return (app, ["observation": observation])
        }
        if actionKind == "set_application_control" {
            return try await executeApplicationControl(request, payload, action, target, expires)
        }
        if actionKind == "type_text" {
            return try await executeApplicationTextEntry(request, payload, action, target, expires)
        }
        if actionKind == NativeEditorLineWrap.action {
            guard !request.hasBrowserTarget, Set(payload.keys) == ["action", "anchor"], let raw = payload["anchor"],
                  Set(action.keys) == ["type", "application", "enabled"], let enabled = action["enabled"] as? NSNumber,
                  CFGetTypeID(enabled) == CFBooleanGetTypeID() else { throw NativeLineWrapError.changed }
            let anchor = try JSONDecoder().decode(NativeLineWrapAnchor.self, from: JSONSerialization.data(withJSONObject: raw))
            guard anchor.enabled == enabled.boolValue else { throw NativeLineWrapError.changed }
            let app = try await controlApplication(target)
            let deadline = min(expires, requestDeadline(request))
            try await lineWrap.recheck(anchor, target: target, processID: app.processIdentifier, deadline: deadline)
            try await foregroundPreparedApplication(app, deadline: deadline)
            try await lineWrap.execute(anchor, target: target, processID: app.processIdentifier, deadline: deadline) { [self] in
                try Task.checkCancellation()
                guard Date() < deadline, NSWorkspace.shared.frontmostApplication?.processIdentifier == app.processIdentifier,
                      try exactRunning(target).isEqual(app), excludedReference(app) == nil else { throw NativeLineWrapError.changed }
                _ = dispatchedExecutionRequests.insert(request.requestID)
            }
            return (app, ["binding_id": anchor.bindingID.uuidString.lowercased()])
        }
        if actionKind == "control_application_window" {
            guard let raw = payload["application_window_anchor"], let value = action["operation"] as? String,
                  let operation = NativeWindowOperation(rawValue: value) else { throw NativeWindowError.changed }
            let anchor = try JSONDecoder().decode(NativeWindowAnchor.self, from: JSONSerialization.data(withJSONObject: raw))
            guard anchor.operation == operation, (action["window_title"] as? String).map({$0 == anchor.windowTitle}) ?? true else { throw NativeWindowError.changed }
            let app = try await windowControlApplication(target)
            if anchor.requiresForeground { guard currentExternalApplication()?.processIdentifier == app.processIdentifier else { throw NativeWindowError.changed } }
            _ = try await windowPreparation.refresh(processID: app.processIdentifier, anchor: anchor)
            if anchor.requiresForeground { guard currentExternalApplication()?.processIdentifier == app.processIdentifier else { throw NativeWindowError.changed } }
            let deadline = min(expires,Date(timeIntervalSince1970:Double(request.expiresAtUnixMs)/1000))
            dispatchedExecutionRequests.insert(request.requestID)
            let attempted = try await windowPreparation.execute(processID: app.processIdentifier, anchor: anchor, deadline: deadline)
            _ = try await windowControlApplication(target)
            return (app,["attempted":attempted,"binding_id":anchor.bindingID,"window_id":anchor.windowID])
        }
        if actionKind == "edit_application" {
            guard let raw = payload["application_edit_anchor"], let value = action["operation"] as? String,
                  let operation = NativeEditingOperation(rawValue: value) else { throw NativeEditingError.changed }
            let anchor = try JSONDecoder().decode(NativeEditingAnchor.self, from: JSONSerialization.data(withJSONObject: raw))
            let app = try await controlApplication(target)
            _ = try await editingPreparation.refresh(processID: app.processIdentifier, anchor: anchor, operation: operation)
            let deadline = min(expires, Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000))
            dispatchedExecutionRequests.insert(request.requestID)
            try await foregroundPreparedApplication(app, deadline: deadline)
            let attempted = try await editingPreparation.execute(processID: app.processIdentifier, anchor: anchor, deadline: deadline)
            try await validateControlApplication(app, target: target)
            return (app, ["attempted":attempted,"binding_id":anchor.bindingID])
        }
        if actionKind == "set_application_toggle" {
            let app = try await controlApplication(target)
            guard let value = payload["application_toggle_anchor"] else { throw failure("Missing prepared native toggle") }
            let anchor = try decodeToggleAnchor(value)
            let intent = try nativeToggleIntent(action)
            let deadline = min(expires, Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000))
            _ = try await controlActivation.refreshToggle(processID: app.processIdentifier, anchor: anchor, intent: intent)
            dispatchedExecutionRequests.insert(request.requestID)
            try await foregroundPreparedApplication(app, deadline: deadline)
            try await controlActivation.setToggle(
                processID: app.processIdentifier, anchor: anchor, intent: intent, deadline: deadline
            )
            try await validateControlApplication(app, target: target)
            return (app, ["attempted": true, "external_effects_verified": false])
        }
        if actionKind == "activate_application_control" {
            let app = try await controlApplication(target)
            guard let value = payload["application_activation_anchor"] else { throw failure("Missing prepared native activation") }
            let anchor = try decodeActivationAnchor(value)
            let intent = try nativeActivationIntent(action)
            let deadline = min(expires, Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000))
            _ = try await controlActivation.refresh(processID: app.processIdentifier, anchor: anchor, intent: intent)
            dispatchedExecutionRequests.insert(request.requestID)
            try await foregroundPreparedApplication(app, deadline: deadline)
            try await controlActivation.activate(
                processID: app.processIdentifier, anchor: anchor, intent: intent, deadline: deadline
            )
            try await validateControlApplication(app, target: target)
            return (app, ["activated": true, "external_effects_verified": false])
        }
        if actionKind == "open_user_folder" {
            guard target.identifier == "com.apple.finder",
                  let folder = action["folder"] as? String else {
                throw failure("The standard-folder target is not signed Finder")
            }
            let folderURL = try standardUserFolderURL(folder)
            try requireAccessibility(firstUse: request)
            let finderURL = URL(fileURLWithPath: target.bundlePath)
            dispatchedExecutionRequests.insert(request.requestID)
            // This API is documented as thread safe. LaunchServices can block
            // while issuing a sandbox extension; keep that off the UI actor.
            let opening = Task.detached(priority: .userInitiated) {
                try Task.checkCancellation()
                let configuration = NSWorkspace.OpenConfiguration()
                configuration.activates = true
                configuration.createsNewApplicationInstance = false
                configuration.allowsRunningApplicationSubstitution = false
                return try await NSWorkspace.shared.open(
                    [folderURL], withApplicationAt: finderURL, configuration: configuration
                )
            }
            let opened = try await withTaskCancellationHandler {
                try await opening.value
            } onCancel: {
                opening.cancel()
            }
            try Task.checkCancellation()
            guard expires > Date(), request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000),
                  !opened.isTerminated, opened.bundleIdentifier == target.identifier,
                  opened.bundleURL?.resolvingSymlinksInPath().standardizedFileURL.path == target.bundlePath else {
                throw failure("The folder-open response differs from signed Finder")
            }
            let deadline = min(
                expires,
                Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000),
                Date().addingTimeInterval(5)
            )
            while NSWorkspace.shared.frontmostApplication?.bundleIdentifier != target.identifier {
                try Task.checkCancellation()
                guard Date() < deadline else {
                    throw failure("Finder did not become the foreground app before the folder-open deadline")
                }
                try await Task.sleep(for: .milliseconds(25))
            }
            let app = try exactRunning(target)
            guard app.isEqual(opened) else { throw failure("Finder changed during folder opening") }
            try await validateControlApplication(app, target: target)
            return (app, ["folder": folder, "folder_open_dispatched": true])
        }
        let running = NSRunningApplication.runningApplications(withBundleIdentifier: target.identifier)
        if !running.isEmpty {
            let existing = try exactRunning(target)
            let pid = existing.processIdentifier
            try await Task.detached(priority: .userInitiated) { try SignedApplicationIdentity.validateProcess(pid, target: target) }.value
            guard !Task.isCancelled, expires > Date(), request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else {
                throw failure("Application grant expired during process validation")
            }
        }
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.createsNewApplicationInstance = false
        configuration.allowsRunningApplicationSubstitution = false
        configuration.activates = true
        // No arguments, environment, URLs or documents can be supplied by the model.
        dispatchedExecutionRequests.insert(request.requestID)
        let app = try await NSWorkspace.shared.openApplication(at: URL(fileURLWithPath: target.bundlePath), configuration: configuration)
        guard app.bundleIdentifier == target.identifier,
              app.bundleURL?.resolvingSymlinksInPath().standardizedFileURL.path == target.bundlePath else {
            throw failure("Launch result differs from the approved bundle")
        }
        let processID = app.processIdentifier
        try await Task.detached(priority: .userInitiated) { try SignedApplicationIdentity.validateProcess(processID, target: target) }.value
        let activationDeadline = min(
            expires,
            Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000),
            Date().addingTimeInterval(5)
        )
        // Launch Services can return before a cold app has finished launching.
        // Wait for readiness, then explicitly transfer activation from Sage;
        // `configuration.activates` alone can leave an app behind our window.
        while !app.isFinishedLaunching {
            try Task.checkCancellation()
            guard !app.isTerminated, Date() < activationDeadline else {
                throw failure("The app did not finish starting before the launch deadline")
            }
            try await Task.sleep(for: .milliseconds(25))
        }
        if NSWorkspace.shared.frontmostApplication?.processIdentifier != processID {
            try Task.checkCancellation()
            guard Date() < activationDeadline else { throw failure("Application launch expired before activation") }
            NSApp.yieldActivation(to: app)
            // Launch Services may already be transferring focus. The request
            // return value cannot prove the final foreground state, and the
            // app's cached isActive value can lag that transition. Observe the
            // actual frontmost process below, including after a refused request.
            _ = app.activate(from: .current, options: [.activateAllWindows])
        }
        while NSWorkspace.shared.frontmostApplication?.processIdentifier != processID {
            try Task.checkCancellation()
            guard !app.isTerminated, Date() < activationDeadline else {
                throw failure("The app started, but macOS did not bring it to the foreground")
            }
            try await Task.sleep(for: .milliseconds(25))
        }
        return (app, [:])
    }

    private func executeApplicationControl(
        _ request: Sage_Ipc_V2_AdapterRequest,
        _ payload: [String: Any],
        _ action: [String: Any],
        _ target: Sage_Ipc_V2_ApplicationTarget,
        _ grantExpiry: Date
    ) async throws -> (NSRunningApplication, [String: Any]) {
        let systemID = action["system_id"] as? String ?? ""
        let systemFingerprint = action["system_fingerprint"] as? String ?? ""
        let capabilityID = action["capability_id"] as? String ?? ""
        let controlID = action["control_id"] as? String ?? ""
        let interfaceFingerprint = payload["application_interface_fingerprint"] as? String ?? ""
        let anchor = payload["application_control_anchor"] as? [String: Any] ?? [:]
        let anchorID = anchor["id"] as? String ?? ""
        let role = anchor["role"] as? String ?? ""
        let label = anchor["label"] as? String ?? ""
        let ancestors = anchor["ancestors"] as? [String] ?? []
        let enabled = anchor["enabled"] as? Bool ?? false
        guard UUID(uuidString: systemID) != nil,
              systemFingerprint == target.codeDigest,
              validControlDigest(interfaceFingerprint),
              validControlDigest(controlID),
              anchorID == controlID,
              !capabilityID.isEmpty, capabilityID.utf8.count <= 128,
              capabilityID.utf8.allSatisfy({
                  (97...122).contains($0) || (48...57).contains($0) || [46, 95, 45, 58].contains($0)
              }),
              enabled,
              ["slider", "checkbox", "switch"].contains(role),
              !label.isEmpty, label.utf8.count <= 256,
              ancestors.count <= 4,
              ancestors.allSatisfy({ !$0.isEmpty && $0.utf8.count <= 64 }),
              let requested = interfaceControlValue(action["value"]) else {
            throw failure("Learned-control action or reviewed semantic anchor is malformed")
        }
        guard (role == "slider" && isNumber(requested))
                || ((role == "checkbox" || role == "switch") && isBoolean(requested)) else {
            throw failure("Learned-control value type differs from the reviewed control")
        }
        guard let active = currentExternalApplication(),
              active.bundleIdentifier == target.identifier,
              active.processIdentifier != ProcessInfo.processInfo.processIdentifier,
              active.processIdentifier > 0 else {
            throw failure("The learned application is no longer the current foreground target")
        }
        let app = try exactRunning(target)
        let processID = app.processIdentifier
        guard active.processIdentifier == processID,
              !app.isTerminated,
              !Task.isCancelled,
              grantExpiry > Date(),
              request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else {
            throw failure("The approved foreground application or one-use grant changed before dispatch")
        }
        try await Task.detached(priority: .userInitiated) {
            try SignedApplicationIdentity.validateProcess(processID, target: target)
        }.value
        guard currentExternalApplication()?.processIdentifier == processID,
              grantExpiry > Date(),
              request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else {
            throw failure("The approved foreground application changed during target validation")
        }
        dispatchedExecutionRequests.insert(request.requestID)
        let setSucceeded = try await discoveryPreparation.setControlValue(
            processID: processID,
            controlID: controlID,
            expectedRole: role,
            expectedLabel: label,
            expectedAncestors: ancestors,
            value: requested
        )
        return (app, [
            "control_id": controlID,
            "set_call_succeeded": setSucceeded,
        ])
    }

    private func executeApplicationTextEntry(
        _ request: Sage_Ipc_V2_AdapterRequest,
        _ payload: [String: Any],
        _ action: [String: Any],
        _ target: Sage_Ipc_V2_ApplicationTarget,
        _ grantExpiry: Date
    ) async throws -> (NSRunningApplication, [String: Any]) {
        guard action["sensitive"] as? Bool == false,
              let text = action["text"] as? String,
              !text.isEmpty,
              text.utf8.count <= 4_096,
              !text.contains("\0"),
              let anchorObject = payload["application_text_entry_anchor"] else {
            throw failure("Focused text-entry action or binding is malformed")
        }
        let anchorData = try JSONSerialization.data(withJSONObject: anchorObject)
        let anchor = try JSONDecoder().decode(NativeTextEntryAnchor.self, from: anchorData)
        try validateTextEntryAnchor(anchor)
        guard anchor.expectedSelectionLocation
                == anchor.selectionLocation + UInt64((text as NSString).length) else {
            throw failure("Focused text-entry binding is malformed")
        }
        let selector = try nativeTextEntrySelector(action["selector"])
        if let selector, (selector.role != anchor.role || selector.label != anchor.label) {
            throw failure("Focused field differs from the approved selector")
        }
        let app = try await controlApplication(target)
        let processID = app.processIdentifier
        let deadline = min(grantExpiry, Date(timeIntervalSince1970: Double(request.expiresAtUnixMs) / 1000))
        guard UInt32(processID) == anchor.processID, !Task.isCancelled, deadline > Date() else {
            throw failure("The approved app or one-use text-entry grant changed before dispatch")
        }
        dispatchedExecutionRequests.insert(request.requestID)
        try await textEntryPreparation.insert(processID: processID, anchor: anchor, text: text, deadline: deadline)
        try await validateControlApplication(app, target: target)
        return (app, [
            "control_id": anchor.controlID,
            "value_sha256": anchor.expectedValueSHA256,
            "selection_location": anchor.expectedSelectionLocation,
        ])
    }

    private func windowControlApplication(_ target: Sage_Ipc_V2_ApplicationTarget) async throws -> NSRunningApplication {
        let app = try exactRunning(target)
        guard excludedReference(app) == nil else { throw NativeWindowError.unavailable }
        let processID=app.processIdentifier
        try await Task.detached(priority: .userInitiated) { try SignedApplicationIdentity.validateProcess(processID, target: target) }.value
        return app
    }

    private func controlApplication(_ target: Sage_Ipc_V2_ApplicationTarget) async throws -> NSRunningApplication {
        let app = try exactRunning(target)
        try await validateControlApplication(app, target: target)
        return app
    }

    private func foregroundPreparedApplication(_ app: NSRunningApplication, deadline: Date) async throws {
        try Task.checkCancellation()
        guard deadline > Date(), !app.isTerminated,
              currentExternalApplication()?.processIdentifier == app.processIdentifier,
              excludedReference(app) == nil else {
            throw failure("The approved application could not be activated")
        }
        if !app.isActive {
            NSApp.yieldActivation(to: app)
            guard app.activate(from: .current, options: [.activateAllWindows]) else { throw failure("The approved application could not be activated") }
        }
        let activationDeadline = min(deadline, Date().addingTimeInterval(0.5))
        while NSWorkspace.shared.frontmostApplication?.processIdentifier != app.processIdentifier {
            try Task.checkCancellation()
            guard Date() < activationDeadline,
                  currentExternalApplication()?.processIdentifier == app.processIdentifier else {
                throw failure("The foreground application changed before native control")
            }
            try await Task.sleep(for: .milliseconds(25))
        }
    }

    private func validateControlApplication(_ app: NSRunningApplication, target: Sage_Ipc_V2_ApplicationTarget) async throws {
        let processID = app.processIdentifier
        guard processID > 0, !app.isTerminated,
              let active = currentExternalApplication(), active.processIdentifier == processID,
              active.bundleIdentifier == target.identifier, excludedReference(active) == nil else {
            throw failure("The native control target changed or is excluded from observation")
        }
        try await Task.detached(priority: .userInitiated) {
            try SignedApplicationIdentity.validateProcess(processID, target: target)
        }.value
        try Task.checkCancellation()
        guard currentExternalApplication()?.processIdentifier == processID,
              !app.isTerminated, excludedReference(app) == nil else {
            throw failure("The native control application changed during identity validation")
        }
    }

    private func nativeActivationIntent(_ value: [String: Any]) throws -> NativeActivationIntent {
        guard let rawVisible = value["expected_visible"] as? NSNumber,
              CFGetTypeID(rawVisible) == CFBooleanGetTypeID() else { throw NativeActivationError.invalidSelector }
        return NativeActivationIntent(
            selector: try nativeSemanticSelector(value["selector"], activation: true),
            expectedSelector: try nativeSemanticSelector(value["expected_selector"], activation: false),
            expectedVisible: rawVisible.boolValue
        )
    }

    private func nativeSemanticSelector(_ value: Any?, activation: Bool) throws -> NativeActivationSelector {
        guard let raw = value as? [String: Any],
              Set(raw.keys).isSubset(of: ["role", "label", "automation_id", "browser_selector"]),
              raw["automation_id"] == nil || raw["automation_id"] is NSNull,
              raw["browser_selector"] == nil || raw["browser_selector"] is NSNull,
              let role = raw["role"] as? String, let label = raw["label"] as? String else {
            throw NativeActivationError.invalidSelector
        }
        let result = NativeActivationSelector(role: role, label: label)
        try result.validate(activation: activation)
        return result
    }

    private func nativeToggleIntent(_ value: [String: Any]) throws -> NativeToggleIntent {
        guard let boolean = value["value"] as? NSNumber,
              CFGetTypeID(boolean) == CFBooleanGetTypeID() else { throw NativeActivationError.invalidSelector }
        let intent = NativeToggleIntent(selector: try nativeSemanticSelector(value["selector"], activation: false), value: boolean.boolValue)
        try intent.validate()
        return intent
    }

    private func decodeToggleAnchor(_ value: Any) throws -> NativeToggleAnchor {
        try JSONDecoder().decode(NativeToggleAnchor.self, from: JSONSerialization.data(withJSONObject: value))
    }

    private func decodeActivationAnchor(_ value: Any) throws -> NativeActivationAnchor {
        try JSONDecoder().decode(NativeActivationAnchor.self, from: JSONSerialization.data(withJSONObject: value))
    }

    private func textEntryAnchorJSON(_ anchor: NativeTextEntryAnchor) throws -> [String: Any] {
        let data = try JSONEncoder().encode(anchor)
        guard let value = try JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            throw failure("Could not encode focused text-entry binding")
        }
        return value
    }

    private func nativeTextEntrySelector(_ value: Any?) throws -> NativeTextEntrySelector? {
        try NativeTextEntrySelector.decode(value)
    }

    private func textEntrySelectionEdit(_ payload: [String: Any]) throws -> Bool {
        guard let field = payload["selection_edit"] else { return false }
        guard let flag = field as? NSNumber, CFGetTypeID(flag) == CFBooleanGetTypeID(), flag.boolValue else {
            throw failure("Invalid selected-text edit mode")
        }
        return true
    }

    private func validateTextEntryAnchor(_ anchor: NativeTextEntryAnchor) throws {
        guard UUID(uuidString: anchor.bindingID) != nil,
              anchor.processID > 0,
              validControlDigest(anchor.controlID),
              validControlDigest(anchor.originalValueSHA256),
              validControlDigest(anchor.expectedValueSHA256),
              ["text_field", "text_area"].contains(anchor.role),
              !anchor.label.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              anchor.label.utf8.count <= 256,
              !anchor.label.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains),
              anchor.selectionEdit != false,
              anchor.selectionEdit != true || anchor.selectionLength == 0,
              anchor.windowTitle.map({ title in
                  anchor.selectionEdit == true && !title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    && title.utf8.count <= 512 && !title.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains)
              }) ?? true,
              anchor.selectionLocation <= 1_048_576,
              anchor.selectionLength <= 1_048_576,
              anchor.expectedSelectionLocation <= 1_052_672 else {
            throw failure("Focused text-entry binding is malformed")
        }
    }

    private func validControlDigest(_ value: String) -> Bool {
        value.utf8.count == 64 && value.utf8.allSatisfy {
            (48...57).contains($0) || (97...102).contains($0)
        }
    }

    private func interfaceControlValue(_ value: Any?) -> InterfaceControlValue? {
        guard let number = value as? NSNumber else { return nil }
        if CFGetTypeID(number) == CFBooleanGetTypeID() {
            return .boolean(number.boolValue)
        }
        let double = number.doubleValue
        return double.isFinite ? .number(double) : nil
    }

    private func isNumber(_ value: InterfaceControlValue) -> Bool {
        if case .number = value { return true }
        return false
    }

    private func isBoolean(_ value: InterfaceControlValue) -> Bool {
        if case .boolean = value { return true }
        return false
    }

    private func interfaceValueJSON(_ value: InterfaceControlValue) -> Any {
        switch value {
        case .boolean(let boolean): boolean
        case .number(let number): number
        }
    }

    private func running(_ identifier: String) -> NSRunningApplication? {
        let matches = NSWorkspace.shared.runningApplications.filter { $0.bundleIdentifier == identifier || $0.localizedName?.caseInsensitiveCompare(identifier) == .orderedSame }
        return matches.count == 1 ? matches[0] : nil
    }

    private func requireAccessibility(firstUse request: Sage_Ipc_V2_AdapterRequest) throws {
        try Task.checkCancellation()
        guard request.expiresAtUnixMs > Int64(Date().timeIntervalSince1970 * 1000) else {
            throw failure("Adapter request expired before permission check")
        }
        guard AccessibilityDictationTarget.requestAccessibilityAccess() else {
            throw failure("Enable Accessibility for Sage in System Settings to use this action")
        }
    }

    private func requireAccessibility() throws {
        guard AccessibilityDictationTarget.isAccessibilityTrusted else {
            throw failure("Enable Accessibility for Sage in System Settings to use this action")
        }
    }

    private func matching(_ app: NSRunningApplication, _ selector: [String: Any]) throws -> [AXUIElement] {
        let role = selector["role"] as? String
        let name = selector["label"] as? String
        let id = selector["automation_id"] as? String
        guard [role, name, id].contains(where: { $0?.isEmpty == false }) else { throw failure("An explicit selector is required") }
        let root = AXUIElementCreateApplication(app.processIdentifier)
        return descendants(root, limit: 500).filter { item in
            !secure(item) && (role == nil || string(item, kAXRoleAttribute).replacingOccurrences(of: "AX", with: "").caseInsensitiveCompare(role!.replacingOccurrences(of: "AX", with: "")) == .orderedSame)
                && (name == nil || label(item) == name) && (id == nil || string(item, kAXIdentifierAttribute) == id)
        }
    }

    private func descendants(_ root: AXUIElement, limit: Int) -> [AXUIElement] {
        AXUIElementSetMessagingTimeout(root, 0.3)
        let deadline = Date().addingTimeInterval(1)
        var queue: [(AXUIElement, Int)] = [(root, 0)]; var result: [AXUIElement] = []
        while !queue.isEmpty && result.count < limit && Date() < deadline {
            let (item, depth) = queue.removeFirst(); result.append(item)
            if depth < 8, let children = attribute(item, kAXChildrenAttribute) as? [AXUIElement] { queue.append(contentsOf: children.prefix(limit - result.count).map { ($0, depth + 1) }) }
        }
        return result
    }

    private func attribute(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
        var value: CFTypeRef?
        return AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success ? value : nil
    }
    private func element(_ root: AXUIElement, _ name: String) -> AXUIElement? {
        guard let value = attribute(root, name), CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        return unsafeDowncast(value, to: AXUIElement.self)
    }
    private func string(_ element: AXUIElement, _ name: String) -> String { String((attribute(element, name) as? String ?? "").prefix(4000)) }
    private func label(_ element: AXUIElement) -> String { let title = string(element, kAXTitleAttribute); return title.isEmpty ? string(element, kAXDescriptionAttribute) : title }
    private func secure(_ element: AXUIElement) -> Bool { string(element, kAXSubroleAttribute).localizedCaseInsensitiveContains("secure") || string(element, kAXRoleAttribute).localizedCaseInsensitiveContains("password") }
    private func failure(_ text: String) -> Error { SageClientError.protocolError(text) }
}
