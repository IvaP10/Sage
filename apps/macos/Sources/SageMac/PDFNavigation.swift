import AppKit
import CryptoKit
import Darwin
import Foundation
import PDFKit

enum PDFNavigationError: LocalizedError {
    case invalidReview, changed, unavailable, invalidPDF, encrypted, noText, noMatch, limit, notVisible

    var errorDescription: String? {
        switch self {
        case .invalidReview: "A current review for this PDF and search is required."
        case .changed: "The reviewed PDF changed during navigation."
        case .unavailable: "Choose an accessible local PDF."
        case .invalidPDF: "The reviewed file could not be read as a PDF."
        case .encrypted: "The PDF is encrypted."
        case .noText: "The PDF has no searchable text layer."
        case .noMatch: "The requested match could not be found in the PDF."
        case .limit: "The PDF search exceeded its size or time limit."
        case .notVisible: "The PDF window could not confirm the visible highlight."
        }
    }
}

struct PDFNavigationReview: Decodable, Sendable {
    static let maximumBytes = 32 * 1024 * 1024

    let path: String
    let stamp: LocalItemStamp
    let query: String
    let occurrence: Int
    let nativeSession: String
    let semantic: Bool?

    enum CodingKeys: String, CodingKey {
        case path, stamp, query, occurrence, semantic, nativeSession = "native_session"
    }

    static func authorize(
        _ request: Sage_Ipc_V2_AdapterRequest,
        payload: [String: Any],
        now: Int64
    ) throws -> (review: Self, digest: String, passage: PDFNavigationPassage?) {
        let grant = request.grant
        guard request.operation == "execute", request.hasGrant, !request.hasApplicationTarget, !request.hasBrowserTarget,
              request.expiresAtUnixMs > now, grant.expiresAtUnixMs > now,
              grant.policyVersion == 2, grant.domain == "native",
              Set(grant.operations) == ["observe", "control"], grant.operations.count == 2,
              validID(grant.runID), validID(grant.actionID), validID(grant.grantID), validID(grant.workerSession),
              LocalItemOpening.validDigest(grant.actionDigest),
              case .pdfNavigationReviewDigest(let approved)? = grant.resource,
              LocalItemOpening.validDigest(approved),
              payload["action"] as? [String: String] == ["type": "show_pdf_match"],
              let raw = payload["review_json"] as? String, raw.utf8.count <= 16_384,
              LocalItemOpening.digest(raw) == approved else { throw PDFNavigationError.invalidReview }
        let data = Data(raw.utf8)
        guard let object = try JSONSerialization.jsonObject(with: data) as? [String: Any],
              let review = try? JSONDecoder().decode(Self.self, from: data),
              review.nativeSession == grant.workerSession else { throw PDFNavigationError.invalidReview }
        try review.validate()
        var reviewKeys: Set<String> = ["path", "stamp", "query", "occurrence", "native_session"]
        var payloadKeys: Set<String> = ["action", "review_json"]
        let passage: PDFNavigationPassage?
        if review.semantic == true {
            reviewKeys.insert("semantic")
            payloadKeys.insert("semantic_passage")
            passage = try PDFNavigationPassage.decode(payload["semantic_passage"])
        } else {
            passage = nil
        }
        guard Set(object.keys) == reviewKeys, Set(payload.keys) == payloadKeys else { throw PDFNavigationError.invalidReview }
        return (review, approved, passage)
    }

    static func validID(_ value: String) -> Bool {
        UUID(uuidString: value)?.uuidString.lowercased() == value
            && value != "00000000-0000-0000-0000-000000000000"
    }

