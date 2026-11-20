import AppKit
import CoreGraphics
import CryptoKit
import Foundation
import NaturalLanguage
import PDFKit
import Vision

public enum PDFTableRecognizer {
    public static let maximumPages = 256
    private static let maximumTables = 256
    private static let maximumCells = 32_768
    private static let maximumCellBytes = 16_384
    private static let maximumTextBytes = 768 * 1024

    public struct Extraction: Encodable, Sendable {
        public let version: UInt32 = 1
        public let sourceSHA256: String
        public let pages: [Page]

        enum CodingKeys: String, CodingKey {
            case version, pages
            case sourceSHA256 = "source_sha256"
        }
    }

    public struct Page: Encodable, Sendable {
        public enum Status: String, Encodable, Sendable {
            case checked, noGrid = "no_grid", needsReview = "needs_review", unreadable
        }

        public let status: Status
        public let tables: [Table]
    }

    public struct Table: Encodable, Sendable {
        public enum Method: String, Encodable, Sendable {
            case textLayer = "text_layer", ocr, mixed
        }

        enum Layout: String, Encodable, Sendable {
            case borderless
        }

        public let method: Method
        public let rows: [[String]]
        let merges: [PDFTableCell]?
        let layout: Layout?
    }

    public static func extract(source: Data) throws -> Extraction {
        guard (1...16 * 1024 * 1024).contains(source.count),
              source.starts(with: Data("%PDF-".utf8)),
              let document = PDFDocument(data: source), !document.isLocked else {
            throw PDFOCRError.invalidPDF
        }
        guard (1...maximumPages).contains(document.pageCount) else {
            throw PDFOCRError.invalidPageSelection
        }
        var tableCount = 0
        var cellCount = 0
        var textBytes = 0
        var pages: [Page] = []
        for index in 0..<document.pageCount {
            let result = autoreleasepool {
                guard let page = document.page(at: index) else {
                    return Page(status: .unreadable, tables: [])
                }
                return extractPage(page)
            }
            for table in result.tables {
                tableCount += 1
                cellCount += table.rows.count * table.rows[0].count
                textBytes += table.rows.flatMap { $0 }.reduce(0) { $0 + $1.utf8.count }
            }
            guard tableCount <= maximumTables, cellCount <= maximumCells,
                  textBytes <= maximumTextBytes else { throw PDFOCRError.invalidPageSelection }
            pages.append(result)
        }
        let digest = SHA256.hash(data: source).map { String(format: "%02x", $0) }.joined()
        return Extraction(sourceSHA256: digest, pages: pages)
    }

    private struct PageReading {
        let page: Page
        let ocrIncomplete: Bool
        let scannedSample: String

        func languageConfidence() -> Double {
            let sample = scannedSample.prefix(2048)
            let words = sample.split { !$0.isLetter }.filter { $0.count >= 3 }
            guard words.count >= 5, words.reduce(0, { $0 + $1.count }) >= 24 else { return 0 }
            let recognizer = NLLanguageRecognizer()
            recognizer.processString(String(sample))
            return recognizer.languageHypotheses(withMaximum: 1).values.max() ?? 0
        }
    }

    private struct ScannedPage {
        let image: CGImage
        let words: [PDFTableText]
    }

