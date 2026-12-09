// Compile with PDFNavigation.swift, PDFPageSearch.swift, LocalItemOpening.swift
// and the generated IPC binding. No NSApplication, PDFView or window is created.
import AppKit
import CoreGraphics
import CoreText
import CryptoKit
import Darwin
import Foundation
import ImageIO
import PDFKit
import UniformTypeIdentifiers

@main
struct PDFNavigationSmoke {
    static func main() {
        do {
            let arguments = Array(CommandLine.arguments.dropFirst())
            if arguments == ["--match-reviewed-passage"] {
                try matchReviewedPassage()
            } else if arguments.count == 2, arguments[0] == "--render-reviewed-match" {
                try matchReviewedPassage(renderTo: URL(fileURLWithPath: arguments[1]))
            } else {
                try run()
            }
        } catch { fail(error.localizedDescription) }
    }

    private static func matchReviewedPassage(renderTo: URL? = nil) throws {
        let data = FileHandle.standardInput.readDataToEndOfFile()
        guard data.count <= 32_768, let object = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let rawReview = object["review_json"] as? String else { throw PDFNavigationError.invalidReview }
        let review = try JSONDecoder().decode(PDFNavigationReview.self, from: Data(rawReview.utf8))
        let passage = try object["semantic_passage"].map(PDFNavigationPassage.decode)
        let location = try object["located_match"].map(PDFLocatedMatch.decode)
        try review.validate()
        let result = try PDFNavigationMatch.search(
            review: review, passage: passage, location: location, deadline: PDFNavigationReview.now() + 10_000
        )
        if case .scan(let located) = result.highlight {
            let color = NSColor(calibratedRed: 1, green: 0.78, blue: 0.21, alpha: 0.32)
            let overlay = try PDFNavigationScanHighlight.install(located, on: result.page, color: color)
            check(overlay.read(document: result.document, page: result.page) == result.receipt)
            if let renderTo { try render(result.page, to: renderTo) }
            guard let mark = overlay.annotations.first else { fail("Expected a scan highlight.") }
            let bounds = mark.bounds
            mark.bounds = bounds.offsetBy(dx: 1, dy: 0)
            check(overlay.read(document: result.document, page: result.page) == nil)
            mark.bounds = bounds
            check(overlay.read(document: result.document, page: result.page) == result.receipt)
            result.page.removeAnnotation(mark)
            check(overlay.read(document: result.document, page: result.page) == nil)
        }
        let response = try JSONSerialization.data(withJSONObject: ["page": result.receipt.page, "match_sha256": result.receipt.sha256])
        print(String(decoding: response, as: UTF8.self))
    }

    private static func render(_ page: PDFPage, to url: URL) throws {
        guard let reference = page.pageRef, let geometry = PDFCropTransform(reference),
              let space = CGColorSpace(name: CGColorSpace.sRGB) else { throw PDFNavigationError.invalidPDF }
        let scale = 1_000 / max(geometry.displayedSize.width, geometry.displayedSize.height)
        let width = Int(geometry.displayedSize.width * scale)
        let height = Int(geometry.displayedSize.height * scale)
        guard let context = CGContext(data: nil, width: width, height: height, bitsPerComponent: 8,
                                      bytesPerRow: 0, space: space,
                                      bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else {
            throw PDFNavigationError.invalidPDF
        }
        context.setFillColor(gray: 1, alpha: 1)
        context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        context.scaleBy(x: CGFloat(width) / geometry.displayedSize.width,
                        y: CGFloat(height) / geometry.displayedSize.height)
        page.draw(with: .cropBox, to: context)
        guard let image = context.makeImage(),
              let file = CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil)
        else { throw PDFNavigationError.invalidPDF }
        CGImageDestinationAddImage(file, image, nil)
        guard CGImageDestinationFinalize(file) else { throw PDFNavigationError.invalidPDF }
    }

