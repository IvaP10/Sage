import ApplicationServices
import Darwin
import Foundation

struct BrowserTabReadback: Sendable {
    let url: String
    let elapsedMilliseconds: Int
}

/// Retains only browser chrome objects. Web content is never traversed. An OS
/// URL-open callback is a dispatch receipt, not evidence that a tab appeared.
actor BrowserTabOpening {
    /// Wait for a real navigation outcome. Cold startup and network response
    /// latency cannot be inferred from the URL-dispatch callback.
    static let tabVerificationWindowSeconds = 12.0
    static let maximumAccessibilityMessageSeconds: TimeInterval = 0.25

    static func accessibilityMessageTimeout(remainingSeconds: TimeInterval) -> Float? {
        guard remainingSeconds.isFinite, remainingSeconds > 0 else { return nil }
        return Float(min(maximumAccessibilityMessageSeconds, remainingSeconds))
    }

    static func verificationDeadline(dispatchedAt: Date, actionDeadline: Date) -> Date {
        min(actionDeadline, dispatchedAt.addingTimeInterval(tabVerificationWindowSeconds))
    }

    static func verificationElapsedMilliseconds(dispatchedAtUptime: TimeInterval, observedAtUptime: TimeInterval) -> Int {
        guard dispatchedAtUptime.isFinite, observedAtUptime.isFinite,
              observedAtUptime >= dispatchedAtUptime else { return 0 }
        let milliseconds = (observedAtUptime - dispatchedAtUptime) * 1_000
        guard milliseconds < Double(Int.max) else { return Int.max }
        return Int(milliseconds)
    }

    static func isSelectedTab(value: Any?, selected: Any?) -> Bool {
        (value as? NSNumber)?.boolValue == true || (selected as? NSNumber)?.boolValue == true
    }

    private struct Tab {
        let element: AXUIElement
        let selected: Bool
        let url: String
    }
    private struct Record {
        let before: [AXUIElement]
        let requestedURL: String
        let codeDigest: String
        let started: Date
        var processID: pid_t?
        var dispatchedAt: Date?
        var dispatchedAtUptime: TimeInterval?
    }
    private var records: [String: Record] = [:]

    static func destination(_ raw: String) -> URL? {
        guard raw.utf8.count <= 4096, !raw.contains("\\"),
              !raw.unicodeScalars.contains(where: { CharacterSet.whitespacesAndNewlines.contains($0) || CharacterSet.controlCharacters.contains($0) }),
              let url = URL(string: raw), url.scheme?.lowercased() == "https", let host = url.host, publicHost(host),
              url.user == nil, url.password == nil,
              url.port == nil || url.port == 443,
              host != "localhost", host != "127.0.0.1", host != "::1" else { return nil }
        return url
    }

    private static func publicHost(_ value: String) -> Bool {
        let host = value.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
        var ipv4 = in_addr()
        if host.withCString({ inet_pton(AF_INET, $0, &ipv4) }) == 1 {
            let b = withUnsafeBytes(of: ipv4.s_addr) { Array($0) }
            return b[0] > 0 && b[0] < 224 && b[0] != 10 && b[0] != 127
                && !(b[0] == 172 && (16...31).contains(b[1])) && !(b[0] == 192 && b[1] == 168)
                && !(b[0] == 169 && b[1] == 254) && !(b[0] == 100 && (64...127).contains(b[1]))
                && !(b[0] == 192 && b[1] == 0) && !(b[0] == 192 && b[1] == 88 && b[2] == 99)
                && !(b[0] == 198 && (b[1] == 18 || b[1] == 19))
                && !(b[0] == 198 && b[1] == 51 && b[2] == 100) && !(b[0] == 203 && b[1] == 0 && b[2] == 113)
        }
        var ipv6 = in6_addr()
        if host.withCString({ inet_pton(AF_INET6, $0, &ipv6) }) == 1 {
            let b = withUnsafeBytes(of: ipv6) { Array($0) }
            let first = UInt16(b[0]) << 8 | UInt16(b[1])
            let second = UInt16(b[2]) << 8 | UInt16(b[3])
            return first & 0xe000 == 0x2000 && first != 0x2002 && first != 0x3fff
                && !(first == 0x2001 && (second < 0x0200 || second == 0x0db8))
        }
        return host.contains(".") && !host.contains(":")
            && ![".localhost", ".local", ".internal"].contains(where: host.hasSuffix)
    }

    static func matches(requested: String, observed: String) -> Bool {
        guard let expected = destination(requested), let actual = destination(observed),
              var reference = URLComponents(url: expected, resolvingAgainstBaseURL: false),
              var components = URLComponents(url: actual, resolvingAgainstBaseURL: false) else { return false }
        if actual.host == "www." + (expected.host ?? "") { components.host = expected.host }
        reference.scheme = "https"
        components.scheme = "https"
        reference.host = reference.host?.lowercased()
        components.host = components.host?.lowercased()
        if reference.path.isEmpty { reference.path = "/" }
        if components.path.isEmpty { components.path = "/" }
        if reference.port == 443 { reference.port = nil }
        if components.port == 443 { components.port = nil }
        return components.url == reference.url
    }

    func prepare(processID: pid_t?, url: String, codeDigest: String) throws -> String {
        try Task.checkCancellation()
        guard AXIsProcessTrusted(), Self.destination(url) != nil else {
            throw failure("Browser tab verification needs Accessibility access and a public HTTPS address")
        }
        records = records.filter { Date().timeIntervalSince($0.value.started) < 30 }
        guard records.count < 8 else { throw failure("Too many browser openings are awaiting verification") }
        let before = try processID.map { try snapshot($0, deadline: Date().addingTimeInterval(2)) } ?? []
        let id = UUID().uuidString.lowercased()
        records[id] = Record(before: before.map(\.element), requestedURL: url, codeDigest: codeDigest, started: Date(), processID: nil, dispatchedAt: nil, dispatchedAtUptime: nil)
        return id
    }

    func dispatched(_ id: String, processID: pid_t) throws {
        guard var record = records[id], record.processID == nil else { throw failure("Browser dispatch receipt expired") }
        record.processID = processID
        record.dispatchedAt = Date()
        record.dispatchedAtUptime = ProcessInfo.processInfo.systemUptime
        records[id] = record
    }

    func discard(_ id: String) { records.removeValue(forKey: id) }

    func observe(id: String, processID: pid_t, url: String, codeDigest: String, deadline: Date) async throws -> BrowserTabReadback {
        guard let record = records[id], record.processID == processID,
              let dispatchedAt = record.dispatchedAt,
              let dispatchedAtUptime = record.dispatchedAtUptime,
              record.requestedURL == url, record.codeDigest == codeDigest,
              Date().timeIntervalSince(record.started) < 30 else {
            throw failure("Browser opening receipt is missing, expired or belongs to another action")
        }
        // One observation request consumes the receipt. Polling only reads;
        // it never repeats URL dispatch, including after cancellation.
        records.removeValue(forKey: id)
        let deadline = Self.verificationDeadline(dispatchedAt: dispatchedAt, actionDeadline: deadline)
        while Date() < deadline {
            try Task.checkCancellation()
            let tabs = try snapshot(processID, deadline: min(deadline, Date().addingTimeInterval(0.75)))
            let fresh = tabs.filter { tab in !record.before.contains { CFEqual($0, tab.element) } }
            if tabs.count == record.before.count + 1, fresh.count == 1,
               let tab = fresh.first, tab.selected, Self.matches(requested: url, observed: tab.url) {
                return BrowserTabReadback(
                    url: tab.url,
                    elapsedMilliseconds: Self.verificationElapsedMilliseconds(
                        dispatchedAtUptime: dispatchedAtUptime,
                        observedAtUptime: ProcessInfo.processInfo.systemUptime
                    )
                )
            }
            try await Task.sleep(for: .milliseconds(20))
        }
        throw failure("A new selected browser tab at the requested address could not be verified; the URL was dispatched once")
    }

    private func snapshot(_ processID: pid_t, deadline: Date) throws -> [Tab] {
        guard AXIsProcessTrusted() else { throw failure("Enable Accessibility for Sage to verify browser tabs") }
        let app = AXUIElementCreateApplication(processID)
        let (status, rawWindows) = attributeResult(app, kAXWindowsAttribute, deadline: deadline)
        guard status == .success else {
            throw failure("Browser windows could not be read (Accessibility error \(status.rawValue)).")
        }
        guard let windows = rawWindows as? [AXUIElement], windows.count <= 16 else {
            throw failure("Browser window information is invalid or exceeds the 16-window limit")
        }
        var result: [Tab] = []
        for window in windows {
            var queue: [(AXUIElement, Int, String)] = [(window, 0, "")]
            var queueIndex = 0
            var queuedCount = 1
            var visited: [AXUIElement] = []
            var windowTabs: [(AXUIElement, Bool)] = []
            var document = string(window, kAXDocumentAttribute, deadline: deadline)
            while queueIndex < queue.count {
                try Task.checkCancellation()
                guard Date() < deadline, visited.count < 512 else { throw failure("Browser chrome inspection exceeded its bound") }
                let (item, depth, parentRole) = queue[queueIndex]
                queueIndex += 1
                if visited.contains(where: { CFEqual($0, item) }) { continue }
                visited.append(item)
                let itemAttributes = multipleAttributes(
                    item, [kAXRoleAttribute, kAXChildrenAttribute], deadline: deadline
                )
                let role = itemAttributes?.first as? String
                    ?? string(item, kAXRoleAttribute, deadline: deadline)
                if role == "AXWebArea" {
                    if Self.destination(document) == nil { document = string(item, "AXURL", deadline: deadline) }
                    continue
                }
                if role == "AXTab" || (role == "AXRadioButton" && parentRole == "AXTabGroup") {
                    let state = multipleAttributes(
                        item, [kAXValueAttribute, kAXSelectedAttribute], deadline: deadline
                    )
                    let selected = if let state, state.count == 2,
                                      state.contains(where: { $0 is NSNumber }) {
                        Self.isSelectedTab(value: state[0], selected: state[1])
                    } else {
                        Self.isSelectedTab(
                            value: attribute(item, kAXValueAttribute, deadline: deadline),
                            selected: attribute(item, kAXSelectedAttribute, deadline: deadline)
                        )
                    }
                    windowTabs.append((item, selected))
                    continue
                }
                // Page text and editor subtrees cannot contain browser tabs.
                if ["AXTextArea", "AXMenuBar", "AXMenu"].contains(role) { continue }
                let children = itemAttributes?.last as? [AXUIElement]
                    ?? attribute(item, kAXChildrenAttribute, deadline: deadline) as? [AXUIElement]
                    ?? []
                guard children.count <= 256, depth < 12 || children.isEmpty else { throw failure("Browser chrome structure is not supported") }
                guard queuedCount + children.count <= 1_024 else { throw failure("Browser chrome structure is too large to inspect safely") }
                queuedCount += children.count
                queue.append(contentsOf: children.map { ($0, depth + 1, role) })
            }
            result.append(contentsOf: windowTabs.map { Tab(element: $0.0, selected: $0.1, url: document) })
        }
        guard windows.isEmpty || !result.isEmpty else { throw failure("This browser does not expose verifiable accessibility tabs") }
        return result
    }

    private func attribute(_ element: AXUIElement, _ name: String, deadline: Date) -> CFTypeRef? {
        let (status, value) = attributeResult(element, name, deadline: deadline)
        return status == .success ? value : nil
    }

    private func attributeResult(_ element: AXUIElement, _ name: String, deadline: Date) -> (AXError, CFTypeRef?) {
        guard let timeout = Self.accessibilityMessageTimeout(
            remainingSeconds: deadline.timeIntervalSinceNow
        ) else { return (.cannotComplete, nil) }
        AXUIElementSetMessagingTimeout(element, timeout)
        var value: CFTypeRef?
        let status = AXUIElementCopyAttributeValue(element, name as CFString, &value)
        return (status, value)
    }

    private func multipleAttributes(_ element: AXUIElement, _ names: [String], deadline: Date) -> [Any]? {
        guard let timeout = Self.accessibilityMessageTimeout(
            remainingSeconds: deadline.timeIntervalSinceNow
        ) else { return nil }
        AXUIElementSetMessagingTimeout(element, timeout)
        var values: CFArray?
        guard AXUIElementCopyMultipleAttributeValues(element, names as CFArray, [], &values) == .success,
              let values, CFArrayGetCount(values) == names.count,
              let result = values as? [Any], result.count == names.count else {
            return nil
        }
        return result
    }

    private func string(_ element: AXUIElement, _ name: String, deadline: Date) -> String {
        let value = attribute(element, name, deadline: deadline)
        if let url = value as? URL { return url.absoluteString }
        return value as? String ?? ""
    }
    private func failure(_ text: String) -> NSError { NSError(domain: "SageBrowserTab", code: 1, userInfo: [NSLocalizedDescriptionKey: text]) }
}
