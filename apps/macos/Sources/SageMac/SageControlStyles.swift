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
            .font(.system(size: 12, weight: .medium))
            .foregroundStyle(destructive ? SageTheme.danger : Color.primary)
            .padding(.horizontal, 12)
            .frame(minHeight: 32)
            .background(
                configuration.isPressed
                    ? SageTheme.selectionFill
                    : (isHovering ? SageTheme.selectionFill : SageTheme.inputFill),
                in: RoundedRectangle(cornerRadius: 7, style: .continuous)
            )
            .overlay {
                RoundedRectangle(cornerRadius: 7, style: .continuous)
                    .stroke(SageTheme.stroke, lineWidth: 1)
            }
            .opacity(isEnabled ? 1 : 0.45)
            .onHover { isHovering = $0 }
            .animation(reduceMotion ? nil : .easeOut(duration: 0.14), value: isHovering)
    }
}

struct SagePrimaryButtonStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        SagePrimaryButtonBody(configuration: configuration)
    }
}

private struct SagePrimaryButtonBody: View {
    let configuration: ButtonStyleConfiguration
    @Environment(\.isEnabled) private var isEnabled
    @State private var isHovering = false

    var body: some View {
        configuration.label
            .font(.system(size: 12, weight: .semibold))
            .foregroundStyle(SageTheme.primaryActionInk)
            .padding(.horizontal, 15)
            .frame(minHeight: 32)
            .background(SageTheme.primaryAction, in: RoundedRectangle(cornerRadius: 7))
            .opacity(isEnabled ? (configuration.isPressed ? 0.78 : isHovering ? 0.90 : 1) : 0.35)
            .onHover { isHovering = $0 }
    }
}

struct SageInputSurface: ViewModifier {
    func body(content: Content) -> some View {
        content
            .font(.system(size: 13))
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
            .background(SageTheme.inputFill, in: RoundedRectangle(cornerRadius: 7))
            .overlay(RoundedRectangle(cornerRadius: 7).stroke(SageTheme.stroke))
    }
}

struct SageSettingsMenu<Value: Hashable>: View {
    let title: String
    @Binding var selection: Value
    let options: [(Value, String)]
    var width: CGFloat

    init(_ title: String, selection: Binding<Value>, options: [(Value, String)], width: CGFloat = 180) {
        self.title = title
        _selection = selection
        self.options = options
        self.width = width
    }

    private var selectedTitle: String {
        options.first(where: { $0.0 == selection })?.1 ?? title
    }

    var body: some View {
        Menu {
            ForEach(options.indices, id: \.self) { index in
                Button {
                    selection = options[index].0
                } label: {
                    if options[index].0 == selection {
                        Label(options[index].1, systemImage: "checkmark")
                    } else {
                        Text(options[index].1)
                    }
                }
            }
        } label: {
            HStack(spacing: 12) {
                Text(selectedTitle.replacingOccurrences(of: " (tap and release)", with: ""))
                    .lineLimit(1)
                Spacer(minLength: 0)
                Image(systemName: "chevron.down")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundStyle(SageTheme.muted)
                    .accessibilityHidden(true)
            }
            .font(.system(size: 12))
            .foregroundStyle(.primary)
            .padding(.horizontal, 11)
            .frame(width: width, height: 30)
            .background(SageTheme.inputFill, in: RoundedRectangle(cornerRadius: 6))
            .overlay(RoundedRectangle(cornerRadius: 6).stroke(SageTheme.stroke))
            .contentShape(Rectangle())
        }
        .menuStyle(.button)
        .buttonStyle(.plain)
        .menuIndicator(.hidden)
        .fixedSize()
        .accessibilityLabel(title)
        .accessibilityValue(selectedTitle)
    }
}
