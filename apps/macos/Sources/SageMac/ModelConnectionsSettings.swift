import SwiftUI

struct ModelConnectionsSettings: View {
    @Bindable var model: AppModel
    @State private var removal: RemovalCandidate?

    private struct RemovalCandidate {
        let id: String
        let name: String
        let revision: UInt64
    }

    var body: some View {
        SettingsCard(title: "Models", systemImage: "cpu") {
            if let state = model.modelConfiguration, !state.storageLocked {
                Toggle("Cloud inference", isOn: Binding(
                    get: { !state.cloudModelsDisabled },
                    set: { enabled in model.setCloudInference(enabled, expectedRevision: state.revision) }
                ))
                .help("Allow approved model requests to leave this Mac")
                if !state.connections.isEmpty || state.startupAvailable || state.nativePackageSaved {
                    HStack {
                        Text(selectionLabel(state))
                            .font(.system(size: 12))
                            .foregroundStyle(SageTheme.muted)
                        Spacer()
                        if state.selection == .modelSelectionConnection
                            || state.selection == .modelSelectionNativePackage
                            || (state.selection == .modelSelectionStartup && state.startupAvailable) {
                            Button("Turn off") {
                                model.selectModelConnection(.modelSelectionDisabled, expectedRevision: state.revision)
                            }
                            .buttonStyle(.plain)
                            .font(.system(size: 12))
                        }
                    }
                }
                if state.nativePackageSaved {
                    let selected = state.selection == .modelSelectionNativePackage
                    HStack(spacing: 10) {
                        Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                            .foregroundStyle(selected ? SageTheme.accent : SageTheme.muted)
                        Text("Sage Local · Qwen3.5").font(.system(size: 13, weight: .medium))
                        Spacer()
                        if !selected && state.nativeImportAvailable {
                            Button("Use") {
                                model.selectModelConnection(.modelSelectionNativePackage, expectedRevision: state.revision)
                            }
                        }
                        Button("Remove") { model.forgetNativeModel(expectedRevision: state.revision) }
                            .help("Remove the saved package selection from Sage")
                    }
                    .padding(12)
                    .background(SageTheme.hoverFill, in: RoundedRectangle(cornerRadius: 10))
                }
                if state.startupAvailable {
                    HStack(spacing: 10) {
                        Image(systemName: state.selection == .modelSelectionStartup ? "checkmark.circle.fill" : "circle")
                            .foregroundStyle(state.selection == .modelSelectionStartup ? SageTheme.accent : SageTheme.muted)
                        Text(state.startupDisplayName).font(.system(size: 13, weight: .medium))
                        Spacer()
                        Button("Use") {
                            model.selectModelConnection(.modelSelectionStartup, expectedRevision: state.revision)
                        }
                        .disabled(state.selection == .modelSelectionStartup)
                    }
                    .padding(12)
                    .background(SageTheme.hoverFill, in: RoundedRectangle(cornerRadius: 10))
                }
                ForEach(state.connections, id: \.connectionID) { connection in
                    connectionRow(connection, state: state)
                }
                if state.connections.isEmpty && !state.startupAvailable && !state.nativePackageSaved {
                    Text("No models connected")
                        .font(.system(size: 12)).foregroundStyle(SageTheme.muted)
                }
                if state.pendingCredentialCleanup > 0 {
                    Label("Saved keys need removal", systemImage: "exclamationmark.circle")
                        .font(.system(size: 12)).foregroundStyle(SageTheme.warning)
                    Button("Retry key removal") { model.retryModelKeyRemoval(expectedRevision: state.revision) }
                        .buttonStyle(SageBorderedButtonStyle())
                }
            } else if model.modelSetupAvailable {
                Button("Load saved connections") { model.refreshModelConfiguration(unlock: true) }
                    .buttonStyle(SageBorderedButtonStyle())
            } else {
                Text("Reconnect Sage to manage models.")
                    .font(.system(size: 12)).foregroundStyle(SageTheme.muted)
            }

            HStack {
                Button("Add connection") { model.openModelConnectionEditor() }
                    .buttonStyle(SagePrimaryButtonStyle())
                    .disabled(!model.modelSetupAvailable || model.pendingDecision != nil
                              || (model.modelConfiguration?.connections.count ?? 0) >= 8)
                if let state = model.modelConfiguration, !state.storageLocked, state.nativeImportAvailable {
                    Button("Load local model") { model.chooseNativeModel(expectedRevision: state.revision) }
                        .buttonStyle(SageBorderedButtonStyle())
                        .disabled(model.pendingDecision != nil)
                }
                Spacer()
                Button { model.refreshModelConfiguration() } label: {
                    Image(systemName: "arrow.clockwise").frame(width: 24, height: 24)
                }
                .buttonStyle(SageSidebarButtonStyle())
                .help("Refresh models")
                .accessibilityLabel("Refresh models")
                .disabled(!model.modelSetupAvailable)
            }
            if !model.modelConfigurationStatus.isEmpty {
                HStack(spacing: 8) {
                    if model.modelConfigurationBusy { ProgressView().controlSize(.mini) }
                    Text(model.modelConfigurationStatus)
                        .font(.system(size: 12)).foregroundStyle(SageTheme.muted)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .disabled(model.modelConfigurationBusy)
        .onAppear { model.refreshModelConfiguration() }
        .confirmationDialog("Remove model connection?", isPresented: Binding(
            get: { removal != nil }, set: { if !$0 { removal = nil } }
        ), titleVisibility: .visible) {
            if let removal {
                Button("Remove “\(removal.name)”", role: .destructive) {
                    model.removeModelConnection(id: removal.id, expectedRevision: removal.revision)
                    self.removal = nil
                }
            }
            Button("Cancel", role: .cancel) { removal = nil }
        } message: {
            Text("Remove this connection and its saved key from this Mac?")
        }
    }

    private func connectionRow(_ connection: Sage_Ipc_V2_ModelConnectionInfo, state: Sage_Ipc_V2_ModelConfigurationState) -> some View {
        let selected = state.selection == .modelSelectionConnection && state.selectedConnectionID == connection.connectionID
        return HStack(alignment: .top, spacing: 10) {
            Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                .foregroundStyle(selected ? SageTheme.accent : SageTheme.muted)
                .padding(.top, 2)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 4) {
                Text(connection.name).font(.system(size: 13, weight: .medium))
                Text(connection.model + " · " + (URL(string: connection.endpoint)?.host ?? connection.endpoint))
                    .font(.system(size: 11.5)).foregroundStyle(SageTheme.muted)
                    .lineLimit(2).textSelection(.enabled)
                if connection.removalPending {
                    Text("Key removal pending").font(.system(size: 11.5)).foregroundStyle(SageTheme.warning)
                }
            }
            Spacer(minLength: 10)
            Menu {
                if connection.removalPending {
                    Button("Retry removal") { model.removeModelConnection(id: connection.connectionID, expectedRevision: state.revision) }
                } else {
                    Button(selected ? "Reconnect" : "Use model") {
                        model.selectModelConnection(.modelSelectionConnection, id: connection.connectionID, expectedRevision: state.revision)
                    }
                    Button("Edit…") { model.openModelConnectionEditor(connection) }
                    Divider()
                    Button("Remove…", role: .destructive) {
                        removal = RemovalCandidate(id: connection.connectionID, name: connection.name, revision: state.revision)
                    }
                }
            } label: { Image(systemName: "ellipsis").frame(width: 26, height: 26) }
            .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
            .accessibilityLabel("Actions for \(connection.name)")
        }
        .padding(12)
        .background(SageTheme.hoverFill, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .stroke(selected ? SageTheme.accent.opacity(0.3) : Color.clear)
        }
        .accessibilityElement(children: .contain)
        .accessibilityValue(selected ? "Active model" : "Inactive model")
    }

    private func selectionLabel(_ state: Sage_Ipc_V2_ModelConfigurationState) -> String {
        switch state.selection {
        case .modelSelectionDisabled: return "Off"
        case .modelSelectionConnection: return "Active model"
        case .modelSelectionNativePackage: return "Local model selected"
        case .modelSelectionStartup: return state.startupAvailable ? "Active model" : "No active model"
        default: return "No active model"
        }
    }
}

struct ModelConnectionEditor: View {
    @Bindable var model: AppModel
    @Environment(\.dismiss) private var dismiss
    @State private var connectionID: String
    @State private var revision: UInt64
    @State private var name: String
    @State private var serviceURL: String
    @State private var modelID: String
    @State private var apiKey = ""
    @State private var useForAnswers: Bool
    private let editing: Bool

    init(model: AppModel, connection: Sage_Ipc_V2_ModelConnectionInfo?, expectedRevision: UInt64) {
        self.model = model
        editing = connection != nil
        _connectionID = State(initialValue: connection?.connectionID ?? UUID().uuidString.lowercased())
        _revision = State(initialValue: expectedRevision)
        _name = State(initialValue: connection?.name ?? "Local LLM")
        _serviceURL = State(initialValue: connection?.baseURL ?? "http://127.0.0.1:11434/api/chat")
        _modelID = State(initialValue: connection?.model ?? "")
        _useForAnswers = State(initialValue: connection == nil || model.modelConfiguration?.selectedConnectionID == connection?.connectionID)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            Text(editing ? "Edit model" : "Add model")
                .font(.system(size: 21, weight: .semibold))
                .accessibilityAddTraits(.isHeader)
            field("Name") { TextField("Local LLM", text: $name) }
            field("Endpoint") {
                TextField("http://127.0.0.1:11434/api/chat", text: $serviceURL)
                    .help("Full /api/chat, /chat/completions, or /responses URL. The model must support structured JSON output.")
            }
            field("Model ID") { TextField("e.g. qwen3.5:2b", text: $modelID) }
            field("API key") {
                SecureField(editing ? "Leave blank to keep saved key" : "Optional for local models", text: $apiKey)
                    .help("Changing a hosted endpoint requires its key again.")
            }
            Toggle("Use this model", isOn: $useForAnswers)
                .font(.system(size: 12.5))
                .toggleStyle(SageSettingsToggleStyle())
            if !isLoopback {
                Label("Hosted requests require approval.", systemImage: "hand.raised")
                    .font(.system(size: 11.5)).foregroundStyle(SageTheme.muted)
            }
            if !model.modelConfigurationStatus.isEmpty {
                HStack(spacing: 8) {
                    if model.modelConfigurationBusy { ProgressView().controlSize(.mini) }
                    Text(model.modelConfigurationStatus).font(.system(size: 12)).foregroundStyle(SageTheme.muted)
                }
            }
            HStack {
                Button("Cancel", role: .cancel) { apiKey = ""; dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Save") {
                    model.saveModelConnection(id: connectionID, expectedRevision: revision,
                        name: name.trimmingCharacters(in: .whitespacesAndNewlines),
                        model: modelID.trimmingCharacters(in: .whitespacesAndNewlines),
                        baseURL: serviceURL.trimmingCharacters(in: .whitespacesAndNewlines),
                        apiKey: apiKey.trimmingCharacters(in: .whitespacesAndNewlines), select: useForAnswers)
                    apiKey = ""
                }
                .buttonStyle(SagePrimaryButtonStyle())
                .disabled(!canSave)
                .keyboardShortcut(.defaultAction)
            }
        }
        .padding(28).frame(width: 490)
        .background(SageTheme.canvas)
        .disabled(model.modelConfigurationBusy)
        .interactiveDismissDisabled(model.modelConfigurationBusy)
        .onDisappear { apiKey = "" }
    }

    private var canSave: Bool {
        model.modelSetupAvailable && !name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !modelID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !serviceURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && (editing || isLoopback || !apiKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
    }

    private var isLoopback: Bool {
        guard let url = URL(string: serviceURL.trimmingCharacters(in: .whitespacesAndNewlines)),
              ["http", "https"].contains(url.scheme?.lowercased() ?? ""),
              url.user == nil, url.password == nil else { return false }
        return ["localhost", "127.0.0.1", "::1", "[::1]"].contains(url.host?.lowercased() ?? "")
    }

    private func field<Content: View>(_ title: String, @ViewBuilder content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title).font(.system(size: 12, weight: .medium)).foregroundStyle(SageTheme.muted)
            content().textFieldStyle(.plain).modifier(SageInputSurface()).accessibilityLabel(title)
        }
    }
}
