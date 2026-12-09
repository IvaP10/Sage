import Foundation

/// Transcribes one expression. Recognition and ambiguity checks operate on
/// bounded lines and never evaluate the source as code.
enum ScreenFormula {
    static let feature = "screen_formula_context_v1"

    enum Scope: String, Sendable {
        case selection, current
    }

    enum Source: String, Sendable {
        case selection
        case visibleText = "visible_text"
        case screenOCR = "screen_ocr"
    }

    enum Refusal: String, Error, Sendable {
        case noFormula = "no_formula"
        case noSelection = "no_selection"
        case ambiguous, uncertain
        case accessUnavailable = "access_unavailable"
        case excluded, protected, changed

        var json: [String: Any] { ["status": "unavailable", "reason": rawValue] }
    }

    struct Evidence: Equatable, Sendable {
        let expression: String
        let definition: String?

        func json(source: Source, processID: pid_t) -> [String: Any] {
            var result: [String: Any] = [
                "status": "found",
                "source": source.rawValue,
                "formula": expression,
                "process_id": processID,
                "observed_at_unix_ms": Int64(Date().timeIntervalSince1970 * 1_000),
            ]
            if let definition { result["definition"] = definition }
            return result
        }
    }

    static let maximumVisibleUnits = 2_400
    static let maximumSelectionBytes = 2_400
    private static let confidence = 0.78
    private static let operators: Set<Character> = Set("+−*/^±×÷·∑∏√∛∫∂∇≡⁰¹²³⁴⁵⁶⁷⁸⁹")
    private static let relations: Set<Character> = Set("=<>≤≥≠≈≃∝")
    private static let allowedPunctuation = CharacterSet(charactersIn: " _.,:;+-−*/^%±×÷·=<>≤≥≠≈≃∝∑∏√∛∫∂∇≡∞°′″'\"()[]{}\\$|!⁰¹²³⁴⁵⁶⁷⁸⁹₀₁₂₃₄₅₆₇₈₉")
    private static let allowedScalars = CharacterSet.letters.union(.decimalDigits)
        .union(.nonBaseCharacters).union(allowedPunctuation)
    private static let identifier = #"^[\p{L}\p{N}\p{M}_\\{}⁰¹²³⁴⁵⁶⁷⁸⁹₀₁₂₃₄₅₆₇₈₉]+(?:\s*\([\p{L}\p{N}\p{M}_+,\s.-]+\))?$"#
    private static let prose = #"\p{L}{2,}\s+\p{L}{2,}"#
    private static let subtraction = #"(?:\p{L}|\p{N})[ \t]+-[ \t]+(?:\p{L}|\p{N})"#
    private static let latex = #"\\(?:frac|dfrac|tfrac|sqrt|sum|prod|int|lim|log|sin|cos|tan)\b"#
    private static let mathematicalFunction = #"^(?:sin|cos|tan|asin|acos|atan|log|ln|exp|min|max|abs|sqrt)\s*\("#
    private static let markup = try? NSRegularExpression(
        pattern: #"\\\(.+?\\\)|\\\[.+?\\\]|\$\$[^$]+\$\$|(?<!\$)\$[^$]+\$(?!\$)"#
    )

    static func fromText(_ text: String) throws -> Evidence? {
        let lines = text.split(omittingEmptySubsequences: false, whereSeparator: \.isNewline).map(cleaned)
        var evidence: Evidence?
        for (index, line) in lines.enumerated() {
            let candidates = expressions(in: line)
            if candidates.isEmpty { continue }
            guard evidence == nil, candidates.count == 1, let expression = candidates.first else {
                throw Refusal.ambiguous
            }
            let next = index + 1
            evidence = Evidence(expression: expression,
                                definition: next < lines.count ? visibleDefinition(lines[next]) : nil)
        }
        return evidence
    }

    static func completeVisibleLines(_ value: String, startsAtLineBoundary: Bool,
                                     endsAtLineBoundary: Bool) -> String {
        var text = value[...]
        if !startsAtLineBoundary {
            guard let boundary = text.firstIndex(where: \.isNewline) else { return "" }
            text = text[text.index(after: boundary)...]
        }
        if !endsAtLineBoundary {
            guard let boundary = text.lastIndex(where: \.isNewline) else { return "" }
            text = text[..<boundary]
        }
        return String(text)
    }

