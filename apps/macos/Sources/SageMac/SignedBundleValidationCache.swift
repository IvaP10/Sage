import Darwin
import Foundation

/// Reuse a successful full signature validation only while every local APFS
/// bundle entry retains its kernel file identity and change timestamps. This
/// cache is volatile, bounded, and never supplies process identity or authority.
/// Unsupported filesystems, external links, bounds and read errors use the
/// ordinary full validator. A changed stamp always invokes that validator.
final class SignedBundleValidationCache<Value: Sendable>: @unchecked Sendable {
    enum Failure: LocalizedError {
        case changedDuringValidation
        var errorDescription: String? {
            "The application changed while Sage was checking it. Try again after the update finishes."
        }
    }
    private struct FileVersion: Equatable {
        let path: String
        let device: dev_t
        let inode: ino_t
        let mode: mode_t
        let owner: uid_t
        let group: gid_t
        let links: nlink_t
        let size: off_t
        let flags: UInt32
        let generation: UInt32
        let modifiedSeconds: Int
        let modifiedNanoseconds: Int
        let changedSeconds: Int
        let changedNanoseconds: Int
        let bornSeconds: Int
        let bornNanoseconds: Int
    }
    private struct Entry {
        let value: Value
        let stamp: [FileVersion]
        let checked: ContinuousClock.Instant
    }
    private let lock = NSLock()
    // Full system validation can take seconds. Keep one bounded miss lane while
    // letting metadata-verified ready values bypass that work.
    private let validationLock = NSLock()
    private var entries: [String: Entry] = [:]
    private let maximumAge: Duration
    private let maximumEntries: Int
    private let maximumFiles: Int

    init(maximumAge: Duration = .seconds(60), maximumEntries: Int = 4, maximumFiles: Int = 16_384) {
        self.maximumAge = maximumAge
        self.maximumEntries = max(1, min(maximumEntries, 4))
        self.maximumFiles = max(1, min(maximumFiles, 16_384))
    }

    func validated(_ url: URL, load: () throws -> Value) throws -> Value {
        if let value = cachedValue(url) { return value }
        return try validationLock.withLock {
            // Another caller may have completed this exact validation while we
            // waited. A fresh metadata check is required after that wait.
            if let value = cachedValue(url) { return value }
            let stamp = lock.withLock { snapshot(url) }
            let value = try load()
            if let stamp {
                try lock.withLock {
                    // A successful signature call cannot establish a stable
                    // target if the bundle changed before identity readback.
                    guard snapshot(url) == stamp else { throw Failure.changedDuringValidation }
                    if entries.count >= maximumEntries,
                       let oldest = entries.min(by: { $0.value.checked < $1.value.checked })?.key {
                        entries.removeValue(forKey: oldest)
                    }
                    entries[url.path] = Entry(value: value, stamp: stamp, checked: .now)
                }
            }
            return value
        }
    }

    /// Never performs full validation or waits for a full validator. Metadata
    /// inspection remains serialized and bounded independently of that lane.
    func cachedValue(_ url: URL) -> Value? {
        lock.withLock {
            let now = ContinuousClock.now
            entries = entries.filter { $0.value.checked.duration(to: now) < maximumAge }
            guard let entry = entries[url.path] else { return nil }
            guard let stamp = snapshot(url), stamp == entry.stamp else {
                entries.removeValue(forKey: url.path)
                return nil
            }
            return entry.value
        }
    }

    private func snapshot(_ root: URL) -> [FileVersion]? {
        var volume = statfs()
        let descriptor = root.path.withCString { Darwin.open($0, O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW) }
        guard descriptor >= 0 else { return nil }
        defer { Darwin.close(descriptor) }
        guard Darwin.fstatfs(descriptor, &volume) == 0 else { return nil }
        var rootMetadata = stat()
        guard Darwin.fstat(descriptor, &rootMetadata) == 0 else { return nil }
        let filesystem = withUnsafeBytes(of: volume.f_fstypename) { String(decoding: $0.prefix(while: { $0 != 0 }), as: UTF8.self) }
        guard filesystem == "apfs" else { return nil }
        let deadline = ContinuousClock.now.advanced(by: .milliseconds(200))
        var failed = false
        guard let iterator = FileManager.default.enumerator(at: root, includingPropertiesForKeys: [], options: [], errorHandler: { _, _ in failed = true; return false }) else { return nil }
        var urls = [root]
        while let item = iterator.nextObject() as? URL {
            guard ContinuousClock.now < deadline, urls.count < maximumFiles else { return nil }
            urls.append(item)
        }
        guard !failed else { return nil }
        var result: [FileVersion] = []
        result.reserveCapacity(urls.count)
        for url in urls {
            guard ContinuousClock.now < deadline else { return nil }
            var metadata = stat()
            guard url.path.withCString({ Darwin.lstat($0, &metadata) }) == 0,
                  metadata.st_dev == rootMetadata.st_dev else { return nil }
            if metadata.st_mode & mode_t(S_IFMT) == mode_t(S_IFLNK) {
                let destination = url.resolvingSymlinksInPath().standardizedFileURL.path
                guard destination.hasPrefix(root.path + "/") else { return nil }
            } else if metadata.st_mode & mode_t(S_IFMT) != mode_t(S_IFREG)
                        && metadata.st_mode & mode_t(S_IFMT) != mode_t(S_IFDIR) { return nil }
            result.append(FileVersion(path: url.path, device: metadata.st_dev, inode: metadata.st_ino,
                mode: metadata.st_mode, owner: metadata.st_uid, group: metadata.st_gid, links: metadata.st_nlink,
                size: metadata.st_size, flags: metadata.st_flags, generation: metadata.st_gen,
                modifiedSeconds: metadata.st_mtimespec.tv_sec, modifiedNanoseconds: metadata.st_mtimespec.tv_nsec,
                changedSeconds: metadata.st_ctimespec.tv_sec, changedNanoseconds: metadata.st_ctimespec.tv_nsec,
                bornSeconds: metadata.st_birthtimespec.tv_sec, bornNanoseconds: metadata.st_birthtimespec.tv_nsec))
        }
        return result.sorted { $0.path < $1.path }
    }
}
