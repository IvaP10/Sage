import CoreGraphics
import Foundation
import ScreenCaptureKit
import Vision

struct ScreenTextRegion: Sendable {
    var text: String
    var confidence: Double
    var x: Double
    var y: Double
    var width: Double
    var height: Double
}

struct ScreenTextCapture: Sendable {
    var available: Bool
    var text: String
    var regions: [ScreenTextRegion]
    var truncated: Bool
    var reason: String?

    static func unavailable(_ reason: String) -> Self {
        Self(available: false, text: "", regions: [], truncated: false, reason: reason)
    }
}

/// Captures one unambiguous window on an explicit screen-reference request.
/// The image stays in memory for local Vision OCR and is never written to disk.
actor ScreenTextOCR {
    private let maximumWidth = 1_920.0
    private let maximumHeight = 1_200.0
    private let maximumRegions = 24
    private let maximumTextBytes = 2_500

    func inspect(
        processID: pid_t,
        windowTitle: String,
        focusedElementSecure: Bool
    ) async throws -> ScreenTextCapture {
        do {
            try Task.checkCancellation()
            guard !focusedElementSecure else {
                return .unavailable("Local OCR was skipped because the focused field is marked secure.")
            }
            let content = try await SCShareableContent.excludingDesktopWindows(
                false,
                onScreenWindowsOnly: true
            )
            let candidates = content.windows.filter {
                $0.isOnScreen && $0.owningApplication?.processID == processID
            }
            let window: SCWindow
            if !windowTitle.isEmpty {
                let matches = candidates.filter { $0.title == windowTitle }
                guard matches.count == 1, let match = matches.first else {
                    return .unavailable("The active window could not be matched uniquely for local OCR.")
                }
                window = match
            } else {
                guard candidates.count == 1, let onlyWindow = candidates.first else {
                    return .unavailable("Screen OCR needs one identifiable active-app window.")
                }
                window = onlyWindow
            }

            let frame = window.frame
            guard frame.width.isFinite, frame.height.isFinite,
                  frame.width > 0, frame.height > 0 else {
                return .unavailable("The active window has no capturable area.")
            }
            let scale = min(
                1,
                min(maximumWidth / frame.width, maximumHeight / frame.height)
            )
            let configuration = SCStreamConfiguration()
            configuration.width = max(1, Int((frame.width * scale).rounded(.down)))
            configuration.height = max(1, Int((frame.height * scale).rounded(.down)))
            configuration.showsCursor = false
            configuration.ignoreShadowsSingleWindow = true

            let filter = SCContentFilter(desktopIndependentWindow: window)
            let image = try await SCScreenshotManager.captureImage(
                contentFilter: filter,
                configuration: configuration
            )
            try Task.checkCancellation()
            let capture = try recognize(image)
            try Task.checkCancellation()
            return capture
        } catch is CancellationError {
            throw CancellationError()
        } catch {
            return .unavailable(
                "Screen capture is unavailable. Check Screen Recording permission and try again."
            )
        }
    }

    private func recognize(_ image: CGImage) throws -> ScreenTextCapture {
        let request = VNRecognizeTextRequest()
        request.recognitionLevel = .accurate
        request.usesLanguageCorrection = true
        try VNImageRequestHandler(cgImage: image).perform([request])

        let observations = (request.results ?? []).sorted { left, right in
            if abs(left.boundingBox.midY - right.boundingBox.midY) > 0.012 {
                return left.boundingBox.midY > right.boundingBox.midY
            }
            return left.boundingBox.minX < right.boundingBox.minX
        }
        var regions: [ScreenTextRegion] = []
        var lines: [String] = []
        var textBytes = 0
        var truncated = observations.count > maximumRegions

        for observation in observations.prefix(maximumRegions) {
            guard let candidate = observation.topCandidates(1).first else { continue }
            if candidate.string.count > 96 { truncated = true }
            let text = String(candidate.string.prefix(96))
                .trimmingCharacters(in: .whitespacesAndNewlines)
            guard !text.isEmpty else { continue }
            let addedBytes = text.utf8.count + (lines.isEmpty ? 0 : 1)
            guard textBytes + addedBytes <= maximumTextBytes else {
                truncated = true
                break
            }
            textBytes += addedBytes
            lines.append(text)
            let bounds = observation.boundingBox
            regions.append(
                ScreenTextRegion(
                    text: text,
                    confidence: Double(candidate.confidence),
                    x: Double(bounds.minX),
                    y: Double(bounds.minY),
                    width: Double(bounds.width),
                    height: Double(bounds.height)
                )
            )
        }
        return ScreenTextCapture(
            available: true,
            text: lines.joined(separator: "\n"),
            regions: regions,
            truncated: truncated,
            reason: nil
        )
    }
}
