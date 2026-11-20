import Foundation

enum FinderSelection {
    static let feature = "finder_selection_v1"
    static let maximumItems = 64

    /// Membership is evidence from Finder. Page order is chosen separately.
    static func paths(_ values: [String]) -> [String]? {
        guard (1...maximumItems).contains(values.count),
              values.allSatisfy({ LocalItemOpening.validPath($0) }),
              Set(values.map { Data($0.utf8) }).count == values.count else { return nil }
        return values.sorted { $0.utf8.lexicographicallyPrecedes($1.utf8) }
    }
}
