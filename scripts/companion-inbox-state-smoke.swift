import Foundation

@main struct CompanionInboxStateSmoke {
    @MainActor static func main() throws {
        let state = SageCompanionSharingState()
        let peer = String(repeating: "ab", count: 32), hash = String(repeating: "cd", count: 32)
        let revision = String(repeating: "ef", count: 32)
        func identifier(_ number: Int) -> String { String(format: "00000000-0000-0000-0000-%012x", number) }
        func item(_ number: Int) -> [String: Any] {
            ["peer_id": peer, "offer": ["id": identifier(number), "kind": "https_link", "display_name": "", "bytes": 19,
                "sha256": hash, "review_digest": revision, "expires_at_unix_seconds": 1]]
        }
        func page(_ numbers: [Int], after: Int?, next: Int?) -> [String: Any] {
            ["phase": "received_inbox", "removed": false, "revision": revision, "items": numbers.map(item), "total_items": 17, "stored_bytes": 323,
             "after_transfer_id": after.map(identifier) as Any? ?? NSNull(), "next_after_transfer_id": next.map(identifier) as Any? ?? NSNull()]
        }
        func apply(_ value: [String: Any], request: String) throws {
            let json = String(decoding: try JSONSerialization.data(withJSONObject: value), as: UTF8.self)
            try state.apply(requestID: request, json: json)
        }
        func rejected(_ body: () throws -> Void) {
            do { try body(); preconditionFailure("invalid inbox evidence accepted") } catch {}
        }
        let first = UUID().uuidString.lowercased()
        try state.submitted(first, sessionID: nil, preparation: false, inboxQuery: state.inbox.query(.refresh))
        precondition(state.inboxBusy && state.inbox.items.isEmpty)
        rejected { try apply(page(Array(1...16), after: nil, next: 16), request: UUID().uuidString) }
        try apply(page(Array(1...16), after: nil, next: 16), request: first)
        precondition(state.inbox.loaded && !state.inboxBusy && state.inbox.items.count == 16 && state.transfers.isEmpty && state.sessions.isEmpty)
        precondition(state.inbox.firstItemNumber == 1 && state.inbox.lastItemNumber == 16)
        let receivedKey = state.inbox.items[0].id
        let preview = UUID().uuidString.lowercased()
        try state.submitted(preview, sessionID: nil, preparation: false, transferKey: receivedKey, access: "preview_link")
        let next = UUID().uuidString.lowercased()
        try state.submitted(next, sessionID: nil, preparation: false, inboxQuery: state.inbox.query(.next))
        var changed = page([17], after: 16, next: nil); changed["revision"] = hash
        rejected { try apply(changed, request: next) }
        precondition(state.inbox.items.count == 16)
        try apply(page([17], after: 16, next: nil), request: next)
        precondition(state.inbox.items.count == 1 && state.inbox.firstItemNumber == 17 && state.inbox.hasPrevious)
        try apply(["phase": "link_ready", "transfer_id": identifier(1), "bytes": 19, "sha256": hash, "link": "https://example.com"], request: preview)
        precondition(state.receivedLinks[receivedKey]?.absoluteString == "https://example.com" && state.takeReadyLink() == nil,
                     "a reviewed-link response remains bound to the original item after pagination and never opens by itself")
        let previous = UUID().uuidString.lowercased()
        try state.submitted(previous, sessionID: nil, preparation: false, inboxQuery: state.inbox.query(.previous))
        var wrongCursor = page(Array(1...16), after: nil, next: 15)
        rejected { try apply(wrongCursor, request: previous) }
        wrongCursor = page(Array(1...16), after: nil, next: 16); wrongCursor["stored_bytes"] = 1
        rejected { try apply(wrongCursor, request: previous) }
        var duplicate = page(Array(1...16), after: nil, next: 16); duplicate["items"] = Array(repeating: item(1), count: 16)
        rejected { try apply(duplicate, request: previous) }
        try apply(page(Array(1...16), after: nil, next: 16), request: previous)
        precondition(!state.inbox.hasPrevious && state.inbox.firstItemNumber == 1)
        let refresh = UUID().uuidString.lowercased()
        try state.submitted(refresh, sessionID: nil, preparation: false, inboxQuery: state.inbox.query(.refresh))
        rejected { try apply(page(Array(1...17), after: nil, next: 17), request: refresh) }
        state.failed(refresh, detail: "Received items changed. Refresh the inbox.")
        precondition(state.inbox.items.count == 16 && !state.inboxBusy)
        state.disconnected()
        precondition(!state.inbox.loaded && state.inbox.items.isEmpty && state.receivedLinks.isEmpty)
        let restart = UUID().uuidString.lowercased()
        try state.submitted(restart, sessionID: nil, preparation: false, inboxQuery: state.inbox.query(.refresh))
        try apply(page(Array(1...16), after: nil, next: 16), request: restart)
        precondition(state.inbox.items.count == 16 && state.transfers.isEmpty, "durable records do not depend on an old UI transfer session")
        let stoppedOpen = UUID().uuidString.lowercased()
        try state.submitted(stoppedOpen, sessionID: nil, preparation: false, transferKey: receivedKey, access: "link")
        state.stopRequested()
        try apply(["phase":"link_ready","transfer_id":identifier(1),"bytes":19,"sha256":hash,"link":"https://example.com"],request:stoppedOpen)
        precondition(state.takeReadyLink() == nil, "Stop prevents a queued verified response from opening a link later")
        let storedOffer = item(1)["offer"]!
        func change(_ removed: Bool) -> [String:Any] {
            ["phase":"received_item_state","transfer_id":identifier(1),"review_digest":revision,"offer":storedOffer,"removed":removed]
        }
        let remove = UUID().uuidString.lowercased()
        try state.submitted(remove, sessionID:nil, preparation:false, transferKey:receivedKey, inboxMutation:.remove)
        precondition(state.inboxBusy && state.inbox.loaded)
        rejected {try apply(change(false),request:remove)}
        try apply(change(true),request:remove)
        precondition(!state.inbox.loaded && state.inboxMutationRevision == 1 && !state.inboxBusy)
        func loadRemoved() throws {
            let request = UUID().uuidString.lowercased()
            try state.submitted(request,sessionID:nil,preparation:false,inboxQuery:state.inbox.query(.refresh,removed:true))
            try apply(["phase":"received_inbox","removed":true,"revision":revision,"items":[item(1)],"total_items":1,"stored_bytes":19,
                       "after_transfer_id":NSNull(),"next_after_transfer_id":NSNull()],request:request)
        }
        try loadRemoved()
        rejected {try state.submitted(UUID().uuidString.lowercased(),sessionID:nil,preparation:false,transferKey:receivedKey,access:"link")}
        let restore = UUID().uuidString.lowercased()
        try state.submitted(restore,sessionID:nil,preparation:false,transferKey:receivedKey,inboxMutation:.restore)
        try apply(change(false),request:restore)
        precondition(state.inboxMutationRevision == 2 && !state.inbox.loaded)
        let refreshActive = UUID().uuidString.lowercased()
        try state.submitted(refreshActive,sessionID:nil,preparation:false,inboxQuery:state.inbox.query(.refresh,removed:false))
        try apply(page(Array(1...16),after:nil,next:16),request:refreshActive)
        rejected {try state.submitted(UUID().uuidString.lowercased(),sessionID:nil,preparation:false,transferKey:receivedKey,inboxMutation:.purge)}
        let removeAgain = UUID().uuidString.lowercased()
        try state.submitted(removeAgain,sessionID:nil,preparation:false,transferKey:receivedKey,inboxMutation:.remove)
        try apply(change(true),request:removeAgain)
        try loadRemoved()
        let purge = UUID().uuidString.lowercased()
        try state.submitted(purge,sessionID:nil,preparation:false,transferKey:receivedKey,inboxMutation:.purge)
        rejected {try apply(["phase":"received_item_deleted","transfer_id":identifier(2),"review_digest":revision],request:purge)}
        try apply(["phase":"received_item_deleted","transfer_id":identifier(1),"review_digest":revision],request:purge)
        precondition(state.inboxMutationRevision == 4 && !state.inbox.loaded && !state.inboxBusy)
        print("Received inbox presentation passed: bounded pagination, exact cursors and revisions, duplicate/unsolicited rejection, access snapshot binding, no automatic link opening, and reload without a live peer session.")
        print("Maintenance presentation passed: exact remove/restore/purge replies, no access to removed items, mutation invalidation, and queued-link Stop fencing.")
    }
}
