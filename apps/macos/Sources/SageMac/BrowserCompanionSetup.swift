import AppKit
import SwiftUI

struct BrowserCompanionSetup: View {
    @State private var extensionID = ""
    @State private var status = ""
    @State private var busy = false

    private var validID: Bool {
        extensionID.utf8.count == 32 && extensionID.utf8.allSatisfy { (97...112).contains($0) }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("In Chrome’s Extensions page, turn on Developer mode and choose Load unpacked. Select the bundled companion folder, then paste its extension ID below.")
                .font(.system(size: 12)).foregroundStyle(SageTheme.muted)
            Button("Show companion folder…") {
                let folder = Bundle.main.bundleURL.appendingPathComponent("Contents/Resources/BrowserCompanion")
                NSWorkspace.shared.activateFileViewerSelecting([folder])
            }.buttonStyle(SageBorderedButtonStyle())
            TextField("Sage Browser Companion extension ID", text: $extensionID)
                .textFieldStyle(.roundedBorder).font(.system(size: 12, design: .monospaced))
                .accessibilityLabel("Sage Browser Companion extension ID")
            Button(busy ? "Registering…" : "Register with this Sage profile") {
                register()
            }.buttonStyle(SageBorderedButtonStyle()).disabled(!validID || busy)
            Text("Registration lets this extension connect to this copy of Sage. Click the companion on the page you want to pair. Page reads and actions keep their own approvals.")
                .font(.system(size: 11.5)).foregroundStyle(SageTheme.muted)
            if !status.isEmpty {
                Text(status).font(.system(size: 12)).foregroundStyle(SageTheme.muted)
                    .fixedSize(horizontal: false, vertical: true).accessibilityLabel(status)
            }
        }
    }

    private func register() {
        let selectedID = extensionID
        let application = Bundle.main.bundleURL
        busy = true
        status = "Registering the selected extension…"
        Task {
            do {
                let message = try await Task.detached(priority: .userInitiated) {
                    let paths = try SageRuntimePaths.current()
                    let worker = application.appendingPathComponent("Contents/Helpers/sage-browser-worker")
                    guard FileManager.default.isExecutableFile(atPath: worker.path) else {
                        throw SageClientError.connectionFailed("The packaged browser companion is missing. Build or reinstall Sage.")
                    }
                    let process = Process()
                    process.executableURL = worker
                    process.arguments = ["--register", "--data-dir", paths.dataDirectory.path,
                                         "--extension-id", selectedID, "--browser", "chrome"]
                    let output = Pipe()
                    process.standardOutput = output
                    process.standardError = output
                    process.standardInput = FileHandle.nullDevice
                    try process.run()
                    try output.fileHandleForWriting.close()
                    let deadline = Date().addingTimeInterval(5)
                    while process.isRunning && Date() < deadline {
                        try await Task.sleep(for: .milliseconds(10))
                    }
                    guard !process.isRunning else {
                        process.terminate()
                        throw SageClientError.connectionFailed("Browser registration took too long and may still have finished. Check the browser connection before trying again.")
                    }
                    let bytes = try output.fileHandleForReading.read(upToCount: 8192) ?? Data()
                    let message = String(decoding: bytes, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
                    guard process.terminationStatus == 0 else {
                        throw SageClientError.connectionFailed(message.isEmpty ? "Browser registration failed." : message)
                    }
                    return message
                }.value
                status = message
            } catch { status = error.localizedDescription }
            busy = false
        }
    }
}
