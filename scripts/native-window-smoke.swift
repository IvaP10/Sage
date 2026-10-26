import ApplicationServices
import Foundation

@main
struct NativeWindowSmoke {
    struct Fixtures: Decodable { let version: Int; let cases: [NativeWindowAnchor] }
    static func rejects(_ action: () throws -> Void) {
        do { try action(); fatalError("Expected the window binding to refuse the operation") } catch {}
    }
    static func main() async throws {
        guard CommandLine.arguments.count == 2 else { fatalError("Supply the shared window fixture") }
        let fixtures = try JSONDecoder().decode(Fixtures.self, from: Data(contentsOf: URL(fileURLWithPath: CommandLine.arguments[1])))
        precondition(fixtures.version == 1 && fixtures.cases.count == NativeWindowOperation.allCases.count)
        for source in fixtures.cases {
            precondition(source.confirms(source.expected))
            precondition(!source.confirms(source.before))
            let decoded = try JSONDecoder().decode(NativeWindowAnchor.self, from: JSONEncoder().encode(source))
            precondition(decoded == source)
            let anchor = NativeWindowAnchor(bindingID: source.bindingID, processID: source.processID, windowID: source.windowID, windowTitle: source.windowTitle,
                operation: source.operation, expiresAtUnixMs: Int64(Date().addingTimeInterval(120).timeIntervalSince1970 * 1000),
                requiresForeground: source.requiresForeground, before: source.before, expected: source.expected)
            var permit = NativeWindowPermit(anchor: anchor)
            try permit.validate(processID: 42, anchor: anchor, attempted: false)
            rejects { try permit.validate(processID: 43, anchor: anchor, attempted: false) }
            rejects { try permit.validate(processID: 42, anchor: source, attempted: false) }
            rejects { try permit.validate(processID: 42, anchor: anchor, attempted: true) }
            rejects { try permit.validate(processID: 42, anchor: anchor, attempted: false, now: Date().addingTimeInterval(121)) }
            var expired = NativeWindowPermit(anchor: source)
            rejects { try expired.consume(processID: 42, anchor: source) }
            try permit.consume(processID: 42, anchor: anchor)
            rejects { try permit.consume(processID: 42, anchor: anchor) }
            try permit.validate(processID: 42, anchor: anchor, attempted: true)
        }
        let now = Date()
        precondition(NativeWindowReadbackPolicy.deadline(request: now.addingTimeInterval(2), now: now) == now.addingTimeInterval(0.75))
        precondition(NativeWindowReadbackPolicy.deadline(request: now.addingTimeInterval(0.1), now: now) == now.addingTimeInterval(0.1))
        precondition(NativeWindowReadbackPolicy.deadline(request: now.addingTimeInterval(-1), now: now) < now)
        precondition(NativeWindowReadbackPolicy.isTransient(.cannotComplete))
        for status in [AXError.invalidUIElement, .apiDisabled, .attributeUnsupported, .noValue, .success] {
            precondition(!NativeWindowReadbackPolicy.isTransient(status))
        }
        let expectedFolder = URL(fileURLWithPath: "/tmp/Sage Folder", isDirectory: true)
        precondition(NativeFolderReadbackPolicy.matches(document: expectedFolder.absoluteString, expected: expectedFolder))
        for location in ["file:///tmp/Another%20Folder/", "https://example.test/tmp/Sage%20Folder/",
                         "file://remote.test/tmp/Sage%20Folder/", "file:///tmp/Sage%20Folder/?query=x",
                         "file:///tmp/Sage%20Folder/#fragment", "not a URL"] {
            precondition(!NativeFolderReadbackPolicy.matches(document: location, expected: expectedFolder))
        }
        print("Native window: shared minimize and restore fixtures, wire roundtrips, exact results, expiry, process substitution, phase and replay checks passed. No app or window was changed.")
        if !AXIsProcessTrusted() {
            let actor = NativeWindowPreparation()
            for operation in NativeWindowOperation.allCases {
                do {
                    _ = try await actor.prepare(processID: ProcessInfo.processInfo.processIdentifier, operation: operation, windowTitle: nil, requiresForeground: false)
                    fatalError("Window control bypassed missing Accessibility permission")
                } catch NativeWindowError.permission {}
            }
            do {
                _ = try await actor.observeFolder(processID: ProcessInfo.processInfo.processIdentifier,
                    expected: expectedFolder, deadline: Date().addingTimeInterval(1))
                fatalError("Folder observation bypassed missing Accessibility permission")
            } catch NativeWindowError.permission {}
            print("The production window actor refused both operations without Accessibility permission.")
        }
    }
}
