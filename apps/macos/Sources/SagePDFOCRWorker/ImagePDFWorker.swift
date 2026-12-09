import CoreGraphics
import CryptoKit
import Foundation
import ImageIO

/// A path-free request in the existing sandbox helper. Composition and
/// verification run in separate invocations with the same ordered inputs.
enum ImagePDFWorker {
    static let requestMagic = Data("SAGEIPQ1".utf8)
    private static let responseMagic = Data("SAGEIPR1".utf8)
    private static let maximumImages = 64
    private static let maximumImageBytes = 20 * 1024 * 1024
    private static let maximumSourceBytes = 64 * 1024 * 1024
    private static let maximumPDFBytes = 128 * 1024 * 1024
    private static let maximumAxis = 8_192
    private static let maximumPixels = 24_000_000
    private static let allowedFormats: Set<String> = [
        "public.png", "public.jpeg", "public.heic", "public.tiff",
    ]

    private enum Operation: UInt8 { case compose, verify }
    private enum RequestError: Error { case invalid, image, output, mismatch }

    private struct PageCount: Encodable {
        let page_count: Int
    }

    private struct ExpectedPage {
        let bounds: CGRect
        let pixels: SHA256.Digest
    }

    static func run(input: FileHandle, output: FileHandle) -> Bool {
        var nonce: Data?
        do {
            let challenge = try SagePDFOCRWorker.readExactly(32, from: input)
            nonce = challenge
            let opcode = try SagePDFOCRWorker.readExactly(1, from: input)[0]
            guard let operation = Operation(rawValue: opcode) else { throw RequestError.invalid }
            let count = Int(try SagePDFOCRWorker.readUInt16(from: input))
            guard (1...maximumImages).contains(count) else { throw RequestError.invalid }
            let payload: Data
            switch operation {
            case .compose:
                payload = try compose(input: input, count: count)
            case .verify:
                try verify(input: input, count: count)
                payload = try JSONEncoder().encode(PageCount(page_count: count))
            }
            try respond(output, nonce: challenge, status: 0, payload: payload)
            return true
        } catch {
            if let nonce { try? respond(output, nonce: nonce, status: 1, payload: Data()) }
            return false
        }
    }

    private static func compose(input: FileHandle, count: Int) throws -> Data {
        let output = BoundedPDFOutput(limit: maximumPDFBytes)
        var callbacks = CGDataConsumerCallbacks(
            putBytes: { info, bytes, length in
                guard let info else { return 0 }
                return Unmanaged<BoundedPDFOutput>.fromOpaque(info)
                    .takeUnretainedValue().append(bytes, length: length)
            },
            releaseConsumer: { info in
                if let info { Unmanaged<BoundedPDFOutput>.fromOpaque(info).release() }
            }
        )
        let buffer = Unmanaged.passRetained(output)
        guard let consumer = CGDataConsumer(info: buffer.toOpaque(), cbks: &callbacks) else {
            buffer.release()
            throw RequestError.output
        }
        guard let pdf = CGContext(consumer: consumer, mediaBox: nil, nil) else {
            throw RequestError.output
        }
        var totalBytes = 0
        for _ in 0..<count {
            try autoreleasepool {
                let image = try readImage(input: input, totalBytes: &totalBytes)
                // Flatten into the verifier's opaque color space first, so
                // the PDF contains one full-resolution raster per page.
                let context = try raster(width: image.width, height: image.height)
                var box = bounds(for: image)
                context.draw(image, in: box)
                guard let pixels = context.makeImage() else { throw RequestError.output }
                let media = Data(bytes: &box, count: MemoryLayout<CGRect>.size)
                pdf.beginPDFPage([kCGPDFContextMediaBox: media] as CFDictionary)
                pdf.interpolationQuality = .none
                pdf.draw(pixels, in: box)
                pdf.endPDFPage()
                guard !output.overflowed else { throw RequestError.output }
            }
        }
        try requireEOF(input)
        pdf.closePDF()
        guard !output.overflowed, output.data.starts(with: Data("%PDF-".utf8)) else {
            throw RequestError.output
        }
        return output.data
    }

