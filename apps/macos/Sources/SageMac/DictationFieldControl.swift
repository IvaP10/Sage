import AppKit
@preconcurrency import ApplicationServices
import SwiftUI

private let dictationFocusChanged: AXObserverCallback = { _, _, _, context in
    guard let context else { return }
    let control = Unmanaged<DictationFieldControl>.fromOpaque(context).takeUnretainedValue()
    // The observer source is registered exclusively on the main run loop.
    MainActor.assumeIsolated {
        control.focusChanged()
    }
}

@MainActor
final class DictationFieldControl {
    private weak var model: AppModel?
    private let inspectionQueue = DispatchQueue(label: "sage.dictation-field", qos: .userInitiated)
    private var notifications: [(NotificationCenter, NSObjectProtocol)] = []
    private var observer: AXObserver?
    private var observerProcessID: pid_t?
    private var observesFocusChanges = false
    private var timer: Timer?
    private var refresh: Task<Void, Never>?
    private var inFlight = false
    private var inspectionDirty = false
    private var generation: UInt64 = 0
    private var enabled = false
    private var sessionActive = true
    private var anchor: DictationFieldAnchor?
    private var panel: DictationFieldPanel?

    init(model: AppModel) { self.model = model }

    func setEnabled(_ enabled: Bool) {
        stop()
        self.enabled = enabled
        guard enabled else {
            model?.dictationFieldControlStatus = "Hidden"
            return
        }
        sessionActive = true
        observe(NSWorkspace.shared.notificationCenter, NSWorkspace.didActivateApplicationNotification) {
            $0.applicationChanged()
        }
        observe(NSWorkspace.shared.notificationCenter, NSWorkspace.didDeactivateApplicationNotification) {
            $0.applicationChanged()
        }
        observe(NSWorkspace.shared.notificationCenter, NSWorkspace.sessionDidResignActiveNotification) {
            $0.sessionActive = false
            $0.applicationChanged()
            if $0.model?.isUniversalDictationActive == true { $0.model?.cancelVoiceInput() }
        }
        observe(NSWorkspace.shared.notificationCenter, NSWorkspace.sessionDidBecomeActiveNotification) {
            $0.sessionActive = true
            $0.applicationChanged()
        }
        observe(NSWorkspace.shared.notificationCenter, NSWorkspace.willSleepNotification) {
            $0.sessionActive = false
            $0.applicationChanged()
            if $0.model?.isUniversalDictationActive == true { $0.model?.cancelVoiceInput() }
        }
        observe(NSWorkspace.shared.notificationCenter, NSWorkspace.didWakeNotification) {
            $0.sessionActive = true
            $0.applicationChanged()
        }
        observe(.default, UserDefaults.didChangeNotification) { $0.applicationChanged() }
        observe(.default, NSApplication.didChangeScreenParametersNotification) { $0.scheduleRefresh() }
        // Covers geometry changes and applications without AX notifications.
        // One inspection can be in flight; disabled controls have no timer.
        let timer = Timer(timeInterval: 0.75, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                if !self.observesFocusChanges || self.panel?.isVisible == true
                    || !AccessibilityDictationTarget.isAccessibilityTrusted {
                    self.scheduleRefresh()
                }
            }
        }
        timer.tolerance = 0.15
        RunLoop.main.add(timer, forMode: .common)
        self.timer = timer
        applicationChanged()
    }

    func stop() {
        enabled = false
        inspectionDirty = false
        generation &+= 1
        refresh?.cancel()
        refresh = nil
        timer?.invalidate()
        timer = nil
        for (center, token) in notifications { center.removeObserver(token) }
        notifications.removeAll()
        detachObserver()
        hide()
    }

    fileprivate func scheduleRefresh() {
        guard enabled, sessionActive else { return }
        if inFlight {
            inspectionDirty = true
            return
        }
        guard refresh == nil else { return }
        refresh = Task { [weak self] in
            do { try await Task.sleep(for: .milliseconds(20)) } catch { return }
            guard let self else { return }
            refresh = nil
            inspect()
        }
    }

    fileprivate func focusChanged() {
        generation &+= 1
        hide()
        scheduleRefresh()
    }

    private func observe(
        _ center: NotificationCenter, _ name: Notification.Name,
        action: @escaping @MainActor (DictationFieldControl) -> Void
    ) {
        let token = center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { if let self { action(self) } }
        }
        notifications.append((center, token))
    }

    private func applicationChanged() {
        generation &+= 1
        detachObserver()
        hide()
        guard enabled, sessionActive else { return }
        scheduleRefresh()
    }

    private func currentApplication() -> NSRunningApplication? {
        guard let application = NSWorkspace.shared.frontmostApplication,
              application.processIdentifier != ProcessInfo.processInfo.processIdentifier,
              let identifier = application.bundleIdentifier,
              !ScreenObservationExclusionPolicy.excludes(
                identifier: identifier,
                configuration: UserDefaults.standard.string(
                    forKey: ScreenObservationExclusionPolicy.settingsKey
                ) ?? ""
              ) else { return nil }
        return application
    }

    private func inspect() {
        guard enabled, sessionActive else { hide(); return }
        guard AccessibilityDictationTarget.isAccessibilityTrusted else {
            detachObserver()
            hide()
            model?.dictationFieldControlStatus = "Accessibility permission is required"
            return
        }
        model?.dictationFieldControlStatus = "Ready for supported fields"
        guard let application = currentApplication() else { hide(); return }
        let processID = application.processIdentifier
        attachObserver(processID: processID)
        guard !inFlight else { return }
        inFlight = true
        let revision = generation
        inspectionQueue.async { [weak self] in
            let field = DictationFieldInspector.inspect(processID: processID)
            Task { @MainActor [weak self] in
                guard let self else { return }
                inFlight = false
                let needsRefresh = inspectionDirty
                inspectionDirty = false
                guard enabled, sessionActive else { return }
                if needsRefresh {
                    hide()
                    scheduleRefresh()
                    return
                }
                guard generation == revision,
                      currentApplication()?.processIdentifier == processID else {
                    scheduleRefresh()
                    return
                }
                guard let field, let model, model.canShowDictationControl(for: field),
                      let primaryTop = NSScreen.screens.first?.frame.maxY,
                      let frame = DictationFieldGeometry.placement(
                        accessibilityFrame: field.frame, primaryTop: primaryTop,
                        visibleScreens: NSScreen.screens.map(\.visibleFrame)
                      ) else { hide(); return }
                anchor = field
                let panel = makePanel(model: model)
                if panel.frame != frame { panel.setFrame(frame, display: true) }
                if !panel.isVisible { panel.orderFrontRegardless() }
                model.dictationFieldControlStatus = "Available beside supported fields"
            }
        }
    }

    private func attachObserver(processID: pid_t) {
        guard observerProcessID != processID else { return }
        detachObserver()
        var candidate: AXObserver?
        guard AXObserverCreate(processID, dictationFocusChanged, &candidate) == .success,
              let candidate else { return }
        let application = AXUIElementCreateApplication(processID)
        _ = AXUIElementSetMessagingTimeout(application, 0.04)
        let context = Unmanaged.passUnretained(self).toOpaque()
        for name in [kAXFocusedUIElementChangedNotification, kAXFocusedWindowChangedNotification] {
            let result = AXObserverAddNotification(candidate, application, name as CFString, context)
            if name == kAXFocusedUIElementChangedNotification && result == .success {
                observesFocusChanges = true
            }
        }
        CFRunLoopAddSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(candidate), .commonModes)
        observer = candidate
        observerProcessID = processID
    }

    private func detachObserver() {
        if let observer {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(observer), .commonModes)
        }
        observer = nil
        observerProcessID = nil
        observesFocusChanges = false
    }

    private func activate() {
        guard let model else { return }
        if model.isUniversalDictationActive { model.finishUniversalDictation(); return }
        guard let anchor, anchor.isFresh(),
              currentApplication()?.processIdentifier == anchor.applicationProcessID else { hide(); return }
        model.startUniversalDictation(expectedField: anchor)
    }

    private func makePanel(model: AppModel) -> NSPanel {
        if let panel { return panel }
        let panel = DictationFieldPanel(
            contentRect: CGRect(origin: .zero, size: DictationFieldGeometry.controlSize),
            styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false
        )
        panel.level = .floating
        panel.isFloatingPanel = true
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = true
        panel.hidesOnDeactivate = false
        panel.becomesKeyOnlyIfNeeded = true
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        panel.contentView = NSHostingView(rootView: DictationFieldButton(
            model: model, activate: { [weak self] in self?.activate() }
        ))
        self.panel = panel
        return panel
    }

    private func hide() {
        anchor = nil
        panel?.orderOut(nil)
    }
}

@MainActor
private final class DictationFieldPanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
}

@MainActor
private struct DictationFieldButton: View {
    @Bindable var model: AppModel
    let activate: @MainActor () -> Void

    var body: some View {
        Button(action: activate) {
            Image(systemName: model.isUniversalDictationActive ? "stop.fill" : "mic.fill")
                .font(.system(size: 15, weight: .semibold))
                .foregroundStyle(SageTheme.glassAccent)
                .frame(width: 36, height: 36)
                .background { SageGlassSurface(cornerRadius: 18) }
                .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .help(model.isUniversalDictationActive ? "Finish dictation" : "Dictate into this field")
        .accessibilityLabel(model.isUniversalDictationActive ? "Finish dictation" : "Dictate into this field")
        .contextMenu {
            if model.isUniversalDictationActive { Button("Cancel dictation") { model.cancelVoiceInput() } }
            Button("Hide field microphone") { model.setDictationFieldControlEnabled(false) }
        }
    }
}
