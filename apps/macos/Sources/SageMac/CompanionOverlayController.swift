import AppKit
import SwiftUI

@MainActor
final class CompanionOverlayController: NSObject {
    private weak var model: AppModel?
    private let openMainWindow: @MainActor () -> Void
    private var panel: CompanionPanel?
    private let presentation = CompanionPresentation()
    private var transitionTask: Task<Void, Never>?

    init(model: AppModel, openMainWindow: @escaping @MainActor () -> Void) {
        self.model = model
        self.openMainWindow = openMainWindow
        super.init()
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(screenParametersChanged),
            name: NSApplication.didChangeScreenParametersNotification,
            object: nil
        )
    }

    func toggle() {
        if presentation.isPresented {
            hide()
        } else {
            show()
        }
    }

    func show() {
        guard let model else { return }
        transitionTask?.cancel()
        let panel = panel ?? makePanel(model: model)
        position(panel)
        panel.orderFrontRegardless()
        panel.makeKey()
        transitionTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(16))
            guard !Task.isCancelled else { return }
            self?.presentation.isPresented = true
        }
    }

    func hide() {
        transitionTask?.cancel()
        presentation.isPresented = false
        transitionTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(200))
            guard !Task.isCancelled, let self, !self.presentation.isPresented else { return }
            self.panel?.orderOut(nil)
        }
    }

    private func makePanel(model: AppModel) -> CompanionPanel {
        let panel = CompanionPanel(
            contentRect: NSRect(x: 0, y: 0, width: 480, height: presentation.height),
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        panel.level = .floating
        panel.isFloatingPanel = true
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = false
        panel.hidesOnDeactivate = false
        panel.becomesKeyOnlyIfNeeded = false
        panel.isMovable = false
        panel.isMovableByWindowBackground = false
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        let hostingView = CompanionHostingView(
            rootView: CompanionInputView(
                model: model,
                presentation: presentation,
                onDismiss: { [weak self] in self?.hide() },
                onSubmit: { [weak self] request in
                    guard model.submitCompanionRequest(request) else { return false }
                    self?.hide()
                    return true
                },
                onOpenMainWindow: { [weak self] in
                    self?.hide()
                    self?.openMainWindow()
                },
                onResize: { [weak self] in
                    guard let self, let panel = self.panel else { return }
                    self.position(panel)
                }
            )
        )
        hostingView.safeAreaRegions = []
        hostingView.sizingOptions = []
        panel.contentView = hostingView
        self.panel = panel
        return panel
    }

    private func position(_ panel: NSPanel) {
        // Prefer the physical notch even when the pointer is on another display.
        guard let screen = NSScreen.screens.first(where: { $0.safeAreaInsets.top > 0 }) ?? NSScreen.main else { return }
        let left = screen.auxiliaryTopLeftArea ?? .zero
        let right = screen.auxiliaryTopRightArea ?? .zero
        let attached = screen.safeAreaInsets.top > 0 && !left.isEmpty && !right.isEmpty
        let notchWidth = attached ? max(0, right.minX - left.maxX) : 0
        let centerX = attached ? (left.maxX + right.minX) / 2 : screen.visibleFrame.midX
        let width = min(480, screen.visibleFrame.width - 24)
        // Overlap by one physical pixel so no desktop seam appears under the cutout.
        let top = attached
            ? screen.frame.maxY - screen.safeAreaInsets.top + 1 / screen.backingScaleFactor
            : screen.visibleFrame.maxY
        presentation.collapsedWidth = max(notchWidth, 160)
        presentation.width = width
        presentation.attachedToNotch = attached
        panel.setFrame(
            NSRect(
                x: min(max(centerX - width / 2, screen.frame.minX + 12), screen.frame.maxX - width - 12),
                y: top - presentation.height,
                width: width,
                height: presentation.height
            ),
            display: true
        )
    }

    @objc private func screenParametersChanged() {
        guard let panel, panel.isVisible else { return }
        position(panel)
    }
}

@MainActor
@Observable
private final class CompanionPresentation {
    var isPresented = false
    var attachedToNotch = false
    var collapsedWidth: CGFloat = 160
    var width: CGFloat = 480
    var notice: String?
    var height: CGFloat { notice == nil ? 72 : 110 }
}

@MainActor
private final class CompanionPanel: NSPanel {
    override var canBecomeKey: Bool { true }
    override var canBecomeMain: Bool { false }

    override func constrainFrameRect(_ frameRect: NSRect, to screen: NSScreen?) -> NSRect {
        // AppKit's normal menu-bar clearance would separate the panel from the notch.
        frameRect
    }
}

