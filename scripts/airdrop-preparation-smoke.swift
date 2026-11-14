// Compile with the production AirDropTransferController.swift. No real sharing
// service is invoked: these assertions cover preparation and receipt guards.
import AppKit
import Darwin
import Foundation

@main
struct AirDropPreparationSmoke {
    @MainActor
    static func main() async throws {
        _ = NSApplication.shared
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("sage-airdrop-check-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: root) }
        let source = root.appendingPathComponent("snapshot.txt")
        try Data("abc".utf8).write(to: source)
        var prepared: AirDropFileSnapshot? = try AirDropFileSnapshot.prepare(source)
        let snapshotURL = prepared!.url
        precondition(prepared!.byteCount == 3)
        precondition(prepared!.sha256 == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        try Data("changed source".utf8).write(to: source)
        let snapshotBytes = try Data(contentsOf: snapshotURL)
        precondition(snapshotBytes == Data("abc".utf8))
        let mode = try FileManager.default.attributesOfItem(atPath: snapshotURL.path)[.posixPermissions] as! NSNumber
        precondition(mode.intValue & 0o777 == 0o400)
        prepared = nil
        precondition(!FileManager.default.fileExists(atPath: snapshotURL.path))

        let alias = root.appendingPathComponent("symbolic-link")
        try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: source)
        expectRejected { _ = try AirDropFileSnapshot.prepare(alias) }
        expectRejected { _ = try AirDropFileSnapshot.prepare(root) }
        let pipe = root.appendingPathComponent("pipe")
        precondition(mkfifo(pipe.path, 0o600) == 0)
        expectRejected { _ = try AirDropFileSnapshot.prepare(pipe) }
        let oversized = root.appendingPathComponent("oversized")
        let fd = Darwin.open(oversized.path, O_WRONLY | O_CREAT | O_EXCL, 0o600)
        precondition(fd >= 0)
        precondition(ftruncate(fd, AirDropFileSnapshot.maximumBytes + 1) == 0)
        Darwin.close(fd)
        expectRejected { _ = try AirDropFileSnapshot.prepare(oversized) }

        let link = try AirDropPreparedItem.link(" https://example.com/check?q=1#here ")
        precondition(link.url.absoluteString == "https://example.com/check?q=1#here")
        for input in ["file:///tmp/private", "javascript:alert(1)", "https://user:secret@example.com", "https:///", "https://example.com/a\nb", "https://example.com/a b"] {
            expectRejected { _ = try AirDropPreparedItem.link(input) }
        }

        var performed = 0
        let fixture = NSSharingService(title: "Test fixture", image: NSImage(size: NSSize(width: 1, height: 1)), alternateImage: nil) { performed += 1 }
        let controller = AirDropTransferController(makeService: { fixture })
        controller.prepareLink("https://example.com/")
        precondition(controller.canSend && controller.receipt == nil)
        controller.requestStop()
        precondition(!controller.canSend && controller.phase == .cancelled && performed == 0)
        controller.prepareLink("https://example.com/")
        controller.send()
        precondition(controller.phase == .sharing && controller.receipt == nil && !controller.canSend)
        controller.requestStop()
        controller.send()
        precondition(controller.isBusy && controller.stopRequested && performed == 1)
        let foreign = NSSharingService(title: "Foreign fixture", image: NSImage(size: NSSize(width: 1, height: 1)), alternateImage: nil) {}
        controller.sharingService(foreign, didShareItems: [link.url])
        precondition(controller.phase == .sharing && controller.receipt == nil)
        controller.sharingService(fixture, didShareItems: [URL(string: "https://example.com/wrong")!])
        precondition(controller.phase == .uncertain && controller.receipt == nil)
        controller.prepareLink("https://example.com/")
        controller.send()
        controller.requestStop()
        controller.sharingService(fixture, didShareItems: [URL(string: "https://example.com/")!])
        precondition(controller.phase == .completed && controller.receipt?.stopRequested == true)
        let receipt = controller.receipt!.operationID
        controller.sharingService(fixture, didShareItems: [URL(string: "https://example.com/")!])
        precondition(controller.receipt!.operationID == receipt)
        controller.prepareLink("https://example.com/")
        controller.send()
        controller.sharingService(fixture, didFailToShareItems: [], error: NSError(domain: NSCocoaErrorDomain, code: NSUserCancelledError))
        precondition(controller.phase == .cancelled && controller.receipt == nil)
        controller.prepareLink("https://example.com/retired")
        controller.send()
        controller.requestStop()
        controller.confirmAirDropWindowClosed()
        precondition(controller.phase == .uncertain && controller.preparedItem == nil && controller.receipt == nil)
        precondition(controller.unsettledTransfers == 1 && !controller.isBusy && !controller.canSend)
        controller.prepareLink("https://example.com/new")
        precondition(controller.phase == .ready && controller.canSend)
        controller.sharingService(fixture, didShareItems: [URL(string: "https://example.com/retired")!])
        precondition(controller.phase == .ready && controller.receipt == nil && controller.unsettledTransfers == 0)
        precondition(controller.previousTransferStatus.contains("later reported completion"))
        controller.prepareFile(source)
        for _ in 0..<200 {
            if controller.phase != .preparing { break }
            try await Task.sleep(for: .milliseconds(10))
        }
        precondition(controller.phase == .ready)
        let retainedCopy = controller.preparedItem!.url
        controller.send()
        controller.requestStop()
        controller.confirmAirDropWindowClosed()
        controller.reset()
        precondition(FileManager.default.fileExists(atPath: retainedCopy.path))
        controller.sharingService(fixture, didFailToShareItems: [retainedCopy], error: NSError(domain: NSCocoaErrorDomain, code: NSUserCancelledError))
        precondition(!FileManager.default.fileExists(atPath: retainedCopy.path))
        precondition(controller.unsettledTransfers == 0 && controller.receipt == nil)
        let unavailable = AirDropTransferController(makeService: { nil })
        unavailable.prepareLink("https://example.com/")
        unavailable.send()
        precondition(unavailable.phase == .failed && unavailable.receipt == nil)
        // Keep a separate strong reference, as a rendered view or worker may.
        // Termination must clean its bytes before object deinitialization.
        let heldCopy = try AirDropFileSnapshot.prepare(source)
        let otherCopies = try (0..<3).map { _ in try AirDropFileSnapshot.prepare(source) }
        expectRejected { _ = try AirDropFileSnapshot.prepare(source) }
        NotificationCenter.default.post(name: NSApplication.willTerminateNotification, object: nil)
        precondition(!FileManager.default.fileExists(atPath: heldCopy.url.path))
        precondition(otherCopies.allSatisfy { !FileManager.default.fileExists(atPath: $0.url.path) })
        expectRejected { _ = try AirDropFileSnapshot.prepare(source) }
        print("AirDrop preparation and receipt guards passed; no real transfer was performed.")
    }

    static func expectRejected(_ operation: () throws -> Void) {
        do { try operation(); preconditionFailure("Unexpectedly accepted invalid sharing input") }
        catch {}
    }
}
