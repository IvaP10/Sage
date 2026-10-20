import Darwin
import Foundation

/// Stores only the local IPC authentication key. This is transport material,
/// not a provider credential, so opening Sage needs no credential-service prompt.
/// Provider credentials use owner-only local files and are loaded on demand.
struct IPCSecretStore {
    private let secretLength = 32
    private let runtimePaths: SageRuntimePaths?

    init(runtimePaths: SageRuntimePaths? = nil) { self.runtimePaths = runtimePaths }

    func loadOrCreateSecret() throws -> Data {
        let paths = try runtimePaths ?? SageRuntimePaths.current()
        try paths.prepareForUse()
        let directory = paths.dataDirectory
        try FileManager.default.createDirectory(
            at: directory,
            withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700]
        )
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o700],
            ofItemAtPath: directory.path
        )
        let keyURL = directory.appendingPathComponent("ipc-auth-v2.key", isDirectory: false)
        do {
            return try loadSecret(at: keyURL)
        } catch let error as NSError where error.domain == NSPOSIXErrorDomain && error.code == Int(ENOENT) {
            return try createSecret(at: keyURL)
        }
    }

    private func loadSecret(at url: URL) throws -> Data {
        let descriptor = Darwin.open(url.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        guard descriptor >= 0 else { throw posixError() }
        defer { Darwin.close(descriptor) }

        var metadata = stat()
        guard fstat(descriptor, &metadata) == 0 else { throw posixError() }
        let kind = metadata.st_mode & mode_t(S_IFMT)
        guard kind == mode_t(S_IFREG), metadata.st_uid == geteuid(), metadata.st_nlink == 1 else {
            throw SageClientError.authenticationFailed(
                "The local IPC key is not an owner-controlled regular file"
            )
        }
        guard metadata.st_mode & mode_t(S_IRWXG | S_IRWXO) == 0 else {
            throw SageClientError.authenticationFailed(
                "The local IPC key permissions must be 0600"
            )
        }
        guard metadata.st_size == secretLength else {
            throw SageClientError.authenticationFailed(
                "The local IPC key has an invalid length"
            )
        }
        let handle = FileHandle(fileDescriptor: descriptor, closeOnDealloc: false)
        let secret = try handle.read(upToCount: secretLength + 1) ?? Data()
        guard secret.count == secretLength else {
            throw SageClientError.authenticationFailed("The local IPC key has an invalid length")
        }
        return secret
    }

    private func createSecret(at url: URL) throws -> Data {
        var secret = Data(count: secretLength)
        let randomStatus = secret.withUnsafeMutableBytes { buffer in
            SecRandomCopyBytes(kSecRandomDefault, secretLength, buffer.baseAddress!)
        }
        guard randomStatus == errSecSuccess else {
            throw SageClientError.authenticationFailed(
                "Secure random generation failed: \(randomStatus)"
            )
        }

        let directory = Darwin.open(url.deletingLastPathComponent().path,
                                    O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard directory >= 0 else { throw posixError() }
        defer { Darwin.close(directory) }
        var metadata = stat()
        guard fstat(directory, &metadata) == 0,
              metadata.st_mode & mode_t(S_IFMT) == mode_t(S_IFDIR),
              metadata.st_uid == geteuid(), metadata.st_mode & 0o077 == 0 else {
            throw SageClientError.authenticationFailed("Local IPC storage must be a private directory owned by your account")
        }
        let staged = ".ipc-auth-\(UUID().uuidString)"
        let descriptor = Darwin.openat(
            directory, staged,
            O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
            mode_t(S_IRUSR | S_IWUSR)
        )
        guard descriptor >= 0 else { throw posixError() }
        defer {
            Darwin.close(descriptor)
            _ = Darwin.unlinkat(directory, staged, 0)
        }
        guard fchmod(descriptor, mode_t(S_IRUSR | S_IWUSR)) == 0 else {
            throw posixError()
        }
        let handle = FileHandle(fileDescriptor: descriptor, closeOnDealloc: false)
        try handle.write(contentsOf: secret)
        try handle.synchronize()
        // Readers see a complete key. Concurrent launchers retain the first
        // published key rather than replacing each other's transport identity.
        guard renameatx_np(directory, staged, directory, url.lastPathComponent,
                           UInt32(RENAME_EXCL)) == 0 else {
            if errno == EEXIST { return try loadSecret(at: url) }
            throw posixError()
        }
        guard fsync(directory) == 0 else { throw posixError() }
        return secret
    }

    private func posixError() -> NSError {
        NSError(domain: NSPOSIXErrorDomain, code: Int(errno))
    }
}