    func validate() throws {
        guard LocalItemOpening.validPath(path), (path as NSString).pathExtension.lowercased() == "pdf",
              !Self.isProtected(path), !stamp.directory, stamp.inode > 0,
              let bytes = stamp.file?.bytes, bytes > 0, bytes <= UInt64(Self.maximumBytes),
              !query.isEmpty, query.utf8.count <= 256, (1...100).contains(occurrence),
              semantic == nil || (semantic == true && occurrence == 1 && bytes <= 16 * 1024 * 1024),
              query.trimmingCharacters(in: .whitespacesAndNewlines) == query,
              !query.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains),
              Self.validID(nativeSession) else { throw PDFNavigationError.invalidReview }
    }

    func verifyCurrentFile() throws {
        guard (try? LocalItemStamp.inspect(path)) == stamp else { throw PDFNavigationError.changed }
    }

    func snapshot(deadline: Int64) throws -> Data {
        try validate()
        try Self.requireTime(deadline)
        try verifyCurrentFile()
        let components = path.split(separator: "/")
        let directories = O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC
        var parent = Darwin.open("/", directories)
        guard parent >= 0 else { throw PDFNavigationError.unavailable }
        defer { Darwin.close(parent) }
        for component in components.dropLast() {
            let child = Darwin.openat(parent, String(component), directories)
            guard child >= 0 else { throw PDFNavigationError.changed }
            Darwin.close(parent)
            parent = child
        }
        guard let name = components.last, let count = stamp.file?.bytes else {
            throw PDFNavigationError.invalidReview
        }
        var link = stat()
        guard fstatat(parent, String(name), &link, AT_SYMLINK_NOFOLLOW) == 0, matches(link) else {
            throw PDFNavigationError.changed
        }
        let file = Darwin.openat(parent, String(name), O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)
        guard file >= 0 else { throw PDFNavigationError.unavailable }
        defer { Darwin.close(file) }
        var actual = stat()
        guard fstat(file, &actual) == 0, matches(actual) else { throw PDFNavigationError.changed }
        var data = Data(count: Int(count))
        try data.withUnsafeMutableBytes { (buffer: UnsafeMutableRawBufferPointer) in
            guard let start = buffer.baseAddress else { throw PDFNavigationError.invalidReview }
            var cursor = 0
            while cursor < buffer.count {
                try Self.requireTime(deadline)
                let readCount = Darwin.read(file, start.advanced(by: cursor), min(65_536, buffer.count - cursor))
                if readCount < 0 && errno == EINTR { continue }
                guard readCount > 0 else { throw PDFNavigationError.changed }
                cursor += readCount
            }
        }
        guard fstat(file, &actual) == 0, matches(actual) else { throw PDFNavigationError.changed }
        try verifyCurrentFile()
        return data
    }

    private func matches(_ actual: stat) -> Bool {
        guard (actual.st_mode & S_IFMT) == S_IFREG, (actual.st_mode & 0o111) == 0,
              actual.st_nlink == 1, actual.st_size > 0, let file = stamp.file else { return false }
        return UInt64(bitPattern: Int64(actual.st_dev)) == stamp.device
            && actual.st_ino == stamp.inode
            && UInt32(actual.st_mode) == stamp.mode
            && UInt64(actual.st_size) == file.bytes
            && Int64(actual.st_mtimespec.tv_sec) == file.modifiedSeconds
            && Int64(actual.st_mtimespec.tv_nsec) == file.modifiedNanos
            && Int64(actual.st_ctimespec.tv_sec) == file.changedSeconds
            && Int64(actual.st_ctimespec.tv_nsec) == file.changedNanos
    }

    private static func isProtected(_ path: String) -> Bool {
        let components = path.lowercased().split(separator: "/")
        let privateNames: Set<String> = [".ssh", ".gnupg", ".aws", ".azure"]
        let joined = components.joined(separator: "/") + "/"
        return components.contains { privateNames.contains(String($0)) }
            || joined.contains("/.config/gcloud/")
            || joined.contains("/library/keychains/")
            || joined.contains("/library/application support/sage/")
    }

    static func now() -> Int64 { Int64(Date().timeIntervalSince1970 * 1000) }

    static func requireTime(_ deadline: Int64) throws {
        try Task.checkCancellation()
        guard now() < deadline else { throw PDFNavigationError.limit }
    }
}

struct PDFNavigationPassage: Decodable, Sendable {
    struct Passage: Decodable, Sendable {
        let page: Int
        let text: String
    }

    let passage: Passage
    let sourceSHA256: String

    enum CodingKeys: String, CodingKey {
        case passage, sourceSHA256 = "source_sha256"
    }

