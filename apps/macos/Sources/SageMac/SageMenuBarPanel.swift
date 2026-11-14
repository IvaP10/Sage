import AppKit
import SwiftUI

struct SageMenuBarPanel: View {
    @Bindable var model: AppModel
    let openSage: () -> Void
    let openNewChat: () -> Void
    let openCompanion: () -> Void
    let openSettings: () -> Void
    let openPairing: () -> Void
    let openAirDrop: () -> Void
    let openDevices: () -> Void
    let openSharing: () -> Void

    @Environment(\.dismiss) private var dismiss
    @FocusState private var requestFocused: Bool
    @State private var request = ""
    @State private var toolsExpanded = false

    private var canSubmit: Bool {
        model.connectionState == .connected
            && model.interactionModeReady
            && !model.storageLocked
            && !model.isSubmitting
            && model.pendingDecision == nil
            && !request.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            header
            requestField
            HStack(spacing: 8) {
                actionButton("New chat", symbol: "square.and.pencil", action: openNewChatAndDismiss)
                actionButton("Companion", symbol: "waveform", action: openCompanionAndDismiss)
            }

            if model.connectionState != .connected {
                connectionNotice
            }
            if model.tasks.contains(where: { !TaskPresentation.isFinished($0.status) }) || model.stoppingAllTasks || model.airDropTransfer.isBusy || model.companionSharing.hasUnsettledWork {
                Button(action: model.stopAllTasks) {
                    Label(model.stoppingAllTasks ? "Stopping…" : "Stop all tasks", systemImage: "stop.circle.fill")
                }.buttonStyle(SageBorderedButtonStyle(destructive: true))
            }

            DisclosureGroup(isExpanded: $toolsExpanded) {
                toolList
            } label: {
                Label("Tools and devices", systemImage: "slider.horizontal.3")
                    .font(.system(size: 12.5, weight: .medium))
                    .foregroundStyle(.secondary)
            }
            .tint(.secondary)

            Divider()
            HStack(spacing: 8) {
                Button(action: openSettingsAndDismiss) {
                    Label("Settings", systemImage: "gearshape")
                        .font(.system(size: 12.5, weight: .medium))
                }
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
                Spacer(minLength: 0)
                Button("Quit Sage") { NSApplication.shared.terminate(nil) }
                    .buttonStyle(.plain)
                    .font(.system(size: 12.5, weight: .medium))
                    .foregroundStyle(.secondary)
            }
        }
        .padding(14)
        .frame(width: 324)
        .preferredColorScheme(.dark)
        .tint(SageTheme.accent)
    }

    private var header: some View {
        HStack(spacing: 9) {
            SageLogo(size: 23)
                .padding(4)
                .background(SageTheme.hoverFill, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            Text("Sage")
                .font(.system(size: 14, weight: .semibold))
                .tracking(-0.2)
            Spacer(minLength: 8)
            Button(action: openMain) {
                Image(systemName: "arrow.up.right.square")
                    .font(.system(size: 12, weight: .medium))
                    .frame(width: 26, height: 26)
                    .contentShape(RoundedRectangle(cornerRadius: 7, style: .continuous))
            }
            .buttonStyle(SageSidebarButtonStyle())
            .help("Open Sage")
            .accessibilityLabel("Open Sage")
            if !model.learningCandidates.isEmpty, model.learningSessionID == nil {
                SageStatusMark(
                    title: "\(model.learningCandidates.count) to review",
                    symbol: "checkmark.shield",
                    tint: SageTheme.warning
                )
            }
        }
    }

    private var requestField: some View {
        HStack(spacing: 9) {
            TextField("Ask Sage…", text: $request, axis: .vertical)
                .font(.system(size: 13))
                .lineLimit(1...4)
                .textFieldStyle(.plain)
                .focused($requestFocused)
                .onSubmit(submitRequest)
                .accessibilityLabel("Ask Sage from the menu bar")

            Button(action: submitRequest) {
                Image(systemName: "arrow.up")
                    .font(.system(size: 12, weight: .semibold))
                    .frame(width: 28, height: 28)
            }
            .buttonStyle(SageCircleButtonStyle(fill: SageTheme.primaryAction, foreground: SageTheme.primaryActionInk))
            .disabled(!canSubmit)
            .help("Start a new task")
        }
        .padding(.leading, 11)
        .padding(.trailing, 5)
        .padding(.vertical, 5)
        .background(SageTheme.inputFill, in: RoundedRectangle(cornerRadius: 13, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 13, style: .continuous)
                .stroke(requestFocused ? SageTheme.accent.opacity(0.65) : SageTheme.stroke, lineWidth: 1)
        }
        .onTapGesture { requestFocused = true }
    }

    @ViewBuilder
    private var connectionNotice: some View {
        HStack(spacing: 8) {
            if model.connectionState == .starting {
                ProgressView().controlSize(.mini)
                Text("Starting Sage…")
            } else {
                Image(systemName: "wifi.slash")
                    .foregroundStyle(SageTheme.danger)
                Text("Sage is offline")
                Spacer(minLength: 4)
                Button("Reconnect", action: model.reconnect)
                    .buttonStyle(.plain)
                    .font(.system(size: 11, weight: .semibold))
            }
        }
        .font(.system(size: 11.5))
        .foregroundStyle(.secondary)
        .accessibilityElement(children: .contain)
    }

    private var toolList: some View {
        ScrollView(.vertical) {
            VStack(alignment: .leading, spacing: 12) {
                Button("Send to iPhone…") {
                    dismiss()
                    openAirDrop()
                }
                Button("Device defaults…") {
                    dismiss()
                    openDevices()
                }
                Button(model.companionSharing.transfers.contains(where: { $0.phase == "incoming_review" }) ? "Review incoming share…" : "Share with paired device…", action: openSharing)

                Button(model.worldModelBusy ? "Discovering current app…" : "Discover current app") {
                    model.discoverCurrentApplication()
                }
                .disabled(model.worldModelBusy || model.learningSessionID != nil)

                Button("Browser discovery") { model.discoverPairedBrowser() }
                    .disabled(true)
                    .help("Available after browser setup is complete.")

                Button(model.worldModelBusy ? "Discovering local renderers…" : "Discover local media renderers") {
                    model.discoverLocalMediaRenderers()
                }
                .disabled(model.worldModelBusy || model.learningSessionID != nil)
                .help("Searches the local network for media devices. Discovery does not authorize control.")

                Button(model.peerDiscoveryBusy ? "Searching for Sage devices…" : "Discover Sage devices") {
                    model.discoverSagePeers()
                }
                .disabled(model.worldModelBusy || !model.sagePeerDiscoveryAvailable)
                .help("Finds Sage devices on the local network. Pairing is a separate step.")

                Button("Pair Sage devices…", action: openPairingAndDismiss)
                    .disabled(!model.sagePeerPairingAvailable)

                if !model.sagePeerCandidates.isEmpty {
                    toolSection("Unpaired Sage devices") {
                        Text("These devices have not been paired.")
                            .foregroundStyle(.secondary)
                        ForEach(model.sagePeerCandidates) { candidate in
                            VStack(alignment: .leading, spacing: 3) {
                                Text("Peer \(candidate.shortID)…")
                                Text(candidate.pairingAddress)
                                Text("Expires \(Date(timeIntervalSince1970: Double(candidate.expiresAtUnixMs) / 1_000), style: .relative)")
                            }
                            .font(.system(size: 11))
                        }
                    }
                }

                if !model.upnpRendererCandidates.isEmpty {
                    toolSection("Local media devices") {
                        ForEach(model.upnpRendererCandidates) { candidate in
                            VStack(alignment: .leading, spacing: 4) {
                                Text(candidate.friendlyName)
                                Text("\(candidate.manufacturer ?? "Unknown maker") · \(candidate.modelName ?? candidate.deviceType)")
                                    .foregroundStyle(.secondary)
                                if let state = model.upnpRendererTransportStates[candidate.id] {
                                    Text("Reported playback: \(state)").foregroundStyle(.secondary)
                                }
                                if let formats = model.upnpRendererProtocolSummaries[candidate.id] {
                                    Text("Receiver formats: \(formats)").foregroundStyle(.secondary)
                                }
                                Button("Read playback state") { model.observeRendererTransport(candidate) }
                                    .disabled(model.worldModelBusy || model.learningSessionID != nil)
                                if candidate.connectionManagerServiceType != nil {
                                    Button("Read receiver formats") { model.observeRendererProtocolInfo(candidate) }
                                        .disabled(model.worldModelBusy || model.learningSessionID != nil)
                                }
                            }
                            .font(.system(size: 11))
                        }
                    }
                }

                if !model.controllerDrafts.isEmpty {
                    toolSection("Controller drafts") {
                        Text("Review a saved draft before running it. Every action still needs fresh approval.")
                            .foregroundStyle(.secondary)
                        ForEach(model.controllerDrafts) { draft in
                            Button("\(draft.systemLabel) · \(draft.stepCount) steps") {
                                openSage()
                                model.inspectControllerDraft(draft)
                            }
                            .disabled(model.worldModelBusy || model.pendingDecision != nil)
                        }
                    }
                }

                if !model.learningCandidates.isEmpty, model.learningSessionID == nil {
                    toolSection("Learning inbox") {
                        Text("Sage found controls that may support a reversible test in \(model.learningCandidates[0].systemLabel). Nothing has been activated.")
                            .foregroundStyle(.secondary)
                        ForEach(model.learningCandidates) { candidate in
                            Button("Review test: \(candidate.label)") {
                                model.approveLearningCandidate(candidate)
                            }
                            .disabled(model.worldModelBusy)
                        }
                    }
                }

                if let candidate = model.learningApprovedCandidate,
                   model.learningSessionID != nil {
                    toolSection("Approved learning session") {
                        Text("\(candidate.systemLabel) · \(candidate.label)")
                        if let expiresAt = model.learningExpiresAt {
                            Text("Expires \(expiresAt, style: .relative). Stop, lock, or adapter disconnect ends the session.")
                        } else {
                            Text("Approval is limited to this control and expires within 10 minutes.")
                        }
                        Button(model.worldModelBusy ? "Probe settling…" : "Run one reversible test") {
                            model.runApprovedLearningProbe()
                        }
                        .disabled(model.worldModelBusy)
                        Button("Stop and revoke approval") { model.stopLearningSession() }
                            .disabled(model.worldModelBusy)
                    }
                }

                if !model.worldModelStatus.isEmpty {
                    Text(model.worldModelStatus)
                        .font(.system(size: 11))
                        .foregroundStyle(.secondary)
                        .lineLimit(3)
                        .textSelection(.enabled)
                }
            }
            .font(.system(size: 12))
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.top, 8)
        }
        .frame(maxHeight: 280)
    }

    private func toolSection<Content: View>(
        _ title: String,
        @ViewBuilder content: () -> Content
    ) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title)
                .font(.system(size: 11, weight: .semibold))
                .foregroundStyle(.secondary)
            content()
        }
        .padding(.top, 3)
    }

    private func actionButton(_ title: String, symbol: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Label(title, systemImage: symbol)
                .font(.system(size: 11.5, weight: .medium))
                .frame(maxWidth: .infinity)
                .frame(height: 32)
                .contentShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
        }
        .buttonStyle(SageSidebarButtonStyle())
        .overlay {
            RoundedRectangle(cornerRadius: 8, style: .continuous).stroke(SageTheme.stroke, lineWidth: 1)
        }
    }

    private func submitRequest() {
        let trimmedRequest = request.trimmingCharacters(in: .whitespacesAndNewlines)
        guard canSubmit, !trimmedRequest.isEmpty else { return }
        model.newTask()
        guard model.submitCompanionRequest(trimmedRequest) else { return }
        request = ""
        dismiss()
        openSage()
    }

    private func openMain() {
        dismiss()
        openSage()
    }

    private func openNewChatAndDismiss() {
        dismiss()
        openNewChat()
    }

    private func openCompanionAndDismiss() {
        dismiss()
        openCompanion()
    }

    private func openSettingsAndDismiss() {
        dismiss()
        openSettings()
    }

    private func openPairingAndDismiss() {
        dismiss()
        openPairing()
    }
}
