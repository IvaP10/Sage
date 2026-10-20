import CoreGraphics
import CryptoKit
import Foundation
import PDFKit
import Vision

public struct OCRRegion: Codable, Equatable, Sendable {
    public let x: Double
    public let y: Double
    public let width: Double
    public let height: Double
}

public struct OCRSection: Codable, Equatable, Sendable {
    public let location: String
    public let text: String
    public let region: OCRRegion
}

public struct PDFOCRResult: Codable, Equatable, Sendable {
    public let version: UInt32
    public let sourceSHA256: String
    public let complete: Bool
    public let processedPages: [UInt32]
    public let sections: [OCRSection]

    enum CodingKeys: String, CodingKey {
        case version
        case sourceSHA256 = "source_sha256"
        case complete
        case processedPages = "processed_pages"
        case sections
    }
}

public enum PDFOCRError: Error {
    case invalidPDF
    case lockedPDF
    case invalidPageSelection
    case unsupportedPageGeometry
}

public enum PDFOCRRecognizer {
    private static let maximumSourceBytes = 16 * 1024 * 1024
    private static let maximumPages = 4_096
    private static let maximumSections = 2_048
    private static let maximumTextBytes = 256 * 1024
    private static let maximumResponseBytes = 1024 * 1024

    public static func recognize(source: Data, pages: [UInt32]) throws -> PDFOCRResult {
        guard !source.isEmpty, source.count <= maximumSourceBytes,
              source.starts(with: Data("%PDF-".utf8)),
              let document = PDFDocument(data: source) else {
            throw PDFOCRError.invalidPDF
        }
        guard !document.isLocked else { throw PDFOCRError.lockedPDF }
        guard document.pageCount > 0,
              document.pageCount <= maximumPages,
              !pages.isEmpty,
              pages.count <= maximumPages,
              pages.allSatisfy({ $0 > 0 && Int($0) <= document.pageCount }),
              Set(pages).count == pages.count else {
            throw PDFOCRError.invalidPageSelection
        }

        var sections: [OCRSection] = []
        var processedPages: [UInt32] = []
        var textBytes = 0
        var complete = true

        for pageNumber in pages {
            let pageProcessed = autoreleasepool {
                guard let page = document.page(at: Int(pageNumber - 1)),
                      let image = render(page) else {
                    return false
                }
                do {
                    var observations = try recognize(image, level: .fast)
                    if hasLowConfidenceText(observations) {
                        observations = try recognize(image, level: .accurate)
                    }
                    observations.sort { left, right in
                        let leftTop = 1 - left.boundingBox.maxY
                        let rightTop = 1 - right.boundingBox.maxY
                        if abs(leftTop - rightTop) > 0.008 { return leftTop < rightTop }
                        return left.boundingBox.minX < right.boundingBox.minX
                    }
                    for observation in observations {
                        guard let candidate = observation.topCandidates(1).first else { continue }
                        let text = String(
                            candidate.string.unicodeScalars.filter {
                                !CharacterSet.controlCharacters.contains($0)
                            }
                        ).trimmingCharacters(in: .whitespacesAndNewlines)
                        guard !text.isEmpty else { continue }
                        guard sections.count < maximumSections,
                              textBytes + text.utf8.count <= maximumTextBytes,
                              let region = normalizedRegion(observation.boundingBox) else {
                            complete = false
                            continue
                        }
                        textBytes += text.utf8.count
                        sections.append(OCRSection(
                            location: "page:\(pageNumber)",
                            text: text,
                            region: region
                        ))
                    }
                    processedPages.append(pageNumber)
                    return true
                } catch {
                    complete = false
                    return false
                }
            }
            if !pageProcessed { complete = false }
        }

        let result = PDFOCRResult(
            version: 1,
            sourceSHA256: sourceDigest(source),
            complete: complete && processedPages.count == pages.count,
            processedPages: processedPages,
            sections: sections
        )
        let encoded = try JSONEncoder().encode(result)
        guard encoded.count <= maximumResponseBytes else { throw PDFOCRError.invalidPageSelection }
        return result
    }

    private static func recognize(
        _ image: CGImage,
        level: VNRequestTextRecognitionLevel
    ) throws -> [VNRecognizedTextObservation] {
        let request = VNRecognizeTextRequest()
        request.recognitionLevel = level
        request.usesLanguageCorrection = level == .accurate
        request.automaticallyDetectsLanguage = true
        request.minimumTextHeight = 0.005
        try VNImageRequestHandler(cgImage: image, options: [:]).perform([request])
        return request.results ?? []
    }

    private static func hasLowConfidenceText(_ observations: [VNRecognizedTextObservation]) -> Bool {
        let confidences = observations.compactMap { $0.topCandidates(1).first?.confidence }
        guard !confidences.isEmpty else { return false }
        return confidences.reduce(0, +) / Float(confidences.count) < 0.45
    }

    private static func render(_ page: PDFPage) -> CGImage? {
        let bounds = page.bounds(for: .cropBox)
        guard bounds.width.isFinite, bounds.height.isFinite,
              bounds.width > 0, bounds.height > 0 else { return nil }
        let maxDimension = max(bounds.width, bounds.height)
        let scale = min(2.5, 2_200.0 / maxDimension, sqrt(4_500_000.0 / (bounds.width * bounds.height)))
        guard scale.isFinite, scale > 0 else { return nil }
        let width = Int(ceil(bounds.width * scale))
        let height = Int(ceil(bounds.height * scale))
        guard width > 0, height > 0, width <= 2_200, height <= 2_200,
              width <= 4_500_000 / height,
              let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
              let context = CGContext(
                data: nil,
                width: width,
                height: height,
                bitsPerComponent: 8,
                bytesPerRow: 0,
                space: colorSpace,
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
              ) else { return nil }

        context.setFillColor(CGColor(gray: 1, alpha: 1))
        context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        context.saveGState()
        context.scaleBy(x: scale, y: scale)
        context.translateBy(x: -bounds.minX, y: -bounds.minY)
        page.draw(with: .cropBox, to: context)
        context.restoreGState()
        return context.makeImage()
    }

    private static func normalizedRegion(_ box: CGRect) -> OCRRegion? {
        let values = [box.minX, box.minY, box.width, box.height]
        guard values.allSatisfy(\.isFinite), box.width > 0, box.height > 0 else { return nil }
        let x = min(1, max(0, box.minX))
        let y = min(1, max(0, 1 - box.maxY))
        let right = min(1, max(x, box.maxX))
        let bottom = min(1, max(y, 1 - box.minY))
        guard right > x, bottom > y else { return nil }
        return OCRRegion(x: x, y: y, width: right - x, height: bottom - y)
    }

    private static func sourceDigest(_ data: Data) -> String {
        SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
    }
}
