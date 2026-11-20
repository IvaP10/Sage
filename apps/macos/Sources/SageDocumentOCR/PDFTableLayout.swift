import CoreGraphics
import PDFKit

/// A bounded raster of the crop box. Pixel coordinates start at the top left.
struct PDFTableRaster {
    private let context: CGContext
    private let drawingTransform: CGAffineTransform
    private let extraRotation: Int
    var width: Int { context.width }
    var height: Int { context.height }

    init?(_ page: PDFPage, extraRotation: Int = 0) {
        self.init(page, extraRotation: extraRotation, forText: false)
    }

    private init?(_ page: PDFPage, extraRotation: Int, forText: Bool) {
        guard let pageRef = page.pageRef, pageRef.rotationAngle.isMultiple(of: 90),
              [0, 90, 180, 270].contains(extraRotation) else { return nil }
        let crop = pageRef.getBoxRect(.cropBox).intersection(pageRef.getBoxRect(.mediaBox))
        guard crop.minX.isFinite, crop.minY.isFinite, crop.width.isFinite, crop.height.isFinite,
              crop.width > 0, crop.height > 0 else { return nil }
        let sideways = !(Int(pageRef.rotationAngle) + extraRotation).isMultiple(of: 180)
        let size = sideways ? CGSize(width: crop.height, height: crop.width) : crop.size
        let scale = min(
            forText ? 2.5 : 2,
            (forText ? 2_200 : 1_680) / max(crop.width, crop.height),
            sqrt(4_500_000 / (crop.width * crop.height))
        )
        let width = Int(ceil(size.width * scale))
        let height = Int(ceil(size.height * scale))
        let colorSpace = forText ? CGColorSpace(name: CGColorSpace.sRGB) : CGColorSpaceCreateDeviceGray()
        let alpha: CGImageAlphaInfo = forText ? .premultipliedLast : .none
        guard width >= 16, height >= 16,
              let colorSpace,
              let context = CGContext(
                data: nil, width: width, height: height, bitsPerComponent: 8,
                bytesPerRow: 0, space: colorSpace, bitmapInfo: alpha.rawValue
              ) else { return nil }
        let target = CGRect(x: 0, y: 0, width: width, height: height)
        let points = pageRef.getDrawingTransform(
            .cropBox, rect: CGRect(origin: .zero, size: size),
            rotate: Int32(extraRotation), preserveAspectRatio: false
        )
        let scaleToPixels = CGAffineTransform(scaleX: target.width / size.width, y: target.height / size.height)
        let transform = points.concatenating(scaleToPixels)
        let determinant = transform.a * transform.d - transform.b * transform.c
        guard [transform.a, transform.b, transform.c, transform.d, transform.tx, transform.ty]
            .allSatisfy(\.isFinite), determinant.isFinite, determinant != 0 else { return nil }
        context.setFillColor(gray: 1, alpha: 1)
        context.fill(target)
        context.saveGState()
        context.concatenate(transform)
        context.clip(to: crop)
        context.drawPDFPage(pageRef)
        context.restoreGState()
        context.flush()
        self.context = context
        self.drawingTransform = transform
        self.extraRotation = extraRotation
    }

    func textImage(for page: PDFPage) -> CGImage? {
        Self(page, extraRotation: extraRotation, forText: true)?.context.makeImage()
    }

    func pixels<T>(_ read: (UnsafePointer<UInt8>, Int) -> T) -> T? {
        guard let data = context.data else { return nil }
        return read(UnsafePointer(data.assumingMemoryBound(to: UInt8.self)), context.bytesPerRow)
    }

    func pageCoordinates(_ rect: CGRect) -> CGRect {
        CGRect(
            x: rect.minX, y: CGFloat(height) - rect.maxY, width: rect.width, height: rect.height
        ).applying(drawingTransform.inverted())
    }

    func pixelLocation(_ point: CGPoint) -> CGPoint {
        let scaled = point.applying(drawingTransform)
        return CGPoint(x: scaled.x, y: CGFloat(height) - scaled.y)
    }

