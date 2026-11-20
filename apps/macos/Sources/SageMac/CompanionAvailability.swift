import dnssd
import Foundation
import Network
import Observation

@MainActor
@Observable
final class SageCompanionAvailability {
    private enum Phase {
        case idle
        case starting(UUID, cancelled: Bool)
        case listening(UUID)
        case stopping(UUID, detail: String?)
    }

    private var phase = Phase.idle
    private(set) var status = ""
    @ObservationIgnored private var stopRequest: UUID?
    @ObservationIgnored private let advertisement = CompanionAdvertisement()

    var enabled: Bool {
        if case .idle = phase { return false }
        return true
    }

    func begin() -> UUID? {
        guard !enabled else { return nil }
        let request = UUID()
        phase = .starting(request, cancelled: false)
        status = "Starting paired connections…"
        return request
    }

    func requestStop() -> UUID? {
        advertisement.stop()
        switch phase {
        case .listening(let id):
            phase = .stopping(id, detail: nil)
            status = "Stopping paired connections…"
            return id
        case .starting(let request, _):
            phase = .starting(request, cancelled: true)
            status = "Stopping paired connections…"
        case .idle, .stopping:
            break
        }
        return nil
    }

    func stoppingRequest() -> UUID {
        let request = UUID()
        stopRequest = request
        return request
    }

    @discardableResult
    func failed(request: String, detail: String) -> Bool {
        guard let request = UUID(uuidString: request) else { return false }
        if case .starting(let id, _) = phase, request == id {
            reset()
        } else if request == stopRequest {
            reset()
        } else {
            return false
        }
        status = detail
        return true
    }

    func reset() {
        advertisement.stop()
        phase = .idle
        stopRequest = nil
        status = ""
    }

    func consume(request: String, json: String, stop: @escaping (UUID) -> Void) throws -> Bool {
        let event = try JSONDecoder().decode(ListenerEvent.self, from: Data(json.utf8))
        switch event.phase {
        case "listener_started":
            guard case .starting(let expected, let cancelled) = phase,
                  UUID(uuidString: request) == expected else { return true }
            guard let id = event.listenerID else { throw ListenerEventError.invalid }
            phase = .listening(id)
            if cancelled {
                if let stopID = requestStop() { stop(stopID) }
                return true
            }
            guard let name = event.name, let address = event.ipv4,
                  let port = event.port, port > 0, let type = event.type, type == "_sage-companion._tcp",
                  name.hasPrefix("sage-"), name.utf8.count == 37 else {
                status = "The Mac’s listening address could not be verified."
                phase = .stopping(id, detail: status)
                stop(id)
                return true
            }
            status = "Publishing the Mac’s address…"
            do {
                try advertisement.start(name: name, type: type, address: address, port: port) {
                    [weak self] error in
                    guard let self, case .listening(let current) = self.phase, current == id else { return }
                    if let error {
                        self.advertisementFailed(id, error: error, stop: stop)
                    } else {
                        self.status = "Paired devices can connect on this network."
                    }
                }
            } catch {
                advertisementFailed(id, error: error, stop: stop)
            }
            return true
        case "listener_stopped":
            if case .listening(let id) = phase, id == event.listenerID {
                reset()
                status = event.detail ?? ""
            } else if case .stopping(let id, let detail) = phase, id == event.listenerID {
                reset()
                status = event.detail ?? detail ?? ""
            }
            return true
        default:
            return false
        }
    }

    private func advertisementFailed(_ id: UUID, error: Error, stop: (UUID) -> Void) {
        advertisement.stop()
        status = error.localizedDescription
        phase = .stopping(id, detail: status)
        stop(id)
    }
}

private struct ListenerEvent: Decodable {
    let phase: String
    let listenerID: UUID?
    let name: String?
    let type: String?
    let ipv4: String?
    let port: UInt16?
    let detail: String?

    enum CodingKeys: String, CodingKey {
        case phase, ipv4, port, detail
        case listenerID = "listener_id"
        case name = "service_name"
        case type = "service_type"
    }
}

private enum ListenerEventError: Error {
    case invalid
}

@MainActor
final class CompanionAdvertisement {
    private var registration: Registration?
    private var completion: ((Error?) -> Void)?

    func start(name: String, type: String, address: String, port: UInt16,
               completion: @escaping (Error?) -> Void) throws {
        stop()
        let txt = NWTXTRecord(["ipv4": address, "port": String(port)]).data
        var reference: DNSServiceRef?
        let status = txt.withUnsafeBytes { bytes in
            DNSServiceRegister(
                &reference, DNSServiceFlags(kDNSServiceFlagsNoAutoRename),
                0, name, type, "local.", nil, port.bigEndian,
                UInt16(bytes.count), bytes.baseAddress, Self.reply,
                Unmanaged.passUnretained(self).toOpaque()
            )
        }
        guard status == kDNSServiceErr_NoError, let reference else {
            throw AdvertisementError.registration(status)
        }
        let registered = Registration(reference)
        let queued = DNSServiceSetDispatchQueue(reference, DispatchQueue.main)
        guard queued == kDNSServiceErr_NoError else { throw AdvertisementError.registration(queued) }
        registration = registered
        self.completion = completion
    }

    func stop() {
        completion = nil
        registration = nil
    }

    nonisolated private static let reply: DNSServiceRegisterReply = { reference, _, status, _, _, _, context in
        guard let reference, let context else { return }
        let publisher = Unmanaged<CompanionAdvertisement>.fromOpaque(context).takeUnretainedValue()
        let address = UInt(bitPattern: reference)
        MainActor.assumeIsolated {
            guard let current = publisher.registration?.reference,
                  UInt(bitPattern: current) == address else { return }
            publisher.completion?(status == kDNSServiceErr_NoError ? nil : AdvertisementError.registration(status))
        }
    }

    private final class Registration {
        let reference: DNSServiceRef
        init(_ reference: DNSServiceRef) { self.reference = reference }
        deinit { DNSServiceRefDeallocate(reference) }
    }

    private enum AdvertisementError: LocalizedError {
        case registration(DNSServiceErrorType)

        var errorDescription: String? {
            switch self {
            case .registration(let code): "Sage could not advertise on the local network (Bonjour error \(code))."
            }
        }
    }
}