@MainActor
private final class CompanionHostingView<Content: View>: NSHostingView<Content> {
    override var isOpaque: Bool { false }
}

@MainActor
private struct CompanionInputView: View {
    @Bindable var model: AppModel
    @Bindable var presentation: CompanionPresentation
    let onDismiss: @MainActor () -> Void
    let onSubmit: @MainActor (String) -> Bool
    let onOpenMainWindow: @MainActor () -> Void
    let onResize: @MainActor () -> Void

    @State private var request = ""
    @FocusState private var inputFocused: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var isListening: Bool {
        if case .listening = model.voiceState { return true }
        return false
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 10) {
                Button(action: onOpenMainWindow) {
                    SageLogo(size: 24)
                        .overlay(alignment: .topTrailing) {
                            if model.pendingDecision != nil {
                                Circle().fill(.orange).frame(width: 5, height: 5)
                            }
                        }
                }
                .buttonStyle(.plain)
                .help(model.pendingDecision == nil ? "Open Sage" : "Review in Sage")
                .accessibilityLabel(model.pendingDecision == nil ? "Open Sage" : "Review in Sage")

                TextField("Ask Sage…", text: $request)
                    .textFieldStyle(.plain)
                    .font(.system(size: 16, weight: .medium))
                    .focused($inputFocused)
                    .onSubmit(submit)
                    .accessibilityLabel("Message Sage")
                    .accessibilityHint("Press Return to send")

                Button {
                    request = "What am I looking at on my screen?"
                    inputFocused = true
                } label: {
                    Image(systemName: "macwindow")
                        .font(.system(size: 14, weight: .medium))
                        .frame(width: 28, height: 32)
                }
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
                .help("Ask about this screen")
                .accessibilityLabel("Ask about this screen")

                Button(action: toggleVoiceInput) {
                    Image(systemName: isListening ? "stop.fill" : "mic.fill")
                        .font(.system(size: 15, weight: .semibold))
                        .frame(width: 30, height: 34)
                }
                .buttonStyle(.plain)
                .foregroundStyle(SageTheme.glassAccent)
                .help(isListening ? "Finish voice input" : "Start voice input")
                .accessibilityLabel(isListening ? "Finish voice input" : "Start voice input")

                Button(action: onDismiss) {
                    Image(systemName: "xmark")
                        .font(.system(size: 12, weight: .semibold))
                        .frame(width: 24, height: 30)
                }
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
                .help("Close companion")
                .accessibilityLabel("Close companion")
            }

            if let notice = presentation.notice {
                Text(notice)
                    .font(.system(size: 11, weight: .medium))
                    .foregroundStyle(.orange)
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(.horizontal, 18)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background {
            // A single clipped SwiftUI surface avoids the visual-effect view's black frame.
            UnevenRoundedRectangle(
                topLeadingRadius: presentation.attachedToNotch ? 12 : 22,
                bottomLeadingRadius: 22,
                bottomTrailingRadius: 22,
                topTrailingRadius: presentation.attachedToNotch ? 12 : 22,
                style: .continuous
            )
            .fill(LinearGradient(
                colors: [.black, Color(red: 0.035, green: 0.10, blue: 0.11)],
                startPoint: .top,
                endPoint: .bottom
            ))
        }
        .scaleEffect(
            x: reduceMotion || presentation.isPresented ? 1 : min(1, presentation.collapsedWidth / presentation.width),
            y: reduceMotion || presentation.isPresented ? 1 : 0.02,
            anchor: .top
        )
        .opacity(presentation.isPresented ? 1 : 0)
        .animation(
            reduceMotion ? .easeOut(duration: 0.1)
                : (presentation.isPresented ? .spring(response: 0.42, dampingFraction: 0.86) : .easeIn(duration: 0.16)),
            value: presentation.isPresented
        )
        .allowsHitTesting(presentation.isPresented)
        .accessibilityHidden(!presentation.isPresented)
        .preferredColorScheme(.dark)
        .tint(SageTheme.glassAccent)
        .onChange(of: presentation.isPresented) { _, presented in
            inputFocused = presented
        }
        .onChange(of: request) { _, _ in
            guard presentation.notice != nil else { return }
            presentation.notice = nil
            onResize()
        }
        .onExitCommand(perform: onDismiss)
    }

    private func submit() {
        let trimmed = request.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        guard onSubmit(trimmed) else {
            presentation.notice = model.voiceNotice ?? "Sage could not send this request. Try again in a moment."
            onResize()
            return
        }
        presentation.notice = nil
        request = ""
    }

    private func toggleVoiceInput() {
        model.toggleVoiceInput()
        onDismiss()
    }
}
