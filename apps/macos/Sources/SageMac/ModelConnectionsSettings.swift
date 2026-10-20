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
        SettingsCard(title: "Model answers", systemImage: "bubble.left.and.text.bubble.right") {
            if let state = model.modelConfiguration, !state.storageLocked {
                HStack {
                    Text(selectionLabel(state)).font(.system(size: 12.5, weight: .medium))
                    Spacer()
                    if state.selection == .modelSelectionConnection
                        || (state.selection == .modelSelectionStartup && state.startupAvailable) {
                        Button("Turn off") {
                            model.selectModelConnection(.modelSelectionDisabled, expectedRevision: state.revision)
                        }
                        .buttonStyle(.plain)
                        .font(.system(size: 12))
                    }
                }
                if state.startupAvailable {
                    HStack(spacing: 10) {
                        Image(systemName: state.selection == .modelSelectionStartup ? "checkmark.circle.fill" : "circle")
                            .foregroundStyle(state.selection == .modelSelectionStartup ? SageTheme.accent : SageTheme.muted)
                        Text(state.startupDisplayName).font(.system(size: 12))
                        Spacer()
                        Button("Use") {
                            model.selectModelConnection(.modelSelectionStartup, expectedRevision: state.revision)
                        }
                        .disabled(state.selection == .modelSelectionStartup)
                    }
                }
                ForEach(state.connections, id: \.connectionID) { connection in
                    connectionRow(connection, state: state)
                }
                if state.connections.isEmpty && !state.startupAvailable {
                    Text("Connect a service to ask questions and plan tasks with a model.")
                        .font(.system(size: 12)).foregroundStyle(SageTheme.muted)
                }
                if state.pendingCredentialCleanup > 0 {
                    Label("Some unused keys still need removal from local storage.", systemImage: "exclamationmark.circle")
                        .font(.system(size: 12)).foregroundStyle(SageTheme.warning)
                    Button("Retry key removal") { model.retryModelKeyRemoval(expectedRevision: state.revision) }
                        .buttonStyle(SageBorderedButtonStyle())
                }
            } else if model.modelSetupAvailable {
                Text("Model connections are saved privately on this Mac.")
                    .font(.system(size: 12)).foregroundStyle(SageTheme.muted)
                Button("Load saved connections") { model.refreshModelConfiguration(unlock: true) }
                    .buttonStyle(SageBorderedButtonStyle())
            } else {
                Text("Model setup is available after Sage reconnects.")
                    .font(.system(size: 12)).foregroundStyle(SageTheme.muted)
            }

            HStack {
                Button("Connect a model…") { model.openModelConnectionEditor() }
                    .buttonStyle(.borderedProminent)
                    .disabled(!model.modelSetupAvailable || model.pendingDecision != nil
                              || (model.modelConfiguration?.connections.count ?? 0) >= 8)
                Spacer()
                Button("Refresh") { model.refreshModelConfiguration() }
                    .buttonStyle(.plain).font(.system(size: 12))
                    .disabled(!model.modelSetupAvailable)
            }
            Text("Saving does not contact the server. On-device requests stay on this Mac. Hosted requests require approval for the exact destination and data. Sage uses only the selected connection.")
                .font(.system(size: 11.5)).foregroundStyle(SageTheme.muted)
                .fixedSize(horizontal: false, vertical: true)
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
            Text("This removes the connection and its saved key from this Mac. Data already sent to a service cannot be recalled.")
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
                } else if selected {
                    Text("Selected for model answers")
                        .font(.system(size: 11)).foregroundStyle(SageTheme.muted)
                }
            }
            Spacer(minLength: 10)
            Menu {
                if connection.removalPending {
                    Button("Retry removal") { model.removeModelConnection(id: connection.connectionID, expectedRevision: state.revision) }
                } else {
                    Button(selected ? "Reconnect" : "Use for model answers") {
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
        .accessibilityElement(children: .contain)
    }

    private func selectionLabel(_ state: Sage_Ipc_V2_ModelConfigurationState) -> String {
        switch state.selection {
        case .modelSelectionDisabled: return "Model answers are off"
        case .modelSelectionConnection: return "A saved model is selected"
        case .modelSelectionStartup: return state.startupAvailable ? "An existing model is selected" : "No model is selected"
        default: return "No model is selected"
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
            VStack(alignment: .leading, spacing: 7) {
                Text(editing ? "Edit model connection" : "Connect a model")
                    .font(.system(size: 21, weight: .semibold))
                Text("Connect one model server with structured JSON output. Enter its full Ollama, Chat Completions or Responses endpoint; Sage never switches protocols or servers after a failure.")
                    .font(.system(size: 12.5)).foregroundStyle(SageTheme.muted)
            }
            field("Connection name") { TextField("Local LLM", text: $name) }
            field("Service URL") { TextField("http://127.0.0.1:11434/api/chat", text: $serviceURL) }
            field("Model ID") { TextField("The model ID advertised by your server", text: $modelID) }
            field("API key") { SecureField(editing ? "Leave blank to keep the saved key" : "Optional for an on-device server", text: $apiKey) }
            if editing {
                Text("Changing a hosted service URL requires entering its key again. Keys are never copied to another server.")
                    .font(.system(size: 11.5)).foregroundStyle(SageTheme.muted)
            }
            Toggle("Use for model answers", isOn: $useForAnswers)
                .font(.system(size: 12.5))
            Text("Use /api/chat for on-device Ollama: thinking is off, context is limited to 8,192 tokens, and the model unloads after two idle minutes. Use /chat/completions or /responses explicitly for those protocols. Hosted requests require approval before data is sent.")
                .font(.system(size: 12)).foregroundStyle(SageTheme.muted)
                .fixedSize(horizontal: false, vertical: true)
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
                Button("Save connection") {
                    model.saveModelConnection(id: connectionID, expectedRevision: revision,
                        name: name.trimmingCharacters(in: .whitespacesAndNewlines),
                        model: modelID.trimmingCharacters(in: .whitespacesAndNewlines),
                        baseURL: serviceURL.trimmingCharacters(in: .whitespacesAndNewlines),
                        apiKey: apiKey.trimmingCharacters(in: .whitespacesAndNewlines), select: useForAnswers)
                    apiKey = ""
                }
                .buttonStyle(.borderedProminent)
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
            content().textFieldStyle(.roundedBorder).accessibilityLabel(title)
        }
    }
}
