import Foundation
import Security
import CryptoKit

/// Signature inspection has no authority to launch an application. Callers run
/// the expensive validation away from the main actor, then recheck the grant.
enum SignedApplicationIdentity {
    private static let validationCache = SignedBundleValidationCache<Sage_Ipc_V2_ApplicationTarget>()
    private static let offlineValidationCache = SignedBundleValidationCache<Sage_Ipc_V2_ApplicationTarget>()

    /// Move the first full validation off the interaction path. This only
    /// inspects the installed browser bundle; it never opens the application.
    static func prewarm(_ url: URL) -> Task<Void, Never> {
        Task.detached(priority: .utility) {
            guard !Task.isCancelled else { return }
            _ = try? Self.inspect(url)
        }
    }

    static func inspect(_ url: URL) throws -> Sage_Ipc_V2_ApplicationTarget {
        let canonical = url.resolvingSymlinksInPath().standardizedFileURL
        return try validationCache.validated(canonical) { try inspectUncached(canonical) }
    }

    static func inspectOffline(_ url: URL) throws -> Sage_Ipc_V2_ApplicationTarget {
        let canonical = url.resolvingSymlinksInPath().standardizedFileURL
        return try offlineValidationCache.validated(canonical) {
            try inspectUncached(canonical, metadataOnly: true)
        }
    }

    fileprivate static func cachedIdentity(_ url: URL) -> Sage_Ipc_V2_ApplicationTarget? {
        validationCache.cachedValue(url.resolvingSymlinksInPath().standardizedFileURL)
    }

    private static func inspectUncached(_ canonical: URL, metadataOnly: Bool = false) throws -> Sage_Ipc_V2_ApplicationTarget {
        guard canonical.pathExtension == "app", let bundle = Bundle(url: canonical),
              let identifier = bundle.bundleIdentifier else { throw failure("Target is not an installed application bundle") }
        var code: SecStaticCode?
        guard SecStaticCodeCreateWithPath(canonical as CFURL, [], &code) == errSecSuccess, let code else {
            throw failure("Application signature is unavailable")
        }
        let validationOptions: SecCSFlags = metadataOnly ? .noNetworkAccess : []
        // Discovery checks the containing bundle's signed resources. App
        // execution still validates nested programs as well.
        var flags = SecCSFlags(rawValue: kSecCSCheckAllArchitectures | kSecCSStrictValidate).union(validationOptions)
        if !metadataOnly { flags.insert(SecCSFlags(rawValue: kSecCSCheckNestedCode)) }
        guard SecStaticCodeCheckValidity(code, flags, try requirement("anchor apple generic")) == errSecSuccess else {
            throw failure("Application requires a valid Apple-issued code signature with intact resources")
        }
        let info = try signingInformation(code)
        guard info[kSecCodeInfoIdentifier] as? String == identifier,
              let executable = info[kSecCodeInfoMainExecutable] as? URL,
              executable.resolvingSymlinksInPath().path.hasPrefix(canonical.path + "/") else {
            throw failure("Application bundle and code identity do not match")
        }
        let signer = try signer(info, staticCode: code, validationOptions: validationOptions)
        let file = try FileHandle(forReadingFrom: executable)
        defer { try? file.close() }
        let fileSize = try file.seekToEnd()
        try file.seek(toOffset: 0)
        let offsets = try MachOSlices.offsets(header: file.read(upToCount: 4096) ?? Data(), fileSize: fileSize)
        var digests = Set<String>()
        var sliceFlags = SecCSFlags(rawValue: kSecCSStrictValidate).union(validationOptions)
        // The containing resource seal was already verified above.
        if metadataOnly { sliceFlags.insert(SecCSFlags(rawValue: kSecCSDoNotValidateResources)) }
        for offset in offsets {
            var selected: SecStaticCode? = code
            if offset != 0 {
                guard SecStaticCodeCreateWithPathAndAttributes(canonical as CFURL, [],
                    [kSecCodeAttributeUniversalFileOffset: offset] as CFDictionary, &selected) == errSecSuccess else {
                    throw failure("Application architecture could not be inspected")
                }
            }
            guard let selected,
                  SecStaticCodeCheckValidity(selected, sliceFlags, try requirement("anchor apple generic")) == errSecSuccess else {
                throw failure("Application architecture failed signature validation")
            }
            let slice = try signingInformation(selected)
            guard slice[kSecCodeInfoIdentifier] as? String == identifier,
                  try self.signer(slice, staticCode: selected, validationOptions: validationOptions) == signer,
                  let digest = slice[kSecCodeInfoUnique] as? Data, !digest.isEmpty else {
                throw failure("Application architectures do not share the same signed identity")
            }
            digests.insert(digest.map { String(format: "%02x", $0) }.joined())
        }
        var target = Sage_Ipc_V2_ApplicationTarget()
        target.platform = "macos"
        target.bundlePath = canonical.path
        target.identifier = identifier
        target.codeDigests = digests.sorted()
        target.codeDigest = SHA256.hash(data: Data(target.codeDigests.joined(separator: "\n").utf8)).map { String(format: "%02x", $0) }.joined()
        target.signer = signer
        return target
    }

