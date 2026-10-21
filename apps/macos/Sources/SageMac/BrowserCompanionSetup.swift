import AppKit
import SwiftUI

struct BrowserCompanionSetup: View {
    @Bindable var model: AppModel
    @Environment(\.scenePhase) private var scenePhase
    @AppStorage("browser.companion.extension_id") private var extensionID = ""
    @State private var status = ""
    @State private var busy = false

    private var validID: Bool {
        extensionID.utf8.count == 32 && extensionID.utf8.allSatisfy { (97...112).contains($0) }
    }

    private var connectionLabel: String {
        guard model.connectionState == .connected else { return "Sage Core is unavailable" }
        guard model.browserConnectionCheckedAt != nil else { return "Checking companion connection…" }
        return model.browserCompanionConnected ? "Connected for new tabs" : "Not connected for new tabs"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Label(connectionLabel, systemImage: model.browserCompanionConnected && model.connectionState == .connected ? "checkmark.circle" : "circle.dashed")
                    .font(.system(size: 12, weight: .medium))
                Spacer()
                Button("Refresh connection", action: model.refreshState)
                    .buttonStyle(SageBorderedButtonStyle())
                    .disabled(model.connectionState != .connected)
            }
            if let checkedAt = model.browserConnectionCheckedAt, model.connectionState == .connected {
                Text("Connection checked \(checkedAt, style: .time). Refresh after changing the companion.")
                    .font(.system(size: 11)).foregroundStyle(SageTheme.muted)
            }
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
            Text("After registering, keep Sage open and reload the companion in Chrome to connect immediately. Page pairing is optional and is needed only to read or operate a particular page.")
                .font(.system(size: 12)).foregroundStyle(SageTheme.muted)
            Text("Chrome requires tab-address access so Sage can verify the new tab it opens. Chrome’s permission covers tab URLs and titles, but this companion reads only Sage-created tabs and pages you explicitly pair with its toolbar button. Page reads and actions keep their own approvals.")
                .font(.system(size: 11.5)).foregroundStyle(SageTheme.muted)
            if !status.isEmpty {
                Text(status).font(.system(size: 12)).foregroundStyle(SageTheme.muted)
                    .fixedSize(horizontal: false, vertical: true).accessibilityLabel(status)
            }
        }
        .onAppear { model.refreshState() }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active { model.refreshState() }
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
                model.refreshState()
            } catch { status = error.localizedDescription }
            busy = false
        }
    }
}
