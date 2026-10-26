import AppKit
import ApplicationServices
import Foundation

/// Exercises only this executable's disposable child window. The fixture never
/// calls activate(), makeKey(), orderFront(), menus, keys or another application.
@main
struct NativeWindowLive {
    struct WindowNotification: Codable { let name: String; let elapsedUS: Int64 }
    @MainActor final class WindowNotifications {
        let window: AXUIElement
        let origin: ContinuousClock.Instant
        var observer: AXObserver?
        var events: [WindowNotification] = []
        var registration: [String: Int32] = [:]
        let names = [kAXWindowMiniaturizedNotification as String, kAXWindowDeminiaturizedNotification as String]
        init(processID: pid_t, window: AXUIElement, origin: ContinuousClock.Instant) {
            self.window = window
            self.origin = origin
            var value: AXObserver?
            let status = AXObserverCreate(processID, { _, element, name, context in
                guard let context else { return }
                MainActor.assumeIsolated {
                    let receiver = Unmanaged<WindowNotifications>.fromOpaque(context).takeUnretainedValue()
                    guard CFEqual(element, receiver.window) else { return }
                    receiver.events.append(WindowNotification(name: name as String, elapsedUS: microseconds(since: receiver.origin)))
                }
            }, &value)
            registration["create"] = status.rawValue
            guard status == .success, let value else { return }
            observer = value
            for name in names {
                registration[name] = AXObserverAddNotification(value, window, name as CFString, Unmanaged.passUnretained(self).toOpaque()).rawValue
            }
            CFRunLoopAddSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(value), .commonModes)
        }
        func stop() {
            guard let observer else { return }
            CFRunLoopRemoveSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .commonModes)
            for name in names { _ = AXObserverRemoveNotification(observer, window, name as CFString) }
            self.observer = nil
        }
    }
    struct Measurement: Codable {
        let startUS: Int64
        let operation: String
        let beforeMinimized: Bool
        let expectedMinimized: Bool
        let observedMinimized: Bool
        let attempted: Bool
        let prepareUS: Int64
        let refreshUS: Int64
        let executeUS: Int64
        let verifyUS: Int64
        let totalUS: Int64
    }
    struct Report: Codable {
        let measuredStage: String
        let corpusCommandsExecuted: Int
        let startedAt: Date
        let accessibilityAllowed: Bool
        let foregroundBefore: Int32?
        let foregroundAfter: Int32?
        let observedForegroundPIDs: [Int32]
        let foregroundUnchanged: Bool
        let measurements: [Measurement]
        let requestsDispatched: Int
        let writesAttempted: Int
        let fixtureStopped: Bool
        let diagnostics: [String: String]
        let notificationRegistration: [String: Int32]
        let windowNotifications: [WindowNotification]
        let error: String?
    }
    enum Failure: Error { case permission, fixtureUnavailable, foregroundChanged, resultMismatch, cleanupFailed }
    @MainActor final class FocusSamples {
        var pids: Set<Int32> = []
        func sample() { if let pid = NSWorkspace.shared.frontmostApplication?.processIdentifier { pids.insert(pid) } }
    }
    static func microseconds(since start: ContinuousClock.Instant) -> Int64 {
        let duration = start.duration(to: ContinuousClock().now).components
        return duration.seconds * 1_000_000 + duration.attoseconds / 1_000_000_000_000
    }
    static func diagnose(processID: pid_t) -> [String: String] {
        let app = AXUIElementCreateApplication(processID)
        AXUIElementSetMessagingTimeout(app, 0.05)
        var raw: CFTypeRef?
        var status = AXUIElementCopyAttributeValue(app, kAXWindowsAttribute as CFString, &raw)
        var result = ["windowsStatus": String(status.rawValue), "clientMainThread": String(Thread.isMainThread)]
        if status != .success {
            AXUIElementSetMessagingTimeout(app, 0.5)
            let begin = ContinuousClock().now
            status = AXUIElementCopyAttributeValue(app, kAXWindowsAttribute as CFString, &raw)
            result["diagnosticRetryStatus"] = String(status.rawValue)
            result["diagnosticRetryUS"] = String(microseconds(since: begin))
        }
        result["windowCount"] = String((raw as? [AXUIElement])?.count ?? -1)
        guard status == .success, let windows = raw as? [AXUIElement], windows.count == 1, let window = windows.first else { return result }
        AXUIElementSetMessagingTimeout(window, 0.05)
        var owner: pid_t = 0
        result["ownerStatus"] = String(AXUIElementGetPid(window, &owner).rawValue)
        result["owner"] = String(owner)
        for name in [kAXRoleAttribute, kAXSubroleAttribute, kAXTitleAttribute, kAXMinimizedAttribute] {
            let begin = ContinuousClock().now
            raw = nil
            let status = AXUIElementCopyAttributeValue(window, name as CFString, &raw)
            result[name + "Status"] = String(status.rawValue)
            result[name + "US"] = String(microseconds(since: begin))
            if let raw { result[name] = String(describing: raw); result[name + "Type"] = String(CFGetTypeID(raw)) }
        }
        var writable = DarwinBoolean(false)
        result["settableStatus"] = String(AXUIElementIsAttributeSettable(window, kAXMinimizedAttribute as CFString, &writable).rawValue)
        result["settable"] = String(writable.boolValue)
        result["booleanType"] = String(CFBooleanGetTypeID())
        return result
    }
    @MainActor static func main() {
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        Task { @MainActor in
            do { try await run(); exit(EXIT_SUCCESS) }
            catch { print(error); exit(EXIT_FAILURE) }
        }
        app.run()
    }
    @MainActor static func run() async throws {
        let args = CommandLine.arguments
        guard args.count == 4 else { fatalError("usage: native-window-live <fixture executable> <stop file> <report json>") }
        NSApplication.shared.setActivationPolicy(.prohibited)
        let started = Date()
        let origin = ContinuousClock().now
        let trusted = AXIsProcessTrusted()
        let before = NSWorkspace.shared.frontmostApplication?.processIdentifier
        let samples = FocusSamples()
        samples.sample()
        let sampler = Task { @MainActor in
            while !Task.isCancelled {
                samples.sample()
                do { try await Task.sleep(for: .milliseconds(10)) } catch { return }
            }
        }
        var child: NSRunningApplication?
        let fixtureURL = URL(fileURLWithPath: args[1]).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let title = "Sage disposable window " + UUID().uuidString
        var measurements: [Measurement] = []
        var failure: String?
        var launched = false
        var diagnostics: [String: String] = [:]
        var progress: [String: String] = ["phase": "launch"]
        var dispatched = 0
        var writes = 0
        var notifications: WindowNotifications?
        do {
            guard trusted else { throw Failure.permission }
            guard !FileManager.default.fileExists(atPath: args[2]) else { throw Failure.fixtureUnavailable }
            let configuration = NSWorkspace.OpenConfiguration()
            configuration.activates = false
            configuration.addsToRecentItems = false
            configuration.createsNewApplicationInstance = true
            configuration.arguments = [title, args[2]]
            let running = try await NSWorkspace.shared.openApplication(at: fixtureURL, configuration: configuration)
            guard running.bundleURL?.standardizedFileURL == fixtureURL.standardizedFileURL else { throw Failure.fixtureUnavailable }
            child = running
            launched = true
            let actor = NativeWindowPreparation()
            let readyUntil = Date().addingTimeInterval(3)
            // Reading this child PID cannot select or activate any user app.
            let app = AXUIElementCreateApplication(running.processIdentifier)
            while true {
                var raw: CFTypeRef?
                AXUIElementSetMessagingTimeout(app, 0.5)
                if FileManager.default.fileExists(atPath: args[2] + ".ready"),
                   AXUIElementCopyAttributeValue(app, kAXWindowsAttribute as CFString, &raw) == .success,
                   let windows = raw as? [AXUIElement], windows.count == 1, let window = windows.first {
                    notifications = WindowNotifications(processID: running.processIdentifier, window: window, origin: origin)
                    break
                }
                guard !running.isTerminated, Date() < readyUntil else { throw Failure.fixtureUnavailable }
                try await Task.sleep(for: .milliseconds(20))
            }
            for operation in [NativeWindowOperation.minimize, .minimize, .restore, .restore] {
                samples.sample()
                guard NSWorkspace.shared.frontmostApplication?.processIdentifier == before else { throw Failure.foregroundChanged }
                let begin = ContinuousClock().now
                let startUS = microseconds(since: origin)
                progress = ["phase": "prepare", "operation": operation.rawValue]
                let anchor = try await actor.prepare(processID: running.processIdentifier, operation: operation, windowTitle: title, requiresForeground: false)
                let prepared = microseconds(since: begin)
                progress["beforeMinimized"] = String(anchor.before.minimized)
                progress["phase"] = "refresh"
                _ = try await actor.refresh(processID: running.processIdentifier, anchor: anchor)
                let refreshed = microseconds(since: begin)
                progress["phase"] = "execute"
                dispatched += 1
                let attempted = try await actor.execute(processID: running.processIdentifier, anchor: anchor, deadline: Date().addingTimeInterval(1))
                writes += attempted ? 1 : 0
                progress["writeAttempted"] = String(attempted)
                let executed = microseconds(since: begin)
                progress["phase"] = "verify"
                let state = try await actor.read(processID: running.processIdentifier, anchor: anchor, deadline: Date().addingTimeInterval(1))
                let verified = microseconds(since: begin)
                guard anchor.confirms(state), attempted == (anchor.before != anchor.expected) else { throw Failure.resultMismatch }
                samples.sample()
                guard NSWorkspace.shared.frontmostApplication?.processIdentifier == before else { throw Failure.foregroundChanged }
                measurements.append(Measurement(startUS: startUS, operation: operation.rawValue, beforeMinimized: anchor.before.minimized,
                    expectedMinimized: anchor.expected.minimized, observedMinimized: state.minimized, attempted: attempted,
                    prepareUS: prepared, refreshUS: refreshed-prepared, executeUS: executed-refreshed, verifyUS: verified-executed, totalUS: verified))
            }
        } catch {
            failure = String(describing: error) + ": " + error.localizedDescription
            if let child, !child.isTerminated { diagnostics = diagnose(processID: child.processIdentifier) }
            diagnostics.merge(progress, uniquingKeysWith: { _, new in new })
            if let data = try? Data(contentsOf: URL(fileURLWithPath: args[2] + ".fixture.json")),
               let fixture = try? JSONDecoder().decode([String: String].self, from: data) {
                diagnostics.merge(fixture, uniquingKeysWith: { _, new in new })
            }
            if let data = try? Data(contentsOf: URL(fileURLWithPath: args[2] + ".window.json")),
               let fixture = try? JSONDecoder().decode([String: String].self, from: data) {
                diagnostics.merge(fixture, uniquingKeysWith: { _, new in new })
            }
        }
        try await Task.sleep(for: .milliseconds(20))
        notifications?.stop()
        if let child, !child.isTerminated {
            try? Data().write(to: URL(fileURLWithPath: args[2]), options: .withoutOverwriting)
            let until = Date().addingTimeInterval(2)
            while !child.isTerminated && Date() < until { try await Task.sleep(for: .milliseconds(20)) }
            if !child.isTerminated { child.terminate() }
            let terminationUntil = Date().addingTimeInterval(1)
            while !child.isTerminated && Date() < terminationUntil { try await Task.sleep(for: .milliseconds(20)) }
        }
        samples.sample()
        sampler.cancel()
        let after = NSWorkspace.shared.frontmostApplication?.processIdentifier
        let unchanged = before != nil && before == after && samples.pids == Set([before!])
        let stopped = !launched || child?.isTerminated == true
        if !stopped && failure == nil { failure = "Fixture did not stop" }
        if !unchanged && failure == nil { failure = "Foreground changed during the check" }
        let report = Report(measuredStage: "Production native window actor on one disposable background fixture; excludes Core, signed-process validation, IPC, UI, approval and animation completion",
            corpusCommandsExecuted: 0, startedAt: started, accessibilityAllowed: trusted,
            foregroundBefore: before, foregroundAfter: after, observedForegroundPIDs: samples.pids.sorted(), foregroundUnchanged: unchanged,
            measurements: measurements, requestsDispatched: dispatched, writesAttempted: writes,
            fixtureStopped: stopped, diagnostics: diagnostics, notificationRegistration: notifications?.registration ?? [:],
            windowNotifications: notifications?.events ?? [], error: failure)
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        encoder.dateEncodingStrategy = .iso8601
        try encoder.encode(report).write(to: URL(fileURLWithPath: args[3]), options: .atomic)
        print("Background window checks: \(measurements.count)/4; foreground unchanged: \(unchanged); fixture stopped: \(stopped).")
        if let failure { print(failure); exit(EXIT_FAILURE) }
    }
}
