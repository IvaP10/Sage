import AVFoundation
import SwiftUI
import UniformTypeIdentifiers
import UIKit
import VisionKit

@main
struct SageCompanionApp: App {
    var body: some Scene {
        WindowGroup { CompanionHome() }
    }
}

private struct CompanionHome: View {
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.openURL) private var openURL
    @State private var model = CompanionModel()
    @State private var invitation = ""
    @State private var link = ""
    @State private var scanner = false
    @State private var picker = false

    var body: some View {
        @Bindable var model = model
        NavigationStack {
            List {
                connectionSection
                if model.canSend || model.outgoing != nil {
                    sendSection
                }
                if !model.incoming.isEmpty {
                    incomingSection
                }
                inboxSection
                if !model.status.isEmpty {
                    Text(verbatim: model.status)
                        .foregroundStyle(.secondary)
                }
            }
            .navigationTitle("Sage")
            .toolbar {
                if model.canStopWork && !model.stopping {
                    Button("Stop", action: model.stop)
                }
            }
        }
        .task { await model.run() }
        .onChange(of: scenePhase, initial: true) { _, phase in
            if phase == .active && UIApplication.shared.isProtectedDataAvailable {
                model.activate()
            } else if phase == .background {
                scanner = false
                invitation = ""
                link = ""
                model.suspend()
            }
        }
        .onReceive(NotificationCenter.default.publisher(
            for: UIApplication.protectedDataWillBecomeUnavailableNotification
        )) { _ in
            scanner = false
            invitation = ""
            link = ""
            model.suspend(locked: true)
        }
        .onReceive(NotificationCenter.default.publisher(
            for: UIApplication.protectedDataDidBecomeAvailableNotification
        )) { _ in
            if scenePhase == .active { model.activate() }
        }
        .sheet(isPresented: $scanner) {
            NavigationStack {
                InvitationScanner { result in
                    scanner = false
                    switch result {
                    case .success(let payload): model.pair(payload)
                    case .failure:
                        model.report("The camera is unavailable. You can paste an invitation.")
                    }
                }
                .navigationTitle("Scan invitation")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Cancel") { scanner = false }
                    }
                }
            }
        }
        .fileImporter(isPresented: $picker, allowedContentTypes: [.data]) { result in
            switch result {
            case .success(let url):
                Task { await model.prepareFile(url) }
            case .failure(let error):
                model.report(error.localizedDescription)
            }
        }
        .sheet(item: $model.inspectedLink) { review in
            NavigationStack {
                List {
                    Text(verbatim: review.text)
                        .textSelection(.enabled)
                    Button("Open in browser") {
                        model.inspectedLink = nil
                        openURL(review.url) { accepted in
                            if !accepted { model.report("iOS could not open this link.") }
                        }
                    }
                }
                .navigationTitle("Received link")
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Close") { model.inspectedLink = nil }
                    }
                }
            }
        }
        .sheet(item: $model.export, onDismiss: model.dismissExport) { ticket in
            FilesExportPicker(url: ticket.url) { saved in
                model.completeExport(ticket.id, saved: saved)
            }
        }
        .overlay {
            if scenePhase != .active {
                Color(uiColor: .systemBackground).ignoresSafeArea()
                    .accessibilityHidden(true)
            }
        }
    }

    private var connectionSection: some View {
        Section("Mac connection") {
            if let peer = model.peer {
                LabeledContent("Mac fingerprint") { fingerprint(peer) }
                Button("Disconnect", role: .destructive) { model.stop() }
                    .disabled(model.stopping)
            } else if let review = model.pairingReview {
                LabeledContent("Mac fingerprint") { fingerprint(review.fingerprint) }
                if let code = review.code {
                    LabeledContent("This iPhone’s fingerprint") { fingerprint(review.localFingerprint) }
                    Text(verbatim: code)
                        .font(.headline.monospaced())
                    Text("Compare this code with the one on your Mac.")
                        .foregroundStyle(.secondary)
                    Button("Codes match") { model.confirm(review, approved: true) }
                } else {
                    Text("Compare this fingerprint with the identity shown on your Mac.")
                        .foregroundStyle(.secondary)
                    Button("Confirm fingerprint") { model.confirm(review, approved: true) }
                }
                Button("Decline", role: .cancel) { model.confirm(review, approved: false) }
            } else if model.pairingRequest != nil {
                Button("Cancel pairing", role: .cancel) { model.stop() }
            } else if model.storageFailed {
                Button("Retry storage") { model.retryStorage() }
            } else if model.canPair {
                if let known = model.knownMacs {
                    ForEach(known) { mac in
                        Button { model.reconnect(mac) } label: {
                            LabeledContent("Reconnect to Mac") {
                                fingerprint(mac.fingerprint)
                            }
                        }
                    }
                    if known.isEmpty {
                        Text("No paired Macs").foregroundStyle(.secondary)
                    }
                }
                if model.knownMacs == nil {
                    Button("Load paired Macs", systemImage: "link", action: model.loadKnownMacs)
                        .disabled(!model.canRead)
                }
                Button("Scan QR invitation", systemImage: "qrcode.viewfinder") {
                    Task { await scan() }
                }
                DisclosureGroup("Paste an invitation") {
                    SecureField("Pairing code", text: $invitation)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    Button("Review invitation") {
                        let value = invitation
                        invitation = ""
                        model.pair(value)
                    }
                    .disabled(invitation.isEmpty)
                }
                Text("On your Mac, open File → Share with paired device → Pair a device. Keep Sage open on both devices.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            } else {
                ProgressView("Opening private storage…")
            }
        }
    }

    private var sendSection: some View {
        Section("Send to Mac") {
            if let outgoing = model.outgoing {
                if let review = outgoing.review {
                    offerDetails(review.offer)
                    if let link = outgoing.link {
                        Text(verbatim: link).font(.footnote)
                    }
                    if review.approved {
                        Text(verbatim: review.status).foregroundStyle(.secondary)
                    } else {
                        Button("Send to this Mac") { model.send(review.offer) }
                            .disabled(model.stopping)
                    }
                    Button(review.approved ? "Stop sending" : "Discard",
                           role: .destructive) { model.cancel(review.offer) }
                        .disabled(model.stopping)
                } else {
                    ProgressView("Preparing for review…")
                }
            } else {
                if let limit = model.maximumFileBytes {
                    Button("Choose file", systemImage: "document") { picker = true }
                    Text("Up to \(limit.formatted(.byteCount(style: .file)))")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                if model.acceptsLinks {
                    TextField("HTTPS link", text: $link)
                        .keyboardType(.URL)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                    Button("Review link") {
                        let value = link
                        link = ""
                        model.prepareLink(value)
                    }
                    .disabled(link.isEmpty)
                }
            }
        }
    }

    private var incomingSection: some View {
        Section("Incoming requests") {
            ForEach(model.incoming.values.sorted { $0.offer.expires < $1.offer.expires }, id: \.offer.id) { row in
                offerDetails(row.offer)
                if row.approved {
                    Text(verbatim: row.status).foregroundStyle(.secondary)
                    Button("Stop receiving", role: .destructive) { model.cancel(row.offer) }
                        .disabled(model.stopping)
                } else {
                    Button("Accept from this Mac") { model.receive(row.offer, approved: true) }
                        .disabled(model.stopping)
                    Button("Decline", role: .cancel) { model.receive(row.offer, approved: false) }
                        .disabled(model.stopping)
                }
            }
        }
    }

    private var inboxSection: some View {
        Section("Received") {
            if let page = model.page {
                if page.total == 0 {
                    Text("No items received").foregroundStyle(.secondary)
                }
                ForEach(page.items) { offer in
                    VStack(alignment: .leading, spacing: 5) {
                        Text(verbatim: offer.label)
                        Text(offer.bytes, format: .byteCount(style: .file))
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                        Button(offer.kind == .file ? "Export copy…" : "Review link") {
                            model.inspect(offer)
                        }
                        .disabled(!model.canRead)
                    }
                }
                if page.next != nil {
                    Button("Next page", action: model.nextPage).disabled(!model.canRead)
                }
            }
            Button(model.page?.after == nil ? "Refresh" : "First page",
                   action: model.refreshInbox)
                .disabled(!model.canRead)
        }
    }

    private func offerDetails(_ offer: CompanionOffer) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(verbatim: offer.label)
            Text(offer.bytes, format: .byteCount(style: .file))
                .font(.footnote)
                .foregroundStyle(.secondary)
            DisclosureGroup("SHA-256") { fingerprint(offer.sha256) }
        }
    }

    private func fingerprint(_ text: String) -> some View {
        Text(verbatim: text)
            .font(.footnote.monospaced())
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
    }

    private func scan() async {
        guard model.canPair, DataScannerViewController.isSupported else {
            model.report("This iPhone can pair by pasting an invitation.")
            return
        }
        let allowed = await AVCaptureDevice.requestAccess(for: .video)
        guard allowed, DataScannerViewController.isAvailable else {
            model.report("Allow camera access in Settings or paste an invitation.")
            return
        }
        if model.canPair { scanner = true }
    }
}
