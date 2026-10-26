import SwiftUI

enum VoiceOverlayPhase: Equatable {
    case listening
    case processing
    case executing
    case success
    case error

    var label: String {
        switch self {
        case .listening: "Listening…"
        case .processing: "Understanding…"
        case .executing: "Working…"
        case .success: "Done"
        case .error: "Something went wrong"
        }
    }

    var systemImage: String {
        switch self {
        case .listening: "waveform"
        case .processing: "hourglass"
        case .executing: "arrow.trianglehead.2.clockwise.rotate.90"
        case .success: "checkmark"
        case .error: "exclamationmark"
        }
    }

    var hideDelay: Duration? {
        switch self {
        case .success: .milliseconds(1_500)
        case .error: .milliseconds(2_500)
        case .listening, .processing, .executing: nil
        }
    }
}

struct SageNotificationView: View {
    let phase: VoiceOverlayPhase
    let text: String
    var notchWidth: CGFloat = 0
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    private var active: Bool { phase == .listening || phase == .processing || phase == .executing }
    private var accent: Color { phase == .error ? SageTheme.danger : SageTheme.glassAccent }

    var body: some View {
        VStack(spacing: -2) {
            if notchWidth > 0 {
                Rectangle().fill(.black).frame(width: notchWidth, height: 10)
                    .accessibilityHidden(true)
            }
            HStack(spacing: 14) {
                Image(systemName: phase.systemImage)
                    .font(.system(size: 17, weight: .semibold))
                    .foregroundStyle(accent)
                    .frame(width: 38, height: 38)
                    .background(accent.opacity(0.08), in: Circle())
                    .contentTransition(.symbolEffect(.replace))
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 5) {
                    Text(phase.label.replacingOccurrences(of: "…", with: ""))
                        .font(.system(size: 11.5, weight: .semibold))
                        .tracking(0.3).foregroundStyle(accent)
                    Text(text)
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(.white.opacity(0.9))
                        .lineLimit(2).contentTransition(.opacity)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                if active {
                    Image(systemName: phase == .listening ? "waveform" : "ellipsis")
                        .font(.system(size: 18, weight: .medium)).foregroundStyle(accent.opacity(0.7))
                        .symbolEffect(.pulse, options: .repeating, isActive: !reduceMotion)
                        .accessibilityHidden(true)
                }
            }
            .padding(.horizontal, 19)
            .frame(maxWidth: .infinity).frame(height: 94)
            .background {
                ZStack {
                    if !reduceTransparency { Rectangle().fill(.ultraThinMaterial) }
                    Color.black.opacity(reduceTransparency ? 1 : 0.88)
                    LinearGradient(colors: [accent.opacity(0.055), .clear], startPoint: .bottom, endPoint: .top)
                }
                .clipShape(RoundedRectangle(cornerRadius: 24, style: .continuous))
                .overlay {
                    RoundedRectangle(cornerRadius: 24, style: .continuous)
                        .strokeBorder(.white.opacity(0.1), lineWidth: 0.75)
                }
                .shadow(color: .black.opacity(0.28), radius: 10, y: 5)
            }
            .overlay(alignment: .bottom) {
                Capsule().fill(accent.opacity(active ? 0.65 : 0.25))
                    .frame(width: active ? 84 : 30, height: 1.5).blur(radius: 2).padding(.bottom, 2)
                    .accessibilityHidden(true)
            }
        }
        .padding(.horizontal, 6).padding(.bottom, 12)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
        .animation(.easeOut(duration: 0.18), value: phase)
        .animation(.easeOut(duration: 0.18), value: text)
        .accessibilityElement(children: .combine)
        .preferredColorScheme(.dark)
    }
}
