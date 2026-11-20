// Compile with LocalItemOpening.swift, the generated IPC binding and SwiftProtobuf.
// This check reads Launch Services associations without opening an app or document.
import Darwin
import Foundation
import UniformTypeIdentifiers

@main
struct LocalItemOpeningSmoke {
    static func main() {
        do {
            if CommandLine.arguments.count == 3, CommandLine.arguments[1] == "--stamp" {
                let (stamp, _) = try LocalItemOpening.inspect(path: CommandLine.arguments[2])
                FileHandle.standardOutput.write(try JSONEncoder().encode(stamp))
            } else if CommandLine.arguments.count == 3, CommandLine.arguments[1] == "--directory-identity" {
                let observed = try LocalItemOpening.inspectIdentity(path: CommandLine.arguments[2])
                FileHandle.standardOutput.write(try JSONEncoder().encode(observed.directoryIdentity))
            } else {
                try run()
            }
        }
        catch { fail(String(describing: error)) }
    }

    private static func run() throws {
        guard let tempPath = LocalItemOpening.canonicalPath(FileManager.default.temporaryDirectory.path) else {
            fail("Could not resolve the fixture directory")
        }
        let temporary = URL(fileURLWithPath: tempPath, isDirectory: true)
        let root = temporary.appendingPathComponent("sage-local-open-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: root) }
        let document = root.appendingPathComponent("Example report.txt")
        try Data("report".utf8).write(to: document)

        let (fileStamp, fileType) = try LocalItemOpening.inspect(path: document.path)
        let (directoryStamp, _) = try LocalItemOpening.inspect(path: root.path)
        check(fileStamp.file?.bytes == 6 && !fileStamp.directory)
        check(directoryStamp.directory && directoryStamp.file == nil)
        check(UTType(fileType)?.conforms(to: .plainText) == true)

        let exact = LocalItemOpening.digest(document.path)
        check(LocalItemOpening.documentPathDigest(document.path, expected: document) == exact)
        check(LocalItemOpening.documentPathDigest(document.absoluteString, expected: document) == exact)
        let localURL = "file://localhost" + URLComponents(url: document, resolvingAgainstBaseURL: false)!.percentEncodedPath
        check(LocalItemOpening.documentPathDigest(localURL, expected: document) == exact)
        check(LocalItemOpening.documentPathDigest(root.absoluteString, expected: root) == LocalItemOpening.digest(root.path))
        if document.path.hasPrefix("/private/var/") {
            check(LocalItemOpening.documentPathDigest(String(document.path.dropFirst("/private".count)), expected: document) == exact)
        }
        let other = root.appendingPathComponent("Other report.txt")
        for raw in [other.path, localURL.replacingOccurrences(of: "localhost", with: "example.com"),
                    localURL + "?redirect=1", localURL + "#page", localURL + "%00",
                    "https://example.com/report", root.path + "/../" + root.lastPathComponent + "/" + document.lastPathComponent] {
            check(LocalItemOpening.documentPathDigest(raw, expected: document) == nil)
        }

        let alias = root.appendingPathComponent("Symbolic report.txt")
        try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: document)
        reject { _ = try LocalItemOpening.inspect(path: alias.path) }
        let outer = root.appendingPathComponent("External directory")
        try FileManager.default.createSymbolicLink(at: outer, withDestinationURL: root)
        reject { _ = try LocalItemOpening.inspect(path: outer.appendingPathComponent(document.lastPathComponent).path) }
        let hardLink = root.appendingPathComponent("Hardlinked report.txt")
        check(link(document.path, hardLink.path) == 0)
        reject { _ = try LocalItemOpening.inspect(path: document.path) }
        try FileManager.default.removeItem(at: hardLink)
        let executable = root.appendingPathComponent("Executable.txt")
        try Data("fixture".utf8).write(to: executable)
        check(chmod(executable.path, 0o755) == 0)
        reject { _ = try LocalItemOpening.inspect(path: executable.path) }
        for type in [UTType.executable, .script, .application, .archive, .diskImage,
                     .aliasFile, .internetLocation, .url, .package] {
            reject { try LocalItemOpening.requireSupported(type, directory: false) }
        }
        reject { try LocalItemOpening.requireSupported(.package, directory: true) }

        // Removing the hard link changes the original's ctime. Bind the
        // grant to the new stamp explicitly.
        let (reviewedStamp, reviewedType) = try LocalItemOpening.inspect(path: document.path)
        try checkGrant(document, stamp: reviewedStamp, type: reviewedType)
        let freshDirectory = try LocalItemStamp.inspect(root.path)
        check(freshDirectory == directoryStamp)
        check(LocalItemOpening.defaultHandler(root, directory: true)?.pathExtension == "app")
        check(LocalItemOpening.defaultHandler(document, directory: false)?.pathExtension == "app")
        let original = root.appendingPathComponent("Original Project", isDirectory: true)
        let relocated = root.appendingPathComponent("Renamed Project", isDirectory: true)
        try FileManager.default.createDirectory(at: original, withIntermediateDirectories: false)
        let anchor = try LocalItemOpening.inspectIdentity(path: original.path)
        try FileManager.default.moveItem(at: original, to: relocated)
        let moved = try LocalItemOpening.inspectIdentity(path: relocated.path)
        check(anchor.directoryIdentity != nil && moved.directoryIdentity == anchor.directoryIdentity)
        try checkGrant(relocated, stamp: moved.stamp, type: moved.contentType,
                       directoryIdentity: moved.directoryIdentity)
        print("Local item stamps, stable directory birth identity, replacement rejection, exact grant binding, Launch Services lookup and window path matching passed.")
    }

