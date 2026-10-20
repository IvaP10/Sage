import AppKit
import CryptoKit
import Foundation
import Observation
import Speech

enum SetupPage: Int, CaseIterable {
    case welcome, model, voice, access, files, finish
    var title: String {
        switch self {
        case .welcome: "Welcome"
        case .model: "Model"
        case .voice: "Voice"
        case .access: "Apps & browser"
        case .files: "Files"
        case .finish: "Review"
        }
    }
}

private final class SetupLifecycleObserver: @unchecked Sendable {
    let center: NotificationCenter
    let token: NSObjectProtocol
    init(center: NotificationCenter, name: Notification.Name, handler: @escaping @Sendable (Notification) -> Void) {
        self.center = center
        token = center.addObserver(forName: name, object: nil, queue: .main, using: handler)
    }
    deinit { center.removeObserver(token) }
}

struct SetupRuntimeState: Equatable {
    var sessionID = ""
    var connected = false
    var checksAvailable = false
    var storageReady = false
    var modelRevision: UInt64?
    var modelName: String?
    var modelSelection = ""
    var busy = false
    var voiceBusy = false
}

@MainActor
@Observable
final class SetupCoordinator {
    var visible = false
    var page = SetupPage.welcome
    private(set) var ledger = SetupCheckLedger()
    private(set) var runtime = SetupRuntimeState()
    private(set) var selectedFolder: String?
    private(set) var accessibilityAllowed = false
    private(set) var accessibilityRequested = false
    private(set) var microphoneAllowed = false
    private(set) var speechAllowed = false
    private(set) var microphoneStatus = "Not requested"
    private(set) var speechStatus = "Not requested"
    private(set) var voiceRecording = false
    private(set) var voiceTranscript = ""
    private var exclusionsFingerprint = ""
    private var consideredFirstRun = false
    private let defaults: UserDefaults
    private let preferenceKey: String
    private var submissionOutbox: SetupSubmissionOutbox
    private var cancellationRequestIDs: [String] = []
    @ObservationIgnored private var cancellationRetry: Task<Void, Never>?
    @ObservationIgnored private let recorder = VoiceInputController()
    @ObservationIgnored private var voiceStartup: Task<Void, Never>?
    @ObservationIgnored private var lifecycleObservers: [SetupLifecycleObserver] = []
    @ObservationIgnored var onStartCheck: ((SetupComponent, String, String?, UInt64?) -> Void)?
    @ObservationIgnored var onCancelTask: ((String) -> Void)?
    @ObservationIgnored var onWithdrawSubmission: ((String) -> Void)?
    @ObservationIgnored var onCancelSubmission: ((SetupSubmissionIdentity, String) -> Void)?
    @ObservationIgnored var onVoiceCheckWillStart: (() -> Void)?
    @ObservationIgnored var onVoiceCheckDidStop: (() -> Void)?

    init(defaults: UserDefaults = .standard, profile: String? = nil) {
        self.defaults = defaults
        let profile = profile ?? (try? SageRuntimePaths.current().dataDirectory.path) ?? Bundle.main.bundleIdentifier ?? "Sage"
        preferenceKey = "setup.dismissed.v1." + Self.digest(profile)
        submissionOutbox = SetupSubmissionOutbox(defaults: defaults, key: "setup.submissions.v2." + Self.digest(profile))
        lifecycleObservers = [
            SetupLifecycleObserver(center: NSWorkspace.shared.notificationCenter, name: NSWorkspace.willSleepNotification) { [weak self] _ in
                Task { @MainActor in self?.cancelActiveCheck() }
            },
            SetupLifecycleObserver(center: DistributedNotificationCenter.default(), name: NSNotification.Name("com.apple.screenIsLocked")) { [weak self] _ in
                Task { @MainActor in self?.cancelActiveCheck() }
            },
        ]
    }

    func synchronize(_ state: SetupRuntimeState) {
        guard runtime != state else { return }
        let old = runtime
        runtime = state
        if old.sessionID != state.sessionID || (old.connected && !state.connected) {
            cancelActiveCheck()
            ledger.invalidateAll()
            ledger.changedSession()
        } else if old.modelRevision != state.modelRevision || old.modelSelection != state.modelSelection {
            modelWillChange()
        }
        retryCancellations()
    }