    static func decode(_ value: Any?) throws -> Self {
        guard let object = value as? [String: Any], Set(object.keys) == ["passage", "source_sha256"],
              let excerpt = object["passage"] as? [String: Any], Set(excerpt.keys) == ["page", "text"],
              let result = try? JSONDecoder().decode(Self.self, from: JSONSerialization.data(withJSONObject: object)),
              (1...PDFNavigationMatch.maximumPages).contains(result.passage.page),
              !result.passage.text.isEmpty, result.passage.text.utf8.count <= 256,
              result.passage.text.trimmingCharacters(in: .whitespacesAndNewlines) == result.passage.text,
              !result.passage.text.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains),
              LocalItemOpening.validDigest(result.sourceSHA256) else { throw PDFNavigationError.invalidReview }
        return result
    }
}

// PDFKit objects are built and used on one worker until it returns. Then the
// UI owns them exclusively. The worker never publishes the document mid-search.
struct PDFNavigationMatch: @unchecked Sendable {
    static let maximumPages = 1_000
    private static let maximumPageCharacters = 256 * 1024
    private static let maximumDocumentCharacters = 4 * 1024 * 1024
    private static let searchOptions: NSString.CompareOptions = [.caseInsensitive, .diacriticInsensitive]
    private static let locale = Locale(identifier: "en_US_POSIX")

    let document: PDFDocument
    let page: PDFPage
    let selection: PDFSelection
    let receipt: PDFNavigationSelection

    static func search(review: PDFNavigationReview, passage: PDFNavigationPassage? = nil, deadline: Int64) throws -> Self {
        guard (review.semantic == true) == (passage != nil) else { throw PDFNavigationError.invalidReview }
        let bytes = try review.snapshot(deadline: deadline)
        if let passage {
            let digest = SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
            guard digest == passage.sourceSHA256 else { throw PDFNavigationError.changed }
        }
        guard bytes.starts(with: Data("%PDF-".utf8)), let document = PDFDocument(data: bytes) else {
            throw PDFNavigationError.invalidPDF
        }
        guard !document.isEncrypted, !document.isLocked else { throw PDFNavigationError.encrypted }
        guard (1...maximumPages).contains(document.pageCount) else { throw PDFNavigationError.limit }
        let phrase = passage?.passage.text ?? review.query
        let tokens = phrase.split(whereSeparator: \.isWhitespace).map(String.init)
        guard let first = tokens.first else { throw PDFNavigationError.invalidReview }
        let pages: Range<Int>
        if let page = passage?.passage.page {
            guard (1...document.pageCount).contains(page) else { throw PDFNavigationError.noMatch }
            pages = (page - 1)..<page
        } else {
            pages = 0..<document.pageCount
        }
        var matches = 0
        var searchable = false
        var totalCharacters = 0
        for index in pages {
            try PDFNavigationReview.requireTime(deadline)
            guard let page = document.page(at: index) else { throw PDFNavigationError.invalidPDF }
            let pageCharacters = page.numberOfCharacters
            guard pageCharacters <= maximumPageCharacters else { throw PDFNavigationError.limit }
            guard let pageText = page.string, pageText.contains(where: { !$0.isWhitespace }) else { continue }
            let text = pageText as NSString
            totalCharacters += text.length
            guard text.length <= maximumPageCharacters, totalCharacters <= maximumDocumentCharacters else {
                throw PDFNavigationError.limit
            }
            searchable = true
            var cursor = 0
            while cursor < text.length {
                try PDFNavigationReview.requireTime(deadline)
                let firstRange = text.range(of: first, options: searchOptions,
                                            range: NSRange(location: cursor, length: text.length - cursor), locale: locale)
                guard firstRange.location != NSNotFound, firstRange.length > 0 else { break }
                cursor = NSMaxRange(firstRange)
                guard let range = phraseRange(in: text, beginning: firstRange, remaining: tokens.dropFirst()) else { continue }
                cursor = NSMaxRange(range)
                matches += 1
                if matches == review.occurrence {
                    guard NSMaxRange(range) <= pageCharacters,
                          let selection = page.selection(for: range),
                          let receipt = PDFNavigationSelection.read(document: document, page: page, selection: selection),
                          receipt.page == index + 1,
                          let selected = selection.string,
                          normalized(selected).compare(normalized(phrase), options: searchOptions, locale: locale) == .orderedSame else {
                        throw PDFNavigationError.invalidPDF
                    }
                    try review.verifyCurrentFile()
                    try PDFNavigationReview.requireTime(deadline)
                    return Self(document: document, page: page, selection: selection, receipt: receipt)
                }
            }
        }
        throw searchable ? PDFNavigationError.noMatch : PDFNavigationError.noText
    }

