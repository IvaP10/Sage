import Foundation

enum DictationFieldGeometry {
    static let controlSize = CGSize(width: 36, height: 36)

    /// AX uses a top-left origin on the primary display. AppKit uses its
    /// bottom-left origin, including negative origins on other displays.
    static func placement(
        accessibilityFrame: CGRect, primaryTop: CGFloat, visibleScreens: [CGRect]
    ) -> CGRect? {
        let values = [
            accessibilityFrame.minX, accessibilityFrame.minY,
            accessibilityFrame.width, accessibilityFrame.height, primaryTop,
        ]
        guard values.allSatisfy(\.isFinite),
              accessibilityFrame.width > 0, accessibilityFrame.height > 0 else { return nil }
        let field = CGRect(
            x: accessibilityFrame.minX, y: primaryTop - accessibilityFrame.maxY,
            width: accessibilityFrame.width, height: accessibilityFrame.height
        )
        let screens = visibleScreens.filter {
            !$0.isNull && !$0.isInfinite
                && [$0.minX, $0.minY, $0.width, $0.height].allSatisfy(\.isFinite)
                && $0.width >= controlSize.width + 16 && $0.height >= controlSize.height + 16
        }
        guard let screen = screens.max(by: {
            area($0.intersection(field)) < area($1.intersection(field))
        }), area(screen.intersection(field)) > 0 else { return nil }
        let available = screen.insetBy(dx: 8, dy: 8)
        let x = field.maxX - controlSize.width
        let y = field.maxY - controlSize.height
        let candidates = [
            CGRect(origin: CGPoint(x: field.maxX + 6, y: y), size: controlSize),
            CGRect(origin: CGPoint(x: field.minX - controlSize.width - 6, y: y), size: controlSize),
            CGRect(origin: CGPoint(x: x, y: field.minY - controlSize.height - 6), size: controlSize),
            CGRect(origin: CGPoint(x: x, y: field.maxY + 6), size: controlSize),
        ]
        if let outside = candidates.first(where: { available.contains($0) }) { return outside }
        // Full-window editors may have no surrounding space. Keep the control
        // in the lower trailing corner rather than following the text cursor.
        return CGRect(
            x: min(max(x - 8, available.minX), available.maxX - controlSize.width),
            y: min(max(field.minY + 8, available.minY), available.maxY - controlSize.height),
            width: controlSize.width, height: controlSize.height
        )
    }

    private static func area(_ rect: CGRect) -> CGFloat {
        rect.isNull || rect.isInfinite ? 0 : max(0, rect.width) * max(0, rect.height)
    }
}
