import Darwin
import Foundation

enum FileSelection {
    static func prepare(_ url: URL, native: NativeBridge, session: UUID, request: UUID) throws {
        guard url.isFileURL else { throw MobileError.file }
        let scoped = url.startAccessingSecurityScopedResource()
        defer {
            if scoped { url.stopAccessingSecurityScopedResource() }
        }
        let coordinator = NSFileCoordinator()
        var error: NSError?
        var accepted = false
        coordinator.coordinate(readingItemAt: url, options: .withoutChanges, error: &error) { readable in
            let protected = native.directory.resolvingSymlinksInPath().path
            let path = readable.resolvingSymlinksInPath().path
            guard path != protected, !path.hasPrefix(protected + "/") else { return }
            let fd = Darwin.open(readable.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
            guard fd >= 0 else { return }
            defer { Darwin.close(fd) }
            accepted = native.submit(.init(
                operation: .prepareFile, request: request, session: session,
                name: url.lastPathComponent
            ), fd: fd)
        }
        guard accepted, error == nil else { throw MobileError.file }
    }
}
