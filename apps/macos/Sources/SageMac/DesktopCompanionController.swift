import AppKit
import SwiftUI

enum CompanionActivity: String {
    case idle, listening, thinking, working, waiting, speaking

    var label: String {
        switch self {
        case .idle: "Ready"
        case .listening: "Listening"
        case .thinking: "Thinking"
        case .working: "Working"
        case .waiting: "Needs your review"
        case .speaking: "Speaking"
        }
    }
}

@MainActor
final class DesktopCompanionController {
    private weak var model: AppModel?
    private let openCompanion: @MainActor () -> Void
    private var panel: DesktopCompanionPanel?
    private var dragOrigin: NSPoint?
    private let frameName = NSWindow.FrameAutosaveName("SageDesktopCompanion")

    init(model: AppModel, openCompanion: @escaping @MainActor () -> Void) {
        self.model = model
        self.openCompanion = openCompanion
    }

    func setEnabled(_ enabled: Bool) {
        guard enabled, let model else { hide(); return }
        let panel = panel ?? makePanel(model: model)
        keepVisible(panel)
        panel.orderFrontRegardless()
    }

    func hide() { panel?.orderOut(nil) }

    private func makePanel(model: AppModel) -> DesktopCompanionPanel {
        let panel = DesktopCompanionPanel(
            contentRect: NSRect(x: 0, y: 0, width: 80, height: 86),
            styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false
        )
        panel.level = .floating
        panel.isFloatingPanel = true
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = false
        panel.hidesOnDeactivate = false
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        if !panel.setFrameUsingName(frameName), let screen = NSScreen.main?.visibleFrame {
            panel.setFrameOrigin(NSPoint(x: screen.maxX - 104, y: screen.minY + 26))
        }
        panel.contentView = NSHostingView(rootView: DesktopCompanionView(
            model: model, open: openCompanion,
            drag: { [weak self] translation, finished in self?.drag(translation, finished: finished) }
        ))
        self.panel = panel
        return panel
    }

    private func drag(_ translation: CGSize, finished: Bool) {
        guard let panel else { return }
        let origin = dragOrigin ?? panel.frame.origin
        dragOrigin = origin
        panel.setFrameOrigin(NSPoint(x: origin.x + translation.width, y: origin.y - translation.height))
        if finished {
            dragOrigin = nil
            keepVisible(panel)
            panel.saveFrame(usingName: frameName)
        }
    }

    private func keepVisible(_ panel: NSPanel) {
        let screen = NSScreen.screens.first { $0.visibleFrame.intersects(panel.frame) } ?? NSScreen.main
        guard let frame = screen?.visibleFrame else { return }
        panel.setFrameOrigin(NSPoint(
            x: min(max(panel.frame.minX, frame.minX + 8), frame.maxX - panel.frame.width - 8),
            y: min(max(panel.frame.minY, frame.minY + 8), frame.maxY - panel.frame.height - 8)
        ))
    }
}

@MainActor
private final class DesktopCompanionPanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
}

@MainActor
private struct DesktopCompanionView: View {
    @Bindable var model: AppModel
    let open: @MainActor () -> Void
    let drag: (CGSize, Bool) -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var activity: CompanionActivity {
        if model.isSpeaking { return .speaking }
        if case .listening = model.voiceState { return .listening }
        if model.voiceState == .processing { return .thinking }
        let active = model.tasks.filter { !TaskPresentation.isFinished($0.status) }
        if active.contains(where: { [.waitingForApproval, .waitingForUser, .paused].contains($0.status) }) { return .waiting }
        if active.contains(where: { $0.status == .running }) { return .working }
        if !active.isEmpty || model.isSubmitting { return .thinking }
        return .idle
    }

    var body: some View {
        TimelineView(.animation(minimumInterval: activity == .idle ? 0.25 : 0.05, paused: reduceMotion)) { context in
            let time = context.date.timeIntervalSinceReferenceDate
            let bounce = reduceMotion ? 0 : sin(time * (activity == .idle ? 1.5 : 4)) * 2
            let mouthHeight = activity == .speaking && !reduceMotion ? 3 + (sin(time * 18) + 1) * 3 : 3
            VStack(spacing: 4) {
                ZStack {
                    RoundedRectangle(cornerRadius: 25, style: .continuous)
                        .fill(LinearGradient(colors: [Color(red: 0.29, green: 0.70, blue: 0.65), Color(red: 0.12, green: 0.33, blue: 0.39)], startPoint: .topLeading, endPoint: .bottomTrailing))
                        .overlay(RoundedRectangle(cornerRadius: 25).stroke(.white.opacity(0.25)))
                    VStack(spacing: 9) {
                        HStack(spacing: 17) {
                            Capsule().frame(width: 5, height: activity == .waiting ? 5 : 10)
                            Capsule().frame(width: 5, height: activity == .waiting ? 5 : 10)
                        }
                        Capsule().frame(width: activity == .listening ? 13 : 9, height: mouthHeight)
                    }.foregroundStyle(.white.opacity(0.94))
                    if activity == .working || activity == .thinking {
                        if reduceMotion {
                            Image(systemName: "ellipsis").foregroundStyle(.white).offset(x: 23, y: 25)
                        } else {
                            ProgressView().controlSize(.mini).tint(.white).offset(x: 23, y: 25)
                        }
                    }
                    if activity == .waiting {
                        Image(systemName: "exclamationmark.circle.fill").foregroundStyle(.yellow).offset(x: 23, y: 25)
                    }
                }.frame(width: 58, height: 58).offset(y: bounce)
                Text(activity.label).font(.system(size: 10, weight: .medium))
                    .lineLimit(1).minimumScaleFactor(0.75)
                    .foregroundStyle(.white).padding(.horizontal, 6).padding(.vertical, 2)
                    .background(.black.opacity(0.7), in: Capsule())
            }.frame(width: 80, height: 86)
        }
        .contentShape(Rectangle())
        .onTapGesture(perform: open)
        .gesture(DragGesture(minimumDistance: 4).onChanged { drag($0.translation, false) }.onEnded { drag($0.translation, true) })
        .contextMenu {
            Button("Open Sage", action: open)
            Button("Stop all tasks", role: .destructive, action: model.stopAllTasks)
            Divider()
            Button("Hide companion") { model.setDesktopCompanionEnabled(false) }
        }
        .help("Sage: \(activity.label). Click to ask, drag to move, or right-click for controls.")
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Sage companion, \(activity.label)")
        .accessibilityAddTraits(.isButton)
        .accessibilityAction(named: "Open Sage", open)
    }
}
