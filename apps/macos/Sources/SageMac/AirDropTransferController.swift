import AppKit
import CryptoKit
import Darwin
import Foundation
import Observation

/// Tracks even partly written snapshots so normal app termination cannot
/// strand a private copy held by a worker or an old SwiftUI view value.
private enum AirDropStagingDirectories {
    private static let lock = NSLock()
    nonisolated(unsafe) private static var directories: Set<URL> = []
    nonisolated(unsafe) private static var closing = false

    static func create() throws -> URL {
        try lock.withLock {
            guard !closing else { throw CancellationError() }
            guard directories.count < 4 else { throw AirDropPreparationError.capacity }
            let directory = FileManager.default.temporaryDirectory
                .appendingPathComponent("sage-airdrop-\(UUID().uuidString.lowercased())", isDirectory: true)
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false,
                                                    attributes: [.posixPermissions: 0o700])
            directories.insert(directory)
            return directory
        }
    }

    static func discard(_ directory: URL) {
        _ = lock.withLock { directories.remove(directory) }
        try? FileManager.default.removeItem(at: directory)
    }

    static func close() {
        let pending = lock.withLock {
            closing = true
            let pending = directories
            directories.removeAll()
            return pending
        }
        for directory in pending { try? FileManager.default.removeItem(at: directory) }
    }
}

private final class AirDropTerminationObserver: @unchecked Sendable {
    private let token: NSObjectProtocol
    init(_ operation: @escaping @Sendable () -> Void) {
        token = NotificationCenter.default.addObserver(forName: NSApplication.willTerminateNotification,
            object: nil, queue: .main) { _ in operation() }
    }
    deinit { NotificationCenter.default.removeObserver(token) }
}

/// A selected file is copied through a pinned descriptor before the release
/// button is enabled. AirDrop receives that private snapshot, not a path which
/// may have changed since the user reviewed it.
final class AirDropFileSnapshot: Sendable {
    static let maximumBytes: Int64 = 256 * 1_024 * 1_024
    let url: URL
    let byteCount: Int64
    let sha256: String
    private let directory: URL

    private init(url: URL, directory: URL, byteCount: Int64, sha256: String) {
        self.url = url
        self.directory = directory
        self.byteCount = byteCount
        self.sha256 = sha256
    }

    deinit { AirDropStagingDirectories.discard(directory) }

    static func prepare(_ source: URL) throws -> AirDropFileSnapshot {
        guard source.isFileURL, !source.path.contains("\0"),
              !source.lastPathComponent.isEmpty else { throw AirDropPreparationError.invalidFile }
        let securityScope = source.startAccessingSecurityScopedResource()
        defer { if securityScope { source.stopAccessingSecurityScopedResource() } }
        let descriptor = Darwin.open(source.path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)
        guard descriptor >= 0 else { throw AirDropPreparationError.unreadableFile }
        let input = FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
        defer { try? input.close() }
        var before = stat()
        guard fstat(descriptor, &before) == 0,
              before.st_mode & S_IFMT == S_IFREG,
              before.st_size >= 0, before.st_size <= maximumBytes else {
            throw AirDropPreparationError.invalidFile
        }
        try Task.checkCancellation()
        let directory = try AirDropStagingDirectories.create()
        var retained = false
        defer { if !retained { AirDropStagingDirectories.discard(directory) } }
        let destination = directory.appendingPathComponent(source.lastPathComponent, isDirectory: false)
        let outputDescriptor = Darwin.open(destination.path, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC, 0o600)
        guard outputDescriptor >= 0 else { throw AirDropPreparationError.snapshotFailed }
        let output = FileHandle(fileDescriptor: outputDescriptor, closeOnDealloc: true)
        defer { try? output.close() }
        var hash = SHA256()
        var count: Int64 = 0
        while true {
            try Task.checkCancellation()
            guard let bytes = try input.read(upToCount: 65_536), !bytes.isEmpty else { break }
            count += Int64(bytes.count)
            guard count <= maximumBytes, count <= before.st_size else {
                throw AirDropPreparationError.fileChanged
            }
            hash.update(data: bytes)
            try output.write(contentsOf: bytes)
        }
        var after = stat()
        guard fstat(descriptor, &after) == 0, count == before.st_size,
              before.st_dev == after.st_dev, before.st_ino == after.st_ino,
              before.st_size == after.st_size,
              before.st_mtimespec.tv_sec == after.st_mtimespec.tv_sec,
              before.st_mtimespec.tv_nsec == after.st_mtimespec.tv_nsec,
              before.st_ctimespec.tv_sec == after.st_ctimespec.tv_sec,
              before.st_ctimespec.tv_nsec == after.st_ctimespec.tv_nsec,
              fchmod(outputDescriptor, 0o400) == 0 else {
            throw AirDropPreparationError.fileChanged
        }
        try Task.checkCancellation()
        let digest = hash.finalize().map { String(format: "%02x", $0) }.joined()
        retained = true
        return AirDropFileSnapshot(url: destination, directory: directory, byteCount: count, sha256: digest)
    }
}