    private static func extractPage(_ page: PDFPage) -> Page {
        guard let raster = PDFTableRaster(page) else {
            return Page(status: .unreadable, tables: [])
        }
        let layout = PDFTableLayout.detect(raster)
        if layout.needsReview && layout.grids.isEmpty {
            return Page(status: .needsReview, tables: [])
        }
        let rawText = page.string ?? ""
        let text = rawText.contains { !$0.isWhitespace } ? rawText : ""
        let rotation = readingRotation(of: page, text: text, layout: layout, raster: raster)
        if let rotation, rotation != 0 {
            guard let upright = PDFTableRaster(page, extraRotation: rotation) else {
                return Page(status: .unreadable, tables: [])
            }
            let uprightLayout = PDFTableLayout.detect(upright)
            guard uprightLayout.grids.count == layout.grids.count else {
                return Page(status: .needsReview, tables: [])
            }
            return readTables(page, layout: uprightLayout, raster: upright, text: text).page
        }

        let preferred = readTables(page, layout: layout, raster: raster, text: text)
        guard rotation == nil, !layout.needsReview, !page.rotation.isMultiple(of: 360),
              text.isEmpty || preferred.ocrIncomplete || !preferred.scannedSample.isEmpty
        else { return preferred.page }

        // Some scanned pages carry a page rotation that leaves their table
        // sideways or inverted. Fast OCR can return plausible-looking tokens
        // from an upside-down view. Use local language evidence to settle
        // competing complete readings without changing any recognized cells.
        var candidates: [(page: Page, confidence: Double, authored: Bool)] = []
        var foundPartialReading = preferred.page.status == .needsReview
        if preferred.page.status == .checked {
            let confidence = preferred.languageConfidence()
            if confidence >= 0.9 { return preferred.page }
            candidates.append((preferred.page, confidence, true))
        }
        for rotation in [90, 180, 270] {
            guard let turned = PDFTableRaster(page, extraRotation: rotation) else { continue }
            let turnedLayout = PDFTableLayout.detect(turned)
            guard !turnedLayout.needsReview, turnedLayout.grids.count == layout.grids.count else { continue }
            let candidate = readTables(page, layout: turnedLayout, raster: turned, text: text)
            if candidate.page.status == .needsReview, !candidate.page.tables.isEmpty {
                foundPartialReading = true
            }
            guard candidate.page.status == .checked else { continue }
            candidates.append((candidate.page, candidate.languageConfidence(), false))
        }
        candidates.sort { $0.confidence > $1.confidence }
        if let best = candidates.first {
            if candidates.count == 1 && best.authored { return best.page }
            let runnerUp = candidates.dropFirst().first?.confidence ?? 0
            if best.confidence >= 0.9 && best.confidence - runnerUp >= 0.30 {
                return best.page
            }
        }
        if candidates.isEmpty, !foundPartialReading, preferred.page.status == .noGrid { return preferred.page }
        return Page(status: .needsReview, tables: preferred.page.tables.filter { $0.method == .textLayer })
    }

    private static func readingRotation(
        of page: PDFPage, text: String, layout: PDFTableLayout, raster: PDFTableRaster
    ) -> Int? {
        let units = text as NSString
        let length = min(units.length, page.numberOfCharacters, 8192)
        guard length > 1 else { return nil }
        // Adjacent Latin letters and ASCII digits give a left-to-right
        // direction signal without assuming the direction of other scripts.
        let leftToRight: (UInt16) -> Bool = { code in
            (48...57).contains(code) || (65...90).contains(code) || (97...122).contains(code)
        }
        var votes: [Int: Int] = [:]
        var samples = 0
        let visible = CGRect(x: 0, y: 0, width: raster.width, height: raster.height)
        for index in 1..<length where leftToRight(units.character(at: index - 1))
            && leftToRight(units.character(at: index)) {
            let first = page.characterBounds(at: index - 1)
            let second = page.characterBounds(at: index)
            guard first.width > 0, first.height > 0, second.width > 0, second.height > 0 else { continue }
            let p = raster.pixelLocation(CGPoint(x: first.midX, y: first.midY))
            let q = raster.pixelLocation(CGPoint(x: second.midX, y: second.midY))
            let dx = q.x - p.x
            let dy = q.y - p.y
            let distance = max(abs(dx), abs(dy))
            guard (1...64).contains(distance), visible.contains(p), visible.contains(q) else { continue }
            if !layout.grids.isEmpty && !layout.grids.contains(where: { grid in
                guard let cell = grid.cellIndex(at: p) else { return false }
                return cell == grid.cellIndex(at: q)
            }) { continue }
            let rotation: Int
            if abs(dx) >= 2.5 * abs(dy) {
                rotation = dx > 0 ? 0 : 180
            } else if abs(dy) >= 2.5 * abs(dx) {
                rotation = dy > 0 ? 270 : 90
            } else {
                continue
            }
            votes[rotation, default: 0] += 1
            samples += 1
            if samples >= 64 { break }
        }
        guard let (rotation, count) = votes.max(by: { $0.value < $1.value }),
              count >= 5, count * 5 >= samples * 4 else { return nil }
        return rotation
    }

