import AppKit
import CoreImage
import CoreImage.CIFilterBuiltins
import SwiftUI

@main
struct SageApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @State private var model = AppModel()
    @Environment(\.openWindow) private var openWindow

    @MainActor
    private func startSession() async {
        appDelegate.configureCompanion(model: model) {
            openWindow(id: "main")
            NSApplication.shared.activate(ignoringOtherApps: true)
        }
        await model.start()
    }

    private var taskCommands: some Commands {
        CommandGroup(replacing: .newItem) {
            Button("New chat") {
                model.newTask()
                openWindow(id: "main")
                NSApplication.shared.activate(ignoringOtherApps: true)
            }
            .keyboardShortcut("n", modifiers: [.command])
            Divider()
            Button("Plan a task…", action: model.openGoalBuilder)
                .disabled(model.connectionState != .connected || model.worldModelBusy || model.learningSessionID != nil || model.pendingDecision != nil)
            Button("Copy file…", action: model.openFileStreamCopy)
                .disabled(model.connectionState != .connected || model.worldModelBusy || model.learningSessionID != nil || model.pendingDecision != nil)
            Button("Send to iPhone…") {
                openWindow(id: "airdrop")
                NSApplication.shared.activate(ignoringOtherApps: true)
            }
            Button("Devices…") {
                openWindow(id: "device-defaults")
                NSApplication.shared.activate(ignoringOtherApps: true)
            }
            Button("Share with paired device…") {
                openWindow(id: "paired-sharing")
                NSApplication.shared.activate(ignoringOtherApps: true)
            }
            Divider()
            Button("Voice input") {
                model.toggleVoiceInput()
            }
            Button("Open companion") {
                appDelegate.toggleCompanion()
            }
        }
    }

    var body: some Scene {
        Window("Sage", id: "main") {
            MainView(model: model)
                .frame(minWidth: 760, minHeight: 560)
                .preferredColorScheme(.dark)
                .tint(SageTheme.accent)
                .task { await startSession() }
        }
        .windowStyle(.hiddenTitleBar)
        .defaultSize(width: 1_280, height: 900)
        .commands { taskCommands }

        Window("Send to iPhone", id: "airdrop") {
            VStack(spacing: 0) {
                HStack {
                    if let device = model.deviceDirectory?.defaultFor("iphone") {
                        Text("Default iPhone: \(device.name)").font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button("Device defaults…") { openWindow(id: "device-defaults") }
                }.padding(.horizontal, 24).padding(.top, 14)
                AirDropSharingView(controller: model.airDropTransfer,
                    preferredRecipientName: model.deviceDirectory?.defaultFor("iphone")?.route.recipientHint)
            }
            .tint(SageTheme.accent)
            .task { await startSession(); model.loadDeviceDirectory() }
            .onChange(of: model.deviceDirectoryAvailable) { _, available in
                if available && model.deviceDirectory == nil { model.loadDeviceDirectory() }
            }
        }
        .defaultSize(width: 620, height: 440)
        .commands { taskCommands }

        Window("Share with paired device", id: "paired-sharing") {
            CompanionSharingView(model: model).tint(SageTheme.accent)
                .task { await startSession(); model.loadCompanionSessions(); if model.deviceDirectory == nil { model.loadDeviceDirectory() } }
        }
        .defaultSize(width: 720, height: 650)
        .commands { taskCommands }

        Window("Your devices", id: "device-defaults") {
            DeviceDefaultsView(model: model).tint(SageTheme.accent)
                .task { await startSession() }
        }
        .defaultSize(width: 640, height: 500)
        .commands { taskCommands }

        Window("Pair Sage devices", id: "peer-pairing") {
            PeerPairingWindow(model: model)
                .frame(minWidth: 520, minHeight: 620)
                .preferredColorScheme(.dark)
                .tint(SageTheme.accent)
                .task { await startSession() }
        }
        .defaultSize(width: 620, height: 700)
        .commands { taskCommands }

        MenuBarExtra {
            SageMenuBarPanel(
                model: model,
                openSage: {
                    openWindow(id: "main")
                    NSApplication.shared.activate(ignoringOtherApps: true)
                },
                openNewChat: {
                    model.newTask()
                    openWindow(id: "main")
                    NSApplication.shared.activate(ignoringOtherApps: true)
                },
                openCompanion: { appDelegate.toggleCompanion() },
                openSettings: {
                    model.settingsVisible = true
                    openWindow(id: "main")
                    NSApplication.shared.activate(ignoringOtherApps: true)
                },
                openPairing: {
                    openWindow(id: "peer-pairing")
                    NSApplication.shared.activate(ignoringOtherApps: true)
                },
                openAirDrop: {
                    openWindow(id: "airdrop")
                    NSApplication.shared.activate(ignoringOtherApps: true)
                },
                openDevices: {
                    openWindow(id: "device-defaults")
                    NSApplication.shared.activate(ignoringOtherApps: true)
                },
                openSharing: {
                    openWindow(id: "paired-sharing")
                    NSApplication.shared.activate(ignoringOtherApps: true)
                }
            )
        } label: {
            SageMenuBarIcon(hasLearningRequests: (!model.learningCandidates.isEmpty && model.learningSessionID == nil) || model.companionSharing.transfers.contains(where: { $0.phase == "incoming_review" }))
                .accessibilityLabel(model.companionSharing.transfers.contains(where: { $0.phase == "incoming_review" }) ? "Sage, incoming share awaiting review" : model.learningCandidates.isEmpty ? "Sage" : "Sage, \(model.learningCandidates.count) learning requests")
        }
        .menuBarExtraStyle(.window)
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
                            if let inviter = invitation.inviterID {
                                Text("This Mac’s fingerprint")
                                    .font(.caption)
                                Text(verbatim: inviter)
                                    .font(.system(.caption, design: .monospaced))
                                    .fixedSize(horizontal: false, vertical: true)
                            }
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
                    HStack {
                        Button(model.peerDiscoveryBusy ? "Searching…" : "Discover Sage devices", action: model.discoverSagePeers)
                            .disabled(!model.sagePeerDiscoveryAvailable || model.worldModelBusy || model.peerPairingBusy)
                        Text("Search this local network").font(.caption).foregroundStyle(.secondary)
                    }
                    if !model.worldModelStatus.isEmpty { Text(model.worldModelStatus).font(.caption).foregroundStyle(.secondary).textSelection(.enabled) }
                    Text("Scan or paste the invitation. For an older invitation, select its device first.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    if model.sagePeerCandidates.isEmpty {
                        Text("No current signed peer candidates. Choose Discover Sage devices to search.")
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
                        .disabled(!model.canJoinSagePeerInvitation)
                }
            }

            if let confirmation = model.peerPairingConfirmation {
                GroupBox("Confirm this device") {
                    VStack(alignment: .leading, spacing: 10) {
                        Text(confirmation.phase == "confirm_code"
                             ? "Compare the code shown here with the other Sage device. Approve only if every word matches."
                             : "Verify this full signing fingerprint against the invitation owner before continuing.")
                        Text("Peer fingerprint: \(confirmation.peerID)")
                            .font(.system(.caption, design: .monospaced))
                        if !confirmation.authenticationCode.isEmpty {
                            Text(verbatim: confirmation.authenticationCode)
                                .font(.system(.title3, design: .monospaced).weight(.semibold))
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
                        scannerStatus = payload.hasPrefix("sage-direct:")
                            ? "Invitation scanned. Connect and verify."
                            : "Invitation scanned. Select its signed peer candidate, then connect."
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
    private var quitDrainTask: Task<Void, Never>?
    weak var model: AppModel?
    private let globalShortcutController = GlobalShortcutController()
    private let globalDictationShortcutController = GlobalShortcutController(signature: 0x53444943)
    private var companionOverlayController: CompanionOverlayController?
    private var desktopCompanionController: DesktopCompanionController?
    private var dictationFieldControl: DictationFieldControl?
    private var browserIdentityWarmup: Task<Void, Never>?

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApplication.shared.setActivationPolicy(.regular)
        if let chrome = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.google.Chrome") {
            browserIdentityWarmup = SignedApplicationIdentity.prewarm(chrome)
        }
    }

    func configureCompanion(model: AppModel, openMainWindow: @escaping @MainActor () -> Void) {
        self.model = model
        model.onOpenMainConversation = openMainWindow
        if desktopCompanionController == nil {
            desktopCompanionController = DesktopCompanionController(model: model) { [weak self] in self?.toggleCompanion() }
        }
        model.onDesktopCompanionPreferenceChange = { [weak self] enabled in self?.desktopCompanionController?.setEnabled(enabled) }
        desktopCompanionController?.setEnabled(model.desktopCompanionEnabled)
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
        if dictationFieldControl == nil {
            dictationFieldControl = DictationFieldControl(model: model)
        }
        model.onDictationFieldControlPreferenceChange = { [weak self] enabled in
            self?.dictationFieldControl?.setEnabled(enabled)
        }
        dictationFieldControl?.setEnabled(model.dictationFieldControlEnabled)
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

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard let model, model.companionSharingAvailable else { return .terminateNow }
        guard quitDrainTask == nil else { return .terminateLater }
        quitDrainTask = Task { @MainActor in
            await model.drainCompanionsForQuit()
            sender.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }

    func applicationWillTerminate(_ notification: Notification) {
        browserIdentityWarmup?.cancel()
        globalShortcutController.uninstall()
        globalDictationShortcutController.uninstall()
        companionOverlayController?.hide()
        dictationFieldControl?.stop()
        model?.stop()
    }
}
