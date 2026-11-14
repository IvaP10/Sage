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
                Button("Close") { setup.close() }.buttonStyle(SageBorderedButtonStyle()).keyboardShortcut(.cancelAction)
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
                        .accessibilityAddTraits(.isHeader)
                    pageContent
                    if !setup.runtime.connected || !setup.runtime.storageReady || !setup.runtime.checksAvailable {
                        Label("Reconnect Sage to run checks.", systemImage: "info.circle")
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
                Text("Optional").font(.system(size: 11.5)).foregroundStyle(SageTheme.muted)
                Button(setup.page == .finish ? "Done" : (setup.page == .welcome ? "Get started" : "Continue")) {
                    if setup.page == .finish { setup.close() }
                    else { setup.go(to: SetupPage(rawValue: setup.page.rawValue + 1) ?? .finish) }
                }.buttonStyle(SagePrimaryButtonStyle())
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
            SettingsCard(title: "Sage", systemImage: "sparkles") {
                capability("doc.text", "Files")
                Divider()
                capability("rectangle.on.rectangle", "Apps & browser")
                Divider()
                capability("waveform", "Voice & chat")
            }
        case .model:
            ModelConnectionsSettings(model: model)
            SettingsCard(title: "Model check", systemImage: "checkmark.message") {
                Text(setup.runtime.modelName.map { "Selected: \($0)" } ?? "No model selected").font(.system(size: 13, weight: .medium))
                checkControl(.model, title: "Check model")
                    .help("Sends a test phrase without chat history or files. Hosted requests require approval.")
            }
        case .voice:
            SettingsCard(title: "Microphone", systemImage: "mic") {
                configuration("Microphone", value: setup.microphoneStatus)
                configuration("Speech recognition", value: setup.speechStatus)
                checkControl(.voice, title: "Try microphone")
                    .help("Try on-device transcription for up to 30 seconds.")
                if setup.voiceRecording {
                    Label("Listening…", systemImage: "waveform").font(.system(size: 12)).foregroundStyle(SageTheme.accent)
                    Button("Finish recording") { setup.finishVoice() }.buttonStyle(SageBorderedButtonStyle())
                }
                if !setup.voiceTranscript.isEmpty {
                    Text(setup.voiceTranscript).font(.system(size: 13)).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
                        .padding(12).background(SageTheme.hoverFill, in: RoundedRectangle(cornerRadius: 10))
                }
            }
        case .access:
            SettingsCard(title: "App controls", systemImage: "cursorarrow.click") {
                configuration("App access", value: setup.accessibilityAllowed ? "Allowed" : "Not allowed")
                if !setup.accessibilityAllowed && !setup.accessibilityRequested {
                    Button("Allow app access…") { setup.requestAccessibility() }.buttonStyle(SageBorderedButtonStyle())
                }
                Button("Open System Settings…") { setup.openSystemSettings() }.buttonStyle(.link).font(.system(size: 12))
                checkControl(.appControls, title: "Check controls")
            }
            SettingsCard(title: "Browser companion", systemImage: "globe") {
                BrowserCompanionSetup(model: model)
                checkControl(.browser, title: "Check paired page")
            }
        case .files:
            SettingsCard(title: "Folder access", systemImage: "folder") {
                if let folder = setup.selectedFolder { Label(folder, systemImage: "folder").font(.system(size: 12)).lineLimit(3).textSelection(.enabled) }
                Button(setup.selectedFolder == nil ? "Choose folder…" : "Choose another folder…") { setup.chooseFolder() }
                    .buttonStyle(SageBorderedButtonStyle()).disabled(setup.ledger.active != nil)
                checkControl(.files, title: "Check folder access")
                    .help("Lists folder names without opening or changing files.")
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
        }
    }

    private func description(_ text: String) -> some View {
        Text(text).font(.system(size: 12)).foregroundStyle(SageTheme.muted).fixedSize(horizontal: false, vertical: true)
    }
    private func capability(_ symbol: String, _ title: String) -> some View {
        Label(title, systemImage: symbol)
            .font(.system(size: 13, weight: .medium))
            .padding(.vertical, 4)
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
        case .welcome: "Welcome"
        case .model: "Models"
        case .voice: "Voice"
        case .access: "App access"
        case .files: "Files"
        case .finish: "Setup"
        }
    }
}
