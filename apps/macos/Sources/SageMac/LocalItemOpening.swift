import AppKit
import CryptoKit
import Darwin
import Foundation
import UniformTypeIdentifiers

enum LocalItemOpenError: LocalizedError {
    case unavailable, unsupported, handler, changed, invalidReview

    var errorDescription: String? {
        switch self {
        case .unavailable: "Choose an existing local document or folder."
        case .unsupported: "This item type cannot be opened as a document or folder."
        case .handler: "The requested application is not a registered handler for this item."
        case .changed: "The reviewed local item, signed application or visible window changed."
        case .invalidReview: "A current grant for this exact local item and application is required."
        }
    }
}

struct LocalItemStamp: Codable, Equatable, Sendable {
    struct File: Codable, Equatable, Sendable {
        let bytes: UInt64
        let modifiedSeconds: Int64
        let modifiedNanos: Int64
        let changedSeconds: Int64
        let changedNanos: Int64

        enum CodingKeys: String, CodingKey {
            case bytes, modifiedSeconds = "modified_seconds", modifiedNanos = "modified_nanos"
            case changedSeconds = "changed_seconds", changedNanos = "changed_nanos"
        }
    }

    let device: UInt64
    let inode: UInt64
    let mode: UInt32
    let directory: Bool
    let file: File?

    struct DirectoryIdentity: Codable, Equatable, Sendable {
        let device: UInt64
        let inode: UInt64
        let createdSeconds: UInt64
        let createdNanos: UInt32

        enum CodingKeys: String, CodingKey {
            case device, inode, createdSeconds = "created_seconds", createdNanos = "created_nanos"
        }

        func matches(_ stamp: LocalItemStamp) -> Bool {
            stamp.directory && device == stamp.device && inode == stamp.inode && createdNanos < 1_000_000_000
        }
    }

    static func inspect(_ path: String) throws -> Self {
        try inspectIdentity(path).stamp
    }

    static func inspectIdentity(_ path: String) throws -> (stamp: Self, directoryIdentity: DirectoryIdentity?) {
        try withParent(path) { parent, name in
            var info = stat()
            guard fstatat(parent, name, &info, AT_SYMLINK_NOFOLLOW) == 0 else {
                throw LocalItemOpenError.unavailable
            }
            let stamp = try Self(info)
            let created = info.st_birthtimespec
            let identity = stamp.directory && created.tv_sec >= 0 && (0..<1_000_000_000).contains(created.tv_nsec)
                ? DirectoryIdentity(device: stamp.device, inode: stamp.inode,
                                    createdSeconds: UInt64(created.tv_sec), createdNanos: UInt32(created.tv_nsec))
                : nil
            return (stamp, identity)
        }
    }

    /// Read a regular reviewed file through the same no-symlink parent walk
    /// used by the identity check. Compare the held handle before and after.
    func readExact(_ path: String, maximum: UInt64) throws -> Data {
        guard let file, (1...maximum).contains(file.bytes) else { throw LocalItemOpenError.unsupported }
        return try Self.withParent(path) { parent, name in
            let descriptor = Darwin.openat(parent, name, O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)
            guard descriptor >= 0 else { throw LocalItemOpenError.unavailable }
            let handle = FileHandle(fileDescriptor: descriptor, closeOnDealloc: true)
            var info = stat()
            guard fstat(descriptor, &info) == 0, try Self(info) == self else { throw LocalItemOpenError.changed }
            try Task.checkCancellation()
            guard let data = try handle.read(upToCount: Int(file.bytes) + 1), data.count == Int(file.bytes),
                  fstat(descriptor, &info) == 0, try Self(info) == self,
                  fstatat(parent, name, &info, AT_SYMLINK_NOFOLLOW) == 0, try Self(info) == self else {
                throw LocalItemOpenError.changed
            }
            try Task.checkCancellation()
            return data
        }
    }

    private static func withParent<T>(_ path: String, _ operation: (Int32, String) throws -> T) throws -> T {
        guard LocalItemOpening.validPath(path) else { throw LocalItemOpenError.unavailable }
        let components = path.split(separator: "/")
        guard let name = components.last else { throw LocalItemOpenError.unavailable }
        let flags = O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC
        var parent = Darwin.open("/", flags)
        guard parent >= 0 else { throw LocalItemOpenError.unavailable }
        defer { Darwin.close(parent) }
        // Hold each directory while looking up its child. A symlink or a
        // non-directory in any component cannot redirect this lookup.
        for component in components.dropLast() {
            let child = Darwin.openat(parent, String(component), flags)
            guard child >= 0 else { throw LocalItemOpenError.unavailable }
            Darwin.close(parent)
            parent = child
        }
        return try operation(parent, String(name))
    }

