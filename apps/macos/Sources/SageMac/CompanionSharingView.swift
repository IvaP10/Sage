import SwiftUI

struct CompanionSharingView: View {
    @Bindable var model: AppModel
    @Environment(\.openWindow) private var openWindow
    @State private var explicitSession: String?
    @State private var link = ""
    @State private var showReceived = false
    @State private var purgeCandidate: SageCompanionReceivedItem?

    private var sharing: SageCompanionSharingState { model.companionSharing }
    private var selected: SageCompanionSession? {
        if let explicitSession {
            return sharing.liveSessions.first { $0.id == explicitSession }
        }
        let defaults = model.deviceDirectory?.devices.filter(\.defaultForSharing) ?? []
        guard defaults.count == 1, let device = defaults.first,
              device.route.kind == "companion", let peerID = device.route.peerID else { return nil }
        return sharing.liveSessions.first { $0.peerID == peerID }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                Label("Share with paired device", systemImage: "laptopcomputer.and.iphone")
                    .font(.title2.weight(.semibold))
                Spacer()
                Button("Pair a device…") { openWindow(id: "peer-pairing") }
                Button("Refresh") {
                    model.loadCompanionSessions()
                    if showReceived { model.loadReceivedCompanionInbox() }
                }.disabled(!model.companionSharingAvailable || sharing.inboxBusy)
            }
            if model.companionReconnectAvailable {
                HStack {
                    Button(model.companionAvailability.enabled ? "Stop accepting connections" : "Allow paired connections",
                           action: model.toggleCompanionAvailability)
                    if !model.companionAvailability.status.isEmpty {
                        Text(model.companionAvailability.status).foregroundStyle(.secondary)
                    }
                }
                .font(.callout)
            }
            Picker("Sharing view", selection: $showReceived) {
                Text("Transfers").tag(false)
                Text("Received items").tag(true)
            }.pickerStyle(.segmented)
            if showReceived {
                inboxView
            } else {
            if sharing.liveSessions.isEmpty {
                ContentUnavailableView("No paired connection", systemImage: "antenna.radiowaves.left.and.right.slash",
                    description: Text("Pair and compare the code on both Sage devices to connect. Your saved device defaults are kept separately."))
            } else {
                Picker("Device", selection: Binding(get: { selected?.id ?? "" }, set: { explicitSession = $0 })) {
                    Text("Choose a connected device").tag("")
                    ForEach(sharing.liveSessions) { session in Text(deviceName(session.peerID)).tag(session.id) }
                }
                if let session = selected {
                    HStack {
                        Text(session.phase == "ready" ? "Connected" : session.phase.capitalized).foregroundStyle(.secondary)
                        Spacer()
                        Button("Disconnect") { model.disconnectCompanion(session.id) }
                    }
                    DisclosureGroup("Device fingerprint") {
                        Text(session.peerID).font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                    }
                    GroupBox("Prepare an item") {
                        VStack(alignment: .leading, spacing: 10) {
                            HStack {
                                Button("Choose file…") { model.chooseCompanionFile(sessionID: session.id) }
                                    .disabled(session.phase != "ready" || session.acceptsFiles != true || sharing.preparing(session.id))
                                Text("Review before sending").font(.caption).foregroundStyle(.secondary)
                            }
                            HStack {
                                TextField("HTTPS link", text: $link).textFieldStyle(.roundedBorder)
                                Button("Prepare link") { model.prepareCompanionLink(link, sessionID: session.id) }
                                    .disabled(session.phase != "ready" || session.acceptsLinks != true || sharing.preparing(session.id) || link.isEmpty || link.utf8.count > 8192)
                            }
                        }.padding(4)
                    }
                }
            }
            if !sharing.status.isEmpty { Text(sharing.status).font(.callout).foregroundStyle(.secondary).textSelection(.enabled) }
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 12) {
                    ForEach(sharing.transfers.reversed()) { transfer in transferView(transfer) }
                }
            }
            }
        }
        .padding(24)
        .frame(minWidth: 600, minHeight: 460)
        .preferredColorScheme(.dark)
        .disabled(model.terminatingForQuit)
        .onChange(of: showReceived) { _, showing in if showing && !sharing.inbox.loaded { model.loadReceivedCompanionInbox() } }
        .onChange(of: model.companionSharingAvailable, initial: true) { _, available in if available && showReceived { model.loadReceivedCompanionInbox() } }
        .alert(item: $purgeCandidate) { item in
            Alert(title: Text("Delete this received item permanently?"),
                  message: Text("\(item.offer.kind == "file" ? item.offer.displayName : "HTTPS link") · \(ByteCountFormatter.string(fromByteCount: Int64(item.offer.bytes), countStyle: .file))\n\nThis deletes Sage’s local inbox copy. Saved copies are kept. You cannot restore it."),
                  primaryButton: .destructive(Text("Delete permanently")) { model.purgeReceivedCompanionItem(item) },
                  secondaryButton: .cancel())
        }
    }

    private var inboxView: some View {
        VStack(alignment: .leading, spacing: 12) {
            Picker("Inbox", selection: Binding(get: { sharing.inbox.removed }, set: { model.loadReceivedCompanionInbox(removed: $0) })) {
                Text("Received").tag(false)
                Text("Recently Deleted").tag(true)
            }.pickerStyle(.segmented).disabled(sharing.inboxBusy || !model.companionSharingAvailable)
            HStack {
                Text(sharing.inbox.removed ? "Recently Deleted" : "Received items").font(.headline)
                Spacer()
                if sharing.inboxBusy { ProgressView().controlSize(.small) }
                if sharing.inbox.loaded {
                    Text("\(sharing.inbox.firstItemNumber)–\(sharing.inbox.lastItemNumber) of \(sharing.inbox.totalItems)").font(.caption).foregroundStyle(.secondary)
                }
            }
            Text(sharing.inbox.removed ? "Removed items stay restorable and use storage until you delete them permanently." : "Sage checks the content before you review a link or save a file copy.").font(.caption).foregroundStyle(.secondary)
            if !sharing.inboxNotice.isEmpty { Text(sharing.inboxNotice).font(.callout).foregroundStyle(.secondary) }
            if !sharing.status.isEmpty { Text(sharing.status).font(.callout).foregroundStyle(.secondary).textSelection(.enabled) }
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 12) {
                    if sharing.inbox.loaded && sharing.inbox.items.isEmpty {
                        ContentUnavailableView(sharing.inbox.removed ? "No removed items" : "No received items", systemImage: "tray", description: Text(sharing.inbox.removed ? "Items you remove from the inbox appear here until restored or deleted permanently." : "Files and links you receive through a paired Sage connection appear here."))
                    }
                    ForEach(sharing.inbox.items) { item in
                        GroupBox {
                            VStack(alignment: .leading, spacing: 8) {
                                Label(item.offer.kind == "file" ? item.offer.displayName : "HTTPS link", systemImage: item.offer.kind == "file" ? "doc" : "link").font(.headline)
                                Text("From \(deviceName(item.peerID)) · \(ByteCountFormatter.string(fromByteCount: Int64(item.offer.bytes), countStyle: .file))")
                                    .font(.caption).foregroundStyle(.secondary)
                                DisclosureGroup("Content details") {
                                    VStack(alignment: .leading) {
                                        Text("Device: \(item.peerID)")
                                        Text("SHA-256: \(item.offer.sha256)")
                                    }.font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                                }
                                if sharing.inbox.removed {
                                    HStack {
                                        Button("Restore") { model.restoreReceivedCompanionItem(item) }
                                        Button("Delete permanently…", role: .destructive) { purgeCandidate = item }
                                    }
                                } else if item.offer.kind == "https_link" {
                                    if let url = sharing.receivedLinks[item.id] {
                                        Text(verbatim: url.absoluteString).textSelection(.enabled)
                                        Button("Open link") { model.openReceivedCompanionLink(item) }
                                    } else {
                                        Button("Review link") { model.reviewReceivedCompanionLink(item) }
                                    }
                                } else {
                                    HStack {
                                        Button("Save a copy…") { model.saveReceivedCompanionFile(item) }
                                        if sharing.savedCopies[item.id] != nil { Button("Show saved copy") { model.showSavedCompanionCopy(item) } }
                                    }
                                }
                                if !sharing.inbox.removed { Button("Remove") { model.removeReceivedCompanionItem(item) } }
                            }.padding(4).disabled(sharing.accessing(item.id) || sharing.inboxBusy || !model.companionSharingAvailable)
                        }
                    }
                }
            }
            HStack {
                Text(ByteCountFormatter.string(fromByteCount: Int64(sharing.inbox.storedBytes), countStyle: .file) + (sharing.inbox.removed ? " in Recently Deleted" : " received"))
                    .font(.caption).foregroundStyle(.secondary)
                Spacer()
                Button("Previous") { model.loadReceivedCompanionInbox(.previous) }.disabled(!sharing.inbox.hasPrevious || sharing.inboxBusy || !model.companionSharingAvailable)
                Button("Next") { model.loadReceivedCompanionInbox(.next) }.disabled(sharing.inbox.nextAfter == nil || sharing.inboxBusy || !model.companionSharingAvailable)
            }
        }
    }

    @ViewBuilder
    private func transferView(_ transfer: SageCompanionTransfer) -> some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 8) {
                HStack(alignment: .top) {
                    Image(systemName: transfer.offer.kind == "file" ? "doc" : "link")
                    VStack(alignment: .leading, spacing: 3) {
                        Text(transfer.offer.kind == "file" ? transfer.offer.displayName : "HTTPS link").font(.headline)
                        Text("\(transfer.incoming ? "From" : "To") \(deviceName(transfer.peerID)) · \(ByteCountFormatter.string(fromByteCount: Int64(transfer.offer.bytes), countStyle: .file))")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    if !transfer.terminal {
                        Button("Stop") { model.cancelCompanionTransfer(transfer) }.disabled(transfer.phase == "cancel_requested")
                    }
                }
                Text(transfer.label).font(.callout).foregroundStyle(.secondary)
                if ["sending", "receiving"].contains(transfer.phase) {
                    ProgressView(value: Double(transfer.progress), total: Double(max(1, transfer.offer.bytes)))
                }
                DisclosureGroup("Content and recipient review") {
                    VStack(alignment: .leading, spacing: 5) {
                        Text("Device: \(transfer.peerID)")
                        Text("SHA-256: \(transfer.offer.sha256)")
                    }.font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                }
                if transfer.phase == "prepared" {
                    Button("Send reviewed item") { model.approveCompanionSend(transfer) }
                        .buttonStyle(.borderedProminent).disabled(transfer.offer.expired || sharing.sessions[transfer.sessionID]?.phase != "ready")
                } else if transfer.phase == "incoming_review" {
                    HStack {
                        Button("Decline") { model.reviewCompanionReceive(transfer, approved: false) }
                        Button("Receive this item") { model.reviewCompanionReceive(transfer, approved: true) }
                            .buttonStyle(.borderedProminent).disabled(transfer.offer.expired)
                    }
                } else if transfer.phase == "received" {
                    if transfer.offer.kind == "https_link" {
                        if let url = sharing.receivedLinks[transfer.id] {
                            Text(verbatim: url.absoluteString).textSelection(.enabled)
                            Button("Open link") { model.openReceivedCompanionLink(transfer) }.disabled(sharing.accessing(transfer.id))
                        } else {
                            Button("Review link") { model.reviewReceivedCompanionLink(transfer) }.disabled(sharing.accessing(transfer.id))
                        }
                    } else {
                        HStack {
                            Button("Save a copy…") { model.saveReceivedCompanionFile(transfer) }
                            if sharing.savedCopies[transfer.id] != nil {
                                Button("Show saved copy") { model.showSavedCompanionCopy(transfer) }
                            }
                        }
                    }
                }
            }.padding(4)
        }
    }

    private func deviceName(_ peerID: String) -> String {
        model.deviceDirectory?.devices.first(where: { $0.route.kind == "companion" && $0.route.peerID == peerID })?.name
            ?? "Paired device \(peerID.prefix(12))…"
    }
}
