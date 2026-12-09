import CoreFoundation
import Foundation

enum ScreenshotLocation {
    static let feature = "screenshot_location_v1"
    static let operation = "screenshot_location"

    enum LocationError: LocalizedError {
        case invalid

        var errorDescription: String? {
            "The screenshot save location is unavailable. Specify the folder to search."
        }
    }

    /// Resolve the configured destination without opening the folder or capturing the screen.
    static func directory() throws -> String {
        let configured = CFPreferencesCopyValue(
            "location" as CFString,
            "com.apple.screencapture" as CFString,
            kCFPreferencesCurrentUser,
            kCFPreferencesAnyHost
        )
        let manager = FileManager.default
        return try resolve(configured: configured,
                           desktop: manager.urls(for: .desktopDirectory, in: .userDomainMask).first,
                           home: manager.homeDirectoryForCurrentUser)
    }

    static func resolve(configured: Any?, desktop: URL?, home: URL) throws -> String {
        let candidate: URL
        if let configured {
            guard let setting = configured as? String, !setting.isEmpty,
                  setting.hasPrefix("/") || setting.hasPrefix("~/"),
                  !setting.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
                throw LocationError.invalid
            }
            candidate = setting.hasPrefix("~/")
                ? home.appendingPathComponent(String(setting.dropFirst(2)), isDirectory: true)
                : URL(fileURLWithPath: setting, isDirectory: true)
        } else if let desktop, desktop.isFileURL {
            candidate = desktop
        } else {
            throw LocationError.invalid
        }
        let path = candidate.standardizedFileURL.path
        guard path.hasPrefix("/"), path != "/", path.utf8.count <= 2048,
              !path.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
            throw LocationError.invalid
        }
        return path
    }
}
