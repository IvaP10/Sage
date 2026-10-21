import AppKit
import SwiftUI

@MainActor
final class CompanionOverlayController {
    private weak var model: AppModel?
    private let openMainWindow: @MainActor () -> Void
    private var panel: CompanionPanel?

    init(model: AppModel, openMainWindow: @escaping @MainActor () -> Void) {
        self.model = model
        self.openMainWindow = openMainWindow
    }

    func toggle() {
        if panel?.isVisible == true {
            hide()
        } else {
            show()
        }
    }

    func show() {
        guard let model else { return }
        let panel = panel ?? makePanel(model: model)
        position(panel)
        panel.orderFrontRegardless()
        panel.makeKey()
    }

    func hide() {
        panel?.orderOut(nil)
    }

    private func makePanel(model: AppModel) -> CompanionPanel {
        let panel = CompanionPanel(
            contentRect: NSRect(x: 0, y: 0, width: 610, height: 228),
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        panel.level = .floating
        panel.isFloatingPanel = true
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = true
        panel.hidesOnDeactivate = false
        panel.becomesKeyOnlyIfNeeded = false
        panel.isMovableByWindowBackground = true
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        panel.contentView = NSHostingView(
            rootView: CompanionInputView(
                model: model,
                onDismiss: { [weak self] in self?.hide() },
                onSubmit: { [weak self] request in
                    guard model.submitCompanionRequest(request) else { return false }
                    self?.hide()
                    return true
                },
                onOpenMainWindow: { [weak self] in
                    self?.hide()
                    self?.openMainWindow()
                }
            )
        )
        self.panel = panel
        return panel
    }

    private func position(_ panel: NSPanel) {
        let pointer = NSEvent.mouseLocation
        let screen = NSScreen.screens.first(where: { $0.frame.contains(pointer) }) ?? NSScreen.main
        guard let visible = screen?.visibleFrame else { return }
        let minimumX = visible.minX + 12
        let maximumX = visible.maxX - panel.frame.width - 12
        let desiredX = pointer.x - panel.frame.width / 2
        let abovePointer = pointer.y - panel.frame.height - 18
        let desiredY = abovePointer >= visible.minY + 8 ? abovePointer : pointer.y + 18
        let minimumY = visible.minY + 8
        let maximumY = visible.maxY - panel.frame.height - 8
        panel.setFrameOrigin(
            NSPoint(
                x: min(max(desiredX, minimumX), maximumX),
                y: min(max(desiredY, minimumY), maximumY)
            )
        )
    }
}

@MainActor
private final class CompanionPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { false }
}

@MainActor
private struct CompanionInputView: View {
    @Bindable var model: AppModel
    let onDismiss: @MainActor () -> Void
    let onSubmit: @MainActor (String) -> Bool
    let onOpenMainWindow: @MainActor () -> Void

    @State private var request = ""
    @FocusState private var inputFocused: Bool

    private var selectedTask: Sage_Ipc_V2_TaskUpdate? {
        guard let taskID = model.selectedTaskID else { return nil }
        return model.tasks.first { $0.taskID == taskID }
    }

    private var isListening: Bool {
        if case .listening = model.voiceState { return true }
        return false
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                SageLogo(size: 28)
                TextField("Ask Sage…", text: $request)
                    .textFieldStyle(.plain)
                    .font(.system(size: 16, weight: .medium))
                    .focused($inputFocused)
                    .onSubmit(submit)
                    .accessibilityLabel("Message Sage")
                    .accessibilityHint("Enter sends the request through Sage's local task core")

                Button(action: toggleVoiceInput) {
                    Image(systemName: isListening ? "stop.fill" : "mic.fill")
                        .font(.system(size: 15, weight: .semibold))
                        .frame(width: 34, height: 34)
                }
                .buttonStyle(.plain)
                .foregroundStyle(SageTheme.glassAccent)
                .help(isListening ? "Finish voice input" : "Start voice input")
                .accessibilityLabel(isListening ? "Finish voice input" : "Start voice input")

                Button(action: onDismiss) {
                    Image(systemName: "xmark")
                        .font(.system(size: 12, weight: .semibold))
                        .frame(width: 28, height: 28)
                }
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
                .help("Close companion")
                .accessibilityLabel("Close companion")
            }

            if request.isEmpty {
                Button {
                    request = "What am I looking at on my screen?"
                    inputFocused = true
                } label: {
                    Label("Ask about this screen", systemImage: "macwindow")
                        .font(.system(size: 11, weight: .medium))
                        .padding(.horizontal, 10)
                        .padding(.vertical, 6)
                        .background(Color.primary.opacity(0.055), in: Capsule())
                }
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
                .help("Ask Sage to inspect the foreground app or paired browser page for this request")
            }

            if let task = selectedTask {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 8) {
                        Image(systemName: TaskPresentation.needsAttention(task) ? "exclamationmark.circle.fill" : "circle.dotted")
                            .foregroundStyle(TaskPresentation.needsAttention(task) ? .orange : SageTheme.accent)
                        Text(TaskPresentation.label(task))
                            .font(.system(size: 11, weight: .semibold))
                        Spacer()
                        if !TaskPresentation.isFinished(task.status) {
                            Button(model.stoppingTaskIDs.contains(task.taskID) ? "Stopping…" : "Stop") {
                                model.cancel(taskID: task.taskID)
                            }
                            .buttonStyle(.plain)
                            .foregroundStyle(.secondary)
                            .disabled(model.stoppingTaskIDs.contains(task.taskID))
                            .help("Stop this task")
                        }
                    }
                    Text(task.request)
                        .font(.system(size: 10.5))
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    if !TaskPresentation.isFinished(task.status), let progress = TaskPresentation.progress(task) {
                        ProgressView(value: progress)
                            .tint(SageTheme.accent)
                            .accessibilityLabel("Task progress")
                    }
                    if model.pendingDecision?.taskID == task.taskID {
                        Label("Review a pending question or approval in Sage", systemImage: "hand.raised.fill")
                            .font(.system(size: 10.5, weight: .medium))
                            .foregroundStyle(.orange)
                    }
                }
                .padding(.horizontal, 11)
                .padding(.vertical, 8)
                .background(Color.primary.opacity(0.045), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            }

            HStack(spacing: 8) {
                if model.isSubmitting {
                    Label("Starting task…", systemImage: "hourglass")
                } else if let notice = model.voiceNotice, !notice.isEmpty {
                    Label(notice, systemImage: "mic.badge.xmark")
                        .lineLimit(1)
                } else {
                    Text(model.connectionState.label)
                }
                Spacer(minLength: 8)
                Button(model.pendingDecision == nil ? "Open Sage" : "Review in Sage") { onOpenMainWindow() }
                    .buttonStyle(.plain)
                    .foregroundStyle(.secondary)
                    .help("Open full Sage window")
            }
            .font(.system(size: 11, weight: .medium))
            .foregroundStyle(.secondary)
        }
        .padding(.horizontal, 17)
        .padding(.vertical, 13)
        .background(SageGlassSurface(cornerRadius: 24))
        .padding(4)
        .preferredColorScheme(.dark)
        .tint(SageTheme.glassAccent)
        .onAppear {
            DispatchQueue.main.async { inputFocused = true }
        }
        .onExitCommand(perform: onDismiss)
    }

    private func submit() {
        let trimmed = request.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        guard onSubmit(trimmed) else { return }
        request = ""
    }

    private func toggleVoiceInput() {
        model.toggleVoiceInput()
        onDismiss()
    }
}
