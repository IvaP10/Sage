import Combine
import SwiftUI

struct SetupView: View {
    @Bindable var model: AppModel
    @Environment(\.scenePhase) private var scenePhase
    @State private var now = Date()
    private let timer = Timer.publish(every: 1, on: .main, in: .common).autoconnect()
    private var setup: SetupCoordinator { model.setup }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 14) {
                Text("Set up Sage").font(.system(size: 15, weight: .semibold))
                Spacer()
                Text("\(setup.page.rawValue + 1) of \(SetupPage.allCases.count)")
                    .font(.system(size: 12, design: .monospaced)).foregroundStyle(SageTheme.muted)
                Button("Done for now") { setup.close() }.buttonStyle(SageBorderedButtonStyle()).keyboardShortcut(.cancelAction)
            }
            .padding(.horizontal, 26).frame(height: 64)
            Divider()
            ScrollView {
                VStack(alignment: .leading, spacing: SageLayout.sectionSpacing) {
                    HStack(spacing: 5) {
                        ForEach(SetupPage.allCases, id: \.rawValue) { page in
                            Capsule().fill(page.rawValue <= setup.page.rawValue ? SageTheme.accent : SageTheme.stroke).frame(width: 22, height: 3)
                        }
                    }.accessibilityHidden(true)
                    Text(title).font(.system(size: 24, weight: .medium))
                    pageContent
                    if !setup.runtime.connected || !setup.runtime.storageReady || !setup.runtime.checksAvailable {
                        Label("Component checks are available after Sage reconnects and opens its local storage.", systemImage: "info.circle")
                            .font(.system(size: 12)).foregroundStyle(SageTheme.muted)
                    }
                }
                .frame(maxWidth: 680, alignment: .leading).padding(26).frame(maxWidth: .infinity)
            }
            Divider()
            HStack {
                if setup.page != .welcome {
                    Button("Back") { setup.go(to: SetupPage(rawValue: setup.page.rawValue - 1) ?? .welcome) }.buttonStyle(SageBorderedButtonStyle())
                }
                Spacer()
                Text("Optional · You can change this later").font(.system(size: 11.5)).foregroundStyle(SageTheme.muted)
                Button(setup.page == .finish ? "Start using Sage" : (setup.page == .welcome ? "Get started" : "Continue")) {
                    if setup.page == .finish { setup.close() }
                    else { setup.go(to: SetupPage(rawValue: setup.page.rawValue + 1) ?? .finish) }
                }.buttonStyle(.borderedProminent)
            }.padding(.horizontal, 26).padding(.vertical, 14)
        }
        .background(SageWorkspaceBackground()).foregroundStyle(.primary)
        .onAppear { model.refreshSetupStatus() }
        .onDisappear { setup.cancelActiveCheck() }
        .onReceive(timer) { date in now = date; model.refreshSetupStatus(); setup.tick() }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active { model.refreshSetupStatus() }
            else if setup.voiceRecording { setup.cancelActiveCheck() }
        }
    }

    @ViewBuilder private var pageContent: some View {
        switch setup.page {
        case .welcome:
            description("A few optional steps to connect the parts you want to use. You can review setup from Settings anytime.")
            SettingsCard(title: "Your Mac, with a little help", systemImage: "sparkles") {
                capability("doc.text", "Work with files", "Read supported documents and create files inside folders you choose for a task.")
                Divider()
                capability("rectangle.on.rectangle", "Work alongside you", "Use supported app controls and a paired browser page after configuration and permission.")
                Divider()
                capability("waveform", "Speak or type", "On-device dictation works separately from model answers. Background listening is optional.")
            }
            description("On-device model requests stay on this Mac. Hosted requests and actions that need approval are reviewed before they run. You can skip every step.")
        case .model:
            ModelConnectionsSettings(model: model)
            SettingsCard(title: "Try the selected model", systemImage: "checkmark.message") {
                Text(setup.runtime.modelName.map { "Selected: \($0)" } ?? "No model selected").font(.system(size: 13, weight: .medium))
                description("Send a short test phrase with no chat history, files or screen content. Hosted services require review of the exact request. A saved connection has not been checked yet.")
                checkControl(.model, title: "Check model")
            }
        case .voice:
            SettingsCard(title: "Say a short sentence", systemImage: "mic") {
                configuration("Microphone permission", value: setup.microphoneStatus)
                configuration("Speech recognition permission", value: setup.speechStatus)
                description("Start a check to request permission and try on-device transcription. The transcript stays here; it is not sent to a model or inserted into another app. Recording ends after 30 seconds, when you leave setup, or when the Mac locks.")
                checkControl(.voice, title: "Try microphone")
                if setup.voiceRecording {
                    Label("Listening… Say a short sentence, then finish.", systemImage: "waveform").font(.system(size: 12)).foregroundStyle(SageTheme.accent)
                    Button("Finish recording") { setup.finishVoice() }.buttonStyle(SageBorderedButtonStyle())
                }
                if !setup.voiceTranscript.isEmpty {
                    Text(setup.voiceTranscript).font(.system(size: 13)).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
                        .padding(12).background(SageTheme.hoverFill, in: RoundedRectangle(cornerRadius: 10))
                }
            }
            description("This check does not enable wake listening or universal dictation. Choose those separately in Settings.")
        case .access:
            SettingsCard(title: "App controls", systemImage: "cursorarrow.click") {
                configuration("Accessibility permission", value: setup.accessibilityAllowed ? "Allowed" : "Not allowed")
                description("Accessibility lets Sage read and operate supported controls in other apps. This check only reads the current app’s controls. It does not click, type, switch apps or grant ongoing action approval. Excluded apps are respected.")
                if !setup.accessibilityAllowed && !setup.accessibilityRequested {
                    Button("Request Accessibility access…") { setup.requestAccessibility() }.buttonStyle(SageBorderedButtonStyle())
                }
                Button("Open System Settings…") { setup.openSystemSettings() }.buttonStyle(.link).font(.system(size: 12))
                description("In Privacy & Security, find Accessibility or Device Control and Data Access, then enable this copy of Sage. You may need to restart it afterward. Switch to an app window, then return here to check its controls.")
                checkControl(.appControls, title: "Check app controls")
            }
            SettingsCard(title: "Browser companion", systemImage: "globe") {
                description("The Chrome companion opens and verifies a new tab for the destination you request. This needs the companion connection; opening a new tab does not need Accessibility access or page pairing.")
                description("To use a page’s controls, open that page in Chrome and click the companion’s toolbar button to pair it. Pairing can expire when the tab or browser changes.")
                BrowserCompanionSetup(model: model)
                description("This check asks the paired page for a fresh connection binding. It does not read page text or navigate.")
                checkControl(.browser, title: "Check paired page")
            }
        case .files:
            SettingsCard(title: "Choose a document folder", systemImage: "folder") {
                description("Try a read-only listing of up to 16 names in a folder you choose. The check does not read document contents or change files. Folder access for later tasks is chosen separately.")
                if let folder = setup.selectedFolder { Label(folder, systemImage: "folder").font(.system(size: 12)).lineLimit(3).textSelection(.enabled) }
                Button(setup.selectedFolder == nil ? "Choose folder…" : "Choose another folder…") { setup.chooseFolder() }
                    .buttonStyle(SageBorderedButtonStyle()).disabled(setup.ledger.active != nil)
                checkControl(.files, title: "Check folder access")
            }
        case .finish:
            SettingsCard(title: "Your setup", systemImage: "checklist") {
                ForEach(SetupComponent.allCases) { component in
                    HStack(alignment: .firstTextBaseline) {
                        Text(componentTitle(component)).font(.system(size: 13, weight: .medium))
                        Spacer()
                        Text(status(component)).font(.system(size: 12)).foregroundStyle(setup.isFresh(component, now: now) ? SageTheme.accent : SageTheme.muted)
                    }
                    if component != SetupComponent.allCases.last { Divider() }
                }
            }
            description("Checks describe what worked at that moment. They expire and clear when the connection or relevant settings change. Individual tasks still need their own permissions and verification. You can continue with any component left unconfigured.")
        }
    }

    private func description(_ text: String) -> some View {
        Text(text).font(.system(size: 12)).foregroundStyle(SageTheme.muted).fixedSize(horizontal: false, vertical: true)
    }
    private func capability(_ symbol: String, _ title: String, _ detail: String) -> some View {
        HStack(alignment: .top, spacing: 14) {
            Image(systemName: symbol).font(.system(size: 18)).foregroundStyle(SageTheme.muted).frame(width: 26)
            VStack(alignment: .leading, spacing: 5) { Text(title).font(.system(size: 13, weight: .semibold)); description(detail) }
        }
    }
    private func configuration(_ title: String, value: String) -> some View {
        HStack { Text(title); Spacer(); Text(value).foregroundStyle(SageTheme.muted) }.font(.system(size: 12))
    }
    private func checkControl(_ component: SetupComponent, title: String) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                if setup.ledger.active?.component == component {
                    ProgressView().controlSize(.small)
                    Text("Checking…").font(.system(size: 12))
                    Spacer()
                    Button("Stop check") { setup.cancelActiveCheck() }.buttonStyle(SageBorderedButtonStyle())
                } else {
                    Button(title) { model.refreshSetupStatus(); setup.begin(component) }.buttonStyle(SageBorderedButtonStyle()).disabled(!setup.canCheck(component))
                    Text(status(component)).font(.system(size: 12)).foregroundStyle(SageTheme.muted)
                }
            }
            let record = setup.record(for: component)
            if !record.detail.isEmpty && record.phase != .checking { description(record.detail).textSelection(.enabled) }
        }
    }
    private func status(_ component: SetupComponent) -> String {
        if setup.isFresh(component, now: now) { return "Checked" }
        switch setup.record(for: component).phase {
        case .checking: return "Checking…"
        case .passed: return "Check expired"
        case .failed: return "Needs another check"
        case .notChecked: return "Not checked"
        }
    }
    private func componentTitle(_ component: SetupComponent) -> String {
        switch component {
        case .model: "Model answers"
        case .voice: "Microphone & transcription"
        case .appControls: "App controls"
        case .browser: "Browser connection"
        case .files: "Folder access"
        }
    }
    private var title: String {
        switch setup.page {
        case .welcome: "Make Sage yours."
        case .model: "Choose how Sage answers."
        case .voice: "Try your voice."
        case .access: "Connect your workspace."
        case .files: "Start with a folder."
        case .finish: "Your setup, at a glance."
        }
    }
}
