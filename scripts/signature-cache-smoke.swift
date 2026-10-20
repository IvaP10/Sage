import Foundation
import Security

private final class ConcurrentValidationState: @unchecked Sendable {
    private let lock = NSLock()
    private var active = 0
    private var maximumActive = 0
    private var loads: [String: Int] = [:]
    private var errors: [String] = []

    func begin(_ id: String) {
        lock.withLock {
            active += 1
            maximumActive = max(maximumActive, active)
            loads[id, default: 0] += 1
        }
    }
    func finish() { lock.withLock { active -= 1 } }
    func failed(_ error: Error) { lock.withLock { errors.append(String(describing: error)) } }
    func verify() {
        lock.withLock {
            precondition(errors.isEmpty, errors.joined(separator: ", "))
            precondition(active == 0 && maximumActive == 1 && loads == ["cold": 1, "other": 1])
        }
    }
}

@main
struct SignatureCacheSmoke {
    enum Invalid: Error { case changed }

    static func checkConcurrentHits(_ root: URL) throws {
        let cold = root.appendingPathComponent("Cold.app")
        let ready = root.appendingPathComponent("Ready.app")
        let other = root.appendingPathComponent("Other.app")
        for url in [cold, ready, other] {
            try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
            try Data("owned fixture".utf8).write(to: url.appendingPathComponent("resource"))
        }
        let cache = SignedBundleValidationCache<Int>()
        let initial = try cache.validated(ready) { 20 }
        precondition(initial == 20)
        let state = ConcurrentValidationState()
        let entered = DispatchSemaphore(value: 0)
        let release = DispatchSemaphore(value: 0)
        let readyDone = DispatchSemaphore(value: 0)
        let group = DispatchGroup()
        let queue = DispatchQueue.global(qos: .userInitiated)
        group.enter()
        queue.async {
            defer { group.leave() }
            do {
                let value = try cache.validated(cold) {
                    state.begin("cold"); defer { state.finish() }
                    entered.signal()
                    precondition(release.wait(timeout: .now() + 5) == .success)
                    return 10
                }
                precondition(value == 10)
            } catch { state.failed(error) }
        }
        precondition(entered.wait(timeout: .now() + 5) == .success)
        for (url, expected) in [(cold, 10), (other, 30)] {
            group.enter()
            queue.async {
                defer { group.leave() }
                do {
                    let value = try cache.validated(url) {
                        state.begin("other"); defer { state.finish() }
                        precondition(url == other, "The duplicate miss was not coalesced")
                        return 30
                    }
                    precondition(value == expected)
                } catch { state.failed(error) }
            }
        }
        group.enter()
        queue.async {
            defer { readyDone.signal(); group.leave() }
            do {
                let value = try cache.validated(ready) { throw Invalid.changed }
                precondition(value == 20)
            } catch { state.failed(error) }
        }
        let readyBypassedValidation = readyDone.wait(timeout: .now() + 0.5) == .success
        release.signal()
        precondition(group.wait(timeout: .now() + 5) == .success)
        precondition(readyBypassedValidation, "An unrelated validation blocked the ready cache lookup")
        state.verify()
        print("Signature concurrency: ready lookups bypass held validation; one full validator; duplicate misses coalesced.")
    }

