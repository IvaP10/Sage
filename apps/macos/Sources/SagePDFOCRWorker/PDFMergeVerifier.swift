import CoreGraphics
import CryptoKit
import Foundation
import PDFKit

enum PDFMergeVerifier {
    static let requestMagic = Data("SAGEPVQ1".utf8)
    private static let responseMagic = Data("SAGEPVR1".utf8)
    private static let maximumDocuments = 32
    private static let maximumSource = 20 * 1024 * 1024
    private static let maximumTotal = 64 * 1024 * 1024
    private static let maximumOutput = 128 * 1024 * 1024
    private static let maximumPages = 256
    private static let rasterEdge = 768
    private static let boxes: [CGPDFBox] = [.mediaBox, .cropBox, .bleedBox, .trimBox, .artBox]

    private enum VerificationError: Error { case invalid, mismatch }

    private struct Verdict: Encodable {
        let source_page_counts: [Int]
    }

    private struct PageProof {
        let boxes: [CGRect]
        let rotation: Int32
        let units: CGFloat
        let contents: [SHA256.Digest]
        let text: SHA256.Digest
        let raster: SHA256.Digest

        func matches(_ page: PageProof) -> Bool {
            rotation == page.rotation && units == page.units && contents == page.contents
                && text == page.text && raster == page.raster
                && zip(boxes, page.boxes).allSatisfy { a, b in
                    abs(a.minX - b.minX) <= 0.001 && abs(a.minY - b.minY) <= 0.001
                        && abs(a.width - b.width) <= 0.001 && abs(a.height - b.height) <= 0.001
                }
        }
    }

    static func run(input: FileHandle) throws {
        let nonce = try SagePDFOCRWorker.readExactly(32, from: input)
        let result: Data
        do {
            result = try JSONEncoder().encode(verify(input))
        } catch {
            try SagePDFOCRWorker.writeResponse(nonce: nonce, status: 1, payload: Data(),
                                              magic: responseMagic, limit: 512)
            return
        }
        try SagePDFOCRWorker.writeResponse(nonce: nonce, status: 0, payload: result,
                                          magic: responseMagic, limit: 512)
    }

    private static func verify(_ input: FileHandle) throws -> Verdict {
        let count = Int(try SagePDFOCRWorker.readUInt16(from: input))
        guard (2...maximumDocuments).contains(count) else { throw VerificationError.invalid }
        var remaining = maximumTotal
        var sources: [Data] = []
        for _ in 0..<count {
            let bytes = try readPDF(input, limit: min(maximumSource, remaining))
            remaining -= bytes.count
            sources.append(bytes)
        }
        let candidate = try readPDF(input, limit: maximumOutput)
        guard try input.read(upToCount: 1)?.isEmpty != false else { throw VerificationError.invalid }

        var expected: [PageProof] = []
        var sourceCounts: [Int] = []
        for bytes in sources {
            try autoreleasepool {
                let (graphics, text) = try documents(bytes, limit: maximumPages - expected.count)
                sourceCounts.append(graphics.numberOfPages)
                for index in 0..<graphics.numberOfPages {
                    expected.append(try autoreleasepool { try proof(graphics, text, at: index) })
                }
            }
        }

        let (graphics, text) = try documents(candidate, limit: maximumPages)
        guard graphics.numberOfPages == expected.count else { throw VerificationError.mismatch }
        for (index, page) in expected.enumerated() {
            let actual = try autoreleasepool { try proof(graphics, text, at: index) }
            guard page.matches(actual) else { throw VerificationError.mismatch }
        }
        return Verdict(source_page_counts: sourceCounts)
    }

    private static func readPDF(_ input: FileHandle, limit: Int) throws -> Data {
        let length = Int(try SagePDFOCRWorker.readUInt32(from: input))
        guard length > 0, length <= limit else { throw VerificationError.invalid }
        let bytes = try SagePDFOCRWorker.readExactly(length, from: input)
        guard bytes.starts(with: Data("%PDF-".utf8)) else { throw VerificationError.invalid }
        return bytes
    }

