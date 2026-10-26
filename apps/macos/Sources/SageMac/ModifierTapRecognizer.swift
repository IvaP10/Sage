import AppKit

/// Recognizes a quick release of the modifier chord without consuming events.
/// Any ordinary key, mouse action, extra modifier or long hold cancels it.
struct ModifierTapRecognizer {
    private var startedAt: TimeInterval?
    private var sawChord = false
    private var rejected = false
    private var heldKeys: Set<UInt16> = []
    private let maximumDuration: TimeInterval = 0.6

    mutating func process(
        type: NSEvent.EventType,
        flags: NSEvent.ModifierFlags,
        keyCode: UInt16 = 0,
        timestamp: TimeInterval
    ) -> Bool {
        let modifiers = flags.intersection([.command, .option, .control, .shift, .function])
        if type == .keyDown {
            heldKeys.insert(keyCode)
            rejected = true
            return false
        }
        if type == .keyUp {
            heldKeys.remove(keyCode)
            if modifiers.isEmpty && startedAt == nil && heldKeys.isEmpty { rejected = false }
            return false
        }
        guard type == .flagsChanged else {
            if startedAt != nil || !modifiers.isEmpty { rejected = true }
            return false
        }
        if keyCode != 0 && ![UInt16(54), 55, 58, 61].contains(keyCode)
            && (startedAt != nil || !modifiers.isEmpty) {
            rejected = true
        }
        if modifiers.isEmpty {
            let fire = sawChord && !rejected && heldKeys.isEmpty
                && startedAt.map { timestamp >= $0 && timestamp - $0 <= maximumDuration } == true
            startedAt = nil
            sawChord = false
            rejected = !heldKeys.isEmpty
            return fire
        }
        if startedAt == nil { startedAt = timestamp }
        if !modifiers.subtracting([.command, .option]).isEmpty || !heldKeys.isEmpty {
            rejected = true
        }
        if modifiers == [.command, .option] { sawChord = true }
        return false
    }
}
