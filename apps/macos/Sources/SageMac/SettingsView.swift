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
    @FocusState private var focusedField: Field?

    private enum Field: Hashable {
        case wakePhrase
    }

    var body: some View {
        VStack(spacing: 0) {
            settingsHeader
            Rectangle()
                .fill(SageTheme.stroke)
                .frame(height: 1)
            ScrollView {
                VStack(alignment: .leading, spacing: SageLayout.sectionSpacing) {
                    connectionCard
                    ModelConnectionsSettings(model: model)
                    SettingsCard(title: "Browser companion", systemImage: "globe") {
                        BrowserCompanionSetup(model: model)
                    }
                    screenObservationCard
                    interactionModeCard
                    voiceCard
                    companionCard
                    dictationCard
                    MemorySettingsView(model: model)
                    WorkflowSettingsView(model: model)
                    permissionsCard
                    localDataCard
                }
                .frame(maxWidth: SageLayout.settingsMaxWidth)
                .padding(.horizontal, 28)
                .padding(.vertical, 24)
                .frame(maxWidth: .infinity)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(SageTheme.canvas)
        .onAppear(perform: loadSettings)
        .onChange(of: scenePhase) { _, phase in
            if phase == .active { refreshPermissionStatus() }
        }
    }

    private var settingsHeader: some View {
        HStack(spacing: 16) {
            Button {
                model.settingsVisible = false
            } label: {
                Label("Back", systemImage: "chevron.left")
            }
            .buttonStyle(SageBorderedButtonStyle())
            .keyboardShortcut(.cancelAction)
            .help("Back to chats")

            Text("Settings")
                .font(.system(size: 19, weight: .semibold))
            Spacer()
            Button("Review setup…") { model.openSetup() }.buttonStyle(SageBorderedButtonStyle())
        }
        .padding(.horizontal, 30)
        .frame(height: 64)
    }

    private var connectionCard: some View {
        SettingsCard(
            title: "Connection",
            systemImage: "cpu"
        ) {
            StatusRow(
                title: "Status",
                value: model.connectionState == .connected ? "Connected" : model.connectionState.label,
                positive: model.connectionState == .connected
            )
            Divider()
            StatusRow(title: "Storage", value: "On this Mac", positive: true)
        }
    }

    private var interactionModeCard: some View {
        SettingsCard(
            title: "Interaction mode",
            systemImage: "hand.point.up.left"
        ) {
            VStack(alignment: .leading, spacing: 12) {
                Picker("Mode", selection: Binding(
                    get: { model.interactionMode },
                    set: { model.setInteractionMode($0) }
                )) {
                    ForEach(SageInteractionMode.allCases) { mode in
                        Text(mode.label).tag(mode.rawValue)
                    }
                }
                .pickerStyle(.menu)
                .accessibilityLabel("Sage interaction mode")

                if let mode = SageInteractionMode(rawValue: model.interactionMode) {
                    Text(mode.description)
                        .font(.system(size: 12))
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                StatusRow(
                    title: "Core policy",
                    value: model.interactionModeStatus,
                    positive: model.interactionModeReady
                )
                Text("Changing mode never adds permissions. Assist and Autonomous continue to use the same task scopes, approvals, and verification.")
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private var screenObservationCard: some View {
        SettingsCard(
            title: "Screen context",
            systemImage: "viewfinder"
        ) {
            Toggle(
                "Use local OCR when I ask about my screen",
                isOn: $screenTextObservationEnabled
            )
            .accessibilityLabel("Use local OCR for explicit screen questions")

            Text("When enabled, Sage captures one unambiguous window from the foreground app only for an explicit screen question, then reads its text on this Mac. Accessibility and Screen Recording access are required. Images are not saved. Screen text is untrusted context; any hosted model request still follows its separate approval.")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            Text("Exclude apps from context observation")
                .font(.system(size: 12, weight: .medium))
            TextEditor(text: $excludedScreenObservationApps)
                .font(.system(size: 12, design: .monospaced))
                .frame(height: 78)
                .padding(5)
                .background(Color.primary.opacity(0.035), in: RoundedRectangle(cornerRadius: 8))
                .accessibilityLabel("Excluded app identifiers")
            Text("Enter exact macOS bundle IDs, separated by commas or new lines. An excluded foreground app suppresses selection, control, OCR, and paired-page context.")
                .font(.system(size: 11.5))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            if !ScreenObservationExclusionPolicy.isValidConfiguration(excludedScreenObservationApps) {
                Text("Exclusions are malformed or exceed the limit, so foreground context is paused until this list is corrected.")
                    .font(.system(size: 11.5, weight: .medium))
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Text("macOS may ask you to allow Screen Recording. Restart Sage if capture does not become available after granting access.")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private var voiceCard: some View {
        SettingsCard(
            title: "Voice",
            systemImage: "waveform"
        ) {
            VStack(alignment: .leading, spacing: 14) {
                HStack {
                    Spacer()
                    Toggle("Enable wake word", isOn: Binding(
                        get: { model.wakeWordEnabled },
                        set: { enabled in model.setWakeWordEnabled(enabled) }
                    ))
                    .labelsHidden()
                    .toggleStyle(.switch)
                }

                Toggle("Speak responses to voice requests", isOn: Binding(
                    get: { model.spokenRepliesEnabled },
                    set: { enabled in model.setSpokenRepliesEnabled(enabled) }
                ))
                .toggleStyle(.switch)

                Picker("Voice", selection: Binding(
                    get: { model.speechVoicePreference },
                    set: { identifier in model.setSpeechVoice(identifier) }
                )) {
                    ForEach(SpeechVoiceOption.available) { voice in
                        Text(voice.label).tag(voice.id)
                    }
                }
                .pickerStyle(.menu)
                .disabled(!model.spokenRepliesEnabled)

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

    private var companionCard: some View {
        SettingsCard(
            title: "Desktop companion",
            systemImage: "keyboard"
        ) {
            VStack(alignment: .leading, spacing: 12) {
                Toggle("Show animated desktop companion", isOn: Binding(
                    get: { model.desktopCompanionEnabled },
                    set: { model.setDesktopCompanionEnabled($0) }
                ))
                Text("The companion reflects Sage’s activity. Click to ask, drag to move, or right-click to stop tasks or hide it.")
                    .font(.caption).foregroundStyle(.secondary)
                StatusRow(
                    title: "Global shortcut",
                    value: model.companionShortcutStatus,
                    positive: model.companionShortcutStatus.contains("Unavailable") ? false : nil
                )
                Picker("Preferred shortcut", selection: Binding(
                    get: { model.companionShortcutPreference },
                    set: { model.setCompanionShortcutPreference($0) }
                )) {
                    ForEach(GlobalShortcutController.availableChoices) { choice in
                        Text(choice.label).tag(choice.id)
                    }
                }
                .pickerStyle(.menu)
                .accessibilityLabel("Preferred global shortcut")
                Text("Tap and release ⌘ ⌥ to open Sage. Adding another key or holding the chord cancels activation. Other shortcuts remain available if your preferred combination is busy.")
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private var dictationCard: some View {
        SettingsCard(
            title: "Universal dictation",
            systemImage: "text.cursor"
        ) {
            VStack(alignment: .leading, spacing: 12) {
                StatusRow(title: "Status", value: model.dictationStatus, positive: nil)
                Toggle("Show microphone beside editable fields", isOn: Binding(
                    get: { model.dictationFieldControlEnabled },
                    set: { model.setDictationFieldControlEnabled($0) }
                ))
                .accessibilityHint("Shows a local control without reading field contents. Screen observation app exclusions also hide it.")
                if model.dictationFieldControlEnabled {
                    StatusRow(title: "Field microphone", value: model.dictationFieldControlStatus, positive: nil)
                }
                StatusRow(
                    title: "Shortcut",
                    value: model.dictationShortcutStatus,
                    positive: model.dictationShortcutStatus.contains("Unavailable") ? false : nil
                )
                Picker("Preferred dictation shortcut", selection: Binding(
                    get: { model.dictationShortcutPreference },
                    set: { model.setDictationShortcutPreference($0) }
                )) {
                    ForEach(GlobalShortcutController.dictationChoices) { choice in
                        Text(choice.label).tag(choice.id)
                    }
                }
                .pickerStyle(.menu)
                .accessibilityLabel("Preferred universal dictation shortcut")
                Text("Dictation uses on-device speech recognition. Sage inserts only into a supported focused text field and refuses password fields or changed focus.")
                    .font(.system(size: 12))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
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
                value: model.microphonePermissionLabel,
                positive: model.microphonePermissionLabel == "Allowed"
            )
            Divider()
            StatusRow(
                title: "Speech recognition",
                value: model.speechPermissionLabel,
                positive: model.speechPermissionLabel == "Allowed"
            )
            Divider()
            StatusRow(
                title: "Credential storage",
                value: "Local files",
                positive: nil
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
                Text(accessibilityRequested
                     ? "Sage has already asked macOS once. If access is still off, enable Sage in System Settings → Privacy & Security → Accessibility, then return here. Sage will not repeat the system prompt."
                     : "Allows Sage to interact with app controls and insert dictated text. Sage will ask macOS when you enable this feature.")
                    .font(.system(size: 11.5))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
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
            title: "Local data",
            systemImage: "internaldrive"
        ) {
            StatusRow(title: "Storage", value: "Application Support", positive: nil)
            Divider()
            StatusRow(title: "IPC key", value: "Owner-only", positive: nil)
            if let paths = try? SageRuntimePaths.current() {
                Text(paths.dataDirectory.path).font(.system(size: 11, design: .monospaced))
                    .foregroundStyle(SageTheme.muted).textSelection(.enabled)
                Button("Show diagnostic logs…") {
                    NSWorkspace.shared.activateFileViewerSelecting([paths.dataDirectory.appendingPathComponent("logs")])
                }.buttonStyle(SageBorderedButtonStyle())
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
    let systemImage: String
    @ViewBuilder let content: Content

    init(
        title: String,
        systemImage: String,
        @ViewBuilder content: () -> Content
    ) {
        self.title = title
        self.systemImage = systemImage
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: SageLayout.regularSpacing) {
            HStack(spacing: 10) {
                Image(systemName: systemImage)
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.secondary)
                    .frame(width: 27, height: 27)
                    .background(SageTheme.hoverFill, in: RoundedRectangle(cornerRadius: SageLayout.smallRadius, style: .continuous))
                Text(title)
                    .font(.system(size: 14, weight: .semibold))
            }
            content
        }
        .padding(16)
        .background(SageTheme.card, in: RoundedRectangle(cornerRadius: SageLayout.panelRadius, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: SageLayout.panelRadius, style: .continuous)
                .stroke(SageTheme.stroke, lineWidth: 1)
        }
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
        .padding(.vertical, 2)
    }
}