enum AirDropPreparationError: LocalizedError {
    case invalidFile, unreadableFile, fileChanged, snapshotFailed, invalidLink, capacity

    var errorDescription: String? {
        switch self {
        case .invalidFile: "Choose a regular file of up to 256 MiB. Folders and symbolic links cannot be sent."
        case .unreadableFile: "Sage could not open that file. Choose a readable local file."
        case .fileChanged: "The file changed while Sage prepared it. Choose it again to review a fresh copy."
        case .snapshotFailed: "Sage could not prepare a private copy of the file."
        case .invalidLink: "Enter a complete HTTPS link without a username or password."
        case .capacity: "Finish or close pending shares before preparing another file."
        }
    }
}

enum AirDropPreparedItem: Sendable {
    case file(AirDropFileSnapshot)
    case link(URL)

    var url: URL {
        switch self { case .file(let file): file.url; case .link(let url): url }
    }
    var title: String {
        switch self { case .file(let file): file.url.lastPathComponent; case .link(let url): url.absoluteString }
    }
    var fingerprint: String? {
        if case .file(let file) = self { return file.sha256 }
        return nil
    }
    var byteCount: Int64? {
        if case .file(let file) = self { return file.byteCount }
        return nil
    }

    static func link(_ text: String) throws -> AirDropPreparedItem {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard text.utf8.count <= 8_192, !text.isEmpty,
              !text.contains(where: { $0.isWhitespace || $0.isNewline || $0.asciiValue.map({ $0 < 32 || $0 == 127 }) == true }),
              let components = URLComponents(string: text), components.scheme?.lowercased() == "https",
              let host = components.host, !host.isEmpty,
              components.user == nil, components.password == nil,
              let url = components.url else { throw AirDropPreparationError.invalidLink }
        return .link(url)
    }
}

/// Manual and task sharing use the same system picker and delegate. The
/// callback establishes an OS report for the exact item and operation.
@MainActor
@Observable
final class AirDropTransferController: NSObject, NSSharingServiceDelegate {
    enum Phase { case idle, preparing, ready, sharing, completed, cancelled, failed, uncertain }
    struct Receipt: Sendable {
        let operationID: UUID
        let itemTitle: String
        let fileSHA256: String?
        let fileBytes: Int64?
        let reportedAt: Date
        let stopRequested: Bool
    }

    private(set) var phase: Phase = .idle
    private(set) var preparedItem: AirDropPreparedItem?
    private(set) var status = "Choose a file or prepare a link, then select your iPhone in AirDrop."
    private(set) var receipt: Receipt?
    private(set) var stopRequested = false
    private(set) var unsettledTransfers = 0
    private(set) var previousTransferStatus = ""
    private struct RetiredTransfer {
        let service: NSSharingService
        let item: AirDropPreparedItem
    }
    @ObservationIgnored private var retiredTransfers: [RetiredTransfer] = []
    @ObservationIgnored private var preparation: Task<AirDropFileSnapshot, Error>?
    @ObservationIgnored private var generation = UUID()
    @ObservationIgnored private var service: NSSharingService?
    @ObservationIgnored private var operationID: UUID?
    @ObservationIgnored private var activeTask: UUID?
    @ObservationIgnored private var taskGrants: [UUID: Int64] = [:]
    @ObservationIgnored private var taskReports: [UUID: AirDropTaskReport] = [:]
    @ObservationIgnored private weak var sourceWindow: NSWindow?
    @ObservationIgnored private let makeService: @MainActor () -> NSSharingService?
    @ObservationIgnored private var terminationObserver: AirDropTerminationObserver?

    init(makeService: @escaping @MainActor () -> NSSharingService? = { NSSharingService(named: .sendViaAirDrop) }) {
        self.makeService = makeService
        super.init()
        terminationObserver = AirDropTerminationObserver { [weak self] in
            // AppKit posts termination on the main thread; the observer is
            // also bound to the main queue. No asynchronous cleanup is left
            // pending after this notification returns.
            MainActor.assumeIsolated { self?.terminate() }
        }
    }

    var isBusy: Bool { activeTask != nil || phase == .preparing || phase == .sharing }
    var canSend: Bool { !isBusy && preparedItem != nil && unsettledTransfers < 2 }

