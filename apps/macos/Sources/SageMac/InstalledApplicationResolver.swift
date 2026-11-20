import AppKit
import Foundation

/// Name resolution only. The caller still prepares and verifies the signed
/// bundle identity before approval or launch; resolving never opens an app.
enum InstalledApplicationResolver {
    enum ResolutionError: LocalizedError {
        case invalidName, unavailable, ambiguous, discoveryUnavailable
        var errorDescription: String? {
            switch self {
            case .invalidName: "Specify an installed application name or bundle identifier"
            case .unavailable: "The requested application is not installed in a supported application location"
            case .ambiguous: "More than one installed application has that name; specify its bundle identifier"
            case .discoveryUnavailable: "The installed application locations could not be fully checked"
            }
        }
    }

    @MainActor
    static func resolve(_ identifier: String, excludedBundleIdentifier: String? = Bundle.main.bundleIdentifier) throws -> URL {
        try validate(identifier)
        guard identifier != excludedBundleIdentifier else { throw ResolutionError.invalidName }
        if let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: identifier),
           Bundle(url: url)?.bundleIdentifier == identifier {
            return url
        }
        return try resolveName(identifier, roots: applicationRoots, excludedBundleIdentifier: excludedBundleIdentifier)
    }

    static func validate(_ name: String) throws {
        guard !name.isEmpty, name.utf8.count <= 256, name == name.trimmingCharacters(in: .whitespacesAndNewlines),
              !name.contains("/"), !name.contains("\\"), name != ".", name != "..",
              !name.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else {
            throw ResolutionError.invalidName
        }
    }

    static var applicationRoots: [URL] {
        [URL(fileURLWithPath: "/Applications"),
         FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Applications"),
         URL(fileURLWithPath: "/System/Applications"),
         URL(fileURLWithPath: "/System/Library/CoreServices")]
    }

    struct Candidate {
        let url: URL
        let bundleIdentifier: String
        var names: Set<String>
    }

    /// Read app metadata only. Aliases of the same bundle are merged before
    /// matching, so filesystem enumeration order cannot change the result.
    static func candidates(roots: [URL], excludedBundleIdentifier: String? = nil) throws -> [Candidate] {
        let manager = FileManager.default
        var found: [String: Candidate] = [:]
        for root in roots {
            for directory in [root, root.appendingPathComponent("Utilities"), root.appendingPathComponent("Applications")] {
                // Launch Services can expose an installed app through a hidden
                // directory entry (including a system-managed symlink). Hidden
                // is a Finder presentation flag, not evidence of unavailability.
                let entries: [URL]
                do {
                    entries = try manager.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil, options: [])
                } catch let error as NSError {
                    if error.domain == NSCocoaErrorDomain,
                       [NSFileNoSuchFileError, NSFileReadNoSuchFileError].contains(error.code) { continue }
                    throw ResolutionError.discoveryUnavailable
                }
                guard entries.count <= 4096 else { throw ResolutionError.discoveryUnavailable }
                for entry in entries where entry.pathExtension.lowercased() == "app" {
                    let url = entry.resolvingSymlinksInPath().standardizedFileURL
                    guard let bundle = Bundle(url: url), let bundleID = bundle.bundleIdentifier,
                          bundleID != excludedBundleIdentifier else { continue }
                    let names = [entry.deletingPathExtension().lastPathComponent,
                                 url.deletingPathExtension().lastPathComponent, bundleID,
                                 bundle.object(forInfoDictionaryKey: "CFBundleName") as? String,
                                 bundle.object(forInfoDictionaryKey: "CFBundleDisplayName") as? String].compactMap { $0 }
                    if var existing = found[url.path] {
                        existing.names.formUnion(names)
                        found[url.path] = existing
                    } else {
                        found[url.path] = Candidate(url: url, bundleIdentifier: bundleID, names: Set(names))
                    }
                }
            }
        }
        return found.values.sorted { $0.url.path < $1.url.path }
    }

    static func resolveName(_ identifier: String, roots: [URL], excludedBundleIdentifier: String? = nil) throws -> URL {
        try validate(identifier)
        let matches = try candidates(roots: roots, excludedBundleIdentifier: excludedBundleIdentifier).filter { candidate in
            candidate.names.contains { $0.caseInsensitiveCompare(identifier) == .orderedSame }
        }
        guard matches.count <= 1 else { throw ResolutionError.ambiguous }
        guard let match = matches.first else { throw ResolutionError.unavailable }
        return match.url
    }
}
