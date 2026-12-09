import Darwin
import Foundation
import Security

/// Reads installed declarations as evidence. It never loads a bundle, sends
/// an Apple event, invokes a Service, or opens an application or a document.
enum InstalledApplicationCapabilities {
    struct Query: Codable, Sendable {
        let operations: [String]
        let subjects: [String]
        let application: String?

        func validate() throws {
            guard (1...4).contains(operations.count), subjects.count <= 3,
                  [operations, subjects].allSatisfy({ terms in
                      terms.allSatisfy { word in
                          (2...32).contains(word.utf8.count) && word.unicodeScalars.allSatisfy(CharacterSet.alphanumerics.contains)
                      } && Set(terms.map(InstalledApplicationCapabilities.word)).count == terms.count
                  }) else { throw Failure.invalidQuery }
            if let application { try InstalledApplicationResolver.validate(application) }
        }

        func matches(_ text: String) -> Bool {
            let words = Set(text.components(separatedBy: CharacterSet.alphanumerics.inverted)
                .filter { !$0.isEmpty }.map(InstalledApplicationCapabilities.word))
            return operations.contains { words.contains(InstalledApplicationCapabilities.word($0)) }
                && subjects.allSatisfy { words.contains(InstalledApplicationCapabilities.word($0)) }
        }
    }

    struct Learned: Codable, Sendable {
        let bundle_identifier: String
        let code_digest: String
        let title: String
        let detail: String?
    }

    struct Request: Codable, Sendable {
        let query: Query
        let learned: [Learned]
    }

    enum Source: String, Codable, Sendable {
        case system_automator_action, macos_service, scripting_dictionary, tested_control
    }

    struct Match: Codable, Sendable {
        let application: String
        let bundle_identifier: String
        let code_digest: String
        let source: Source
        let title: String
        let detail: String?
    }

    struct Report: Codable, Sendable {
        let matches: [Match]
        let more_matches: Bool
    }

    private enum Failure: LocalizedError {
        case invalidQuery, inventoryUnavailable

        var errorDescription: String? {
            switch self {
            case .invalidQuery: "Invalid installed application capability query"
            case .inventoryUnavailable: "The installed application capability inventory could not be checked within its bounds"
            }
        }
    }

    private struct Declaration {
        let source: Source
        let title: String
        let detail: String?
        var actionBundle: URL? = nil
        var learnedDigest: String? = nil

        var text: String { "\(title) \(detail ?? "")" }
    }

    private static let systemActions = URL(fileURLWithPath: "/System/Library/Automator", isDirectory: true)
    private static let automatorIdentifier = "com.apple.Automator"

