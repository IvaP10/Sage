import CryptoKit
import Darwin
import Foundation

enum AirDropTaskError: LocalizedError {
    case changed, busy, unavailable, uncertain

    var errorDescription: String? {
        switch self {
        case .changed: "The AirDrop review, source or native connection changed. Review a fresh share."
        case .busy: "Finish the pending AirDrop share before starting another."
        case .unavailable: "AirDrop is unavailable for this item on this Mac."
        case .uncertain: "AirDrop did not confirm completion. Close the picker if it is open and check the receiving device."
        }
    }
}

struct AirDropTaskReport: Encodable {
    let nativeSession: String
    let actionID: UUID
    let reviewDigest: String
    let bytes: Int64
    let sha256: String
    let reportedAtUnixMs: Int64

    enum CodingKeys: String, CodingKey {
        case actionID = "action_id", reviewDigest = "review_digest", bytes, sha256
        case reportedAtUnixMs = "reported_at_unix_ms"
    }

    func encode() throws -> String {
        String(decoding: try JSONEncoder().encode(self), as: UTF8.self)
    }
}

struct AirDropTaskRequest {
    enum Source {
        case file(URL)
        case link(String)
    }

    struct Review: Decodable {
        struct Recipient: Decodable {
            struct Saved: Decodable {
                let id: UUID
                let revision: UInt64
                let name: String
                let hint: String
            }
            let nativeSession: String
            let saved: Saved?
            enum CodingKeys: String, CodingKey { case nativeSession = "native_session", saved }
        }
        let recipient: Recipient
        let fileName: String?
        let bytes: Int64
        let sha256: String
        enum CodingKeys: String, CodingKey { case recipient, fileName = "file_name", bytes, sha256 }
    }

    let actionID: UUID
    let grantID: UUID
    let grantExpiry: Int64
    let deadline: Int64
    let reviewDigest: String
    let review: Review
    let source: Source

    static func decode(_ request: Sage_Ipc_V2_AdapterRequest, payload: [String: Any],
                       session: String, now: Int64, profile: URL) throws -> Self {
        let grant = request.grant
        guard request.operation == "execute", request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget,
              UUID(uuidString: session) != nil, request.expiresAtUnixMs > now,
              grant.workerSession == session, grant.domain == "native", grant.policyVersion == 2,
              UUID(uuidString: grant.runID) != nil, let actionID = UUID(uuidString: grant.actionID),
              let grantID = UUID(uuidString: grant.grantID), grant.expiresAtUnixMs > now,
              validDigest(grant.actionDigest), grant.operations.count == 2, Set(grant.operations) == ["read", "network"],
              case .airDropReviewDigest(let digest)? = grant.resource, validDigest(digest),
              Set(payload.keys) == ["action", "review_json", "source"],
              payload["action"] as? [String: String] == ["type": "share_with_device"],
              let reviewJSON = payload["review_json"] as? String, reviewJSON.utf8.count <= 4096,
              sha256(Data(reviewJSON.utf8)) == digest,
              let input = payload["source"] as? [String: String] else { throw AirDropTaskError.changed }
        let review = try JSONDecoder().decode(Review.self, from: Data(reviewJSON.utf8))
        guard review.recipient.nativeSession == session, review.bytes >= 0,
              review.bytes <= AirDropFileSnapshot.maximumBytes, validDigest(review.sha256) else { throw AirDropTaskError.changed }
        if let saved = review.recipient.saved {
            guard saved.revision > 0, validLabel(saved.name), validLabel(saved.hint) else { throw AirDropTaskError.changed }
        }
        let source: Source
        if let fileName = review.fileName, Set(input.keys) == ["kind", "path"], input["kind"] == "file", let path = input["path"] {
            source = .file(try stagedFile(path, fileName: fileName, profile: profile))
        } else if review.fileName == nil, Set(input.keys) == ["kind", "url"], input["kind"] == "https_link",
                  let link = input["url"], link.utf8.count == review.bytes, sha256(Data(link.utf8)) == review.sha256 {
            source = .link(link)
        } else { throw AirDropTaskError.changed }
        return Self(actionID: actionID, grantID: grantID, grantExpiry: grant.expiresAtUnixMs,
                    deadline: request.expiresAtUnixMs, reviewDigest: digest, review: review, source: source)
    }

    static func now() -> Int64 { Int64(Date().timeIntervalSince1970 * 1000) }

    static func validDigest(_ digest: String) -> Bool {
        digest.utf8.count == 64 && digest.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
    }

    private static func validLabel(_ label: String) -> Bool {
        !label.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && label.utf8.count <= 128
            && !label.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains)
    }

    private static func sha256(_ data: Data) -> String {
        SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
    }

    private static func stagedFile(_ path: String, fileName: String, profile: URL) throws -> URL {
        guard path.hasPrefix("/"), path.utf8.count <= 4096,
              !path.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains),
              !path.split(separator: "/").contains(where: { $0 == "." || $0 == ".." }) else { throw AirDropTaskError.changed }
        let file = URL(fileURLWithPath: path)
        let folder = file.deletingLastPathComponent()
        var metadata = stat()
        guard file.lastPathComponent == fileName, folder.lastPathComponent.hasPrefix("sage-airdrop-item-"),
              folder.deletingLastPathComponent().resolvingSymlinksInPath().path == profile.resolvingSymlinksInPath().path,
              lstat(folder.path, &metadata) == 0, metadata.st_mode & S_IFMT == S_IFDIR,
              metadata.st_uid == geteuid(), metadata.st_mode & 0o077 == 0 else { throw AirDropTaskError.changed }
        return file
    }
}
