import AppKit
import SwiftUI

enum SageTheme {
    static let accent = adaptive("SageAccent", light: (0.22, 0.28, 0.24), dark: (0.88, 0.88, 0.84))
    static let canvas = adaptive("SageCanvas", light: (0.98, 0.98, 0.97), dark: (0.086, 0.086, 0.090))
    static let sidebar = adaptive("SageSidebar", light: (0.95, 0.95, 0.94), dark: (0.065, 0.065, 0.069))
    static let card = adaptive("SageCard", light: (1, 1, 1), dark: (0.112, 0.112, 0.118))
    static let inputFill = adaptive("SageInput", light: (0.96, 0.96, 0.95), dark: (0.12, 0.12, 0.126))
    static let inputFocusedFill = adaptive("SageInputFocused", light: (1, 1, 1), dark: (0.14, 0.14, 0.146))
    static let hoverFill = adaptive("SageHover", light: (0, 0, 0), dark: (1, 1, 1)).opacity(0.045)
    static let selectionFill = adaptive("SageSelection", light: (0, 0, 0), dark: (1, 1, 1)).opacity(0.085)
    static let userBubble = adaptive("SageUserBubble", light: (0.92, 0.92, 0.91), dark: (0.145, 0.145, 0.153))
    static let stroke = adaptive("SageStroke", light: (0, 0, 0), dark: (1, 1, 1)).opacity(0.065)
    static let strongStroke = adaptive("SageStrongStroke", light: (0, 0, 0), dark: (1, 1, 1)).opacity(0.13)
    static let primaryAction = adaptive("SagePrimaryAction", light: (0.16, 0.16, 0.17), dark: (0.91, 0.91, 0.88))
    static let primaryActionInk = adaptive("SagePrimaryActionInk", light: (1, 1, 1), dark: (0.10, 0.10, 0.11))
    static let muted = adaptive("SageMuted", light: (0.40, 0.40, 0.42), dark: (0.61, 0.61, 0.63))
    static let faint = adaptive("SageFaint", light: (0.40, 0.40, 0.42), dark: (0.52, 0.52, 0.55))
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
