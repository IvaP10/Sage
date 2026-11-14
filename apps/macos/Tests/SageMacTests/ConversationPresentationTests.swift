import XCTest
@testable import SageMac

final class ConversationPresentationTests: XCTestCase {
    func testModelPreparationFailureExplainsTheCauseOnlyWhenNoEffectWasAdmitted() {
        var task = Sage_Ipc_V2_TaskUpdate()
        task.taskID = "fixture"
        task.status = .failed
        task.executionFacts = Sage_Ipc_V2_ExecutionFacts()
        task.finalOutcome = "model provider failed: The selected model returned prose instead of an argument proposal or clarification. No action was dispatched."
        XCTAssertEqual(TaskPresentation.response(for: task, messages: [], streamed: nil),
            "The model couldn't prepare the action. No action ran.")
        XCTAssertEqual(TaskPresentation.label(task), "Action not completed")
        task.executionFacts.uncertain = 1
        XCTAssertEqual(TaskPresentation.response(for: task, messages: [], streamed: nil), "Action not completed")
        task.executionFacts.uncertain = 0
        task.totalActions = 1
        XCTAssertEqual(TaskPresentation.response(for: task, messages: [], streamed: nil), "Action not completed")
        task.totalActions = 0
        task.status = .partial
        XCTAssertEqual(TaskPresentation.response(for: task, messages: [], streamed: nil), "Action not completed")
    }
    func testReadOnlyRepliesRequireCompleteIndependentExecutionFacts() {
        var task = Sage_Ipc_V2_TaskUpdate()
        task.taskID = "fixture"
        task.status = .succeeded
        task.totalActions = 1
        task.completedActions = 1
        task.readOnlyTask = true
        task.executionFacts.verified = 1
        task.finalOutcome = "The selected connection is the local 2B model."
        XCTAssertEqual(TaskPresentation.response(for: task, messages: [], streamed: nil), task.finalOutcome)
        XCTAssertEqual(TaskPresentation.label(task), "Action completed")
        task.readOnlyTask = false
        XCTAssertEqual(TaskPresentation.response(for: task, messages: [], streamed: nil), "Action completed")
        task.readOnlyTask = true
        task.executionFacts.uncertain = 1
        XCTAssertEqual(TaskPresentation.response(for: task, messages: [], streamed: nil), "Action not completed")
        task.executionFacts.uncertain = 0
        task.status = .partial
        XCTAssertEqual(TaskPresentation.response(for: task, messages: [], streamed: nil), "Action not completed")
    }
    func testLongRequestsGetShortLocalConversationTitles() {
        XCTAssertEqual(
            ConversationTitle.suggested(from: "Could you please open Apple Notes and create a note titled Weekly planning for my team?"),
            "Open Apple Notes"
        )
        XCTAssertEqual(
            ConversationTitle.suggested(from: "Create a new folder called Budget in Documents"),
            "Create folder Budget in Documents"
        )
    }

    func testConversationTitlesReplaceRawRequestsAndKeepShortServerTitles() {
        let request = "Find the latest invoice from Acme and summarize the key dates and total"
        XCTAssertEqual(ConversationTitle.displayTitle(request, request: request), "Find latest invoice from Acme")
        XCTAssertEqual(ConversationTitle.displayTitle("Invoice dates", request: request), "Invoice dates")
    }

    func testModelReadinessErrorsUseThePlainActionResult() {
        let diagnostic = "model provider failed: Sage's first-party local inference worker is not yet available"
        XCTAssertEqual(
            SageErrorPresentation.conversationCopy(for: diagnostic),
            "Action not completed"
        )
        XCTAssertTrue(SageErrorPresentation.isDiagnostic(diagnostic))
    }

    func testOperationalErrorsUseThePlainActionResult() {
        for raw in [
            "model provider failed: The selected model endpoint returned HTTP 404.",
            "execution failed: Enable Accessibility for Sage in System Settings to use this action",
            "verification failed: The requested tab did not appear.",
        ] {
            XCTAssertEqual(SageErrorPresentation.conversationCopy(for: raw), "Action not completed")
        }
    }
}
