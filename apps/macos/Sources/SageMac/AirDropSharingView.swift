import AppKit
import SwiftUI

struct AirDropSharingView: View {
    @Bindable var controller: AirDropTransferController
    var preferredRecipientName: String? = nil
    @State private var link = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            Label("Send to iPhone", systemImage: "square.and.arrow.up")
                .font(.title2.weight(.semibold))
                .accessibilityAddTraits(.isHeader)
            if let preferredRecipientName {
                Text("Choose ‘\(preferredRecipientName)’ in the AirDrop picker.")
                    .font(.callout).foregroundStyle(.secondary)
            }

            HStack {
                Button("Choose file…", action: chooseFile)
                    .disabled(controller.isBusy)
                Text("Up to 256 MiB")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            HStack {
                TextField("https://example.com", text: $link)
                    .textFieldStyle(.plain).modifier(SageInputSurface())
                    .accessibilityLabel("Link to share")
                    .disabled(controller.isBusy)
                    .onSubmit { controller.prepareLink(link) }
                Button("Prepare link") { controller.prepareLink(link) }
                    .disabled(controller.isBusy || link.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }

            if let item = controller.preparedItem {
                VStack(alignment: .leading, spacing: 8) {
                    Text(item.title)
                        .font(.system(.body, design: .monospaced))
                        .textSelection(.enabled)
                        .lineLimit(4)
                    if let bytes = item.byteCount {
                        Text(ByteCountFormatter.string(fromByteCount: bytes, countStyle: .file))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                    if let digest = item.fingerprint {
                        DisclosureGroup("File details") {
                            Text("SHA-256: \(digest)")
                                .font(.system(.caption2, design: .monospaced))
                                .foregroundStyle(.secondary)
                                .textSelection(.enabled)
                        }
                    }
                }
                .padding(14)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.quaternary, in: RoundedRectangle(cornerRadius: 10))
                .accessibilityElement(children: .contain)
                .accessibilityLabel("Item ready for sharing")
            }

            HStack(alignment: .top, spacing: 10) {
                if controller.isBusy { ProgressView().controlSize(.small) }
                Text(controller.status)
                    .font(.callout)
                    .foregroundStyle(controller.phase == .failed || controller.phase == .uncertain ? Color.orange : Color.secondary)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if controller.phase == .sharing && controller.stopRequested {
                Button("The AirDrop window is closed", action: controller.confirmAirDropWindowClosed)
                    .help("Keep the result uncertain and release the sharing controls. Check your iPhone before sending the same item again.")
            }
            if controller.unsettledTransfers > 0 {
                Text("\(controller.unsettledTransfers) shares are unconfirmed. Check the receiving device.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if controller.unsettledTransfers >= 2 {
                    Text("Close any AirDrop windows and restart Sage before another share.")
                        .font(.caption)
                        .foregroundStyle(.orange)
                }
            }
            if !controller.previousTransferStatus.isEmpty {
                Text(controller.previousTransferStatus).font(.caption).foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
            Divider()
            HStack {
                if controller.isBusy {
                    Button("Stop sharing", action: controller.requestStop)
                } else {
                    Button("Clear", action: controller.reset)
                        .disabled(controller.preparedItem == nil)
                }
                Spacer()
                Button("Send with AirDrop", action: controller.send)
                    .buttonStyle(SagePrimaryButtonStyle())
                    .disabled(!controller.canSend)
            }
        }
        .padding(24)
        .frame(minWidth: 520, idealWidth: 620, minHeight: 390, idealHeight: 440)
        .preferredColorScheme(.dark)
    }

    private func chooseFile() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        panel.resolvesAliases = false
        panel.prompt = "Prepare file"
        panel.message = "Choose the exact file to prepare for AirDrop. Nothing is sent until you choose a recipient."
        guard panel.runModal() == .OK, let url = panel.url else { return }
        controller.prepareFile(url)
    }
}
