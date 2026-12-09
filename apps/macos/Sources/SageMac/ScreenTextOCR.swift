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
    private enum CaptureError: Error {
        case ambiguousWindow, invalidFrame
    }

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
            let image = try await windowImage(processID: processID, title: windowTitle)
            try Task.checkCancellation()
            let capture = try Self.recognize(image, languageCorrection: true, maximumLineCharacters: 96)
            try Task.checkCancellation()
            return capture
        } catch is CancellationError {
            throw CancellationError()
        } catch CaptureError.ambiguousWindow {
            return .unavailable("The active window could not be matched uniquely for local OCR.")
        } catch CaptureError.invalidFrame {
            return .unavailable("The active window has no capturable area.")
        } catch {
            return .unavailable(
                "Screen capture is unavailable. Check Screen Recording permission and try again."
            )
        }
    }

    func formulaFrame(processID: pid_t, windowTitle: String) async throws -> ScreenFormula.Evidence? {
        try Task.checkCancellation()
        guard CGPreflightScreenCaptureAccess() else { return nil }
        let image: CGImage
        do {
            image = try await windowImage(processID: processID, title: windowTitle)
        } catch is CancellationError {
            throw CancellationError()
        } catch {
            throw ScreenFormula.Refusal.uncertain
        }
        try Task.checkCancellation()
        let formula = try Self.formula(in: image)
        try Task.checkCancellation()
        return formula
    }

    static func formula(in image: CGImage) throws -> ScreenFormula.Evidence? {
        let capture = try recognize(image, languageCorrection: false, maximumLineCharacters: 256)
        return try ScreenFormula.fromRecognition(capture)
    }

    func diagramFrame(processID: pid_t, windowTitle: String) async throws -> ScreenDiagram.Snapshot {
        try Task.checkCancellation()
        guard CGPreflightScreenCaptureAccess() else { throw ScreenDiagram.Refusal.accessUnavailable }
        do {
            let image = try await windowImage(processID: processID, title: windowTitle)
            try Task.checkCancellation()
            return try Self.diagram(in: image)
        } catch is CancellationError {
            throw CancellationError()
        } catch let refusal as ScreenDiagram.Refusal {
            throw refusal
        } catch {
            throw ScreenDiagram.Refusal.uncertain
        }
    }

    static func diagram(in image: CGImage) throws -> ScreenDiagram.Snapshot {
        let capture = try recognize(image, languageCorrection: false, maximumLineCharacters: 144)
        try Task.checkCancellation()
        return try ScreenDiagram.read(image, recognition: capture)
    }

    private func windowImage(processID: pid_t, title: String) async throws -> CGImage {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        try Task.checkCancellation()
        let matches = content.windows.filter {
            $0.isOnScreen && $0.owningApplication?.processID == processID && (title.isEmpty || $0.title == title)
        }
        guard matches.count == 1, let window = matches.first else { throw CaptureError.ambiguousWindow }
        let frame = window.frame
        guard frame.width.isFinite, frame.height.isFinite,
              frame.width > 0, frame.height > 0 else { throw CaptureError.invalidFrame }
        let scale = min(1, 1_920 / frame.width, 1_200 / frame.height)
        let configuration = SCStreamConfiguration()
        configuration.width = max(1, Int((frame.width * scale).rounded(.down)))
        configuration.height = max(1, Int((frame.height * scale).rounded(.down)))
        configuration.showsCursor = false
        configuration.ignoreShadowsSingleWindow = true
        return try await SCScreenshotManager.captureImage(
            contentFilter: SCContentFilter(desktopIndependentWindow: window), configuration: configuration
        )
    }

    private static func recognize(_ image: CGImage, languageCorrection: Bool,
                                  maximumLineCharacters: Int) throws -> ScreenTextCapture {
        let request = VNRecognizeTextRequest()
        request.recognitionLevel = .accurate
        request.usesLanguageCorrection = languageCorrection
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
        let maximumRegions = 24
        let maximumTextBytes = 2_500
        var truncated = observations.count > maximumRegions

        for observation in observations.prefix(maximumRegions) {
            guard let candidate = observation.topCandidates(1).first else { continue }
            if candidate.string.count > maximumLineCharacters { truncated = true }
            let text = String(candidate.string.prefix(maximumLineCharacters))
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
