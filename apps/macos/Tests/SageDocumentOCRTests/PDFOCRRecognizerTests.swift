import CoreGraphics
import CoreText
import Foundation
import AppKit
import PDFKit
import XCTest
@testable import SageDocumentOCR

final class PDFOCRRecognizerTests: XCTestCase {
    func testRecognizesRasterScannedPageAndReturnsNormalizedRegions() throws {
        let source = try scannedPDF(text: "SAGE OCR CHECK 42817")
        let result = try PDFOCRRecognizer.recognize(source: source, pages: [1])

        XCTAssertTrue(result.complete)
        XCTAssertEqual(result.processedPages, [1])
        XCTAssertTrue(result.sections.contains { $0.text.contains("42817") })
        XCTAssertFalse(result.sections.isEmpty)
        for section in result.sections {
            XCTAssertEqual(section.location, "page:1")
            XCTAssertGreaterThanOrEqual(section.region.x, 0)
            XCTAssertGreaterThanOrEqual(section.region.y, 0)
            XCTAssertGreaterThan(section.region.width, 0)
            XCTAssertGreaterThan(section.region.height, 0)
            XCTAssertLessThanOrEqual(section.region.x + section.region.width, 1.000_001)
            XCTAssertLessThanOrEqual(section.region.y + section.region.height, 1.000_001)
        }
    }

    func testRejectsDuplicateAndOutOfRangePageRequests() throws {
        let source = try scannedPDF(text: "SAGE OCR CHECK 42817")
        XCTAssertThrowsError(try PDFOCRRecognizer.recognize(source: source, pages: [1, 1]))
        XCTAssertThrowsError(try PDFOCRRecognizer.recognize(source: source, pages: [2]))
    }

    private func scannedPDF(text: String) throws -> Data {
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
        ) else { throw FixtureError.cannotRender }
        context.setFillColor(CGColor(gray: 1, alpha: 1))
        context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        context.setFillColor(CGColor(gray: 0, alpha: 1))
        let font = CTFontCreateWithName("Helvetica" as CFString, 76, nil)
        let attributes: [NSAttributedString.Key: Any] = [
            NSAttributedString.Key(kCTFontAttributeName as String): font,
            NSAttributedString.Key(kCTForegroundColorAttributeName as String): CGColor(gray: 0, alpha: 1),
        ]
        let line = CTLineCreateWithAttributedString(NSAttributedString(string: text, attributes: attributes))
        context.textPosition = CGPoint(x: 100, y: 115)
        CTLineDraw(line, context)
        guard let image = context.makeImage() else { throw FixtureError.cannotRender }
        let page = PDFPage(image: NSImage(cgImage: image, size: NSSize(width: width, height: height)))!
        let document = PDFDocument()
        document.insert(page, at: 0)
        guard let data = document.dataRepresentation() else { throw FixtureError.cannotRender }
        return data
    }

    private enum FixtureError: Error {
        case cannotRender
    }
}
