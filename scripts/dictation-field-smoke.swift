import AppKit
@preconcurrency import ApplicationServices
import Foundation

@main
enum DictationFieldSmoke {
    @MainActor
    static func main() {
        let primary = CGRect(x: 0, y: 0, width: 1440, height: 900)
        let secondary = CGRect(x: -1280, y: 0, width: 1280, height: 1024)
        let upper = CGRect(x: 0, y: 900, width: 1440, height: 900)
        let screens = [primary, secondary, upper]
        func place(_ rect: CGRect, screens: [CGRect] = screens) -> CGRect? {
            DictationFieldGeometry.placement(
                accessibilityFrame: rect, primaryTop: 900, visibleScreens: screens
            )
        }
        let field = CGRect(x: 100, y: 100, width: 300, height: 30)
        let button = place(field)!
        precondition(button.minX == 406 && primary.contains(button))
        let cocoaField = CGRect(x: 100, y: 770, width: 300, height: 30)
        precondition(!button.intersects(cocoaField), "Place outside the field when space permits")
        precondition(secondary.contains(place(CGRect(x: -1200, y: 100, width: 300, height: 40))!))
        precondition(upper.contains(place(CGRect(x: 100, y: -800, width: 300, height: 40))!))
        precondition(primary.contains(place(primary)!))
        for invalid in [
            CGRect.zero, CGRect(x: 99999, y: 100, width: 50, height: 20),
            CGRect(x: CGFloat.nan, y: 100, width: 50, height: 20),
            CGRect(x: 100, y: 100, width: CGFloat.infinity, height: 20),
        ] { precondition(place(invalid) == nil) }
        precondition(place(field, screens: []) == nil)
        precondition(place(field, screens: [CGRect(x: 0, y: 0, width: 20, height: 20)]) == nil)
        precondition(place(field, screens: [CGRect(x: CGFloat.nan, y: 0, width: 1440, height: 900)]) == nil)

        let app = AXUIElementCreateApplication(42)
        let sameApp = AXUIElementCreateApplication(42)
        let otherObject = AXUIElementCreateSystemWide()
        let now = ContinuousClock.now
        let anchor = DictationFieldAnchor(
            applicationProcessID: 41, processID: 42, element: app, frame: field, observedAt: now
        )
        precondition(anchor.matches(processID: 42, element: sameApp))
        precondition(!anchor.matches(processID: 43, element: sameApp))
        precondition(!anchor.matches(processID: 42, element: otherObject))
        precondition(anchor.isFresh(now: now))
        precondition(anchor.isFresh(now: now + .milliseconds(1999)))
        precondition(!anchor.isFresh(now: now + .seconds(2)))
        precondition(!anchor.isFresh(now: now - .milliseconds(1)))
        precondition(anchor.permitsCapture(processID: 42, element: sameApp, now: now))
        precondition(!anchor.permitsCapture(processID: 43, element: sameApp, now: now))
        precondition(!anchor.permitsCapture(processID: 42, element: otherObject, now: now))
        precondition(!anchor.permitsCapture(processID: 42, element: sameApp, now: now + .seconds(2)))
        precondition(AccessibilityDictationTarget.canDictateInto(role: kAXTextAreaRole as String, subrole: nil))
        precondition(!AccessibilityDictationTarget.canDictateInto(
            role: kAXTextFieldRole as String, subrole: kAXSecureTextFieldSubrole as String
        ))
        precondition(!AccessibilityDictationTarget.canDictateInto(role: kAXButtonRole as String, subrole: nil))
        precondition(ScreenObservationExclusionPolicy.excludes(
            identifier: "com.example.Private", configuration: "com.example.private"
        ))
        precondition(ScreenObservationExclusionPolicy.excludes(
            identifier: "com.example.Editor", configuration: "invalid setting!"
        ))

        let start = ContinuousClock.now
        var placed = 0
        for index in 0..<10_000 {
            let x = CGFloat((index * 37) % 4000 - 1400)
            let y = CGFloat((index * 71) % 2700 - 900)
            if let result = place(CGRect(x: x, y: y, width: 150, height: 28)) {
                precondition(result.size == DictationFieldGeometry.controlSize)
                precondition(screens.contains(where: { $0.insetBy(dx: 8, dy: 8).contains(result) }))
                placed += 1
            }
        }
        let duration = start.duration(to: .now)
        print("Dictation field placement, display coordinates, secure roles, exclusions, target identity and expiry passed.")
        print("10,000 geometry checks: \(duration), \(placed) visible placements. This excludes native AX and speech latency.")
        if !AXIsProcessTrusted() {
            precondition(DictationFieldInspector.inspect(processID: ProcessInfo.processInfo.processIdentifier) == nil)
            print("Untrusted inspection refused without requesting permission or reading field content.")
        }
    }
}
