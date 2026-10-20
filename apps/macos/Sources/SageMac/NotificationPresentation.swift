import Foundation

struct SageNotificationContent: Equatable {
    let tone: SageNotificationTone
    let message: String
}

enum SageNotificationTone: Equatable {
    case success
    case attention
}

enum SageNotificationPresentation {
    static func taskCompletion(title: String, taskID: String) -> SageNotificationContent? {
        guard title == "Task completed",
              !taskID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        // Completion notifications float above other apps. Keep the task's
        // potentially private answer in Sage's conversation instead.
        return SageNotificationContent(
            tone: .success,
            message: "Open Sage to view the response."
        )
    }

    static func taskFailure(code: String, taskID: String) -> SageNotificationContent? {
        guard code == "task_failed",
              !taskID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return nil
        }
        // Keep error details in the task view; terminal failures only announce
        // that the user should review the task in Sage.
        return SageNotificationContent(
            tone: .attention,
            message: "A task needs attention. Open Sage to review it."
        )
    }
}