    func prepareFile(_ url: URL) {
        guard !isBusy else { return }
        reset()
        phase = .preparing
        status = "Preparing a private copy…"
        let currentGeneration = generation
        let worker = Task.detached(priority: .userInitiated) { try AirDropFileSnapshot.prepare(url) }
        preparation = worker
        Task { [weak self] in
            do {
                let file = try await worker.value
                guard let self, generation == currentGeneration else { return }
                preparation = nil
                preparedItem = .file(file)
                phase = .ready
                status = "Review this file, then choose the receiving device."
            } catch {
                guard let self, generation == currentGeneration else { return }
                preparation = nil
                phase = error is CancellationError ? .cancelled : .failed
                status = error is CancellationError ? "Preparation stopped. Nothing was sent." : error.localizedDescription
            }
        }
    }

    func prepareLink(_ text: String) {
        guard !isBusy else { return }
        reset()
        do {
            preparedItem = try .link(text)
            phase = .ready
            status = "Review this link, then choose the receiving device."
        } catch { phase = .failed; status = error.localizedDescription }
    }

    func reset() {
        guard !isBusy else { return }
        generation = UUID()
        preparedItem = nil
        receipt = nil
        stopRequested = false
        phase = .idle
        status = "Choose a file or prepare a link, then select your iPhone in AirDrop."
    }

    func send() {
        guard canSend, let item = preparedItem else { return }
        do {
            try beginShare(item, operation: UUID(), recipientHint: nil) {}
        } catch {
            phase = .failed
            status = error.localizedDescription
        }
    }

    func performTask(_ task: AirDropTaskRequest, beforeDispatch: () throws -> Void) async throws -> AirDropTaskReport {
        let now = AirDropTaskRequest.now()
        taskGrants = taskGrants.filter { $0.value > now }
        pruneReports(now: now)
        guard !isBusy, phase != .ready, unsettledTransfers < 2,
              taskGrants.count < 64, taskReports.count < 32 else { throw AirDropTaskError.busy }
        guard taskGrants[task.grantID] == nil, taskReports[task.actionID] == nil,
              task.grantExpiry > now, task.deadline > now else { throw AirDropTaskError.changed }
        try Task.checkCancellation()
        reset()
        taskGrants[task.grantID] = task.grantExpiry
        activeTask = task.actionID
        phase = .preparing
        status = "Preparing the reviewed item for AirDrop…"
        let ticket = generation
        defer {
            activeTask = nil
            if phase == .preparing { requestStop() }
            if phase == .sharing { requestStop() }
        }

        let item: AirDropPreparedItem
        switch task.source {
        case .file(let source):
            let worker = Task.detached(priority: .userInitiated) { try AirDropFileSnapshot.prepare(source) }
            preparation = worker
            let file = try await withTaskCancellationHandler { try await worker.value } onCancel: { worker.cancel() }
            guard file.byteCount == task.review.bytes, file.sha256 == task.review.sha256 else { throw AirDropTaskError.changed }
            item = .file(file)
        case .link(let source):
            item = try .link(source)
            guard item.url.absoluteString == source else { throw AirDropTaskError.changed }
        }
        try Task.checkCancellation()
        guard phase == .preparing, generation == ticket, activeTask == task.actionID,
              AirDropTaskRequest.now() < min(task.deadline, task.grantExpiry) else { throw AirDropTaskError.changed }
        preparation = nil
        try beginShare(item, operation: task.actionID, recipientHint: task.review.recipient.saved?.hint, beforeDispatch: beforeDispatch)
        while phase == .sharing {
            try Task.checkCancellation()
            guard !stopRequested, AirDropTaskRequest.now() < task.deadline else { throw AirDropTaskError.uncertain }
            try await Task.sleep(for: .milliseconds(100))
        }
        try Task.checkCancellation()
        guard phase == .completed, let receipt, receipt.operationID == task.actionID, !receipt.stopRequested else {
            throw AirDropTaskError.uncertain
        }
        let report = AirDropTaskReport(nativeSession: task.review.recipient.nativeSession,
            actionID: task.actionID, reviewDigest: task.reviewDigest,
            bytes: task.review.bytes, sha256: task.review.sha256,
            reportedAtUnixMs: Int64(receipt.reportedAt.timeIntervalSince1970 * 1000))
        taskReports[task.actionID] = report
        return report
    }

    func observeTask(_ actionID: UUID, reviewDigest: String, session: String) throws -> AirDropTaskReport {
        pruneReports(now: AirDropTaskRequest.now())
        guard let report = taskReports[actionID], report.reviewDigest == reviewDigest,
              report.nativeSession == session else { throw AirDropTaskError.uncertain }
        return report
    }

    private func pruneReports(now: Int64) {
        taskReports = taskReports.filter { $0.value.reportedAtUnixMs >= now - 30_000 }
    }