    private static func run() throws {
        guard let temporary = LocalItemOpening.canonicalPath(FileManager.default.temporaryDirectory.path) else {
            fail("The local temporary fixture directory could not be resolved.")
        }
        let root = URL(fileURLWithPath: temporary).appendingPathComponent("sage-pdf-nav-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: root) }

        let source = root.appendingPathComponent("Example text layer.pdf")
        try createPDF(source, pages: [["Résumé", "setup first"], ["RÉSUMÉ SETUP second"]])
        let session = UUID().uuidString.lowercased()
        let review = try review(source, session: session)
        let deadline = PDFNavigationReview.now() + 10_000
        let first = try PDFNavigationMatch.search(review: review, deadline: deadline)
        check(first.receipt.page == 1)
        guard let firstSelection = first.selection else { fail("Expected selectable text.") }
        check(firstSelection.string?.split(whereSeparator: \.isWhitespace).joined(separator: " ") == "Résumé setup")
        check(firstSelection.bounds(for: first.page).width > 0)
        check(PDFNavigationSelection.read(document: first.document, page: first.page, selection: firstSelection) == first.receipt)
        let wrongPage = first.document.page(at: 1)!
        check(PDFNavigationSelection.read(document: first.document, page: wrongPage, selection: firstSelection) == nil)

        let secondReview = try Self.review(source, session: session, occurrence: 2)
        let second = try PDFNavigationMatch.search(review: secondReview, deadline: deadline)
        check(second.receipt.page == 2)
        check(second.selection?.string == "RÉSUMÉ SETUP")
        check(first.receipt.sha256 != second.receipt.sha256)
        let repeatSearch = try PDFNavigationMatch.search(review: secondReview, deadline: deadline)
        check(second.receipt == repeatSearch.receipt)
        let missing = try Self.review(source, session: session, occurrence: 3)
        reject(.noMatch) { _ = try PDFNavigationMatch.search(review: missing, deadline: deadline) }
        reject(.limit) { _ = try PDFNavigationMatch.search(review: review, deadline: 1) }
        try checkGrant(review)
        let semantic = PDFNavigationReview(path: source.path, stamp: review.stamp, query: "the setup section",
                                            occurrence: 1, nativeSession: session, semantic: true)
        let fingerprint = try SHA256.hash(data: Data(contentsOf: source)).map { String(format: "%02x", $0) }.joined()
        let passage = PDFNavigationPassage(passage: .init(page: 2, text: "RÉSUMÉ SETUP"), sourceSHA256: fingerprint)
        try checkGrant(semantic, passage: passage)
        let selected = try PDFNavigationMatch.search(review: semantic, passage: passage, deadline: deadline)
        check(selected.receipt == second.receipt)
        reject(.invalidReview) { _ = try PDFNavigationMatch.search(review: semantic, deadline: deadline) }
        reject(.invalidReview) { _ = try PDFNavigationMatch.search(review: review, passage: passage, deadline: deadline) }
        let altered = PDFNavigationPassage(passage: passage.passage, sourceSHA256: String(repeating: "0", count: 64))
        reject(.changed) { _ = try PDFNavigationMatch.search(review: semantic, passage: altered, deadline: deadline) }
        let invalid = PDFNavigationPassage(passage: .init(page: 3, text: passage.passage.text), sourceSHA256: fingerprint)
        reject(.noMatch) { _ = try PDFNavigationMatch.search(review: semantic, passage: invalid, deadline: deadline) }

        let scanned = root.appendingPathComponent("No text layer.pdf")
        try createPDF(scanned, pages: [[]])
        let scannedReview = try Self.review(scanned, session: session)
        reject(.noText) { _ = try PDFNavigationMatch.search(review: scannedReview, deadline: deadline) }
        let damaged = root.appendingPathComponent("Wrong format.pdf")
        try Data("This fixture is plain text.".utf8).write(to: damaged)
        let damagedReview = try Self.review(damaged, session: session)
        reject(.invalidPDF) { _ = try PDFNavigationMatch.search(review: damagedReview, deadline: deadline) }

        let encrypted = root.appendingPathComponent("Encrypted.pdf")
        try createPDF(encrypted, pages: [["Résumé setup"]], password: "fixture-password")
        let encryptedReview = try Self.review(encrypted, session: session)
        reject(.encrypted) { _ = try PDFNavigationMatch.search(review: encryptedReview, deadline: deadline) }

        let alias = root.appendingPathComponent("Symbolic.pdf")
        try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: source)
        let aliasReview = PDFNavigationReview(path: alias.path, stamp: review.stamp, query: review.query,
                                              occurrence: review.occurrence, nativeSession: session, semantic: nil)
        reject(.changed) { _ = try aliasReview.snapshot(deadline: deadline) }
        let hardlink = root.appendingPathComponent("Hardlinked.pdf")
        check(link(source.path, hardlink.path) == 0)
        reject(.changed) { _ = try review.snapshot(deadline: deadline) }
        try FileManager.default.removeItem(at: hardlink)

        let beforeReplacement = try Self.review(source, session: session)
        try createPDF(source, pages: [["Different text"]])
        reject(.changed) { _ = try beforeReplacement.snapshot(deadline: deadline) }

        let oversized = root.appendingPathComponent("Oversized.pdf")
        try Data("fixture".utf8).write(to: oversized)
        check(truncate(oversized.path, off_t(PDFNavigationReview.maximumBytes + 1)) == 0)
        let oversizedReview = try Self.review(oversized, session: session)
        reject(.invalidReview) { _ = try oversizedReview.snapshot(deadline: deadline) }

        print("PDF selection, bounds, page/digest readback, review authority, and source guards verified headlessly.")
    }

    private static func review(_ file: URL, session: String, occurrence: Int = 1) throws -> PDFNavigationReview {
        PDFNavigationReview(path: file.path, stamp: try LocalItemStamp.inspect(file.path),
                            query: "Resume setup", occurrence: occurrence, nativeSession: session, semantic: nil)
    }