    static func search(
        _ request: Request, deadline: Date,
        roots: [URL] = InstalledApplicationResolver.applicationRoots
    ) throws -> Report {
        try request.query.validate()
        guard request.learned.count <= 32 else { throw Failure.invalidQuery }
        let candidates = try InstalledApplicationResolver.candidates(roots: roots, excludedBundleIdentifier: Bundle.main.bundleIdentifier)
        guard candidates.count <= 512 else { throw Failure.inventoryUnavailable }
        let counts = Dictionary(grouping: candidates, by: \.bundleIdentifier).mapValues(\.count)
        let query = request.query
        var proposals: [(InstalledApplicationResolver.Candidate, String, Declaration)] = []
        for candidate in candidates {
            try checkDeadline(deadline)
            guard counts[candidate.bundleIdentifier] == 1,
                  validIdentifier(candidate.bundleIdentifier),
                  query.application.map({ name in candidate.names.contains {
                      $0.caseInsensitiveCompare(name) == .orderedSame || InstalledApplicationResolver.matchesInitials(name, name: $0)
                  } }) != false,
                  let info = info(at: candidate.url), info["CFBundleIdentifier"] as? String == candidate.bundleIdentifier else { continue }
            let name = clean(info["CFBundleDisplayName"], limit: 128) ?? clean(info["CFBundleName"], limit: 128)
                ?? clean(candidate.url.deletingPathExtension().lastPathComponent, limit: 128) ?? candidate.bundleIdentifier
            var declarations = services(info) + dictionary(info, bundle: candidate.url)
            if candidate.bundleIdentifier == automatorIdentifier,
               candidate.url.path == "/System/Applications/Automator.app" {
                declarations += try automatorActions(deadline)
            }
            declarations += request.learned.compactMap { learned in
                guard learned.bundle_identifier == candidate.bundleIdentifier,
                      validDigest(learned.code_digest), let title = clean(learned.title, limit: 256) else { return nil }
                let detail = learned.detail.flatMap { clean($0, limit: 384) }
                guard detail == learned.detail else { return nil }
                return Declaration(source: .tested_control, title: title, detail: detail, learnedDigest: learned.code_digest)
            }
            proposals += declarations.filter { query.matches($0.text) }.map { (candidate, name, $0) }
        }
        proposals.sort { first, second in
            let rank: (Declaration) -> Int = { declaration in
                (query.matches(declaration.title) ? 2 : 0) + (declaration.source == .tested_control ? 1 : 0)
            }
            return (-rank(first.2), first.1, first.0.bundleIdentifier, first.2.title, first.2.source.rawValue, first.2.detail ?? "")
                < (-rank(second.2), second.1, second.0.bundleIdentifier, second.2.title, second.2.source.rawValue, second.2.detail ?? "")
        }
        var identities = [String: Sage_Ipc_V2_ApplicationTarget]()
        var checked = Set<String>()
        var seen = Set<[String]>()
        var matches = [Match]()
        for (candidate, name, row) in proposals.prefix(96) {
            try checkDeadline(deadline)
            if checked.insert(candidate.bundleIdentifier).inserted,
               let identity = try? SignedApplicationIdentity.inspectOffline(candidate.url),
               identity.identifier == candidate.bundleIdentifier {
                identities[candidate.bundleIdentifier] = identity
            }
            guard let identity = identities[candidate.bundleIdentifier],
                  row.learnedDigest.map({ $0 == identity.codeDigest }) != false,
                  row.actionBundle.map(appleSigned) != false,
                  seen.insert([identity.identifier, row.source.rawValue, row.title, row.detail ?? ""]).inserted else { continue }
            if matches.count == 8 { return Report(matches: matches, more_matches: true) }
            matches.append(Match(application: name, bundle_identifier: identity.identifier, code_digest: identity.codeDigest,
                                 source: row.source, title: row.title, detail: row.detail))
        }
        try checkDeadline(deadline)
        return Report(matches: matches, more_matches: proposals.count > 96)
    }

    private static func checkDeadline(_ deadline: Date) throws {
        try Task.checkCancellation()
        guard Date() < deadline else { throw Failure.inventoryUnavailable }
    }

    private static func services(_ info: [String: Any]) -> [Declaration] {
        (info["NSServices"] as? [[String: Any]] ?? []).prefix(64).compactMap { service in
            guard clean(service["NSMessage"], limit: 128) != nil,
                  let label = (service["NSMenuItem"] as? [String: Any])?["default"] as? String,
                  let title = clean(label.components(separatedBy: "/").last, limit: 256) else { return nil }
            return Declaration(source: .macos_service, title: title, detail: nil)
        }
    }

    private static func automatorActions(_ deadline: Date) throws -> [Declaration] {
        let entries = try FileManager.default.contentsOfDirectory(at: systemActions, includingPropertiesForKeys: nil)
        guard entries.count <= 512 else { throw Failure.inventoryUnavailable }
        return try entries.compactMap { path in
            try checkDeadline(deadline)
            guard path.pathExtension == "action", path.resolvingSymlinksInPath() == path.standardizedFileURL,
                  let info = info(at: path), let title = clean(info["AMName"], limit: 256),
                  let detail = clean((info["AMDescription"] as? [String: Any])?["AMDSummary"], limit: 384) else { return nil }
            return Declaration(source: .system_automator_action, title: title, detail: detail, actionBundle: path)
        }
    }