    private static func normalized(_ text: String) -> String {
        text.split(whereSeparator: \.isWhitespace).joined(separator: " ")
    }

    private static func phraseRange(in text: NSString, beginning: NSRange, remaining: ArraySlice<String>) -> NSRange? {
        var end = NSMaxRange(beginning)
        for token in remaining {
            let delimiter = end
            while end < text.length, let scalar = Unicode.Scalar(text.character(at: end)),
                  CharacterSet.whitespacesAndNewlines.contains(scalar) {
                end += 1
            }
            guard end > delimiter && end < text.length else { return nil }
            let next = text.range(of: token, options: [.anchored, .caseInsensitive, .diacriticInsensitive],
                                  range: NSRange(location: end, length: text.length - end), locale: locale)
            guard next.location == end, next.length > 0 else { return nil }
            end = NSMaxRange(next)
        }
        return NSRange(location: beginning.location, length: end - beginning.location)
    }
}

struct PDFNavigationSelection: Equatable, Sendable {
    let page: Int
    let sha256: String

    static func read(document: PDFDocument, page: PDFPage, selection: PDFSelection) -> Self? {
        guard selection.pages.count == 1, selection.pages.first === page, page.document === document,
              let text = selection.string, !text.isEmpty, text.utf8.count <= 16_384 else { return nil }
        let index = document.index(for: page)
        guard (0..<document.pageCount).contains(index) else { return nil }
        let bounds = selection.bounds(for: page)
        let visibleArea = page.bounds(for: .cropBox)
        guard bounds.width > 0, bounds.height > 0,
              [bounds.minX, bounds.minY, bounds.width, bounds.height].allSatisfy(\.isFinite),
              visibleArea.intersects(bounds) else { return nil }
        let count = selection.numberOfTextRanges(on: page)
        guard (1...64).contains(count) else { return nil }
        let ranges = (0..<count).map { selection.range(at: $0, on: page) }
        guard ranges.allSatisfy({ $0.location != NSNotFound && $0.length > 0 }) else { return nil }
        let fingerprint = [
            String(index),
            ranges.map { "\($0.location):\($0.length)" }.joined(separator: ","),
            [bounds.minX, bounds.minY, bounds.width, bounds.height]
                .map { String(Double($0).bitPattern) }.joined(separator: ","),
            text,
        ].joined(separator: "\u{1f}")
        return Self(page: index + 1, sha256: LocalItemOpening.digest(fingerprint))
    }
}

@MainActor
final class PDFNavigationController: NSObject, NSWindowDelegate, PDFViewDelegate {
    nonisolated static let feature = "pdf_navigation_v1"
    nonisolated static let passageFeature = "pdf_passage_navigation_v1"

    private struct Binding {
        let id: String
        let digest: String
        let review: PDFNavigationReview
        let document: PDFDocument
        let receipt: PDFNavigationSelection
        let window: NSWindow
        let viewer: PDFView

        func response(observed: Bool) -> [String: Any] {
            var result: [String: Any] = [
                "review_digest": digest,
                "view_id": id,
                "page": receipt.page,
                "match_sha256": receipt.sha256,
            ]
            if observed {
                result["visible"] = true
                result["highlighted"] = true
            }
            return result
        }
    }

    private var current: Binding?
    private var usedGrants: [String: Int64] = [:]
    private var searching = false
    private let highlight = NSColor(calibratedRed: 1, green: 0.78, blue: 0.21, alpha: 0.64)

