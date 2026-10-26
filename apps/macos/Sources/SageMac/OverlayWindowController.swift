import AppKit
import SwiftUI

@MainActor
final class OverlayWindowController {
    private var panel: NSPanel?
    private var status = OverlayStatus()
    private var hideTask: Task<Void, Never>?
    private var transitionTask: Task<Void, Never>?

    func show(phase: VoiceOverlayPhase, text: String? = nil) {
        hideTask?.cancel()
        transitionTask?.cancel()
        status.phase = phase
        status.text = text?.trimmingCharacters(in: .whitespacesAndNewlines).nonEmpty ?? phase.label

        let panel = panel ?? makePanel()
        let wasVisible = panel.isVisible
        if !wasVisible { status.isPresented = false }
        position(panel)
        panel.orderFrontRegardless()
        if wasVisible {
            status.isPresented = true
        } else {
            transitionTask = Task { [weak self] in
                try? await Task.sleep(for: .milliseconds(16))
                guard !Task.isCancelled else { return }
                self?.status.isPresented = true
            }
        }

        if let delay = phase.hideDelay {
            hideTask = Task { [weak self] in
                try? await Task.sleep(for: delay)
                guard !Task.isCancelled else { return }
                self?.hide()
            }
        }
    }

    func hide() {
        hideTask?.cancel()
        hideTask = nil
        transitionTask?.cancel()
        status.isPresented = false
        transitionTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(200))
            guard !Task.isCancelled, let self, !self.status.isPresented else { return }
            self.panel?.orderOut(nil)
        }
    }

    private func makePanel() -> NSPanel {
        let panel = NSPanel(
            contentRect: NSRect(x: 0, y: 0, width: 480, height: 118),
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        panel.level = .floating
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = false
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        panel.hidesOnDeactivate = false
        panel.ignoresMouseEvents = true
        panel.contentView = NSHostingView(rootView: OverlayView(status: status))
        self.panel = panel
        return panel
    }

    private func position(_ panel: NSPanel) {
        let screen = NSScreen.screens.first(where: { $0.safeAreaInsets.top > 0 }) ?? NSScreen.main
        guard let screen else { return }
        let left = screen.auxiliaryTopLeftArea ?? .zero
        let right = screen.auxiliaryTopRightArea ?? .zero
        let attached = screen.safeAreaInsets.top > 0 && !left.isEmpty && !right.isEmpty
        let cutoutWidth = attached ? max(0, screen.frame.width - left.width - right.width) : 0
        status.notchWidth = min(cutoutWidth, 320)
        let centerX = attached
            ? screen.frame.minX + left.width + cutoutWidth / 2
            : screen.visibleFrame.midX
        let width = min(480, screen.visibleFrame.width - 24)
        panel.setContentSize(NSSize(width: width, height: 118))
        let top = attached
            ? screen.frame.maxY - screen.safeAreaInsets.top + 8
            : screen.visibleFrame.maxY - 8
        panel.setFrameOrigin(
            NSPoint(
                x: min(max(centerX - width / 2, screen.frame.minX + 12), screen.frame.maxX - width - 12),
                y: top - panel.frame.height
            )
        )
    }
}

@MainActor
@Observable
private final class OverlayStatus {
    var phase: VoiceOverlayPhase = .listening
    var text = VoiceOverlayPhase.listening.label
    var isPresented = false
    var notchWidth: CGFloat = 0
}

private struct OverlayView: View {
    @Bindable var status: OverlayStatus
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        SageNotificationView(phase: status.phase, text: status.text, notchWidth: status.notchWidth)
            .scaleEffect(reduceMotion || status.isPresented ? 1 : 0.88, anchor: .top)
            .offset(y: reduceMotion || status.isPresented ? 0 : -14)
            .blur(radius: reduceMotion || status.isPresented ? 0 : 4)
            .opacity(status.isPresented ? 1 : 0)
            .animation(reduceMotion ? .easeOut(duration: 0.1)
                : (status.isPresented ? .spring(response: 0.46, dampingFraction: 0.82) : .easeIn(duration: 0.16)),
                value: status.isPresented)
            .accessibilityHidden(!status.isPresented)
    }
}

private extension String {
    var nonEmpty: String? { isEmpty ? nil : self }
}

/// A short-lived, click-through overlay for a freshly grounded accessible
/// control. The provider revalidates the same native target while it is shown.
@MainActor
final class ControlHighlightOverlayController {
    private var panel: NSPanel?
    private let status = ControlHighlightStatus()
    private var refreshTask: Task<Void, Never>?

