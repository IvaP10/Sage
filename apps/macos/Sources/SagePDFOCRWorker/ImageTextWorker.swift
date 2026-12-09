import CoreGraphics
import CryptoKit
import Foundation
import Vision

/// Accepts only the approved image bytes. The helper has no source path,
/// application identity, destination, network route or editing capability.
enum ImageTextWorker {
    static let requestMagic = Data("SAGEIOQ1".utf8)
    private static let responseMagic = Data("SAGEIOR1".utf8)
    private static let maximumSourceBytes = 16 * 1024 * 1024
    private static let maximumTextBytes = 64 * 1024
    private static let maximumLines = 512
    private static let maximumResponseBytes = 384 * 1024

    private enum Failure: UInt8, Error {
        case noText = 1, unusable = 2, invalid = 3
    }

    private struct Result: Encodable {
        let source_sha256: String
        let text: String
        let line_count: Int
    }

    static func run(input: FileHandle) throws {
        let nonce = try SagePDFOCRWorker.readExactly(32, from: input)
        let response: (UInt8, Data)
        do {
            let size = Int(try SagePDFOCRWorker.readUInt32(from: input))
            let expectedDigest = try SagePDFOCRWorker.readExactly(32, from: input)
            let format = try SagePDFOCRWorker.readExactly(1, from: input)[0]
            guard (1...maximumSourceBytes).contains(size),
                  let imageType = [1: "public.png", 2: "public.jpeg", 3: "public.heic", 4: "public.tiff"][format] else {
                throw Failure.invalid
            }
            let source = try SagePDFOCRWorker.readExactly(size, from: input)
            let digest = SHA256.hash(data: source)
            guard Data(digest) == expectedDigest,
                  try input.read(upToCount: 1)?.isEmpty != false else { throw Failure.invalid }
            let image = try ImagePDFWorker.decodeImage(source, requiredFormat: imageType)
            let lines = try recognize(image)
            let result = Result(source_sha256: digest.map { String(format: "%02x", $0) }.joined(),
                                text: lines.joined(separator: "\n"), line_count: lines.count)
            let encoded = try JSONEncoder().encode(result)
            guard encoded.count <= maximumResponseBytes else { throw Failure.unusable }
            response = (0, encoded)
        } catch let error as Failure {
            response = (error.rawValue, Data())
        } catch {
            response = (Failure.invalid.rawValue, Data())
        }
        try SagePDFOCRWorker.writeResponse(nonce: nonce, status: response.0, payload: response.1,
                                          magic: responseMagic, limit: maximumResponseBytes)
    }

    private static func recognize(_ image: CGImage) throws -> [String] {
        let request = VNRecognizeTextRequest()
        request.recognitionLevel = .fast
        request.usesLanguageCorrection = false
        request.automaticallyDetectsLanguage = true
        try VNImageRequestHandler(cgImage: image).perform([request])
        let observations = request.results ?? []
        guard observations.count <= maximumLines,
              observations.allSatisfy({ validBounds($0.boundingBox) }) else { throw Failure.unusable }
        let ordered = observations.sorted { lhs, rhs in
            let a = lhs.boundingBox
            let b = rhs.boundingBox
            // Stable horizontal order for fragments on the same image row.
            let firstRow = (a.midY * Double(image.height) / 6).rounded(.down)
            let secondRow = (b.midY * Double(image.height) / 6).rounded(.down)
            return firstRow == secondRow ? a.minX < b.minX : firstRow > secondRow
        }
        var lines: [String] = []
        var bytes = 0
        for observation in ordered {
            guard let candidate = observation.topCandidates(1).first else { throw Failure.unusable }
            let line = candidate.string.trimmingCharacters(in: .whitespacesAndNewlines)
            if line.isEmpty { continue }
            guard candidate.confidence >= 0.40,
                  !line.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
                throw Failure.unusable
            }
            bytes += line.utf8.count + (lines.isEmpty ? 0 : 1)
            guard bytes <= maximumTextBytes else { throw Failure.unusable }
            lines.append(line)
        }
        guard !lines.isEmpty else { throw Failure.noText }
        return lines
    }

    private static func validBounds(_ bounds: CGRect) -> Bool {
        [bounds.minX, bounds.minY, bounds.maxX, bounds.maxY].allSatisfy(\.isFinite)
            && bounds.width > 0 && bounds.height > 0
    }
}
