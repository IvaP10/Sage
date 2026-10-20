import Foundation

enum ScreenObservationExclusionPolicy {
    static let settingsKey = "excludedScreenObservationApps"
    private static let maximumSettingsBytes = 8_192
    private static let maximumIdentifiers = 32

    /// Returns nil for malformed or unbounded settings. Callers fail closed
    /// and suppress all foreground context until the preference is corrected.
    static func identifiers(in configuration: String) -> Set<String>? {
        guard configuration.utf8.count <= maximumSettingsBytes else { return nil }
        let entries = configuration.split(whereSeparator: {
            $0 == "," || $0 == ";" || $0 == "\n" || $0 == "\r"
        })
        guard entries.count <= maximumIdentifiers else { return nil }
        var result = Set<String>()
        for entry in entries {
            guard let identifier = normalize(String(entry)) else { return nil }
            result.insert(identifier)
        }
        return result
    }

    static func isValidConfiguration(_ configuration: String) -> Bool {
        identifiers(in: configuration) != nil
    }

    static func excludes(identifier: String?, configuration: String) -> Bool {
        guard let configured = identifiers(in: configuration) else { return true }
        guard let identifier, let normalized = normalize(identifier) else { return false }
        return configured.contains(normalized)
    }

    private static func normalize(_ value: String) -> String? {
        let identifier = value.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !identifier.isEmpty,
              identifier.utf8.count <= 255,
              identifier.unicodeScalars.allSatisfy({ scalar in
                  (scalar.value >= 48 && scalar.value <= 57)
                      || (scalar.value >= 97 && scalar.value <= 122)
                      || scalar == "." || scalar == "_" || scalar == "-"
              }) else {
            return nil
        }
        let bytes = identifier.utf8
        guard let first = bytes.first, let last = bytes.last,
              isASCIIAlphaNumeric(first), isASCIIAlphaNumeric(last) else { return nil }
        return identifier
    }

    private static func isASCIIAlphaNumeric(_ byte: UInt8) -> Bool {
        (byte >= 48 && byte <= 57) || (byte >= 97 && byte <= 122)
    }
}
