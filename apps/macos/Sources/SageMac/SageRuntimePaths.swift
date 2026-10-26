import Darwin
import CryptoKit
import Foundation

enum SageRuntimePathError: LocalizedError {
    case invalidDirectory
    case socketPathTooLong
    case unsafeDevelopmentDirectory
    case unrelatedDevelopmentDirectory
    case developmentBuildRequired

    var errorDescription: String? {
        switch self {
        case .invalidDirectory:
            "The development data directory must be an absolute path without dot components or control characters."
        case .socketPathTooLong:
            "The local socket path is too long. Choose a shorter development data directory."
        case .unsafeDevelopmentDirectory:
            "The development data directory must be a private directory owned by your account."
        case .unrelatedDevelopmentDirectory:
            "The development directory contains unrelated files. Choose an empty directory or an existing Sage development profile."
        case .developmentBuildRequired:
            "An isolated development profile requires a development build of Sage."
        }
    }
}

struct SageRuntimePaths {
    let dataDirectory: URL
    let usesDevelopmentProfile: Bool
    var socketPath: String { dataDirectory.appendingPathComponent("sage-core.sock").path }
    var coreArguments: [String] {
        usesDevelopmentProfile
            ? ["--bootstrap-stdin", "--development-profile", "--data-dir", dataDirectory.path]
            : ["--bootstrap-stdin"]
    }
    private static let markerName = ".sage-development-profile"
    private static let markerBytes = Data("Sage development profile v1\n".utf8)

    static func current() throws -> SageRuntimePaths {
        let support = try FileManager.default.url(
            for: .applicationSupportDirectory, in: .userDomainMask,
            appropriateFor: nil, create: false
        )
        #if DEBUG
        let developmentBuild = true
        #else
        let developmentBuild = false
        #endif
        return try make(
            applicationSupport: support, environment: ProcessInfo.processInfo.environment,
            developmentBuild: developmentBuild, bundleIdentifier: Bundle.main.bundleIdentifier,
            applicationBundleURL: Bundle.main.bundleURL
        )
    }

    static func make(
        applicationSupport: URL, environment: [String: String], developmentBuild: Bool,
        bundleIdentifier: String? = nil, applicationBundleURL: URL? = nil
    ) throws -> SageRuntimePaths {
        let developmentBundle = bundleIdentifier == "com.ivanpadeliya.sage.development"
            || bundleIdentifier?.hasPrefix("com.ivanpadeliya.sage.development.") == true
        if !developmentBuild,
           environment["SAGE_DEVELOPMENT_DATA_DIRECTORY"] != nil
                || developmentBundle {
            throw SageRuntimePathError.developmentBuildRequired
        }
        let isolated = developmentBuild
            && (environment["SAGE_DEVELOPMENT_DATA_DIRECTORY"] != nil
                || developmentBundle)
        let directory: URL
        if developmentBuild, let override = environment["SAGE_DEVELOPMENT_DATA_DIRECTORY"] {
            guard override.hasPrefix("/"),
                  !override.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) }),
                  !override.split(separator: "/").contains(where: { $0 == "." || $0 == ".." })
            else { throw SageRuntimePathError.invalidDirectory }
            directory = URL(fileURLWithPath: override, isDirectory: true)
        } else {
            if isolated, let applicationBundleURL {
                let canonicalPath = applicationBundleURL.resolvingSymlinksInPath().standardizedFileURL.path
                let digest = SHA256.hash(data: Data(canonicalPath.utf8))
                    .prefix(8)
                    .map { String(format: "%02x", $0) }
                    .joined()
                directory = applicationSupport
                    .appendingPathComponent("Sage Development", isDirectory: true)
                    .appendingPathComponent(digest, isDirectory: true)
            } else {
                directory = applicationSupport.appendingPathComponent(
                    isolated ? "Sage Development" : "Sage", isDirectory: true
                )
            }
        }
        let paths = SageRuntimePaths(
            dataDirectory: directory, usesDevelopmentProfile: isolated
        )
        // Darwin's sockaddr_un has 104 bytes including the terminating NUL.
        guard paths.socketPath.utf8.count < 104 else { throw SageRuntimePathError.socketPathTooLong }
        return paths
    }

    /// Development profiles cannot silently reuse an arbitrary existing folder.
    /// Validate before IPCSecretStore applies any directory permissions.
    func prepareForUse() throws {
        guard usesDevelopmentProfile else { return }
        var metadata = stat()
        if lstat(dataDirectory.path, &metadata) != 0 {
            guard errno == ENOENT else { throw posixError() }
            try FileManager.default.createDirectory(
                at: dataDirectory, withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
            guard lstat(dataDirectory.path, &metadata) == 0 else { throw posixError() }
        }
        guard metadata.st_mode & mode_t(S_IFMT) == mode_t(S_IFDIR),
              metadata.st_uid == geteuid(), metadata.st_mode & 0o077 == 0 else {
            throw SageRuntimePathError.unsafeDevelopmentDirectory
        }
        let marker = dataDirectory.appendingPathComponent(Self.markerName)
        let descriptor = Darwin.open(marker.path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)
        if descriptor >= 0 {
            defer { Darwin.close(descriptor) }
            var file = stat()
            guard fstat(descriptor, &file) == 0,
                  file.st_mode & mode_t(S_IFMT) == mode_t(S_IFREG),
                  file.st_uid == geteuid(), file.st_nlink == 1,
                  file.st_mode & 0o077 == 0, file.st_size == Self.markerBytes.count else {
                throw SageRuntimePathError.unsafeDevelopmentDirectory
            }
            let handle = FileHandle(fileDescriptor: descriptor, closeOnDealloc: false)
            guard try handle.read(upToCount: Self.markerBytes.count + 1) == Self.markerBytes else {
                throw SageRuntimePathError.unrelatedDevelopmentDirectory
            }
            return
        }
        guard errno == ENOENT else { throw SageRuntimePathError.unsafeDevelopmentDirectory }
        guard try FileManager.default.contentsOfDirectory(atPath: dataDirectory.path).isEmpty else {
            throw SageRuntimePathError.unrelatedDevelopmentDirectory
        }
        let created = Darwin.open(marker.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard created >= 0 else { throw posixError() }
        defer { Darwin.close(created) }
        guard fchmod(created, 0o600) == 0 else { throw posixError() }
        let handle = FileHandle(fileDescriptor: created, closeOnDealloc: false)
        try handle.write(contentsOf: Self.markerBytes)
        try handle.synchronize()
    }

    private func posixError() -> NSError {
        NSError(domain: NSPOSIXErrorDomain, code: Int(errno))
    }
}
