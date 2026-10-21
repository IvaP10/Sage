import XCTest
@testable import SageMac

final class ChatHistorySectionTests: XCTestCase {
    private var calendar: Calendar {
        var value = Calendar(identifier: .gregorian)
        value.timeZone = TimeZone(identifier: "Asia/Kolkata")!
        return value
    }

    private func date(_ day: Int, hour: Int = 12) -> Date {
        calendar.date(from: DateComponents(year: 2026, month: 10, day: day, hour: hour))!
    }

    func testHistoryUsesCalendarDaysAndKeepsUnknownDatesInRecent() {
        let now = date(21, hour: 1)
        for (value, expected): (Date?, ChatHistorySection) in [
            (date(21), .today), (date(20, hour: 23), .yesterday),
            (date(19), .previous7Days), (date(15), .previous7Days),
            (date(14), .previous30Days), (date(1), .previous30Days),
            (nil, .recent),
        ] {
            XCTAssertEqual(ChatHistorySection.section(for: value, now: now, calendar: calendar), expected)
        }
        let older = calendar.date(byAdding: .day, value: -30, to: now)!
        XCTAssertEqual(ChatHistorySection.section(for: older, now: now, calendar: calendar), .older)
    }

    func testLocalMidnightMovesYesterdayIntoItsOwnSection() {
        let beforeMidnight = date(20, hour: 23)
        let afterMidnight = date(21, hour: 0)
        XCTAssertEqual(ChatHistorySection.section(for: beforeMidnight, now: beforeMidnight, calendar: calendar), .today)
        XCTAssertEqual(ChatHistorySection.section(for: beforeMidnight, now: afterMidnight, calendar: calendar), .yesterday)
    }

    func testSavedConversationDatesDecodeWithAndWithoutFractionalSeconds() throws {
        for timestamp in ["2026-10-20T18:30:00Z", "2026-10-20T18:30:00.123456789+00:00"] {
            let json = """
            {"id":"chat","title":"A chat","summary":"","pinned":false,"archived":false,"updated_at":"\(timestamp)"}
            """
            let conversation = try decodeKnowledge(ConversationRecord.self, json)
            XCTAssertNotNil(conversation.lastActivity)
            XCTAssertEqual(ChatHistorySection.section(for: conversation.lastActivity, now: date(21), calendar: calendar), .today)
        }
        let legacy = try decodeKnowledge(ConversationRecord.self, """
        {"id":"chat","title":"A chat","summary":"","pinned":false,"archived":false}
        """)
        XCTAssertNil(legacy.lastActivity)
    }
}
