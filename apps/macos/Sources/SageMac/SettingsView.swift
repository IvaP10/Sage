import CoreGraphics
import SwiftUI

struct SettingsView: View {
    @Bindable var model: AppModel
    @Environment(\.scenePhase) private var scenePhase
    @AppStorage("screenTextObservationEnabled") private var screenTextObservationEnabled = false
    @AppStorage("excludedScreenObservationApps") private var excludedScreenObservationApps = ""
    @State private var wakePhraseDraft = "Hey Sage"
    @State private var accessibilityAllowed = false
    @State private var accessibilityRequested = false
    @State private var screenRecordingAllowed = false
    @State private var storedDataExpanded = false
    @State private var selectedSection = Section.app
    @FocusState private var focusedField: Field?

    private enum Section: String, CaseIterable, Identifiable {
        case app = "App"
        case models = "Models"
        case system = "System"

        var id: String { rawValue }
    }

    private enum Field: Hashable {
        case wakePhrase
    }

    var body: some View {
        VStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 20) {
                settingsHeader
                HStack(spacing: 28) {
                    ForEach(Section.allCases) { section in
                        Button { selectedSection = section } label: {
                            Text(section.rawValue)
                                .font(.system(size: 13, weight: selectedSection == section ? .semibold : .medium))
                                .foregroundStyle(selectedSection == section ? Color.primary : SageTheme.muted)
                                .padding(.vertical, 13)
                                .overlay(alignment: .bottom) {
                                    if selectedSection == section {
                                        Capsule().fill(SageTheme.accent).frame(height: 2)
                                    }
                                }
                        }
                        .buttonStyle(.plain)
                        .accessibilityAddTraits(selectedSection == section ? [.isSelected] : [])
                    }
                    Spacer(minLength: 0)
                }
                .overlay(alignment: .bottom) {
                    Rectangle().fill(SageTheme.stroke).frame(height: 1)
                }
            }
            .frame(maxWidth: SageLayout.settingsMaxWidth)
            .padding(.horizontal, 36)
            .padding(.top, 36)
            .frame(maxWidth: .infinity)

            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
                    switch selectedSection {
                    case .app:
                        interactionModeCard
                        voiceCard
                        companionCard
                        dictationCard
                        MemorySettingsView(model: model)
                        WorkflowSettingsView(model: model)
                    case .models:
                        ModelConnectionsSettings(model: model)
                    case .system:
                        connectionCard
                        permissionsCard
                        screenObservationCard
                        SettingsCard(title: "Browser", systemImage: "globe") {
                            BrowserCompanionSetup(model: model)
                        }
                        localDataCard
                    }
                }
                .frame(maxWidth: SageLayout.settingsMaxWidth)
                .padding(.horizontal, 36)
                .padding(.top, 8)
                .padding(.bottom, 40)
                .frame(maxWidth: .infinity)
            }
            .id(selectedSection)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(SageTheme.canvas)
        .onAppear(perform: loadSettings)
        .onChange(of: scenePhase) { _, phase in
            if phase == .active { refreshPermissionStatus() }
        }
    }

    private var settingsHeader: some View {
        HStack(spacing: 12) {
            Text("Settings")
                .font(.system(size: 27, weight: .semibold))
                .tracking(-0.7)
                .accessibilityAddTraits(.isHeader)
            Spacer()
            Button("Setup") { model.openSetup() }.buttonStyle(SageBorderedButtonStyle())
            Button {
                model.settingsVisible = false
            } label: {
                Image(systemName: "xmark")
                    .font(.system(size: 11, weight: .medium))
                    .foregroundStyle(SageTheme.muted)
                    .frame(width: 28, height: 28)
            }
            .buttonStyle(SageSidebarButtonStyle())
            .keyboardShortcut(.cancelAction)
            .help("Back to chats")
            .accessibilityLabel("Back to chats")

        }
        .frame(height: 34)
    }

    private var connectionCard: some View {
        SettingsCard(
            title: "Runtime",
            systemImage: "cpu"
        ) {
            StatusRow(
                title: "Status",
                value: model.connectionState == .connected ? "Connected" : model.connectionState.label,
                positive: model.connectionState == .connected
            )
        }
    }

    private var interactionModeCard: some View {
        SettingsCard(
            title: "Interaction",
            systemImage: "hand.point.up.left"
        ) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text("Mode")
                    Spacer()
                    SageSettingsMenu("Interaction mode", selection: Binding(
                        get: { model.interactionMode },
                        set: { model.setInteractionMode($0) }
                    ), options: SageInteractionMode.allCases.map { ($0.rawValue, $0.label) }, width: 156)
                    .help(SageInteractionMode(rawValue: model.interactionMode)?.description ?? "")
                }
                if !model.interactionModeReady {
                    Label(model.interactionModeStatus, systemImage: "exclamationmark.circle")
                        .font(SageTypography.secondary)
                        .foregroundStyle(SageTheme.warning)
                }
            }
        }
    }

    private var screenObservationCard: some View {
        SettingsCard(
            title: "Screen context",
            systemImage: "viewfinder"
        ) {
            Toggle(
                "Read the screen when asked",
                isOn: $screenTextObservationEnabled
            )
            .accessibilityLabel("Use local analysis for explicit screen questions")
            .help("Analyzes the active window on this Mac. Requires Accessibility and Screen Recording. Images stay in memory.")

            DisclosureGroup("Excluded apps") {
                TextEditor(text: $excludedScreenObservationApps)
                    .font(.system(size: 12, design: .monospaced))
                    .frame(height: 78)
                    .padding(8)
                    .background(SageTheme.inputFill, in: RoundedRectangle(cornerRadius: 8))
                    .overlay(RoundedRectangle(cornerRadius: 8).stroke(SageTheme.stroke))
                    .accessibilityLabel("Excluded app identifiers")
                    .help("Bundle IDs, separated by commas or new lines. Excluded apps provide no foreground context.")
                    .padding(.top, 8)
            }
            if !ScreenObservationExclusionPolicy.isValidConfiguration(excludedScreenObservationApps) {
                Text("Fix the excluded app IDs to resume screen context.")
                    .font(.system(size: 11.5, weight: .medium))
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private var voiceCard: some View {
        SettingsCard(
            title: "Voice",
            systemImage: "waveform"
        ) {
            VStack(alignment: .leading, spacing: 14) {
                Toggle("Wake word", isOn: Binding(
                    get: { model.wakeWordEnabled },
                    set: { enabled in model.setWakeWordEnabled(enabled) }
                ))

                Toggle("Spoken replies", isOn: Binding(
                    get: { model.spokenRepliesEnabled },
                    set: { enabled in model.setSpokenRepliesEnabled(enabled) }
                ))

                if model.spokenRepliesEnabled {
                    HStack {
                        Text("Voice")
                        Spacer()
                        SageSettingsMenu("Voice", selection: Binding(
                            get: { model.speechVoicePreference },
                            set: { identifier in model.setSpeechVoice(identifier) }
                        ), options: SpeechVoiceOption.available.map { ($0.id, $0.label) })
                    }
                }

                if model.isSpeaking {
                    HStack(spacing: 8) {
                        Label("Speaking", systemImage: "speaker.wave.2.fill")
                        Spacer()
                        Button("Stop speaking", action: model.stopSpokenReply)
                            .buttonStyle(SageBorderlessButtonStyle())
                            .accessibilityLabel("Stop spoken reply")
                    }
                    .font(.system(size: 11.5, weight: .medium))
                    .foregroundStyle(.secondary)
                }

                if model.wakeWordEnabled {
                    settingsField("Wake phrase", field: .wakePhrase) {
                        HStack {
                            TextField("Hey Sage", text: $wakePhraseDraft)
                                .textFieldStyle(.plain)
                                .focused($focusedField, equals: .wakePhrase)
                                .onSubmit { model.setWakePhrase(wakePhraseDraft) }
                            Button("Update") {
                                model.setWakePhrase(wakePhraseDraft)
                                wakePhraseDraft = model.wakePhrase
                            }
                            .buttonStyle(SageBorderlessButtonStyle())
                            .font(.system(size: 11.5, weight: .semibold))
                            .foregroundStyle(SageTheme.accent)
                            .disabled(
                                wakePhraseDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                    || wakePhraseDraft.trimmingCharacters(in: .whitespacesAndNewlines) == model.wakePhrase
                            )
                            .help("Update wake phrase")
                        }
                    }
                }
            }
        }
    }

    private var companionCard: some View {
        SettingsCard(
            title: "Desktop companion",
            systemImage: "keyboard"
        ) {
            VStack(alignment: .leading, spacing: 12) {
                Toggle("Show companion", isOn: Binding(
                    get: { model.desktopCompanionEnabled },
                    set: { model.setDesktopCompanionEnabled($0) }
                ))
                .help("Click to ask, drag to move, or right-click for controls.")
                HStack {
                    Text("Shortcut")
                    Spacer()
                    SageSettingsMenu("Global shortcut", selection: Binding(
                        get: { model.companionShortcutPreference },
                        set: { model.setCompanionShortcutPreference($0) }
                    ), options: GlobalShortcutController.availableChoices.map { ($0.id, $0.label) })
                    .help("Tap and release the shortcut to open Sage.")
                }
                if model.companionShortcutStatus.contains("Unavailable") {
                    StatusRow(title: "Status", value: model.companionShortcutStatus, positive: false)
                }
            }
        }
    }

    private var dictationCard: some View {
        SettingsCard(
            title: "Dictation",
            systemImage: "text.cursor"
        ) {
            VStack(alignment: .leading, spacing: 12) {
                if model.dictationStatus != "Ready" {
                    StatusRow(title: "Status", value: model.dictationStatus, positive: nil)
                }
                Toggle("Microphone beside text fields", isOn: Binding(
                    get: { model.dictationFieldControlEnabled },
                    set: { model.setDictationFieldControlEnabled($0) }
                ))
                .accessibilityHint("Shows a local control without reading field contents. Screen observation app exclusions also hide it.")
                if model.dictationFieldControlEnabled {
                    StatusRow(title: "Field microphone", value: model.dictationFieldControlStatus, positive: nil)
                }
                HStack {
                    Text("Shortcut")
                    Spacer()
                    SageSettingsMenu("Dictation shortcut", selection: Binding(
                        get: { model.dictationShortcutPreference },
                        set: { model.setDictationShortcutPreference($0) }
                    ), options: GlobalShortcutController.dictationChoices.map { ($0.id, $0.label) })
                    .help("Dictates on this Mac into the focused text field. Password fields are excluded.")
                }
                if model.dictationShortcutStatus.contains("Unavailable") {
                    StatusRow(title: "Status", value: model.dictationShortcutStatus, positive: false)
                }
            }
        }
    }

    private var permissionsCard: some View {
        SettingsCard(
            title: "Permissions",
            systemImage: "hand.raised"
        ) {
            StatusRow(
                title: "Microphone",
                value: permissionLabel(model.microphonePermissionLabel),
                positive: model.microphonePermissionLabel == "Allowed"
            )
            Divider()
            StatusRow(
                title: "Speech recognition",
                value: permissionLabel(model.speechPermissionLabel),
                positive: model.speechPermissionLabel == "Allowed"
            )
            Divider()
            StatusRow(
                title: "Accessibility",
                value: accessibilityAllowed ? "Allowed" : "Not granted",
                positive: accessibilityAllowed
            )
            if !accessibilityAllowed {
                Button(accessibilityRequested ? "Open System Settings…" : "Enable Accessibility…") {
                    if accessibilityRequested {
                        model.setup.openSystemSettings()
                    } else {
                        accessibilityAllowed = AccessibilityDictationTarget.requestAccessibilityAccess()
                        accessibilityRequested = AccessibilityDictationTarget.accessibilityWasRequested
                    }
                }
                .buttonStyle(SageBorderedButtonStyle())
                .help("Privacy & Security → Accessibility")
            }
            Divider()
            StatusRow(
                title: "Screen Recording",
                value: screenRecordingAllowed ? "Allowed" : "Not granted",
                positive: screenRecordingAllowed
            )
        }
    }

    private var localDataCard: some View {
        SettingsCard(
            title: "Storage",
            systemImage: "internaldrive"
        ) {
            if model.supportsStoredData {
                DisclosureGroup("Stored information", isExpanded: $storedDataExpanded) {
                    if storedDataExpanded {
                        SageStoredDataView(model: model, taskID: "")
                            .padding(.top, 8)
                    }
                }
            }
            if let paths = try? SageRuntimePaths.current() {
                HStack {
                    Button("Show data folder") {
                        NSWorkspace.shared.activateFileViewerSelecting([paths.dataDirectory])
                    }
                    .help(paths.dataDirectory.path)
                    Button("Show logs") {
                        NSWorkspace.shared.activateFileViewerSelecting([paths.dataDirectory.appendingPathComponent("logs")])
                    }
                }
                .buttonStyle(SageBorderedButtonStyle())
            }
            if let identity = Bundle.main.infoDictionary?["SageCoreBuildIdentifier"] as? String {
                StatusRow(title: "Build", value: String(identity.prefix(12)), positive: nil)
            }
        }
    }

    private func settingsField<Content: View>(
        _ label: String,
        field: Field,
        @ViewBuilder content: () -> Content
    ) -> some View {
        SageSettingsField(label: label, isFocused: focusedField == field) {
            content()
        }
    }

    private func loadSettings() {
        wakePhraseDraft = model.wakePhrase
        refreshPermissionStatus()
    }

    private func permissionLabel(_ label: String) -> String {
        label.hasPrefix("Asked ") ? "Not requested" : label
    }

    private func refreshPermissionStatus() {
        accessibilityAllowed = AccessibilityDictationTarget.isAccessibilityTrusted
        accessibilityRequested = AccessibilityDictationTarget.accessibilityWasRequested
        screenRecordingAllowed = CGPreflightScreenCaptureAccess()
    }
}

private struct SageSettingsField<Content: View>: View {
    let label: String
    let isFocused: Bool
    @ViewBuilder let content: Content
    @State private var isHovering = false

    init(label: String, isFocused: Bool, @ViewBuilder content: () -> Content) {
        self.label = label
        self.isFocused = isFocused
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 7) {
            Text(label)
                .font(.system(size: 11.5, weight: .medium))
                .foregroundStyle(.secondary)
            content
                .padding(.horizontal, 11)
                .frame(minHeight: 38)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(
                    isFocused || isHovering ? SageTheme.inputFocusedFill : SageTheme.inputFill,
                    in: RoundedRectangle(cornerRadius: 9, style: .continuous)
                )
                .overlay {
                    RoundedRectangle(cornerRadius: 9, style: .continuous)
                        .stroke(isFocused ? SageTheme.accent.opacity(0.36) : (isHovering ? SageTheme.strongStroke : SageTheme.stroke), lineWidth: 1)
                }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .onHover { isHovering = $0 }
        .animation(.easeOut(duration: 0.14), value: isHovering)
    }
}

private struct SageBorderlessButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .padding(.horizontal, 7)
            .padding(.vertical, 5)
            .background(
                configuration.isPressed ? SageTheme.selectionFill : Color.clear,
                in: RoundedRectangle(cornerRadius: 7, style: .continuous)
            )
            .opacity(configuration.isPressed ? 0.78 : 1)
    }
}

