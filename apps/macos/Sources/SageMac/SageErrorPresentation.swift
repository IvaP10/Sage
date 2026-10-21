import Foundation

enum SageErrorPresentation {
    static func conversationCopy(for rawMessage: String) -> String {
        let message = rawMessage.trimmingCharacters(in: .whitespacesAndNewlines)
        if isDiagnostic(message) {
            return "Action not completed"
        }
        return message
    }

    static func isDiagnostic(_ message: String) -> Bool {
        let lower = message.lowercased()
        return [
            "model provider failed:", "first-party local inference worker", "inference worker",
            "model error:", "execution failed:", "executor unavailable:", "invalid action:",
            "protocol error:", "operation timed out:", "error domain=", "panic:",
            "thread 'main' panicked", "verification failed:", "permission is required:",
            "policy denied action:", "capability rejected:", "approval rejected:",
            "permission denied:", "permission required", "connection lost", "connection failed",
            "could not connect", "no model is connected", "model generation remains unavailable",
            "the action's effects could not be verified", "the app started, but macos",
        ].contains(where: { lower.contains($0) })
    }
}
