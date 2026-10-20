import CryptoKit
import Foundation

struct SetupSubmissionIdentity: Codable, Equatable, Sendable {
    let id: String
    let digest: String

    init?(id: String, digest: String) {
        guard let uuid = UUID(uuidString: id), uuid.uuidString.lowercased() == id,
              id.split(separator: "-").dropFirst(2).first?.first == "4",
              digest.utf8.count == 64,
              digest.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) }) else { return nil }
        self.id = id; self.digest = digest
    }

    static func digest(_ payload: Data) -> String {
        var hash = SHA256()
        hash.update(data: Data("sage:interactive-submit:v1\0".utf8))
        hash.update(data: payload)
        return hash.finalize().map { String(format: "%02x", $0) }.joined()
    }
}

/// Only request identities and content hashes are persisted. Surviving checks
/// become cancellations after a restart; their original payload is never replayed.
struct SetupSubmissionOutbox {
    private let defaults: UserDefaults
    private let key: String
    private(set) var entries: [SetupSubmissionIdentity] = []
    private(set) var cancelled: Set<String> = []
    private(set) var readable = true
    var canStage: Bool { readable && entries.count < 16 }
    var pending: [SetupSubmissionIdentity] { entries.filter { cancelled.contains($0.id) } }

    init(defaults: UserDefaults, key: String) {
        self.defaults = defaults; self.key = key
        guard let data = defaults.data(forKey: key) else { return }
        guard data.count <= 4_096,
              let decoded = try? JSONDecoder().decode([SetupSubmissionIdentity].self, from: data),
              decoded.count <= 16, Set(decoded.map(\.id)).count == decoded.count,
              decoded.allSatisfy({ SetupSubmissionIdentity(id: $0.id, digest: $0.digest) != nil }) else {
            readable = false
            return
        }
        entries = decoded
        cancelled = Set(decoded.map(\.id))
    }

    mutating func stage(_ identity: SetupSubmissionIdentity) -> Bool {
        if let prior = entries.first(where: { $0.id == identity.id }) { return prior == identity }
        guard canStage else { return false }
        entries.append(identity)
        guard save() else { entries.removeLast(); readable = false; return false }
        return true
    }

    mutating func cancel(_ id: String) {
        if entries.contains(where: { $0.id == id }) { cancelled.insert(id) }
    }

    mutating func complete(_ id: String) {
        entries.removeAll { $0.id == id }
        cancelled.remove(id)
        if !save() { readable = false }
    }

    mutating func acknowledge(id: String, digest: String) -> Bool {
        guard pending.contains(where: { $0.id == id && $0.digest == digest }) else { return false }
        complete(id)
        return true
    }

    private func save() -> Bool {
        guard let data = try? JSONEncoder().encode(entries) else { return false }
        defaults.set(data, forKey: key)
        // Flush before the SubmitTask can be transmitted. A crash must retain
        // enough information to fence a possibly accepted check on reconnect.
        return defaults.synchronize()
    }
}
