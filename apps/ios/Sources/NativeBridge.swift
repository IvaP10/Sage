import Foundation
import SageMobileNative

struct CompanionCommand: Encodable {
    enum Operation: String, Encodable {
        case pair, confirm, send, receive, cancel, inbox, reconnect
        case knownPeers = "known_peers"
        case prepareFile = "prepare_file"
        case prepareLink = "prepare_link"
        case readLink = "read_link"
        case stageExport = "stage_export"
        case releaseExport = "release_export"
    }

    let operation: Operation
    var request: UUID?
    var session: UUID?
    var invitation: String?
    var review: UUID?
    var approved: Bool?
    var id: UUID?
    var name: String?
    var link: String?
    var digest: String?
    var after: UUID?
    var revision: String?
    var peer: String?
    var ipv4: String?
    var port: UInt16?
}

struct KnownMac: Decodable, Identifiable, Sendable {
    let fingerprint: String
    let serviceName: String
    var id: String { fingerprint }
}

struct CompanionOffer: Decodable, Equatable, Identifiable {
    enum Kind: String, Decodable {
        case file
        case httpsLink = "https_link"
    }

    let id: UUID
    let kind: Kind
    let name: String
    let source: String
    let bytes: Int64
    let sha256: String
    let digest: String
    let expires: UInt64

    var label: String { kind == .file ? name : "HTTPS link" }
}

struct CompanionEvent: Decodable {
    enum Kind: String, Decodable {
        case pairReview = "pair_review"
        case pairFailed = "pair_failed"
        case paired, reconnected, connection, failure, inbox, link, export
        case knownPeers = "known_peers"
    }

    enum Phase: String, Decodable {
        case ready, prepared, offered, progress, delivered, received, rejected, closing, closed
        case incomingReview = "incoming_review"
        case incomingAccepted = "incoming_accepted"
        case commandFailed = "command_failed"
    }

    let event: Kind
    let phase: Phase?
    let request: UUID?
    let review: UUID?
    let fingerprint: String?
    let localFingerprint: String?
    let code: String?
    let session: UUID?
    let peer: String?
    let detail: String?
    let id: UUID?
    let offer: CompanionOffer?
    let digest: String?
    let link: String?
    let path: String?
    let bytes: Int64?
    let total: Int64?
    let sha256: String?
    let incoming: Bool?
    let acceptsFiles: Bool?
    let acceptsLinks: Bool?
    let maximumFileBytes: Int64?
    let uncertain: [UUID]?
    let cleanupVerified: Bool?
    let after: UUID?
    let next: UUID?
    let revision: String?
    let items: [CompanionOffer]?
    let serviceType: String?
    let peers: [KnownMac]?
}

enum MobileError: LocalizedError {
    case storage, protection, connection, file

    var errorDescription: String? {
        switch self {
        case .storage: "Sage could not open its private storage."
        case .protection: "Sage needs an unlocked phone and complete file protection."
        case .connection: "The companion stopped before reporting its final state."
        case .file: "Sage could not read the selected file."
        }
    }
}

/// Rust serializes commands and event access. The owning Swift reference is
/// retained for each synchronous call, including calls from the file picker.
final class NativeBridge: @unchecked Sendable {
    private let handle: OpaquePointer
    let directory: URL

    init(directory: URL) throws {
        let path = Array(directory.path.utf8)
        guard let handle = path.withUnsafeBufferPointer({ path in
            sage_mobile_open(path.baseAddress, path.count)
        }) else { throw MobileError.storage }
        self.handle = handle
        self.directory = directory
    }

    deinit { sage_mobile_close(handle) }

    func submit(_ command: CompanionCommand, fd: Int32 = -1) -> Bool {
        guard var data = try? JSONEncoder().encode(command) else { return false }
        defer { data.resetBytes(in: data.startIndex..<data.endIndex) }
        return data.withUnsafeBytes { bytes in
            sage_mobile_submit(handle, bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count, fd)
        }
    }

    func nextEvent() throws -> CompanionEvent? {
        var data = Data(count: Int(SAGE_MOBILE_EVENT_CAPACITY))
        defer { data.resetBytes(in: data.startIndex..<data.endIndex) }
        let count = data.withUnsafeMutableBytes { bytes in
            sage_mobile_poll(handle, bytes.bindMemory(to: UInt8.self).baseAddress, bytes.count)
        }
        if count == 0 { return nil }
        guard count > 0, count <= data.count else { throw MobileError.connection }
        data.count = count
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(CompanionEvent.self, from: data)
    }

    func stop() { sage_mobile_stop(handle) }
}
