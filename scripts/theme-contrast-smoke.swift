import AppKit
import SwiftUI

@main
enum ThemeContrastSmoke {
    @MainActor static func main() {
        for name in [NSAppearance.Name.darkAqua, .aqua] {
            let appearance = NSAppearance(named: name)!
            appearance.performAsCurrentDrawingAppearance {
                precondition(contrast(SageTheme.muted, SageTheme.canvas) >= 4.5)
                precondition(contrast(SageTheme.muted, SageTheme.card) >= 4.5)
                precondition(contrast(SageTheme.faint, SageTheme.sidebar) >= 4.5)
                precondition(contrast(SageTheme.primaryAction, SageTheme.primaryActionInk) >= 7)
                precondition(contrast(SageTheme.accent, SageTheme.canvas) >= 4.5)
                for color in [SageTheme.canvas, SageTheme.sidebar, SageTheme.card] {
                    let components = rgb(color)
                    precondition(components.max()! - components.min()! < 0.03, "Main surfaces must stay neutral")
                }
            }
        }
        let glass = rgb(SageTheme.glassAccent)
        for (actual, expected) in zip(glass, [0.35, 0.85, 0.83]) {
            precondition(abs(actual - expected) < 0.001)
        }
        print("Theme: neutral main surfaces, text/action contrast in both appearances and the notification accent passed.")
    }

    @MainActor private static func rgb(_ color: Color) -> [Double] {
        let resolved = NSColor(color).usingColorSpace(.sRGB)!
        return [Double(resolved.redComponent), Double(resolved.greenComponent), Double(resolved.blueComponent)]
    }

    @MainActor private static func luminance(_ color: Color) -> Double {
        let channels = rgb(color).map { $0 <= 0.04045 ? $0 / 12.92 : pow(($0 + 0.055) / 1.055, 2.4) }
        return channels[0] * 0.2126 + channels[1] * 0.7152 + channels[2] * 0.0722
    }

    @MainActor private static func contrast(_ first: Color, _ second: Color) -> Double {
        let values = [luminance(first), luminance(second)]
        return (values.max()! + 0.05) / (values.min()! + 0.05)
    }
}
