import CryptoKit
import Foundation

struct ConversationViewAnchor: Codable, Equatable, Sendable {
    let bindingId: String
    let conversationId: String
    let metadataDigest: String
    let viewRevision: String
    let expiresAtUnixMs: Int64
}

struct NavigationConversation: Codable, Equatable, Sendable {
    let id: String
    let title: String
    let pinned: Bool
    let archived: Bool
}

struct ConversationViewData: Decodable, Equatable, Sendable {
    let conversation: NavigationConversation
    let messages: [ConversationMessage]

    static func decode(_ json: String, conversationId: String) throws -> Self {
        guard json.utf8.count <= 512 * 1024,
              let raw = try JSONSerialization.jsonObject(with: Data(json.utf8)) as? [String: Any],
              Set(raw.keys) == ["conversation", "messages"],
              let metadata = raw["conversation"] as? [String: Any],
              Set(metadata.keys) == ["id", "title", "pinned", "archived"],
              let messages = raw["messages"] as? [[String: Any]], messages.count <= 100,
              messages.allSatisfy({ Set($0.keys) == ["id", "conversation_id", "task_id", "role", "content"] }) else {
            throw ConversationNavigationError.changed
        }
        let value = try ConversationNavigationState.decode(Self.self, json)
        guard value.conversation.id == conversationId,
              Set(value.messages.map(\.id)).count == value.messages.count,
              value.messages.allSatisfy({ $0.conversationId == conversationId && ConversationNavigationState.validID($0.id) }) else {
            throw ConversationNavigationError.changed
        }
        return value
    }
}

struct ConversationViewReadback: Codable, Equatable, Sendable {
    let bindingId: String
    let conversationId: String
    let metadataDigest: String
    let contentDigest: String
    let viewRevision: String
    let rendered: Bool
    let visible: Bool
}

enum ConversationNavigationError: LocalizedError {
    case changed, draft, capacity
    var errorDescription: String? {
        switch self {
        case .changed: "The conversation view changed or navigation expired. Request a fresh opening."
        case .draft: "Finish the current draft or dialog before opening another conversation."
        case .capacity: "Conversation navigation is busy. Try again after current work finishes."
        }
    }
}

/// UI-only state: model results never contain the displayed messages. Every
/// prepared transition binds the existing UI revision, and every observation
/// compares the actual loaded data after the view's render callback.
@MainActor
final class ConversationNavigationState {
    private struct Prepared {
        let anchor: ConversationViewAnchor
        var consumed = false
    }
    private struct Committed {
        let anchor: ConversationViewAnchor
        let view: ConversationViewData
        let digest: String
        let revision: String
    }
    private var prepared: [String: Prepared] = [:]
    private var committed: [String: Committed] = [:]
    private var grants: [String: Int64] = [:]
    private var renderedRevision: String?

    nonisolated static func validID(_ id: String) -> Bool {
        guard let value = UUID(uuidString: id) else { return false }
        return value.uuidString.lowercased() == id && id != "00000000-0000-0000-0000-000000000000"
    }
    nonisolated static func validDigest(_ value: String) -> Bool {
        value.utf8.count == 64 && value.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
    }
    nonisolated static func decode<T: Decodable>(_ type: T.Type, _ json: String) throws -> T {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(type, from: Data(json.utf8))
    }
    nonisolated static func encode<T: Encodable>(_ value: T) throws -> String {
        let encoder = JSONEncoder()
        encoder.keyEncodingStrategy = .convertToSnakeCase
        return String(decoding: try encoder.encode(value), as: UTF8.self)
    }

    func reset() {
        prepared.removeAll()
        committed.removeAll()
        renderedRevision = nil
        // Used grants remain consumed until expiry, even across local resets.
    }

    private func prune(_ now: Int64) {
        prepared = prepared.filter { $0.value.anchor.expiresAtUnixMs > now }
        committed = committed.filter { $0.value.anchor.expiresAtUnixMs > now }
        grants = grants.filter { $0.value > now }
    }