    static func main() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("sage-signature-cache-" + UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let bundle = root.appendingPathComponent("Owned.app")
        try FileManager.default.createDirectory(at: bundle, withIntermediateDirectories: true)
        let file = bundle.appendingPathComponent("resource")
        try Data("original".utf8).write(to: file)
        let originalDate = try FileManager.default.attributesOfItem(atPath: file.path)[.modificationDate] as! Date
        let cache = SignedBundleValidationCache<Int>()
        var loads = 0
        func validate() throws -> Int {
            loads += 1
            guard try Data(contentsOf: file) == Data("original".utf8) else { throw Invalid.changed }
            return loads
        }
        let first = try cache.validated(bundle, load: validate)
        let second = try cache.validated(bundle, load: validate)
        precondition(second == first)
        let reusable = loads == 1
        if reusable {
            // Same length and restored mtime must still invalidate through
            // inode/change time; a failed full validation cannot be reused.
            try Data("modified".utf8).write(to: file)
            try FileManager.default.setAttributes([.modificationDate: originalDate], ofItemAtPath: file.path)
            do { _ = try cache.validated(bundle, load: validate); preconditionFailure("Changed resource reused a signature result") }
            catch Invalid.changed {}
            precondition(loads == 2)
            do { _ = try cache.validated(bundle, load: validate); preconditionFailure("Failed validation was cached") }
            catch Invalid.changed {}
            precondition(loads == 3)
            try Data("original".utf8).write(to: file, options: .atomic)
            _ = try cache.validated(bundle, load: validate)
            let restoredLoads = loads
            _ = try cache.validated(bundle, load: validate)
            precondition(loads == restoredLoads)
            let hidden = bundle.appendingPathComponent(".hidden")
            try Data("a".utf8).write(to: hidden)
            _ = try cache.validated(bundle, load: validate)
            precondition(loads == restoredLoads + 1)
            try Data("b".utf8).write(to: hidden)
            _ = try cache.validated(bundle, load: validate)
            precondition(loads == restoredLoads + 2)
            try FileManager.default.removeItem(at: hidden)
            _ = try cache.validated(bundle, load: validate)
            precondition(loads == restoredLoads + 3)
            let link = bundle.appendingPathComponent("external")
            try FileManager.default.createSymbolicLink(at: link, withDestinationURL: root)
            let beforeExternal = loads
            _ = try cache.validated(bundle, load: validate)
            _ = try cache.validated(bundle, load: validate)
            precondition(loads == beforeExternal + 2)
            try FileManager.default.removeItem(at: link)

            let changing = SignedBundleValidationCache<Int>()
            do {
                _ = try changing.validated(bundle) {
                    try Data("modified".utf8).write(to: file)
                    return 1
                }
                preconditionFailure("A result obtained across a bundle change was returned")
            } catch SignedBundleValidationCache<Int>.Failure.changedDuringValidation {}
            try Data("original".utf8).write(to: file, options: .atomic)
            let recovered = try changing.validated(bundle) { 2 }
            precondition(recovered == 2)
            try checkConcurrentHits(root)
        }
        let expired = SignedBundleValidationCache<Int>(maximumAge: .zero)
        let beforeExpiry = loads
        _ = try expired.validated(bundle, load: validate)
        _ = try expired.validated(bundle, load: validate)
        precondition(loads == beforeExpiry + 2)
        let bounded = SignedBundleValidationCache<Int>(maximumFiles: 1)
        let beforeBound = loads
        _ = try bounded.validated(bundle, load: validate)
        _ = try bounded.validated(bundle, load: validate)
        precondition(loads == beforeBound + 2)
        print("Signature cache contracts passed; local APFS reuse=\(reusable), changed/hidden/replaced resources, failed validation, external links, expiry and bounds checked.")

        if CommandLine.arguments.count == 2 {
            let application = URL(fileURLWithPath: CommandLine.arguments[1]).resolvingSymlinksInPath().standardizedFileURL
            let actual = SignedBundleValidationCache<Int>()
            var fullValidations = 0
            var requirement: SecRequirement?
            precondition(SecRequirementCreateWithString("anchor apple generic" as CFString, [], &requirement) == errSecSuccess)
            for attempt in 1...4 {
                let started = ContinuousClock.now
                _ = try actual.validated(application) {
                    fullValidations += 1
                    var code: SecStaticCode?
                    precondition(SecStaticCodeCreateWithPath(application as CFURL, [], &code) == errSecSuccess)
                    let status = SecStaticCodeCheckValidity(code!, SecCSFlags(rawValue: kSecCSCheckAllArchitectures | kSecCSCheckNestedCode | kSecCSStrictValidate), requirement)
                    guard status == errSecSuccess else { throw Invalid.changed }
                    return fullValidations
                }
                print("Actual bundle validation attempt=\(attempt) full_validations=\(fullValidations) elapsed=\(started.duration(to: .now))")
            }
        }
    }
}
