import Foundation
import Observation

struct PairingReview {
    let request: UUID
    let token: UUID
    let fingerprint: String
    let localFingerprint: String
    let code: String?
}

struct TransferReview {
    let offer: CompanionOffer
    var approved = false
    var status = ""
}

struct OutgoingShare {
    let request: UUID
    let link: String?
    var review: TransferReview?
}

struct ReceivedPage {
    let after: UUID?
    let next: UUID?
    let revision: String
    let items: [CompanionOffer]
    let total: Int64
}

struct LinkReview: Identifiable {
    let id: UUID
    let text: String
    let url: URL
}

struct ExportTicket: Identifiable {
    let id: UUID
    let url: URL
}

@MainActor
@Observable
final class CompanionModel {
    private(set) var status = ""
    private(set) var storageFailed = false
    private(set) var pairingRequest: UUID?
    private(set) var pairingReview: PairingReview?
    private(set) var knownMacs: [KnownMac]?
    private(set) var peer: String?
    private(set) var outgoing: OutgoingShare?
    private(set) var incoming: [CompanionOffer.ID: TransferReview] = [:]
    private(set) var page: ReceivedPage?
    private(set) var maximumFileBytes: Int64?
    private(set) var acceptsLinks = false
    private(set) var stopping = false
    var inspectedLink: LinkReview?
    var export: ExportTicket?

    @ObservationIgnored private var native: NativeBridge?
    @ObservationIgnored private var attemptedOpen = false
    @ObservationIgnored private var session: UUID?
    @ObservationIgnored private var serviceType: String?
    @ObservationIgnored private var reconnectLookup: Task<Void, Never>?
    @ObservationIgnored private var reconnectTarget: String?
    private var read: PendingRead?
    @ObservationIgnored private var exportReleases: Set<UUID> = []
    private var presentedExport: UUID?
    private var active = false
    private var storageReady = false

    private enum Read {
        case page(after: UUID?, revision: String?)
        case knownMacs
        case link(CompanionOffer)
        case export(CompanionOffer)
    }

    private struct PendingRead {
        let request: UUID
        let read: Read
    }

    var canPair: Bool { active && storageReady && peer == nil && pairingRequest == nil }
    var canSend: Bool {
        active && !stopping && outgoing == nil && (acceptsLinks || maximumFileBytes != nil)
    }
    var canRead: Bool { active && storageReady && read == nil && presentedExport == nil }
    var canStopWork: Bool { read != nil || (outgoing != nil && outgoing?.review == nil) }

    func run() async {
        defer {
            native?.stop()
            native = nil
            storageReady = false
            reconnectLookup?.cancel()
        }
        while !Task.isCancelled {
            if active && native == nil && !attemptedOpen {
                await openStorage()
            }
            if let native {
                drainEvents(native)
            }
            try? await Task.sleep(for: .milliseconds(100))
        }
    }

    func activate() {
        active = true
        if page == nil && native != nil {
            refreshInbox()
        }
    }

    func suspend(locked: Bool = false) {
        active = false
        stop()
        inspectedLink = nil
        if locked {
            let wasConnected = peer != nil
            export = nil
            presentedExport = nil
            exportReleases.removeAll()
            native = nil
            storageReady = false
            attemptedOpen = false
            page = nil
            knownMacs = nil
            clearSession()
            if wasConnected {
                status = "Phone locked. Check any pending delivery on the Mac."
            }
        }
    }

    func retryStorage() {
        attemptedOpen = false
        storageFailed = false
    }

    func pair(_ invitation: String) {
        guard canPair else { return }
        let value = invitation.trimmingCharacters(in: .whitespacesAndNewlines)
        guard value.hasPrefix("sage-direct:"), value.utf8.count <= 512 else {
            status = "Scan or paste a current Sage pairing code from your Mac."
            return
        }
        let request = UUID()
        if queue(.init(operation: .pair, request: request, invitation: value)) {
            pairingRequest = request
            status = "Checking the invitation…"
        }
    }

    func confirm(_ presented: PairingReview, approved: Bool) {
        guard active, presented.request == pairingRequest,
              pairingReview?.token == presented.token else { return }
        if queue(.init(operation: .confirm, request: presented.request,
                       review: presented.token, approved: approved)) {
            pairingReview = nil
            status = approved ? "Waiting for the Mac…" : "Declining pairing…"
        }
    }

    func loadKnownMacs() {
        guard canPair else { return }
        startRead(.knownMacs)
    }

