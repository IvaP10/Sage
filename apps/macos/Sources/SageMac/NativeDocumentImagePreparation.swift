import AppKit
import CryptoKit
import Darwin
import Foundation
import ImageIO
import UniformTypeIdentifiers

struct NativeDocumentImageAnchor: Codable, Equatable, Sendable {
    let bindingID: UUID
    let processID: UInt32
    let windowID: Int32
    let documentIDSHA256: String
    let documentName: String
    let documentPath: String?
    let dictionarySHA256: String
    let beforeImageCount: Int32
    let expiresAtUnixMs: Int64

    enum CodingKeys: String, CodingKey {
        case bindingID = "binding_id", processID = "process_id", windowID = "window_id"
        case documentIDSHA256 = "document_id_sha256", documentName = "document_name", documentPath = "document_path"
        case dictionarySHA256 = "dictionary_sha256", beforeImageCount = "before_image_count", expiresAtUnixMs = "expires_at_unix_ms"
    }
}

struct NativeDocumentImageReview: Decodable, Sendable {
    let target: LocalItemOpenReview.Destination
    let path: String
    let stamp: LocalItemStamp
    let anchor: NativeDocumentImageAnchor
    let nativeSession: String

    enum CodingKeys: String, CodingKey {
        case target, path, stamp, anchor, nativeSession = "native_session"
    }

    static func authorize(_ request: Sage_Ipc_V2_AdapterRequest, payload: [String: Any], now: Int64) throws -> (Self, String, String) {
        let grant = request.grant
        guard request.operation == "execute", request.hasGrant, request.hasApplicationTarget, !request.hasBrowserTarget,
              grant.policyVersion == 2, grant.domain == "native", grant.operations.count == 3,
              Set(grant.operations) == ["read", "observe", "control"],
              UUID(uuidString: grant.grantID) != nil, UUID(uuidString: grant.runID) != nil,
              UUID(uuidString: grant.actionID) != nil, LocalItemOpening.validDigest(grant.actionDigest),
              grant.expiresAtUnixMs > now, request.expiresAtUnixMs > now,
              case .documentImageReviewDigest(let approved)? = grant.resource,
              Set(payload.keys) == ["action", "review_json", "source_sha256"],
              payload["action"] as? [String: String] == ["type": NativeDocumentImagePreparation.action],
              let source = payload["source_sha256"] as? String, LocalItemOpening.validDigest(source),
              let raw = payload["review_json"] as? String, raw.utf8.count <= 48 * 1_024,
              LocalItemOpening.digest(raw) == approved else { throw DocumentImageError.changed }
        let review = try JSONDecoder().decode(Self.self, from: Data(raw.utf8))
        guard review.target.matches(request.applicationTarget),
              LocalItemOpening.validPath(review.path), review.stamp.inode > 0, !review.stamp.directory,
              review.nativeSession == grant.workerSession, UUID(uuidString: review.nativeSession) != nil,
              review.anchor.expiresAtUnixMs > now else { throw DocumentImageError.changed }
        return (review, approved, source)
    }
}