    func pixelBounds(_ rect: CGRect) -> CGRect {
        let scaled = rect.applying(drawingTransform)
        return CGRect(
            x: scaled.minX, y: CGFloat(height) - scaled.maxY, width: scaled.width, height: scaled.height
        )
    }

    func pixelCoordinates(_ normalized: CGRect) -> CGRect {
        CGRect(
            x: normalized.minX * CGFloat(width),
            y: (1 - normalized.maxY) * CGFloat(height),
            width: normalized.width * CGFloat(width),
            height: normalized.height * CGFloat(height)
        )
    }

    func hasInk(in rect: CGRect) -> Bool {
        pixels { data, stride in
            let left = max(0, Int(ceil(rect.minX)))
            let top = max(0, Int(ceil(rect.minY)))
            let right = min(width, Int(floor(rect.maxX)))
            let bottom = min(height, Int(floor(rect.maxY)))
            guard left < right, top < bottom else { return false }
            var ink = 0
            for y in top..<bottom {
                for x in left..<right where data[y * stride + x] < 155 {
                    ink += 1
                    if ink >= 6 { return true }
                }
            }
            return false
        } ?? false
    }
}

struct PDFTableCell: Encodable, Sendable {
    let rowStart: Int
    let columnStart: Int
    let rowEnd: Int
    let columnEnd: Int

    var merged: Bool { rowStart != rowEnd || columnStart != columnEnd }

    enum CodingKeys: String, CodingKey {
        case rowStart = "row_start", columnStart = "column_start"
        case rowEnd = "row_end", columnEnd = "column_end"
    }
}

struct PDFTableGrid {
    let columns: [Int]
    let rows: [Int]
    let cells: [PDFTableCell]
    private let slots: [Int]

    var rowCount: Int { rows.count - 1 }
    var columnCount: Int { columns.count - 1 }
    var bounds: CGRect {
        CGRect(x: columns[0], y: rows[0],
               width: columns[columnCount] - columns[0], height: rows[rowCount] - rows[0])
    }

    init?(columns: [Int], rows: [Int], horizontal: [[Bool]], vertical: [[Bool]]) {
        let columnCount = columns.count - 1
        let rowCount = rows.count - 1
        var slots = [Int](repeating: -1, count: columnCount * rowCount)
        var cells: [PDFTableCell] = []
        for start in slots.indices where slots[start] == -1 {
            // An absent internal rule connects two elementary slots. Boundaries
            // already proved ambiguity-free and all outer edges are present.
            let group = cells.count
            slots[start] = group
            var connected = [start]
            var cursor = 0
            var bottom = start / columnCount
            var right = start % columnCount
            while cursor < connected.count {
                let slot = connected[cursor]
                cursor += 1
                let row = slot / columnCount
                let column = slot % columnCount
                bottom = max(bottom, row)
                right = max(right, column)
                let add: (Int) -> Void = { neighbor in
                    if slots[neighbor] == -1 {
                        slots[neighbor] = group
                        connected.append(neighbor)
                    }
                }
                if !vertical[column][row] { add(slot - 1) }
                if !vertical[column + 1][row] { add(slot + 1) }
                if !horizontal[row][column] { add(slot - columnCount) }
                if !horizontal[row + 1][column] { add(slot + columnCount) }
            }
            let top = start / columnCount
            let left = start % columnCount
            let cell = PDFTableCell(rowStart: top, columnStart: left, rowEnd: bottom, columnEnd: right)
            guard connected.allSatisfy({ $0 % columnCount >= left }),
                  connected.count == (bottom - top + 1) * (right - left + 1),
                  Self.hasNoInternalRules(cell, horizontal: horizontal, vertical: vertical)
            else { return nil }
            cells.append(cell)
        }
        self.columns = columns
        self.rows = rows
        self.cells = cells
        self.slots = slots
    }