    private func beginShare(_ item: AirDropPreparedItem, operation: UUID, recipientHint: String?,
                            beforeDispatch: () throws -> Void) throws {
        guard let service = makeService(),
              !retiredTransfers.contains(where: { $0.service === service }),
              service.canPerform(withItems: [item.url]) else {
            throw AirDropTaskError.unavailable
        }
        try beforeDispatch()
        self.service = service
        preparedItem = item
        operationID = operation
        receipt = nil
        stopRequested = false
        sourceWindow = NSApp?.keyWindow
        phase = .sharing
        status = recipientHint.map { "Choose ‘\($0)’ in AirDrop." } ?? "Choose the receiving device in AirDrop."
        service.delegate = self
        service.perform(withItems: [item.url])
    }

    func requestStop() {
        if phase == .preparing {
            preparation?.cancel()
            preparation = nil
            generation = UUID()
            preparedItem = nil
            phase = .cancelled
            status = "Preparation stopped. Nothing was sent."
        } else if phase == .sharing {
            stopRequested = true
            // NSSharingService exposes no cancellation operation. Retain the
            // snapshot and callback correlation until the OS settles the share.
            status = "Close the AirDrop window to cancel. A transfer already started may still finish."
        } else if phase == .ready {
            reset()
            phase = .cancelled
            status = "Sharing stopped. Nothing was sent."
        }
    }

    /// AirDrop sometimes closes its chooser without a delegate result. Only
    /// the user can confirm that window is closed. This is an uncertain result,
    /// never cancellation proof or permission to retry the same send silently.
    func confirmAirDropWindowClosed() {
        guard phase == .sharing, stopRequested,
              let service, let item = preparedItem, retiredTransfers.count < 2 else { return }
        retiredTransfers.append(RetiredTransfer(service: service, item: item))
        unsettledTransfers = retiredTransfers.count
        self.service = nil
        preparedItem = nil
        operationID = nil
        sourceWindow = nil
        receipt = nil
        phase = .uncertain
        status = "macOS did not report the result. Check your receiving device before sending this item again."
        // The private file copy stays alive until a late callback or app exit.
    }

    func sharingService(_ sharingService: NSSharingService, didShareItems items: [Any]) {
        if settleRetired(sharingService, items: items, completed: true) { return }
        guard sharingService === service, phase == .sharing,
              let item = preparedItem, let operationID else { return }
        guard items.count == 1, let url = items.first as? URL, url == item.url else {
            settle(.uncertain, "AirDrop returned an unexpected receipt. Delivery could not be confirmed.")
            return
        }
        receipt = Receipt(operationID: operationID, itemTitle: item.title,
                          fileSHA256: item.fingerprint, fileBytes: item.byteCount,
                          reportedAt: Date(), stopRequested: stopRequested)
        settle(.completed, stopRequested
               ? "AirDrop reported completion after Stop. Check the receiving device."
               : "AirDrop reported completion. Check the receiving device to confirm receipt.")
    }

    func sharingService(_ sharingService: NSSharingService, didFailToShareItems items: [Any], error: any Error) {
        if settleRetired(sharingService, items: items, completed: false) { return }
        guard sharingService === service, phase == .sharing else { return }
        let error = error as NSError
        let cancelled = error.domain == NSCocoaErrorDomain && error.code == NSUserCancelledError
        settle(cancelled ? .cancelled : .failed, cancelled
               ? "AirDrop was cancelled. No completed transfer was reported."
               : "AirDrop failed. No completed transfer was reported.")
    }

    func sharingService(_ sharingService: NSSharingService, sourceWindowForShareItems items: [Any], sharingContentScope: UnsafeMutablePointer<NSSharingService.SharingContentScope>) -> NSWindow? {
        sharingContentScope.pointee = .item
        return sharingService === service ? sourceWindow : nil
    }

    private func settle(_ phase: Phase, _ status: String) {
        self.phase = phase
        self.status = status
        service?.delegate = nil
        service = nil
        operationID = nil
        sourceWindow = nil
    }

    private func settleRetired(_ service: NSSharingService, items: [Any], completed: Bool) -> Bool {
        guard let index = retiredTransfers.firstIndex(where: { $0.service === service }) else { return false }
        let transfer = retiredTransfers.remove(at: index)
        let matches = items.count == 1 && (items.first as? URL) == transfer.item.url
        previousTransferStatus = completed && matches
            ? "AirDrop later reported completion of a previous share. Check the receiving device."
            : "A previous AirDrop session ended without a confirmed delivery."
        service.delegate = nil
        unsettledTransfers = retiredTransfers.count
        return true
    }

    private func terminate() {
        preparation?.cancel()
        generation = UUID()
        preparation = nil
        service?.delegate = nil
        for transfer in retiredTransfers { transfer.service.delegate = nil }
        service = nil
        preparedItem = nil
        retiredTransfers.removeAll()
        AirDropStagingDirectories.close()
    }
}
