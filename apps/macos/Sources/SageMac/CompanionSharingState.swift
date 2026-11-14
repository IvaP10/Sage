import Foundation
import Observation

struct SageCompanionSession: Identifiable {
    var id: String
    var peerID: String
    var phase: String
    var acceptsFiles: Bool?
    var acceptsLinks: Bool?
    var maximumFileBytes: UInt64?
    var live: Bool { phase != "closed" }
}

struct SageCompanionOffer: Decodable, Equatable {
    let id: String
    let kind: String
    let displayName: String
    let bytes: UInt64
    let sha256: String
    let reviewDigest: String
    let expiresAt: UInt64
    enum CodingKeys: String, CodingKey {
        case id, kind, bytes, sha256
        case displayName = "display_name", reviewDigest = "review_digest", expiresAt = "expires_at_unix_seconds"
    }
    func validate() throws {
        guard companionUUID(id) != nil, ["file", "https_link"].contains(kind), bytes <= 256 * 1024 * 1024,
              displayName.utf8.count <= 255, !displayName.contains(where: \.isNewline),
              companionHex(sha256), companionHex(reviewDigest), expiresAt > 0,
              kind != "https_link" || (bytes > 0 && bytes <= 8192 && displayName.isEmpty) else {
            throw SageCompanionStateError.invalidEvent
        }
    }
    var expired: Bool { expiresAt <= UInt64(max(0, Date().timeIntervalSince1970)) }
}

struct SageCompanionTransfer: Identifiable {
    let sessionID: String
    let peerID: String
    let offer: SageCompanionOffer
    let incoming: Bool
    var phase: String
    var progress: UInt64 = 0
    var reviewedLocally = false
    var id: String { sessionID + ":" + offer.id.lowercased() }
    var terminal: Bool { ["stored", "received", "removed", "deleted", "rejected", "uncertain", "cancelled"].contains(phase) }
    var label: String {
        switch phase {
        case "prepared": "Ready for your review"
        case "send_requested": "Sending request…"
        case "offered": "Waiting for the recipient’s review"
        case "incoming_review": "Review this incoming item"
        case "review_requested": "Sending your decision…"
        case "sending": "Sending…"
        case "receiving": "Receiving…"
        case "stored": "Recipient reported stored — matching receipt verified"
        case "received": "Stored and verified on this Mac"
        case "removed": "Moved to Recently Deleted"
        case "deleted": "Local inbox copy deleted"
        case "cancel_requested": "Stop requested; awaiting settlement"
        case "rejected": "Transfer declined or stopped"
        case "cancelled": "Closed before transfer"
        default: "Outcome not confirmed"
        }
    }
}

enum SageCompanionStateError: Error { case invalidEvent, staleReview, busy }

private struct CompanionWireEvent: Decodable {
    var phase: String
    var sessionID: String?
    var peerID: String?
    var sessions: [Summary]?
    var offer: SageCompanionOffer?
    var transferID: String?
    var acceptsFiles: Bool?
    var acceptsLinks: Bool?
    var maximumFileBytes: UInt64?
    var bytes: UInt64?
    var total: UInt64?
    var incoming: Bool?
    var sha256: String?
    var detail: String?
    var link: String?
    var destination: String?
    var cleanupVerified: Bool?
    var uncertainOutgoing: [String]?
    var profileSettled: Bool?
    var removed: Bool?
    var reviewDigest: String?
    struct Summary: Decodable {
        var id: String; var peerID: String; var phase: String
        enum CodingKeys: String, CodingKey { case id, phase; case peerID = "peer_id" }
    }
    enum CodingKeys: String, CodingKey {
        case phase, sessions, offer, bytes, total, incoming, sha256, detail, link, destination, removed
        case reviewDigest = "review_digest"
        case sessionID = "session_id", peerID = "peer_id", transferID = "transfer_id"
        case acceptsFiles = "accepts_files", acceptsLinks = "accepts_https_links", maximumFileBytes = "maximum_file_bytes"
        case cleanupVerified = "cleanup_verified", uncertainOutgoing = "uncertain_outgoing", profileSettled = "profile_settled"
    }
}

