import XCTest
@testable import SageMac

final class NotificationPresentationTests: XCTestCase {
    func testTaskCompletionUsesTheSharedToastWithoutLeakingResponseText() {
        let privateResponse = "Private answer from the conversation"
        let content = SageNotificationPresentation.taskCompletion(
            title: "Task completed",
            taskID: "task-1"
        )

        XCTAssertEqual(content?.tone, .success)
        XCTAssertEqual(content?.message, "Open Sage to view the response.")
        XCTAssertFalse(content?.message.contains(privateResponse) ?? true)
    }

    func testTerminalFailureShowsOnlyGenericReviewCopy() {
        let privateError = "Internal failure with private data"
        let content = SageNotificationPresentation.taskFailure(
            code: "task_failed",
            taskID: "task-2"
        )

        XCTAssertEqual(content?.tone, .attention)
        XCTAssertEqual(content?.message, "A task needs attention. Open Sage to review it.")
        XCTAssertFalse(content?.message.contains(privateError) ?? true)
        XCTAssertNil(SageNotificationPresentation.taskFailure(code: "model_error", taskID: "task-2"))
        XCTAssertNil(SageNotificationPresentation.taskFailure(code: "task_failed", taskID: ""))
    }

    func testUnknownAndOrphanNotificationsDoNotClaimTaskCompletion() {
        XCTAssertNil(SageNotificationPresentation.taskCompletion(
            title: "Permission changed",
            taskID: "task-1"
        ))
        XCTAssertNil(SageNotificationPresentation.taskCompletion(
            title: "Task completed",
            taskID: " \n"
        ))
    }
}
