import ApplicationServices
import XCTest
@testable import SageMac

final class NativeTextEntryTests: XCTestCase {
    func testOnlyLabeledNonSensitiveTextFieldsAreEligible() {
        XCTAssertTrue(NativeTextEntryPreparation.canTypeText(
            role: kAXTextFieldRole as String,
            subrole: nil,
            protected: false,
            label: "Search"
        ))
        XCTAssertTrue(NativeTextEntryPreparation.canTypeText(
            role: kAXTextAreaRole as String,
            subrole: nil,
            protected: false,
            label: "Message"
        ))
        XCTAssertFalse(NativeTextEntryPreparation.canTypeText(
            role: kAXTextFieldRole as String,
            subrole: kAXSecureTextFieldSubrole as String,
            protected: false,
            label: "Search"
        ))
        XCTAssertFalse(NativeTextEntryPreparation.canTypeText(
            role: kAXTextFieldRole as String,
            subrole: nil,
            protected: true,
            label: "Search"
        ))
        XCTAssertFalse(NativeTextEntryPreparation.canTypeText(
            role: kAXTextFieldRole as String,
            subrole: nil,
            protected: false,
            label: "One-time verification code"
        ))
        XCTAssertFalse(NativeTextEntryPreparation.canTypeText(
            role: kAXTextFieldRole as String,
            subrole: nil,
            protected: false,
            label: "PIN"
        ))
        XCTAssertFalse(NativeTextEntryPreparation.canTypeText(
            role: kAXTextFieldRole as String,
            subrole: nil,
            protected: false,
            label: "   "
        ))
        XCTAssertFalse(NativeTextEntryPreparation.canTypeText(
            role: kAXButtonRole as String,
            subrole: nil,
            protected: false,
            label: "Search"
        ))
    }

    func testInsertionReplacesSelectionAndPlacesCursorAfterUnicodeText() throws {
        let plan = try NativeTextEntryPreparation.insertionPlan(
            original: "A🐈B",
            selection: CFRange(location: 3, length: 1),
            text: "xy"
        )
        XCTAssertEqual(plan.updated, "A🐈xy")
        XCTAssertEqual(plan.caret, 5)
    }

    func testInsertionRejectsOutOfRangeSelectionsAndOversizedText() {
        XCTAssertThrowsError(try NativeTextEntryPreparation.insertionPlan(
            original: "abc",
            selection: CFRange(location: 3, length: 1),
            text: "x"
        ))
        XCTAssertThrowsError(try NativeTextEntryPreparation.insertionPlan(
            original: "abc",
            selection: CFRange(location: 1, length: 0),
            text: String(repeating: "x", count: 4_097)
        ))
    }
}
