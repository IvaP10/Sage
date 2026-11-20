import Darwin
import Foundation

enum PrivateStorage {
    static func open() throws -> NativeBridge {
        let files = FileManager.default
        var root = try files.url(
            for: .applicationSupportDirectory,
            in: .userDomainMask, appropriateFor: nil, create: true
        ).appendingPathComponent("Sage Companion", isDirectory: true)

        var attributes: [FileAttributeKey: Any] = [.posixPermissions: 0o700]
        #if os(iOS) && !targetEnvironment(simulator)
        attributes[.protectionKey] = FileProtectionType.complete
        #endif
        try files.createDirectory(at: root, withIntermediateDirectories: true, attributes: attributes)
        let existing = try files.attributesOfItem(atPath: root.path)
        guard existing[.type] as? FileAttributeType == .typeDirectory,
              let permissions = existing[.posixPermissions] as? NSNumber,
              permissions.intValue & 0o077 == 0 else { throw MobileError.storage }
        var resources = URLResourceValues()
        resources.isExcludedFromBackup = true
        try root.setResourceValues(resources)

        // Rust creates inbox files directly. Confirm the app's entitlement
        // applies to POSIX-created files before giving the bridge any data.
        #if os(iOS) && !targetEnvironment(simulator)
        let canary = root.appendingPathComponent(UUID().uuidString)
        let fd = Darwin.open(canary.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard fd >= 0 else { throw MobileError.protection }
        Darwin.close(fd)
        defer { try? files.removeItem(at: canary) }
        try requireCompleteProtection(canary, files: files)
        let seedURL = root.appendingPathComponent("identity-seed")
        if files.fileExists(atPath: seedURL.path) {
            try requireCompleteProtection(seedURL, files: files)
        }
        #endif
        return try NativeBridge(directory: root)
    }

    #if os(iOS) && !targetEnvironment(simulator)
    private static func requireCompleteProtection(_ url: URL, files: FileManager) throws {
        let value = try files.attributesOfItem(atPath: url.path)[.protectionKey]
        guard value as? FileProtectionType == .complete ||
                value as? String == FileProtectionType.complete.rawValue else { throw MobileError.protection }
    }
    #endif
}
