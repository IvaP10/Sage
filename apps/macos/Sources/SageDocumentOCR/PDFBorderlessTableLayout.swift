import Foundation

// Positions use the same top-left raster coordinates as ruled grids.
struct PDFTableText {
    let rect: CGRect
    let text: String
    var emphasized = false
}

struct PDFBorderlessTableLayout {
    struct Table {
        let rows: [[PDFTableText]]
        let bounds: CGRect
        let scalarColumns: Set<Int>
    }

    let tables: [Table]
    let needsReview: Bool

    private struct Row {
        let center: CGFloat
        let scale: CGFloat
        let fields: [PDFTableText]
    }

    private struct Column {
        let bounds: CGRect
        let alignments: [ClosedRange<CGFloat>]

        init(_ field: PDFTableText) {
            bounds = field.rect
            alignments = Self.edges(field.rect).map { $0...$0 }
        }

        private init(bounds: CGRect, alignments: [ClosedRange<CGFloat>]) {
            self.bounds = bounds
            self.alignments = alignments
        }

        func including(_ field: PDFTableText, tolerance: CGFloat) -> Self? {
            let updated = zip(alignments, Self.edges(field.rect)).map { range, value in
                min(range.lowerBound, value)...max(range.upperBound, value)
            }
            guard updated.contains(where: { $0.upperBound - $0.lowerBound <= tolerance }) else { return nil }
            return Self(bounds: bounds.union(field.rect), alignments: updated)
        }

        private static func edges(_ rect: CGRect) -> [CGFloat] {
            [rect.minX, rect.midX, rect.maxX]
        }
    }

    static func detect(_ words: [PDFTableText], excluding occupied: [CGRect]) -> Self {
        let available = words.filter { word in
            !occupied.contains(where: { $0.intersects(word.rect) })
        }
        let rows = groupByRow(available)
        var tables: [Table] = []
        var needsReview = false
        var first = 0
        var unclaimed = 0
        while first + 1 < rows.count {
            let anchor = rows[first]
            guard (2...64).contains(anchor.fields.count) else {
                first += 1
                continue
            }
            var columns = anchor.fields.map(Column.init)
            var end = first + 1
            let pitch = rows[end].center - anchor.center
            while end < rows.count {
                let row = rows[end]
                let step = row.center - rows[end - 1].center
                guard (anchor.scale * 1.15...anchor.scale * 4.5).contains(step),
                      abs(step - pitch) <= max(anchor.scale * 0.65, pitch * 0.30),
                      row.fields.count == columns.count else { break }
                let widened = zip(columns, row.fields).compactMap {
                    $0.including($1, tolerance: max(3, anchor.scale * 0.45))
                }
                guard widened.count == columns.count, hasGutters(widened, scale: anchor.scale) else { break }
                columns = widened
                end += 1
            }
            guard end - first >= 2 else {
                first += 1
                continue
            }

            var start = first
            if first > unclaimed {
                let header = rows[first - 1]
                let gap = anchor.center - header.center
                let extended = zip(columns, header.fields).map { column, field in
                    column.bounds.union(field.rect)
                }
                if header.fields.count == columns.count, header.fields.allSatisfy(shortLabel),
                   (anchor.scale...pitch * 1.55).contains(gap),
                   zip(columns, header.fields).allSatisfy({ column, field in
                       field.rect.minX < column.bounds.maxX + anchor.scale
                           && field.rect.maxX > column.bounds.minX - anchor.scale
                   }),
                   zip(extended, extended.dropFirst()).allSatisfy({ left, right in
                       right.minX - left.maxX >= anchor.scale * 0.65
                   }) {
                    start -= 1
                }
            }

            let candidate = rows[start..<end]
            let measures = scalarColumns(in: candidate)
            if candidate.count <= 128, !measures.isEmpty || hasDistinctHeading(candidate) {
                let values = candidate.map(\.fields)
                let bounds = values.joined().reduce(CGRect.null) { $0.union($1.rect) }
                tables.append(Table(rows: values, bounds: bounds, scalarColumns: measures))
                unclaimed = end
            } else if candidate.count > 128 || (candidate.count >= 3
                       && candidate.allSatisfy({ $0.fields.allSatisfy(shortLabel) })) {
                needsReview = true
            }
            first = candidate.count == 2 ? first + 1 : end
        }
        return Self(tables: tables, needsReview: needsReview)
    }

