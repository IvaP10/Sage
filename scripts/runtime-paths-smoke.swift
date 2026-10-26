import Darwin
import Foundation

enum SageClientError: Error {
    case authenticationFailed(String)
}

@main
enum RuntimePathsSmoke {
    static func main() throws {
        let support = URL(fileURLWithPath: "/tmp/sage-support", isDirectory: true)
        let release = try SageRuntimePaths.make(
            applicationSupport: support,
            environment: [:],
            developmentBuild: false
        )
        precondition(release.dataDirectory.path == "/tmp/sage-support/Sage")
        precondition(release.coreArguments == ["--bootstrap-stdin"])
        expectFailure {
            _ = try SageRuntimePaths.make(
                applicationSupport: support,
                environment: ["SAGE_DEVELOPMENT_DATA_DIRECTORY": "/tmp/override"],
                developmentBuild: false
            )
        }
        let development = try SageRuntimePaths.make(
            applicationSupport: support, environment: [:], developmentBuild: true,
            bundleIdentifier: "com.ivanpadeliya.sage.development",
            applicationBundleURL: URL(fileURLWithPath: "/tmp/package-copy-a/Sage Development.app")
        )
        let copiedDevelopment = try SageRuntimePaths.make(
            applicationSupport: support, environment: [:], developmentBuild: true,
            bundleIdentifier: "com.ivanpadeliya.sage.development",
            applicationBundleURL: URL(fileURLWithPath: "/tmp/package-copy-b/Sage Development.app")
        )
        let sameDevelopment = try SageRuntimePaths.make(
            applicationSupport: support, environment: [:], developmentBuild: true,
            bundleIdentifier: "com.ivanpadeliya.sage.development",
            applicationBundleURL: URL(fileURLWithPath: "/tmp/package-copy-a/Sage Development.app")
        )
        precondition(development.dataDirectory.path.hasPrefix("/tmp/sage-support/Sage Development/"))
        precondition(development.socketPath.utf8.count < 104)
        precondition(development.dataDirectory != copiedDevelopment.dataDirectory)
        precondition(development.dataDirectory == sameDevelopment.dataDirectory)
        let preview = try SageRuntimePaths.make(
            applicationSupport: support, environment: [:], developmentBuild: true,
            bundleIdentifier: "com.ivanpadeliya.sage.development.featurepreview",
            applicationBundleURL: URL(fileURLWithPath: "/tmp/Sage Feature Preview.app")
        )
        precondition(preview.usesDevelopmentProfile && preview.dataDirectory != release.dataDirectory)
        expectFailure {
            _ = try SageRuntimePaths.make(
                applicationSupport: support, environment: [:], developmentBuild: false,
                bundleIdentifier: "com.ivanpadeliya.sage.development.featurepreview"
            )
        }
        precondition(development.socketPath == development.dataDirectory.appendingPathComponent("sage-core.sock").path)
        precondition(development.coreArguments.suffix(2) == ["--data-dir", development.dataDirectory.path])
        precondition(development.coreArguments.contains("--development-profile"))
        let existingSourceMode = try SageRuntimePaths.make(
            applicationSupport: support, environment: [:], developmentBuild: true
        )
        precondition(existingSourceMode.dataDirectory == release.dataDirectory)
        for invalid in ["relative", "", "/tmp/../oops", "/tmp/./oops", "/tmp/line\nbreak", "/tmp/\u{7f}"] {
            expectFailure {
                _ = try SageRuntimePaths.make(
                    applicationSupport: support,
                    environment: ["SAGE_DEVELOPMENT_DATA_DIRECTORY": invalid],
                    developmentBuild: true
                )
            }
        }
        expectFailure {
            _ = try SageRuntimePaths.make(
                applicationSupport: support,
                environment: ["SAGE_DEVELOPMENT_DATA_DIRECTORY": "/tmp/" + String(repeating: "x", count: 95)],
                developmentBuild: true
            )
        }
        let root = URL(fileURLWithPath: "/tmp/sage-runtime-\(UUID().uuidString.prefix(8))", isDirectory: true)
        try FileManager.default.createDirectory(
            at: root, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700]
        )
        defer { try? FileManager.default.removeItem(at: root) }
        func paths(_ component: String) throws -> SageRuntimePaths {
            try SageRuntimePaths.make(
                applicationSupport: support,
                environment: ["SAGE_DEVELOPMENT_DATA_DIRECTORY": root.appendingPathComponent(component).path],
                developmentBuild: true
            )
        }
        let profile = try paths("private")
        try profile.prepareForUse()
        try profile.prepareForUse()
        let store = IPCSecretStore(runtimePaths: profile)
        let secret = try store.loadOrCreateSecret()
        precondition(secret.count == 32)
        let reloaded = try store.loadOrCreateSecret()
        precondition(reloaded == secret)
        let key = profile.dataDirectory.appendingPathComponent("ipc-auth-v2.key")
        let attributes = try FileManager.default.attributesOfItem(atPath: key.path)
        precondition((attributes[.posixPermissions] as! NSNumber).intValue == 0o600)
        // Reject malformed files before a potentially unbounded read or a
        // blocking FIFO open. Each case keeps the production store path.
        try Data(repeating: 0x41, count: 1_024 * 1_024).write(to: key)
        expectFailure { _ = try store.loadOrCreateSecret() }
        try FileManager.default.removeItem(at: key)
        let savedKey = profile.dataDirectory.appendingPathComponent("saved-key")
        try secret.write(to: savedKey)
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: savedKey.path)
        try FileManager.default.createSymbolicLink(at: key, withDestinationURL: savedKey)
        expectFailure { _ = try store.loadOrCreateSecret() }
        try FileManager.default.removeItem(at: key)
        precondition(Darwin.link(savedKey.path, key.path) == 0)
        expectFailure { _ = try store.loadOrCreateSecret() }
        try FileManager.default.removeItem(at: key)
        precondition(Darwin.mkfifo(key.path, 0o600) == 0)
        let fifoStarted = Date()
        expectFailure { _ = try store.loadOrCreateSecret() }
        precondition(Date().timeIntervalSince(fifoStarted) < 1)
        try FileManager.default.removeItem(at: key)
        try FileManager.default.removeItem(at: savedKey)
        let replacementSecret = try store.loadOrCreateSecret()
        precondition(replacementSecret.count == 32)

        let parallel = try paths("parallel")
        try parallel.prepareForUse()
        let results = ConcurrentKeys()
        DispatchQueue.concurrentPerform(iterations: 24) { _ in
            do { results.append(.success(try IPCSecretStore(runtimePaths: parallel).loadOrCreateSecret())) }
            catch { results.append(.failure(error)) }
        }
        results.verify()

        let shared = try paths("shared")
        try FileManager.default.createDirectory(
            at: shared.dataDirectory, withIntermediateDirectories: false,
            attributes: [.posixPermissions: 0o755]
        )
        expectFailure { try shared.prepareForUse() }
        let unchanged = try FileManager.default.attributesOfItem(atPath: shared.dataDirectory.path)
        precondition((unchanged[.posixPermissions] as! NSNumber).intValue == 0o755)
        let unrelated = try paths("unrelated")
        try FileManager.default.createDirectory(
            at: unrelated.dataDirectory, withIntermediateDirectories: false,
            attributes: [.posixPermissions: 0o700]
        )
        let keep = unrelated.dataDirectory.appendingPathComponent("keep.txt")
        try Data("keep".utf8).write(to: keep)
        expectFailure { try unrelated.prepareForUse() }
        let retained = try String(contentsOf: keep, encoding: .utf8)
        precondition(retained == "keep")
        let symlink = try paths("symlink")
        try FileManager.default.createSymbolicLink(at: symlink.dataDirectory, withDestinationURL: profile.dataDirectory)
        expectFailure { try symlink.prepareForUse() }
        let markerAlias = try paths("marker-alias")
        try FileManager.default.createDirectory(
            at: markerAlias.dataDirectory, withIntermediateDirectories: false,
            attributes: [.posixPermissions: 0o700]
        )
        try FileManager.default.createSymbolicLink(
            at: markerAlias.dataDirectory.appendingPathComponent(".sage-development-profile"),
            withDestinationURL: profile.dataDirectory.appendingPathComponent(".sage-development-profile")
        )
        expectFailure { try markerAlias.prepareForUse() }
        let markerFIFO = try paths("marker-fifo")
        try FileManager.default.createDirectory(
            at: markerFIFO.dataDirectory, withIntermediateDirectories: false,
            attributes: [.posixPermissions: 0o700]
        )
        precondition(Darwin.mkfifo(markerFIFO.dataDirectory.appendingPathComponent(".sage-development-profile").path, 0o600) == 0)
        let markerStarted = Date()
        expectFailure { try markerFIFO.prepareForUse() }
        precondition(Date().timeIntervalSince(markerStarted) < 1)
        print("Runtime profiles: release isolation, shared socket/core paths, private directory guards, marker integrity and IPC secret persistence passed.")
    }

    private final class ConcurrentKeys: @unchecked Sendable {
        private let lock = NSLock()
        private var values: [Data] = []
        private var errors: [String] = []
        func append(_ result: Result<Data, Error>) {
            lock.withLock {
                switch result {
                case .success(let value): values.append(value)
                case .failure(let error): errors.append(error.localizedDescription)
                }
            }
        }
        func verify() {
            lock.withLock {
                precondition(errors.isEmpty, "Concurrent local IPC initialization failed: \(errors)")
                precondition(values.count == 24 && values.allSatisfy { $0.count == 32 && $0 == values[0] })
            }
        }
    }

    private static func expectFailure(_ body: () throws -> Void) {
        do { try body(); preconditionFailure("Expected invalid profile to fail") }
        catch {}
    }
}