    func reconnect(_ mac: KnownMac) {
        guard canPair, knownMacs?.contains(where: { $0.id == mac.id }) == true,
              let serviceType else { return }
        let request = UUID()
        pairingRequest = request
        reconnectTarget = mac.id
        status = "Looking for the paired Mac…"
        reconnectLookup = Task { [weak self] in
            do {
                let address = try await CompanionDiscovery.locate(mac, serviceType: serviceType)
                guard let self, !Task.isCancelled, self.active, self.pairingRequest == request else { return }
                self.reconnectLookup = nil
                if self.queue(.init(operation: .reconnect, request: request, peer: mac.id,
                                    ipv4: address.ipv4, port: address.port)) {
                    self.status = "Authenticating the paired Mac…"
                } else {
                    self.pairingRequest = nil
                    self.reconnectTarget = nil
                }
            } catch {
                guard let self, self.pairingRequest == request else { return }
                self.reconnectLookup = nil
                self.pairingRequest = nil
                self.reconnectTarget = nil
                self.status = error.localizedDescription
            }
        }
    }

    func stop() {
        let wasPending = pairingRequest != nil || read != nil
        reconnectLookup?.cancel()
        reconnectLookup = nil
        reconnectTarget = nil
        native?.stop()
        pairingRequest = nil
        pairingReview = nil
        read = nil
        if peer != nil {
            stopping = true
            status = "Disconnecting…"
        } else if wasPending {
            status = "Stopped."
        }
    }

    func report(_ detail: String) {
        status = detail
    }

    func prepareLink(_ value: String) {
        guard canSend, acceptsLinks, let session else { return }
        let link = value.trimmingCharacters(in: .whitespacesAndNewlines)
        guard link.utf8.count <= 8192, Self.reviewedURL(link) != nil else {
            status = "Enter an HTTPS link."
            return
        }
        let request = UUID()
        if queue(.init(operation: .prepareLink, request: request, session: session, link: link)) {
            outgoing = OutgoingShare(request: request, link: link)
            status = "Preparing the link…"
        }
    }

    func prepareFile(_ url: URL) async {
        guard canSend, maximumFileBytes != nil, let session, let native else { return }
        let request = UUID()
        outgoing = OutgoingShare(request: request, link: nil)
        status = "Opening the selected file…"
        let result = await Task.detached {
            Result {
                try FileSelection.prepare(url, native: native, session: session, request: request)
            }
        }.value
        guard outgoing?.request == request, self.session == session, !stopping else { return }
        if case .failure(let error) = result {
            outgoing = nil
            status = error.localizedDescription
        }
    }

    func send(_ offer: CompanionOffer) {
        guard active, !stopping, let session, outgoing?.review?.offer == offer,
              outgoing?.review?.approved == false else { return }
        if queue(.init(operation: .send, session: session, id: offer.id, digest: offer.digest)) {
            outgoing?.review?.approved = true
            outgoing?.review?.status = "Waiting for the receiver…"
        }
    }

    func receive(_ offer: CompanionOffer, approved: Bool) {
        guard active, !stopping, let session, incoming[offer.id]?.offer == offer,
              incoming[offer.id]?.approved == false else { return }
        if queue(.init(operation: .receive, session: session, approved: approved, id: offer.id,
                       digest: offer.digest)) {
            if approved {
                incoming[offer.id]?.approved = true
                incoming[offer.id]?.status = "Waiting for the file or link…"
            } else {
                incoming.removeValue(forKey: offer.id)
            }
        }
    }

    func cancel(_ offer: CompanionOffer) {
        guard active, !stopping, let session else { return }
        if queue(.init(operation: .cancel, session: session, id: offer.id)) {
            status = "Stopping the transfer…"
        }
    }

    func refreshInbox() {
        startRead(.page(after: nil, revision: nil))
    }

    func nextPage() {
        guard let page, let next = page.next else { return }
        startRead(.page(after: next, revision: page.revision))
    }

    func inspect(_ offer: CompanionOffer) {
        guard page?.items.contains(offer) == true else { return }
        startRead(offer.kind == .file ? .export(offer) : .link(offer))
    }

    func completeExport(_ id: UUID, saved: Bool) {
        guard id == presentedExport else { return }
        exportReleases.insert(id)
        presentedExport = nil
        export = nil
        status = saved ? "Files saved a copy." : "Export cancelled."
    }

