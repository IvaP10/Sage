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
        guard model.connectionState == .connected else { return "Sage disconnected" }
        guard model.browserConnectionCheckedAt != nil else { return "Checking…" }
        return model.browserCompanionConnected ? "Connected" : "Not connected"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Label(connectionLabel, systemImage: model.browserCompanionConnected && model.connectionState == .connected ? "checkmark.circle" : "circle.dashed")
                    .font(.system(size: 12, weight: .medium))
                Spacer()
                Button(action: model.refreshState) {
                    Image(systemName: "arrow.clockwise").frame(width: 24, height: 24)
                }
                .buttonStyle(SageSidebarButtonStyle())
                .help("Refresh browser connection")
                .accessibilityLabel("Refresh browser connection")
                .disabled(model.connectionState != .connected)
            }
            DisclosureGroup("Extension setup") {
                VStack(alignment: .leading, spacing: 12) {
                    Text("In Chrome Extensions, enable Developer mode and load this folder.")
                        .font(.system(size: 12)).foregroundStyle(SageTheme.muted)
                    Button("Show extension folder") {
                        let folder = Bundle.main.bundleURL.appendingPathComponent("Contents/Resources/BrowserCompanion")
                        NSWorkspace.shared.activateFileViewerSelecting([folder])
                    }.buttonStyle(SageBorderedButtonStyle())
                    HStack(spacing: 10) {
                        TextField("Extension ID", text: $extensionID)
                            .textFieldStyle(.plain).modifier(SageInputSurface()).font(.system(size: 12, design: .monospaced))
                            .accessibilityLabel("Sage Browser Companion extension ID")
                        Button(busy ? "Connecting…" : "Connect") {
                            register()
                        }.buttonStyle(SageBorderedButtonStyle()).disabled(!validID || busy)
                    }
                }
                .padding(.top, 10)
            }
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
        status = ""
        Task {
            do {
                try await Task.detached(priority: .userInitiated) {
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
                }.value
                status = "Registered. Reload the extension in Chrome."
                model.refreshState()
            } catch { status = error.localizedDescription }
            busy = false
        }
    }
}
