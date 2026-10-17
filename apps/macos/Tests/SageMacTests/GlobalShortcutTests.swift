import XCTest
@testable import SageMac

final class GlobalShortcutTests: XCTestCase {
    @MainActor
    func testShortcutFallbackStartsWithPreferenceAndUsesDistinctCombinations() {
        let choices = GlobalShortcutController.availableChoices
        XCTAssertGreaterThanOrEqual(choices.count, 2)

        let order = GlobalShortcutController.registrationOrder(preferredChoiceID: "control_option_k")
        XCTAssertEqual(order.first?.id, "control_option_k")
        XCTAssertEqual(Set(order.map { "\($0.keyCode):\($0.modifiers)" }).count, order.count)
    }

    @MainActor
    func testUnknownPreferenceStillReturnsAllFallbacks() {
        let order = GlobalShortcutController.registrationOrder(preferredChoiceID: "unknown")
        XCTAssertEqual(order, GlobalShortcutController.availableChoices)
    }

    @MainActor
    func testDictationShortcutsAreDistinctFromCompanionShortcuts() {
        let allChoices = GlobalShortcutController.availableChoices + GlobalShortcutController.dictationChoices
        let combinations = Set(allChoices.map { "\($0.keyCode):\($0.modifiers)" })
        XCTAssertEqual(combinations.count, allChoices.count)

        let order = GlobalShortcutController.registrationOrder(
            preferredChoiceID: "control_option_return",
            choices: GlobalShortcutController.dictationChoices
        )
        XCTAssertEqual(order.first?.id, "control_option_return")
    }
}
