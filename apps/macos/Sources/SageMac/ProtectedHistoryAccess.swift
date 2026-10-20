import Foundation

/// Tracks one local history load across startup, reconnect and manual retry.
/// A locked snapshot is not an acknowledgement of failure.
struct ProtectedHistoryAccess {
    private(set) var requestID: String?
    var isPending: Bool { requestID != nil }

    mutating func begin() -> String? {
        guard requestID == nil else { return nil }
        let identifier = UUID().uuidString.lowercased()
        requestID = identifier
        return identifier
    }

    mutating func receivedSnapshot(storageLocked: Bool) {
        if !storageLocked { requestID = nil }
    }

    mutating func failed(requestID: String) {
        if self.requestID == requestID { self.requestID = nil }
    }

    mutating func disconnected() { requestID = nil }
}