    func considerFirstRun(hasHistory: Bool, canPresent: Bool) {
        guard !consideredFirstRun, runtime.connected, runtime.storageReady else { return }
        consideredFirstRun = true
        guard !defaults.bool(forKey: preferenceKey) else { return }
        if hasHistory || !canPresent { defaults.set(true, forKey: preferenceKey); return }
        open()
    }

    func open() { visible = true; page = .welcome; refreshPermissions() }

    func go(to page: SetupPage) { cancelActiveCheck(); self.page = page }

    func discardUnsubmitted(_ id: String) { ledger.discardUnsubmitted(id) }

    func recognizes(_ id: String) -> Bool { ledger.recognizes(id) }

    /// Called and flushed before the first byte of a setup submission is sent.
    func stageSubmission(id: String, digest: String) -> Bool {
        guard ledger.active?.id == id, ledger.active?.component.submitsTask == true else {
            ledger.discardUnsubmitted(id)
            return false
        }
        guard let identity = SetupSubmissionIdentity(id: id, digest: digest),
              submissionOutbox.stage(identity) else {
            ledger.fail(id, message: "Waiting for pending setup checks to stop. Reconnect Sage and try again.")
            ledger.discardUnsubmitted(id)
            return false
        }
        return true
    }

    func recognizesCancellation(_ requestID: String) -> Bool { cancellationRequestIDs.contains(requestID) }

    func acceptCancellation(_ json: String) -> Bool {
        struct Reply: Decodable {
            struct Cancellation: Decodable {
                let id: String; let submission_digest: String; let stop_recorded: Bool
            }
            let setup_check_cancelled: Cancellation
        }
        guard json.utf8.count <= 1_024, let data = json.data(using: .utf8),
              let reply = try? JSONDecoder().decode(Reply.self, from: data) else { return false }
        let cancelled = reply.setup_check_cancelled
        if cancelled.stop_recorded,
           submissionOutbox.acknowledge(id: cancelled.id, digest: cancelled.submission_digest) {
            ledger.acknowledgedCancellation(cancelled.id)
        }
        return true
    }

    private func retryCancellations() {
        guard runtime.connected, runtime.checksAvailable, runtime.storageReady,
              !submissionOutbox.pending.isEmpty else {
            cancellationRetry?.cancel(); cancellationRetry = nil
            return
        }
        guard cancellationRetry == nil else { return }
        cancellationRetry = Task { [weak self] in
            while !Task.isCancelled {
                guard let self, self.runtime.connected, self.runtime.checksAvailable,
                      self.runtime.storageReady, !self.submissionOutbox.pending.isEmpty else { break }
                for identity in self.submissionOutbox.pending {
                    let requestID = UUID().uuidString.lowercased()
                    self.cancellationRequestIDs.append(requestID)
                    if self.cancellationRequestIDs.count > 128 { self.cancellationRequestIDs.removeFirst() }
                    self.onCancelSubmission?(identity, requestID)
                }
                do { try await Task.sleep(for: .seconds(2)) } catch { return }
            }
            self?.cancellationRetry = nil
        }
    }

    func close() {
        cancelActiveCheck()
        visible = false
        defaults.set(true, forKey: preferenceKey)
        voiceTranscript = ""
    }

    func modelWillChange() {
        if ledger.active?.component == .model { cancelActiveCheck() }
        ledger.invalidate(.model)
    }

