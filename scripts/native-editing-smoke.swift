import ApplicationServices
import Foundation

@main
struct NativeEditingSmoke {
    struct Fixtures: Decodable { let version: Int; let cases: [Fixture] }
    struct Fixture: Decodable { let anchor: NativeEditingAnchor; let observed: NativeEditingState }
    static func rejects(_ action: () throws -> Void) {
        do { try action(); fatalError("Expected the editing boundary to refuse the operation") } catch {}
    }
    static func main() async throws {
        guard CommandLine.arguments.count == 2 else { fatalError("Supply the shared editing fixture") }
        let fixture = try JSONDecoder().decode(Fixtures.self, from: Data(contentsOf: URL(fileURLWithPath: CommandLine.arguments[1])))
        precondition(fixture.version == 1 && fixture.cases.count == NativeEditingOperation.allCases.count)
        for item in fixture.cases {
            let source = item.anchor
            precondition(source.confirms(item.observed))
            let encoded = try JSONEncoder().encode(source)
            let decoded = try JSONDecoder().decode(NativeEditingAnchor.self, from: encoded)
            precondition(source == decoded)
            var wrong = item.observed
            switch source.operation {
            case .copy: wrong.clipboardSHA256 = String(repeating: "d", count: 64)
            case .paste: wrong.clipboardChangeCount = 99
            case .selectAll: wrong.selectionLength = 1
            case .undo, .redo: wrong = source.before
            case .save: wrong.documentURL = "file:///tmp/another.txt"
            }
            precondition(!source.confirms(wrong))
            if source.operation == .undo || source.operation == .redo {
                var cursorOnly = source.before
                cursorOnly.selectionLocation = 0
                cursorOnly.selectionLength = 0
                precondition(!source.confirms(cursorOnly))
            }
            let anchor = NativeEditingAnchor(bindingID: source.bindingID, processID: source.processID, windowID: source.windowID, windowTitle: source.windowTitle,
                controlID: source.controlID, label: source.label, operation: source.operation, fieldUTF16Length: source.fieldUTF16Length,
                expiresAtUnixMs: Int64(Date().addingTimeInterval(120).timeIntervalSince1970 * 1000), before: source.before, expected: source.expected)
            var permit = NativeEditingPermit(anchor: anchor)
            try permit.validate(processID: 42, anchor: anchor, operation: source.operation, attempted: false)
            rejects { try permit.validate(processID: 43, anchor: anchor, operation: source.operation, attempted: false) }
            rejects { try permit.validate(processID: 42, anchor: source, operation: source.operation, attempted: false) }
            rejects { try permit.validate(processID: 42, anchor: anchor, operation: source.operation == .copy ? .paste : .copy, attempted: false) }
            try permit.consume(processID: 42, anchor: anchor)
            rejects { try permit.consume(processID: 42, anchor: anchor) }
            try permit.validate(processID: 42, anchor: anchor, operation: source.operation, attempted: true)
        }
        let selected = try NativeEditingPreparation.selectedText("Draft🐈", range: CFRange(location: 5, length: 2))
        precondition(selected == "🐈")
        rejects { _ = try NativeEditingPreparation.selectedText("Draft🐈", range: CFRange(location: 6, length: 1)) }
        rejects { _ = try NativeEditingPreparation.selectedText("Draft🐈", range: CFRange(location: 5, length: 3)) }
        rejects { _ = try NativeEditingPreparation.selectedText("x\0y", range: CFRange(location: 0, length: 3)) }
        precondition(NativeEditingOperation.copy.matchesMenu(character: "c", modifiers: 0))
        precondition(!NativeEditingOperation.copy.matchesMenu(character: "c", modifiers: AXMenuItemModifiers.option.rawValue))
        precondition(NativeEditingOperation.redo.matchesMenu(character: "Z", modifiers: AXMenuItemModifiers.shift.rawValue))
        precondition(!NativeEditingOperation.undo.matchesMenu(character: "z", modifiers: AXMenuItemModifiers.shift.rawValue))
        precondition(NativeEditingOperation.undo.matchesTitle("Undo Typing"))
        precondition(!NativeEditingOperation.copy.matchesTitle("Copy Link"))
        precondition(!NativeEditingOperation.save.matchesTitle("Save All"))
        print("Native editing: six shared operation fixtures, exact result checks, Unicode selection, menu metadata, expiry, substitution and replay checks passed. No app or clipboard was changed.")
        let trusted = AXIsProcessTrusted()
        print("This runner's Accessibility permission: \(trusted).")
        if !trusted {
            let editing = NativeEditingPreparation()
            for operation in NativeEditingOperation.allCases {
                do {
                    _ = try await editing.prepare(processID: ProcessInfo.processInfo.processIdentifier, operation: operation)
                    fatalError("Native editing bypassed missing Accessibility permission")
                } catch NativeEditingError.permission {}
            }
            print("The production editing actor refused all six operations without Accessibility permission.")
        }
    }
}
