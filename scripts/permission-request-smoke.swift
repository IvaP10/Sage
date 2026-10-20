import Foundation

@main
enum PermissionRequestSmoke {
    @MainActor
    static func main() {
        if CommandLine.arguments.count == 4, CommandLine.arguments[1] == "verify-history" {
            let request = AccessibilityPermissionRequest(
                defaults: UserDefaults(suiteName: CommandLine.arguments[2])!,
                markerURL: URL(fileURLWithPath: CommandLine.arguments[3])
            )
            precondition(request.wasRequested)
            precondition(!request.request(isTrusted: { false }, prompt: {
                preconditionFailure("A relaunched app repeated a permission request")
            }))
            return
        }

        let suite = "sage.permission-request.\(UUID().uuidString)"
        let otherBuildSuite = "sage.permission-request.\(UUID().uuidString)"
        let markerDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent("sage-permission-request-\(UUID().uuidString)", isDirectory: true)
        let markerURL = markerDirectory.appendingPathComponent("accessibility-requested-v1")
        let defaults = UserDefaults(suiteName: suite)!
        let otherBuildDefaults = UserDefaults(suiteName: otherBuildSuite)!
        defer {
            defaults.removePersistentDomain(forName: suite)
            otherBuildDefaults.removePersistentDomain(forName: otherBuildSuite)
            try? FileManager.default.removeItem(at: markerDirectory)
        }
        var allowed = false
        var prompts = 0
        var checks = 0
        let trusted = { checks += 1; return allowed }
        let prompt = { prompts += 1; return allowed }
        let request = AccessibilityPermissionRequest(defaults: defaults, markerURL: markerURL)

        // Merely inspecting status never asks for access or records a request.
        precondition(!request.currentStatus(isTrusted: trusted))
        precondition(!request.wasRequested && prompts == 0 && checks == 1)
        precondition(!request.request(isTrusted: trusted, prompt: prompt))
        precondition(request.wasRequested && prompts == 1)

        // A process relaunch and a different bundle preferences domain share
        // the same durable normal-file request history.
        let relaunched = Process()
        relaunched.executableURL = URL(fileURLWithPath: CommandLine.arguments[0]).standardizedFileURL
        relaunched.arguments = ["verify-history", suite, markerURL.path]
        do { try relaunched.run() } catch { preconditionFailure(error.localizedDescription) }
        relaunched.waitUntilExit()
        precondition(relaunched.terminationStatus == 0)
        let otherBuild = AccessibilityPermissionRequest(defaults: otherBuildDefaults, markerURL: markerURL)
        precondition(otherBuild.wasRequested)
        precondition(!otherBuild.request(isTrusted: trusted, prompt: {
            preconditionFailure("A rebuilt Sage app repeated a permission request")
        }))
        let attributes = try! FileManager.default.attributesOfItem(atPath: markerURL.path)
        precondition((attributes[.posixPermissions] as? NSNumber)?.intValue == 0o600)
        let directoryAttributes = try! FileManager.default.attributesOfItem(atPath: markerDirectory.path)
        precondition((directoryAttributes[.posixPermissions] as? NSNumber)?.intValue == 0o700)

        for _ in 0..<10 {
            precondition(!request.request(isTrusted: trusted, prompt: prompt))
        }
        precondition(prompts == 1)

        // A new instance reads the persisted attempt; it is not saved authority.
        let reopenedDefaults = UserDefaults(suiteName: suite)!
        let reopened = AccessibilityPermissionRequest(defaults: reopenedDefaults, markerURL: markerURL)
        precondition(reopened.wasRequested)
        precondition(!reopened.request(isTrusted: trusted, prompt: prompt))
        allowed = true
        precondition(reopened.currentStatus(isTrusted: trusted))
        precondition(reopened.request(isTrusted: trusted, prompt: prompt))
        allowed = false
        precondition(!reopened.currentStatus(isTrusted: trusted))
        precondition(!reopened.request(isTrusted: trusted, prompt: prompt))
        precondition(prompts == 1)

        // An existing grant from an earlier app version counts as already asked.
        try? FileManager.default.removeItem(at: markerURL)
        defaults.removePersistentDomain(forName: suite)
        allowed = true
        let existingGrant = AccessibilityPermissionRequest(defaults: defaults, markerURL: markerURL)
        precondition(existingGrant.currentStatus(isTrusted: trusted))
        precondition(existingGrant.wasRequested)
        allowed = false
        precondition(!existingGrant.request(isTrusted: trusted, prompt: prompt))
        precondition(prompts == 1)

        // Some system calls can return an immediate grant; it is still checked
        // afresh after revocation and never inferred from the request history.
        try? FileManager.default.removeItem(at: markerURL)
        defaults.removePersistentDomain(forName: suite)
        let freshRequest = AccessibilityPermissionRequest(defaults: defaults, markerURL: markerURL)
        precondition(freshRequest.request(isTrusted: trusted, prompt: {
            precondition(freshRequest.wasRequested)
            prompts += 1
            allowed = true
            return true
        }))
        allowed = false
        precondition(!freshRequest.currentStatus(isTrusted: trusted))
        precondition(!freshRequest.request(isTrusted: trusted, prompt: prompt))
        precondition(prompts == 2)
        print("Accessibility requests: one prompt across relaunches and rebuilt bundle preferences, local history permissions, existing grants and fresh revocation checks passed; no OS prompt was opened.")
    }
}
