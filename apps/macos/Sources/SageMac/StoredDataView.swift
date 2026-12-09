import SwiftUI

struct StoredDataPresentation {
    let taskID: String
    var requestID: String?
    var inventory: Sage_Ipc_V2_StoredDataInventory?
    var error: String?
}

struct SageStoredDataView: View {
    let model: AppModel
    let taskID: String
    @Environment(\.openWindow) private var openWindow
    @State private var manager: Manager?

    private enum Manager: String, Identifiable {
        case memory, automation, models

        var id: Self { self }
    }

    private var canLoad: Bool {
        model.supportsStoredData && !model.storageLocked
    }

    private var loadsAutomatically: Bool {
        canLoad && (taskID.isEmpty || model.selectedTaskID == taskID)
    }

    var body: some View {
        Group {
            if model.storageLocked {
                Button("Open protected history", action: model.unlockHistory)
                    .buttonStyle(SageBorderedButtonStyle())
                    .disabled(model.isOpeningProtectedHistory)
            } else if let state = model.storedData, state.taskID == taskID {
                if let inventory = state.inventory {
                    categories(inventory)
                } else if let error = state.error {
                    VStack(alignment: .leading, spacing: 8) {
                        Text(verbatim: error).font(SageTypography.secondary)
                        Button("Retry", action: reload).buttonStyle(SageBorderedButtonStyle())
                    }
                } else {
                    ProgressView("Reading stored data…").controlSize(.small)
                }
            } else if loadsAutomatically {
                ProgressView("Reading stored data…").controlSize(.small)
            } else {
                Button("View stored data", action: reload).buttonStyle(SageBorderedButtonStyle())
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.bottom, 12)
        .task(id: loadsAutomatically) {
            if loadsAutomatically { reload() }
        }
        .sheet(item: $manager, onDismiss: reload) { destination in
            VStack(spacing: 0) {
                HStack {
                    Spacer()
                    Button("Done") { manager = nil }.keyboardShortcut(.cancelAction)
                }
                .padding(16)
                ScrollView {
                    VStack(alignment: .leading) {
                        switch destination {
                        case .memory: MemorySettingsView(model: model, initiallyManaging: true)
                        case .automation: WorkflowSettingsView(model: model)
                        case .models: ModelConnectionsSettings(model: model)
                        }
                    }
                    .padding(.horizontal, 20)
                    .padding(.bottom, 20)
                }
            }
            .frame(minWidth: 460, idealWidth: 570, minHeight: 320, idealHeight: 520)
        }
    }

    private func reload() {
        model.showStoredData(taskID: taskID)
    }

    private func categories(_ inventory: Sage_Ipc_V2_StoredDataInventory) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            section("Chats") {
                count("Current chats", inventory.chats)
                count("Archived chats", inventory.archivedChats)
                count("Messages", inventory.messages)
                if model.settingsVisible {
                    Button("Browse chats") { model.settingsVisible = false }
                }
            }
            section("Memory") {
                count("Preferences", inventory.preferences)
                count("Saved facts", inventory.savedMemory)
                count("Past task memories", inventory.episodicMemory)
                Button("Manage memories") { manager = .memory }
            }
            section("Activity") {
                count("Task runs", inventory.taskRuns)
            }
            section("Automation") {
                count("Skills", inventory.skills)
                count("Workflows", inventory.workflows)
                count("Schedules", inventory.schedules)
                Button("Manage automation") { manager = .automation }
            }
            section("Device and model settings") {
                count("Saved devices", inventory.savedDevices)
                Button("Manage devices") { openWindow(id: "device-defaults") }
                count("Saved model connections", inventory.modelConnections)
                Button("Manage models") { manager = .models }
            }
            Button("Refresh counts", action: reload)
        }
        .buttonStyle(SageBorderedButtonStyle())
    }

    private func section<Content: View>(_ title: String, @ViewBuilder content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(title).font(.callout.weight(.semibold)).accessibilityAddTraits(.isHeader)
            content()
        }
    }

    private func count(_ title: String, _ value: UInt64) -> some View {
        LabeledContent(title, value: value.formatted()).font(SageTypography.secondary)
    }
}
