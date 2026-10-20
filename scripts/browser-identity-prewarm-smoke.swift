import AppKit
import Foundation

struct Sage_Ipc_V2_ApplicationTarget: Equatable, Sendable {
    var platform = ""
    var bundlePath = ""
    var identifier = ""
    var codeDigests: [String] = []
    var codeDigest = ""
    var signer = ""
}

@main
struct BrowserIdentityPrewarmSmoke {
    @MainActor
    static func main() async throws {
        guard let chrome = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.google.Chrome") else {
            print("SKIP: Google Chrome is not installed")
            return
        }

        let scheduledAt = ProcessInfo.processInfo.systemUptime
        let warmup = SignedApplicationIdentity.prewarm(chrome)
        let scheduleMilliseconds = (ProcessInfo.processInfo.systemUptime - scheduledAt) * 1_000
        precondition(scheduleMilliseconds < 1_000, "Chrome bundle validation blocked app startup")

        await warmup.value
        let warmupMilliseconds = (ProcessInfo.processInfo.systemUptime - scheduledAt) * 1_000
        let lookupStarted = ProcessInfo.processInfo.systemUptime
        let target = try SignedApplicationIdentity.inspect(chrome)
        let warmLookupMilliseconds = (ProcessInfo.processInfo.systemUptime - lookupStarted) * 1_000
        precondition(target.identifier == "com.google.Chrome")
        precondition(warmLookupMilliseconds < 1_000, "A warmed Chrome identity exceeded the one-second component budget")
        try SignedApplicationIdentity.validate(target)

        print(
            "Chrome identity prewarm: schedule_ms=\(scheduleMilliseconds), " +
            "background_validation_ms=\(warmupMilliseconds), " +
            "warmed_lookup_ms=\(warmLookupMilliseconds); Chrome was not launched."
        )
    }
}
