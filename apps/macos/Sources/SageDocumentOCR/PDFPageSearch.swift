import CoreGraphics
import CryptoKit
import Foundation
import PDFKit

/// Coordinates in millionths of the displayed crop box, measured from its top left.
public struct PDFScanRegion: Codable, Equatable, Sendable {
    public let left: Int
    public let top: Int
    public let right: Int
    public let bottom: Int
    private static let scale = 1_000_000

    public var isValid: Bool {
        left >= 0 && top >= 0 && right <= Self.scale && bottom <= Self.scale
            && right > left && bottom > top
    }

    init?(unitRect: CGRect) {
        guard [unitRect.minX, unitRect.maxX, unitRect.minY, unitRect.maxY].allSatisfy({ value in
            return value.isFinite && (-0.000_001...1.000_001).contains(value)
        }) else { return nil }
        func scaled(_ value: CGFloat) -> Int {
            Int((min(1, max(0, value)) * CGFloat(Self.scale)).rounded())
        }
        left = scaled(unitRect.minX)
        right = scaled(unitRect.maxX)
        top = scaled(1 - unitRect.maxY)
        bottom = scaled(1 - unitRect.minY)
        guard isValid else { return nil }
    }

    var unitRect: CGRect {
        let scale = CGFloat(Self.scale)
        return CGRect(x: CGFloat(left) / scale, y: CGFloat(Self.scale - bottom) / scale,
                      width: CGFloat(right - left) / scale, height: CGFloat(bottom - top) / scale)
    }

    var fingerprint: String { "\(left),\(top),\(right),\(bottom)" }
}

public struct PDFCropTransform {
    let pageToUnit: CGAffineTransform
    let displayedSize: CGSize

    public init?(_ page: CGPDFPage) {
        let crop = page.getBoxRect(.cropBox).intersection(page.getBoxRect(.mediaBox))
        guard !crop.isNull, crop.width.isFinite, crop.height.isFinite,
              crop.width > 0, crop.height > 0 else { return nil }
        let rotation = ((page.rotationAngle % 360) + 360) % 360
        guard [0, 90, 180, 270].contains(rotation) else { return nil }
        displayedSize = (rotation == 90 || rotation == 270)
            ? CGSize(width: crop.height, height: crop.width) : crop.size
        pageToUnit = page.getDrawingTransform(
            .cropBox, rect: CGRect(x: 0, y: 0, width: 1, height: 1), rotate: 0, preserveAspectRatio: false
        )
        let determinant = pageToUnit.a * pageToUnit.d - pageToUnit.b * pageToUnit.c
        guard determinant.isFinite, determinant != 0,
              Self.close(crop.applying(pageToUnit).minX, 0), Self.close(crop.applying(pageToUnit).minY, 0),
              Self.close(crop.applying(pageToUnit).maxX, 1), Self.close(crop.applying(pageToUnit).maxY, 1)
        else { return nil }
    }

    public func pageBounds(of region: PDFScanRegion) -> CGRect {
        region.unitRect.applying(pageToUnit.inverted())
    }

    public func region(of pageBounds: CGRect) -> PDFScanRegion? {
        PDFScanRegion(unitRect: pageBounds.applying(pageToUnit))
    }

    private static func close(_ a: CGFloat, _ b: CGFloat) -> Bool { abs(a - b) < 0.000_001 }
}

public struct PDFLocatedMatch: Codable, Sendable {
    public let page: Int
    public let occurrenceOnPage: Int
    public let sourceSHA256: String
    public let regions: [PDFScanRegion]

    enum CodingKeys: String, CodingKey {
        case page, regions
        case occurrenceOnPage = "occurrence_on_page"
        case sourceSHA256 = "source_sha256"
    }

    public var isValid: Bool {
        (1...1000).contains(page) && (1...100).contains(occurrenceOnPage)
            && sourceSHA256.utf8.count == 64
            && sourceSHA256.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
            && regions.count <= 16 && regions.allSatisfy(\.isValid)
    }

    public func highlightDigest(observed: [PDFScanRegion]) -> String {
        let canonical = ["sage-pdf-ocr-v1", sourceSHA256, String(page), String(occurrenceOnPage),
                         observed.map(\.fingerprint).joined(separator: ";")].joined(separator: "\u{1f}")
        return SHA256.hash(data: Data(canonical.utf8)).map { String(format: "%02x", $0) }.joined()
    }
}

/// The same literal match rules drive the sandbox search and PDFKit selection.
public struct PDFTextMatcher {
    private static let options: NSString.CompareOptions = [.caseInsensitive, .diacriticInsensitive]
    private static let locale = Locale(identifier: "en_US_POSIX")
    private let words: [String]
    public static let maximumPageCharacters = 256 * 1024
    public static let maximumDocumentCharacters = 4 * 1024 * 1024

    public init?(phrase: String) {
        words = phrase.split(whereSeparator: \.isWhitespace).map(String.init)
        guard !words.isEmpty, phrase.utf8.count <= 256,
              !phrase.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else { return nil }
    }

    public func matches(_ text: String) -> Bool {
        let normalized = text.split(whereSeparator: \.isWhitespace).joined(separator: " ")
        return normalized.compare(words.joined(separator: " "), options: Self.options, locale: Self.locale) == .orderedSame
    }

    public func nextMatch(in text: NSString, cursor: inout Int) -> NSRange? {
        while cursor < text.length {
            let first = text.range(of: words[0], options: Self.options,
                                   range: NSRange(location: cursor, length: text.length - cursor), locale: Self.locale)
            guard first.location != NSNotFound, first.length > 0 else { break }
            cursor = NSMaxRange(first)
            if let match = extend(in: text, beginning: first) {
                cursor = NSMaxRange(match)
                return match
            }
        }
        cursor = text.length
        return nil
    }

    private func extend(in text: NSString, beginning: NSRange) -> NSRange? {
        var end = NSMaxRange(beginning)
        for word in words.dropFirst() {
            let before = end
            while end < text.length, let scalar = Unicode.Scalar(text.character(at: end)),
                  CharacterSet.whitespacesAndNewlines.contains(scalar) { end += 1 }
            guard end > before, end < text.length else { return nil }
            let next = text.range(of: word, options: Self.options.union(.anchored),
                                  range: NSRange(location: end, length: text.length - end), locale: Self.locale)
            guard next.location == end, next.length > 0 else { return nil }
            end = NSMaxRange(next)
        }
        return NSRange(location: beginning.location, length: end - beginning.location)
    }
}
