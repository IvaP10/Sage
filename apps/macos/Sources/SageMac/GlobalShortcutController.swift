import AppKit
import Carbon.HIToolbox

struct GlobalShortcutChoice: Identifiable, Equatable {
    let id: String
    let label: String
    let keyCode: UInt32
    let modifiers: UInt32
}

@MainActor
final class GlobalShortcutController {
    static let availableChoices = [
        GlobalShortcutChoice(
            id: "command_option_tap",
            label: "⌘ ⌥ (tap and release)",
            keyCode: UInt32.max,
            modifiers: UInt32(cmdKey | optionKey)
        ),
        GlobalShortcutChoice(
            id: "command_shift_space",
            label: "⌘ ⇧ Space",
            keyCode: UInt32(kVK_Space),
            modifiers: UInt32(cmdKey | shiftKey)
        ),
        GlobalShortcutChoice(
            id: "control_option_space",
            label: "⌃ ⌥ Space",
            keyCode: UInt32(kVK_Space),
            modifiers: UInt32(controlKey | optionKey)
        ),
        GlobalShortcutChoice(
            id: "control_option_k",
            label: "⌃ ⌥ K",
            keyCode: UInt32(kVK_ANSI_K),
            modifiers: UInt32(controlKey | optionKey)
        ),
    ]

    static let dictationChoices = [
        GlobalShortcutChoice(
            id: "control_option_d",
            label: "⌃ ⌥ D",
            keyCode: UInt32(kVK_ANSI_D),
            modifiers: UInt32(controlKey | optionKey)
        ),
        GlobalShortcutChoice(
            id: "control_option_return",
            label: "⌃ ⌥ Return",
            keyCode: UInt32(kVK_Return),
            modifiers: UInt32(controlKey | optionKey)
        ),
        GlobalShortcutChoice(
            id: "command_option_d",
            label: "⌘ ⌥ D",
            keyCode: UInt32(kVK_ANSI_D),
            modifiers: UInt32(cmdKey | optionKey)
        ),
    ]

    private var hotKey: EventHotKeyRef?
    private var eventHandler: EventHandlerRef?
    private var action: (@MainActor () -> Void)?
    private var globalMonitor: Any?
    private var localMonitor: Any?
    private var modifierTap = ModifierTapRecognizer()

    private let signature: OSType

    init(signature: OSType = OSType(0x53414745)) {
        self.signature = signature
    }

    @discardableResult
    func install(
        preferredChoiceID: String,
        choices availableChoices: [GlobalShortcutChoice]? = nil,
        action: @escaping @MainActor () -> Void
    ) -> String {
        uninstall()
        self.action = action

        let choices = Self.registrationOrder(
            preferredChoiceID: preferredChoiceID,
            choices: availableChoices ?? Self.availableChoices
        )
        if choices.first?.id == "command_option_tap", installModifierTap() {
            return "Active — ⌘ ⌥ (tap and release)"
        }

        var eventType = EventTypeSpec(
            eventClass: OSType(kEventClassKeyboard),
            eventKind: UInt32(kEventHotKeyPressed)
        )
        let handlerStatus = InstallEventHandler(
            GetApplicationEventTarget(),
            Self.handleHotKeyEvent,
            1,
            &eventType,
            Unmanaged.passUnretained(self).toOpaque(),
            &eventHandler
        )
        guard handlerStatus == noErr else {
            self.action = nil
            return "Unavailable — open Sage from the menu bar"
        }

        for (index, choice) in choices.enumerated() {
            if choice.id == "command_option_tap" { continue }
            var reference: EventHotKeyRef?
            let identifier = EventHotKeyID(signature: signature, id: 1)
            let status = RegisterEventHotKey(
                choice.keyCode,
                choice.modifiers,
                identifier,
                GetApplicationEventTarget(),
                OptionBits(kEventHotKeyNoOptions),
                &reference
            )
            guard status == noErr, let reference else { continue }
            hotKey = reference

            if index == 0 {
                return "Active — \(choice.label)"
            }
            if preferredChoiceID == "command_option_tap" {
                return "⌘ ⌥ monitoring is unavailable; using \(choice.label)"
            }
            return "Preferred shortcut is busy; using \(choice.label)"
        }

        uninstall()
        return "Unavailable — open Sage from the menu bar"
    }

    func uninstall() {
        if let globalMonitor { NSEvent.removeMonitor(globalMonitor); self.globalMonitor = nil }
        if let localMonitor { NSEvent.removeMonitor(localMonitor); self.localMonitor = nil }
        modifierTap = ModifierTapRecognizer()
        if let hotKey {
            UnregisterEventHotKey(hotKey)
            self.hotKey = nil
        }
        if let eventHandler {
            RemoveEventHandler(eventHandler)
            self.eventHandler = nil
        }
        action = nil
    }

    private func installModifierTap() -> Bool {
        guard AXIsProcessTrusted() || CGPreflightListenEventAccess() else { return false }
        let mask: NSEvent.EventTypeMask = [
            .flagsChanged, .keyDown, .keyUp,
            .leftMouseDown, .rightMouseDown, .otherMouseDown, .scrollWheel,
        ]
        globalMonitor = NSEvent.addGlobalMonitorForEvents(matching: mask) { [weak self] event in
            MainActor.assumeIsolated { self?.handleModifierEvent(event) }
        }
        localMonitor = NSEvent.addLocalMonitorForEvents(matching: mask) { [weak self] event in
            MainActor.assumeIsolated { self?.handleModifierEvent(event) }
            return event
        }
        guard globalMonitor != nil, localMonitor != nil else {
            if let globalMonitor { NSEvent.removeMonitor(globalMonitor); self.globalMonitor = nil }
            if let localMonitor { NSEvent.removeMonitor(localMonitor); self.localMonitor = nil }
            return false
        }
        return true
    }

    private func handleModifierEvent(_ event: NSEvent) {
        if modifierTap.process(type: event.type, flags: event.modifierFlags, keyCode: [.keyDown, .keyUp, .flagsChanged].contains(event.type) ? event.keyCode : 0, timestamp: event.timestamp) {
            action?()
        }
    }

    static func registrationOrder(
        preferredChoiceID: String,
        choices: [GlobalShortcutChoice]? = nil
    ) -> [GlobalShortcutChoice] {
        let choices = choices ?? Self.availableChoices
        let preferred = choices.first { $0.id == preferredChoiceID }
        return ([preferred].compactMap { $0 } + choices.filter { $0.id != preferred?.id })
    }

    private static let handleHotKeyEvent: EventHandlerProcPtr = { _, event, userData in
        guard let event, let userData else { return noErr }
        var identifier = EventHotKeyID()
        let status = GetEventParameter(
            event,
            EventParamName(kEventParamDirectObject),
            EventParamType(typeEventHotKeyID),
            nil,
            MemoryLayout<EventHotKeyID>.size,
            nil,
            &identifier
        )
        guard status == noErr,
              identifier.id == 1 else { return noErr }

        let controller = Unmanaged<GlobalShortcutController>
            .fromOpaque(userData)
            .takeUnretainedValue()
        guard identifier.signature == controller.signature else { return noErr }
        Task { @MainActor [weak controller] in
            controller?.action?()
        }
        return noErr
    }
}