    private static func readTables(
        _ page: PDFPage, layout: PDFTableLayout, raster: PDFTableRaster, text: String
    ) -> PageReading {
        var ranOCR = false
        var scanned: ScannedPage?
        var tables: [(bounds: CGRect, table: Table)] = []
        var needsReview = layout.needsReview
        var ocrIncomplete = false
        var scannedSample = ""
        for grid in layout.grids {
            var rows = [[String]](
                repeating: [String](repeating: "", count: grid.columnCount),
                count: grid.rowCount
            )
            var unresolved: [Int] = []
            var usedText = false
            var invalidCell = false
            for (index, cell) in grid.cells.enumerated() {
                let box = grid.interior(cell)
                let selected = text.isEmpty ? "" : page.selection(for: raster.pageCoordinates(box))?.string ?? ""
                guard let value = normalize(selected) else {
                    invalidCell = true
                    break
                }
                if !value.isEmpty {
                    usedText = true
                    rows[cell.rowStart][cell.columnStart] = value
                } else if raster.hasInk(in: box) {
                    unresolved.append(index)
                }
            }
            if invalidCell {
                needsReview = true
                continue
            }
            if !unresolved.isEmpty {
                if !ranOCR {
                    scanned = try? recognizeText(page, from: raster)
                    ranOCR = true
                }
                guard let scanned, fill(&rows, unresolved, from: scanned.words, using: grid) else {
                    needsReview = true
                    ocrIncomplete = true
                    continue
                }
            }
            let filled = grid.cells.filter { !rows[$0.rowStart][$0.columnStart].isEmpty }
            let occupiedRows = Set(filled.flatMap { $0.rowStart...$0.rowEnd })
            let occupiedColumns = Set(filled.flatMap { $0.columnStart...$0.columnEnd })
            guard filled.count >= 2, occupiedRows.count >= 2, occupiedColumns.count >= 2 else {
                needsReview = true
                continue
            }
            for index in unresolved where scannedSample.utf8.count < 4096 {
                let cell = grid.cells[index]
                scannedSample += " " + rows[cell.rowStart][cell.columnStart]
            }
            let method: Table.Method = unresolved.isEmpty ? .textLayer : (usedText ? .mixed : .ocr)
            let merges = grid.cells.filter(\.merged)
            tables.append((grid.bounds, Table(method: method, rows: rows, merges: merges.isEmpty ? nil : merges, layout: nil)))
        }

        if !layout.needsReview {
            let occupied = layout.grids.map(\.bounds)
            let vector = selectableWords(of: page, text: text, raster: raster, excluding: occupied)
            let borderless = PDFBorderlessTableLayout.detect(vector, excluding: [])
            let inferred = readInferred(borderless, page: page, raster: raster, needsReview: &needsReview)
            tables.append(contentsOf: inferred)

            // Use one OCR pass per orientation. A sparse text layer may be
            // a selectable caption on top of an otherwise scanned page.
            if !ranOCR && (text.isEmpty || (layout.grids.isEmpty && vector.count < 6)) {
                scanned = try? recognizeText(page, from: raster)
                ranOCR = true
            }
            if let scanned {
                let borderless = PDFBorderlessTableLayout.detect(
                    scanned.words, excluding: occupied + inferred.map(\.bounds)
                )
                let inferred = readInferred(
                    borderless, page: page, raster: raster, scan: scanned.image, needsReview: &needsReview
                )
                tables.append(contentsOf: inferred)
                for value in inferred.flatMap({ $0.table.rows.joined() }) where scannedSample.utf8.count < 4096 {
                    scannedSample += " " + value
                }
            } else if ranOCR {
                needsReview = true
                ocrIncomplete = true
            }
        }
        tables.sort { ($0.bounds.minY, $0.bounds.minX) < ($1.bounds.minY, $1.bounds.minX) }
        let status: Page.Status = needsReview ? .needsReview : (tables.isEmpty ? .noGrid : .checked)
        return PageReading(
            page: Page(status: status, tables: tables.map(\.table)),
            ocrIncomplete: ocrIncomplete, scannedSample: scannedSample
        )
    }

