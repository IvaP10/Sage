import Darwin
import Foundation

/// Remembers one request attempt, never an OS grant. Every access check still
/// consults macOS, so revocation and signature changes fail closed.
@MainActor
struct AccessibilityPermissionRequest {
    private let defaults: UserDefaults
    private let key = "permission.accessibility.requested.v1"
    private let markerURL: URL?

    init(defaults: UserDefaults = .standard, markerURL: URL? = Self.defaultMarkerURL) {
        self.defaults = defaults
        self.markerURL = markerURL
    }

    /// Share request history across Sage Development and release builds.
    /// UserDefaults domains differ, and ad hoc signatures can change between
    /// builds, so an app-scoped flag alone can cause another system prompt.
    /// This records only that Sage asked; it never stands in for the current
    /// macOS grant.
    var wasRequested: Bool {
        guard let markerURL else { return true }
        if Self.markerExistsOrCannotBeChecked(at: markerURL) { return true }
        guard defaults.bool(forKey: key) else { return false }
        // Migrate the old app-scoped marker so another Sage build sees it too.
        _ = recordAttempt()
        return true
    }

    func currentStatus(isTrusted: () -> Bool) -> Bool {
        let allowed = isTrusted()
        if allowed && !wasRequested { _ = recordAttempt() }
        return allowed
    }

    /// Call only for explicit setup or a feature the user is using now.
    func request(isTrusted: () -> Bool, prompt: () -> Bool) -> Bool {
        if currentStatus(isTrusted: isTrusted) { return true }
        guard !wasRequested else { return false }
        // Claim durable shared history before prompting. The exclusive create
        // also prevents two Sage builds from prompting at the same time.
        guard recordAttempt() else { return false }
        return prompt()
    }

    @discardableResult
    private func recordAttempt() -> Bool {
        guard let markerURL else { return false }
        do {
            let directory = markerURL.deletingLastPathComponent()
            try FileManager.default.createDirectory(
                at: directory,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
        } catch {
            return false
        }

        let descriptor = open(
            markerURL.path,
            O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW,
            mode_t(S_IRUSR | S_IWUSR)
        )
        guard descriptor >= 0 else { return false }
        let bytes = Array("requested-v1\n".utf8)
        let written = bytes.withUnsafeBytes { rawBuffer in
            Darwin.write(descriptor, rawBuffer.baseAddress, rawBuffer.count)
        }
        let syncResult = fsync(descriptor)
        _ = close(descriptor)
        guard written == bytes.count, syncResult == 0 else {
            _ = unlink(markerURL.path)
            return false
        }

        defaults.set(true, forKey: key)
        // This runs once, before a prompt can send the user away or the app can
        // be restarted. The shared file remains authoritative across builds.
        _ = defaults.synchronize()
        return true
    }

    private static func markerExistsOrCannotBeChecked(at url: URL) -> Bool {
        do {
            _ = try FileManager.default.attributesOfItem(atPath: url.path)
            return true
        } catch let error as CocoaError where error.code == .fileReadNoSuchFile {
            return false
        } catch {
            // If history cannot be read, fail closed and avoid another prompt.
            return true
        }
    }

    private static var defaultMarkerURL: URL? {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)
            .first?
            .appending(path: "Sage/permission-history/accessibility-requested-v1")
    }
}