/// Presentation state only. Queue acknowledgements and byte progress cannot
/// establish success; receipts must match a known, reviewed transfer.
@MainActor @Observable
final class SageCompanionSharingState {
    struct Request {
        let sessionID: String?
        let preparation: Bool
        let transferKey: String?
        var access: String? = nil
        var destination: String? = nil
        var receivedOffer: SageCompanionOffer? = nil
        var inboxQuery: SageCompanionInboxQuery? = nil
        var cancelled = false
        var inboxMutation: SageCompanionInboxMutation? = nil
    }
    private(set) var sessions: [String: SageCompanionSession] = [:]
    private(set) var transfers: [SageCompanionTransfer] = []
    private(set) var status = ""
    private(set) var requests: [String: Request] = [:]
    private(set) var profileSettled = true
    private(set) var receivedList = false
    private(set) var savedCopies: [String: URL] = [:]
    private(set) var receivedLinks: [String: URL] = [:]
    private var readyLink: URL?
    let inbox = SageCompanionInboxState()
    private(set) var inboxMutationRevision: UInt64 = 0
    private(set) var inboxNotice = ""

    var liveSessions: [SageCompanionSession] { sessions.values.filter(\.live).sorted { $0.id < $1.id } }
    var hasUnsettledWork: Bool { !liveSessions.isEmpty || !requests.isEmpty || !profileSettled }
    func preparing(_ sessionID: String) -> Bool { requests.values.contains { $0.preparation && $0.sessionID == sessionID } }
    var inboxBusy: Bool { requests.values.contains { $0.inboxQuery != nil || $0.inboxMutation != nil } }
    func accessing(_ key: String) -> Bool {
        let id = receivedOffer(key, includeRemoved: true)?.id
        return requests.values.contains { $0.access != nil && ($0.transferKey == key || (id != nil && $0.receivedOffer?.id == id)) }
    }

    private func receivedOffer(_ key: String, includeRemoved: Bool = false) -> SageCompanionOffer? {
        if let item = inbox.items.first(where: { $0.id == key }) { return !inbox.removed || includeRemoved ? item.offer : nil }
        return transfers.first { $0.id == key && $0.incoming && $0.phase == "received" }?.offer
    }

    func submitted(_ id: String, sessionID: String?, preparation: Bool, transferKey: String? = nil, approving: Bool? = nil, access: String? = nil, destination: String? = nil, inboxQuery: SageCompanionInboxQuery? = nil, inboxMutation: SageCompanionInboxMutation? = nil) throws {
        guard requests.count < 32, companionUUID(id) != nil, requests[id.lowercased()] == nil, (inboxQuery == nil && inboxMutation == nil) || !inboxBusy else { throw SageCompanionStateError.busy }
        let reviewedOffer = transferKey.flatMap { receivedOffer($0, includeRemoved: inboxMutation != nil) }
        guard access == nil || reviewedOffer != nil else { throw SageCompanionStateError.staleReview }
        if let mutation = inboxMutation {
            guard let key = transferKey, inbox.loaded, inbox.removed == mutation.expectedRemoved,
                  inbox.items.contains(where: { $0.id == key }), !accessing(key), reviewedOffer != nil else { throw SageCompanionStateError.staleReview }
        }
        requests[id.lowercased()] = Request(sessionID: sessionID, preparation: preparation, transferKey: transferKey, access: access, destination: destination, receivedOffer: reviewedOffer, inboxQuery: inboxQuery, inboxMutation: inboxMutation)
        if preparation { status = "Preparing the selected item…" }
        if access == nil, let key = transferKey, let index = transfers.firstIndex(where: { $0.id == key }) {
            guard let approving, !transfers[index].terminal,
                  ["prepared", "incoming_review"].contains(transfers[index].phase) else {
                requests.removeValue(forKey: id.lowercased())
                throw SageCompanionStateError.staleReview
            }
            transfers[index].reviewedLocally = approving
            transfers[index].phase = transfers[index].incoming ? "review_requested" : "send_requested"
        }
    }
    func takeReadyLink() -> URL? { defer { readyLink = nil }; return readyLink }

