import SwiftUI

enum VoiceOverlayPhase {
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

    var body: some View {
        HStack(spacing: 14) {
            Image(systemName: phase.systemImage)
                .font(.system(size: 19, weight: .medium))
                .foregroundStyle(phase == .error ? SageTheme.danger : SageTheme.glassAccent)
                .frame(width: 34, height: 38)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 6) {
                    Text(phase.label.replacingOccurrences(of: "…", with: ""))
                        .font(.system(size: 13, weight: .medium))
                        .tracking(0.7)
                    Spacer(minLength: 12)
                    SageDotTexture()
                }
                .foregroundStyle(SageTheme.glassAccent)
                Text(text)
                    .font(.system(size: 14, weight: .medium))
                    .foregroundStyle(.white.opacity(0.88))
                    .lineLimit(2)
            }
        }
        .padding(.horizontal, 22)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(SageGlassSurface())
        .padding(6)
        .preferredColorScheme(.dark)
    }
}
