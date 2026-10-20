import Foundation

enum SageBuildIdentity {
    static func feature(expectedID: String?) throws -> String? {
        // A raw Swift development executable has no packaged Info.plist.
        guard let expectedID else { return nil }
        guard expectedID.utf8.count == 64,
              expectedID.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) }) else {
            throw SageClientError.protocolError("The Sage package has an invalid build identity. Rebuild or reinstall it.")
        }
        return "runtime_build_v1." + expectedID
    }

    static func requireMatch(expectedFeature: String?, negotiated: [String]) throws {
        if let expectedFeature, !negotiated.contains(expectedFeature) {
            throw SageClientError.coreBuildMismatch
        }
    }
}
