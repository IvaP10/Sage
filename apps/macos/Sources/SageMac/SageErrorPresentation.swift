import Foundation

enum SageErrorPresentation {
    static func conversationCopy(for rawMessage: String) -> String {
        let message = rawMessage.trimmingCharacters(in: .whitespacesAndNewlines)
        let lower = message.lowercased()

        if isModelUnavailable(lower) {
            return "No model is connected for this request. Connect your on-device LLM in Settings."
        }
        for prefix in ["model provider failed:", "execution failed:", "executor unavailable:",
                       "verification failed:", "permission is required:", "policy denied action:",
                       "capability rejected:", "approval rejected:", "invalid action:", "operation timed out:"] {
            if lower.hasPrefix(prefix) {
                return String(message.dropFirst(prefix.count))
                    .trimmingCharacters(in: .whitespacesAndNewlines)
            }
        }
        if lower.contains("permission required") || lower.hasPrefix("permission denied:") {
            return "Sage needs permission before it can continue. Review the request and try again."
        }
        if lower.contains("connection lost") || lower.contains("connection failed")
            || lower.contains("could not connect") || lower.contains("socket") {
            return "Sage lost its connection. Reconnect and try again."
        }
        if isDiagnostic(message) {
            return "Sage couldn't complete this task. You can try again or review Settings."
        }
        return message
    }

    static func isDiagnostic(_ message: String) -> Bool {
        let lower = message.lowercased()
        return [
            "model provider failed:", "first-party local inference worker", "inference worker",
            "model error:", "execution failed:", "executor unavailable:", "invalid action:",
            "protocol error:", "operation timed out:", "error domain=", "panic:",
            "thread 'main' panicked",
        ].contains(where: { lower.contains($0) })
    }

    private static func isModelUnavailable(_ lower: String) -> Bool {
        lower.contains("first-party local inference worker")
            || lower.contains("no model is connected")
            || lower.contains("model generation remains unavailable")
    }
}