    private static func groupByRow(_ words: [PDFTableText]) -> [Row] {
        let sorted = words.sorted {
            if $0.rect.midY == $1.rect.midY { return $0.rect.minX < $1.rect.minX }
            return $0.rect.midY < $1.rect.midY
        }
        var bands: [[PDFTableText]] = []
        for word in sorted {
            if let first = bands.last?.first,
               word.rect.midY - first.rect.midY <= min(first.rect.height, word.rect.height) * 0.55 {
                bands[bands.count - 1].append(word)
            } else {
                bands.append([word])
            }
        }
        return bands.map { band in
            let scale = median(band.map { $0.rect.height })
            let center = median(band.map { $0.rect.midY })
            var fields: [PDFTableText] = []
            for word in band.sorted(by: { $0.rect.minX < $1.rect.minX }) {
                if let last = fields.last, word.rect.minX - last.rect.maxX < max(3, scale * 1.10) {
                    fields[fields.count - 1] = PDFTableText(
                        rect: last.rect.union(word.rect), text: last.text + " " + word.text,
                        emphasized: last.emphasized && word.emphasized
                    )
                } else {
                    fields.append(word)
                }
            }
            return Row(center: center, scale: scale, fields: fields)
        }
    }

    private static func hasGutters(_ columns: [Column], scale: CGFloat) -> Bool {
        zip(columns, columns.dropFirst()).allSatisfy { left, right in
            right.bounds.minX - left.bounds.maxX >= max(3, scale * 0.65)
        }
    }

    private static func scalarColumns(in rows: ArraySlice<Row>) -> Set<Int> {
        guard (3...128).contains(rows.count), let heading = rows.first else { return [] }
        let data = rows.dropFirst()
        // An aligned measure provides evidence independent of the whitespace.
        // With only two records, require a distinct label in that column.
        return Set(heading.fields.indices.filter { index in
            let values = data.filter { isScalar($0.fields[index].text) }.count
            let label = heading.fields[index]
            let firstIsScalar = isScalar(label.text)
            let hasLabel = !firstIsScalar && shortLabel(label) && label.text.contains(where: \.isLetter)
            return values >= 2 && values * 3 >= data.count * 2 && (hasLabel || values + (firstIsScalar ? 1 : 0) >= 3)
        })
    }

    private static func hasDistinctHeading(_ rows: ArraySlice<Row>) -> Bool {
        // Short text-only records need additional evidence. A second
        // column of prose aligned to the same baselines is common in PDFs.
        guard rows.count >= 4, let heading = rows.first, heading.fields.count >= 3,
              rows.allSatisfy({ $0.fields.allSatisfy(shortLabel) }) else { return false }
        let data = rows.dropFirst()
        let boldHeader = heading.fields.allSatisfy(\.emphasized)
            && data.allSatisfy { $0.fields.allSatisfy { !$0.emphasized } }
        return boldHeader || heading.scale >= median(data.map(\.scale)) * 1.20
    }

    private static func shortLabel(_ field: PDFTableText) -> Bool {
        field.text.count <= 60 && field.text.split(whereSeparator: \.isWhitespace).count <= 6
            && field.text.last.map { !".!?;".contains($0) } == true
    }

    private static let scalarPattern = try! NSRegularExpression(
        pattern: #"^(?:[+−-]?\s*\p{Sc}?\s*(?:\p{Nd}{1,3}(?:[,.'’\s]\p{Nd}{3})+|\p{Nd}+)(?:[.,]\p{Nd}+)?\s*[%‰\p{Sc}]?|\p{Nd}{1,4}[-./]\p{Nd}{1,2}[-./]\p{Nd}{1,4}|\p{Nd}{1,2}:\p{Nd}{2}(?::\p{Nd}{2})?)$"#
    )

    static func isScalar(_ text: String) -> Bool {
        scalarPattern.firstMatch(in: text, range: NSRange(text.startIndex..., in: text)) != nil
    }

    private static func median(_ values: [CGFloat]) -> CGFloat {
        values.sorted()[values.count / 2]
    }
}