    private static func checkGrant(_ document: URL, stamp: LocalItemStamp, type: String,
                                   directoryIdentity: LocalItemStamp.DirectoryIdentity? = nil) throws {
        let session = UUID().uuidString
        var target = Sage_Ipc_V2_ApplicationTarget()
        target.platform = "macos"
        target.bundlePath = "/Applications/Fixture Reader.app"
        target.identifier = "com.example.reader"
        target.codeDigest = String(repeating: "a", count: 64)
        target.codeDigests = [String(repeating: "b", count: 40)]
        target.signer = "FIXTURE"
        let stampJSON = try JSONSerialization.jsonObject(with: JSONEncoder().encode(stamp))
        var fields: [String: Any] = [
            "path": document.path, "stamp": stampJSON, "content_type": type,
            "default_handler": true, "native_session": session,
            "application": [
                "platform": target.platform, "bundle_path": target.bundlePath, "identifier": target.identifier,
                "code_digest": target.codeDigest, "code_digests": target.codeDigests, "signer": target.signer,
            ],
        ]
        if let directoryIdentity {
            fields["directory_id"] = try JSONSerialization.jsonObject(with: JSONEncoder().encode(directoryIdentity))
        }
        let encoded = String(decoding: try JSONSerialization.data(withJSONObject: fields), as: UTF8.self)
        let payload: [String: Any] = ["action": ["type": "open_local_item"], "review_json": encoded]
        let now: Int64 = 1000
        var request = Sage_Ipc_V2_AdapterRequest()
        request.operation = "execute"
        request.applicationTarget = target
        request.expiresAtUnixMs = now + 10
        request.grant.grantID = UUID().uuidString
        request.grant.runID = UUID().uuidString
        request.grant.actionID = UUID().uuidString
        request.grant.actionDigest = String(repeating: "c", count: 64)
        request.grant.policyVersion = 2
        request.grant.domain = "native"
        request.grant.operations = ["observe", "control"]
        request.grant.workerSession = session
        request.grant.expiresAtUnixMs = now + 10
        request.grant.localItemReviewDigest = LocalItemOpening.digest(encoded)
        let (review, digest) = try LocalItemOpenReview.authorize(request, payload: payload, now: now)
        check(digest == request.grant.localItemReviewDigest)
        try review.revalidate()

        var wrongSession = request
        wrongSession.grant.workerSession = UUID().uuidString
        reject { _ = try LocalItemOpenReview.authorize(wrongSession, payload: payload, now: now) }
        var wrongApplication = request
        wrongApplication.applicationTarget.signer = "SUBSTITUTED"
        reject { _ = try LocalItemOpenReview.authorize(wrongApplication, payload: payload, now: now) }
        var modified = payload
        modified["review_json"] = encoded + " "
        reject { _ = try LocalItemOpenReview.authorize(request, payload: modified, now: now) }
        reject { _ = try LocalItemOpenReview.authorize(request, payload: payload, now: request.expiresAtUnixMs) }
        if stamp.directory {
            let replacement = document.deletingLastPathComponent().appendingPathComponent("Second move")
            try FileManager.default.moveItem(at: document, to: replacement)
            try FileManager.default.createDirectory(at: document, withIntermediateDirectories: false)
        } else {
            try Data("changed document".utf8).write(to: document)
        }
        reject { try review.revalidate() }
    }

    private static func reject(_ operation: () throws -> Void) {
        do {
            try operation()
            fail("Expected the local item check to reject this fixture")
        } catch {}
    }

    private static func check(_ condition: @autoclosure () -> Bool, line: UInt = #line) {
        if !condition() { fail("Unexpected local item result at line \(line)") }
    }

    private static func fail(_ reason: String) -> Never {
        FileHandle.standardError.write(Data((reason + "\n").utf8))
        Darwin.exit(1)
    }
}
