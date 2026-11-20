import CryptoKit
import Darwin
import Foundation
#if !SAGE_OCR_STANDALONE
import SageDocumentOCR
#endif

private let requestMagic = Data("SAGEOCR1".utf8)
private let responseMagic = Data("SAGEORR1".utf8)
private let tableRequestMagic = Data("SAGETBL1".utf8)
private let tableResponseMagic = Data("SAGETBR1".utf8)
private let maximumSourceBytes = 16 * 1024 * 1024
private let maximumPages = 4_096
private let maximumResponseBytes = 1024 * 1024

private struct Request {
    let nonce: Data
    let digest: Data
    let source: Data
    let pages: [UInt32]
}

@main
struct SagePDFOCRWorker {
    static func main() {
        var requestNonce: Data?
        do {
            guard CommandLine.arguments.count == 1 else { throw WorkerError.invalidRequest }
            let input = FileHandle.standardInput
            let magic = try readExactly(8, from: input)
            if magic == ImagePDFWorker.requestMagic {
                if !ImagePDFWorker.run(input: input, output: FileHandle.standardOutput) { exit(2) }
                return
            }
            if magic == tableRequestMagic {
                try extractTables(from: input)
                return
            }
            guard magic == requestMagic else { throw WorkerError.invalidRequest }
            let request = try readRequest(from: input)
            requestNonce = request.nonce
            let actualDigest = Data(SHA256.hash(data: request.source))
            guard actualDigest == request.digest else { throw WorkerError.invalidRequest }
            let result = try PDFOCRRecognizer.recognize(source: request.source, pages: request.pages)
            let payload = try JSONEncoder().encode(result)
            guard payload.count <= maximumResponseBytes else { throw WorkerError.invalidRequest }
            try writeResponse(nonce: request.nonce, status: 0, payload: payload)
        } catch {
            let message = Data("Scanned PDF text could not be extracted within the configured limits.".utf8)
            try? writeResponse(nonce: requestNonce, status: 1, payload: message)
            FileHandle.standardError.write(Data("sage-pdf-ocr-worker: request failed\n".utf8))
            exit(2)
        }
    }

    private static func extractTables(from input: FileHandle) throws {
        let nonce = try readExactly(32, from: input)
        let limit = 2 * 1024 * 1024
        do {
            let length = Int(try readUInt32(from: input))
            guard (1...maximumSourceBytes).contains(length) else { throw WorkerError.invalidRequest }
            let digest = try readExactly(32, from: input)
            let source = try readExactly(length, from: input)
            guard try input.read(upToCount: 1)?.isEmpty != false,
                  Data(SHA256.hash(data: source)) == digest else { throw WorkerError.invalidRequest }
            let extraction = try PDFTableRecognizer.extract(source: source)
            let payload = try JSONEncoder().encode(extraction)
            try writeResponse(nonce: nonce, status: 0, payload: payload, magic: tableResponseMagic, limit: limit)
        } catch {
            let message = Data("PDF table extraction could not finish within its source or page limits.".utf8)
            try writeResponse(nonce: nonce, status: 1, payload: message, magic: tableResponseMagic, limit: limit)
        }
    }

    private static func readRequest(from input: FileHandle) throws -> Request {
        let nonce = try readExactly(32, from: input)
        let sourceLength = Int(try readUInt32(from: input))
        guard sourceLength > 0, sourceLength <= maximumSourceBytes else { throw WorkerError.invalidRequest }
        let digest = try readExactly(32, from: input)
        let pageCount = Int(try readUInt16(from: input))
        guard pageCount > 0, pageCount <= maximumPages else { throw WorkerError.invalidRequest }
        var pages: [UInt32] = []
        pages.reserveCapacity(pageCount)
        for _ in 0..<pageCount {
            pages.append(try readUInt32(from: input))
        }
        let source = try readExactly(sourceLength, from: input)
        guard try input.read(upToCount: 1)?.isEmpty != false else { throw WorkerError.invalidRequest }
        return Request(nonce: nonce, digest: digest, source: source, pages: pages)
    }

    static func readExactly(_ count: Int, from handle: FileHandle) throws -> Data {
        var result = Data()
        result.reserveCapacity(count)
        while result.count < count {
            guard let chunk = try handle.read(upToCount: count - result.count), !chunk.isEmpty else {
                throw WorkerError.invalidRequest
            }
            result.append(chunk)
        }
        return result
    }

    static func readUInt16(from handle: FileHandle) throws -> UInt16 {
        let bytes = [UInt8](try readExactly(2, from: handle))
        return UInt16(bytes[0]) << 8 | UInt16(bytes[1])
    }

    static func readUInt32(from handle: FileHandle) throws -> UInt32 {
        let bytes = [UInt8](try readExactly(4, from: handle))
        return UInt32(bytes[0]) << 24 | UInt32(bytes[1]) << 16 | UInt32(bytes[2]) << 8 | UInt32(bytes[3])
    }

    private static func writeResponse(
        nonce: Data?, status: UInt8, payload: Data, magic: Data = responseMagic, limit: Int = maximumResponseBytes
    ) throws {
        guard payload.count <= limit else { throw WorkerError.invalidRequest }
        let output = FileHandle.standardOutput
        var response = magic
        response.append(nonce ?? Data(repeating: 0, count: 32))
        response.append(status)
        var length = UInt32(payload.count).bigEndian
        withUnsafeBytes(of: &length) { response.append(contentsOf: $0) }
        response.append(payload)
        try output.write(contentsOf: response)
    }
}

private enum WorkerError: Error {
    case invalidRequest
}