    func execute(
        request: Sage_Ipc_V2_AdapterRequest,
        payload: [String: Any],
        willDispatch: () -> Void
    ) async throws -> [String: Any] {
        let now = PDFNavigationReview.now()
        let (review, digest, passage) = try PDFNavigationReview.authorize(request, payload: payload, now: now)
        let grant = request.grant
        usedGrants = usedGrants.filter { $0.value > now }
        guard !searching, usedGrants.count < 256, usedGrants[grant.grantID] == nil else {
            throw PDFNavigationError.invalidReview
        }
        usedGrants[grant.grantID] = grant.expiresAtUnixMs
        let deadline = min(request.expiresAtUnixMs, grant.expiresAtUnixMs)
        searching = true
        defer { searching = false }
        let worker = Task.detached(priority: .userInitiated) {
            try PDFNavigationMatch.search(review: review, passage: passage, deadline: deadline)
        }
        let prepared = try await withTaskCancellationHandler {
            try await worker.value
        } onCancel: {
            worker.cancel()
        }
        try PDFNavigationReview.requireTime(deadline)

        let view = PDFView(frame: NSRect(x: 0, y: 0, width: 800, height: 750))
        view.delegate = self
        view.displayMode = .singlePage
        view.displayBox = .cropBox
        view.autoScales = true
        view.document = prepared.document
        prepared.selection.color = highlight
        view.highlightedSelections = [prepared.selection]
        try PDFNavigationReview.requireTime(deadline)

        let window = NSWindow(contentRect: view.frame, styleMask: [.titled, .closable, .resizable, .miniaturizable],
                              backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        window.delegate = self
        window.title = (review.path as NSString).lastPathComponent
        window.subtitle = "Page \(prepared.receipt.page) of \(prepared.document.pageCount)"
        window.contentView = view
        window.center()
        view.layoutDocumentView()
        view.go(to: prepared.selection)
        try PDFNavigationReview.requireTime(deadline)
        let binding = Binding(id: UUID().uuidString.lowercased(), digest: digest, review: review, document: prepared.document,
                              receipt: prepared.receipt, window: window, viewer: view)
        let previous = current?.window
        willDispatch()
        current = binding
        window.makeKeyAndOrderFront(nil)
        NSApp.activate()
        previous?.close()
        return binding.response(observed: false)
    }

    func observe(
        request: Sage_Ipc_V2_AdapterRequest,
        payload: [String: Any]
    ) async throws -> [String: Any] {
        guard request.operation == "observe_pdf_navigation", !request.hasGrant, !request.hasApplicationTarget,
              !request.hasBrowserTarget, Set(payload.keys) == ["review_digest", "view_id"],
              let id = payload["view_id"] as? String, let digest = payload["review_digest"] as? String,
              let binding = current, binding.id == id, binding.digest == digest else { throw PDFNavigationError.notVisible }
        let review = binding.review
        let worker = Task.detached { try review.verifyCurrentFile() }
        try await withTaskCancellationHandler {
            try await worker.value
        } onCancel: {
            worker.cancel()
        }
        let deadline = min(request.expiresAtUnixMs, PDFNavigationReview.now() + 2_000)
        repeat {
            try PDFNavigationReview.requireTime(deadline)
            guard current?.id == id, binding.viewer.document === binding.document else {
                throw PDFNavigationError.notVisible
            }
            if visibleMatch(in: binding) { return binding.response(observed: true) }
            try await Task.sleep(for: .milliseconds(30))
        } while PDFNavigationReview.now() < deadline
        throw PDFNavigationError.notVisible
    }

    func currentPDFPath() -> String? {
        guard let current, frontmostPDF(current), current.viewer.document === current.document else { return nil }
        return current.review.path
    }

    private func visibleMatch(in binding: Binding) -> Bool {
        let view = binding.viewer
        guard frontmostPDF(binding),
              let page = view.currentPage, view.visiblePages.contains(where: { $0 === page }),
              let selections = view.highlightedSelections, selections.count == 1,
              let selection = selections.first, selection.color == highlight,
              PDFNavigationSelection.read(document: binding.document, page: page, selection: selection) == binding.receipt else {
            return false
        }
        let highlightBounds = view.convert(selection.bounds(for: page), from: page)
        return view.visibleRect.intersects(highlightBounds)
    }

    private func frontmostPDF(_ binding: Binding) -> Bool {
        NSApp.isActive && binding.window.isKeyWindow && binding.window.isVisible
            && binding.window.occlusionState.contains(.visible) && !binding.window.isMiniaturized
            && binding.window.attachedSheet == nil && binding.viewer.window === binding.window
    }

    func windowWillClose(_ notification: Notification) {
        if let window = notification.object as? NSWindow, current?.window === window {
            current = nil
        }
    }

    // Links in a document do not inherit the authority of this local review.
    nonisolated func pdfViewWillClick(onLink sender: PDFView, with url: URL) {}
    nonisolated func pdfViewOpenPDF(_ sender: PDFView, forRemoteGoTo action: PDFActionRemoteGoTo) {}
}
