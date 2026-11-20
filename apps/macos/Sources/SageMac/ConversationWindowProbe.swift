import AppKit
import SwiftUI

/// Tracks the actual main conversation window, including sharing-only startup
/// followed by a model-requested opening of the main window.
struct ConversationWindowProbe: NSViewRepresentable {
    let changed: @MainActor (NSWindow?) -> Void

    func makeNSView(context: Context) -> Probe {
        let probe = Probe()
        probe.changed = changed
        return probe
    }
    func updateNSView(_ nsView: Probe, context: Context) { nsView.changed = changed }

    final class Probe: NSView {
        var changed: (@MainActor (NSWindow?) -> Void)?
        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            changed?(window)
        }
    }
}
