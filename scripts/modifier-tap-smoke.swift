import AppKit

@main
struct ModifierTapSmoke {
    static func main() {
        var recognizer = ModifierTapRecognizer()
        func event(_ type: NSEvent.EventType, _ flags: NSEvent.ModifierFlags, _ at: TimeInterval, key: UInt16 = 0) -> Bool {
            recognizer.process(type: type, flags: flags, keyCode: key, timestamp: at)
        }
        precondition(!event(.flagsChanged, [.command], 1))
        precondition(!event(.flagsChanged, [.command, .option], 1.05))
        precondition(!event(.flagsChanged, [.option], 1.10))
        precondition(event(.flagsChanged, [], 1.15))
        precondition(!event(.flagsChanged, [], 1.16))

        // Normal typing before a chord must not poison the next activation.
        precondition(!event(.keyDown, [], 2, key: 0))
        precondition(!event(.keyUp, [], 2.05, key: 0))
        precondition(!event(.flagsChanged, [.command, .option], 2.1))
        precondition(event(.flagsChanged, [], 2.2))

        // A shortcut with another key never activates Sage when released.
        precondition(!event(.flagsChanged, [.command, .option], 3))
        precondition(!event(.keyDown, [.command, .option], 3.05, key: 2))
        precondition(!event(.keyUp, [.command, .option], 3.10, key: 2))
        precondition(!event(.flagsChanged, [], 3.15))

        // The same holds for extra modifiers, mouse gestures and long holds.
        precondition(!event(.flagsChanged, [.command, .option], 4))
        precondition(!event(.flagsChanged, [.command, .option, .shift], 4.05))
        precondition(!event(.flagsChanged, [.command, .option], 4.1))
        precondition(!event(.flagsChanged, [], 4.15))
        precondition(!event(.flagsChanged, [.command, .option], 5))
        precondition(!event(.leftMouseDown, [.command, .option], 5.05))
        precondition(!event(.flagsChanged, [], 5.1))
        precondition(!event(.flagsChanged, [.command, .option], 6))
        precondition(!event(.flagsChanged, [], 7))

        // A held ordinary key also blocks activation, including release order.
        precondition(!event(.keyDown, [], 8, key: 0))
        precondition(!event(.flagsChanged, [.command, .option], 8.05))
        precondition(!event(.flagsChanged, [], 8.1))
        precondition(!event(.keyUp, [], 8.15, key: 0))
        precondition(!event(.flagsChanged, [.option], 9))
        precondition(!event(.flagsChanged, [.command, .option], 9.05))
        precondition(event(.flagsChanged, [], 9.1))
        precondition(!event(.flagsChanged, [.command, .option], 10))
        precondition(!event(.flagsChanged, [.command, .option, .capsLock], 10.05, key: 57))
        precondition(!event(.flagsChanged, [.capsLock], 10.1, key: 58))
        // Caps Lock already enabled is a state, not an additional shortcut key.
        precondition(!event(.flagsChanged, [.command, .capsLock], 11, key: 55))
        precondition(!event(.flagsChanged, [.command, .option, .capsLock], 11.05, key: 58))
        precondition(event(.flagsChanged, [.capsLock], 11.1, key: 55))
        print("Modifier tap recognition passed")
    }
}