    private static func selectableWords(
        of page: PDFPage, text: String, raster: PDFTableRaster, excluding occupied: [CGRect]
    ) -> [PDFTableText] {
        let length = text.utf16.count
        guard (1...65_536).contains(length), length == page.numberOfCharacters else { return [] }
        let attributed = page.attributedString
        let visible = CGRect(x: 0, y: 0, width: raster.width, height: raster.height)
        return text.split(whereSeparator: \.isWhitespace).compactMap { word in
            let range = NSRange(word.startIndex..<word.endIndex, in: text)
            // PDFKit inserts whitespace into its reading order. Use the
            // corresponding selection to place words, including punctuation.
            guard let selection = page.selection(for: range), selection.string == String(word) else { return nil }
            let box = raster.pixelBounds(selection.bounds(for: page))
            guard !box.isEmpty, visible.contains(box),
                  !occupied.contains(where: { $0.intersects(box) }) else { return nil }
            let font = attributed.flatMap { attributes in
                range.location < attributes.length
                    ? attributes.attribute(.font, at: range.location, effectiveRange: nil) as? NSFont : nil
            }
            return PDFTableText(
                rect: box, text: String(word), emphasized: font?.fontDescriptor.symbolicTraits.contains(.bold) ?? false
            )
        }
    }

    private static func readInferred(
        _ layout: PDFBorderlessTableLayout, page: PDFPage, raster: PDFTableRaster, scan: CGImage? = nil,
        needsReview: inout Bool
    ) -> [(bounds: CGRect, table: Table)] {
        needsReview = needsReview || layout.needsReview
        var rechecksRemaining = 4
        return layout.tables.compactMap { inferred in
            var rows: [[String]] = []
            for (index, row) in inferred.rows.enumerated() {
                var values: [String] = []
                for (column, cell) in row.enumerated() {
                    let selected = scan == nil
                        ? page.selection(for: raster.pageCoordinates(cell.rect))?.string ?? "" : cell.text
                    guard raster.hasInk(in: cell.rect), var value = normalize(selected), !value.isEmpty else {
                        needsReview = true
                        return nil
                    }
                    if let scan, index > 0, inferred.scalarColumns.contains(column),
                       value.contains(where: \.isNumber), !value.contains(where: \.isLetter),
                       !PDFBorderlessTableLayout.isScalar(value) {
                        if rechecksRemaining > 0 {
                            rechecksRemaining -= 1
                            if let verified = recheckScalar(cell.rect, image: scan, raster: raster) {
                                value = verified
                            }
                        }
                        if !PDFBorderlessTableLayout.isScalar(value) { needsReview = true }
                    }
                    values.append(value)
                }
                rows.append(values)
            }
            let method: Table.Method = scan == nil ? .textLayer : .ocr
            return (inferred.bounds, Table(method: method, rows: rows, merges: nil, layout: .borderless))
        }
    }

    private static func recheckScalar(_ box: CGRect, image: CGImage, raster: PDFTableRaster) -> String? {
        let scaled = box.applying(CGAffineTransform(
            scaleX: CGFloat(image.width) / CGFloat(raster.width), y: CGFloat(image.height) / CGFloat(raster.height)
        ))
        guard scaled.width <= 256, scaled.height <= 96, let space = CGColorSpace(name: CGColorSpace.sRGB) else {
            return nil
        }
        let imageBounds = CGRect(x: 0, y: 0, width: image.width, height: image.height)
        // The two local reads use different amounts of context and glyph
        // scaling. Keep the original reading when they disagree.
        func read(padding: CGFloat, scale: Int) -> String? {
            let target = scaled.insetBy(dx: -scaled.height * padding, dy: -scaled.height * padding * 0.75)
                .integral.intersection(imageBounds)
            guard let crop = image.cropping(to: target) else { return nil }
            let margin = 16
            let width = crop.width * scale + 2 * margin
            let height = crop.height * scale + 2 * margin
            guard let canvas = CGContext(
                data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
                space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
            ) else { return nil }
            canvas.setFillColor(gray: 1, alpha: 1)
            canvas.fill(CGRect(x: 0, y: 0, width: width, height: height))
            canvas.interpolationQuality = .high
            canvas.draw(crop, in: CGRect(x: margin, y: margin, width: width - 2 * margin, height: height - 2 * margin))
            guard let sample = canvas.makeImage(),
                  let observations = try? PDFOCRRecognizer.recognize(sample, level: .fast),
                  observations.count == 1, let candidate = observations[0].topCandidates(1).first,
                  candidate.confidence >= 0.5, let value = normalize(candidate.string),
                  PDFBorderlessTableLayout.isScalar(value) else { return nil }
            return value
        }
        guard let full = read(padding: 0.45, scale: 1), full == read(padding: 0.17, scale: 3) else { return nil }
        return full
    }