/// Retains the exact window, document and native object identifier behind a
/// short-lived review. A single dispatch is followed by a separate readback.
actor NativeDocumentImagePreparation {
    static let feature = "open_document_image_v1"
    static let action = "insert_document_image"
    static let prepareOperation = "prepare_document_image"
    static let recheckOperation = "recheck_document_image"
    static let observeOperation = "observe_document_image"

    private struct Sent {
        let reviewDigest: String
        let stage: DocumentImageStage
    }

    private struct Prepared {
        let target: Sage_Ipc_V2_ApplicationTarget
        let anchor: NativeDocumentImageAnchor
        let context: DocumentImageContext
        let dictionary: DocumentImageDictionary
        var sent: Sent?
    }

    private var entries: [UUID: Prepared] = [:]

    func prepare(target: Sage_Ipc_V2_ApplicationTarget, processID: pid_t, deadline: Date) throws -> NativeDocumentImageAnchor {
        prune()
        guard entries.count < 32, processID > 0, Date() < deadline else { throw DocumentImageError.unavailable }
        let automation = try connection(target: target, processID: processID)
        // An explicit user request naming a running editor is the first point
        // at which its OS Automation permission can be requested.
        try automation.checkPermission(allowPrompt: true)
        let context = try automation.capture(deadline: deadline)
        guard context.imageCount < 512,
              let name = ApplicationMenu.boundedTitle(context.documentName, maxBytes: 256) else { throw DocumentImageError.unavailable }
        let anchor = NativeDocumentImageAnchor(
            bindingID: UUID(), processID: UInt32(processID), windowID: context.windowID,
            documentIDSHA256: context.documentID.digest, documentName: name,
            documentPath: context.documentURL?.path, dictionarySHA256: automation.dictionary.digest,
            beforeImageCount: context.imageCount, expiresAtUnixMs: Self.now + 120_000)
        entries[anchor.bindingID] = Prepared(target: target, anchor: anchor, context: context, dictionary: automation.dictionary)
        let id = anchor.bindingID
        Task { [weak self] in
            try? await Task.sleep(for: .seconds(121))
            await self?.expire(id)
        }
        return anchor
    }

    func recheck(_ anchor: NativeDocumentImageAnchor, target: Sage_Ipc_V2_ApplicationTarget,
                 processID: pid_t, deadline: Date) throws {
        let prepared = try entry(anchor, target: target, processID: processID)
        let automation = try revalidate(prepared, processID: processID, deadline: deadline)
        guard prepared.sent == nil, try automation.capture(deadline: deadline) == prepared.context else {
            throw DocumentImageError.changed
        }
    }

    func execute(_ review: NativeDocumentImageReview, target: Sage_Ipc_V2_ApplicationTarget,
                 processID: pid_t, reviewDigest: String, sourceSHA256: String, deadline: Date,
                 markDispatch: @escaping @MainActor @Sendable () throws -> Void) async throws {
        let anchor = review.anchor
        var prepared = try entry(anchor, target: target, processID: processID)
        guard prepared.sent == nil else { throw DocumentImageError.changed }
        let stage = try DocumentImageStage(review: review, expectedSHA256: sourceSHA256)
        let automation = try revalidate(prepared, processID: processID, deadline: deadline)
        guard try automation.capture(deadline: deadline) == prepared.context else { throw DocumentImageError.changed }
        prepared.sent = Sent(reviewDigest: reviewDigest, stage: stage)
        entries[anchor.bindingID] = prepared
        try await markDispatch()
        try Task.checkCancellation()
        guard Date() < deadline, anchor.expiresAtUnixMs > Self.now else { throw DocumentImageError.changed }
        try automation.makeImage(in: prepared.context, source: stage.image, deadline: deadline)
    }

    func observe(_ anchor: NativeDocumentImageAnchor, target: Sage_Ipc_V2_ApplicationTarget,
                 processID: pid_t, reviewDigest: String, deadline: Date) throws -> (count: Int32, sha256: String) {
        let prepared = try entry(anchor, target: target, processID: processID)
        guard let sent = prepared.sent, sent.reviewDigest == reviewDigest else { throw DocumentImageError.changed }
        let automation = try revalidate(prepared, processID: processID, deadline: deadline)
        let count = try automation.verifyImage(in: prepared.context, source: sent.stage.image, deadline: deadline)
        try sent.stage.revalidate()
        entries.removeValue(forKey: anchor.bindingID)
        return (count, sent.stage.sha256)
    }

    private func entry(_ anchor: NativeDocumentImageAnchor, target: Sage_Ipc_V2_ApplicationTarget,
                       processID: pid_t) throws -> Prepared {
        guard let prepared = entries[anchor.bindingID], anchor == prepared.anchor, target == prepared.target,
              anchor.processID == UInt32(exactly: processID), anchor.expiresAtUnixMs > Self.now else {
            throw DocumentImageError.changed
        }
        return prepared
    }

    private func connection(target: Sage_Ipc_V2_ApplicationTarget, processID: pid_t) throws -> DocumentImageAutomation {
        try SignedApplicationIdentity.validateProcess(processID, target: target)
        let bundle = URL(fileURLWithPath: target.bundlePath, isDirectory: true)
        let dictionary = try DocumentImageDictionary.load(from: bundle)
        return DocumentImageAutomation(processID: processID, dictionary: dictionary)
    }

    private func revalidate(_ entry: Prepared, processID: pid_t, deadline: Date) throws -> DocumentImageAutomation {
        try Task.checkCancellation()
        guard Date() < deadline else { throw DocumentImageError.changed }
        let current = try connection(target: entry.target, processID: processID)
        guard current.dictionary == entry.dictionary else { throw DocumentImageError.changed }
        try current.checkPermission(allowPrompt: false)
        return current
    }

    private static var now: Int64 { Int64(Date().timeIntervalSince1970 * 1_000) }

    private func expire(_ id: UUID) {
        entries.removeValue(forKey: id)
    }

    private func prune() {
        let now = Self.now
        entries = entries.filter { $0.value.anchor.expiresAtUnixMs > now }
    }
}

