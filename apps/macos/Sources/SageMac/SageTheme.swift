import AppKit
import SwiftUI

/// Shared layout, typography and shape values for the native chat interface.
/// Keep geometry here so the sidebar, conversation and Settings stay aligned.
enum SageLayout {
    static let interfaceScale: CGFloat = 1.05

    static func sidebarWidth(for windowWidth: CGFloat) -> CGFloat {
        min(320, max(210, windowWidth * 0.18))
    }
    static let collapsedSidebarWidth: CGFloat = 48
    static let sidebarInset: CGFloat = 14
    static let sidebarControlHeight: CGFloat = 34
    static let sidebarControlRadius: CGFloat = 11
    static let conversationMaxWidth: CGFloat = 1_600
    static let composerMaxWidth: CGFloat = 1_600
    static let settingsMaxWidth: CGFloat = 760
    static let chatRowHeight: CGFloat = 28
    static let smallRadius: CGFloat = 6
    static let controlRadius: CGFloat = 8
    static let panelRadius: CGFloat = 12
    static let composerRadius: CGFloat = 18
    static let composerButtonSize: CGFloat = 34
    static let toolbarButtonSize: CGFloat = 30
    static let compactSpacing: CGFloat = 6
    static let regularSpacing: CGFloat = 10
    static let sectionSpacing: CGFloat = 16
}

enum SageTypography {
    static let conversation = Font.system(size: 13.5)
    static let sidebar = Font.system(size: 12.5)
    static let secondary = Font.system(size: 11)
    static let toolbarTitle = Font.system(size: 13, weight: .medium)
    static let welcome = Font.system(size: 20, weight: .medium)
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
    var responseID = ""
    var retry: (() -> Void)?
    var retryEnabled = false

    private var isUser: Bool { role == "user" }

    var body: some View {
        let displayContent = content
        Group {
            if isUser {
                HStack(alignment: .bottom) {
                    Spacer(minLength: 42)
                    Text(displayContent)
                        .font(SageTypography.conversation)
                        .lineSpacing(4)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.horizontal, 15)
                        .padding(.vertical, 9)
                        .background(SageTheme.userBubble, in: RoundedRectangle(cornerRadius: 16, style: .continuous))
                }
            } else {
                HStack(alignment: .top, spacing: 24) {
                    SageMark(size: 16)
                        .padding(.top, 2)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 10) {
                        Text(displayContent)
                            .font(SageTypography.conversation)
                            .lineSpacing(4)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                            .frame(maxWidth: .infinity, alignment: .leading)
                        if !responseID.isEmpty {
                            SageResponseActions(
                                content: displayContent, responseID: responseID,
                                retry: retry, retryEnabled: retryEnabled
                            )
                        }
                    }
                }
                .padding(.leading, 12)
            }
        }
        .frame(maxWidth: .infinity)
        .padding(.bottom, isUser ? 32 : 20)
    }
}

/// Static tonal depth for the main window; no animated background or blur work.
struct SageWorkspaceBackground: View {
    var body: some View {
        LinearGradient(
            colors: [SageTheme.canvas, SageTheme.canvas, SageTheme.sidebar.opacity(0.35)],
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
