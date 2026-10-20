@preconcurrency import ApplicationServices
import Foundation
import os

/// Immutable identity transferred from the inspection lane. The AX reference
/// is used only for identity comparison after inspection; it grants no action.
struct DictationFieldAnchor: @unchecked Sendable {
    let applicationProcessID: pid_t
    let processID: pid_t
    let element: AXUIElement
    let frame: CGRect
    let observedAt: ContinuousClock.Instant

    func isFresh(now: ContinuousClock.Instant = .now) -> Bool {
        now >= observedAt && now - observedAt < .seconds(2)
    }

    func matches(processID: pid_t, element: AXUIElement) -> Bool {
        self.processID == processID && CFEqual(self.element, element)
    }

    func permitsCapture(
        processID: pid_t, element: AXUIElement, now: ContinuousClock.Instant = .now
    ) -> Bool {
        isFresh(now: now) && matches(processID: processID, element: element)
    }
}

enum DictationFieldInspector {
    private static let signposter = OSSignposter(
        subsystem: "com.ivanpadeliya.sage", category: "Dictation field"
    )
    /// Never reads field text, selection, labels, window titles or screenshots.
    /// Every call has a short IPC timeout and the complete scan has a deadline.
    static func inspect(processID: pid_t) -> DictationFieldAnchor? {
        let interval = signposter.beginInterval("Field eligibility")
        defer { signposter.endInterval("Field eligibility", interval) }
        guard AXIsProcessTrusted() else { return nil }
        let deadline = ContinuousClock.now + .milliseconds(120)
        let application = AXUIElementCreateApplication(processID)
        _ = AXUIElementSetMessagingTimeout(application, 0.04)
        func attribute(_ name: CFString, from element: AXUIElement) -> CFTypeRef? {
            guard ContinuousClock.now < deadline else { return nil }
            var value: CFTypeRef?
            guard AXUIElementCopyAttributeValue(element, name, &value) == .success else { return nil }
            return value
        }
        guard let raw = attribute(kAXFocusedUIElementAttribute as CFString, from: application),
              CFGetTypeID(raw) == AXUIElementGetTypeID() else { return nil }
        let element = unsafeDowncast(raw, to: AXUIElement.self)
        var elementProcessID: pid_t = 0
        guard AXUIElementGetPid(element, &elementProcessID) == .success,
              elementProcessID > 0 else { return nil }
        _ = AXUIElementSetMessagingTimeout(element, 0.04)
        let role = attribute(kAXRoleAttribute as CFString, from: element) as? String
        let subrole = attribute(kAXSubroleAttribute as CFString, from: element) as? String
        guard let role,
              AccessibilityDictationTarget.canDictateInto(role: role, subrole: subrole),
              attribute(kAXEnabledAttribute as CFString, from: element) as? Bool == true,
              attribute("AXProtectedContent" as CFString, from: element) as? Bool != true,
              attribute("AXHidden" as CFString, from: element) as? Bool != true else { return nil }
        for name in [kAXValueAttribute, kAXSelectedTextRangeAttribute] {
            guard ContinuousClock.now < deadline else { return nil }
            var settable = DarwinBoolean(false)
            guard AXUIElementIsAttributeSettable(element, name as CFString, &settable) == .success,
                  settable.boolValue else { return nil }
        }
        guard let position = attribute(kAXPositionAttribute as CFString, from: element),
              let size = attribute(kAXSizeAttribute as CFString, from: element),
              CFGetTypeID(position) == AXValueGetTypeID(), CFGetTypeID(size) == AXValueGetTypeID()
        else { return nil }
        var origin = CGPoint.zero
        var dimensions = CGSize.zero
        guard AXValueGetValue(unsafeDowncast(position, to: AXValue.self), .cgPoint, &origin),
              AXValueGetValue(unsafeDowncast(size, to: AXValue.self), .cgSize, &dimensions),
              ContinuousClock.now < deadline else { return nil }
        return DictationFieldAnchor(
            applicationProcessID: processID, processID: elementProcessID, element: element,
            frame: CGRect(origin: origin, size: dimensions), observedAt: .now
        )
    }
}
