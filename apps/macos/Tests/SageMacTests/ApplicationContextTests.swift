import AppKit
import XCTest
@testable import SageMac

private actor ApplicationContextPipeReader {
    private var buffered = Data()
    func next() throws -> String? {
        while true {
            if let end = buffered.firstIndex(of: 10) {
                let line = buffered[..<end]
                buffered.removeSubrange(...end)
                return String(data: line, encoding: .utf8)
            }
            let bytes = try FileHandle.standardInput.read(upToCount: 4096) ?? Data()
            if bytes.isEmpty { return nil }
            buffered.append(bytes)
            guard buffered.count <= 16_384 else { throw CocoaError(.fileReadTooLarge) }
        }
    }
}

final class ApplicationContextTests: XCTestCase {
    @MainActor
    func testApplicationContextRejectsExtraScopeAndExpiredRequests() async throws {
        let adapter = PlatformAdapter()
        for (payload, milliseconds) in [("{\"include_page_text\":true}", 350), ("{}", -1)] {
            var request = Sage_Ipc_V2_AdapterRequest()
            request.requestID = UUID().uuidString
            request.operation = "foreground_application_context"
            request.json = payload
            request.expiresAtUnixMs = Int64(Date().timeIntervalSince1970 * 1000) + Int64(milliseconds)
            let result = await adapter.handle(request)
            XCTAssertFalse(result.success)
            XCTAssertFalse(result.hasApplicationTarget)
        }
    }

    /// Opt-in test transport for the Rust corpus runner. Uses the actual
    /// production adapter and never opens a window or permits an effect RPC.
    @MainActor
    func testApplicationContextLivePipe() async throws {
        guard ProcessInfo.processInfo.environment["SAGE_APPLICATION_CONTEXT_PIPE"] == "1" else {
            throw XCTSkip("The live Core corpus runner enables this read-only pipe")
        }
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        let adapter = PlatformAdapter()
        let reader = ApplicationContextPipeReader()
        let initial = NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0
        var observed = 0
        var independentlyMatched = true
        func emit(_ prefix: String, _ data: Data) throws {
            try FileHandle.standardOutput.write(contentsOf: Data((prefix + data.base64EncodedString() + "\n").utf8))
        }
        try emit("SAGE_CONTEXT_READY:", JSONSerialization.data(withJSONObject: ["foreground_pid":initial]))
        while let line = try await reader.next() {
            guard let packet = Data(base64Encoded: line) else { throw CocoaError(.fileReadCorruptFile) }
            let request = try Sage_Ipc_V2_AdapterRequest(serializedBytes: packet)
            guard request.operation == "foreground_application_context", !request.hasGrant,
                  !request.hasApplicationTarget, !request.hasBrowserTarget else {
                throw CocoaError(.featureUnsupported)
            }
            let before = NSWorkspace.shared.frontmostApplication
            let result = await adapter.handle(request)
            let after = NSWorkspace.shared.frontmostApplication
            if result.success {
                let value = try JSONSerialization.jsonObject(with: Data(result.json.utf8)) as? [String:Any] ?? [:]
                independentlyMatched = independentlyMatched
                    && (value["application_identifier"] as? String) == before?.bundleIdentifier
                    && (value["application_name"] as? String) == before?.localizedName
                    && (value["process_id"] as? NSNumber)?.int32Value == before?.processIdentifier
                    && before?.processIdentifier == after?.processIdentifier
                observed += 1
            }
            try emit("SAGE_CONTEXT_RESULT:", result.serializedData())
        }
        let ending = NSWorkspace.shared.frontmostApplication?.processIdentifier ?? 0
        try emit("SAGE_CONTEXT_STOPPED:", JSONSerialization.data(withJSONObject: [
            "foreground_before":initial, "foreground_after":ending,
            "foreground_unchanged":initial == ending, "independent_observations_matched":independentlyMatched,
            "successful_observations":observed, "app_activations":0,
        ]))
        XCTAssertTrue(independentlyMatched)
    }
}