private final class DocumentImageStage: Sendable {
    let directory: URL
    let image: URL
    let sha256: String
    private let stamp: LocalItemStamp
    private static let maximumBytes: UInt64 = 16 * 1_024 * 1_024

    init(review: NativeDocumentImageReview, expectedSHA256: String) throws {
        let original = URL(fileURLWithPath: review.path)
        let bytes = try review.stamp.readExact(review.path, maximum: Self.maximumBytes)
        let sha256 = Self.digest(bytes)
        guard sha256 == expectedSHA256, Self.isSupported(bytes, extension: original.pathExtension) else {
            throw DocumentImageError.changed
        }
        guard let scratch = LocalItemOpening.canonicalPath(FileManager.default.temporaryDirectory.path) else {
            throw DocumentImageError.unavailable
        }
        let directory = URL(fileURLWithPath: scratch, isDirectory: true)
            .appendingPathComponent("Sage-image-\(UUID().uuidString)", isDirectory: true)
        guard mkdir(directory.path, 0o700) == 0 else { throw DocumentImageError.unavailable }
        let image = directory.appendingPathComponent(original.lastPathComponent, isDirectory: false)
        do {
            try bytes.write(to: image, options: .withoutOverwriting)
            self.stamp = try LocalItemStamp.inspect(image.path)
        } catch {
            try? FileManager.default.removeItem(at: directory)
            throw error
        }
        self.directory = directory
        self.image = image
        self.sha256 = sha256
    }

    deinit { try? FileManager.default.removeItem(at: directory) }

    func revalidate() throws {
        let bytes = try stamp.readExact(image.path, maximum: Self.maximumBytes)
        guard Self.digest(bytes) == sha256 else { throw DocumentImageError.unverified }
    }

    private static func digest(_ bytes: Data) -> String {
        SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
    }

    private static func isSupported(_ bytes: Data, extension name: String) -> Bool {
        let types: [String: UTType] = ["png": .png, "jpeg": .jpeg, "jpg": .jpeg,
                                      "tiff": .tiff, "tif": .tiff, "heic": .heic]
        guard let type = types[name.lowercased()], let image = CGImageSourceCreateWithData(bytes as CFData, nil),
              CGImageSourceGetCount(image) == 1, CGImageSourceGetType(image) as String? == type.identifier,
              let properties = CGImageSourceCopyPropertiesAtIndex(image, 0, nil) as? [CFString: Any],
              let width = (properties[kCGImagePropertyPixelWidth] as? NSNumber)?.intValue,
              let height = (properties[kCGImagePropertyPixelHeight] as? NSNumber)?.intValue,
              (1...32_768).contains(width), (1...32_768).contains(height) else { return false }
        return width * height <= 80_000_000
    }
}