    func dismissExport() {
        if let id = presentedExport {
            completeExport(id, saved: false)
        }
    }

    private func openStorage() async {
        attemptedOpen = true
        let result = await Task.detached { Result { try PrivateStorage.open() } }.value
        guard !Task.isCancelled, attemptedOpen else { return }
        switch result {
        case .success(let bridge):
            native = bridge
            storageReady = true
            if active { refreshInbox() }
        case .failure(let error):
            storageFailed = true
            status = error.localizedDescription
        }
    }

    private func drainEvents(_ native: NativeBridge) {
        do {
            for id in exportReleases {
                if native.submit(.init(operation: .releaseExport, request: id)) {
                    exportReleases.remove(id)
                }
            }
            for _ in 0..<32 {
                guard let event = try native.nextEvent() else { return }
                apply(event)
            }
        } catch {
            native.stop()
            self.native = nil
            storageReady = false
            storageFailed = true
            stop()
            clearSession()
            status = error.localizedDescription
        }
    }

    private func startRead(_ kind: Read) {
        guard canRead else { return }
        let request = UUID()
        let command: CompanionCommand
        switch kind {
        case .knownMacs:
            command = .init(operation: .knownPeers, request: request)
        case .page(let after, let revision):
            command = .init(operation: .inbox, request: request, after: after, revision: revision)
        case .link(let offer), .export(let offer):
            command = .init(operation: offer.kind == .file ? .stageExport : .readLink,
                            request: request, id: offer.id, digest: offer.digest)
        }
        if queue(command) {
            read = PendingRead(request: request, read: kind)
        }
    }

    private func queue(_ command: CompanionCommand) -> Bool {
        if native?.submit(command) == true { return true }
        status = "Sage could not queue that operation."
        return false
    }

    private func apply(_ event: CompanionEvent) {
        switch event.event {
        case .pairReview:
            guard active, let request = event.request, request == pairingRequest,
                  let review = event.review, let fingerprint = event.fingerprint,
                  let localFingerprint = event.localFingerprint else { return }
            pairingReview = PairingReview(request: request, token: review,
                                          fingerprint: fingerprint, localFingerprint: localFingerprint,
                                          code: event.code)
            status = ""
        case .paired, .reconnected:
            guard active, let request = event.request, request == pairingRequest,
                  let session = event.session, let peer = event.peer else { return }
            guard (event.event == .paired && reconnectTarget == nil)
                || (event.event == .reconnected && reconnectTarget == peer) else {
                stop()
                status = "The connection did not match the selected Mac."
                return
            }
            self.session = session
            self.peer = peer
            if event.event == .paired { knownMacs = nil }
            reconnectTarget = nil
            pairingRequest = nil
            pairingReview = nil
            status = "Connecting…"
        case .pairFailed:
            guard let request = event.request, request == pairingRequest else { return }
            pairingRequest = nil
            pairingReview = nil
            reconnectTarget = nil
            status = event.detail ?? "Pairing ended."
        case .connection:
            guard let session, session == event.session, peer == event.peer else { return }
            applyConnection(event)
        case .failure:
            applyFailure(event)
        case .inbox, .link, .export, .knownPeers:
            applyRead(event)
        }
    }

    private func applyFailure(_ event: CompanionEvent) {
        guard let request = event.request else { return }
        if request == pairingRequest {
            if pairingReview == nil { stop() }
        } else if request == read?.request {
            read = nil
        } else if request == outgoing?.request {
            outgoing = nil
        } else if request == outgoing?.review?.offer.id {
            outgoing?.review?.approved = false
        } else if let review = incoming[request] {
            incoming[request]?.approved = false
            incoming[review.offer.id]?.status = ""
        } else {
            return
        }
        status = event.detail ?? "The operation ended."
    }