    func prepare(conversationId: String, digest: String, revision: String, canNavigate: Bool, now: Int64) throws -> ConversationViewAnchor {
        prune(now)
        guard canNavigate else { throw ConversationNavigationError.draft }
        guard Self.validID(conversationId), Self.validDigest(digest), Self.validID(revision) else { throw ConversationNavigationError.changed }
        guard prepared.count + committed.count < 64 else { throw ConversationNavigationError.capacity }
        let anchor = ConversationViewAnchor(bindingId: UUID().uuidString.lowercased(), conversationId: conversationId,
            metadataDigest: digest, viewRevision: revision, expiresAtUnixMs: now + 30_000)
        prepared[anchor.bindingId] = Prepared(anchor: anchor)
        return anchor
    }

    func check(_ anchor: ConversationViewAnchor, revision: String, canNavigate: Bool, now: Int64) throws {
        prune(now)
        guard canNavigate else { throw ConversationNavigationError.draft }
        guard let entry = prepared[anchor.bindingId], entry.anchor == anchor, !entry.consumed,
              anchor.viewRevision == revision, anchor.expiresAtUnixMs > now else { throw ConversationNavigationError.changed }
    }

    func consume(_ anchor: ConversationViewAnchor, revision: String, canNavigate: Bool, grantId: String, grantExpiry: Int64, now: Int64) throws {
        try check(anchor, revision: revision, canNavigate: canNavigate, now: now)
        guard Self.validID(grantId), grantExpiry > now, grants[grantId] == nil else { throw ConversationNavigationError.changed }
        guard grants.count < 256 else { throw ConversationNavigationError.capacity }
        grants[grantId] = grantExpiry
        prepared[anchor.bindingId]?.consumed = true
    }

    func commit(_ anchor: ConversationViewAnchor, view: ConversationViewData, json: String, revision: String, now: Int64) throws {
        guard let prepared = prepared[anchor.bindingId], prepared.anchor == anchor, prepared.consumed,
              anchor.expiresAtUnixMs > now, Self.validID(revision), revision != anchor.viewRevision,
              view.conversation.id == anchor.conversationId,
              try ConversationViewData.decode(json, conversationId: anchor.conversationId) == view else { throw ConversationNavigationError.changed }
        let digest = SHA256.hash(data: Data(json.utf8)).map { String(format: "%02x", $0) }.joined()
        self.prepared.removeValue(forKey: anchor.bindingId)
        committed[anchor.bindingId] = Committed(anchor: anchor, view: view, digest: digest, revision: revision)
    }

    func rendered(revision: String) { renderedRevision = revision }

    func observe(_ anchor: ConversationViewAnchor, revision: String, actual: ConversationViewData?, visible: Bool, now: Int64) throws -> ConversationViewReadback {
        prune(now)
        guard let entry = committed[anchor.bindingId], entry.anchor == anchor, entry.revision == revision,
              actual == entry.view, renderedRevision == revision, visible else { throw ConversationNavigationError.changed }
        return ConversationViewReadback(bindingId: anchor.bindingId, conversationId: anchor.conversationId,
            metadataDigest: anchor.metadataDigest, contentDigest: entry.digest, viewRevision: revision, rendered: true, visible: true)
    }
}

/// Correlation applies even to empty replies and repeated visits to the same
/// conversation. A cancelled/old request cannot satisfy a newer refresh lane.
struct ConversationHistoryRequests {
    private var pending: (requestId: String, conversationId: String)?
    mutating func begin(conversationId: String) -> String {
        let id = UUID().uuidString.lowercased()
        pending = (id, conversationId)
        return id
    }
    mutating func reset() { pending = nil }
    mutating func accept(requestId: String, conversationId: String, selectedId: String?) -> Bool {
        guard let current = pending, current.requestId == requestId,
              current.conversationId == conversationId, selectedId == conversationId else { return false }
        pending = nil
        return true
    }
}
