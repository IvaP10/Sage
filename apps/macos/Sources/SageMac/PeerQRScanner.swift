@preconcurrency import AVFoundation
import SwiftUI

struct PeerQRScanner: NSViewRepresentable {
    let onCode: @MainActor (String) -> Void
    let onStatus: @MainActor (String) -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(onCode: onCode, onStatus: onStatus)
    }

    func makeNSView(context: Context) -> NSView {
        let view = NSView(frame: .zero)
        view.wantsLayer = true
        context.coordinator.prepare(in: view)
        return view
    }

    func updateNSView(_ view: NSView, context: Context) {
        context.coordinator.previewLayer?.frame = view.bounds
    }

    static func dismantleNSView(_ view: NSView, coordinator: Coordinator) {
        coordinator.stop()
    }

    @MainActor
    final class Coordinator: NSObject, AVCaptureMetadataOutputObjectsDelegate {
        private let session = AVCaptureSession()
        private let sessionQueue = DispatchQueue(label: "sage.peer-qr-camera")
        private let onCode: @MainActor (String) -> Void
        private let onStatus: @MainActor (String) -> Void
        private var didConfigure = false
        private var didDeliver = false
        fileprivate var previewLayer: AVCaptureVideoPreviewLayer?

        init(
            onCode: @escaping @MainActor (String) -> Void,
            onStatus: @escaping @MainActor (String) -> Void
        ) {
            self.onCode = onCode
            self.onStatus = onStatus
        }

        func prepare(in view: NSView) {
            switch AVCaptureDevice.authorizationStatus(for: .video) {
            case .authorized:
                configure(in: view)
            case .notDetermined:
                AVCaptureDevice.requestAccess(for: .video) { [weak self, weak view] granted in
                    Task { @MainActor in
                        guard let self, let view else { return }
                        if granted {
                            self.configure(in: view)
                        } else {
                            self.onStatus("Camera access was denied. Enable it in System Settings or paste the QR payload instead.")
                        }
                    }
                }
            case .denied, .restricted:
                onStatus("Camera access is unavailable. Enable it in System Settings or paste the QR payload instead.")
            @unknown default:
                onStatus("The camera permission state is unknown.")
            }
        }

        private func configure(in view: NSView) {
            guard !didConfigure else { return }
            guard let device = AVCaptureDevice.default(for: .video),
                  let input = try? AVCaptureDeviceInput(device: device) else {
                onStatus("No camera is available. Paste the QR payload instead.")
                return
            }
            let output = AVCaptureMetadataOutput()
            session.beginConfiguration()
            defer { session.commitConfiguration() }
            guard session.canAddInput(input), session.canAddOutput(output) else {
                onStatus("Sage could not configure the camera. Paste the QR payload instead.")
                return
            }
            session.addInput(input)
            session.addOutput(output)
            guard output.availableMetadataObjectTypes.contains(.qr) else {
                session.removeOutput(output)
                session.removeInput(input)
                onStatus("This camera does not expose QR scanning. Paste the QR payload instead.")
                return
            }
            output.setMetadataObjectsDelegate(self, queue: .main)
            output.metadataObjectTypes = [.qr]
            let layer = AVCaptureVideoPreviewLayer(session: session)
            layer.videoGravity = .resizeAspectFill
            view.layer?.addSublayer(layer)
            layer.frame = view.bounds
            previewLayer = layer
            didConfigure = true
            onStatus("Point the camera at the other Sage device’s temporary QR code.")
            sessionQueue.async { [session] in session.startRunning() }
        }

        func stop() {
            guard didConfigure else { return }
            sessionQueue.async { [session] in
                if session.isRunning { session.stopRunning() }
            }
            previewLayer?.removeFromSuperlayer()
            previewLayer = nil
            didConfigure = false
        }

        nonisolated func metadataOutput(
            _ output: AVCaptureMetadataOutput,
            didOutput metadataObjects: [AVMetadataObject],
            from connection: AVCaptureConnection
        ) {
            guard let code = metadataObjects
                .compactMap({ $0 as? AVMetadataMachineReadableCodeObject })
                .first(where: { $0.type == .qr })?.stringValue,
                !code.isEmpty,
                code.utf8.count <= 512 else { return }
            Task { @MainActor [weak self] in
                guard let self, !self.didDeliver else { return }
                self.didDeliver = true
                self.onCode(code)
            }
        }
    }
}
