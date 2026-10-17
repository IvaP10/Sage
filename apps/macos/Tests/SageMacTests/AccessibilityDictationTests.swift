import ApplicationServices
import XCTest
@testable import SageMac

final class AccessibilityDictationTests: XCTestCase {
    @MainActor
    func testOnlyEditableTextControlsAreEligibleAndSecureFieldsAreRejected() {
        XCTAssertTrue(AccessibilityDictationTarget.canDictateInto(role: kAXTextFieldRole as String, subrole: nil))
        XCTAssertTrue(AccessibilityDictationTarget.canDictateInto(role: kAXTextAreaRole as String, subrole: nil))
        XCTAssertFalse(AccessibilityDictationTarget.canDictateInto(role: kAXButtonRole as String, subrole: nil))
        XCTAssertFalse(AccessibilityDictationTarget.canDictateInto(
            role: kAXTextFieldRole as String,
            subrole: kAXSecureTextFieldSubrole as String
        ))
    }
}
