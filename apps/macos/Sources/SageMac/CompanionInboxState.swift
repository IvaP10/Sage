import Foundation
import Observation

struct SageCompanionReceivedItem: Decodable, Identifiable {
    let offer: SageCompanionOffer
    let peerID: String
    var id: String { "inbox:" + offer.id.lowercased() }
    enum CodingKeys: String, CodingKey { case offer; case peerID = "peer_id" }
}

struct SageCompanionInboxQuery {
    enum Navigation { case refresh, next, previous }
    let after: String?
    let revision: String?
    let navigation: Navigation
    let removed: Bool
}

enum SageCompanionInboxMutation {
    case remove, restore, purge
    var expectedRemoved: Bool { self != .remove }
}

private struct ReceivedInboxPage: Decodable {
    let revision: String
    let after: String?
    let nextAfter: String?
    let items: [SageCompanionReceivedItem]
    let totalItems: Int
    let storedBytes: UInt64
    let removed: Bool
    enum CodingKeys: String, CodingKey {
        case revision, items, removed
        case after = "after_transfer_id", nextAfter = "next_after_transfer_id"
        case totalItems = "total_items", storedBytes = "stored_bytes"
    }
}

/// A bounded view of durable received-item metadata. Actual access always
/// returns to Core for a fresh content check.
@MainActor @Observable
final class SageCompanionInboxState {
    private(set) var items: [SageCompanionReceivedItem] = []
    private(set) var totalItems = 0
    private(set) var storedBytes: UInt64 = 0
    private(set) var loaded = false
    private(set) var revision: String?
    private(set) var nextAfter: String?
    private(set) var removed = false
    private var after: String?
    private var previous: [String?] = []

    var hasPrevious: Bool { !previous.isEmpty }
    var firstItemNumber: Int { totalItems == 0 ? 0 : previous.count * 16 + 1 }
    var lastItemNumber: Int { previous.count * 16 + items.count }

    func query(_ navigation: SageCompanionInboxQuery.Navigation, removed requested: Bool? = nil) throws -> SageCompanionInboxQuery {
        let requested = requested ?? removed
        switch navigation {
        case .refresh: return SageCompanionInboxQuery(after: nil, revision: nil, navigation: navigation, removed: requested)
        case .next:
            guard loaded, requested == removed, let nextAfter, let revision, previous.count < 625 else { throw SageCompanionStateError.staleReview }
            return SageCompanionInboxQuery(after: nextAfter, revision: revision, navigation: navigation, removed: requested)
        case .previous:
            guard loaded, requested == removed, !previous.isEmpty, let revision else { throw SageCompanionStateError.staleReview }
            return SageCompanionInboxQuery(after: previous.last ?? nil, revision: revision, navigation: navigation, removed: requested)
        }
    }

    func apply(_ json: String, query: SageCompanionInboxQuery) throws {
        let page = try JSONDecoder().decode(ReceivedInboxPage.self, from: Data(json.utf8))
        guard page.removed == query.removed, companionHex(page.revision), query.revision == nil || query.revision == page.revision,
              page.after == query.after, (0...10_000).contains(page.totalItems), page.items.count <= 16,
              page.storedBytes <= 8 * 1024 * 1024 * 1024,
              page.totalItems > 0 || page.storedBytes == 0 else { throw SageCompanionStateError.invalidEvent }
        let pageIndex: Int
        switch query.navigation {
        case .refresh: pageIndex = 0
        case .next: pageIndex = previous.count + 1
        case .previous:
            guard !previous.isEmpty else { throw SageCompanionStateError.invalidEvent }
            pageIndex = previous.count - 1
        }
        guard page.totalItems >= pageIndex * 16,
              page.items.count == min(16, page.totalItems - pageIndex * 16),
              query.revision == nil || page.totalItems == totalItems else { throw SageCompanionStateError.invalidEvent }
        var ids = [String](), bytes: UInt64 = 0
        for item in page.items {
            try item.offer.validate()
            guard companionHex(item.peerID), let id = companionUUID(item.offer.id),
                  query.after == nil || id > query.after! else { throw SageCompanionStateError.invalidEvent }
            ids.append(id); bytes += item.offer.bytes
        }
        guard ids == ids.sorted(), Set(ids).count == ids.count, page.storedBytes >= bytes else { throw SageCompanionStateError.invalidEvent }
        let hasMore = (pageIndex + 1) * 16 < page.totalItems
        guard page.nextAfter == (hasMore ? ids.last : nil),
              page.nextAfter == nil || page.nextAfter.flatMap(companionUUID) == page.nextAfter else { throw SageCompanionStateError.invalidEvent }
        switch query.navigation {
        case .refresh: previous.removeAll()
        case .next: previous.append(after)
        case .previous: previous.removeLast()
        }
        items = page.items; totalItems = page.totalItems; storedBytes = page.storedBytes
        after = page.after; nextAfter = page.nextAfter; revision = page.revision; loaded = true
        removed = page.removed
    }

    func invalidate() {
        items.removeAll(); previous.removeAll(); totalItems = 0; storedBytes = 0
        loaded = false; revision = nil; nextAfter = nil; after = nil
    }
    func disconnected() { invalidate(); removed = false }
}