    private static func createPDF(_ file: URL, pages: [[String]], password: String? = nil) throws {
        let auxiliary = password.map {
            [kCGPDFContextOwnerPassword as String: "fixture-owner", kCGPDFContextUserPassword as String: $0] as CFDictionary
        }
        var bounds = CGRect(x: 0, y: 0, width: 420, height: 580)
        guard let context = CGContext(file as CFURL, mediaBox: &bounds, auxiliary) else {
            fail("The local PDF fixture could not be created.")
        }
        for lines in pages {
            context.beginPDFPage(nil)
            if lines.isEmpty {
                context.fill(CGRect(x: 30, y: 55, width: 120, height: 80))
            }
            for (index, text) in lines.enumerated() {
                let font = CTFontCreateWithName("Helvetica" as CFString, 15, nil)
                let attributes = [kCTFontAttributeName as NSAttributedString.Key: font]
                let line = CTLineCreateWithAttributedString(NSAttributedString(string: text, attributes: attributes))
                context.textPosition = CGPoint(x: 44, y: 506 - index * 17)
                CTLineDraw(line, context)
            }
            context.endPDFPage()
        }
        context.closePDF()
    }

    private static func checkGrant(_ review: PDFNavigationReview, passage: PDFNavigationPassage? = nil) throws {
        let now = PDFNavigationReview.now()
        let stamp = try JSONSerialization.jsonObject(with: JSONEncoder().encode(review.stamp))
        var fields: [String: Any] = [
            "path": review.path,
            "stamp": stamp,
            "native_session": review.nativeSession,
            "query": review.query,
            "occurrence": review.occurrence,
        ]
        if let semantic = review.semantic { fields["semantic"] = semantic }
        let raw = String(decoding: try JSONSerialization.data(withJSONObject: fields), as: UTF8.self)
        var payload: [String: Any] = ["action": ["type": "show_pdf_match"], "review_json": raw]
        if let passage {
            payload["semantic_passage"] = [
                "passage": ["page": passage.passage.page, "text": passage.passage.text],
                "source_sha256": passage.sourceSHA256,
            ]
        }
        var request = Sage_Ipc_V2_AdapterRequest()
        request.operation = "execute"
        request.expiresAtUnixMs = now + 5_000
        request.grant.grantID = UUID().uuidString.lowercased()
        request.grant.runID = UUID().uuidString.lowercased()
        request.grant.actionID = UUID().uuidString.lowercased()
        request.grant.actionDigest = String(repeating: "a", count: 64)
        request.grant.policyVersion = 2
        request.grant.domain = "native"
        request.grant.workerSession = review.nativeSession
        request.grant.expiresAtUnixMs = now + 4_000
        request.grant.operations = ["observe", "control"]
        request.grant.pdfNavigationReviewDigest = LocalItemOpening.digest(raw)
        let authorized = try PDFNavigationReview.authorize(request, payload: payload, now: now)
        check(authorized.digest == request.grant.pdfNavigationReviewDigest)
        check(authorized.review.path == review.path)
        check(authorized.passage?.passage.page == passage?.passage.page)
        var modified = payload
        if passage != nil {
            modified.removeValue(forKey: "semantic_passage")
            reject(.invalidReview) { _ = try PDFNavigationReview.authorize(request, payload: modified, now: now) }
            modified = payload
        }
        modified["review_json"] = raw + " "
        reject(.invalidReview) { _ = try PDFNavigationReview.authorize(request, payload: modified, now: now) }
        modified = payload
        modified["action"] = ["type": "open_local_item"]
        reject(.invalidReview) { _ = try PDFNavigationReview.authorize(request, payload: modified, now: now) }
        reject(.invalidReview) {
            _ = try PDFNavigationReview.authorize(request, payload: payload, now: request.grant.expiresAtUnixMs)
        }
        var changed = request
        changed.grant.workerSession = UUID().uuidString.lowercased()
        reject(.invalidReview) { _ = try PDFNavigationReview.authorize(changed, payload: payload, now: now) }
        changed = request
        changed.grant.operations += ["control"]
        reject(.invalidReview) { _ = try PDFNavigationReview.authorize(changed, payload: payload, now: now) }
    }

    private static func reject(_ expected: PDFNavigationError, _ operation: () throws -> Void) {
        do {
            try operation()
            fail("Expected rejection for \(expected).")
        } catch let actual as PDFNavigationError {
            check(actual == expected)
        } catch {
            fail("Unexpected error \(error).")
        }
    }

    private static func check(_ result: @autoclosure () -> Bool, line: UInt = #line) {
        if !result() { fail("Unexpected PDF fixture result on line \(line).") }
    }

    private static func fail(_ reason: String) -> Never {
        FileHandle.standardError.write(Data((reason + "\n").utf8))
        Darwin.exit(1)
    }
}