    private static func documents(_ bytes: Data, limit: Int) throws -> (CGPDFDocument, PDFDocument) {
        guard let provider = CGDataProvider(data: bytes as CFData), let graphics = CGPDFDocument(provider),
              !graphics.isEncrypted, graphics.numberOfPages > 0, graphics.numberOfPages <= limit,
              let text = PDFDocument(data: bytes), !text.isEncrypted,
              text.pageCount == graphics.numberOfPages else { throw VerificationError.invalid }
        return (graphics, text)
    }

    private static func proof(_ graphics: CGPDFDocument, _ text: PDFDocument, at index: Int) throws -> PageProof {
        guard let page = graphics.page(at: index + 1), let dictionary = page.dictionary,
              let textPage = text.page(at: index) else { throw VerificationError.invalid }
        let bounds = boxes.map { page.getBoxRect($0) }
        guard bounds.allSatisfy({ box in
            box.minX.isFinite && box.minY.isFinite && box.width.isFinite && box.height.isFinite
                && box.width > 0 && box.height > 0
        }), [0, 90, 180, 270].contains(page.rotationAngle) else { throw VerificationError.invalid }
        var units: CGFloat = 1
        if CGPDFDictionaryGetNumber(dictionary, "UserUnit", &units) {
            guard units.isFinite, units > 0 else { throw VerificationError.invalid }
        }
        let extracted = (textPage.string ?? "").precomposedStringWithCanonicalMapping
        return PageProof(boxes: bounds, rotation: page.rotationAngle, units: units,
                         contents: try contents(dictionary),
                         text: SHA256.hash(data: Data(extracted.utf8)), raster: try raster(page))
    }

    private static func contents(_ dictionary: CGPDFDictionaryRef) throws -> [SHA256.Digest] {
        var stream: CGPDFStreamRef?
        if CGPDFDictionaryGetStream(dictionary, "Contents", &stream), let stream {
            return [try digest(stream)]
        }
        var array: CGPDFArrayRef?
        if CGPDFDictionaryGetArray(dictionary, "Contents", &array), let array {
            return try (0..<CGPDFArrayGetCount(array)).map { index in
                var part: CGPDFStreamRef?
                guard CGPDFArrayGetStream(array, index, &part), let part else { throw VerificationError.invalid }
                return try digest(part)
            }
        }
        var value: CGPDFObjectRef?
        if !CGPDFDictionaryGetObject(dictionary, "Contents", &value) {
            return []
        }
        if let value, CGPDFObjectGetType(value) == .null { return [] }
        throw VerificationError.invalid
    }

    private static func digest(_ stream: CGPDFStreamRef) throws -> SHA256.Digest {
        var format = CGPDFDataFormat.raw
        guard let contents = CGPDFStreamCopyData(stream, &format), format == .raw,
              CFDataGetLength(contents) <= maximumSource else { throw VerificationError.invalid }
        return SHA256.hash(data: contents as Data)
    }

    private static func raster(_ page: CGPDFPage) throws -> SHA256.Digest {
        guard let space = CGColorSpace(name: CGColorSpace.sRGB),
              let context = CGContext(data: nil, width: rasterEdge, height: rasterEdge, bitsPerComponent: 8,
                                      bytesPerRow: rasterEdge * 4, space: space,
                                      bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
                                          | CGBitmapInfo.byteOrder32Big.rawValue),
              let bytes = context.data else { throw VerificationError.invalid }
        let rect = CGRect(x: 0, y: 0, width: rasterEdge, height: rasterEdge)
        context.setFillColor(CGColor(gray: 1, alpha: 1))
        context.fill(rect)
        context.concatenate(page.getDrawingTransform(.mediaBox, rect: rect, rotate: 0, preserveAspectRatio: true))
        context.drawPDFPage(page)
        var hash = SHA256()
        hash.update(bufferPointer: UnsafeRawBufferPointer(start: bytes, count: context.bytesPerRow * context.height))
        return hash.finalize()
    }
}