    private static func recognizeText(_ page: PDFPage, from raster: PDFTableRaster) throws -> ScannedPage {
        guard let image = raster.textImage(for: page) else { throw PDFOCRError.unsupportedPageGeometry }
        let observations = try PDFOCRRecognizer.recognize(image, level: .fast)
        var tokens: [PDFTableText] = []
        for observation in observations {
            guard let candidate = observation.topCandidates(1).first,
                  candidate.confidence >= 0.5 else { continue }
            let words = candidate.string.split(whereSeparator: \.isWhitespace)
            if words.count == 1 {
                tokens.append(PDFTableText(
                    rect: raster.pixelCoordinates(observation.boundingBox), text: String(words[0])
                ))
            } else {
                var individual: [PDFTableText] = []
                for word in words {
                    guard let box = try candidate.boundingBox(for: word.startIndex..<word.endIndex) else {
                        break
                    }
                    individual.append(PDFTableText(rect: raster.pixelCoordinates(box.boundingBox), text: String(word)))
                }
                if individual.count == words.count {
                    tokens.append(contentsOf: individual)
                } else {
                    tokens.append(PDFTableText(
                        rect: raster.pixelCoordinates(observation.boundingBox), text: candidate.string
                    ))
                }
            }
            guard tokens.count <= maximumCells else { throw PDFOCRError.invalidPageSelection }
        }
        return ScannedPage(image: image, words: tokens)
    }

    private static func fill(
        _ rows: inout [[String]], _ unresolved: [Int], from tokens: [PDFTableText], using grid: PDFTableGrid
    ) -> Bool {
        var byCell: [Int: [PDFTableText]] = [:]
        for token in tokens where token.rect.intersects(grid.bounds) {
            guard let index = grid.cellIndex(containing: token.rect) else { continue }
            byCell[index, default: []].append(token)
        }
        for index in unresolved {
            let cell = grid.cells[index]
            guard let tokens = byCell[index],
                  let text = normalize(join(tokens)), !text.isEmpty else { return false }
            rows[cell.rowStart][cell.columnStart] = text
        }
        return true
    }

    private static func join(_ tokens: [PDFTableText]) -> String {
        let vertically = tokens.sorted {
            if $0.rect.midY == $1.rect.midY { return $0.rect.minX < $1.rect.minX }
            return $0.rect.midY < $1.rect.midY
        }
        var lines: [[PDFTableText]] = []
        for token in vertically {
            let index = lines.count - 1
            if index >= 0, let first = lines[index].first,
               abs(first.rect.midY - token.rect.midY) <= min(first.rect.height, token.rect.height) / 2 {
                lines[index].append(token)
            } else {
                lines.append([token])
            }
        }
        return lines.map { row in
            row.sorted { $0.rect.minX < $1.rect.minX }.map(\.text).joined(separator: " ")
        }.joined(separator: "\n")
    }

    private static func normalize(_ text: String) -> String? {
        let result = text.replacingOccurrences(of: "\r\n", with: "\n")
            .replacingOccurrences(of: "\r", with: "\n")
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard result.utf8.count <= maximumCellBytes,
              result.unicodeScalars.allSatisfy({
                  (!CharacterSet.controlCharacters.contains($0) || $0 == "\n" || $0 == "\t")
                      && $0.value != 0xFFFE && $0.value != 0xFFFF
              }) else { return nil }
        return result
    }
}