    func failed(_ id: String, detail: String) {
        let request = requests.removeValue(forKey: id.lowercased())
        if let key = request?.transferKey, let index = transfers.firstIndex(where: { $0.id == key && !$0.terminal }) {
            transfers[index].phase = "uncertain"
        }
        status = String(detail.prefix(1024))
    }

    func disconnected() {
        readyLink = nil
        receivedLinks.removeAll()
        inbox.disconnected()
        for id in sessions.keys { sessions[id]?.phase = "closed" }
        for index in transfers.indices where !transfers[index].terminal {
            transfers[index].phase = ["prepared", "incoming_review"].contains(transfers[index].phase) ? "cancelled" : "uncertain"
        }
        requests.removeAll(); profileSettled = false; receivedList = false
        status = "The local connection closed. Unconfirmed transfers will not be resent."
    }

    func cancelRequested(_ key: String) {
        if let index = transfers.firstIndex(where: { $0.id == key && !$0.terminal }) { transfers[index].phase = "cancel_requested" }
    }

    func stopRequested() {
        readyLink = nil
        for id in requests.keys where requests[id]?.access == "link" { requests[id]?.cancelled = true }
        for index in transfers.indices where !transfers[index].terminal { transfers[index].phase = "cancel_requested" }
    }

    func apply(requestID: String, json: String) throws {
        guard json.utf8.count <= 16 * 1024 else { throw SageCompanionStateError.invalidEvent }
        let event = try JSONDecoder().decode(CompanionWireEvent.self, from: Data(json.utf8))
        let requestID = requestID.lowercased()
        if event.phase == "queued" {
            if requests[requestID]?.preparation != true && requests[requestID]?.access == nil && requests[requestID]?.inboxQuery == nil && requests[requestID]?.inboxMutation == nil { requests.removeValue(forKey: requestID) }
            return
        }
        if event.phase == "received_inbox" {
            guard let query = requests[requestID]?.inboxQuery else { throw SageCompanionStateError.invalidEvent }
            try inbox.apply(json, query: query)
            requests.removeValue(forKey: requestID)
            status = ""
            pruneHistory()
            return
        }
        if ["received_item_state", "received_item_deleted"].contains(event.phase) {
            guard let request = requests[requestID], let mutation = request.inboxMutation, let offer = request.receivedOffer,
                  event.transferID?.lowercased() == offer.id.lowercased(), event.reviewDigest == offer.reviewDigest else { throw SageCompanionStateError.invalidEvent }
            let phase: String
            if mutation == .purge {
                guard event.phase == "received_item_deleted" else { throw SageCompanionStateError.invalidEvent }
                phase = "deleted"; inboxNotice = "The local inbox copy was deleted."
            } else {
                let removed = mutation == .remove
                guard event.phase == "received_item_state", event.offer == offer, event.removed == removed else { throw SageCompanionStateError.invalidEvent }
                phase = removed ? "removed" : "received"
                inboxNotice = removed ? "Moved to Recently Deleted." : "Item restored."
            }
            for index in transfers.indices where transfers[index].incoming && transfers[index].offer.id == offer.id { transfers[index].phase = phase }
            for id in requests.keys where requests[id]?.access == "link" && requests[id]?.receivedOffer?.id == offer.id { requests[id]?.cancelled = true }
            receivedLinks.removeAll(); requests.removeValue(forKey: requestID)
            inbox.invalidate(); inboxMutationRevision &+= 1
            return
        }
        if ["link_ready", "exported_verified"].contains(event.phase) {
            guard let request = requests[requestID], let key = request.transferKey,
                  let offer = request.receivedOffer,
                  event.transferID?.lowercased() == offer.id.lowercased(), event.bytes == offer.bytes,
                  event.sha256 == offer.sha256 else { throw SageCompanionStateError.invalidEvent }
            if event.phase == "link_ready" {
                guard ["link", "preview_link"].contains(request.access ?? ""), offer.kind == "https_link", let text = event.link,
                      text.utf8.count <= 8192, !text.unicodeScalars.contains(where: { CharacterSet.controlCharacters.contains($0) || CharacterSet.whitespacesAndNewlines.contains($0) }),
                      let components = URLComponents(string: text), components.scheme == "https", components.host != nil,
                      components.user == nil, components.password == nil, let url = components.url else { throw SageCompanionStateError.invalidEvent }
                if request.access == "preview_link" { receivedLinks[key] = url }
                else if !request.cancelled { readyLink = url }
                else { status = "Link opening stopped." }
            } else {
                guard request.access == "export", offer.kind == "file", let path = event.destination,
                      path == request.destination, path.hasPrefix("/") else { throw SageCompanionStateError.invalidEvent }
                savedCopies[key] = URL(fileURLWithPath: path)
                status = "Copy saved and verified."
            }
            requests.removeValue(forKey: requestID)
            return
        }
        if event.phase == "disconnect_requested" { requests.removeValue(forKey: requestID); return }
        if event.phase == "sessions" {
            guard let list = event.sessions, list.count <= 4, requests[requestID] != nil else { throw SageCompanionStateError.invalidEvent }
            var live = Set<String>()
            for item in list {
                guard let id = companionUUID(item.id), companionHex(item.peerID), ["negotiating", "ready", "closing", "closed"].contains(item.phase), live.insert(id).inserted else { throw SageCompanionStateError.invalidEvent }
                if let known = sessions[id], known.peerID != item.peerID { throw SageCompanionStateError.invalidEvent }
                var session = sessions[id] ?? SageCompanionSession(id: id, peerID: item.peerID, phase: item.phase)
                session.phase = item.phase; sessions[id] = session
            }
            for id in sessions.keys where !live.contains(id) {
                sessions[id]?.phase = "closed"
                for index in transfers.indices where transfers[index].sessionID == id && !transfers[index].terminal {
                    transfers[index].phase = ["prepared", "incoming_review"].contains(transfers[index].phase) ? "cancelled" : "uncertain"
                }
                requests = requests.filter { $0.value.sessionID != id }
            }
            guard event.profileSettled != true || list.isEmpty else { throw SageCompanionStateError.invalidEvent }
            profileSettled = event.profileSettled == true; receivedList = true; requests.removeValue(forKey: requestID)
            pruneHistory()
            return
        }
        guard let id = event.sessionID.flatMap(companionUUID), let peer = event.peerID, companionHex(peer) else { throw SageCompanionStateError.invalidEvent }
        if let known = sessions[id], known.peerID != peer { throw SageCompanionStateError.invalidEvent }
        if sessions[id] == nil {
            guard sessions.values.filter(\.live).count < 4 else { throw SageCompanionStateError.invalidEvent }
            sessions[id] = SageCompanionSession(id: id, peerID: peer, phase: "negotiating")
        }
        profileSettled = false
        switch event.phase {
        case "attached": break
        case "ready":
            guard let files = event.acceptsFiles, let links = event.acceptsLinks, let maximum = event.maximumFileBytes, maximum <= 256 * 1024 * 1024 else { throw SageCompanionStateError.invalidEvent }
            sessions[id]?.phase = "ready"; sessions[id]?.acceptsFiles = files; sessions[id]?.acceptsLinks = links; sessions[id]?.maximumFileBytes = maximum
        case "prepared", "incoming_review":
            guard let offer = event.offer else { throw SageCompanionStateError.invalidEvent }; try offer.validate()
            if event.phase == "prepared" {
                guard let request = requests[requestID], request.preparation, request.sessionID == id else { throw SageCompanionStateError.invalidEvent }
                requests.removeValue(forKey: requestID)
            }
            let row = SageCompanionTransfer(sessionID: id, peerID: peer, offer: offer, incoming: event.phase == "incoming_review", phase: event.phase)
            guard !transfers.contains(where: { $0.id == row.id }), transfers.filter({ !$0.terminal }).count < 32 else { throw SageCompanionStateError.invalidEvent }
            transfers.append(row); status = ""
        case "received_verified":
            guard let offer = event.offer else { throw SageCompanionStateError.invalidEvent }; try offer.validate()
            guard let index = transfers.firstIndex(where: { $0.sessionID == id && $0.offer.id == offer.id && $0.incoming && $0.offer == offer }),
                  transfers[index].reviewedLocally,
                  ["review_requested", "receiving", "cancel_requested", "uncertain", "received", "removed", "deleted"].contains(transfers[index].phase) else { throw SageCompanionStateError.invalidEvent }
            if !["removed", "deleted"].contains(transfers[index].phase) { transfers[index].phase = "received" }
            transfers[index].progress = offer.bytes
        case "receiver_reported_stored":
            guard let transfer = event.transferID.flatMap(companionUUID), let index = transfers.firstIndex(where: { $0.sessionID == id && $0.offer.id.lowercased() == transfer && !$0.incoming }),
                  event.bytes == transfers[index].offer.bytes, event.sha256 == transfers[index].offer.sha256,
                  transfers[index].reviewedLocally,
                  ["send_requested", "offered", "sending", "cancel_requested", "uncertain"].contains(transfers[index].phase) else { throw SageCompanionStateError.invalidEvent }
            transfers[index].phase = "stored"; transfers[index].progress = transfers[index].offer.bytes
        case "offered", "incoming_accepted", "progress", "rejected":
            guard let transfer = event.transferID.flatMap(companionUUID), let index = transfers.firstIndex(where: { $0.sessionID == id && $0.offer.id.lowercased() == transfer }) else { throw SageCompanionStateError.invalidEvent }
            if transfers[index].terminal { return }
            switch event.phase {
            case "offered": transfers[index].phase = "offered"
            case "incoming_accepted": transfers[index].phase = "receiving"
            case "rejected": transfers[index].phase = "rejected"
            default:
                guard event.incoming == transfers[index].incoming, event.total == transfers[index].offer.bytes, let bytes = event.bytes, bytes <= transfers[index].offer.bytes else { throw SageCompanionStateError.invalidEvent }
                transfers[index].progress = max(transfers[index].progress, bytes)
                transfers[index].phase = transfers[index].incoming ? "receiving" : "sending"
            }
        case "command_failed":
            failed(requestID, detail: event.detail ?? "The sharing request was not completed.")
            if let index = transfers.firstIndex(where: { $0.sessionID == id && $0.offer.id.lowercased() == requestID && !$0.terminal }) { transfers[index].phase = "uncertain" }
        case "closing": sessions[id]?.phase = "closing"
        case "closed":
            guard let cleanup = event.cleanupVerified, let uncertain = event.uncertainOutgoing, uncertain.count <= 4, uncertain.allSatisfy({ companionUUID($0) != nil }) else { throw SageCompanionStateError.invalidEvent }
            sessions[id]?.phase = "closed"
            for index in transfers.indices where transfers[index].sessionID == id && !transfers[index].terminal {
                transfers[index].phase = !transfers[index].reviewedLocally && cleanup ? "cancelled" : "uncertain"
            }
            requests = requests.filter { $0.value.sessionID != id }
            status = cleanup ? "Connection closed. Unconfirmed items will not be resent." : "Connection closed before cleanup could be confirmed."
        case "disconnect_requested": requests.removeValue(forKey: requestID)
        default: throw SageCompanionStateError.invalidEvent
        }
        pruneHistory()
    }

    private func pruneHistory() {
        while transfers.count > 64, let index = transfers.firstIndex(where: \.terminal) { transfers.remove(at: index) }
        let retained = Set(transfers.map(\.id) + inbox.items.map(\.id))
        savedCopies = savedCopies.filter { retained.contains($0.key) }
        receivedLinks = receivedLinks.filter { retained.contains($0.key) }
        let sessionIDs = Set(transfers.map(\.sessionID))
        let removable = sessions.values.filter { !$0.live && !sessionIDs.contains($0.id) }.map(\.id).sorted()
        for id in removable.prefix(max(0, sessions.count - 68)) { sessions.removeValue(forKey: id) }
    }
}

func companionUUID(_ value: String) -> String? {
    guard let id = UUID(uuidString: value), id != UUID(uuid: (0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0)) else { return nil }
    return id.uuidString.lowercased()
}
func companionHex(_ value: String) -> Bool {
    value.utf8.count == 64 && value.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
}
