import AppKit
import Foundation

// A synchronous AppKit entry point keeps the native event loop on the main
// thread. Only this disposable window exists in this process.
guard CommandLine.arguments.count >= 3 else { exit(EXIT_FAILURE) }
@Sendable func trace(_ phase: String) {
    let value = ["fixturePhase": phase, "fixtureMainThread": String(Thread.isMainThread),
                 "fixtureArgumentCount": String(CommandLine.arguments.count)]
    if let data = try? JSONSerialization.data(withJSONObject: value) {
        try? data.write(to: URL(fileURLWithPath: CommandLine.arguments[2] + ".fixture.json"), options: .atomic)
    }
}
trace("entry")
let app = NSApplication.shared
app.setActivationPolicy(.regular)
let window = NSWindow(contentRect: NSRect(x: 80, y: 80, width: 280, height: 120),
                      styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
window.title = CommandLine.arguments[1]
window.isReleasedWhenClosed = false
window.isRestorable = false
let label = NSTextField(labelWithString: "Disposable background window for Sage integration checks")
label.frame = NSRect(x: 12, y: 35, width: 250, height: 50)
window.contentView?.addSubview(label)
// Publish a complete, explicit accessibility fixture. The minimized attribute
// remains AppKit's real writable window state, rather than a simulated value.
window.setAccessibilityElement(true)
window.setAccessibilityRole(.window)
window.setAccessibilitySubrole(.standardWindow)
app.setAccessibilityWindows([window])
window.order(.below, relativeTo: 0)
trace("window_created")
let stopFile = CommandLine.arguments[2]
let expires = Date().addingTimeInterval(15)
var ready = false
let timer = Timer(timeInterval: 0.05, repeats: true) { _ in
    MainActor.assumeIsolated {
        if !ready {
            ready = true
            window.order(.below, relativeTo: 0)
            trace("event_loop_ready")
            let state = ["fixtureWindowVisible": String(window.isVisible),
                         "fixtureWindowMinimized": String(window.isMiniaturized),
                         "fixtureApplicationHidden": String(app.isHidden),
                         "fixtureWindowsCount": String(app.windows.count),
                         "fixtureAXWindowsExplicit": "true"]
            if let data = try? JSONSerialization.data(withJSONObject: state) {
                try? data.write(to: URL(fileURLWithPath: stopFile + ".window.json"))
            }
            try? Data().write(to: URL(fileURLWithPath: stopFile + ".ready"))
        }
        if FileManager.default.fileExists(atPath: stopFile) || Date() >= expires {
            window.close(); app.terminate(nil)
        }
    }
}
RunLoop.main.add(timer, forMode: .common)
trace("enter_event_loop")
app.run()