    func refreshPermissions() {
        accessibilityAllowed = AccessibilityDictationTarget.isAccessibilityTrusted
        accessibilityRequested = AccessibilityDictationTarget.accessibilityWasRequested
        microphoneAllowed = recorder.microphoneAuthorization == .authorized
        speechAllowed = recorder.speechAuthorization == .authorized
        microphoneStatus = switch recorder.microphoneAuthorization {
        case .authorized: "Allowed"
        case .notDetermined: "Not requested"
        case .restricted: "Restricted"
        case .denied: "Denied"
        @unknown default: "Not available"
        }
        speechStatus = switch recorder.speechAuthorization {
        case .authorized: "Allowed"
        case .notDetermined: "Not requested"
        case .restricted: "Restricted"
        case .denied: "Denied"
        @unknown default: "Not available"
        }
        let exclusions = UserDefaults.standard.string(forKey: ScreenObservationExclusionPolicy.settingsKey) ?? ""
        let fingerprint = Self.digest(exclusions)
        if exclusionsFingerprint != fingerprint || !accessibilityAllowed { ledger.invalidate(.appControls) }
        exclusionsFingerprint = fingerprint
        if !microphoneAllowed || !speechAllowed { ledger.invalidate(.voice) }
    }

    func requestAccessibility() {
        accessibilityAllowed = AccessibilityDictationTarget.requestAccessibilityAccess()
        accessibilityRequested = AccessibilityDictationTarget.accessibilityWasRequested
        ledger.invalidate(.appControls)
    }

