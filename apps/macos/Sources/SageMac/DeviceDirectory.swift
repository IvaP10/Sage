import Foundation

struct SageDeviceRoute: Codable, Equatable {
    var kind: String
    var recipientHint: String?
    var peerID: String?
    enum CodingKeys: String, CodingKey {
        case kind, recipientHint = "recipient_hint", peerID = "peer_id"
    }
}

struct SageDeviceProfile: Codable, Identifiable, Equatable {
    var id: String?
    var deviceKind: String
    var name: String
    var route: SageDeviceRoute
    var defaultForSharing: Bool
    enum CodingKeys: String, CodingKey {
        case id, deviceKind = "device_kind", name, route, defaultForSharing = "default_for_sharing"
    }
}

struct SageDeviceDirectory: Decodable {
    var revision: UInt64
    var devices: [SageDeviceProfile]

    func defaultFor(_ kind: String) -> SageDeviceProfile? {
        let matches = devices.filter { $0.deviceKind == kind && $0.defaultForSharing }
        return matches.count == 1 ? matches[0] : nil
    }
}
