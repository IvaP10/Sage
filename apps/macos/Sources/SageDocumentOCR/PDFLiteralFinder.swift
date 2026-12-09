import CoreGraphics
import Foundation
import PDFKit
import Vision

public enum PDFLocateError: Error {
    case noMatch, limit, invalid, encrypted, geometry
}

/// Search one unchanged snapshot. An unreadable page prevents skipping ahead
/// to a later occurrence, because doing so could change its ordinal.
public enum PDFLiteralFinder {
    private static let maximumScanPages = 48

    public static func locate(
        source: Data, sourceSHA256: String, phrase: String, occurrence: Int, onPage: Int?
    ) throws -> PDFLocatedMatch {
        guard let matcher = PDFTextMatcher(phrase: phrase), (1...100).contains(occurrence),
              source.count <= 32 * 1024 * 1024, source.starts(with: Data("%PDF-".utf8)),
              let document = PDFDocument(data: source) else { throw PDFLocateError.invalid }
        guard !document.isEncrypted, !document.isLocked else { throw PDFLocateError.encrypted }
        guard (1...1000).contains(document.pageCount) else { throw PDFLocateError.limit }
        let pages: ClosedRange<Int>
        if let onPage {
            guard (1...document.pageCount).contains(onPage) else { throw PDFLocateError.noMatch }
            pages = onPage...onPage
        } else {
            pages = 1...document.pageCount
        }
        var matches = 0
        var scans = 0
        var characters = 0
        for index in pages {
            let result = try autoreleasepool { () throws -> PDFLocatedMatch? in
                guard let page = document.page(at: index - 1) else { throw PDFLocateError.invalid }
                guard page.numberOfCharacters <= PDFTextMatcher.maximumPageCharacters else { throw PDFLocateError.limit }
                let pageText = page.string ?? ""
                let embedded = pageText.contains { !$0.isWhitespace }
                var onPage = 0
                if embedded {
                    let text = pageText as NSString
                    try count(text, total: &characters)
                    var cursor = 0
                    while matcher.nextMatch(in: text, cursor: &cursor) != nil {
                        matches += 1
                        onPage += 1
                        if matches == occurrence {
                            return PDFLocatedMatch(page: index, occurrenceOnPage: onPage,
                                                   sourceSHA256: sourceSHA256, regions: [])
                        }
                    }
                    return nil
                }
                scans += 1
                guard scans <= maximumScanPages else { throw PDFLocateError.limit }
                for block in try blocks(on: page) {
                    let text = block.map { $0.candidate.string }.joined(separator: "\n") as NSString
                    try count(text, total: &characters)
                    var cursor = 0
                    while let range = matcher.nextMatch(in: text, cursor: &cursor) {
                        matches += 1
                        onPage += 1
                        if matches == occurrence {
                            let regions = try regions(for: range, in: block)
                            return PDFLocatedMatch(page: index, occurrenceOnPage: onPage,
                                                   sourceSHA256: sourceSHA256, regions: regions)
                        }
                    }
                }
                return nil
            }
            if let result { return result }
        }
        throw PDFLocateError.noMatch
    }

    private static func count(_ text: NSString, total: inout Int) throws {
        total += text.length
        guard text.length <= PDFTextMatcher.maximumPageCharacters,
              total <= PDFTextMatcher.maximumDocumentCharacters else { throw PDFLocateError.limit }
    }

    private struct Line {
        let candidate: VNRecognizedText
        let box: CGRect

        func follows(_ previous: Line) -> Bool {
            let gap = previous.box.minY - box.maxY
            let overlap = min(previous.box.maxX, box.maxX) - max(previous.box.minX, box.minX)
            return box.midY < previous.box.midY - 0.5 * min(previous.box.height, box.height)
                && gap >= -0.005 && gap <= max(0.018, 1.6 * previous.box.height)
                && (abs(box.minX - previous.box.minX) <= 0.025
                    || overlap >= 0.35 * min(previous.box.width, box.width))
        }
    }

    private static func blocks(on page: PDFPage) throws -> [[Line]] {
        let observations = try PDFOCRRecognizer.observations(on: page)
        guard observations.count <= 2048 else { throw PDFLocateError.limit }
        var blocks: [[Line]] = []
        var block: [Line] = []
        for observation in observations {
            guard let candidate = observation.topCandidates(1).first,
                  candidate.string.contains(where: { !$0.isWhitespace }) else { continue }
            guard PDFScanRegion(unitRect: observation.boundingBox) != nil else {
                throw PDFLocateError.geometry
            }
            let line = Line(candidate: candidate, box: observation.boundingBox)
            if let previous = block.last, !line.follows(previous) {
                blocks.append(block)
                block = []
            }
            block.append(line)
        }
        if !block.isEmpty { blocks.append(block) }
        return blocks
    }

    private static func regions(for match: NSRange, in lines: [Line]) throws -> [PDFScanRegion] {
        var result: [PDFScanRegion] = []
        var offset = 0
        for line in lines {
            let value = line.candidate.string
            let length = value.utf16.count
            let overlap = NSIntersectionRange(match, NSRange(location: offset, length: length))
            if overlap.length > 0 {
                let local = NSRange(location: overlap.location - offset, length: overlap.length)
                guard let characters = Range(local, in: value),
                      let box = try line.candidate.boundingBox(for: characters)?.boundingBox,
                      let region = PDFScanRegion(unitRect: box), result.count < 16 else {
                    throw PDFLocateError.geometry
                }
                result.append(region)
            }
            offset += length + 1
            if offset >= NSMaxRange(match) { break }
        }
        guard !result.isEmpty else { throw PDFLocateError.geometry }
        return result
    }
}
