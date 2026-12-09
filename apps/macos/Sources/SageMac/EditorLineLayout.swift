import ApplicationServices
import CryptoKit
import Foundation

/// Two measured glyphs on one complete logical line. The journal retains
/// coordinates relative to the editor and a per-review text digest.
struct EditorLineWitness: Codable, Equatable, Sendable {
    let lineSHA256: String
    let viewportWidth: Int
    let viewportHeight: Int
    let firstX: Int
    let firstY: Int
    let lastX: Int
    let lastY: Int
    let glyphHeight: Int

    enum CodingKeys: String, CodingKey {
        case lineSHA256 = "line_sha256", viewportWidth = "viewport_width", viewportHeight = "viewport_height"
        case firstX = "first_x", firstY = "first_y", lastX = "last_x", lastY = "last_y", glyphHeight = "glyph_height"
    }

    /// Distances use tenths of a point so Core can reproduce the test using
    /// integer arithmetic and independently reject mismatched layout evidence.
    static func measure(lineSHA256: String, viewport: CGRect, first: CGRect, last: CGRect) -> Self? {
        guard [viewport, first, last].allSatisfy({ rect in
            [rect.minX, rect.minY, rect.width, rect.height].allSatisfy { $0.isFinite && abs($0) < 1_000_000 }
                && rect.width > 0 && rect.height > 0
        }) else { return nil }
        func tenths(_ number: CGFloat) -> Int { Int((number * 10).rounded()) }
        let witness = Self(
            lineSHA256: lineSHA256,
            viewportWidth: tenths(viewport.width), viewportHeight: tenths(viewport.height),
            firstX: tenths(first.midX - viewport.minX), firstY: tenths(first.midY - viewport.minY),
            lastX: tenths(last.midX - viewport.minX), lastY: tenths(last.midY - viewport.minY),
            glyphHeight: tenths(min(first.height, last.height))
        )
        return witness.wraps == nil ? nil : witness
    }

    var wraps: Bool? {
        guard (100...200_000).contains(viewportWidth), (100...200_000).contains(viewportHeight),
              (20...5_120).contains(glyphHeight), (0...viewportWidth).contains(firstX),
              (0...viewportHeight).contains(firstY), (0...viewportHeight).contains(lastY),
              (-2_000_000...2_000_000).contains(lastX) else { return nil }
        let rowDelta = lastY - firstY
        if rowDelta * 2 >= glyphHeight, (0...viewportWidth).contains(lastX) {
            return true
        }
        if abs(rowDelta) <= max(8, glyphHeight / 5), abs(lastX - firstX) >= max(80, glyphHeight) {
            return false
        }
        return nil
    }

    func matchesScope(_ earlier: Self) -> Bool {
        lineSHA256 == earlier.lineSHA256 && abs(viewportWidth - earlier.viewportWidth) <= 10
            && abs(viewportHeight - earlier.viewportHeight) <= 10
            && abs(glyphHeight - earlier.glyphHeight) * 5 <= earlier.glyphHeight
    }
}

enum EditorLineLayout {
    struct Sample: Sendable {
        let line: NSRange
        let first: NSRange
        let last: NSRange
        let salt: UUID

        func digest(_ text: String) -> String {
            let bytes = Data((salt.uuidString + "\n" + text).utf8)
            return SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()
        }
    }

    /// The segment can begin or end inside a line. Only complete logical
    /// lines qualify, and leading/trailing whitespace is never a glyph anchor.
    static func candidates(in segment: String, start: Int, documentLength: Int, salt: UUID) -> [Sample] {
        let text = segment as NSString
        guard start >= 0, (1...4_096).contains(text.length), start <= documentLength - text.length else { return [] }
        let letters = CharacterSet.whitespacesAndNewlines.inverted
        var samples: [Sample] = []
        text.enumerateSubstrings(in: NSRange(location: 0, length: text.length), options: [.byLines]) { line, range, enclosing, _ in
            guard let line, (40...2_048).contains(range.length),
                  range.location > 0 || start == 0,
                  NSMaxRange(range) < NSMaxRange(enclosing) || start + NSMaxRange(range) == documentLength else { return }
            let local = line as NSString
            let first = local.rangeOfCharacter(from: letters)
            let last = local.rangeOfCharacter(from: letters, options: .backwards)
            guard first.location != NSNotFound, last.location != NSNotFound, last.location - first.location >= 32 else { return }
            let offset = start + range.location
            func absolute(_ index: Int) -> NSRange {
                let glyph = local.rangeOfComposedCharacterSequence(at: index)
                return NSRange(location: offset + glyph.location, length: glyph.length)
            }
            samples.append(Sample(line: NSRange(location: offset, length: range.length),
                                  first: absolute(first.location), last: absolute(last.location), salt: salt))
        }
        return Array(samples.sorted { $0.line.length > $1.line.length }.prefix(8))
    }

