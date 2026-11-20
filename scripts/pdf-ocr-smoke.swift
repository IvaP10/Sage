import CoreGraphics
import CoreText
import CryptoKit
import Foundation
import AppKit
import PDFKit
#if !SAGE_OCR_STANDALONE
import SageDocumentOCR
#endif

@main
struct PDFOCRSmoke {
    static func main() {
        do {
            try run()
        } catch {
            FileHandle.standardError.write(Data("PDF smoke check failed: \(error)\n".utf8))
            exit(1)
        }
    }

    private static func run() throws {
        guard (2...3).contains(CommandLine.arguments.count) else {
            throw SmokeError.missingWorker
        }
        let source = try scannedPDF(text: "SAGE OCR CHECK 42817")
        if CommandLine.arguments.count == 3 {
            try source.write(to: URL(fileURLWithPath: CommandLine.arguments[2]), options: .atomic)
        }
        let directStart = ProcessInfo.processInfo.systemUptime
        let direct = try PDFOCRRecognizer.recognize(source: source, pages: [1])
        let directMilliseconds = Int((ProcessInfo.processInfo.systemUptime - directStart) * 1_000)
        try verify(direct)
        let workerStart = ProcessInfo.processInfo.systemUptime
        let worker = URL(fileURLWithPath: CommandLine.arguments[1])
        let throughWorker = try invokeWorker(at: worker, source: source)
        let workerMilliseconds = Int((ProcessInfo.processInfo.systemUptime - workerStart) * 1_000)
        try verify(throughWorker)
        print("Scanned PDF OCR passed: raster text recognized locally, page identity and normalized text regions verified through the worker protocol; direct=\(directMilliseconds)ms worker=\(workerMilliseconds)ms.")
        try verifyTableLayout(at: worker)
        print("PDF table layout passed: rotated selectable text, merged and borderless tables, and a rejected nonrectangular cell.")
    }

    private static func verify(_ result: PDFOCRResult) throws {
        guard result.version == 1, result.complete,
              result.processedPages == [1],
              result.sections.contains(where: { $0.text.contains("42817") }),
              result.sections.allSatisfy({
                  $0.location == "page:1"
                    && $0.region.x >= 0 && $0.region.y >= 0
                    && $0.region.width > 0 && $0.region.height > 0
                    && $0.region.x + $0.region.width <= 1.000_001
                    && $0.region.y + $0.region.height <= 1.000_001
              }) else {
            throw SmokeError.invalidOCRResult
        }
    }

    private static func invokeWorker(at url: URL, source: Data) throws -> PDFOCRResult {
        let nonce = Data((0..<32).map { UInt8($0) })
        let digest = Data(SHA256.hash(data: source))
        var request = Data("SAGEOCR1".utf8)
        request.append(nonce)
        append(UInt32(source.count), to: &request)
        request.append(digest)
        append(UInt16(1), to: &request)
        append(UInt32(1), to: &request)
        request.append(source)
        let reply = try exchange(at: url, request: request, nonce: nonce, responseMagic: "SAGEORR1")
        return try JSONDecoder().decode(PDFOCRResult.self, from: reply)
    }

    private static func exchange(at url: URL, request: Data, nonce: Data, responseMagic: String) throws -> Data {
        let input = Pipe()
        let output = Pipe()
        let process = Process()
        process.executableURL = url
        process.standardInput = input
        process.standardOutput = output
        process.standardError = Pipe()
        try process.run()
        try input.fileHandleForWriting.write(contentsOf: request)
        try input.fileHandleForWriting.close()
        let response = output.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        guard process.terminationStatus == 0,
              response.count >= 45,
              response.prefix(8) == Data(responseMagic.utf8),
              response.subdata(in: 8..<40) == nonce,
              response[40] == 0 else { throw SmokeError.invalidWorkerResponse }
        let length = response[41..<45].reduce(UInt32(0)) { ($0 << 8) | UInt32($1) }
        guard Int(length) == response.count - 45 else { throw SmokeError.invalidWorkerResponse }
        return response.subdata(in: 45..<response.count)
    }

    private static func verifyTableLayout(at url: URL) throws {
        for (irregular, borderless) in [(false, false), (true, false), (false, true)] {
            let source = try tablePDF(irregular: irregular, borderless: borderless)
            let nonce = Data((0..<32).map { UInt8($0) })
            let digest = Data(SHA256.hash(data: source))
            var request = Data("SAGETBL1".utf8)
            request.append(nonce)
            append(UInt32(source.count), to: &request)
            request.append(digest)
            request.append(source)
            let reply = try exchange(at: url, request: request, nonce: nonce, responseMagic: "SAGETBR1")
            guard let result = try JSONSerialization.jsonObject(with: reply) as? [String: Any],
                  let pages = result["pages"] as? [[String: Any]], pages.count == 1,
                  let page = pages.first,
                  let tables = page["tables"] as? [[String: Any]] else { throw SmokeError.invalidTableResult }
            if irregular {
                guard page["status"] as? String == "needs_review", tables.isEmpty else {
                    throw SmokeError.invalidTableResult
                }
            } else {
                guard page["status"] as? String == "checked",
                      tables.count == 1, let table = tables.first,
                      table["method"] as? String == "text_layer",
                      table["rows"] as? [[String]] == (borderless ? borderlessRows : mergedRows)
                else { throw SmokeError.invalidTableResult }
                if borderless {
                    guard table["layout"] as? String == "borderless", table["merges"] == nil else {
                        throw SmokeError.invalidTableResult
                    }
                } else {
                    guard table["merges"] as? [[String: Int]] == [
                        ["row_start": 0, "column_start": 0, "row_end": 0, "column_end": 1]
                    ] else { throw SmokeError.invalidTableResult }
                }
            }
        }
    }