    private init(_ info: stat) throws {
        let mode = info.st_mode
        let directory = mode & S_IFMT == S_IFDIR
        guard directory || (mode & S_IFMT == S_IFREG && mode & 0o111 == 0 && info.st_nlink == 1 && info.st_size >= 0) else {
            throw LocalItemOpenError.unsupported
        }
        self.device = UInt64(bitPattern: Int64(info.st_dev))
        self.inode = info.st_ino
        self.mode = UInt32(mode)
        self.directory = directory
        self.file = directory ? nil : File(
            bytes: UInt64(info.st_size), modifiedSeconds: Int64(info.st_mtimespec.tv_sec),
            modifiedNanos: Int64(info.st_mtimespec.tv_nsec), changedSeconds: Int64(info.st_ctimespec.tv_sec),
            changedNanos: Int64(info.st_ctimespec.tv_nsec))
    }
}

enum LocalItemOpening {
    static let feature = "local_item_open_v1"

    static func validPath(_ path: String) -> Bool {
        path.hasPrefix("/") && path.utf8.count > 1 && path.utf8.count <= 4096
            && !path.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains)
            && path.split(separator: "/", omittingEmptySubsequences: false).dropFirst()
                .allSatisfy { !$0.isEmpty && $0 != "." && $0 != ".." }
    }

    static func digest(_ text: String) -> String {
        SHA256.hash(data: Data(text.utf8)).map { String(format: "%02x", $0) }.joined()
    }

    static func validDigest(_ text: String) -> Bool {
        text.utf8.count == 64 && text.utf8.allSatisfy { (48...57).contains($0) || (97...102).contains($0) }
    }

    static func canonicalPath(_ path: String) -> String? {
        guard validPath(path), let resolved = Darwin.realpath(path, nil) else { return nil }
        defer { free(resolved) }
        return String(validatingCString: resolved)
    }

    static func documentPathDigest(_ document: String, expected: URL) -> String? {
        guard document.utf8.count <= 8192,
              !document.unicodeScalars.contains(where: CharacterSet.controlCharacters.contains) else { return nil }
        let rawPath: String
        if document.hasPrefix("/") {
            rawPath = document
        } else {
            guard let value = URLComponents(string: document), value.scheme?.lowercased() == "file",
                  value.user == nil, value.password == nil, value.port == nil,
                  value.host == nil || value.host == "" || value.host == "localhost",
                  value.query == nil, value.fragment == nil else { return nil }
            rawPath = value.path
        }
        let pathWithoutDirectorySlash = expected.hasDirectoryPath && rawPath.hasSuffix("/")
            ? String(rawPath.dropLast()) : rawPath
        guard let path = canonicalPath(pathWithoutDirectorySlash),
              path.utf8.elementsEqual(expected.path.utf8) else { return nil }
        return digest(path)
    }

    static func inspect(path: String) throws -> (LocalItemStamp, String) {
        let item = try inspectIdentity(path: path)
        return (item.stamp, item.contentType)
    }

    static func inspectIdentity(path: String) throws -> (stamp: LocalItemStamp, contentType: String,
                                                         directoryIdentity: LocalItemStamp.DirectoryIdentity?) {
        let observation = try LocalItemStamp.inspectIdentity(path)
        let stamp = observation.stamp
        let url = URL(fileURLWithPath: path, isDirectory: stamp.directory)
        let values = try url.resourceValues(forKeys: [.isPackageKey, .isAliasFileKey, .contentTypeKey])
        guard values.isPackage == false, values.isAliasFile != true, let type = values.contentType else {
            throw LocalItemOpenError.unsupported
        }
        try requireSupported(type, directory: stamp.directory)
        let fresh = try LocalItemStamp.inspectIdentity(path)
        guard fresh.stamp == stamp, fresh.directoryIdentity == observation.directoryIdentity else {
            throw LocalItemOpenError.changed
        }
        return (stamp, type.identifier, observation.directoryIdentity)
    }

    static func requireSupported(_ type: UTType, directory: Bool) throws {
        if directory {
            guard type.conforms(to: .folder), !type.conforms(to: .package) else { throw LocalItemOpenError.unsupported }
            return
        }
        let activeTypes: [UTType] = [.executable, .script, .application, .archive, .diskImage,
                                    .aliasFile, .internetLocation, .url, .package]
        guard !type.isDynamic, type.conforms(to: .content),
              !activeTypes.contains(where: type.conforms(to:)) else { throw LocalItemOpenError.unsupported }
    }

    /// Launch Services associations are read off the UI actor. With no app
    /// specified, Finder is the macOS folder handler.
    static func defaultHandler(_ item: URL, directory: Bool) -> URL? {
        directory ? NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.finder")
            : NSWorkspace.shared.urlForApplication(toOpen: item)
    }

    static func isHandler(_ app: URL, for item: URL) -> Bool {
        NSWorkspace.shared.urlsForApplications(toOpen: item).contains {
            canonicalApp($0) == canonicalApp(app)
        }
    }

    static func canonicalApp(_ url: URL?) -> String? {
        url?.resolvingSymlinksInPath().standardizedFileURL.path
    }

    static func handlerMatches(_ target: Sage_Ipc_V2_ApplicationTarget, item: URL,
                               directory: Bool, useDefault: Bool) -> Bool {
        if useDefault || (directory && target.identifier == "com.apple.finder") {
            return canonicalApp(defaultHandler(item, directory: directory)) == target.bundlePath
        }
        return isHandler(URL(fileURLWithPath: target.bundlePath), for: item)
    }
}

