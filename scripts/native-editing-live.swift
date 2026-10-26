import AppKit
import ApplicationServices
import Foundation

/// Opt-in native integration check. Opens only its own temporary TextEdit file;
/// never uses the user's existing documents as fixtures. No model or Core runs.
@main
struct NativeEditingLive {
    struct ResultRow: Codable {
        let operation: NativeEditingOperation
        var verified = false
        var attempted = false
        var preparationUS: Int64 = 0
        var refreshUS: Int64 = 0
        var dispatchUS: Int64 = 0
        var readbackUS: Int64 = 0
        var totalUS: Int64 = 0
        var error: String?
        var foregroundBeforeDispatch: ForegroundReading?
    }
    struct ForegroundReading: Codable {
        var workspacePID: Int32?
        var focusedApplicationStatus: Int32
        var focusedPID: Int32?
        var appFrontmost: Bool?
    }
    struct Report: Encodable {
        let measuredStage = "production native editing actor against a temporary TextEdit document; excludes Core, IPC, user approval and model inference"
        let fixtureURL: String
        var launchUS: Int64 = 0
        let modelCalls = 0
        let backgroundOnly = true
        var clipboardRestored = false
        var fixtureCloseAttempted = false
        var fixtureWindowClosed = false
        var cleanupError: String?
        var setupError: String?
        var rows: [ResultRow] = []
    }

