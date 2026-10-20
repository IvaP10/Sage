import Foundation

enum ConversationTitle {
    /// Creates a stable, local summary from the request without sending it to a model.
    static func suggested(from request: String) -> String {
        var text = request.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return "New chat" }

        let politePrefixes = [
            "could you please ", "would you please ", "can you please ",
            "could you ", "would you ", "can you ", "will you ",
            "i need you to ", "i want you to ", "help me ", "please ",
            "hey sage, ", "sage, ",
        ]
        let lowered = text.lowercased()
        if let prefix = politePrefixes.first(where: { lowered.hasPrefix($0) }) {
            text.removeFirst(prefix.count)
        }

        let words = text
            .split(whereSeparator: \.isWhitespace)
            .map(String.init)
            .filter { !$0.isEmpty }

        let filler = Set(["a", "an", "the", "my", "your", "please", "just", "new", "some", "called", "named", "titled"])
        let commandWords = Set([
            "add", "calculate", "close", "copy", "create", "delete", "download", "draft",
            "extract", "find", "generate", "launch", "list", "make", "move", "open",
            "organize", "pause", "play", "read", "rename", "review", "schedule", "search",
            "send", "stop", "summarize", "update", "upload", "write",
        ])
        var meaningful: [String] = []
        for (index, word) in words.enumerated() {
            let clean = word.trimmingCharacters(in: .punctuationCharacters)
            guard !clean.isEmpty else { continue }
            if clean.lowercased() == "and", meaningful.count >= 2,
               words.indices.contains(index + 1),
               commandWords.contains(words[index + 1].trimmingCharacters(in: .punctuationCharacters).lowercased()) {
                break
            }
            if meaningful.isEmpty && clean.lowercased() == "and" { continue }
            if filler.contains(clean.lowercased()) { continue }
            meaningful.append(clean)
            if meaningful.count == 6 { break }
        }

        let trailingJoiners = ["and", "or", "to", "with", "for", "in", "on"]
        while !meaningful.isEmpty && trailingJoiners.contains(meaningful.last?.lowercased() ?? "") {
            meaningful.removeLast()
        }
        guard !meaningful.isEmpty else { return "New chat" }
        var title = meaningful.joined(separator: " ")
        while title.count > 48 && meaningful.count > 2 {
            meaningful.removeLast()
            title = meaningful.joined(separator: " ")
        }
        guard let first = title.first else { return "New chat" }
        return String(first).uppercased() + String(title.dropFirst())
    }

    static func displayTitle(_ title: String, request: String) -> String {
        let normalized = title.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !normalized.isEmpty else { return suggested(from: request) }
        if normalized.localizedCaseInsensitiveCompare(request.trimmingCharacters(in: .whitespacesAndNewlines)) == .orderedSame {
            return suggested(from: request)
        }
        if normalized.count > 54 || normalized.split(whereSeparator: \.isWhitespace).count > 8 {
            return suggested(from: normalized)
        }
        return normalized
    }
}