    func openSystemSettings() {
        if let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.systempreferences") {
            NSWorkspace.shared.open(url)
        }
    }

    func chooseFolder() {
        guard ledger.active == nil else { return }
        let picker = NSOpenPanel()
        picker.canChooseDirectories = true
        picker.canChooseFiles = false
        picker.allowsMultipleSelection = false
        picker.message = "Choose a folder for a read-only check of up to 16 names. This does not add permanent file access."
        picker.prompt = "Choose folder"
        if picker.runModal() == .OK, let url = picker.url {
            selectedFolder = url.path
            ledger.invalidate(.files)
        }
    }

    func context(for component: SetupComponent) -> String {
        switch component {
        case .voice: return "voice:" + Locale.current.identifier
        case .model:
            guard let revision = runtime.modelRevision, runtime.modelName != nil else { return "" }
            return runtime.sessionID + ":model:\(revision):" + runtime.modelSelection
        case .files:
            guard let selectedFolder else { return "" }
            return runtime.sessionID + ":folder:" + Self.digest(selectedFolder)
        case .appControls: return runtime.sessionID + ":app:" + exclusionsFingerprint
        case .browser: return runtime.sessionID + ":browser"
        }
    }

    func canCheck(_ component: SetupComponent) -> Bool {
        guard ledger.canBegin, !runtime.busy else { return false }
        if component.submitsTask && !submissionOutbox.canStage { return false }
        if component == .voice { return !runtime.voiceBusy }
        guard runtime.connected, runtime.checksAvailable, runtime.storageReady else { return false }
        if component == .model { return runtime.modelName != nil && runtime.modelRevision != nil }
        if component == .files { return selectedFolder != nil }
        if component == .appControls { return accessibilityAllowed }
        return true
    }

    func begin(_ component: SetupComponent) {
        refreshPermissions()
        guard canCheck(component), let id = ledger.begin(component, context: context(for: component)) else { return }
        if component == .voice { startVoice(id: id); return }
        onStartCheck?(component, id, selectedFolder, runtime.modelRevision)
    }

    func cancelActiveCheck(message: String = "Check stopped.") {
        if let check = ledger.active, check.component.submitsTask {
            submissionOutbox.cancel(check.id)
            onWithdrawSubmission?(check.id)
        }
        let task = ledger.cancel(message: message)
        stopVoice()
        if let task { onCancelTask?(task) }
        retryCancellations()
    }

    func tick() {
        if let check = ledger.active, check.deadline <= Date() { cancelActiveCheck(message: "The check timed out. Try again when the component is available.") }
        if ledger.active?.component != .voice { stopVoice() }
    }

    func record(for component: SetupComponent) -> SetupCheckRecord { ledger.records[component] ?? SetupCheckRecord() }
    func isFresh(_ component: SetupComponent, now: Date = Date()) -> Bool {
        record(for: component).isFresh(context: context(for: component), now: now)
    }

    func acceptTask(requestID: String, taskID: String) -> Bool {
        if submissionOutbox.pending.contains(where: { $0.id == requestID }) {
            onCancelTask?(taskID)
            retryCancellations()
            return true
        }
        let component = ledger.active?.component ?? .model
        let disposition = ledger.acceptTask(requestID: requestID, taskID: taskID, context: context(for: component))
        if disposition == .cancel {
            submissionOutbox.cancel(requestID)
            onCancelTask?(taskID)
            retryCancellations()
        }
        return disposition != .unrelated
    }

    func acceptTaskEvidence(_ evidence: SetupTaskEvidence) {
        guard let check = ledger.active else { return }
        let component = check.component
        if check.taskID == evidence.taskID && evidence.state != .active { submissionOutbox.complete(check.id) }
        ledger.acceptTaskEvidence(evidence, context: context(for: component))
    }

    func fail(_ requestID: String, message: String) {
        if let check = ledger.active, check.id == requestID, check.component.submitsTask {
            submissionOutbox.cancel(requestID)
            onWithdrawSubmission?(requestID)
            if let task = ledger.cancel(message: message) { onCancelTask?(task) }
        } else { ledger.fail(requestID, message: message) }
        stopVoice()
        retryCancellations()
    }

    func acceptProbe(_ json: String) -> Bool {
        struct Envelope: Decodable { let setupCheck: Probe; enum CodingKeys: String, CodingKey { case setupCheck = "setup_check" } }
        struct Probe: Decodable {
            let id: String; let kind: String; let checkedAt: Int64; let expiresAt: Int64; let binding: String; let controlCount: Int?
            enum CodingKeys: String, CodingKey {
                case id, kind; case checkedAt = "checked_at_unix_ms"; case expiresAt = "expires_at_unix_ms"
                case binding = "binding_sha256"; case controlCount = "control_count"
            }
        }
        guard json.utf8.count <= 4_096, let data = json.data(using: .utf8),
              let envelope = try? JSONDecoder().decode(Envelope.self, from: data) else { return false }
        let probe = envelope.setupCheck
        let component: SetupComponent
        switch probe.kind { case "browser": component = .browser; case "app_controls": component = .appControls; default: return false }
        return ledger.acceptProbe(id: probe.id, component: component, context: context(for: component), binding: probe.binding,
            checkedAt: Date(timeIntervalSince1970: Double(probe.checkedAt) / 1_000),
            expiresAt: Date(timeIntervalSince1970: Double(probe.expiresAt) / 1_000), controlCount: probe.controlCount)
    }

    private func startVoice(id: String) {
        onVoiceCheckWillStart?()
        voiceTranscript = ""
        recorder.onTranscript = { [weak self] text in
            guard let self, self.ledger.active?.id == id else { return }
            self.voiceTranscript = String(text.prefix(4_096))
        }
        recorder.onStateChange = { [weak self] state in
            guard let self, self.ledger.active?.id == id else { return }
            self.voiceRecording = state == .listening(.dictation)
        }
        recorder.onCommand = { [weak self] text, _ in
            guard let self else { return }
            self.ledger.acceptVoice(id: id, context: self.context(for: .voice), text: text)
            self.stopVoice()
        }
        recorder.onEmptyCommand = { [weak self] in self?.fail(id, message: "No speech was recognized. Try a short sentence.") }
        recorder.onError = { [weak self] message in self?.fail(id, message: message) }
        voiceStartup = Task { [weak self] in
            guard let self else { return }
            await self.recorder.startFromMicrophoneButton(dictation: true)
        }
    }

    func finishVoice() { recorder.finishCurrentCommand() }

    private func stopVoice() {
        guard voiceStartup != nil || voiceRecording else { return }
        voiceStartup?.cancel(); voiceStartup = nil
        recorder.stop()
        recorder.onTranscript = nil; recorder.onStateChange = nil; recorder.onCommand = nil
        recorder.onEmptyCommand = nil; recorder.onError = nil
        voiceRecording = false
        onVoiceCheckDidStop?()
    }

    private static func digest(_ text: String) -> String {
        SHA256.hash(data: Data(text.utf8)).map { String(format: "%02x", $0) }.joined()
    }
}