    private static func hasNoInternalRules(_ cell: PDFTableCell, horizontal: [[Bool]], vertical: [[Bool]]) -> Bool {
        for row in (cell.rowStart + 1)..<(cell.rowEnd + 1) {
            if horizontal[row][cell.columnStart...cell.columnEnd].contains(true) { return false }
        }
        for column in (cell.columnStart + 1)..<(cell.columnEnd + 1) {
            if vertical[column][cell.rowStart...cell.rowEnd].contains(true) { return false }
        }
        return true
    }

    func interior(_ cell: PDFTableCell) -> CGRect {
        CGRect(
            x: columns[cell.columnStart], y: rows[cell.rowStart],
            width: columns[cell.columnEnd + 1] - columns[cell.columnStart],
            height: rows[cell.rowEnd + 1] - rows[cell.rowStart]
        ).insetBy(dx: 3, dy: 3)
    }

    func cellIndex(at point: CGPoint) -> Int? {
        guard let row = (0..<rowCount).first(where: { CGFloat(rows[$0]) <= point.y && point.y < CGFloat(rows[$0 + 1]) }),
              let column = (0..<columnCount).first(where: { CGFloat(columns[$0]) <= point.x && point.x < CGFloat(columns[$0 + 1]) })
        else { return nil }
        return slots[row * columnCount + column]
    }

    func cellIndex(containing box: CGRect) -> Int? {
        guard let index = cellIndex(at: CGPoint(x: box.midX, y: box.midY)),
              interior(cells[index]).insetBy(dx: -4, dy: -4).contains(box)
        else { return nil }
        return index
    }
}

struct PDFTableLayout {
    let grids: [PDFTableGrid]
    let needsReview: Bool

    private struct Rule {
        var firstBand: Int
        var lastBand: Int
        var low: Int
        var high: Int

        var position: Int { (firstBand + lastBand) / 2 }

        func crosses(_ other: Rule) -> Bool {
            (low - 3...high + 3).contains(other.position)
                && (other.low - 3...other.high + 3).contains(position)
        }
    }

    private struct Axis {
        let position: Int
        var rules: [Rule]
    }

    private static let maxRules = 256

    static func detect(_ raster: PDFTableRaster) -> Self {
        guard let axes = raster.pixels({ data, stride in
            (rules(raster.height, raster.width) { data[$0 * stride + $1] },
             rules(raster.width, raster.height) { data[$1 * stride + $0] })
        }), let horizontal = axes.0, let vertical = axes.1 else {
            return Self(grids: [], needsReview: true)
        }
        var intersections = [[Int]](repeating: [], count: horizontal.count + vertical.count)
        for (row, line) in horizontal.enumerated() {
            for (column, cross) in vertical.enumerated() where line.crosses(cross) {
                let columnNode = horizontal.count + column
                intersections[row].append(columnNode)
                intersections[columnNode].append(row)
            }
        }

        var visited = Set<Int>()
        var grids: [PDFTableGrid] = []
        var needsReview = false
        for start in horizontal.indices where !intersections[start].isEmpty && visited.insert(start).inserted {
            var queue = [start]
            var cursor = 0
            while cursor < queue.count {
                for neighbor in intersections[queue[cursor]] where visited.insert(neighbor).inserted {
                    queue.append(neighbor)
                }
                cursor += 1
            }
            let rows = axesForRules(queue.filter { $0 < horizontal.count }.map { horizontal[$0] })
            let columns = axesForRules(queue.filter { $0 >= horizontal.count }.map { vertical[$0 - horizontal.count] })
            guard rows.count >= 3, columns.count >= 3 else { continue }
            let xs = columns.map(\.position)
            let ys = rows.map(\.position)
            guard xs.count <= 65, ys.count <= 129,
                  separated(xs), separated(ys),
                  let horizontalWalls = walls(rows, between: xs, horizontal: true, raster: raster),
                  let verticalWalls = walls(columns, between: ys, horizontal: false, raster: raster),
                  let grid = PDFTableGrid(columns: xs, rows: ys, horizontal: horizontalWalls, vertical: verticalWalls)
            else {
                needsReview = true
                continue
            }
            grids.append(grid)
        }
        grids.sort {
            if $0.rows[0] == $1.rows[0] { return $0.columns[0] < $1.columns[0] }
            return $0.rows[0] < $1.rows[0]
        }
        // Separate tables can share a page, but overlapping grids give no
        // unique cell coordinates for the shared area.
        if grids.indices.contains(where: { index in
            grids.prefix(index).contains { $0.bounds.intersects(grids[index].bounds) }
        }) {
            return Self(grids: [], needsReview: true)
        }
        return Self(grids: grids, needsReview: needsReview)
    }