    private func applyConnection(_ event: CompanionEvent) {
        switch event.phase {
        case .ready:
            guard !stopping else { return }
            maximumFileBytes = event.acceptsFiles == true ? event.maximumFileBytes : nil
            acceptsLinks = event.acceptsLinks == true
            status = "Connected"
        case .prepared:
            guard !stopping, let offer = event.offer, let request = event.request,
                  outgoing?.request == request else { return }
            outgoing?.review = TransferReview(offer: offer)
            status = ""
        case .incomingReview:
            guard !stopping, let offer = event.offer, offer.source == peer else { return }
            incoming[offer.id] = TransferReview(offer: offer)
        case .offered:
            guard let id = event.id, outgoing?.review?.offer.id == id else { return }
            outgoing?.review?.status = "Waiting for the receiver…"
        case .incomingAccepted:
            guard let id = event.id, incoming[id]?.approved == true else { return }
            incoming[id]?.status = "Receiving…"
        case .progress:
            showProgress(event)
        case .delivered:
            guard let review = outgoing?.review, review.approved,
                  event.id == review.offer.id, event.bytes == review.offer.bytes,
                  event.sha256 == review.offer.sha256 else { return }
            outgoing = nil
            status = "Mac verified receipt of \(review.offer.label)."
        case .received:
            guard let offer = event.offer, let review = incoming[offer.id], review.approved,
                  review.offer == offer else { return }
            incoming.removeValue(forKey: offer.id)
            status = "Received and verified \(offer.label)."
            if read == nil { refreshInbox() }
        case .rejected, .commandFailed:
            guard let id = event.id else { return }
            if id == outgoing?.request || id == outgoing?.review?.offer.id {
                outgoing = nil
            } else {
                incoming.removeValue(forKey: id)
            }
            status = event.detail ?? "Transfer ended."
        case .closing:
            stopping = true
        case .closed:
            let uncertain = event.uncertain?.isEmpty == false ||
                (event.cleanupVerified != true && outgoing?.review?.approved == true)
            clearSession()
            if uncertain {
                status = "Disconnected before the receiver confirmed delivery."
            } else if event.cleanupVerified != true {
                status = "Disconnected before cleanup was confirmed."
            } else {
                status = event.detail ?? "Disconnected"
            }
            if knownMacs == nil { loadKnownMacs() }
        case nil:
            break
        }
    }

    private func showProgress(_ event: CompanionEvent) {
        guard let id = event.id, let bytes = event.bytes, let total = event.total,
              total > 0, bytes >= 0, bytes <= total else { return }
        let progress = "\(bytes.formatted(.byteCount(style: .file))) of \(total.formatted(.byteCount(style: .file)))"
        if event.incoming == true, incoming[id]?.approved == true {
            incoming[id]?.status = progress
        } else if outgoing?.review?.offer.id == id, outgoing?.review?.approved == true {
            outgoing?.review?.status = progress
        }
    }

    private func clearSession() {
        session = nil
        peer = nil
        outgoing = nil
        incoming = [:]
        maximumFileBytes = nil
        acceptsLinks = false
        stopping = false
    }

    private func applyRead(_ event: CompanionEvent) {
        guard active, let pending = read, event.request == pending.request else {
            if event.event == .export, let request = event.request {
                exportReleases.insert(request)
            }
            return
        }
        read = nil
        switch (pending.read, event.event) {
        case (.knownMacs, .knownPeers):
            guard let peers = event.peers, let type = event.serviceType,
                  type == "_sage-companion._tcp" else { break }
            knownMacs = peers
            serviceType = type
            return
        case (.page(let after, let expected), .inbox):
            guard event.after == after, let revision = event.revision,
                  expected == nil || expected == revision,
                  let items = event.items, let total = event.total else { break }
            page = ReceivedPage(after: after, next: event.next, revision: revision,
                                items: items, total: total)
            if knownMacs == nil { loadKnownMacs() }
            return
        case (.link(let offer), .link):
            guard event.id == offer.id, event.digest == offer.digest,
                  let text = event.link, let url = Self.reviewedURL(text) else { break }
            inspectedLink = LinkReview(id: offer.id, text: text, url: url)
            return
        case (.export(let offer), .export):
            guard event.id == offer.id, event.digest == offer.digest,
                  let path = event.path else { break }
            presentedExport = pending.request
            export = ExportTicket(id: pending.request, url: URL(fileURLWithPath: path))
            return
        default:
            break
        }
        if event.event == .export { exportReleases.insert(pending.request) }
        status = "The item changed. Refresh the inbox and review it again."
    }

    private static func reviewedURL(_ link: String) -> URL? {
        guard !link.contains("\\"),
              !link.unicodeScalars.contains(where: { CharacterSet.whitespacesAndNewlines.contains($0) ||
                                                    CharacterSet.controlCharacters.contains($0) }),
              let parts = URLComponents(string: link),
              parts.scheme?.lowercased() == "https",
              let host = parts.host, !host.isEmpty,
              parts.user == nil, parts.password == nil else { return nil }
        return parts.url
    }
}