    func show(
        accessibilityFrame: CGRect,
        label: String,
        refresh: @escaping @MainActor () async -> CGRect?
    ) {
        refreshTask?.cancel()
        guard present(accessibilityFrame: accessibilityFrame, label: label) else {
            hide()
            return
        }
        let deadline = ContinuousClock.now + .seconds(12)
        refreshTask = Task { @MainActor [weak self] in
            while !Task.isCancelled, ContinuousClock.now < deadline {
                guard let self else { return }
                let frame = await refresh()
                guard !Task.isCancelled else { return }
                guard let frame else {
                    self.hide()
                    return
                }
                guard self.present(accessibilityFrame: frame, label: label) else {
                    self.hide()
                    return
                }
                do {
                    try await Task.sleep(for: .milliseconds(250))
                } catch {
                    return
                }
            }
            self?.hide()
        }
    }

    func hide() {
        refreshTask?.cancel()
        refreshTask = nil
        panel?.orderOut(nil)
    }

    private func present(accessibilityFrame: CGRect, label: String) -> Bool {
        guard accessibilityFrame.minX.isFinite, accessibilityFrame.minY.isFinite,
              accessibilityFrame.width.isFinite, accessibilityFrame.height.isFinite,
              accessibilityFrame.width > 0, accessibilityFrame.height > 0,
              let mainScreen = NSScreen.main else { return false }
        let targetFrame = CGRect(
            x: mainScreen.frame.minX + accessibilityFrame.minX,
            y: mainScreen.frame.maxY - accessibilityFrame.maxY,
            width: accessibilityFrame.width,
            height: accessibilityFrame.height
        )
        guard let screen = NSScreen.screens.first(where: { $0.frame.intersects(targetFrame) }) ?? NSScreen.main else {
            return false
        }
        let visibleTarget = targetFrame.intersection(screen.frame)
        guard !visibleTarget.isNull, visibleTarget.width > 0, visibleTarget.height > 0 else { return false }

        let visible = screen.visibleFrame
        let panelWidth = min(
            visible.width,
            max(visibleTarget.width + 16, min(360, CGFloat(min(label.count, 44)) * 7 + 28))
        )
        let panelHeight = min(visible.height, visibleTarget.height + 48)
        let proposed = CGRect(
            x: visibleTarget.midX - panelWidth / 2,
            y: visibleTarget.minY - 8,
            width: panelWidth,
            height: panelHeight
        )
        let frame = CGRect(
            x: min(max(proposed.minX, visible.minX), visible.maxX - proposed.width),
            y: min(max(proposed.minY, visible.minY), visible.maxY - proposed.height),
            width: proposed.width,
            height: proposed.height
        )
        let localTarget = CGRect(
            x: visibleTarget.minX - frame.minX,
            y: frame.maxY - visibleTarget.maxY,
            width: visibleTarget.width,
            height: visibleTarget.height
        )
        let displayLabel = String(label.prefix(128))
        let changed = panel?.frame != frame
            || status.targetFrame != localTarget
            || status.label != displayLabel
        status.label = displayLabel
        status.targetFrame = localTarget
        status.panelSize = frame.size
        let panel = panel ?? makePanel()
        if changed { panel.setFrame(frame, display: true) }
        if !panel.isVisible { panel.orderFrontRegardless() }
        return true
    }

    private func makePanel() -> NSPanel {
        let panel = NSPanel(
            contentRect: .zero,
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        panel.level = .floating
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = false
        panel.hidesOnDeactivate = false
        panel.ignoresMouseEvents = true
        panel.sharingType = .none
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        panel.contentView = NSHostingView(rootView: ControlHighlightView(status: status))
        self.panel = panel
        return panel
    }
}

@MainActor
@Observable
private final class ControlHighlightStatus {
    var label = ""
    var targetFrame = CGRect.zero
    var panelSize = CGSize.zero
}

private struct ControlHighlightView: View {
    @Bindable var status: ControlHighlightStatus

    var body: some View {
        ZStack(alignment: .topLeading) {
            RoundedRectangle(cornerRadius: 9, style: .continuous)
                .fill(SageTheme.glassAccent.opacity(0.08))
                .overlay {
                    RoundedRectangle(cornerRadius: 9, style: .continuous)
                        .stroke(SageTheme.glassAccent, lineWidth: 3)
                        .shadow(color: SageTheme.glassAccent.opacity(0.65), radius: 8)
                }
                .frame(width: status.targetFrame.width, height: status.targetFrame.height)
                .offset(x: status.targetFrame.minX, y: status.targetFrame.minY)

            Text(status.label)
                .font(.system(size: 12, weight: .semibold))
                .foregroundStyle(SageTheme.glassInk)
                .lineLimit(1)
                .truncationMode(.tail)
                .padding(.horizontal, 9)
                .padding(.vertical, 5)
                .background(SageTheme.glassAccent, in: Capsule())
                .position(
                    x: min(max(status.targetFrame.midX, 72), max(72, status.panelSize.width - 72)),
                    y: max(15, status.targetFrame.minY - 13)
                )
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .allowsHitTesting(false)
    }
}
