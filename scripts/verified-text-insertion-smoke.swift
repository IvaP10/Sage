// A headless fixture for the exact insertion plan and offline signed app
// lookup. It creates no application window and performs no accessibility edit.
import CryptoKit
import Foundation

@main
struct VerifiedTextInsertionSmoke {
    struct Input: Decodable {
        let original: String
        let offset: Int
        let length: Int
        let text: String
    }

    static func main() {
        do { try run() }
        catch {
            FileHandle.standardError.write(Data("\(error.localizedDescription)\n".utf8))
            exit(1)
        }
    }

    static func run() throws {
        let arguments = Array(CommandLine.arguments.dropFirst())
        if arguments.count == 2, arguments[0] == "--identity" {
            let target = try SignedApplicationIdentity.inspectOffline(URL(fileURLWithPath: arguments[1]))
            try emit([
                "platform": target.platform, "bundle_path": target.bundlePath, "identifier": target.identifier,
                "code_digest": target.codeDigest, "code_digests": target.codeDigests, "signer": target.signer,
            ])
            return
        }
        if arguments == ["--plan"] {
            let request = try JSONDecoder().decode(Input.self, from: FileHandle.standardInput.readDataToEndOfFile())
            let plan = try NativeTextEntryPreparation.insertionPlan(
                original: request.original, selection: CFRange(location: request.offset, length: request.length),
                text: request.text, insertOnly: true
            )
            try emit(["text": plan.updated, "sha256": sha(plan.updated), "caret": plan.caret])
            return
        }
        let original = "Before 🧪\nAfter"
        let offset = "Before 🧪\n".utf16.count
        let plan = try NativeTextEntryPreparation.insertionPlan(
            original: original, selection: CFRange(location: offset, length: 0), text: "Inserted\n", insertOnly: true
        )
        guard plan.updated == "Before 🧪\nInserted\nAfter", plan.caret == offset + "Inserted\n".utf16.count else {
            throw NativeTextEntryError.insertionFailed
        }
        for range in [CFRange(location: offset, length: 1), CFRange(location: 8, length: 0)] {
            do {
                _ = try NativeTextEntryPreparation.insertionPlan(
                    original: original, selection: range, text: "Test", insertOnly: true
                )
            } catch NativeTextEntryError.invalidSelection {
                continue
            }
            throw NativeTextEntryError.invalidSelection
        }
        print("Verified insertion keeps existing text and refuses selection replacement and split UTF-16 boundaries.")
    }

    static func sha(_ value: String) -> String {
        SHA256.hash(data: Data(value.utf8)).map { String(format: "%02x", $0) }.joined()
    }

    static func emit(_ result: [String: Any]) throws {
        let encoded = try JSONSerialization.data(withJSONObject: result, options: [.sortedKeys])
        print(String(decoding: encoded, as: UTF8.self))
    }
}
