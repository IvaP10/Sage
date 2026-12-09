import Foundation

/// Local presentation/control routing only. The Rust core independently checks
/// every transcript revision and gates execution; these strings grant no access.
enum VoiceReflex {
    case stop, hold, correction(String)

    static func submissionTarget(
        conversationID: String, activeTaskID: String?, correction: Bool
    ) -> (conversationID: String, supersedesTaskID: String, keepSelection: Bool) {
        guard let activeTaskID else { return (conversationID, "", false) }
        if correction { return (conversationID, activeTaskID, false) }
        return (UUID().uuidString.lowercased(), "", true)
    }

    static func requestsGlobalStop(_ text: String) -> Bool {
        guard text.utf8.count <= 4096 else { return false }
        let normalized = text.lowercased().split(whereSeparator: { $0.isWhitespace || ",.!?".contains($0) }).joined(separator: " ")
        return ["stop everything", "stop all tasks", "stop all sage tasks", "stop everything you're doing", "stop everything you are doing"].contains(normalized)
    }

    static func parse(_ text: String) -> VoiceReflex? {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard text.utf8.count <= 4096 else { return nil }
        let boundary = text.firstIndex { !$0.isASCII || !$0.isLetter } ?? text.endIndex
        let word = text[..<boundary].lowercased()
        let remainder = text[boundary...].trimmingCharacters(in: .whitespacesAndNewlines.union(CharacterSet(charactersIn: ",.!:")))
        switch word {
        case "stop": return .stop
        case "wait": return .hold
        case "hold" where remainder.lowercased() == "on" || remainder.lowercased().hasPrefix("on "): return .hold
        case "no", "actually": return .correction(remainder)
        default: return nil
        }
    }
}