    static func failure(_ message: String) -> NSError {
        NSError(domain: "SageNativeEditingLive", code: 1, userInfo: [NSLocalizedDescriptionKey: message])
    }
    static func micros(_ start: ContinuousClock.Instant) -> Int64 {
        let value = start.duration(to: ContinuousClock().now).components
        return value.seconds * 1_000_000 + value.attoseconds / 1_000_000_000_000
    }
    static func attribute(_ name: String, from element: AXUIElement) -> CFTypeRef? {
        AXUIElementSetMessagingTimeout(element, 0.05)
        var value: CFTypeRef?
        return AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success ? value : nil
    }
    static func element(_ name: String, from parent: AXUIElement) -> AXUIElement? {
        guard let value = attribute(name, from: parent), CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        return unsafeDowncast(value, to: AXUIElement.self)
    }
    static func documentURL(_ window: AXUIElement) -> URL? {
        if let value = attribute(kAXDocumentAttribute, from: window) as? URL { return value }
        return (attribute(kAXDocumentAttribute, from: window) as? String).flatMap(URL.init(string:))
    }
    static func sameDocument(_ actual: URL?, expected: URL) -> Bool {
        guard let actual, actual.isFileURL, expected.isFileURL,
              actual.absoluteString.utf8.count <= 4096,
              actual.query == nil, actual.fragment == nil else { return false }
        return actual.resolvingSymlinksInPath().standardizedFileURL == expected.resolvingSymlinksInPath().standardizedFileURL
    }
    static func mayCloseFixture(actual: URL?, expected: URL, edited: Bool?, matches: Int) -> Bool {
        matches == 1 && edited == false && sameDocument(actual, expected: expected)
    }
    static func fixtureWindows(processID: pid_t, document: URL) throws -> [AXUIElement] {
        guard let windows = attribute(kAXWindowsAttribute, from: AXUIElementCreateApplication(processID)) as? [AXUIElement], windows.count <= 64 else {
            throw failure("The temporary fixture's window list is unavailable.")
        }
        let deadline = ContinuousClock().now.advanced(by: .milliseconds(200))
        var matches: [AXUIElement] = []
        for window in windows {
            guard ContinuousClock().now < deadline else { throw failure("Temporary fixture window inspection exceeded its bound.") }
            if sameDocument(documentURL(window), expected: document) { matches.append(window) }
        }
        return matches
    }
    @MainActor
    static func closeOwnCleanFixture(app: NSRunningApplication, document: URL, previouslyObserved: Bool) async -> (attempted: Bool, closed: Bool, error: String?) {
        var attempted = false
        do {
            if app.isTerminated { return (false, previouslyObserved, nil) }
            let matches = try fixtureWindows(processID: app.processIdentifier, document: document)
            if matches.isEmpty { return (false, previouslyObserved, previouslyObserved ? nil : "The fixture never exposed a window; cleanup cannot confirm its state.") }
            guard matches.count == 1, let window = matches.first,
                  let close = element(kAXCloseButtonAttribute, from: window) else {
                throw failure("Temporary fixture cleanup could not identify one exact window and close control.")
            }
            let edited = (attribute(kAXEditedAttribute, from: window) as? NSNumber)?.boolValue
                ?? (attribute(kAXEditedAttribute, from: close) as? NSNumber)?.boolValue
            guard mayCloseFixture(actual: documentURL(window), expected: document, edited: edited, matches: matches.count) else {
                throw failure("Temporary fixture cleanup requires the exact document and an observable clean state.")
            }
            guard AXUIElementPerformAction(close, kAXPressAction as CFString) == .success else {
                throw failure("The temporary fixture's close action was refused.")
            }
            attempted = true
            let deadline = ContinuousClock().now.advanced(by: .milliseconds(300))
            repeat {
                if app.isTerminated { return (true, true, nil) }
                if try fixtureWindows(processID: app.processIdentifier, document: document).isEmpty { return (true, true, nil) }
                if ContinuousClock().now >= deadline { break }
                try? await Task.sleep(for: .milliseconds(10))
            } while true
            return (true, false, "The fixture close action was sent, but the window remained visible within the verification bound.")
        } catch { return (attempted, false, error.localizedDescription) }
    }
    static func checkCleanupRules() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("sage-cleanup-rules-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: root) }
        let expected = root.appendingPathComponent("Sage editing fixture.txt")
        try "Temporary cleanup fixture".write(to: expected, atomically: false, encoding: .utf8)
        guard mayCloseFixture(actual: expected, expected: expected, edited: false, matches: 1) else { throw failure("Cleanup rules rejected their own clean fixture.") }
        for (actual, edited, matches): (URL?, Bool?, Int) in [
            (nil, false, 1),
            (URL(fileURLWithPath: "/tmp/sage-native-editing-another/Sage editing fixture.txt"), false, 1),
            (URL(string: "https://example.com/Sage%20editing%20fixture.txt"), false, 1),
            (expected, true, 1), (expected, nil, 1), (expected, false, 0), (expected, false, 2)
        ] { guard !mayCloseFixture(actual: actual, expected: expected, edited: edited, matches: matches) else { throw failure("Cleanup rules accepted an unknown, dirty, changed or duplicate target.") } }
        let alias = root.appendingPathComponent("Fixture alias.txt")
        try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: expected)
        guard sameDocument(alias, expected: expected) else { throw failure("Cleanup rules failed to resolve an existing fixture alias.") }
        print("Fixture cleanup rules passed: exact document URL, canonical path, clean state, unique match, and unknown/changed/duplicate target rejection. No app was opened or controlled.")
    }
    @MainActor
    static func foregroundReading(processID: pid_t) -> ForegroundReading {
        let system = AXUIElementCreateSystemWide()
        AXUIElementSetMessagingTimeout(system, 0.05)
        var focused: CFTypeRef?
        let status = AXUIElementCopyAttributeValue(system, kAXFocusedApplicationAttribute as CFString, &focused)
        var focusedPID: pid_t?
        if let focused, CFGetTypeID(focused) == AXUIElementGetTypeID() {
            var value: pid_t = 0
            if AXUIElementGetPid(unsafeDowncast(focused, to: AXUIElement.self), &value) == .success { focusedPID = value }
        }
        return ForegroundReading(workspacePID: NSWorkspace.shared.frontmostApplication?.processIdentifier,
                                 focusedApplicationStatus: status.rawValue, focusedPID: focusedPID,
                                 appFrontmost: (attribute(kAXFrontmostAttribute, from: AXUIElementCreateApplication(processID)) as? NSNumber)?.boolValue)
    }
    @MainActor
    static func fixtureWindow(processID: pid_t, document: URL) throws -> AXUIElement {
        guard NSWorkspace.shared.frontmostApplication?.processIdentifier == processID,
              let window = element(kAXFocusedWindowAttribute, from: AXUIElementCreateApplication(processID)),
              sameDocument(documentURL(window), expected: document) else {
            throw failure("The temporary fixture is not the current TextEdit document; no operation was dispatched.")
        }
        return window
    }
    @MainActor
    static func clipboardSnapshot() throws -> [[(NSPasteboard.PasteboardType, Data)]] {
        let board = NSPasteboard.general
        let count = board.changeCount
        var total = 0
        let items = try (board.pasteboardItems ?? []).map { item in
            guard item.types.count <= 16 else { throw failure("Clipboard fixture refused: too many formats to preserve.") }
            return try item.types.map { type in
                guard let data = item.data(forType: type), data.count <= 262_144 else {
                    throw failure("Clipboard fixture refused: a format could not be preserved within its size bound.")
                }
                total += data.count
                guard total <= 1_048_576 else { throw failure("Clipboard fixture refused: preserved data exceeds 1 MiB.") }
                return (type, data)
            }
        }
        guard board.changeCount == count else { throw failure("Clipboard changed while preserving it; no fixture started.") }
        return items
    }

    @MainActor
    static func run() async throws {
        // Register this command-line AppKit client before global AX queries.
        _ = NSApplication.shared
        guard CommandLine.arguments.count == 2 else { throw failure("Supply an output JSON path.") }
        guard AXIsProcessTrusted() else { throw failure("The live runner needs Accessibility permission.") }
        let output = URL(fileURLWithPath: CommandLine.arguments[1])
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("sage-native-editing-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        let document = root.appendingPathComponent("Sage editing fixture.txt")
        try "Sage native editing fixture 🐈\n".write(to: document, atomically: false, encoding: .utf8)
        guard let applicationURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.TextEdit") else {
            throw failure("TextEdit is unavailable.")
        }
        let savedClipboard = try clipboardSnapshot()
        let preservedClipboardVersion = NSPasteboard.general.changeCount
        let board = NSPasteboard.general
        var ownedClipboardVersion: Int?
        var launchedApp: NSRunningApplication?
        var observedFixtureWindow = false
        var report = Report(fixtureURL: document.absoluteString)
        defer {
            if let version = ownedClipboardVersion, board.changeCount == version {
                let restored = savedClipboard.map { fields in
                    let item = NSPasteboardItem()
                    for (type, data) in fields { item.setData(data, forType: type) }
                    return item
                }
                board.clearContents()
                report.clipboardRestored = restored.isEmpty || board.writeObjects(restored)
            } else if ownedClipboardVersion == nil {
                report.clipboardRestored = board.changeCount == preservedClipboardVersion
            }
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
            if let data = try? encoder.encode(report) { try? data.write(to: output, options: .atomic) }
        }
        var runError: Error?
        do {
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.activates = false
        configuration.addsToRecentItems = false
        let launchStart = ContinuousClock().now
        let app: NSRunningApplication
        do {
            app = try await NSWorkspace.shared.open([document], withApplicationAt: applicationURL, configuration: configuration)
            launchedApp = app
            let readyDeadline = Date().addingTimeInterval(5)
            while (try? fixtureWindows(processID: app.processIdentifier, document: document).count) != 1 {
                guard !app.isTerminated, Date() < readyDeadline else { throw failure("TextEdit did not expose the fixture within five seconds.") }
                try await Task.sleep(for: .milliseconds(25))
            }
            observedFixtureWindow = true
            guard NSWorkspace.shared.frontmostApplication?.processIdentifier == app.processIdentifier else {
                throw failure("Background-only check: native editing currently requires its bound app to be foreground. No editing operation was dispatched and no app was activated.")
            }
            report.launchUS = micros(launchStart)
        } catch {
            report.launchUS = micros(launchStart)
            report.setupError = error.localizedDescription
            throw error
        }
        let editing = NativeEditingPreparation()
        for operation in [NativeEditingOperation.copy, .paste, .undo, .redo, .selectAll, .save] {
            var row = ResultRow(operation: operation)
            let start = ContinuousClock().now
            do {
                _ = try fixtureWindow(processID: app.processIdentifier, document: document)
                if operation == .copy || operation == .paste {
                    guard board.changeCount == (ownedClipboardVersion ?? preservedClipboardVersion) else { throw failure("Clipboard changed outside the fixture.") }
                    guard let field = element(kAXFocusedUIElementAttribute, from: AXUIElementCreateApplication(app.processIdentifier)) else { throw failure("Fixture field is unavailable.") }
                    var range = CFRange(location: 0, length: 4)
                    guard let value = AXValueCreate(.cfRange, &range),
                          AXUIElementSetAttributeValue(field, kAXSelectedTextRangeAttribute as CFString, value) == .success else {
                        throw failure("Fixture selection could not be set.")
                    }
                    if operation == .paste {
                        board.clearContents()
                        guard board.setString("Cedar", forType: .string) else { throw failure("Fixture clipboard could not be set.") }
                        ownedClipboardVersion = board.changeCount
                    }
                }
                let preparationStart = ContinuousClock().now
                let anchor = try await editing.prepare(processID: app.processIdentifier, operation: operation)
                row.preparationUS = micros(preparationStart)
                let refreshStart = ContinuousClock().now
                _ = try await editing.refresh(processID: app.processIdentifier, anchor: anchor, operation: operation)
                row.refreshUS = micros(refreshStart)
                row.foregroundBeforeDispatch = foregroundReading(processID: app.processIdentifier)
                let dispatchStart = ContinuousClock().now
                row.attempted = try await editing.execute(processID: app.processIdentifier, anchor: anchor, deadline: Date().addingTimeInterval(2))
                row.dispatchUS = micros(dispatchStart)
                let readbackStart = ContinuousClock().now
                let observed = try await editing.read(processID: app.processIdentifier, anchor: anchor, deadline: Date().addingTimeInterval(1))
                row.readbackUS = micros(readbackStart)
                if operation == .copy { ownedClipboardVersion = observed.clipboardChangeCount.flatMap(Int.init(exactly:)) }
                row.verified = anchor.confirms(observed)
                guard row.verified else { throw NativeEditingError.unverified }
                row.totalUS = micros(start)
                report.rows.append(row)
                print("native_editing_live operation=\(operation.rawValue) verified=true total_us=\(row.totalUS)")
            } catch {
                if operation == .copy, board.changeCount != preservedClipboardVersion,
                   board.string(forType: .string) == "Sage" {
                    ownedClipboardVersion = board.changeCount
                }
                row.totalUS = micros(start)
                row.error = error.localizedDescription
                report.rows.append(row)
                throw error
            }
        }
        } catch { runError = error }
        if let app = launchedApp {
            let cleanup = await closeOwnCleanFixture(app: app, document: document, previouslyObserved: observedFixtureWindow)
            report.fixtureCloseAttempted = cleanup.attempted
            report.fixtureWindowClosed = cleanup.closed
            report.cleanupError = cleanup.error
        }
        if let runError { throw runError }
        guard report.fixtureWindowClosed else { throw failure(report.cleanupError ?? "The temporary fixture's cleanup was not verified.") }
    }

    static func main() async {
        do {
            if CommandLine.arguments.dropFirst().elementsEqual(["--check-cleanup"]) { try checkCleanupRules(); return }
            try await run()
        }
        catch {
            FileHandle.standardError.write(Data((error.localizedDescription + "\n").utf8))
            exit(1)
        }
    }
}