    private static func dictionary(_ info: [String: Any], bundle: URL) -> [Declaration] {
        guard let raw = clean(info["OSAScriptingDefinition"], limit: 128),
              !raw.contains("/"), !raw.contains("\\"), raw != ".", raw != ".." else { return [] }
        let filename = raw.hasSuffix(".sdef") ? raw : raw + ".sdef"
        guard let data = read("Contents/Resources/" + filename, under: bundle),
              let text = String(data: data, encoding: .utf8), let root = text.range(of: "<dictionary") else { return [] }
        // Scripting dictionaries often reference the system DTD or declare an
        // internal subset. Read only the dictionary body and resolve no entities.
        let body = text[root.lowerBound...]
        guard !body.contains("<!ENTITY"), !body.contains("<!DOCTYPE") else { return [] }
        let parser = XMLParser(data: Data(body.utf8))
        let delegate = DictionaryCommands()
        parser.externalEntityResolvingPolicy = .never
        parser.shouldResolveExternalEntities = false
        parser.delegate = delegate
        return parser.parse() ? delegate.commands : []
    }

    private final class DictionaryCommands: NSObject, XMLParserDelegate {
        var commands = [Declaration]()
        private var ancestors = [String]()

        func parser(_ parser: XMLParser, didStartElement name: String, namespaceURI: String?, qualifiedName: String?, attributes: [String: String]) {
            if ancestors.count > 32 || commands.count >= 256 { parser.abortParsing(); return }
            if name == "command", ancestors == ["dictionary", "suite"],
               let title = clean(attributes["name"], limit: 256) {
                commands.append(Declaration(source: .scripting_dictionary, title: title,
                                            detail: clean(attributes["description"], limit: 384)))
            }
            ancestors.append(name)
        }

        func parser(_ parser: XMLParser, didEndElement name: String, namespaceURI: String?, qualifiedName: String?) {
            _ = ancestors.popLast()
        }
    }

    private static func info(at bundle: URL) -> [String: Any]? {
        guard let data = read("Contents/Info.plist", under: bundle) else { return nil }
        return (try? PropertyListSerialization.propertyList(from: data, options: [], format: nil)) as? [String: Any]
    }

    private static func read(_ relative: String, under bundle: URL) -> Data? {
        let url = bundle.appendingPathComponent(relative).standardizedFileURL
        guard url.path.hasPrefix(bundle.path + "/"), url == url.resolvingSymlinksInPath() else { return nil }
        let fd = open(url.path, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK)
        guard fd >= 0 else { return nil }
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        var status = stat()
        let limit = 512 * 1024
        guard fstat(fd, &status) == 0, status.st_mode & S_IFMT == S_IFREG, (1...limit).contains(Int(status.st_size)),
              let bytes = try? handle.read(upToCount: limit + 1), bytes.count == Int(status.st_size) else { return nil }
        return bytes
    }

    private static func appleSigned(_ url: URL) -> Bool {
        var code: SecStaticCode?
        var requirement: SecRequirement?
        return SecStaticCodeCreateWithPath(url as CFURL, [], &code) == errSecSuccess
            && SecRequirementCreateWithString("anchor apple" as CFString, [], &requirement) == errSecSuccess
            && code.map { SecStaticCodeCheckValidity($0, SecCSFlags(rawValue: kSecCSStrictValidate).union(.noNetworkAccess), requirement) == errSecSuccess } == true
    }

    private static func word(_ raw: String) -> String {
        let lower = raw.lowercased()
        return lower.count > 3 && lower.hasSuffix("s") && !lower.hasSuffix("ss") ? String(lower.dropLast()) : lower
    }

    private static func validIdentifier(_ value: String) -> Bool {
        (1...256).contains(value.utf8.count) && value.utf8.allSatisfy {
            (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || [45, 46, 95].contains($0)
        }
    }

    private static func validDigest(_ value: String) -> Bool {
        value.utf8.count == 64 && value.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
    }

    private static func clean(_ raw: Any?, limit: Int) -> String? {
        guard let text = raw as? String, text.utf8.count <= limit * 4 else { return nil }
        let compact = text.split(whereSeparator: \.isWhitespace).joined(separator: " ")
        guard (1...limit).contains(compact.utf8.count), !compact.unicodeScalars.contains(where: {
            CharacterSet.controlCharacters.contains($0) || (0x202A...0x202E).contains($0.value) || (0x2066...0x2069).contains($0.value)
        }) else { return nil }
        return compact
    }
}
