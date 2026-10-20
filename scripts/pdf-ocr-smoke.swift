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
    static func main() throws {
        guard (2...3).contains(CommandLine.arguments.count) else {
            fatalError("Specify the worker executable and optional fixture output path")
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
        let throughWorker = try invokeWorker(at: URL(fileURLWithPath: CommandLine.arguments[1]), source: source)
        let workerMilliseconds = Int((ProcessInfo.processInfo.systemUptime - workerStart) * 1_000)
        try verify(throughWorker)
        print("Scanned PDF OCR passed: raster text recognized locally, page identity and normalized text regions verified through the worker protocol; direct=\(directMilliseconds)ms worker=\(workerMilliseconds)ms.")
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
              response.prefix(8) == Data("SAGEORR1".utf8),
              response.subdata(in: 8..<40) == nonce,
              response[40] == 0 else { throw SmokeError.invalidWorkerResponse }
        let length = response[41..<45].reduce(UInt32(0)) { ($0 << 8) | UInt32($1) }
        guard Int(length) == response.count - 45 else { throw SmokeError.invalidWorkerResponse }
        return try JSONDecoder().decode(PDFOCRResult.self, from: response.subdata(in: 45..<response.count))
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
        case cannotRenderFixture
        case invalidOCRResult
        case invalidWorkerResponse
    }
}