    private static func verify(input: FileHandle, count: Int) throws {
        var totalBytes = 0
        var expected: [ExpectedPage] = []
        expected.reserveCapacity(count)
        for _ in 0..<count {
            expected.append(try autoreleasepool {
                let image = try readImage(input: input, totalBytes: &totalBytes)
                let context = try raster(width: image.width, height: image.height)
                let box = bounds(for: image)
                context.draw(image, in: box)
                return ExpectedPage(bounds: box, pixels: try fingerprint(context))
            })
        }
        let length = Int(try SagePDFOCRWorker.readUInt32(from: input))
        guard (1...maximumPDFBytes).contains(length) else { throw RequestError.invalid }
        let data = try SagePDFOCRWorker.readExactly(length, from: input)
        try requireEOF(input)
        guard data.starts(with: Data("%PDF-".utf8)),
              let provider = CGDataProvider(data: data as CFData),
              let pdf = CGPDFDocument(provider), !pdf.isEncrypted,
              pdf.numberOfPages == count else { throw RequestError.mismatch }
        for (index, original) in expected.enumerated() {
            try autoreleasepool {
                guard let page = pdf.page(at: index + 1), page.rotationAngle == 0,
                      page.getBoxRect(.mediaBox) == original.bounds,
                      page.getBoxRect(.cropBox) == original.bounds else {
                    throw RequestError.mismatch
                }
                let context = try raster(width: Int(original.bounds.width), height: Int(original.bounds.height))
                context.drawPDFPage(page)
                guard try fingerprint(context) == original.pixels else { throw RequestError.mismatch }
            }
        }
    }

    private static func readImage(input: FileHandle, totalBytes: inout Int) throws -> CGImage {
        let length = Int(try SagePDFOCRWorker.readUInt32(from: input))
        guard (1...maximumImageBytes).contains(length), length <= maximumSourceBytes - totalBytes else {
            throw RequestError.invalid
        }
        totalBytes += length
        let encoded = try SagePDFOCRWorker.readExactly(length, from: input)
        return try decodeImage(encoded)
    }

    static func decodeImage(_ encoded: Data, requiredFormat: String? = nil) throws -> CGImage {
        guard let source = CGImageSourceCreateWithData(encoded as CFData, nil),
              let format = CGImageSourceGetType(source) as String?,
              allowedFormats.contains(format), requiredFormat == nil || format == requiredFormat,
              CGImageSourceGetCount(source) == 1,
              CGImageSourceGetStatus(source) == .statusComplete,
              let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let width = (properties[kCGImagePropertyPixelWidth] as? NSNumber)?.intValue,
              let height = (properties[kCGImagePropertyPixelHeight] as? NSNumber)?.intValue,
              (1...maximumAxis).contains(width), (1...maximumAxis).contains(height),
              width * height <= maximumPixels else { throw RequestError.image }
        let orientation = (properties[kCGImagePropertyOrientation] as? NSNumber)?.intValue ?? 1
        guard (1...8).contains(orientation) else { throw RequestError.image }
        let settings = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: max(width, height),
            kCGImageSourceShouldCacheImmediately: true,
        ] as CFDictionary
        let transposed = orientation >= 5
        guard let image = CGImageSourceCreateThumbnailAtIndex(source, 0, settings),
              image.width == (transposed ? height : width),
              image.height == (transposed ? width : height) else { throw RequestError.image }
        return image
    }

    private static func bounds(for image: CGImage) -> CGRect {
        CGRect(x: 0, y: 0, width: image.width, height: image.height)
    }

    private static func raster(width: Int, height: Int) throws -> CGContext {
        guard let space = CGColorSpace(name: CGColorSpace.sRGB),
              let context = CGContext(data: nil, width: width, height: height, bitsPerComponent: 8,
                                      bytesPerRow: width * 4, space: space,
                                      bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
                                          | CGBitmapInfo.byteOrder32Big.rawValue) else {
            throw RequestError.output
        }
        context.interpolationQuality = .none
        context.setFillColor(CGColor(gray: 1, alpha: 1))
        context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        return context
    }

    private static func fingerprint(_ context: CGContext) throws -> SHA256.Digest {
        guard let pixels = context.data else { throw RequestError.output }
        let bytes = UnsafeRawBufferPointer(start: pixels, count: context.bytesPerRow * context.height)
        var sha256 = SHA256()
        sha256.update(bufferPointer: bytes)
        return sha256.finalize()
    }

    private static func requireEOF(_ input: FileHandle) throws {
        guard try input.read(upToCount: 1)?.isEmpty != false else { throw RequestError.invalid }
    }

    private static func respond(
        _ output: FileHandle, nonce: Data, status: UInt8, payload: Data
    ) throws {
        var header = responseMagic
        header.append(nonce)
        header.append(status)
        var length = UInt32(payload.count).bigEndian
        withUnsafeBytes(of: &length) { header.append(contentsOf: $0) }
        try output.write(contentsOf: header)
        try output.write(contentsOf: payload)
    }
}

private final class BoundedPDFOutput {
    private let limit: Int
    private(set) var data = Data()
    private(set) var overflowed = false

    init(limit: Int) { self.limit = limit }

    func append(_ bytes: UnsafeRawPointer, length: Int) -> Int {
        guard !overflowed, length >= 0, length <= limit - data.count else {
            overflowed = true
            return 0
        }
        data.append(bytes.assumingMemoryBound(to: UInt8.self), count: length)
        return length
    }
}
