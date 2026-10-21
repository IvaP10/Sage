import Foundation
import Darwin

@MainActor
final class CoreSupervisor {
    private var process: Process?

    func startIfNeeded(secret: Data) throws {
        guard process?.isRunning != true else { return }
        let executable = try locateCore()
        let process = Process()
        process.executableURL = executable
        let paths = try SageRuntimePaths.current()
        try paths.prepareForUse()
        process.arguments = paths.coreArguments
        let bootstrap = Pipe()
        process.standardInput = bootstrap
        let log = try openLog(in: paths.dataDirectory)
        process.standardOutput = log
        process.standardError = log
        try process.run()
        let encoded = Data((secret.base64EncodedString() + "\n").utf8)
        try bootstrap.fileHandleForWriting.write(contentsOf: encoded)
        try bootstrap.fileHandleForWriting.close()
        self.process = process
    }

    /// Keep startup/provider/adapter failures inspectable after a reconnect.
    /// Logs are local, owner-only, bounded across launches and never model input.
    private func openLog(in directory: URL) throws -> FileHandle {
        let logs = directory.appendingPathComponent("logs", isDirectory: true)
        try FileManager.default.createDirectory(at: logs, withIntermediateDirectories: true,
                                                attributes: [.posixPermissions: 0o700])
        let current = logs.appendingPathComponent("core.log")
        if let size = try? current.resourceValues(forKeys: [.fileSizeKey]).fileSize,
           size > 2 * 1024 * 1024 {
            let previous = logs.appendingPathComponent("core.previous.log")
            if FileManager.default.fileExists(atPath: previous.path) {
                try FileManager.default.removeItem(at: previous)
            }
            try FileManager.default.moveItem(at: current, to: previous)
        }
        let descriptor = Darwin.open(current.path, O_WRONLY | O_APPEND | O_CREAT | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard descriptor >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
        var metadata = stat()
        guard fstat(descriptor, &metadata) == 0,
              metadata.st_mode & mode_t(S_IFMT) == mode_t(S_IFREG),
              metadata.st_uid == geteuid(), metadata.st_nlink == 1,
              fchmod(descriptor, 0o600) == 0 else {
            Darwin.close(descriptor)
            throw SageClientError.connectionFailed("Sage could not open its private diagnostic log")
        }
        return FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
    }

    func detach(stopIfIdle: Bool) {
        // Preserve active work if the UI exits, but don't leave an idle Core
        // from this app build behind to block the next build from starting.
        if stopIfIdle, let process, process.isRunning {
            process.terminate()
        }
        process = nil
    }

    private func locateCore() throws -> URL {
        #if DEBUG
        if let override = ProcessInfo.processInfo.environment["SAGE_CORE_EXECUTABLE"] {
            let url = URL(fileURLWithPath: override)
            guard FileManager.default.isExecutableFile(atPath: url.path) else {
                throw SageClientError.connectionFailed("SAGE_CORE_EXECUTABLE is not executable")
            }
            return url
        }
        #endif
        let bundled = Bundle.main.bundleURL
            .appendingPathComponent("Contents/Helpers/sage-core", isDirectory: false)
        guard FileManager.default.isExecutableFile(atPath: bundled.path) else {
            throw SageClientError.connectionFailed(
                "sage-core is missing from Contents/Helpers; set SAGE_CORE_EXECUTABLE for source development"
            )
        }
        return bundled
    }
}
