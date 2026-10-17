import AppKit
import CoreImage
import CoreImage.CIFilterBuiltins
import SwiftUI

@main
struct SageApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @State private var model = AppModel()
    @Environment(\.openWindow) private var openWindow

    var body: some Scene {
        WindowGroup("Sage", id: "main") {
            MainView(model: model)
                .frame(minWidth: 920, minHeight: 640)
                .preferredColorScheme(.dark)
                .tint(SageTheme.accent)
                .task {
                    appDelegate.model = model
                    appDelegate.configureCompanion(model: model) {
                        openWindow(id: "main")
                        NSApplication.shared.activate(ignoringOtherApps: true)
                    }
                    await model.start()
                }
        }
        .windowStyle(.hiddenTitleBar)
        .defaultSize(width: 1_120, height: 760)

        Window("Pair Sage devices", id: "peer-pairing") {
            PeerPairingWindow(model: model)
                .frame(minWidth: 520, minHeight: 620)
                .preferredColorScheme(.dark)
                .tint(SageTheme.accent)
                .task { await model.start() }
        }
        .defaultSize(width: 620, height: 700)
        .commands {
            CommandGroup(after: .newItem) {
                Button("New chat") {
                    model.newTask()
                }
                .keyboardShortcut("n", modifiers: [.command])
                Button("Voice input") {
                    model.toggleVoiceInput()
                }
                Button("Open companion") {
                    appDelegate.toggleCompanion()
                }
            }
        }

        MenuBarExtra {
            Button("Open companion") {
                appDelegate.toggleCompanion()
            }
            Button("Open Sage") {
                NSApplication.shared.activate(ignoringOtherApps: true)
            }
            Button("New chat") {
                NSApplication.shared.activate(ignoringOtherApps: true)
                model.newTask()
            }
            Button(model.worldModelBusy ? "Discovering current app…" : "Discover current app") {
                model.discoverCurrentApplication()
            }
            .disabled(model.worldModelBusy || model.learningSessionID != nil)
            Button("Browser discovery (awaiting live acceptance)") {
                model.discoverPairedBrowser()
            }
            .disabled(true)
            .help("Browser discovery stays unavailable until the exact paired-tab flow passes live Chrome acceptance.")
            Button(model.worldModelBusy ? "Discovering local renderers…" : "Discover local media renderers") {
                model.discoverLocalMediaRenderers()
            }
            .disabled(model.worldModelBusy || model.learningSessionID != nil)
            .help("A passive private-LAN scan reads UPnP descriptions only. Devices remain untrusted and receive no control commands.")
            Button(model.peerDiscoveryBusy ? "Searching for Sage devices…" : "Discover Sage devices") {
                model.discoverSagePeers()
            }
            .disabled(model.worldModelBusy || !model.sagePeerDiscoveryAvailable)
            .help("Reads signed one-hop LAN announcements. Discovery does not trust or authorize a device.")
            Button("Pair Sage devices…") {
                openWindow(id: "peer-pairing")
                NSApplication.shared.activate(ignoringOtherApps: true)
            }
            .disabled(!model.sagePeerPairingAvailable)
            if !model.sagePeerCandidates.isEmpty {
                Section("Unpaired Sage devices") {
                    Text("A signed announcement proves possession of a device key only. These candidates are not trusted and have no access.")
                    ForEach(model.sagePeerCandidates) { candidate in
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Peer \(candidate.shortID)…")
                            Text(candidate.pairingAddress)
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            Text("Discovery expires \(Date(timeIntervalSince1970: Double(candidate.expiresAtUnixMs) / 1_000), style: .relative)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                }
            }
            if !model.upnpRendererCandidates.isEmpty {
                Section("Unpaired renderer candidates") {
                    Text("Passive discovery only. These devices are not trusted and cannot be controlled.")
                    ForEach(model.upnpRendererCandidates) { candidate in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(candidate.friendlyName)
                            Text("\(candidate.manufacturer ?? "Unknown maker") · \(candidate.modelName ?? candidate.deviceType) · \(candidate.source)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                            if let state = model.upnpRendererTransportStates[candidate.id] {
                                Text("Reported playback: \(state)")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                            if let formats = model.upnpRendererProtocolSummaries[candidate.id] {
                                Text("Advertised receiver formats: \(formats)")
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                            }
                            Button("Read playback state") {
                                model.observeRendererTransport(candidate)
                            }
                            .disabled(model.worldModelBusy || model.learningSessionID != nil)
                            .help("Revalidates the discovered renderer and requests read-only AVTransport state. The response remains untrusted.")
                            if candidate.connectionManagerServiceType != nil {
                                Button("Read receiver formats") {
                                    model.observeRendererProtocolInfo(candidate)
                                }
                                .disabled(model.worldModelBusy || model.learningSessionID != nil)
                                .help("Revalidates the renderer and reads its advertised ConnectionManager formats. This does not pair, stream, or control playback.")
                            }
                        }
                    }
                }
            }
            if !model.controllerDrafts.isEmpty {
                Section("Controller drafts") {
                    Text("Review only checks the saved steps against the current app. Run once starts a task with fresh approval for each effect.")
                    ForEach(model.controllerDrafts) { draft in
                        Button("\(draft.systemLabel) · \(draft.stepCount) steps · \(draft.status)") {
                            openWindow(id: "main")
                            NSApplication.shared.activate(ignoringOtherApps: true)
                            model.inspectControllerDraft(draft)
                        }
                        .disabled(model.worldModelBusy || model.pendingDecision != nil)
                    }
                }
            }
            if !model.learningCandidates.isEmpty, model.learningSessionID == nil {
                Section("Learning inbox") {
                    Text("Sage found controls that may support a reversible test in \(model.learningCandidates[0].systemLabel). Nothing has been activated.")
                    Text("Approval covers only the named control, for up to 20 probes or 10 minutes. Each probe must restore and verify its original value.")
                    ForEach(model.learningCandidates) { candidate in
                        Button("Approve reversible test: \(candidate.label)") {
                            model.approveLearningCandidate(candidate)
                        }
                        .disabled(model.worldModelBusy)
                    }
                }
            }
            if let candidate = model.learningApprovedCandidate,
               model.learningSessionID != nil {
                Section("Approved learning session") {
                    Text("\(candidate.systemLabel) • \(candidate.label) (\(candidate.role))")
                    if let expiresAt = model.learningExpiresAt {
                        Text("Expires \(expiresAt, style: .relative). Stop, lock, or adapter disconnect ends this session.")
                    } else {
                        Text("This approval is limited to the named control and will expire within 10 minutes. Stop, lock, or adapter disconnect ends it.")
                    }
                    Button(model.worldModelBusy ? "Probe settling…" : "Run one reversible test") {
                        model.runApprovedLearningProbe()
                    }
                    .disabled(model.worldModelBusy)
                    Button("Stop and revoke learning approval") {
                        model.stopLearningSession()
                    }
                    .disabled(model.worldModelBusy)
                }
            }
            if !model.worldModelStatus.isEmpty {
                Text(model.worldModelStatus)
                    .lineLimit(3)
            }
            Divider()
            Button("Quit Sage") {
                NSApplication.shared.terminate(nil)
            }
        } label: {
            SageMenuBarIcon(hasLearningRequests: !model.learningCandidates.isEmpty && model.learningSessionID == nil)
                .accessibilityLabel(model.learningCandidates.isEmpty ? "Sage" : "Sage, \(model.learningCandidates.count) learning requests")
        }
    }
}

private struct PeerPairingWindow: View {
    @Bindable var model: AppModel
    @State private var showQRScanner = false
    @State private var scannerStatus = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("Pair Sage devices")
                .font(.title2.weight(.semibold))
            Text("Pairing stores the other device’s identity. It does not grant access to files, sensors, jobs, or controls.")
                .foregroundStyle(.secondary)

            HStack {
                Button(model.peerPairingBusy && model.peerPairingInvitation == nil
                       ? "Preparing invitation…"
                       : "Create QR invitation") {
                    model.createSagePeerInvitation()
                }
                .disabled(!model.sagePeerPairingAvailable || model.peerPairingBusy)
                if model.peerPairingBusy {
                    Button("Cancel pairing") { model.cancelSagePeerPairing() }
                        .disabled(model.currentPeerPairingOperationID == nil)
                }
            }

            if let invitation = model.peerPairingInvitation {
                GroupBox("Scan on the other Sage device") {
                    HStack(alignment: .top, spacing: 14) {
                        if let image = PeerQRCode.image(for: invitation.qrPayload) {
                            Image(nsImage: image)
                                .interpolation(.none)
                                .resizable()
                                .frame(width: 180, height: 180)
                                .accessibilityLabel("Short-lived Sage pairing QR code")
                        } else {
                            Text("Could not render the QR code.")
                                .foregroundStyle(.red)
                        }
                        VStack(alignment: .leading, spacing: 8) {
                            Text("Expires \(Date(timeIntervalSince1970: Double(invitation.expiresAtUnixMs) / 1_000), style: .relative)")
                            Button("Copy invitation payload") {
                                NSPasteboard.general.clearContents()
                                NSPasteboard.general.setString(invitation.qrPayload, forType: .string)
                            }
                            .help("Copies the temporary QR contents. Anyone holding it can attempt pairing until it expires.")
                            Text("Both devices must compare the same six-word code before trust is stored.")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .padding(.vertical, 4)
                }
            }

            GroupBox("Join an invitation") {
                VStack(alignment: .leading, spacing: 10) {
                    Text("First discover devices, then select the peer showing the QR invitation.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    if model.sagePeerCandidates.isEmpty {
                        Text("No current signed peer candidates. Run discovery from the menu bar first.")
                            .foregroundStyle(.secondary)
                    } else {
                        ForEach(model.sagePeerCandidates) { candidate in
                            HStack {
                                Image(systemName: model.selectedPeerCandidateID == candidate.id
                                      ? "checkmark.circle.fill" : "circle")
                                Text("Peer \(candidate.shortID)…")
                                    .font(.system(.body, design: .monospaced))
                                Text(candidate.pairingAddress)
                                    .font(.caption)
                                    .foregroundStyle(.secondary)
                                Spacer()
                                Button("Select") { model.selectedPeerCandidateID = candidate.id }
                                    .disabled(model.peerPairingBusy)
                            }
                        }
                    }
                    SecureField("Paste the other device’s QR payload", text: $model.peerPairingQRInput)
                        .textFieldStyle(.roundedBorder)
                        .disabled(model.peerPairingBusy)
                    Button("Scan QR with camera") { showQRScanner = true }
                        .disabled(model.peerPairingBusy)
                    if !scannerStatus.isEmpty {
                        Text(scannerStatus)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    Button("Connect and verify") { model.joinSagePeerInvitation() }
                        .disabled(!model.sagePeerPairingAvailable || model.peerPairingBusy
                                  || model.selectedPeerCandidateID == nil
                                  || model.peerPairingQRInput.isEmpty)
                    Text("The scanned invitation’s signing identity must match the selected fresh discovery candidate.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }

            if let confirmation = model.peerPairingConfirmation {
                GroupBox("Confirm this device") {
                    VStack(alignment: .leading, spacing: 10) {
                        Text(confirmation.phase == "confirm_code"
                             ? "Compare the code shown here with the other Sage device. Approve only if every word matches."
                             : "Verify this full signing fingerprint against the invitation owner before continuing.")
                        Text(confirmation.peerID)
                            .font(.system(.caption, design: .monospaced))
                            .textSelection(.enabled)
                            .accessibilityLabel("Peer signing fingerprint")
                        if !confirmation.authenticationCode.isEmpty {
                            Text(confirmation.authenticationCode)
                                .font(.system(.title3, design: .monospaced).weight(.semibold))
                                .textSelection(.enabled)
                                .accessibilityLabel("Peer comparison code")
                        }
                        HStack {
                            Button(confirmation.phase == "confirm_code"
                                   ? "Code matches; trust peer"
                                   : "Fingerprint matches; continue") {
                                model.resolveSagePeerConfirmation(confirmation, approved: true)
                            }
                            Button("Deny") {
                                model.resolveSagePeerConfirmation(confirmation, approved: false)
                            }
                        }
                    }
                }
            }

            Text(model.peerPairingStatus.isEmpty
                 ? "Pairing requires an explicit confirmation on both devices."
                 : model.peerPairingStatus)
                .font(.callout)
                .textSelection(.enabled)
                .accessibilityAddTraits(.updatesFrequently)
            Spacer(minLength: 0)
        }
        .padding(22)
        .sheet(isPresented: $showQRScanner) {
            VStack(alignment: .leading, spacing: 12) {
                Text("Scan Sage invitation")
                    .font(.headline)
                PeerQRScanner(
                    onCode: { payload in
                        model.peerPairingQRInput = payload
                        scannerStatus = "Invitation scanned. Select its signed peer candidate, then connect."
                        showQRScanner = false
                    },
                    onStatus: { scannerStatus = $0 }
                )
                .frame(minWidth: 460, minHeight: 360)
                Button("Close scanner") { showQRScanner = false }
            }
            .padding(18)
            .frame(minWidth: 500, minHeight: 450)
        }
    }
}

private enum PeerQRCode {
    static func image(for payload: String) -> NSImage? {
        guard !payload.isEmpty, payload.utf8.count <= 512 else { return nil }
        let filter = CIFilter.qrCodeGenerator()
        filter.message = Data(payload.utf8)
        filter.correctionLevel = "M"
        guard let output = filter.outputImage?.transformed(by: CGAffineTransform(scaleX: 7, y: 7)),
              let cgImage = CIContext().createCGImage(output, from: output.extent) else { return nil }
        return NSImage(cgImage: cgImage, size: NSSize(width: cgImage.width, height: cgImage.height))
    }
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    weak var model: AppModel?
    private let globalShortcutController = GlobalShortcutController()
    private let globalDictationShortcutController = GlobalShortcutController(signature: 0x53444943)
    private var companionOverlayController: CompanionOverlayController?

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApplication.shared.setActivationPolicy(.regular)
    }

    func configureCompanion(model: AppModel, openMainWindow: @escaping @MainActor () -> Void) {
        self.model = model
        if companionOverlayController == nil {
            companionOverlayController = CompanionOverlayController(
                model: model,
                openMainWindow: openMainWindow
            )
        }
        model.onCompanionShortcutPreferenceChange = { [weak self] preference in
            self?.registerCompanionShortcut(preference: preference)
        }
        model.onDictationShortcutPreferenceChange = { [weak self] preference in
            self?.registerDictationShortcut(preference: preference)
        }
        registerCompanionShortcut(preference: model.companionShortcutPreference)
        registerDictationShortcut(preference: model.dictationShortcutPreference)
    }

    func toggleCompanion() {
        companionOverlayController?.toggle()
    }

    private func registerCompanionShortcut(preference: String) {
        let status = globalShortcutController.install(preferredChoiceID: preference) { [weak self] in
            self?.toggleCompanion()
        }
        model?.updateCompanionShortcutStatus(status)
    }

    private func registerDictationShortcut(preference: String) {
        let status = globalDictationShortcutController.install(
            preferredChoiceID: preference,
            choices: GlobalShortcutController.dictationChoices
        ) { [weak self] in
            self?.model?.startUniversalDictation()
        }
        model?.updateDictationShortcutStatus(status)
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }

    func applicationWillTerminate(_ notification: Notification) {
        globalShortcutController.uninstall()
        globalDictationShortcutController.uninstall()
        companionOverlayController?.hide()
        model?.stop()
    }
}
