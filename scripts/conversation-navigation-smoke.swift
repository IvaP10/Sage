import Foundation

@main
struct ConversationNavigationSmoke {
    @MainActor static func main() throws {
        func id() -> String { UUID().uuidString.lowercased() }
        func rejects(_ body: () throws -> Void) {
            do { try body(); preconditionFailure("Expected a rejected transition") }
            catch {}
        }
        let state = ConversationNavigationState()
        let conversation = id(), revision = id(), now: Int64 = 1_000_000
        let digest = String(repeating: "a", count: 64)
        rejects { _ = try state.prepare(conversationId: conversation, digest: digest, revision: revision, canNavigate: false, now: now) }
        let anchor = try state.prepare(conversationId: conversation, digest: digest, revision: revision, canNavigate: true, now: now)
        rejects { try state.check(anchor, revision: id(), canNavigate: true, now: now) }
        rejects { try state.check(anchor, revision: revision, canNavigate: false, now: now) }
        let grant = id()
        try state.consume(anchor, revision: revision, canNavigate: true, grantId: grant, grantExpiry: now + 60_000, now: now)
        rejects { try state.consume(anchor, revision: revision, canNavigate: true, grantId: grant, grantExpiry: now + 60_000, now: now) }
        let payload: [String: Any] = ["conversation": ["id": conversation, "title": "Archived chat 🧪", "pinned": false, "archived": true],
            "messages": [["id": id(), "conversation_id": conversation, "task_id": NSNull(), "role": "user", "content": "Retained notes / α"]]]
        let json = String(decoding: try JSONSerialization.data(withJSONObject: payload), as: UTF8.self)
        let view = try ConversationViewData.decode(json, conversationId: conversation)
        let openedRevision = id()
        rejects { try state.commit(anchor, view: view, json: json.replacingOccurrences(of: "Retained notes", with: "Changed notes"), revision: openedRevision, now: now) }
        try state.commit(anchor, view: view, json: json, revision: openedRevision, now: now)
        let changedView = try ConversationViewData.decode(json.replacingOccurrences(of: "Retained notes", with: "Changed notes"), conversationId: conversation)
        rejects { _ = try state.observe(anchor, revision: openedRevision, actual: view, visible: true, now: now) }
        state.rendered(revision: openedRevision)
        rejects { _ = try state.observe(anchor, revision: openedRevision, actual: changedView, visible: true, now: now) }
        rejects { _ = try state.observe(anchor, revision: openedRevision, actual: view, visible: false, now: now) }
        rejects { _ = try state.observe(anchor, revision: id(), actual: view, visible: true, now: now) }
        rejects { _ = try state.observe(anchor, revision: openedRevision, actual: nil, visible: true, now: now) }
        let readback = try state.observe(anchor, revision: openedRevision, actual: view, visible: true, now: now)
        precondition(readback.conversationId == conversation && readback.rendered && readback.visible)
        precondition(ConversationNavigationState.validDigest(readback.contentDigest))
        let output = try ConversationNavigationState.encode(readback)
        precondition(!output.contains("Retained notes") && !output.contains("messages"))
        state.reset()
        rejects { _ = try state.observe(anchor, revision: openedRevision, actual: view, visible: true, now: now) }
        let next = try state.prepare(conversationId: conversation, digest: digest, revision: revision, canNavigate: true, now: now)
        rejects { try state.consume(next, revision: revision, canNavigate: true, grantId: grant, grantExpiry: now + 60_000, now: now) }
        rejects { try state.check(next, revision: revision, canNavigate: true, now: now + 30_001) }
        let emptyJSON = "{\"conversation\":{\"id\":\"\(conversation)\",\"title\":\"Empty chat\",\"pinned\":false,\"archived\":false},\"messages\":[]}"
        let empty = try ConversationViewData.decode(emptyJSON, conversationId: conversation)
        precondition(empty.messages.isEmpty)
        rejects { _ = try ConversationViewData.decode(emptyJSON, conversationId: id()) }
        rejects { _ = try ConversationViewData.decode(emptyJSON.dropLast() + ",\"authority\":true}", conversationId: conversation) }
        let bounded = ConversationNavigationState()
        for _ in 0..<64 {
            _ = try bounded.prepare(conversationId: conversation, digest: digest, revision: revision, canNavigate: true, now: now)
        }
        rejects { _ = try bounded.prepare(conversationId: conversation, digest: digest, revision: revision, canNavigate: true, now: now) }
        _ = try bounded.prepare(conversationId: conversation, digest: digest, revision: revision, canNavigate: true, now: now + 30_001)
        var history = ConversationHistoryRequests()
        let first = history.begin(conversationId: conversation)
        let other = id(), second = history.begin(conversationId: other)
        precondition(!history.accept(requestId: first, conversationId: conversation, selectedId: other))
        precondition(history.accept(requestId: second, conversationId: other, selectedId: other))
        let third = history.begin(conversationId: conversation)
        precondition(first != third)
        precondition(!history.accept(requestId: first, conversationId: conversation, selectedId: conversation))
        history.reset()
        precondition(!history.accept(requestId: third, conversationId: conversation, selectedId: conversation))
        let fresh = history.begin(conversationId: conversation)
        precondition(history.accept(requestId: fresh, conversationId: conversation, selectedId: conversation), "An exact empty history response must be accepted")
        print("Conversation navigation: drafts, revision changes, replay, expiry, render/visibility, history correlation and empty chats passed")
    }
}