    static func sample(_ editor: AXUIElement, window: AXUIElement, matching wraps: Bool, salt: UUID) -> (Sample, EditorLineWitness)? {
        guard let total = (attribute(editor, kAXNumberOfCharactersAttribute) as? NSNumber)?.intValue,
              (40...16_777_216).contains(total),
              let visible = range(attribute(editor, kAXVisibleCharacterRangeAttribute)), visible.location < total else { return nil }
        let start = max(0, visible.location - 256)
        let end = min(total, start + 4_096, NSMaxRange(visible) + 1_024)
        guard let segment = text(editor, in: NSRange(location: start, length: end - start)) else { return nil }
        for candidate in candidates(in: segment, start: start, documentLength: total, salt: salt) {
            if let evidence = observe(candidate, editor: editor, window: window), evidence.wraps == wraps {
                return (candidate, evidence)
            }
        }
        return nil
    }

    static func observe(_ sample: Sample, editor: AXUIElement, window: AXUIElement) -> EditorLineWitness? {
        guard let source = text(editor, in: sample.line), !source.unicodeScalars.contains(where: CharacterSet.newlines.contains),
              let editorFrame = frame(editor), let windowFrame = frame(window),
              let first = bounds(editor, in: sample.first), let last = bounds(editor, in: sample.last) else { return nil }
        let viewport = editorFrame.intersection(windowFrame)
        return EditorLineWitness.measure(lineSHA256: sample.digest(source), viewport: viewport, first: first, last: last)
    }

    private static func frame(_ element: AXUIElement) -> CGRect? {
        guard let rawPoint = attribute(element, kAXPositionAttribute), CFGetTypeID(rawPoint) == AXValueGetTypeID(),
              let rawSize = attribute(element, kAXSizeAttribute), CFGetTypeID(rawSize) == AXValueGetTypeID() else { return nil }
        var point = CGPoint.zero
        var size = CGSize.zero
        guard AXValueGetValue(rawPoint as! AXValue, .cgPoint, &point), AXValueGetValue(rawSize as! AXValue, .cgSize, &size) else { return nil }
        return CGRect(origin: point, size: size)
    }

    private static func bounds(_ editor: AXUIElement, in range: NSRange) -> CGRect? {
        guard let raw = parameter(editor, kAXBoundsForRangeParameterizedAttribute, range), CFGetTypeID(raw) == AXValueGetTypeID() else { return nil }
        var rect = CGRect.zero
        return AXValueGetValue(raw as! AXValue, .cgRect, &rect) ? rect : nil
    }

    private static func text(_ editor: AXUIElement, in range: NSRange) -> String? {
        guard (1...4_096).contains(range.length),
              let value = parameter(editor, kAXStringForRangeParameterizedAttribute, range) as? String,
              value.utf16.count == range.length else { return nil }
        return value
    }

    private static func range(_ raw: CFTypeRef?) -> NSRange? {
        guard let raw, CFGetTypeID(raw) == AXValueGetTypeID() else { return nil }
        var value = CFRange()
        guard AXValueGetValue(raw as! AXValue, .cfRange, &value),
              (0...16_777_216).contains(value.location),
              (0...(16_777_216 - value.location)).contains(value.length) else { return nil }
        return NSRange(location: value.location, length: value.length)
    }

    private static func parameter(_ editor: AXUIElement, _ name: String, _ range: NSRange) -> CFTypeRef? {
        guard !Task.isCancelled else { return nil }
        var source = CFRange(location: range.location, length: range.length)
        guard let parameter = AXValueCreate(.cfRange, &source) else { return nil }
        var result: CFTypeRef?
        return AXUIElementCopyParameterizedAttributeValue(editor, name as CFString, parameter, &result) == .success ? result : nil
    }

    private static func attribute(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
        guard !Task.isCancelled else { return nil }
        var result: CFTypeRef?
        return AXUIElementCopyAttributeValue(element, name as CFString, &result) == .success ? result : nil
    }
}
