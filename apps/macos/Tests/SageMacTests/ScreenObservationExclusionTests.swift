import XCTest
@testable import SageMac

final class ScreenObservationExclusionTests: XCTestCase {
    func testExactBundleIdentifiersNormalizeCaseAndSeparators() {
        let configured = "com.apple.mail\nCHROME, com.example.editor"
        XCTAssertTrue(ScreenObservationExclusionPolicy.isValidConfiguration(configured))
        XCTAssertTrue(ScreenObservationExclusionPolicy.excludes(
            identifier: "com.apple.mail",
            configuration: configured
        ))
        XCTAssertTrue(ScreenObservationExclusionPolicy.excludes(
            identifier: "Chrome",
            configuration: configured
        ))
        XCTAssertFalse(ScreenObservationExclusionPolicy.excludes(
            identifier: "com.google.chrome.helper",
            configuration: configured
        ))
    }

    func testMalformedOrOversizedConfigurationFailsClosed() {
        XCTAssertFalse(ScreenObservationExclusionPolicy.isValidConfiguration("com.example.*"))
        XCTAssertTrue(ScreenObservationExclusionPolicy.excludes(
            identifier: "com.example.editor",
            configuration: "com.example.*"
        ))
        XCTAssertFalse(ScreenObservationExclusionPolicy.isValidConfiguration(
            String(repeating: "a", count: 8_193)
        ))
    }
}
