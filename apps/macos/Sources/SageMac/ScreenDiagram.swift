import CoreGraphics
import CryptoKit
import Foundation

enum ScreenDiagram {
    static let feature = "screen_diagram_context_v1"
    static let operation = "read_current_diagram"

    enum Refusal: String, Error, Sendable {
        case disabled, protected, excluded, changed, uncertain
        case accessUnavailable = "access_unavailable"
        case noLabels = "no_labels"

        var json: [String: Any] { ["status": "unavailable", "reason": rawValue] }
    }

    struct Snapshot: Sendable {
        let width: Int
        let height: Int
        let pixels: Data
        let labels: [ScreenTextRegion]

        func json(processID: pid_t) -> [String: Any] {
            [
                "status": "found",
                "process_id": processID,
                "observed_at_unix_ms": Int64(Date().timeIntervalSince1970 * 1_000),
                "shape": ["width": width, "height": height],
                "image_rgb_base64": pixels.base64EncodedString(),
                "rgb_sha256": SHA256.hash(data: pixels).map { String(format: "%02x", $0) }.joined(),
                "labels": labels.map { label in
                    ["text": label.text, "x": label.x, "y": label.y,
                     "width": label.width, "height": label.height] as [String: Any]
                },
            ]
        }
    }

    static func read(_ image: CGImage, recognition: ScreenTextCapture) throws -> Snapshot {
        guard recognition.available, !recognition.truncated, image.width > 0, image.height > 0 else {
            throw Refusal.uncertain
        }
        let labels = recognition.regions.compactMap { region -> ScreenTextRegion? in
            guard region.confidence >= 0.62, region.text.utf8.count <= 144,
                  !region.text.contains("`"),
                  !region.text.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains)
            else { return nil }
            let left = max(0, region.x)
            let top = max(0, 1 - region.y - region.height)
            let right = min(1, region.x + region.width)
            let bottom = min(1, 1 - region.y)
            guard right > left, bottom > top,
                  [left, top, right, bottom].allSatisfy(\.isFinite) else { return nil }
            return ScreenTextRegion(text: region.text, confidence: region.confidence,
                x: left, y: top, width: right - left, height: bottom - top)
        }
        guard !labels.isEmpty else { throw Refusal.noLabels }
        let scale = min(1, 512.0 / Double(max(image.width, image.height)))
        let width = max(1, Int((Double(image.width) * scale).rounded()))
        let height = max(1, Int((Double(image.height) * scale).rounded()))
        var rgba = [UInt8](repeating: 0, count: width * height * 4)
        try rgba.withUnsafeMutableBytes { buffer in
            guard let address = buffer.baseAddress, let canvas = CGContext(
                data: address, width: width, height: height, bitsPerComponent: 8,
                bytesPerRow: width * 4, space: CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue
            ) else { throw Refusal.uncertain }
            let bounds = CGRect(x: 0, y: 0, width: width, height: height)
            canvas.setFillColor(red: 1, green: 1, blue: 1, alpha: 1)
            canvas.fill(bounds)
            canvas.interpolationQuality = .high
            canvas.draw(image, in: bounds)
        }
        var pixels = Data(count: width * height * 3)
        pixels.withUnsafeMutableBytes { (output: UnsafeMutableRawBufferPointer) in
            for i in 0..<(width * height) {
                output[i * 3] = rgba[i * 4]
                output[i * 3 + 1] = rgba[i * 4 + 1]
                output[i * 3 + 2] = rgba[i * 4 + 2]
            }
        }
        return Snapshot(width: width, height: height, pixels: pixels, labels: labels)
    }
}
