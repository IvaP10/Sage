import SwiftUI

struct DeviceDefaultsView: View {
    @Bindable var model: AppModel
    @State private var selectedID = "new"
    @State private var deviceKind = "iphone"
    @State private var name = ""
    @State private var route = "airdrop"
    @State private var recipientHint = ""
    @State private var peerID = ""
    @State private var defaultForSharing = false
    @State private var reviewedRevision: UInt64?
    @State private var reloading = false

    private var reviewIsCurrent: Bool { reviewedRevision != nil && reviewedRevision == model.deviceDirectory?.revision }

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            Label("Your devices", systemImage: "laptopcomputer.and.iphone")
                .font(.title2.weight(.semibold))
            if let directory = model.deviceDirectory {
                Picker("Saved device", selection: $selectedID) {
                    Text("Add a device").tag("new")
                    ForEach(directory.devices) { device in
                        Text("\(device.name)\(device.defaultForSharing ? " · default \(device.deviceKind)" : "")")
                            .tag(device.id ?? "")
                    }
                }
                .onChange(of: selectedID) { _, id in select(id) }
                Form {
                    Picker("Device type", selection: $deviceKind) {
                        Text("iPhone").tag("iphone")
                        Text("iPad").tag("ipad")
                        Text("Mac").tag("mac")
                    }
                    TextField("Device name", text: $name)
                    Picker("Sharing route", selection: $route) {
                        Text("AirDrop").tag("airdrop")
                        Text("Paired Sage companion").tag("companion")
                    }
                    if route == "airdrop" {
                        TextField("AirDrop display name", text: $recipientHint)
                            .help("The recipient name shown in AirDrop. Saving it does not pair the device.")
                    } else {
                        TextField("Paired device fingerprint", text: $peerID)
                            .help("Pair the devices and compare their codes first.")
                    }
                    Toggle("Default for sharing to my \(deviceKind)", isOn: $defaultForSharing)
                }
                .disabled(model.deviceDirectoryBusy)
            } else {
                Text(model.deviceDirectoryBusy ? "Loading devices…" : "No devices loaded")
                    .foregroundStyle(.secondary)
            }
            if !model.deviceDirectoryStatus.isEmpty {
                Text(model.deviceDirectoryStatus)
                    .font(.callout).foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
            if reviewedRevision != nil && model.deviceDirectory != nil && !reviewIsCurrent {
                Text("Device preferences changed. Reload to review the current values before saving.")
                    .font(.callout).foregroundStyle(.secondary)
            }
            Spacer(minLength: 0)
            Divider()
            HStack {
                Button("Reload", action: reload)
                    .disabled(model.deviceDirectoryBusy || !model.deviceDirectoryAvailable)
                Spacer()
                Button("Save device") {
                    guard let reviewedRevision else { return }
                    model.saveDeviceProfile(SageDeviceProfile(
                        id: selectedID == "new" ? nil : selectedID,
                        deviceKind: deviceKind, name: name,
                        route: SageDeviceRoute(kind: route,
                            recipientHint: route == "airdrop" ? recipientHint : nil,
                            peerID: route == "companion" ? peerID : nil),
                        defaultForSharing: defaultForSharing
                    ), expectedRevision: reviewedRevision)
                }
                .buttonStyle(SagePrimaryButtonStyle())
                .disabled(model.deviceDirectory == nil || model.deviceDirectoryBusy
                          || !reviewIsCurrent
                          || name.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                          || (route == "airdrop" ? recipientHint : peerID).isEmpty)
            }
        }
        .padding(24)
        .frame(minWidth: 520, idealWidth: 640, minHeight: 420, idealHeight: 500)
        .preferredColorScheme(.dark)
        .task { await model.start(); reload() }
        .onChange(of: model.deviceDirectoryAvailable) { _, available in
            if available && model.deviceDirectory == nil { reload() }
        }
        .onChange(of: model.lastSavedDeviceRevision) { _, _ in
            if let id = model.lastSavedDeviceID { selectedID = id; select(id) }
        }
        .onChange(of: model.deviceDirectoryBusy) { _, busy in
            if !busy && (reloading || reviewedRevision == nil) {
                reloading = false
                if model.deviceDirectory != nil { select(selectedID) }
            }
        }
    }

    private func reload() {
        guard model.deviceDirectoryAvailable, !model.deviceDirectoryBusy else { return }
        reloading = true
        model.loadDeviceDirectory()
    }

    private func select(_ id: String) {
        reviewedRevision = model.deviceDirectory?.revision
        guard let device = model.deviceDirectory?.devices.first(where: { $0.id == id }) else {
            if id != "new" { selectedID = "new" }
            name = ""; recipientHint = ""; peerID = ""; defaultForSharing = false
            return
        }
        deviceKind = device.deviceKind
        name = device.name
        route = device.route.kind
        recipientHint = device.route.recipientHint ?? ""
        peerID = device.route.peerID ?? ""
        defaultForSharing = device.defaultForSharing
    }
}
