import AppKit
import SwiftUI

struct SageResponseActions: View {
    let content: String
    let retry: (() -> Void)?
    let retryEnabled: Bool
    @AppStorage private var feedback: String
    @State private var copied = false

    init(content: String, responseID: String, retry: (() -> Void)?, retryEnabled: Bool) {
        self.content = content
        self.retry = retry
        self.retryEnabled = retryEnabled
        _feedback = AppStorage(wrappedValue: "", "sage.responseFeedback.\(responseID)")
    }

    var body: some View {
        HStack(spacing: 10) {
            feedbackButton("helpful", symbol: "hand.thumbsup", title: "Helpful")
            feedbackButton("unhelpful", symbol: "hand.thumbsdown", title: "Not helpful")
            Button {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(content, forType: .string)
                copied = true
            } label: {
                Image(systemName: copied ? "checkmark" : "square.on.square")
                    .foregroundStyle(copied ? Color.primary : SageTheme.muted)
                    .frame(width: 24, height: 24)
            }
            .help(copied ? "Copied" : "Copy response")
            .accessibilityLabel(copied ? "Response copied" : "Copy response")
            if let retry {
                Button(action: retry) {
                    Image(systemName: "arrow.clockwise")
                        .foregroundStyle(SageTheme.muted)
                        .frame(width: 24, height: 24)
                }
                .disabled(!retryEnabled)
                .help("Run this request again")
                .accessibilityLabel("Try request again")
            }
        }
        .font(.system(size: 13, weight: .regular))
        .foregroundStyle(SageTheme.muted)
        .buttonStyle(SageSidebarButtonStyle())
        .task(id: copied) {
            guard copied else { return }
            do { try await Task.sleep(for: .seconds(2)) } catch { return }
            copied = false
        }
    }

    private func feedbackButton(_ value: String, symbol: String, title: String) -> some View {
        Button { feedback = feedback == value ? "" : value } label: {
            Image(systemName: feedback == value ? "\(symbol).fill" : symbol)
                .foregroundStyle(feedback == value ? Color.primary : SageTheme.muted)
                .frame(width: 24, height: 24)
        }
        .help("\(title) — saved on this Mac")
        .accessibilityLabel(title)
        .accessibilityValue(feedback == value ? "Selected" : "Not selected")
    }
}
