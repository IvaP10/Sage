// Compile with ScreenFormula.swift and ScreenTextOCR.swift. The smoke test
// reads synthetic text or an image file without querying the desktop.
import CoreGraphics
import Foundation
import ImageIO

@main
struct ScreenFormulaSmoke {
    static func main() {
        do {
            try run()
        } catch {
            FileHandle.standardError.write(Data("Formula check failed: \(error)\n".utf8))
            exit(1)
        }
    }

    static func run() throws {
        let arguments = Array(CommandLine.arguments.dropFirst())
        if arguments.isEmpty {
            try checkReader()
            print("Formula text, viewport clipping, ambiguity, and OCR confidence checks passed.")
            return
        }
        guard arguments.count == 2, let source = ScreenFormula.Source(rawValue: arguments[0]) else {
            throw ScreenFormula.Refusal.uncertain
        }
        let url = URL(fileURLWithPath: arguments[1])
        let evidence: ScreenFormula.Evidence?
        switch source {
        case .screenOCR:
            guard let file = CGImageSourceCreateWithURL(url as CFURL, nil),
                  let image = CGImageSourceCreateImageAtIndex(file, 0, nil) else {
                throw ScreenFormula.Refusal.uncertain
            }
            evidence = try ScreenTextOCR.formula(in: image)
            let repeated = try ScreenTextOCR.formula(in: image)
            try require(repeated == evidence, "OCR changed across repeated image reads")
        case .selection, .visibleText:
            evidence = try ScreenFormula.fromText(String(contentsOf: url, encoding: .utf8))
        }
        guard let evidence else { throw ScreenFormula.Refusal.noFormula }
        let response = try JSONSerialization.data(withJSONObject: evidence.json(source: source, processID: getpid()))
        print(String(decoding: response, as: UTF8.self))
    }

    static func checkReader() throws {
        for text in ["Q = C × V", "r²", "\\(\\frac{12}{z}\\)", "=SUM(B2:B8)", "7 - 4", "f(x) = x^2 + 1"] {
            let found = try ScreenFormula.fromText(text)
            try require(found?.expression == text, "Missed expression: \(text)")
        }
        for text in ["2026/11/21", "Displayed words", "x =", "v = (a + b]", "x = read the full window"] {
            let found = try ScreenFormula.fromText(text)
            try require(found == nil, "Misidentified expression: \(text)")
        }
        let selection = try ScreenFormula.fromText("P = I * V\nWhere I is current and V is voltage.\nUnrelated text.")
        try require(selection?.definition == "Where I is current and V is voltage.", "Lost the adjacent definition")
        let inline = try ScreenFormula.fromText("The rate follows $r = d/t$ during the interval.")
        try require(inline?.expression == "$r = d/t$", "Missed a delimited inline formula")
        let visible = ScreenFormula.completeVisibleLines(
            "x = 4\nV = I * R\nz = 3", startsAtLineBoundary: false, endsAtLineBoundary: false
        )
        try require(visible == "V = I * R", "Clipped viewport boundaries were retained")
        let viewportMatch = try ScreenFormula.fromText(visible)
        try require(viewportMatch?.expression == "V = I * R", "Missed a formula inside the viewport")
        try rejection(.ambiguous) { _ = try ScreenFormula.fromText("x = 2\ny = 3") }
        try rejection(.uncertain) { _ = try ScreenFormula.fromRecognition(fixture(confidence: 0.55)) }
        try rejection(.uncertain) { _ = try ScreenFormula.fromRecognition(fixture(confidence: 0.96, truncated: true)) }
        let match = try ScreenFormula.fromRecognition(fixture(confidence: 0.96))
        try require(match?.expression == "y = 3 * x + 2", "Lost a clear OCR expression")
        var splitFormula = fixture(confidence: 0.98)
        splitFormula.regions.append(
            ScreenTextRegion(text: "z", confidence: 0.94, x: 0.2, y: 0.16, width: 0.06, height: 0.03)
        )
        try rejection(.uncertain) { _ = try ScreenFormula.fromRecognition(splitFormula) }
    }

    static func fixture(confidence: Double, truncated: Bool = false) -> ScreenTextCapture {
        let equation = "y = 3 * x + 2"
        return ScreenTextCapture(
            available: true, text: equation,
            regions: [ScreenTextRegion(text: equation, confidence: confidence, x: 0.2, y: 0.2, width: 0.6, height: 0.03)],
            truncated: truncated, reason: nil
        )
    }

    static func rejection(_ expected: ScreenFormula.Refusal, _ read: () throws -> Void) throws {
        do {
            try read()
        } catch let error as ScreenFormula.Refusal {
            try require(error == expected, "Expected \(expected.rawValue), got \(error.rawValue)")
            return
        }
        throw Failure(message: "Expected formula reading to end with \(expected.rawValue)")
    }

    struct Failure: Error, CustomStringConvertible {
        let message: String
        var description: String { message }
    }

    static func require(_ condition: Bool, _ message: String) throws {
        guard condition else { throw Failure(message: message) }
    }
}
