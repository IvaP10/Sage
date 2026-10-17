import AppKit
import SwiftUI

enum SageTheme {
    static let accent = adaptive("SageAccent", light: (0.0, 0.44, 0.45), dark: (0.35, 0.85, 0.83))
    static let canvas = adaptive("SageCanvas", light: (0.96, 0.98, 0.98), dark: (0.075, 0.115, 0.13))
    static let sidebar = adaptive("SageSidebar", light: (0.91, 0.95, 0.95), dark: (0.09, 0.15, 0.165))
    static let card = adaptive("SageCard", light: (1, 1, 1), dark: (0.12, 0.20, 0.22)).opacity(0.82)
    static let inputFill = accent.opacity(0.055)
    static let inputFocusedFill = accent.opacity(0.085)
    static let hoverFill = accent.opacity(0.065)
    static let selectionFill = accent.opacity(0.14)
    static let userBubble = accent.opacity(0.09)
    static let stroke = accent.opacity(0.13)
    static let strongStroke = accent.opacity(0.24)
    static let success = Color(red: 0.28, green: 0.76, blue: 0.46)
    static let warning = Color(red: 0.93, green: 0.64, blue: 0.24)
    static let danger = Color(red: 0.92, green: 0.35, blue: 0.36)

    // Floating surfaces always use a dark appearance, independently of the main window.
    static let glassAccent = Color(red: 0.35, green: 0.85, blue: 0.83)
    static let glassInk = Color(red: 0.06, green: 0.20, blue: 0.22)
    static let glassBase = Color(red: 0.12, green: 0.23, blue: 0.25)

    private static func adaptive(
        _ name: String,
        light: (CGFloat, CGFloat, CGFloat),
        dark: (CGFloat, CGFloat, CGFloat)
    ) -> Color {
        Color(nsColor: NSColor(name: NSColor.Name(name)) { appearance in
            let values = appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua ? dark : light
            return NSColor(srgbRed: values.0, green: values.1, blue: values.2, alpha: 1)
        })
    }
}

/// Shared frosted teal treatment for Sage's floating notifications and companion.
struct SageGlassSurface: View {
    var cornerRadius: CGFloat = 28
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
        ZStack {
            if reduceTransparency {
                SageTheme.glassBase
            } else {
                SageGlassMaterial()
                LinearGradient(
                    colors: [SageTheme.glassBase.opacity(0.48), SageTheme.glassInk.opacity(0.72)],
                    startPoint: .topLeading,
                    endPoint: .bottomTrailing
                )
                LinearGradient(
                    colors: [SageTheme.glassAccent.opacity(0.09), .clear, .white.opacity(0.045)],
                    startPoint: .bottomLeading,
                    endPoint: .topTrailing
                )
            }
        }
        .clipShape(shape)
        .overlay {
            shape.strokeBorder(
                LinearGradient(
                    colors: [SageTheme.glassAccent.opacity(0.56), .white.opacity(0.14), SageTheme.glassAccent.opacity(0.16)],
                    startPoint: .topLeading,
                    endPoint: .bottomTrailing
                ),
                lineWidth: 1
            )
        }
        .shadow(color: SageTheme.glassInk.opacity(0.24), radius: 16, y: 7)
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

private struct SageGlassMaterial: NSViewRepresentable {
    func makeNSView(context: Context) -> NSVisualEffectView {
        let view = NSVisualEffectView()
        view.material = .hudWindow
        view.blendingMode = .behindWindow
        view.state = .active
        view.appearance = NSAppearance(named: .darkAqua)
        return view
    }

    func updateNSView(_ nsView: NSVisualEffectView, context: Context) {}
}

/// A static texture avoids animation work while Sage is listening in the background.
struct SageDotTexture: View {
    var body: some View {
        Canvas { context, size in
            let columns = 15
            let rows = 3
            let spacing: CGFloat = 7
            for column in 0..<columns {
                let opacity = 0.09 + Double(column) / Double(columns - 1) * 0.70
                for row in 0..<rows {
                    let rect = CGRect(
                        x: size.width - CGFloat(columns - column) * spacing,
                        y: (size.height - CGFloat(rows - 1) * spacing) / 2 + CGFloat(row) * spacing - 1.7,
                        width: 3.4,
                        height: 3.4
                    )
                    context.fill(Path(ellipseIn: rect), with: .color(SageTheme.glassAccent.opacity(opacity)))
                }
            }
        }
        .frame(width: 105, height: 22)
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}
