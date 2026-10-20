import XCTest
@testable import SageMac

final class ConversationPresentationTests: XCTestCase {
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

    func testModelReadinessErrorsAreFriendlyAndDetailsStayExpandable() {
        let diagnostic = "model provider failed: Sage's first-party local inference worker is not yet available"
        XCTAssertEqual(
            SageErrorPresentation.conversationCopy(for: diagnostic),
            "No model is connected for this request. Connect your on-device LLM in Settings."
        )
        XCTAssertTrue(SageErrorPresentation.isDiagnostic(diagnostic))
    }

    func testOperationalErrorsKeepTheirActualReason() {
        for (raw, expected) in [
            ("model provider failed: The selected model endpoint returned HTTP 404.", "The selected model endpoint returned HTTP 404."),
            ("execution failed: Enable Accessibility for Sage in System Settings to use this action", "Enable Accessibility for Sage in System Settings to use this action"),
            ("verification failed: The requested tab did not appear.", "The requested tab did not appear."),
        ] {
            XCTAssertEqual(SageErrorPresentation.conversationCopy(for: raw), expected)
        }
    }
}