    private static func axesForRules(_ rules: [Rule]) -> [Axis] {
        var axes: [Axis] = []
        for rule in rules.sorted(by: { $0.position < $1.position }) {
            let index = axes.count - 1
            if index >= 0 && rule.position - axes[index].position <= 2 {
                axes[index].rules.append(rule)
            } else {
                axes.append(Axis(position: rule.position, rules: [rule]))
            }
        }
        return axes
    }

    private static func walls(
        _ axes: [Axis], between stops: [Int], horizontal: Bool, raster: PDFTableRaster
    ) -> [[Bool]]? {
        var result: [[Bool]] = []
        for (index, axis) in axes.enumerated() {
            var walls: [Bool] = []
            for (low, high) in zip(stops, stops.dropFirst()) {
                if axis.rules.contains(where: { $0.low <= low + 3 && $0.high >= high - 3 }) {
                    walls.append(true)
                    continue
                }
                // Partial or faint rules are uncertainty. Merge only across a
                // clear gap bounded by observed intersections, never a break
                // in the outer frame.
                if index == 0 || index == axes.count - 1
                    || hasRuleFragment(axis.position, low: low, high: high, horizontal: horizontal, raster: raster) {
                    return nil
                }
                walls.append(false)
            }
            result.append(walls)
        }
        return result
    }

    private static func hasRuleFragment(
        _ position: Int, low: Int, high: Int, horizontal: Bool, raster: PDFTableRaster
    ) -> Bool {
        raster.pixels { data, stride in
            let crossTotal = horizontal ? raster.height : raster.width
            let firstBand = max(0, position - 2)
            let lastBand = min(crossTotal - 1, position + 2)
            let segment = (low + 3)..<(high - 2)
            let minimumRun = max(9, min(28, segment.count / 3))
            var consecutive = 0
            var count = 0
            for point in segment {
                let dark = (firstBand...lastBand).contains { band in
                    horizontal ? data[band * stride + point] < 205 : data[point * stride + band] < 205
                }
                if dark {
                    consecutive += 1
                    count += 1
                    if consecutive >= minimumRun { return true }
                } else {
                    consecutive = 0
                }
            }
            return count * 5 > segment.count * 2
        } ?? true
    }

    private static func separated(_ edges: [Int]) -> Bool {
        zip(edges, edges.dropFirst()).allSatisfy { $1 - $0 >= 12 }
    }

    private static func rules(
        _ scanCount: Int,
        _ span: Int,
        pixel: (Int, Int) -> UInt8
    ) -> [Rule]? {
        var bands: [Rule] = []
        let minimum = max(18, span / 64)
        for line in 0..<scanCount {
            var first: Int?
            var last = 0
            var solid = 0
            for point in 0...span {
                if point < span && pixel(line, point) < 105 {
                    if first == nil { first = point }
                    last = point
                    solid += 1
                } else if let start = first, point == span || point - last > 2 {
                    let length = last - start + 1
                    if length >= minimum && solid * 100 >= 94 * length {
                        if let index = bands.indices.reversed().first(where: {
                            bands[$0].lastBand == line - 1
                                && abs(bands[$0].low - start) <= 4 && abs(bands[$0].high - last) <= 4
                        }) {
                            bands[index].lastBand = line
                            bands[index].low = min(bands[index].low, start)
                            bands[index].high = max(bands[index].high, last)
                        } else {
                            guard bands.count < maxRules else { return nil }
                            bands.append(Rule(firstBand: line, lastBand: line, low: start, high: last))
                        }
                    }
                    first = nil
                    solid = 0
                }
            }
        }
        return bands.filter { $0.lastBand - $0.firstBand < 8 }
    }
}
