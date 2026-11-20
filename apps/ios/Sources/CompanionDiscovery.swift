import Foundation
import Network

struct CompanionAddress: Hashable, Sendable {
    let ipv4: String
    let port: UInt16
}

enum CompanionDiscoveryError: LocalizedError {
    case unavailable, ambiguous

    var errorDescription: String? {
        switch self {
        case .unavailable:
            "The paired Mac was not found. Enable paired connections in Sage on your Mac."
        case .ambiguous:
            "More than one address was advertised for this Mac. Refresh and try again."
        }
    }
}

enum CompanionDiscovery {
    static func locate(_ mac: KnownMac, serviceType: String) async throws -> CompanionAddress {
        let browser = NWBrowser(
            for: .bonjourWithTXTRecord(type: serviceType, domain: "local."),
            using: .tcp
        )
        let (updates, result) = AsyncThrowingStream<CompanionAddress, any Error>.makeStream(
            bufferingPolicy: .bufferingOldest(1)
        )
        browser.browseResultsChangedHandler = { discoveries, _ in
            let addresses = Set(discoveries.compactMap { route($0, mac: mac, serviceType: serviceType) })
            if addresses.count > 1 {
                result.finish(throwing: CompanionDiscoveryError.ambiguous)
            } else if let selected = addresses.first {
                result.yield(selected)
                result.finish()
            }
        }
        browser.stateUpdateHandler = { state in
            if case .failed(let error) = state { result.finish(throwing: error) }
        }
        browser.start(queue: DispatchQueue(label: "sage.companion.discovery"))
        defer {
            browser.cancel()
            result.finish()
        }
        return try await withThrowingTaskGroup(of: CompanionAddress.self) { group in
            group.addTask {
                for try await address in updates { return address }
                throw CompanionDiscoveryError.unavailable
            }
            group.addTask {
                try await Task.sleep(for: .seconds(8))
                throw CompanionDiscoveryError.unavailable
            }
            defer { group.cancelAll() }
            if let address = try await group.next() { return address }
            throw CompanionDiscoveryError.unavailable
        }
    }

    private static func route(
        _ result: NWBrowser.Result, mac: KnownMac, serviceType: String
    ) -> CompanionAddress? {
        guard case let .service(name, type, _, _) = result.endpoint,
              name.caseInsensitiveCompare(mac.serviceName) == .orderedSame,
              type.trimmingCharacters(in: CharacterSet(charactersIn: ".")) == serviceType,
              case .bonjour(let txt) = result.metadata,
              let ipv4 = txt["ipv4"], ipv4.utf8.count <= 15,
              ipv4.utf8.allSatisfy({ $0 == 46 || (48...57).contains($0) }),
              let portText = txt["port"], portText.utf8.count <= 5,
              let port = UInt16(portText), port > 0 else { return nil }
        // Both address fields are untrusted hints. Rust verifies the private
        // endpoint and proves the stored identity before enabling sharing.
        return CompanionAddress(ipv4: ipv4, port: port)
    }
}