    static func validate(_ target: Sage_Ipc_V2_ApplicationTarget) throws {
        guard target.platform == "macos", target.bundlePath.hasPrefix("/"),
              !target.identifier.isEmpty, !target.codeDigest.isEmpty, !target.signer.isEmpty,
              try inspect(URL(fileURLWithPath: target.bundlePath)) == target else {
            throw failure("Application changed after preparation; a new approval is required")
        }
    }

    static func validateProcess(_ pid: Int32, target: Sage_Ipc_V2_ApplicationTarget) throws {
        guard pid > 0 else { throw failure("Application has no running process") }
        try validate(target)
        var code: SecCode?
        guard SecCodeCopyGuestWithAttributes(nil, [kSecGuestAttributePid: pid] as CFDictionary, [], &code) == errSecSuccess,
              let code, SecCodeCheckValidity(code, [], try requirement("anchor apple generic")) == errSecSuccess else {
            throw failure("Running application failed dynamic signature validation")
        }
        var staticCode: SecStaticCode?
        guard SecCodeCopyStaticCode(code, [], &staticCode) == errSecSuccess, let staticCode else {
            throw failure("Running process code identity is unavailable")
        }
        let info = try signingInformation(staticCode)
        let bundle = Bundle(url: URL(fileURLWithPath: target.bundlePath))
        try validateProcessIdentity(
            executable: info[kSecCodeInfoMainExecutable] as? URL,
            digest: info[kSecCodeInfoUnique] as? Data,
            identifier: info[kSecCodeInfoIdentifier] as? String,
            signer: try signer(info, staticCode: staticCode),
            installedExecutable: bundle?.executableURL,
            applicationName: bundle?.object(forInfoDictionaryKey: "CFBundleName") as? String ?? target.identifier,
            target: target
        )
    }

    /// Called only after dynamic and installed-bundle signature validation.
    /// A browser updater can replace the bundle while macOS keeps the old
    /// signed executable in a code_sign_clone. It still cannot use a grant
    /// prepared for the new bundle; explain recovery without relaxing identity.
    static func validateProcessIdentity(
        executable: URL?, digest: Data?, identifier: String?, signer: String,
        installedExecutable: URL?, applicationName: String,
        target: Sage_Ipc_V2_ApplicationTarget
    ) throws {
        guard identifier == target.identifier, signer == target.signer,
              let executable, let digest, !digest.isEmpty, let installedExecutable else {
            throw failure("Running process is not the approved signed application")
        }
        guard executable.resolvingSymlinksInPath() == installedExecutable.resolvingSymlinksInPath(),
              target.codeDigests.contains(digest.map({ String(format: "%02x", $0) }).joined()) else {
            throw failure("The running copy of \(applicationName) differs from the installed app. Quit and reopen \(applicationName), then try again.")
        }
    }

    private static func signer(_ info: [CFString: Any], staticCode: SecStaticCode, validationOptions: SecCSFlags = []) throws -> String {
        if let team = info[kSecCodeInfoTeamIdentifier] as? String, !team.isEmpty { return team }
        guard SecStaticCodeCheckValidity(staticCode, validationOptions, try requirement("anchor apple")) == errSecSuccess else {
            throw failure("Application has no verifiable signing team")
        }
        return "APPLE"
    }
    private static func signingInformation(_ code: SecStaticCode) throws -> [CFString: Any] {
        var dictionary: CFDictionary?
        guard SecCodeCopySigningInformation(code, SecCSFlags(rawValue: kSecCSSigningInformation), &dictionary) == errSecSuccess,
              let result = dictionary as? [CFString: Any] else { throw failure("Code signature information is incomplete") }
        return result
    }
    private static func requirement(_ text: String) throws -> SecRequirement {
        var result: SecRequirement?
        guard SecRequirementCreateWithString(text as CFString, [], &result) == errSecSuccess,
              let result else { throw failure("Code signing requirement is unavailable") }
        return result
    }
    private static func failure(_ text: String) -> Error { SageClientError.protocolError(text) }
}

/// A synchronous system validation may outlive cancellation. Only one actor
/// starts full preparations; queued cancelled requests are discarded on entry.
/// Existing validations can be reused without waiting behind that actor.
actor ApplicationIdentityPreparation {
    nonisolated func inspect(_ url: URL) async throws -> Sage_Ipc_V2_ApplicationTarget {
        try Task.checkCancellation()
        if let target = SignedApplicationIdentity.cachedIdentity(url) {
            try Task.checkCancellation()
            return target
        }
        return try await inspectSerially(url)
    }

    private func inspectSerially(_ url: URL) throws -> Sage_Ipc_V2_ApplicationTarget {
        try Task.checkCancellation()
        let target = try SignedApplicationIdentity.inspect(url)
        try Task.checkCancellation()
        return target
    }
}