struct LocalItemOpenReview: Decodable, Sendable {
    struct Destination: Decodable, Sendable {
        let platform: String
        let bundlePath: String
        let identifier: String
        let codeDigest: String
        let codeDigests: [String]
        let signer: String

        enum CodingKeys: String, CodingKey {
            case platform, identifier, signer, bundlePath = "bundle_path"
            case codeDigest = "code_digest", codeDigests = "code_digests"
        }

        func matches(_ target: Sage_Ipc_V2_ApplicationTarget) -> Bool {
            platform == "macos" && platform == target.platform && bundlePath == target.bundlePath
                && identifier == target.identifier && codeDigest == target.codeDigest
                && codeDigests == target.codeDigests && signer == target.signer
        }
    }

    let path: String
    let stamp: LocalItemStamp
    let application: Destination
    let contentType: String
    let defaultHandler: Bool
    let nativeSession: String
    let directoryIdentity: LocalItemStamp.DirectoryIdentity?

    enum CodingKeys: String, CodingKey {
        case path, stamp, application, contentType = "content_type"
        case defaultHandler = "default_handler", nativeSession = "native_session"
        case directoryIdentity = "directory_id"
    }

    var url: URL { URL(fileURLWithPath: path, isDirectory: stamp.directory) }

    static func decode(_ raw: Any?, application: Sage_Ipc_V2_ApplicationTarget) throws -> (Self, String) {
        guard let raw = raw as? String, raw.utf8.count <= 16_384 else { throw LocalItemOpenError.invalidReview }
        let review = try JSONDecoder().decode(Self.self, from: Data(raw.utf8))
        guard LocalItemOpening.validPath(review.path), review.application.matches(application),
              review.stamp.inode > 0, review.stamp.directory == (review.stamp.file == nil),
              review.directoryIdentity?.matches(review.stamp) ?? true,
              UUID(uuidString: review.nativeSession) != nil else { throw LocalItemOpenError.invalidReview }
        return (review, LocalItemOpening.digest(raw))
    }

    static func authorize(_ request: Sage_Ipc_V2_AdapterRequest, payload: [String: Any], now: Int64) throws -> (Self, String) {
        let grant = request.grant
        guard request.operation == "execute", request.hasGrant, request.hasApplicationTarget, !request.hasBrowserTarget,
              grant.policyVersion == 2, grant.domain == "native", grant.operations.count == 2,
              Set(grant.operations) == ["observe", "control"],
              UUID(uuidString: grant.grantID) != nil, UUID(uuidString: grant.runID) != nil,
              UUID(uuidString: grant.actionID) != nil, LocalItemOpening.validDigest(grant.actionDigest),
              grant.expiresAtUnixMs > now, request.expiresAtUnixMs > now,
              case .localItemReviewDigest(let approved)? = grant.resource,
              Set(payload.keys) == ["action", "review_json"],
              payload["action"] as? [String: String] == ["type": "open_local_item"] else {
            throw LocalItemOpenError.invalidReview
        }
        let (review, digest) = try decode(payload["review_json"], application: request.applicationTarget)
        guard digest == approved, review.nativeSession == grant.workerSession else {
            throw LocalItemOpenError.invalidReview
        }
        return (review, digest)
    }

    func revalidate() throws {
        let current = try LocalItemOpening.inspectIdentity(path: path)
        guard current.stamp == stamp, current.contentType == contentType,
              directoryIdentity == nil || current.directoryIdentity == directoryIdentity else {
            throw LocalItemOpenError.changed
        }
    }
}
