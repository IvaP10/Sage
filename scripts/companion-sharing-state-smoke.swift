import Foundation

@main struct CompanionSharingStateSmoke {
    @MainActor static func main() throws {
        let state = SageCompanionSharingState()
        let session = UUID().uuidString.lowercased(), transfer = UUID().uuidString.lowercased()
        let peer = String(repeating: "ab", count: 32), hash = String(repeating: "cd", count: 32)
        let review = String(repeating: "ef", count: 32)
        let offer: [String: Any] = ["id": transfer, "kind": "file", "display_name": "selected.txt", "bytes": 12,
            "sha256": hash, "review_digest": review, "expires_at_unix_seconds": Int(Date().timeIntervalSince1970) + 120]
        func apply(_ value: [String: Any], request: String = "") throws {
            var value = value
            if value["phase"] as? String != "sessions" && value["phase"] as? String != "queued" {
                value["session_id"] = session; value["peer_id"] = peer
            }
            let data = try JSONSerialization.data(withJSONObject: value)
            try state.apply(requestID: request, json: String(decoding: data, as: UTF8.self))
        }
        func rejected(_ body: () throws -> Void) {
            do { try body(); preconditionFailure("unverified event was accepted") } catch {}
        }
        try apply(["phase": "attached"])
        try apply(["phase": "ready", "accepts_files": true, "accepts_https_links": true, "maximum_file_bytes": 268435456])
        let preparation = UUID().uuidString.lowercased()
        try state.submitted(preparation, sessionID: session, preparation: true)
        try apply(["phase": "queued"], request: preparation)
        precondition(state.requests[preparation] != nil && state.transfers.isEmpty)
        try apply(["phase": "prepared", "offer": offer], request: preparation)
        rejected { try apply(["phase": "receiver_reported_stored", "transfer_id": transfer, "bytes": 12, "sha256": hash]) }
        precondition(state.transfers[0].phase == "prepared")
        let send = UUID().uuidString.lowercased()
        try state.submitted(send, sessionID: session, preparation: false, transferKey: state.transfers[0].id, approving: true)
        try apply(["phase": "queued"], request: send)
        try apply(["phase": "offered", "transfer_id": transfer])
        try apply(["phase": "progress", "transfer_id": transfer, "bytes": 12, "total": 12, "incoming": false])
        precondition(!state.transfers[0].terminal && state.transfers[0].phase == "sending")
        rejected { try apply(["phase": "receiver_reported_stored", "transfer_id": transfer, "bytes": 11, "sha256": hash]) }
        rejected { try apply(["phase": "receiver_reported_stored", "transfer_id": transfer, "bytes": 12, "sha256": review]) }
        state.cancelRequested(state.transfers[0].id)
        try apply(["phase": "receiver_reported_stored", "transfer_id": transfer, "bytes": 12, "sha256": hash])
        precondition(state.transfers[0].phase == "stored")
        var incoming = offer; incoming["id"] = UUID().uuidString.lowercased()
        try apply(["phase": "incoming_review", "offer": incoming])
        rejected { try apply(["phase": "received_verified", "offer": incoming]) }
        let receive = UUID().uuidString.lowercased()
        try state.submitted(receive, sessionID: session, preparation: false, transferKey: state.transfers[1].id, approving: true)
        try apply(["phase": "incoming_accepted", "transfer_id": incoming["id"]!])
        var changed = incoming; changed["sha256"] = review
        rejected { try apply(["phase": "received_verified", "offer": changed]) }
        try apply(["phase": "received_verified", "offer": incoming])
        precondition(state.transfers[1].phase == "received")
        let export = UUID().uuidString.lowercased(), fileKey = state.transfers[1].id
        try state.submitted(export, sessionID: nil, preparation: false, transferKey: fileKey, access: "export", destination: "/tmp/chosen-copy.txt")
        try apply(["phase": "queued"], request: export)
        precondition(state.requests[export] != nil && state.transfers[1].phase == "received")
        rejected { try apply(["phase": "exported_verified", "transfer_id": incoming["id"]!, "bytes": 12, "sha256": hash, "destination": "/tmp/other-file.txt"], request: export) }
        try apply(["phase": "exported_verified", "transfer_id": incoming["id"]!, "bytes": 12, "sha256": hash, "destination": "/tmp/chosen-copy.txt"], request: export)
        precondition(state.savedCopies[fileKey]?.path == "/tmp/chosen-copy.txt")
        var linkOffer = incoming
        linkOffer["id"] = UUID().uuidString.lowercased(); linkOffer["kind"] = "https_link"; linkOffer["display_name"] = ""
        try apply(["phase": "incoming_review", "offer": linkOffer])
        let linkKey = state.transfers[2].id
        try state.submitted(UUID().uuidString.lowercased(), sessionID: session, preparation: false, transferKey: linkKey, approving: true)
        try apply(["phase": "received_verified", "offer": linkOffer])
        let read = UUID().uuidString.lowercased()
        try state.submitted(read, sessionID: nil, preparation: false, transferKey: linkKey, access: "link")
        rejected { try apply(["phase": "link_ready", "transfer_id": linkOffer["id"]!, "bytes": 12, "sha256": hash, "link": "https://user:secret@example.com"], request: read) }
        rejected { try apply(["phase": "link_ready", "transfer_id": linkOffer["id"]!, "bytes": 12, "sha256": hash, "link": "https://example.com"], request: UUID().uuidString) }
        precondition(state.takeReadyLink() == nil)
        try apply(["phase": "link_ready", "transfer_id": linkOffer["id"]!, "bytes": 12, "sha256": hash, "link": "https://example.com"], request: read)
        precondition(state.takeReadyLink()?.absoluteString == "https://example.com" && state.takeReadyLink() == nil)
        var declined = incoming; declined["id"] = UUID().uuidString.lowercased()
        try apply(["phase": "incoming_review", "offer": declined])
        try state.submitted(UUID().uuidString.lowercased(), sessionID: session, preparation: false, transferKey: state.transfers[3].id, approving: false)
        rejected { try apply(["phase": "received_verified", "offer": declined]) }
        let absent = UUID().uuidString.lowercased()
        try state.submitted(absent, sessionID: nil, preparation: false)
        try state.apply(requestID: absent, json: #"{"phase":"sessions","sessions":[],"profile_settled":true}"#)
        precondition(state.transfers[3].phase == "uncertain" && !state.hasUnsettledWork)
        let historyPage = UUID().uuidString.lowercased()
        try state.submitted(historyPage,sessionID:nil,preparation:false,inboxQuery:state.inbox.query(.refresh))
        try apply(["phase":"received_inbox","removed":false,"revision":review,"items":[["offer":incoming,"peer_id":peer]],
                   "total_items":1,"stored_bytes":12,"after_transfer_id":NSNull(),"next_after_transfer_id":NSNull()],request:historyPage)
        let itemKey = state.inbox.items[0].id
        let removedRequest = UUID().uuidString.lowercased()
        try state.submitted(removedRequest,sessionID:nil,preparation:false,transferKey:itemKey,inboxMutation:.remove)
        try apply(["phase":"received_item_state","transfer_id":incoming["id"]!,"review_digest":review,"offer":incoming,"removed":true],request:removedRequest)
        try apply(["phase":"received_verified","offer":incoming])
        precondition(state.transfers[1].phase == "removed", "late receive evidence cannot undo local removal")
        let removedPage = UUID().uuidString.lowercased()
        try state.submitted(removedPage,sessionID:nil,preparation:false,inboxQuery:state.inbox.query(.refresh,removed:true))
        try apply(["phase":"received_inbox","removed":true,"revision":review,"items":[["offer":incoming,"peer_id":peer]],
                   "total_items":1,"stored_bytes":12,"after_transfer_id":NSNull(),"next_after_transfer_id":NSNull()],request:removedPage)
        let purgeRequest = UUID().uuidString.lowercased()
        try state.submitted(purgeRequest,sessionID:nil,preparation:false,transferKey:itemKey,inboxMutation:.purge)
        try apply(["phase":"received_item_deleted","transfer_id":incoming["id"]!,"review_digest":review],request:purgeRequest)
        try apply(["phase":"received_verified","offer":incoming])
        precondition(state.transfers[1].phase == "deleted", "historical receipts cannot resurrect purged content")
        state.disconnected()
        precondition(state.transfers.allSatisfy(\.terminal) && !state.profileSettled)
        let list = UUID().uuidString.lowercased()
        try state.submitted(list, sessionID: nil, preparation: false)
        try state.apply(requestID: list, json: #"{"phase":"sessions","sessions":[],"profile_settled":false}"#)
        precondition(state.hasUnsettledWork)
        let list2 = UUID().uuidString.lowercased()
        try state.submitted(list2, sessionID: nil, preparation: false)
        try state.apply(requestID: list2, json: #"{"phase":"sessions","sessions":[],"profile_settled":true}"#)
        precondition(!state.hasUnsettledWork)
        rejected { try state.apply(requestID: "", json: String(repeating: "x", count: 16385)) }
        print("Companion presentation passed: explicit reviews, decline handling, receipt prerequisites, byte/digest matching, no progress-based success, late settlement, exact received-item access replies, and quit profile fencing.")
    }
}