struct SettingsCard<Content: View>: View {
    let title: String
    @ViewBuilder let content: Content

    init(
        title: String,
        systemImage: String,
        @ViewBuilder content: () -> Content
    ) {
        self.title = title
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(title)
                .font(.system(size: 14, weight: .semibold))
                .foregroundStyle(.primary)
                .accessibilityAddTraits(.isHeader)
            content
        }
        .font(.system(size: 13))
        .toggleStyle(SageSettingsToggleStyle())
        .padding(.vertical, 22)
        .frame(maxWidth: .infinity, alignment: .leading)
        .overlay(alignment: .bottom) {
            Rectangle().fill(SageTheme.stroke).frame(height: 1)
        }
    }
}

struct SageSettingsToggleStyle: ToggleStyle {
    func makeBody(configuration: Configuration) -> some View {
        HStack(spacing: 16) {
            configuration.label
                .accessibilityHidden(true)
            Spacer(minLength: 0)
            Toggle(isOn: configuration.$isOn) {
                configuration.label
            }
            .labelsHidden()
            .toggleStyle(.switch)
            .controlSize(.small)
            .fixedSize()
        }
        .frame(minHeight: 28)
    }
}

private struct StatusRow: View {
    let title: String
    let value: String
    let positive: Bool?

    var body: some View {
        HStack(spacing: 12) {
            Text(title)
                .font(.system(size: 12.5, weight: .medium))
            Spacer()
            if let positive {
                Circle()
                    .fill(positive ? SageTheme.success : SageTheme.warning)
                    .frame(width: 6, height: 6)
            }
            Text(value)
                .font(.system(size: 11.5))
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.trailing)
        }
        .frame(minHeight: 28)
    }
}
