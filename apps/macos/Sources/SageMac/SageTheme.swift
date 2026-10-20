import AppKit
import SwiftUI

/// Shared layout, typography and shape values for the native chat interface.
/// Keep geometry here so the sidebar, conversation and Settings stay aligned.
enum SageLayout {
    static let sidebarWidth: CGFloat = 252
    static let collapsedSidebarWidth: CGFloat = 48
    static let conversationMaxWidth: CGFloat = 856
    static let composerMaxWidth: CGFloat = 856
    static let settingsMaxWidth: CGFloat = 760
    static let chatRowHeight: CGFloat = 36
    static let smallRadius: CGFloat = 8
    static let controlRadius: CGFloat = 10
    static let panelRadius: CGFloat = 14
    static let composerRadius: CGFloat = 18
    static let compactSpacing: CGFloat = 8
    static let regularSpacing: CGFloat = 12
    static let sectionSpacing: CGFloat = 20
}

enum SageTypography {
    static let conversation = Font.system(size: 14)
    static let sidebar = Font.system(size: 12.5, weight: .medium)
    static let secondary = Font.system(size: 12)
    static let toolbarTitle = Font.system(size: 15, weight: .medium)
    static let welcome = Font.system(size: 24, weight: .medium)
}

struct SageStatusMark: View {
    let title: String
    let symbol: String
    let tint: Color

    var body: some View {
        Label(title, systemImage: symbol)
            .font(SageTypography.secondary.weight(.medium))
            .foregroundStyle(tint)
            .fixedSize(horizontal: false, vertical: true)
    }
}

struct SageConversationMessage: View {
    let content: String
    let role: String

    private var isUser: Bool { role == "user" }

    var body: some View {
        let displayContent = isUser ? content : SageErrorPresentation.conversationCopy(for: content)
        Group {
            if isUser {
                HStack(alignment: .bottom) {
                    Spacer(minLength: 48)
                    Text(displayContent)
                        .font(SageTypography.conversation)
                        .lineSpacing(5)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.horizontal, 15)
                        .padding(.vertical, 11)
                        .background(SageTheme.userBubble, in: RoundedRectangle(cornerRadius: SageLayout.panelRadius, style: .continuous))
                }
            } else {
                HStack(alignment: .top, spacing: SageLayout.regularSpacing) {
                    SageLogo(size: 20)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 7) {
                        Text(displayContent)
                            .font(SageTypography.conversation)
                            .lineSpacing(5)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                            .frame(maxWidth: .infinity, alignment: .leading)
                        if SageErrorPresentation.isDiagnostic(content) {
                            DisclosureGroup("Technical details") {
                                Text(content)
                                    .font(.system(size: 11.5, design: .monospaced))
                                    .foregroundStyle(.secondary)
                                    .textSelection(.enabled)
                                    .fixedSize(horizontal: false, vertical: true)
                                    .padding(.top, 5)
                            }
                            .font(.system(size: 11.5, weight: .medium))
                            .tint(.secondary)
                        }
                    }
                }
            }
        }
        .frame(maxWidth: .infinity)
        .padding(.bottom, SageLayout.regularSpacing)
    }
}

/// Static tonal depth for the main window; no animated background or blur work.
struct SageWorkspaceBackground: View {
    var body: some View {
        LinearGradient(
            colors: [SageTheme.canvas, SageTheme.canvas, SageTheme.sidebar.opacity(0.60)],
            startPoint: .topLeading, endPoint: .bottomTrailing
        )
        .background(SageTheme.canvas)
        .allowsHitTesting(false)
        .accessibilityHidden(true)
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
