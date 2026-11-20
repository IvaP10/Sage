import AppKit
import Foundation

@main
struct ApplicationResolutionSmoke {
    static func require(_ condition: @autoclosure () -> Bool, _ message: String) throws {
        if !condition() { throw NSError(domain: "ApplicationResolutionSmoke", code: 1, userInfo: [NSLocalizedDescriptionKey: message]) }
    }

    @MainActor
    static func main() throws {
        let manager = FileManager.default
        let root = manager.temporaryDirectory.appendingPathComponent("sage-app-resolution-\(UUID().uuidString)")
        try manager.createDirectory(at: root, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer { try? manager.removeItem(at: root) }
        func fixture(_ path: String, name: String, identifier: String) throws -> URL {
            let app = root.appendingPathComponent(path)
            try manager.createDirectory(at: app.appendingPathComponent("Contents"), withIntermediateDirectories: true)
            let info = ["CFBundleIdentifier":identifier,"CFBundleName":name,"CFBundlePackageType":"APPL"]
            let data = try PropertyListSerialization.data(fromPropertyList: info, format: .xml, options: 0)
            try data.write(to: app.appendingPathComponent("Contents/Info.plist"))
            return app.resolvingSymlinksInPath()
        }
        let utility = try fixture("Utilities/Sample Utility.app", name: "Sample Utility", identifier: "test.sage.utility")
        let renamed = try fixture("Edition 2026.app", name: "Sample Editor", identifier: "test.sage.editor")
        let one = try InstalledApplicationResolver.resolveName("sample utility", roots: [root])
        let two = try InstalledApplicationResolver.resolveName("Sample Editor", roots: [root])
        try require(one == utility, "Utility subfolder resolution failed")
        try require(two == renamed, "Declared name resolution failed for a renamed bundle")
        try manager.createSymbolicLink(at: root.appendingPathComponent("Utility Alias.app"), withDestinationURL: utility)
        let deduplicated = try InstalledApplicationResolver.resolveName("Sample Utility", roots: [root])
        try require(deduplicated == utility, "A symlink created false ambiguity")
        let alias = try InstalledApplicationResolver.resolveName("Utility Alias", roots: [root])
        try require(alias == utility, "Symlink alias disappeared during deduplication")
        var hidden = try fixture("Hidden Editor.app", name: "Hidden Editor", identifier: "test.sage.hidden-editor")
        var visibility = URLResourceValues()
        visibility.isHidden = true
        try hidden.setResourceValues(visibility)
        let hiddenValues = try hidden.resourceValues(forKeys: [.isHiddenKey])
        try require(hiddenValues.isHidden == true, "Hidden-app fixture was not hidden")
        let resolvedHidden = try InstalledApplicationResolver.resolveName("Hidden Editor", roots: [root])
        try require(resolvedHidden == hidden, "A Finder-hidden app was treated as unavailable")
        for invalid in ["../Sample", "Sample/Editor", "Sample\\Editor", "Sample\nEditor", "", ".."] {
            do { _ = try InstalledApplicationResolver.resolveName(invalid, roots: [root]); throw NSError(domain: "UnexpectedResolution", code: 1) }
            catch InstalledApplicationResolver.ResolutionError.invalidName { }
        }
        do { _ = try InstalledApplicationResolver.resolveName("Sample Editor", roots: [root], excludedBundleIdentifier: "test.sage.editor"); throw NSError(domain: "UnexpectedResolution", code: 1) }
        catch InstalledApplicationResolver.ResolutionError.unavailable { }
        _ = try fixture("Other Edition.app", name: "Sample Editor", identifier: "test.sage.other")
        do { _ = try InstalledApplicationResolver.resolveName("Sample Editor", roots: [root]); throw NSError(domain: "UnexpectedResolution", code: 1) }
        catch InstalledApplicationResolver.ResolutionError.ambiguous { }
        // An incomplete scan must not be reported as a definitive absence:
        // Core uses that distinction to select the literal application route.
        let invalidRoot = root.appendingPathComponent("not-a-directory")
        try Data().write(to: invalidRoot)
        do { _ = try InstalledApplicationResolver.resolveName("Unlisted App", roots: [invalidRoot]); throw NSError(domain: "UnexpectedResolution", code: 1) }
        catch InstalledApplicationResolver.ResolutionError.discoveryUnavailable { }
        let oversized = root.appendingPathComponent("oversized")
        try manager.createDirectory(at: oversized, withIntermediateDirectories: false)
        for index in 0...4096 { try Data().write(to: oversized.appendingPathComponent("entry-\(index)")) }
        do { _ = try InstalledApplicationResolver.resolveName("Unlisted App", roots: [oversized]); throw NSError(domain: "UnexpectedResolution", code: 1) }
        catch InstalledApplicationResolver.ResolutionError.discoveryUnavailable { }
        // Discover test targets from this machine; no embedded app catalog.
        let roots = InstalledApplicationResolver.applicationRoots
        let candidates = try InstalledApplicationResolver.candidates(roots: roots)
        try require(!candidates.isEmpty, "No installed applications were discovered")
        var live: [[String:String]] = []
        for candidate in candidates {
            let name = candidate.url.deletingPathExtension().lastPathComponent
            let matches = candidates.filter { $0.names.contains { $0.caseInsensitiveCompare(name) == .orderedSame } }
            if matches.count != 1 {
                do { _ = try InstalledApplicationResolver.resolveName(name, roots: roots); throw NSError(domain: "UnexpectedResolution", code: 1) }
                catch InstalledApplicationResolver.ResolutionError.ambiguous { }
                live.append(["requested":name,"result":"ambiguous; correctly rejected"])
            } else {
                let url = try InstalledApplicationResolver.resolveName(name, roots: roots)
                try require(url == candidate.url, "Resolved the wrong installed app for \(name)")
                live.append(["requested":name,"bundle_identifier":candidate.bundleIdentifier,"path":url.path])
            }
        }
        print(String(data: try JSONSerialization.data(withJSONObject: ["fixture_checks":"passed","installed_targets":live,"apps_launched":0], options: [.prettyPrinted,.sortedKeys]), encoding: .utf8)!)
    }
}