    private static let mergedRows = [
        ["Field Sites", "", "Status"], ["West", "Pine", "Ready"], ["East", "Maple", "Open"]
    ]
    private static let borderlessRows = [
        ["Field Sites", "Species", "Count"], ["West Pond", "Pine", "0091"], ["East Basin", "Maple", "0084"]
    ]

    private static func tablePDF(irregular: Bool, borderless: Bool) throws -> Data {
        let data = NSMutableData()
        var media = CGRect(x: 0, y: 0, width: 612, height: 792)
        guard let consumer = CGDataConsumer(data: data as CFMutableData),
              let context = CGContext(consumer: consumer, mediaBox: &media, nil)
        else { throw SmokeError.cannotRenderFixture }
        context.beginPDFPage(nil)
        let columns = [65.0, 225.0, 385.0, 545.0]
        let rows = [657.0, 612.0, 567.0, 522.0]
        if !borderless {
            context.setStrokeColor(gray: 0, alpha: 1)
            context.setLineWidth(1)
            for (column, x) in columns.enumerated() {
                context.move(to: CGPoint(x: x, y: rows[3]))
                context.addLine(to: CGPoint(x: x, y: column == 1 ? rows[1] : rows[0]))
            }
            for (row, y) in rows.enumerated() {
                context.move(to: CGPoint(x: irregular && row == 1 ? columns[1] : columns[0], y: y))
                context.addLine(to: CGPoint(x: columns[3], y: y))
            }
            context.strokePath()
        }
        let font = CTFontCreateWithName("Helvetica" as CFString, 16, nil)
        let attributes: [NSAttributedString.Key: Any] = [
            NSAttributedString.Key(kCTFontAttributeName as String): font,
            NSAttributedString.Key(kCTForegroundColorAttributeName as String): CGColor(gray: 0, alpha: 1),
        ]
        let table = borderless ? borderlessRows : mergedRows
        for (row, values) in table.enumerated() {
            for (column, value) in values.enumerated() where !value.isEmpty {
                context.textPosition = CGPoint(x: columns[column] + 13, y: rows[row] - 28)
                CTLineDraw(CTLineCreateWithAttributedString(NSAttributedString(string: value, attributes: attributes)), context)
            }
        }
        context.endPDFPage()
        context.closePDF()
        guard let document = PDFDocument(data: data as Data), let page = document.page(at: 0)
        else { throw SmokeError.cannotRenderFixture }
        page.rotation = 90
        guard let rotated = document.dataRepresentation() else { throw SmokeError.cannotRenderFixture }
        return rotated
    }

    private static func append(_ value: UInt32, to data: inout Data) {
        var value = value.bigEndian
        withUnsafeBytes(of: &value) { data.append(contentsOf: $0) }
    }

    private static func append(_ value: UInt16, to data: inout Data) {
        var value = value.bigEndian
        withUnsafeBytes(of: &value) { data.append(contentsOf: $0) }
    }

    private static func scannedPDF(text: String) throws -> Data {
        let width = 1_200
        let height = 300
        guard let context = CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: CGColorSpace(name: CGColorSpace.sRGB)!,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else { throw SmokeError.cannotRenderFixture }
        context.setFillColor(CGColor(gray: 1, alpha: 1))
        context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        let font = CTFontCreateWithName("Helvetica" as CFString, 76, nil)
        let attributes: [NSAttributedString.Key: Any] = [
            NSAttributedString.Key(kCTFontAttributeName as String): font,
            NSAttributedString.Key(kCTForegroundColorAttributeName as String): CGColor(gray: 0, alpha: 1),
        ]
        let line = CTLineCreateWithAttributedString(NSAttributedString(string: text, attributes: attributes))
        context.textPosition = CGPoint(x: 100, y: 115)
        CTLineDraw(line, context)
        guard let image = context.makeImage(),
              let page = PDFPage(image: NSImage(cgImage: image, size: NSSize(width: width, height: height))) else {
            throw SmokeError.cannotRenderFixture
        }
        let document = PDFDocument()
        document.insert(page, at: 0)
        guard let data = document.dataRepresentation() else { throw SmokeError.cannotRenderFixture }
        return data
    }

    private enum SmokeError: Error {
        case missingWorker
        case cannotRenderFixture
        case invalidOCRResult
        case invalidWorkerResponse
        case invalidTableResult
    }
}
