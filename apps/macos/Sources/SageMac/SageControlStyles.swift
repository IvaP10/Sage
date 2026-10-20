import SwiftUI

struct SageSidebarButtonStyle: ButtonStyle {
    var selected = false
    var externallyHovered = false

    func makeBody(configuration: Configuration) -> some View {
        SageSidebarButtonBody(
            configuration: configuration,
            selected: selected,
            externallyHovered: externallyHovered
        )
    }
}

private struct SageSidebarButtonBody: View {
    let configuration: ButtonStyleConfiguration
    let selected: Bool
    let externallyHovered: Bool
    @Environment(\.isEnabled) private var isEnabled
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isHovering = false

    private var fill: Color {
        guard isEnabled else { return .clear }
        if configuration.isPressed { return SageTheme.selectionFill.opacity(1.35) }
        if selected { return SageTheme.selectionFill }
        if isHovering || externallyHovered { return SageTheme.hoverFill }
        return .clear
    }

    var body: some View {
        configuration.label
            .foregroundStyle(isEnabled ? Color.primary : Color.secondary)
            .background(fill, in: RoundedRectangle(cornerRadius: SageLayout.controlRadius, style: .continuous))
            .opacity(isEnabled ? 1 : 0.48)
            .onHover { isHovering = $0 }
            .animation(reduceMotion ? nil : .easeOut(duration: 0.14), value: isHovering)
            .animation(reduceMotion ? nil : .easeOut(duration: 0.1), value: configuration.isPressed)
    }
}

struct SageCircleButtonStyle: ButtonStyle {
    let fill: Color
    let foreground: Color

    func makeBody(configuration: Configuration) -> some View {
        SageCircleButtonBody(configuration: configuration, fill: fill, foreground: foreground)
    }
}

private struct SageCircleButtonBody: View {
    let configuration: ButtonStyleConfiguration
    let fill: Color
    let foreground: Color
    @Environment(\.isEnabled) private var isEnabled
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isHovering = false

    var body: some View {
        configuration.label
            .foregroundStyle(isEnabled ? foreground : Color.secondary.opacity(0.55))
            .background(
                isEnabled
                    ? (configuration.isPressed ? SageTheme.selectionFill : (isHovering ? fill.opacity(0.88) : fill))
                    : SageTheme.hoverFill,
                in: Circle()
            )
            .opacity(isEnabled ? 1 : 0.62)
            .onHover { isHovering = $0 }
            .animation(reduceMotion ? nil : .easeOut(duration: 0.14), value: isHovering)
    }
}

struct SageBorderedButtonStyle: ButtonStyle {
    var destructive = false

    func makeBody(configuration: Configuration) -> some View {
        SageBorderedButtonBody(configuration: configuration, destructive: destructive)
    }
}

private struct SageBorderedButtonBody: View {
    let configuration: ButtonStyleConfiguration
    let destructive: Bool
    @Environment(\.isEnabled) private var isEnabled
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isHovering = false

    var body: some View {
        configuration.label
            .font(SageTypography.secondary.weight(.medium))
            .foregroundStyle(destructive ? SageTheme.danger : Color.primary)
            .padding(.horizontal, 12)
            .frame(minHeight: 30)
            .background(
                configuration.isPressed
                    ? SageTheme.selectionFill
                    : (isHovering ? SageTheme.hoverFill : Color.clear),
                in: RoundedRectangle(cornerRadius: SageLayout.smallRadius, style: .continuous)
            )
            .overlay {
                RoundedRectangle(cornerRadius: SageLayout.smallRadius, style: .continuous)
                    .stroke(SageTheme.stroke, lineWidth: 1)
            }
            .opacity(isEnabled ? 1 : 0.45)
            .onHover { isHovering = $0 }
            .animation(reduceMotion ? nil : .easeOut(duration: 0.14), value: isHovering)
    }
}
