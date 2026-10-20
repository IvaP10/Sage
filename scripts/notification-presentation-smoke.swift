import Foundation

@main
enum NotificationPresentationSmoke {
    static func main() {
        let completion = SageNotificationPresentation.taskCompletion(
            title: "Task completed",
            taskID: "task-1"
        )
        precondition(completion?.tone == .success)
        precondition(completion?.message == "Open Sage to view the response.")
        precondition(SageNotificationPresentation.taskCompletion(
            title: "Permission changed",
            taskID: "task-1"
        ) == nil)
        precondition(SageNotificationPresentation.taskCompletion(
            title: "Task completed",
            taskID: " \n"
        ) == nil)
        let failure = SageNotificationPresentation.taskFailure(
            code: "task_failed",
            taskID: "task-2"
        )
        precondition(failure?.tone == .attention)
        precondition(failure?.message == "A task needs attention. Open Sage to review it.")
        precondition(SageNotificationPresentation.taskFailure(code: "model_error", taskID: "task-2") == nil)
        precondition(SageNotificationPresentation.taskFailure(code: "task_failed", taskID: "") == nil)
        print("Task completion and terminal failure notifications use generic privacy-safe copy; unrelated events are ignored.")
    }
}
