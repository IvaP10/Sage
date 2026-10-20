import Foundation

@main
enum ProtectedHistorySmoke {
    static func main() {
        var state = ProtectedHistoryAccess()
        precondition(!state.isPending)
        let first = state.begin()!
        precondition(UUID(uuidString: first) != nil)
        precondition(state.isPending && state.begin() == nil)
        state.receivedSnapshot(storageLocked: true)
        precondition(state.requestID == first)
        state.failed(requestID: "different-request")
        precondition(state.requestID == first)
        state.failed(requestID: first)
        precondition(!state.isPending)
        let second = state.begin()!
        precondition(first != second)
        state.receivedSnapshot(storageLocked: false)
        precondition(!state.isPending)
        _ = state.begin()
        state.disconnected()
        precondition(!state.isPending)
        precondition(state.begin() != nil)
        print("Protected-history requests: single admission, matching errors, locked snapshots, successful unlock and disconnect recovery passed.")
    }
}
