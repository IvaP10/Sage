import Foundation

struct Sage_Ipc_V2_ApplicationTarget: Equatable, Sendable {
    var platform = ""
    var bundlePath = ""
    var identifier = ""
    var codeDigests: [String] = []
    var codeDigest = ""
    var signer = ""
}

@main
struct SignedProcessIdentitySmoke {
    static func main() throws {
        let executable = URL(fileURLWithPath: "/Applications/Fixture.app/Contents/MacOS/Fixture")
        var target = Sage_Ipc_V2_ApplicationTarget()
        target.identifier = "example.fixture"
        target.signer = "EXPECTEDTEAM"
        target.codeDigests = ["0102"]
        func check(_ path: URL? = executable, _ digest: Data? = Data([1, 2]),
                   _ identifier: String? = target.identifier, _ signer: String = target.signer) throws {
            try SignedApplicationIdentity.validateProcessIdentity(
                executable: path, digest: digest, identifier: identifier, signer: signer,
                installedExecutable: executable, applicationName: "Fixture", target: target
            )
        }
        func reject(_ operation: () throws -> Void, restartExpected: Bool = false) {
            do {
                try operation()
                preconditionFailure("A different or incomplete process identity was accepted")
            } catch {
                precondition(error.localizedDescription.contains("Quit and reopen Fixture") == restartExpected)
            }
        }
        try check()
        reject({ try check(executable, Data([3, 4])) }, restartExpected: true)
        reject({ try check(URL(fileURLWithPath: "/private/tmp/code_sign_clone/Fixture")) }, restartExpected: true)
        reject({ try check(executable, Data([1, 2]), "example.impostor") })
        reject({ try check(executable, Data([1, 2]), target.identifier, "OTHERTEAM") })
        reject({ try check(nil) })
        reject({ try check(executable, nil) })
        reject({ try check(executable, Data()) })
        print("Signed process identity: exact match accepted; changed code, path, identifier, signer and incomplete identities rejected; stale copy has actionable recovery.")
    }
}