    static func fromRecognition(_ capture: ScreenTextCapture) throws -> Evidence? {
        guard capture.available, !capture.truncated else { throw Refusal.uncertain }
        let candidates = capture.regions.indices.filter { isExpression(cleaned(capture.regions[$0].text)) }
        guard candidates.count <= 1 else { throw Refusal.ambiguous }
        guard let index = candidates.first else { return nil }
        let formula = capture.regions[index]
        guard formula.confidence >= confidence else { throw Refusal.uncertain }
        // A short fragment touching this line can belong to a stacked fraction
        // or a superscript that OCR put on a separate line.
        for (otherIndex, other) in capture.regions.enumerated() where otherIndex != index {
            let fragment = cleaned(other.text)
            if fragment.count <= 8, !fragment.contains(where: \.isWhitespace),
               fragment.unicodeScalars.allSatisfy(allowedScalars.contains),
               adjacent(other, formula) || adjacent(formula, other) {
                throw Refusal.uncertain
            }
        }
        let next = capture.regions.index(after: index)
        let definition = next < capture.regions.endIndex
            && capture.regions[next].confidence >= confidence
            && adjacent(capture.regions[next], formula)
            ? visibleDefinition(cleaned(capture.regions[next].text)) : nil
        return Evidence(expression: cleaned(formula.text), definition: definition)
    }

    private static func adjacent(_ below: ScreenTextRegion, _ above: ScreenTextRegion) -> Bool {
        let gap = above.y - (below.y + below.height)
        let aligned = abs(above.x - below.x) <= 0.025
            || min(above.x + above.width, below.x + below.width) > max(above.x, below.x)
        return (-0.004...max(0.016, 1.4 * above.height)).contains(gap) && aligned
    }

    private static func isExpression(_ original: String) -> Bool {
        guard (1...384).contains(original.utf8.count),
              original.unicodeScalars.allSatisfy(allowedScalars.contains) else { return false }
        let value = unwrapped(original)
        guard value.unicodeScalars.contains(where: CharacterSet.alphanumerics.contains),
              balanced(value) else { return false }
        // Spreadsheet formulas start with an equals sign. A blank right-hand
        // side and a line of prose fail the same checks as other expressions.
        if let index = value.firstIndex(where: relations.contains) {
            let lhs = String(value[..<index]).trimmingCharacters(in: .whitespaces)
            let relation = value[index]
            let rhs = value[value.index(after: index)...].trimmingCharacters(in: .whitespaces)
            let validLeft = !lhs.isEmpty && (lhs.range(of: identifier, options: .regularExpression) != nil
                || (lhs.contains(where: operators.contains) && !containsProse(lhs)))
            return (validLeft || (lhs.isEmpty && relation == "="))
                && validOperand(rhs) && !containsProse(rhs)
        }
        guard validOperand(value), !containsProse(value) else { return false }
        if value.contains(where: operators.contains) {
            // A bare numeric slash also occurs in dates, dimensions and
            // page numbering. A visibly spaced division or a variable gives
            // evidence that the slash is part of an expression.
            if value.allSatisfy({ $0.isNumber || $0 == "/" || $0 == "." }) { return false }
            return true
        }
        return [subtraction, latex, mathematicalFunction].contains {
            value.range(of: $0, options: .regularExpression) != nil
        }
    }

    private static func expressions(in line: String) -> [String] {
        if isExpression(line) { return [line] }
        guard let markup else { return [] }
        return markup.matches(in: line, range: NSRange(line.startIndex..., in: line))
            .compactMap { Range($0.range, in: line).map { String(line[$0]) } }
            .filter(isExpression)
    }

    private static func validOperand(_ value: String) -> Bool {
        guard let last = value.last,
              value.unicodeScalars.contains(where: CharacterSet.alphanumerics.contains) else { return false }
        return last.isLetter || last.isNumber || ")]}!%°∞|".contains(last)
    }

    private static func containsProse(_ value: String) -> Bool {
        value.range(of: prose, options: .regularExpression) != nil
    }

    private static func balanced(_ value: String) -> Bool {
        var endings: [Character] = []
        var quoted = false
        for character in value {
            if character == "\"" { quoted.toggle() }
            if quoted { continue }
            switch character {
            case "(": endings.append(")")
            case "[": endings.append("]")
            case "{": endings.append("}")
            case ")", "]", "}":
                guard endings.popLast() == character else { return false }
            default: break
            }
        }
        return !quoted && endings.isEmpty
    }

    private static func unwrapped(_ value: String) -> String {
        for (prefix, suffix) in [("$$", "$$"), ("$", "$"), ("\\(", "\\)"), ("\\[", "\\]")] {
            if value.count > prefix.count + suffix.count, value.hasPrefix(prefix), value.hasSuffix(suffix) {
                return value.dropFirst(prefix.count).dropLast(suffix.count).trimmingCharacters(in: .whitespaces)
            }
        }
        return value
    }

    private static func cleaned<S: StringProtocol>(_ value: S) -> String {
        value.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private static func visibleDefinition(_ value: String) -> String? {
        guard (1...256).contains(value.utf8.count), value.lowercased().hasPrefix("where "),
              !value.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else { return nil }
        return value
    }
}
