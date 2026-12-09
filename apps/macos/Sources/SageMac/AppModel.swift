import AppKit
import AVFoundation
import CoreFoundation
import Foundation
import Observation
import Speech

struct LearningCandidate: Identifiable, Hashable {
    let id: String
    let kind: String
    let role: String
    let label: String
    let systemID: String
    let systemFingerprint: String
    let systemLabel: String

    var decisionID: String { "learning:\(systemFingerprint):\(id)" }
}

struct SagePeerCandidateRecord: Identifiable, Equatable {
    let id: String
    let pairingAddress: String
    let expiresAtUnixMs: Int64

    var shortID: String { String(id.prefix(16)) }
}

struct SagePeerInvitationRecord: Equatable {
    let operationID: String
    let invitationID: String
    let qrPayload: String
    let inviterID: String?
    let expiresAtUnixMs: Int64
}

struct SagePeerConfirmationRecord: Identifiable, Equatable {
    let operationID: String
    let challengeID: String
    let phase: String
    let peerID: String
    let authenticationCode: String
    let expiresAtUnixMs: Int64

    var id: String { challengeID }
}

enum SageInteractionMode: String, CaseIterable, Identifiable {
    case guide
    case assist
    case autonomous

    var id: String { rawValue }

    var label: String {
        switch self {
        case .guide: "Guide"
        case .assist: "Assist"
        case .autonomous: "Autonomous"
        }
    }

    var description: String {
        switch self {
        case .guide: "Read-only inspection and explanations. Sage will not perform operations."
        case .assist: "Carry out requested operations with the usual approvals."
        case .autonomous: "Continue a delegated goal within its existing scopes and approvals."
        }
    }
}

@MainActor
@Observable
final class AppModel {
    let airDropTransfer = AirDropTransferController()
    let companionSharing = SageCompanionSharingState()
    let companionAvailability = SageCompanionAvailability()
    var companionSharingAvailable: Bool { connectionState == .connected && client.supportsCompanionSessions }
    var companionReconnectAvailable: Bool { companionSharingAvailable && client.supportsCompanionReconnect }
    private(set) var terminatingForQuit = false
    @ObservationIgnored private var companionEventTask: Task<Void, Never>?
    @ObservationIgnored private var taskSnapshotRevision: UInt64 = 0
    private struct CompanionEnvelope: Sendable { let sessionID: String; let requestID: String; let json: String }
    private(set) var deviceDirectory: SageDeviceDirectory?
    private(set) var deviceDirectoryBusy = false
    private(set) var deviceDirectoryStatus = ""
    private(set) var lastSavedDeviceID: String?
    private(set) var lastSavedDeviceRevision: UInt64?
    @ObservationIgnored private var deviceDirectoryRequestID: String?
    @ObservationIgnored private var savingDeviceProfile = false
    @ObservationIgnored private var pendingDeviceProfileID: String?
    @ObservationIgnored private var deviceDirectoryDeadline: Task<Void, Never>?
    var deviceDirectoryAvailable: Bool { connectionState == .connected && client.supportsDeviceDirectory }
    private struct TaskMetadata: Codable {
        var title: String?
        var pinned = false
        var deleted = false
    }

    enum ConnectionState: Equatable {
        case starting
        case connected
        case failed(String)

        var label: String {
            switch self {
            case .starting: "Starting local core…"
            case .connected: "Local core connected"
            case .failed(let message): message
            }
        }
    }

    var connectionState: ConnectionState = .starting
    var tasks: [Sage_Ipc_V2_TaskUpdate] = []
    private(set) var fileActivity: FileActivityPresentation?
    var supportsFileActivity: Bool { connectionState == .connected && !storageLocked && client.supportsFileActivity }
    private(set) var storedData: StoredDataPresentation?
    var supportsStoredData: Bool { connectionState == .connected && client.supportsStoredData }
    private(set) var browserCompanionConnected = false
    private(set) var browserConnectionCheckedAt: Date?
    var timeline: [Sage_Ipc_V2_AgentEvent] = []
    enum UserDecision: Identifiable {
        case approval(Sage_Ipc_V2_ApprovalRequest)
        case question(Sage_Ipc_V2_QuestionRequest)
        case learning(LearningCandidate)
        case controllerDraft(ControllerDraftRecord)
        var id: String {
            switch self {
            case .approval(let value): value.approvalID
            case .question(let value): value.questionID
            case .learning(let value): value.decisionID
            case .controllerDraft(let value): "controller:\(value.id)"
            }
        }
        var taskID: String {
            switch self {
            case .approval(let value): value.taskID
            case .question(let value): value.taskID
            case .learning, .controllerDraft: ""
            }
        }
        var expiresAt: Int64 {
            switch self {
            case .approval(let value): value.expiresAtUnixMs
            case .question(let value): value.expiresAtUnixMs
            case .learning, .controllerDraft: Int64.max
            }
        }
    }
    var pendingDecision: UserDecision?
    private(set) var decisionCount = 0
    private(set) var resolvingDecision = false
    private var decisionInbox: [String: UserDecision] = [:]
    private var deferredDecisions: Set<String> = []
    var composerText = "" { didSet { if oldValue != composerText { invalidateConversationView() } } }
    var taskFolders: [String] = []
    var storageLocked = true
    private(set) var modelConfiguration: Sage_Ipc_V2_ModelConfigurationState?
    private(set) var modelConfigurationBusy = false
    private(set) var modelConfigurationStatus = ""
    var modelConnectionEditorPresented = false
    private(set) var editingModelConnection: Sage_Ipc_V2_ModelConnectionInfo?
    private var modelConfigurationRequestID: String?
    private var modelConfigurationSaving = false
    private var openModelEditorAfterLoad = false
    var modelSetupAvailable: Bool { connectionState == .connected && client.supportsModelConfiguration }
    private var historyAccess = ProtectedHistoryAccess()
    var isOpeningProtectedHistory: Bool { storageLocked && (historyAccess.isPending || isSubmitting) }
    var selectedTaskID: String? { didSet { if oldValue != selectedTaskID { invalidateConversationView() } } }
    var selectedConversationID: String? {
        didSet {
            if oldValue != selectedConversationID {
                fileActivity = nil
                storedData = nil
                historyRequests.reset()
                historyRefresh?.reset()
                loadedHistoryConversationID = nil
                navigationMetadata = nil
                messages = []
                invalidateConversationView()
            }
        }
    }
    private let conversationNavigation = ConversationNavigationState()
    private var historyRequests = ConversationHistoryRequests()
    private var loadedHistoryConversationID: String?
    private var navigationMetadata: NavigationConversation? {
        didSet { if oldValue != navigationMetadata { invalidateConversationView() } }
    }
    private(set) var conversationRenderRevision = UUID().uuidString.lowercased()
    @ObservationIgnored private weak var conversationWindow: NSWindow?
    @ObservationIgnored var onOpenMainConversation: (@MainActor () -> Void)?
    var conversations: [ConversationRecord] = []
    var messages: [ConversationMessage] = [] { didSet { if oldValue != messages { invalidateConversationView() } } }
    var memories: [MemoryRecord] = []
    var memoryEnabled = true
    var skills: [SkillRecord] = []
    var skillPreview: SkillPreviewRecord?
    var workflows: [WorkflowRecord] = []
    var schedules: [ScheduleRecord] = []
    var routineLearningEnabled = false
    var routines: [RoutineRecord] = []
    var routineFamilies: [RoutineFamilyRecord] = []
    var worldModelSnapshotJSON = ""
    var worldModelStatus = ""
    var upnpRendererCandidates: [RendererCandidateRecord] = []
    var upnpRendererTransportStates: [String: String] = [:]
    var upnpRendererProtocolSummaries: [String: String] = [:]
    var sagePeerCandidates: [SagePeerCandidateRecord] = []
    var peerPairingInvitation: SagePeerInvitationRecord?
    var peerPairingConfirmation: SagePeerConfirmationRecord?
    var peerPairingStatus = ""
    var peerPairingQRInput = ""
    var selectedPeerCandidateID: String?
    private(set) var currentPeerPairingOperationID: String?
    private(set) var peerPairingBusy = false
    @ObservationIgnored private var peerPairingRequestIDs: Set<String> = []
    @ObservationIgnored private var peerDiscoveryRequestID: String?
    private(set) var peerDiscoveryBusy = false
    private(set) var worldModelBusy = false
    var sagePeerDiscoveryAvailable: Bool {
        connectionState == .connected && client.supportsSagePeerDiscovery
    }
    var sagePeerPairingAvailable: Bool {
        connectionState == .connected && client.supportsSagePeerPairing
    }

    var canJoinSagePeerInvitation: Bool {
        guard sagePeerPairingAvailable, !peerPairingBusy, !peerPairingQRInput.isEmpty,
              peerPairingQRInput.utf8.count <= 512 else { return false }
        if peerPairingQRInput.hasPrefix("sage-direct:") {
            return client.supportsDirectCompanionPairing
        }
        return sagePeerCandidates.contains { $0.id == selectedPeerCandidateID }
    }
    var goalBuilderPresented = false
    var fileStreamCopyPresented = false
    private(set) var fileStreamCopyStatus = ""
    private(set) var fileStreamCopyNeedsRetry = false
    private(set) var goalSystems: [GoalSystemOption] = []
    var selectedGoalSystemID = ""
    private(set) var goalCapabilities: [GoalCapabilityOption] = []
    var selectedGoalCapabilityID = ""
    var goalStatus = ""
    private(set) var goalPlanPreview: GoalPlanPreview?
    private(set) var goalSubmissionNeedsRetry = false
    var controllerDraftTaskID: String?
    var controllerDraftStatus = ""
    var controllerDrafts: [ControllerDraftRecord] = []
    private enum ControllerRequest {
        case compile(taskID: String)
        case inspect(id: String)
        case review(id: String)
        case run(id: String)
    }
    private var controllerRequest: ControllerRequest?
    private enum GoalRequest {
        case list
        case system
        case preview
        case run
        case fileStreamCopy
    }
    @ObservationIgnored private var goalRequest: GoalRequest?
    @ObservationIgnored private var preparedGoalSynthesisPayload: Data?
    @ObservationIgnored private var goalRunSubmissionID: String?
    @ObservationIgnored private var goalRunSubmissionPayload: Data?
    @ObservationIgnored private var fileStreamCopySubmissionID: String?
    @ObservationIgnored private var fileStreamCopySubmissionPayload: Data?
    private(set) var learningCandidates: [LearningCandidate] = []
    private(set) var learningSessionID: String?
    private(set) var learningApprovedCandidate: LearningCandidate?
    private(set) var learningExpiresAt: Date?
    var settingsVisible = false
    var setup = SetupCoordinator()
    var composerFocusToken = UUID()
    var renameFocusToken = UUID()
    var editingTaskID: String?
    var editingTaskTitle = ""
    var deleteCandidateID: String?
    var deleteCandidateTitle = ""
    var errorMessage: String?
    var voiceState: VoiceInputController.State = .idle
    var voiceTranscript = ""
    var voiceNotice: String?
    var companionShortcutPreference = UserDefaults.standard.string(forKey: "companionShortcutPreference")
        ?? "command_option_tap"
    var companionShortcutStatus = "Starting…"
    private(set) var desktopCompanionEnabled = UserDefaults.standard.bool(forKey: "desktopCompanionEnabled")
    @ObservationIgnored var onDesktopCompanionPreferenceChange: (@MainActor (Bool) -> Void)?
    @ObservationIgnored var onCompanionShortcutPreferenceChange: (@MainActor (String) -> Void)?
    var dictationShortcutPreference = UserDefaults.standard.string(forKey: "dictationShortcutPreference")
        ?? "control_option_d"
    var dictationShortcutStatus = "Starting…"
    var dictationStatus = "Ready"
    @ObservationIgnored var onDictationShortcutPreferenceChange: (@MainActor (String) -> Void)?
    var dictationFieldControlEnabled = UserDefaults.standard.bool(forKey: "dictationFieldControlEnabled")
    var dictationFieldControlStatus = "Hidden"
    @ObservationIgnored var onDictationFieldControlPreferenceChange: (@MainActor (Bool) -> Void)?
    var interactionMode = UserDefaults.standard.string(forKey: "interactionMode") ?? SageInteractionMode.assist.rawValue
    private(set) var interactionModeReady = false
    private(set) var interactionModeStatus = "Not synchronized"
    @ObservationIgnored private var interactionModePending = UserDefaults.standard.bool(forKey: "interactionModePending")
    private var interactionModeSyncRevision = 0
    private var interactionModeSyncTask: Task<Void, Never>?
    private(set) var isSpeaking = false
    var wakeWordEnabled = UserDefaults.standard.object(forKey: "wakeWordEnabled") as? Bool ?? false
    private var wakeWordRevision = UUID()
    var wakePhrase = UserDefaults.standard.string(forKey: "wakePhrase") ?? "Hey Sage"
    var spokenRepliesEnabled = UserDefaults.standard.object(forKey: "spokenRepliesEnabled") as? Bool ?? true
    var speechVoicePreference = UserDefaults.standard.string(forKey: "speechVoicePreference") ?? "system"
    private(set) var isSubmitting = false
    private(set) var draftActive = false
    private(set) var streamedResponses: [String: String] = [:]
    private(set) var editorGuidance: [String: String] = [:]
    private(set) var stoppingTaskIDs: Set<String> = []
    private(set) var stoppingAllTasks = false
    var refreshNotice: String?
    private(set) var intentPreview: Sage_Ipc_V2_IntentPreview?
    private let intentStreamID = UUID().uuidString.lowercased()
    private var intentRevision: UInt64 = 0
    private var voiceStreamActive = false
    private var voiceStreamPrefixSubmitted = false
    private var streamedVoicePrefixText: String?
    private var activeStreamedVoiceTaskID: String?
    private var streamedPrefixRequestIDs: Set<String> = []
    private var streamedFinalRequestIDs: Set<String> = []
    @ObservationIgnored private var intentPreparation: Task<Void, Never>?

    private let supervisor = CoreSupervisor()
    private let client = SageCoreClient()
    private var reconnecting = false
    private var unconfirmedRequest: String?
    private let platformAdapter = PlatformAdapter()
    private let voiceOverlay = OverlayWindowController()
    private let voiceInput = VoiceInputController()
    private let speechOutput = SpeechOutputController()
    private var dictationTarget: AccessibilityDictationTarget?
    private var universalDictationActive = false
    @ObservationIgnored private var universalDictationStartup: Task<Void, Never>?
    private var voiceTurnGeneration = 0
    private var voiceRequestGenerations: [String: Int] = [:]
    private var detachedVoiceRequestIDs: Set<String> = []
    private var voiceTaskGenerations: [String: Int] = [:]
    private var voiceSentenceBuffers: [String: ResponseSentenceBuffer] = [:]
    private var activeSpeechTaskID: String?
    private var taskMetadata: [String: TaskMetadata] = [:]
    private var timelinesByTaskID = BoundedTimelineCache<Sage_Ipc_V2_AgentEvent>()
    private var lastSubmittedRequest = ""
    private var lastSubmittedAt: Date?
    private var started = false
    @ObservationIgnored private var snapshotRefresh: PresentationRefreshCoordinator?
    @ObservationIgnored private var historyRefresh: PresentationRefreshCoordinator?
    @ObservationIgnored private var responsePresentation: Task<Void, Never>?
    @ObservationIgnored private var pendingResponseText: [String: String] = [:]
    @ObservationIgnored private var receivedTaskSnapshot = false

    init() {
        setup.onStartCheck = { [weak self] component, id, folder, revision in
            self?.runSetupCheck(component, id: id, folder: folder, revision: revision)
        }
        setup.onCancelTask = { [weak self] id in self?.cancel(taskID: id) }
        setup.onWithdrawSubmission = { [weak self] id in self?.client.withdrawSetupSubmission(id) }
        setup.onCancelSubmission = { [weak self] identity, requestID in
            Task { [weak self] in
                guard let self else { return }
                var request = Sage_Ipc_V2_WorldModelCommand()
                request.operation = "cancel_setup_check"
                request.id = identity.id
                request.json = "{\"submission_digest\":\"\(identity.digest)\"}"
                try? await self.client.worldModel(request, requestID: requestID)
            }
        }
        setup.onVoiceCheckWillStart = { [weak self] in
            self?.stopCurrentSpokenReply(resumeWakeListening: false)
            self?.voiceInput.pauseWakeListening()
        }
        setup.onVoiceCheckDidStop = { [weak self] in
            if NSApplication.shared.isActive { self?.voiceInput.resumeWakeListeningAfterSpeech() }
        }
        if SageInteractionMode(rawValue: interactionMode) == nil {
            interactionMode = SageInteractionMode.assist.rawValue
            UserDefaults.standard.set(interactionMode, forKey: "interactionMode")
        }
        if SpeechVoiceOption.available.contains(where: { $0.id == speechVoicePreference }) {
            speechOutput.setVoice(identifier: speechVoicePreference == "system" ? nil : speechVoicePreference)
        } else {
            speechVoicePreference = "system"
            UserDefaults.standard.set("system", forKey: "speechVoicePreference")
            speechOutput.setVoice(identifier: nil)
        }
        if let data = UserDefaults.standard.data(forKey: Self.taskMetadataKey),
           let saved = try? JSONDecoder().decode([String: TaskMetadata].self, from: data) {
            taskMetadata = saved
        }
    }

    private static let taskMetadataKey = "taskMetadata.v1"

    func openSetup() {
        settingsVisible = false
        synchronizeSetup()
        setup.open()
        if modelSetupAvailable { refreshModelConfiguration() }
    }

    func refreshSetupStatus() { synchronizeSetup(); setup.refreshPermissions() }

    private func synchronizeSetup() {
        let state = modelConfiguration
        let selected = state?.connections.first(where: { $0.connectionID == state?.selectedConnectionID && !$0.removalPending })
        let modelName: String?
        if let state, !state.storageLocked, state.selection == .modelSelectionConnection { modelName = selected?.name }
        else if let state, !state.storageLocked, state.selection == .modelSelectionStartup, state.startupAvailable { modelName = state.startupDisplayName }
        else { modelName = nil }
        setup.synchronize(SetupRuntimeState(
            sessionID: client.sessionID, connected: connectionState == .connected,
            checksAvailable: client.supportsSetupChecks, storageReady: !storageLocked,
            modelRevision: state.flatMap { $0.storageLocked ? nil : $0.revision },
            modelName: modelName,
            modelSelection: "\(state?.selection.rawValue ?? 0):\(state?.selectedConnectionID ?? "")",
            busy: isSubmitting || modelConfigurationBusy || worldModelBusy || pendingDecision != nil,
            voiceBusy: universalDictationActive || (voiceState != .idle && voiceState != .wakeListening)
        ))
    }

    private func runSetupCheck(_ component: SetupComponent, id: String, folder: String?, revision: UInt64?) {
        let session = client.sessionID
        Task { [weak self] in
            guard let self else { return }
            guard setup.ledger.active?.id == id else { setup.discardUnsubmitted(id); return }
            guard connectionState == .connected, client.sessionID == session else {
                setup.fail(id, message: "Reconnect Sage and run the check again."); return
            }
            do {
                if component == .model || component == .files {
                    try await client.submitTask("", folders: component == .files ? folder.map { [$0] } ?? [] : [],
                        requestID: id, modelConnectionCheck: component == .model,
                        expectedModelRevision: component == .model ? revision ?? 0 : 0,
                        setupFolderCheck: component == .files,
                        onRequestIDStaged: { [weak self] staged in
                            guard let self else { return }
                            if self.setup.ledger.active?.id != staged {
                                self.client.withdrawSetupSubmission(staged)
                                self.setup.discardUnsubmitted(staged)
                            }
                        }, onSetupSubmissionStaged: { [weak self] staged, digest in
                            self?.setup.stageSubmission(id: staged, digest: digest) == true
                        })
                } else {
                    var request = Sage_Ipc_V2_WorldModelCommand()
                    request.id = id
                    request.operation = component == .browser ? "check_setup_browser" : "check_setup_accessibility"
                    try await client.worldModel(request, requestID: id)
                }
            } catch {
                setup.fail(id, message: error.localizedDescription)
            }
        }
    }

    private func updateSetupTaskEvidence() {
        guard let id = setup.ledger.active?.taskID, let task = tasks.first(where: { $0.taskID == id }) else { return }
        let state: SetupTaskState
        switch task.status {
        case .answered: state = .answered
        case .succeeded: state = .succeeded
        case .failed, .cancelled, .partial, .interrupted: state = .failed
        default: state = .active
        }
        setup.acceptTaskEvidence(SetupTaskEvidence(taskID: task.taskID, state: state,
            totalActions: task.totalActions, verifiedActions: task.completedActions, finalOutcome: task.finalOutcome))
    }

    var visibleTasks: [Sage_Ipc_V2_TaskUpdate] {
        var seen = Set<String>()
        let visible = Set(conversations.map(\.id))
        return tasks.filter { task in
            let id = task.conversationID.isEmpty ? task.taskID : task.conversationID
            return (conversations.isEmpty || visible.contains(id)) && seen.insert(id).inserted
        }
            .enumerated()
            .filter { !((taskMetadata[$0.element.taskID]?.deleted) ?? false) }
            .sorted { lhs, rhs in
                let lhsPinned = isPinned(lhs.element.taskID)
                let rhsPinned = isPinned(rhs.element.taskID)
                if lhsPinned != rhsPinned { return lhsPinned }
                return lhs.offset < rhs.offset
            }
            .map(\.element)
    }

    func displayTitle(for task: Sage_Ipc_V2_TaskUpdate) -> String {
        let title = taskMetadata[task.taskID]?.title?.trimmingCharacters(in: .whitespacesAndNewlines)
        if let title, !title.isEmpty { return title }
        if let conversation = conversations.first(where: { $0.id == task.conversationID }) {
            return ConversationTitle.displayTitle(conversation.title, request: task.request)
        }
        return ConversationTitle.suggested(from: task.request)
    }

    func isPinned(_ taskID: String) -> Bool {
        if let task = tasks.first(where: { $0.taskID == taskID }), let conversation = conversations.first(where: { $0.id == task.conversationID }) { return conversation.pinned }
        return taskMetadata[taskID]?.pinned ?? false
    }

    func selectTask(_ taskID: String) {
        if setup.visible { setup.close() }
        guard tasks.contains(where: { $0.taskID == taskID }) else { return }
        selectedTaskID = taskID
        let conversationID = tasks.first(where: { $0.taskID == taskID })?.conversationID ?? ""
        selectedConversationID = conversationID.isEmpty ? nil : conversationID
        messages = []
        refreshConversationMessages()
        settingsVisible = false
        draftActive = false
        editingTaskID = nil
        timeline = timelinesByTaskID.events(for: taskID)
        composerText = ""
    }

    func beginRename(_ task: Sage_Ipc_V2_TaskUpdate) {
        settingsVisible = false
        editingTaskID = task.taskID
        editingTaskTitle = displayTitle(for: task)
        renameFocusToken = UUID()
    }

    func commitRename() {
        guard let taskID = editingTaskID else { return }
        let title = editingTaskTitle.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !title.isEmpty else {
            editingTaskID = nil
            return
        }
        guard let task = tasks.first(where: { $0.taskID == taskID }) else {
            editingTaskID = nil
            return
        }
        if title == task.request {
            taskMetadata[taskID]?.title = nil
        } else {
            var metadata = taskMetadata[taskID] ?? TaskMetadata()
            metadata.title = title
            taskMetadata[taskID] = metadata
        }
        persistTaskMetadata()
        if let task = tasks.first(where: { $0.taskID == taskID }) { updateConversation(task, title: title) }
        editingTaskID = nil
    }

    func cancelRename() {
        editingTaskID = nil
    }

    func togglePinned(_ taskID: String) {
        if let task = tasks.first(where: { $0.taskID == taskID }) { updateConversation(task, pinned: !isPinned(taskID)); return }
        var metadata = taskMetadata[taskID] ?? TaskMetadata()
        metadata.pinned.toggle()
        taskMetadata[taskID] = metadata
        persistTaskMetadata()
    }

    func requestDelete(_ task: Sage_Ipc_V2_TaskUpdate) {
        editingTaskID = nil
        deleteCandidateID = task.taskID
        deleteCandidateTitle = displayTitle(for: task)
    }

    func cancelDelete() {
        deleteCandidateID = nil
        deleteCandidateTitle = ""
    }

    func confirmDelete() {
        guard let taskID = deleteCandidateID else { return }
        if let task = tasks.first(where: { $0.taskID == taskID }) { updateConversation(task, archived: true) }
        if let task = tasks.first(where: { $0.taskID == taskID }), !isFinished(task.status) {
            cancel(taskID: taskID)
        }
        var metadata = taskMetadata[taskID] ?? TaskMetadata()
        metadata.deleted = true
        taskMetadata[taskID] = metadata
        persistTaskMetadata()
        if selectedTaskID == taskID {
            selectedTaskID = nil
            selectedConversationID = nil
            messages = []
            draftActive = true
            timeline = []
            composerText = ""
            focusComposer()
        }
        cancelDelete()
    }

    func start() async {
        guard !started else { return }
        terminatingForQuit = false
        started = true
        configureVoiceInput()
        let (companionEvents, companionContinuation) = AsyncStream<CompanionEnvelope>.makeStream(bufferingPolicy: .bufferingOldest(64))
        companionEventTask?.cancel()
        companionEventTask = Task { [weak self] in
            for await envelope in companionEvents {
                guard let self, self.started else { return }
                guard self.client.sessionID == envelope.sessionID else { continue }
                do {
                    if try self.companionAvailability.consume(request: envelope.requestID, json: envelope.json, stop: {
                        [weak self] id in self?.stopCompanionListener(id)
                    }) { continue }
                    let before = self.companionSharing.liveSessions.count
                    let beforeMutation = self.companionSharing.inboxMutationRevision
                    try self.companionSharing.apply(requestID: envelope.requestID, json: envelope.json)
                    if beforeMutation != self.companionSharing.inboxMutationRevision { self.loadReceivedCompanionInbox() }
                    if self.tasks.allSatisfy({ self.isFinished($0.status) }) && !self.companionSharing.hasUnsettledWork && !self.airDropTransfer.isBusy && !self.peerPairingBusy { self.stoppingAllTasks = false }
                    if let url = self.companionSharing.takeReadyLink(), !self.stoppingAllTasks, !self.terminatingForQuit {
                        if !NSWorkspace.shared.open(url) { self.companionSharing.failed(envelope.requestID, detail: "The verified link could not be opened.") }
                    }
                    if before > 0 && self.companionSharing.liveSessions.isEmpty {
                        Task { [weak self] in
                            try? await Task.sleep(for: .milliseconds(150))
                            self?.loadCompanionSessions()
                        }
                    }
                }
                catch { self.client.rejectCompanionEvent(sessionID: envelope.sessionID) }
            }
        }
        client.onCompanionEvent = { sessionID, requestID, json in
            guard json.utf8.count <= 16 * 1024 else { return false }
            switch companionContinuation.yield(CompanionEnvelope(sessionID: sessionID, requestID: requestID, json: json)) {
            case .enqueued: return true
            case .dropped, .terminated: return false
            @unknown default: return false
            }
        }
        client.onAdapterRequest = { [weak self] request in
            guard let self else { return Sage_Ipc_V2_AdapterResult() }
            return await self.handleAdapterRequest(request)
        }
        client.onEvent = { [weak self] event in
            Task { @MainActor in self?.consume(event) }
        }
        client.onDisconnect = { [weak self] message in
            Task { @MainActor in
                guard let self, self.started else { return }
                self.editorGuidance.removeAll()
                self.fileActivity = nil
                self.storedData = nil
                self.setup.synchronize(SetupRuntimeState())
                if self.composerText.isEmpty {
                    self.composerText = self.unconfirmedRequest
                        ?? (self.voiceStreamPrefixSubmitted
                            ? (self.voiceTranscript.isEmpty
                                ? (self.streamedVoicePrefixText ?? "")
                                : self.voiceTranscript)
                            : "")
                }
                self.unconfirmedRequest = nil
                self.isSubmitting = false
                self.historyAccess.disconnected()
                self.modelConfigurationBusy = false
                self.modelConfigurationRequestID = nil
                self.modelConfigurationSaving = false
                self.openModelEditorAfterLoad = false
                self.modelConfiguration = nil
                self.modelConnectionEditorPresented = false
                self.modelConfigurationStatus = "Reconnect to load model settings."
                self.deviceDirectoryRequestID = nil
                self.deviceDirectoryBusy = false
                self.savingDeviceProfile = false
                self.deviceDirectory = nil
                self.deviceDirectoryDeadline?.cancel()
                self.deviceDirectoryStatus = "Reconnect to load your devices."
                self.companionSharing.disconnected()
                self.companionAvailability.reset()
                self.draftActive = !self.composerText.isEmpty
                self.resetStreamedVoiceState()
                self.connectionState = .failed(message)
                self.interactionModeReady = false
                self.interactionModeStatus = "Waiting to synchronize after reconnect"
                self.worldModelBusy = false
                self.peerDiscoveryBusy = false
                self.peerDiscoveryRequestID = nil
                self.peerPairingInvitation = nil
                self.peerPairingConfirmation = nil
                self.peerPairingQRInput = ""
                self.currentPeerPairingOperationID = nil
                self.peerPairingBusy = false
                self.peerPairingStatus = "Pairing stopped because the local Core connection closed."
                self.snapshotRefresh?.reset()
                self.historyRefresh?.reset()
                self.historyRequests.reset()
                self.conversationNavigation.reset()
                self.invalidateConversationView()
                self.resolvingDecision = false
                if let goalRequest = self.goalRequest {
                    self.worldModelBusy = false
                    self.goalRequestFailed(goalRequest, message: "The Core connection closed before Sage confirmed this goal operation.")
                }
                if self.learningSessionID != nil {
                    self.learningSessionID = nil
                    self.learningApprovedCandidate = nil
                    self.learningExpiresAt = nil
                    self.worldModelStatus = "The native connection closed; learning approval ended and any unsettled probe needs review."
                    self.showNextDecision()
                }
                if !self.terminatingForQuit { self.reconnect() }
            }
        }
        do {
            let secret = try IPCSecretStore().loadOrCreateSecret()
            do {
                try await client.connect()
            } catch SageClientError.coreBuildMismatch {
                throw SageClientError.coreBuildMismatch
            } catch {
                try supervisor.startIfNeeded(secret: secret)
                try await connectWithRetry()
            }
            try await sendPendingInteractionMode()
            connectionState = .connected
            loadCompanionSessions()
            unlockHistory()
            refreshModelConfiguration()
            requestSnapshot(immediate: true)
            voiceInput.configureWakeWord(enabled: wakeWordEnabled, phrase: wakePhrase)
        } catch {
            connectionState = .failed(error.localizedDescription)
            errorMessage = error.localizedDescription
        }
    }

    func stop() {
        let coreIsIdle = connectionState == .connected
            && receivedTaskSnapshot
            && !storageLocked
            && !isSubmitting
            && !voiceStreamActive
            && pendingDecision == nil
            && setup.ledger.active == nil
            && !modelConfigurationBusy
            && !deviceDirectoryBusy
            && (!client.supportsCompanionSessions || (companionSharing.receivedList && companionSharing.profileSettled && !companionSharing.hasUnsettledWork))
            && !worldModelBusy
            && !peerDiscoveryBusy
            && !peerPairingBusy
            && !resolvingDecision
            && tasks.allSatisfy { isFinished($0.status) }
        started = false
        editorGuidance.removeAll()
        fileActivity = nil
        storedData = nil
        companionAvailability.reset()
        companionEventTask?.cancel()
        companionEventTask = nil
        client.onCompanionEvent = nil
        modelConfigurationRequestID = nil
        modelConfigurationBusy = false
        modelConfigurationSaving = false
        modelConnectionEditorPresented = false
        openModelEditorAfterLoad = false
        historyAccess.disconnected()
        interactionModeReady = false
        interactionModeSyncTask?.cancel()
        snapshotRefresh?.reset()
        historyRefresh?.reset()
        responsePresentation?.cancel()
        responsePresentation = nil
        pendingResponseText.removeAll()
        speechOutput.stopImmediately()
        clearSpokenReplyState()
        detachedVoiceRequestIDs.removeAll()
        resetStreamedVoiceState()
        dictationTarget = nil
        universalDictationActive = false
        universalDictationStartup?.cancel()
        universalDictationStartup = nil
        voiceInput.stop()
        voiceOverlay.hide()
        client.disconnect()
        supervisor.detach(stopIfIdle: coreIsIdle)
    }

    private func resetStreamedVoiceState() {
        voiceStreamActive = false
        voiceStreamPrefixSubmitted = false
        streamedVoicePrefixText = nil
        activeStreamedVoiceTaskID = nil
        streamedPrefixRequestIDs.removeAll()
        streamedFinalRequestIDs.removeAll()
    }

    func submit(
        source: Sage_Ipc_V2_InputSource = .typed,
        requestOverride: String? = nil,
        streamedPrefix: Bool = false,
        finalizeStream: Bool = false,
        voiceCorrection: Bool = false
    ) {
        let request = (requestOverride ?? composerText).trimmingCharacters(in: .whitespacesAndNewlines)
        if !streamedPrefix && VoiceReflex.requestsGlobalStop(request) {
            composerText = ""
            stopAllTasks()
            return
        }
        let earlyPrefix = streamedPrefix
        guard connectionState == .connected, interactionModeReady, !historyAccess.isPending, !request.isEmpty,
              earlyPrefix || finalizeStream || !isSubmitting else { return }
        setup.close()
        if earlyPrefix {
            guard voiceStreamActive, !voiceStreamPrefixSubmitted,
                  !selectedTaskIsActive,
                  composerText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
            voiceStreamPrefixSubmitted = true
            streamedVoicePrefixText = request
        }
        let activeTaskID = selectedTaskIsActive ? selectedTaskID : nil
        let conversationID = selectedConversationID ?? UUID().uuidString.lowercased()
        let submission: (conversationID: String, supersedesTaskID: String, keepSelection: Bool)
        if earlyPrefix || finalizeStream {
            submission = (conversationID, "", false)
        } else if source == .voice {
            submission = VoiceReflex.submissionTarget(
                conversationID: conversationID, activeTaskID: activeTaskID, correction: voiceCorrection
            )
        } else {
            submission = (conversationID, activeTaskID ?? "", false)
        }
        if !earlyPrefix,
           request == lastSubmittedRequest,
           let lastSubmittedAt,
           Date().timeIntervalSince(lastSubmittedAt) < 0.6 {
            return
        }
        if !earlyPrefix {
            lastSubmittedRequest = request
            lastSubmittedAt = Date()
        }
        let voiceGeneration: Int?
        let submissionRequestID: String?
        if source == .voice {
            if !finalizeStream && !earlyPrefix { invalidateVoiceRepliesForNewInput() }
            voiceGeneration = voiceTurnGeneration
            submissionRequestID = UUID().uuidString.lowercased()
            if let submissionRequestID, !finalizeStream {
                voiceRequestGenerations[submissionRequestID] = voiceGeneration
                if submission.keepSelection { detachedVoiceRequestIDs.insert(submissionRequestID) }
            }
            if let submissionRequestID, earlyPrefix {
                streamedPrefixRequestIDs.insert(submissionRequestID)
            }
            if let submissionRequestID, finalizeStream {
                streamedFinalRequestIDs.insert(submissionRequestID)
            }
        } else {
            voiceGeneration = nil
            submissionRequestID = nil
        }
        if !earlyPrefix {
            isSubmitting = true
            unconfirmedRequest = request
            draftActive = false
            composerText = ""
        }
        if selectedConversationID == nil && !submission.keepSelection {
            selectedConversationID = submission.conversationID
        }
        let submissionFolders = taskFolders
        Task { [self] in
            do {
                try await client.submitTask(
                    request,
                    source: source,
                    conversationID: submission.conversationID,
                    folders: submissionFolders,
                    supersedesTaskID: submission.supersedesTaskID,
                    voiceStreamID: (earlyPrefix || finalizeStream) ? intentStreamID : "",
                    streamedPrefix: earlyPrefix,
                    finalizeStream: finalizeStream,
                    requestID: submissionRequestID,
                    onRequestIDStaged: { [weak self] stagedRequestID in
                        guard let self else { return }
                        if let submissionRequestID, submissionRequestID != stagedRequestID {
                            self.voiceRequestGenerations.removeValue(forKey: submissionRequestID)
                            self.detachedVoiceRequestIDs.remove(submissionRequestID)
                            self.streamedPrefixRequestIDs.remove(submissionRequestID)
                            self.streamedFinalRequestIDs.remove(submissionRequestID)
                        }
                        if let voiceGeneration, !finalizeStream {
                            self.voiceRequestGenerations[stagedRequestID] = voiceGeneration
                            if submission.keepSelection { self.detachedVoiceRequestIDs.insert(stagedRequestID) }
                        }
                        if earlyPrefix { self.streamedPrefixRequestIDs.insert(stagedRequestID) }
                        if finalizeStream { self.streamedFinalRequestIDs.insert(stagedRequestID) }
                    }
                )
                if !earlyPrefix { taskFolders = [] }
                if source == .voice && !earlyPrefix {
                    voiceInteractionExecuting(request)
                }
            } catch {
                if let submissionRequestID {
                    voiceRequestGenerations.removeValue(forKey: submissionRequestID)
                    detachedVoiceRequestIDs.remove(submissionRequestID)
                    streamedPrefixRequestIDs.remove(submissionRequestID)
                    streamedFinalRequestIDs.remove(submissionRequestID)
                }
                if earlyPrefix {
                    voiceStreamPrefixSubmitted = false
                    voiceNotice = "Sage could not start the prepared step. Your speech remains a draft."
                } else {
                    isSubmitting = false
                    draftActive = true
                    if composerText.isEmpty { composerText = request }
                }
                errorMessage = error.localizedDescription
            }
        }
    }

    @discardableResult
    func submitCompanionRequest(_ request: String) -> Bool {
        let normalized = request.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !normalized.isEmpty else { return false }
        guard connectionState == .connected, interactionModeReady else {
            voiceNotice = connectionState == .connected
                ? "Sage is synchronizing the interaction mode. Your request is still in the companion field."
                : "Sage is not connected. Your request is still in the companion field."
            return false
        }
        guard !isSubmitting, !historyAccess.isPending else {
            voiceNotice = "Sage is still starting the current task. Try again in a moment."
            return false
        }
        voiceNotice = nil
        submit(source: .shortcut, requestOverride: normalized)
        return true
    }

    func setCompanionShortcutPreference(_ choiceID: String) {
        guard GlobalShortcutController.availableChoices.contains(where: { $0.id == choiceID }) else { return }
        companionShortcutPreference = choiceID
        UserDefaults.standard.set(choiceID, forKey: "companionShortcutPreference")
        onCompanionShortcutPreferenceChange?(choiceID)
    }

    func setDesktopCompanionEnabled(_ enabled: Bool) {
        desktopCompanionEnabled = enabled
        UserDefaults.standard.set(enabled, forKey: "desktopCompanionEnabled")
        onDesktopCompanionPreferenceChange?(enabled)
    }

    func setDictationShortcutPreference(_ choiceID: String) {
        guard GlobalShortcutController.dictationChoices.contains(where: { $0.id == choiceID }) else { return }
        dictationShortcutPreference = choiceID
        UserDefaults.standard.set(choiceID, forKey: "dictationShortcutPreference")
        onDictationShortcutPreferenceChange?(choiceID)
    }

    func setInteractionMode(_ rawValue: String) {
        guard let mode = SageInteractionMode(rawValue: rawValue), interactionMode != rawValue else { return }
        interactionMode = mode.rawValue
        UserDefaults.standard.set(mode.rawValue, forKey: "interactionMode")
        interactionModePending = true
        UserDefaults.standard.set(true, forKey: "interactionModePending")
        interactionModeReady = false
        interactionModeStatus = connectionState == .connected
            ? "Synchronizing mode… new requests are paused."
            : "Will synchronize when Core connects."
        guard connectionState == .connected else { return }

        interactionModeSyncRevision &+= 1
        let revision = interactionModeSyncRevision
        let previous = interactionModeSyncTask
        interactionModeSyncTask = Task { [weak self] in
            await previous?.value
            guard let self, !Task.isCancelled, self.connectionState == .connected else { return }
            do {
                try await self.sendInteractionMode(mode)
                guard revision == self.interactionModeSyncRevision else { return }
                if self.interactionModePending {
                    self.interactionModeStatus = "Waiting for Core to confirm \(mode.label) mode…"
                }
            } catch {
                guard revision == self.interactionModeSyncRevision else { return }
                self.interactionModeStatus = "Mode change failed; new requests are paused."
                self.errorMessage = error.localizedDescription
            }
        }
    }

    private func sendPendingInteractionMode() async throws {
        guard interactionModePending,
              let mode = SageInteractionMode(rawValue: interactionMode) else { return }
        interactionModeReady = false
        interactionModeStatus = "Synchronizing mode…"
        try await sendInteractionMode(mode)
    }

    private func sendInteractionMode(_ mode: SageInteractionMode) async throws {
        var command = Sage_Ipc_V2_KnowledgeCommand()
        command.operation = "interaction_mode"
        command.content = mode.rawValue
        try await client.knowledge(command)
    }

    func updateCompanionShortcutStatus(_ status: String) {
        companionShortcutStatus = status
    }

    func updateDictationShortcutStatus(_ status: String) {
        dictationShortcutStatus = status
    }

    func prepareIntent(_ text: String, voice: Bool = false) {
        intentPreparation?.cancel()
        intentRevision += 1
        intentPreview = nil
        guard connectionState == .connected else { return }
        // Empty input retires the previous native lookup as well as its card.
        // Oversized drafts also cancel preparation without transmitting them.
        let draft = text.utf8.count <= 4096 ? text : ""
        let revision = intentRevision
        let taskID = selectedTaskIsActive ? (selectedTaskID ?? "") : ""
        let folders = taskFolders
        intentPreparation = Task { [weak self] in
            guard let self else { return }
            do {
                if !voice && !draft.isEmpty { try await Task.sleep(for: .milliseconds(120)) }
                try Task.checkCancellation()
                try await client.updateIntent(streamID: intentStreamID, revision: revision, text: draft,
                    activeTaskID: taskID, allowInterrupt: voice, voiceInput: voice, folders: folders)
            } catch is CancellationError { }
            catch {
                // A preview failure must not turn a partially typed input into
                // a submitted task or clear the user's draft.
                if voice && revision == intentRevision {
                    voiceNotice = "Could not confirm voice control. Use the Stop button to stop the task."
                }
            }
        }
    }

    private func cancelStreamedVoicePrefixIfNeeded() {
        guard voiceStreamPrefixSubmitted else { return }
        voiceStreamActive = false
        prepareIntent("Stop", voice: true)
    }

    private func remainingVoiceRequest(after prefix: String, in request: String) -> String? {
        guard let prefixRange = request.range(
            of: prefix,
            options: [.anchored, .caseInsensitive]
        ) else { return nil }
        var remainder = String(request[prefixRange.upperBound...])
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard let sequence = remainder.range(
            of: "and then",
            options: [.anchored, .caseInsensitive]
        ) else { return nil }
        let afterSequence = remainder[sequence.upperBound...]
        guard afterSequence.first.map({ $0.isWhitespace || $0.isPunctuation }) ?? true else {
            return nil
        }
        remainder = String(afterSequence)
            .trimmingCharacters(in: .whitespacesAndNewlines.union(.punctuationCharacters))
        return remainder.isEmpty ? nil : remainder
    }

    func unlockHistory() {
        guard connectionState == .connected, storageLocked, !isSubmitting,
              let requestID = historyAccess.begin() else { return }
        Task {
            do { try await client.unlockStorage(requestID: requestID) }
            catch {
                historyAccess.failed(requestID: requestID)
                errorMessage = error.localizedDescription
            }
        }
    }

    func refreshModelConfiguration(unlock: Bool = false) {
        var request = Sage_Ipc_V2_GetModelConfiguration()
        request.unlockStorage = unlock
        sendModelConfiguration(.get(request), status: unlock ? "Opening saved model settings…" : "Loading model settings…")
    }

    func openModelConnectionEditor(_ connection: Sage_Ipc_V2_ModelConnectionInfo? = nil) {
        guard modelSetupAvailable, !modelConfigurationBusy else { return }
        editingModelConnection = connection
        modelConfigurationStatus = ""
        if modelConfiguration == nil || modelConfiguration?.storageLocked == true {
            openModelEditorAfterLoad = true
            refreshModelConfiguration(unlock: true)
        } else {
            modelConnectionEditorPresented = true
        }
    }

    func saveModelConnection(
        id: String, expectedRevision: UInt64, name: String, model: String,
        baseURL: String, apiKey: String, select: Bool
    ) {
        guard modelSetupAvailable, !modelConfigurationBusy else { return }
        var save = Sage_Ipc_V2_SaveModelConnection()
        save.connectionID = id
        save.expectedRevision = expectedRevision
        save.name = name
        save.model = model
        save.baseURL = baseURL
        save.apiKey = apiKey
        save.select = select
        modelConfigurationSaving = true
        sendModelConfiguration(.save(save), status: "Saving this connection on this Mac…")
    }

    func selectModelConnection(_ selection: Sage_Ipc_V2_ModelSelectionKind, id: String = "", expectedRevision: UInt64) {
        var choice = Sage_Ipc_V2_SelectModelConnection()
        choice.selection = selection
        choice.connectionID = id
        choice.expectedRevision = expectedRevision
        sendModelConfiguration(.select(choice), status: "Updating the selected model…")
    }

    func setCloudInference(_ enabled: Bool, expectedRevision: UInt64) {
        var preference = Sage_Ipc_V2_SetCloudInference()
        preference.enabled = enabled
        preference.expectedRevision = expectedRevision
        sendModelConfiguration(.setCloudInference(preference), status: "Updating cloud inference…")
    }

    func chooseNativeModel(expectedRevision: UInt64) {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        panel.prompt = "Load"
        panel.message = "Choose a folder containing a signed Sage model package."
        guard panel.runModal() == .OK, let directory = panel.url else { return }
        var request = Sage_Ipc_V2_ImportNativeModelPackage()
        request.expectedRevision = expectedRevision
        request.directory = directory.path
        sendModelConfiguration(.importNativePackage(request), status: "Verifying and loading local model…")
    }

    func forgetNativeModel(expectedRevision: UInt64) {
        var request = Sage_Ipc_V2_ForgetNativeModelPackage()
        request.expectedRevision = expectedRevision
        sendModelConfiguration(.forgetNativePackage(request), status: "Removing saved local model selection…")
    }

    func removeModelConnection(id: String, expectedRevision: UInt64) {
        var remove = Sage_Ipc_V2_RemoveModelConnection()
        remove.connectionID = id
        remove.expectedRevision = expectedRevision
        sendModelConfiguration(.remove(remove), status: "Removing this connection and its saved key…")
    }

    func retryModelKeyRemoval(expectedRevision: UInt64) {
        var retry = Sage_Ipc_V2_RetryModelCredentialCleanup()
        retry.expectedRevision = expectedRevision
        sendModelConfiguration(.retryCleanup(retry), status: "Retrying removal of unused model keys…")
    }

    private func sendModelConfiguration(
        _ operation: Sage_Ipc_V2_ModelConfigurationCommand.OneOf_Operation, status: String
    ) {
        guard modelSetupAvailable, !modelConfigurationBusy else { return }
        switch operation { case .get, .retryCleanup: break; default: setup.modelWillChange() }
        let requestID = UUID().uuidString.lowercased()
        modelConfigurationRequestID = requestID
        modelConfigurationBusy = true
        modelConfigurationStatus = status
        Task {
            do { try await client.modelConfiguration(operation, requestID: requestID) }
            catch {
                guard modelConfigurationRequestID == requestID else { return }
                modelConfigurationRequestID = nil
                modelConfigurationBusy = false
                modelConfigurationSaving = false
                openModelEditorAfterLoad = false
                modelConfigurationStatus = error.localizedDescription
            }
        }
    }

    func chooseTaskFolder() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = true
        panel.message = "Allow this task to read files in the selected folders. Changes will still need approval."
        panel.prompt = "Allow reading"
        if panel.runModal() == .OK { taskFolders = panel.urls.map(\.path) }
    }

    func loadDeviceDirectory() {
        sendDeviceDirectory(.list(true), saving: false)
    }

    func loadCompanionSessions() {
        sendCompanion(["operation": "list"], sessionID: nil, duringQuit: true)
    }

    func loadReceivedCompanionInbox(_ navigation: SageCompanionInboxQuery.Navigation = .refresh, removed: Bool? = nil) {
        guard companionSharingAvailable, !companionSharing.inboxBusy, !terminatingForQuit,
              let query = try? companionSharing.inbox.query(navigation, removed: removed) else { return }
        var body: [String: Any] = ["operation": "list_received", "removed": query.removed]
        if let after = query.after { body["after_transfer_id"] = after }
        if let revision = query.revision { body["expected_revision"] = revision }
        sendCompanion(body, sessionID: nil, inboxQuery: query)
    }

    func removeReceivedCompanionItem(_ item: SageCompanionReceivedItem) {
        sendCompanion(["operation":"set_received_removed","transfer_id":item.offer.id,"review_digest":item.offer.reviewDigest,"expected_removed":false,"removed":true],
                      sessionID: nil, transferKey: item.id, inboxMutation: .remove)
    }

    func restoreReceivedCompanionItem(_ item: SageCompanionReceivedItem) {
        sendCompanion(["operation":"set_received_removed","transfer_id":item.offer.id,"review_digest":item.offer.reviewDigest,"expected_removed":true,"removed":false],
                      sessionID: nil, transferKey: item.id, inboxMutation: .restore)
    }

    func purgeReceivedCompanionItem(_ item: SageCompanionReceivedItem) {
        sendCompanion(["operation":"purge_received","transfer_id":item.offer.id,"review_digest":item.offer.reviewDigest],
                      sessionID: nil, transferKey: item.id, inboxMutation: .purge)
    }

    func chooseCompanionFile(sessionID: String) {
        guard companionSharingAvailable, !terminatingForQuit else { return }
        let panel = NSOpenPanel(); panel.canChooseFiles = true; panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false; panel.prompt = "Prepare file"
        panel.begin { [weak self] response in
            guard response == .OK, let url = panel.url else { return }
            Task { @MainActor in
                self?.sendCompanion(["operation": "prepare_file", "session_id": sessionID, "path": url.path], sessionID: sessionID, preparation: true)
            }
        }
    }

    func prepareCompanionLink(_ link: String, sessionID: String) {
        sendCompanion(["operation": "prepare_link", "session_id": sessionID, "link": link], sessionID: sessionID, preparation: true)
    }

    func approveCompanionSend(_ transfer: SageCompanionTransfer) {
        guard transfer.phase == "prepared", !transfer.offer.expired else { return }
        sendCompanion(["operation": "approve_send", "session_id": transfer.sessionID, "transfer_id": transfer.offer.id,
                       "review_digest": transfer.offer.reviewDigest], sessionID: transfer.sessionID, transferKey: transfer.id, approving: true)
    }

    func reviewCompanionReceive(_ transfer: SageCompanionTransfer, approved: Bool) {
        guard transfer.phase == "incoming_review", !transfer.offer.expired else { return }
        sendCompanion(["operation": "review_receive", "session_id": transfer.sessionID, "transfer_id": transfer.offer.id,
                       "review_digest": transfer.offer.reviewDigest, "approved": approved], sessionID: transfer.sessionID, transferKey: transfer.id, approving: approved)
    }

    func cancelCompanionTransfer(_ transfer: SageCompanionTransfer) {
        companionSharing.cancelRequested(transfer.id)
        sendCompanion(["operation": "cancel", "session_id": transfer.sessionID, "transfer_id": transfer.offer.id], sessionID: transfer.sessionID, duringQuit: true)
    }

    func disconnectCompanion(_ sessionID: String) {
        sendCompanion(["operation": "disconnect", "session_id": sessionID], sessionID: sessionID, duringQuit: true)
    }

    func openReceivedCompanionLink(_ transfer: SageCompanionTransfer) {
        guard transfer.incoming, transfer.phase == "received", transfer.offer.kind == "https_link" else { return }
        openReceivedCompanionLink(transfer.offer, key: transfer.id)
    }

    func openReceivedCompanionLink(_ item: SageCompanionReceivedItem) {
        guard item.offer.kind == "https_link" else { return }
        openReceivedCompanionLink(item.offer, key: item.id)
    }

    func reviewReceivedCompanionLink(_ transfer: SageCompanionTransfer) {
        guard transfer.incoming, transfer.phase == "received", transfer.offer.kind == "https_link" else { return }
        previewReceivedCompanionLink(transfer.offer, key: transfer.id)
    }

    func reviewReceivedCompanionLink(_ item: SageCompanionReceivedItem) {
        guard item.offer.kind == "https_link" else { return }
        previewReceivedCompanionLink(item.offer, key: item.id)
    }

    private func previewReceivedCompanionLink(_ offer: SageCompanionOffer, key: String) {
        sendCompanion(["operation": "read_link", "transfer_id": offer.id, "sha256": offer.sha256, "bytes": offer.bytes],
                      sessionID: nil, transferKey: key, access: "preview_link")
    }

    private func openReceivedCompanionLink(_ offer: SageCompanionOffer, key: String) {
        sendCompanion(["operation": "read_link", "transfer_id": offer.id, "sha256": offer.sha256, "bytes": offer.bytes],
                      sessionID: nil, transferKey: key, access: "link")
    }

    func saveReceivedCompanionFile(_ transfer: SageCompanionTransfer) {
        guard transfer.incoming, transfer.phase == "received", transfer.offer.kind == "file", !terminatingForQuit else { return }
        saveReceivedCompanionFile(transfer.offer, key: transfer.id)
    }

    func saveReceivedCompanionFile(_ item: SageCompanionReceivedItem) {
        guard item.offer.kind == "file", !terminatingForQuit else { return }
        saveReceivedCompanionFile(item.offer, key: item.id)
    }

    private func saveReceivedCompanionFile(_ offer: SageCompanionOffer, key: String) {
        let panel = NSSavePanel(); panel.nameFieldStringValue = offer.displayName
        panel.prompt = "Save verified copy"; panel.message = "Choose a new filename for this copy."
        panel.begin { [weak self] response in
            guard response == .OK, let url = panel.url else { return }
            Task { @MainActor in
                self?.sendCompanion(["operation": "export_file", "transfer_id": offer.id, "sha256": offer.sha256,
                                     "bytes": offer.bytes, "destination": url.path], sessionID: nil, transferKey: key, access: "export", destination: url.path)
            }
        }
    }

    func showSavedCompanionCopy(_ transfer: SageCompanionTransfer) {
        if let url = companionSharing.savedCopies[transfer.id] { NSWorkspace.shared.activateFileViewerSelecting([url]) }
    }

    func showSavedCompanionCopy(_ item: SageCompanionReceivedItem) {
        if let url = companionSharing.savedCopies[item.id] { NSWorkspace.shared.activateFileViewerSelecting([url]) }
    }

    func toggleCompanionAvailability() {
        guard companionReconnectAvailable, !terminatingForQuit, !stoppingAllTasks else { return }
        if companionAvailability.enabled {
            stopCompanionAvailability()
            return
        }
        guard let request = companionAvailability.begin() else { return }
        var command = Sage_Ipc_V2_PeerCommand()
        command.startReconnectListener = Sage_Ipc_V2_PeerReconnectListenerRequest()
        sendCompanionListenerCommand(command, request: request)
    }

    private func stopCompanionAvailability() {
        if let listener = companionAvailability.requestStop() {
            stopCompanionListener(listener)
        }
    }

    private func stopCompanionListener(_ listener: UUID) {
        guard companionReconnectAvailable else { return }
        var command = Sage_Ipc_V2_PeerCommand()
        var stop = Sage_Ipc_V2_PeerReconnectListenerStop()
        stop.listenerID = listener.uuidString
        command.stopReconnectListener = stop
        sendCompanionListenerCommand(command, request: companionAvailability.stoppingRequest())
    }

    private func sendCompanionListenerCommand(_ command: Sage_Ipc_V2_PeerCommand, request: UUID) {
        Task {
            do {
                try await client.peerPairing(command, requestID: request.uuidString)
            } catch {
                companionAvailability.failed(request: request.uuidString, detail: error.localizedDescription)
            }
        }
    }

    private func sendCompanion(_ body: [String: Any], sessionID: String?, preparation: Bool = false, transferKey: String? = nil, duringQuit: Bool = false, approving: Bool? = nil, access: String? = nil, destination: String? = nil, inboxQuery: SageCompanionInboxQuery? = nil, inboxMutation: SageCompanionInboxMutation? = nil) {
        guard companionSharingAvailable, !terminatingForQuit || duringQuit else { return }
        let requestID = UUID().uuidString.lowercased()
        do {
            let data = try JSONSerialization.data(withJSONObject: body)
            guard data.count <= 16 * 1024 else { throw SageCompanionStateError.invalidEvent }
            try companionSharing.submitted(requestID, sessionID: sessionID, preparation: preparation, transferKey: transferKey, approving: approving, access: access, destination: destination, inboxQuery: inboxQuery, inboxMutation: inboxMutation)
            Task {
                do { try await client.companion(data, requestID: requestID) }
                catch { companionSharing.failed(requestID, detail: error.localizedDescription) }
            }
        } catch { companionSharing.failed(requestID, detail: "Sage could not prepare this sharing request.") }
    }

    /// Quit drains only this UI owner's companion connections. Ordinary task
    /// cancellation remains under the existing explicit Stop controls.
    func drainCompanionsForQuit() async {
        terminatingForQuit = true
        guard companionSharingAvailable else { return }
        stopCompanionAvailability()
        for session in companionSharing.liveSessions { disconnectCompanion(session.id) }
        if peerPairingBusy { cancelSagePeerPairing() }
        let deadline = Date().addingTimeInterval(10)
        while Date() < deadline && connectionState == .connected {
            loadCompanionSessions()
            do { try await Task.sleep(for: .milliseconds(100)) } catch { return }
            if companionSharing.receivedList && companionSharing.profileSettled && !companionSharing.hasUnsettledWork && !peerPairingBusy { break }
        }
        // A fresh task snapshot is required before the supervisor may stop its
        // own idle helper; uncertainty keeps the existing preserve-work guard.
        let before = taskSnapshotRevision
        requestSnapshot(immediate: true)
        while taskSnapshotRevision == before && Date() < deadline && connectionState == .connected {
            do { try await Task.sleep(for: .milliseconds(50)) } catch { return }
        }
        if taskSnapshotRevision == before { receivedTaskSnapshot = false }
    }

    func saveDeviceProfile(_ profile: SageDeviceProfile, expectedRevision: UInt64) {
        guard let directory = deviceDirectory, !deviceDirectoryBusy, deviceDirectoryAvailable else { return }
        guard directory.revision == expectedRevision else {
            deviceDirectoryStatus = "Device preferences changed. Reload and review them before saving."
            return
        }
        do {
            var save = Sage_Ipc_V2_SaveDeviceProfile()
            save.expectedRevision = expectedRevision
            save.profileJson = try JSONEncoder().encode(profile)
            pendingDeviceProfileID = profile.id
            sendDeviceDirectory(.save(save), saving: true)
        } catch { deviceDirectoryStatus = "Sage could not encode this device preference." }
    }

    private func sendDeviceDirectory(_ operation: Sage_Ipc_V2_DeviceDirectoryCommand.OneOf_Operation, saving: Bool) {
        guard deviceDirectoryAvailable, !deviceDirectoryBusy else {
            if !deviceDirectoryAvailable { deviceDirectoryStatus = "Connect to the matching Sage Core to manage devices." }
            return
        }
        let requestID = UUID().uuidString.lowercased()
        deviceDirectoryRequestID = requestID
        savingDeviceProfile = saving
        deviceDirectoryBusy = true
        deviceDirectoryStatus = saving ? "Saving your device preference…" : "Loading your devices…"
        deviceDirectoryDeadline?.cancel()
        deviceDirectoryDeadline = Task { [weak self] in
            do { try await Task.sleep(for: .seconds(20)) } catch { return }
            guard let self, deviceDirectoryRequestID == requestID else { return }
            deviceDirectoryRequestID = nil
            deviceDirectoryBusy = false
            deviceDirectory = nil
            savingDeviceProfile = false
            deviceDirectoryStatus = "Sage could not confirm the result. Reload before saving again."
        }
        Task {
            do { try await client.deviceDirectory(operation, requestID: requestID) }
            catch {
                guard deviceDirectoryRequestID == requestID else { return }
                deviceDirectoryDeadline?.cancel()
                deviceDirectoryRequestID = nil
                deviceDirectoryBusy = false
                savingDeviceProfile = false
                deviceDirectoryStatus = error.localizedDescription
            }
        }
    }

    func approve(_ approval: Sage_Ipc_V2_ApprovalRequest) {
        guard !resolvingDecision else { return }
        resolvingDecision = true
        Task {
            do {
                let authenticated: Bool
                if approval.requiresNativeAuthentication {
                    authenticated = try await NativeAuthentication.authenticate(
                        reason: approval.explanation
                    )
                } else {
                    authenticated = false
                }
                if approval.requiresNativeAuthentication && !authenticated {
                    resolvingDecision = false
                    return
                }
                try await client.resolveApproval(
                    approval,
                    approve: true,
                    nativeAuthenticationSatisfied: authenticated
                )
            } catch {
                resolvingDecision = false
                errorMessage = error.localizedDescription
            }
        }
    }

    func deny(_ approval: Sage_Ipc_V2_ApprovalRequest) {
        guard !resolvingDecision else { return }
        resolvingDecision = true
        Task {
            do {
                try await client.resolveApproval(
                    approval,
                    approve: false,
                    nativeAuthenticationSatisfied: false
                )
            } catch {
                resolvingDecision = false
                errorMessage = error.localizedDescription
            }
        }
    }

    func answer(_ answer: String, question: Sage_Ipc_V2_QuestionRequest) {
        guard !resolvingDecision else { return }
        resolvingDecision = true
        Task {
            do {
                try await client.answer(question, text: answer)
            } catch {
                resolvingDecision = false
                errorMessage = error.localizedDescription
            }
        }
    }

    func cancel(taskID: String) {
        guard stoppingTaskIDs.insert(taskID).inserted else { return }
        editorGuidance.removeValue(forKey: taskID)
        stopSpokenReplyIfNeeded(for: taskID)
        Task {
            do {
                try await client.control(taskID: controlScope(for: taskID), operation: .cancel)
                requestSnapshot(immediate: true)
            } catch {
                stoppingTaskIDs.remove(taskID)
                errorMessage = error.localizedDescription
            }
        }
    }

    func stopAllTasks() {
        editorGuidance.removeAll()
        conversationNavigation.reset()
        invalidateConversationView()
        airDropTransfer.requestStop()
        companionSharing.stopRequested()
        stopCompanionAvailability()
        stopSpokenReply()
        cancelVoiceInput()
        if learningSessionID != nil { stopLearningSession() }
        if peerPairingBusy { cancelSagePeerPairing() }
        stoppingAllTasks = true
        stoppingTaskIDs.formUnion(tasks.filter { !isFinished($0.status) }.map(\.taskID))
        Task {
            do { try await client.stopAllTasks() }
            catch { stoppingAllTasks = false; errorMessage = error.localizedDescription }
        }
    }

    func deferDecision() {
        if let decision = pendingDecision { deferredDecisions.insert(decision.id) }
        pendingDecision = nil
        showNextDecision()
    }

    private func controlScope(for taskID: String) -> String {
        guard let task = tasks.first(where: { $0.taskID == taskID }), !task.controlScopeID.isEmpty else { return taskID }
        return task.controlScopeID
    }

    func reviewDecisions() {
        deferredDecisions.removeAll()
        showNextDecision()
    }

    func reviewDecision(taskID: String) {
        deferredDecisions = deferredDecisions.filter { decisionInbox[$0]?.taskID != taskID }
        pendingDecision = decisionInbox.values
            .filter { $0.taskID == taskID && $0.expiresAt > Int64(Date().timeIntervalSince1970 * 1_000) }
            .sorted { $0.expiresAt < $1.expiresAt }.first
        showNextDecision()
    }

    func hasDecision(taskID: String) -> Bool {
        decisionInbox.values.contains { $0.taskID == taskID && $0.expiresAt > Int64(Date().timeIntervalSince1970 * 1_000) }
    }

    func prepareFollowUp(_ task: Sage_Ipc_V2_TaskUpdate) {
        composerText = task.request
        focusComposer()
    }

    func openContinuation(_ task: Sage_Ipc_V2_TaskUpdate) {
        guard !task.continuedTaskID.isEmpty else { return }
        if tasks.contains(where: { $0.taskID == task.continuedTaskID }) {
            selectTask(task.continuedTaskID)
        } else {
            selectedTaskID = task.continuedTaskID
            timeline = timelinesByTaskID.events(for: task.continuedTaskID)
            requestSnapshot(immediate: true)
        }
    }

    private func showNextDecision() {
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        decisionInbox = decisionInbox.filter { $0.value.expiresAt > now }
        decisionCount = decisionInbox.count
        if let current = pendingDecision, decisionInbox[current.id] == nil {
            pendingDecision = nil
            resolvingDecision = false
        }
        if pendingDecision == nil {
            pendingDecision = decisionInbox.values.filter { !deferredDecisions.contains($0.id) }
                .sorted { $0.expiresAt < $1.expiresAt }.first
        }
    }

    private func removeDecision(_ id: String) {
        decisionInbox.removeValue(forKey: id)
        deferredDecisions.remove(id)
        showNextDecision()
    }

    func undo(taskID: String) {
        guard let actionID = tasks.first(where: { $0.taskID == taskID })?.undoActionID,
              !actionID.isEmpty else {
            errorMessage = "Refresh or update Sage before Undo; the action identity is missing."
            return
        }
        undo(taskID: taskID, actionID: actionID)
    }

    func undo(taskID: String, actionID: String) {
        Task {
            do {
                try await client.undo(taskID: taskID, actionID: actionID)
            } catch {
                errorMessage = error.localizedDescription
            }
        }
    }

    func showFileActivity(taskID: String) {
        requestFileActivity(taskID: taskID, cursor: "", previous: [])
    }

    func previousFileActivityPage() {
        guard let current = fileActivity, current.requestID == nil, let cursor = current.previous.last else { return }
        requestFileActivity(taskID: current.taskID, cursor: cursor, previous: Array(current.previous.dropLast()))
    }

    func nextFileActivityPage() {
        guard let current = fileActivity, current.requestID == nil,
              let cursor = current.page?.nextCursor, !cursor.isEmpty else { return }
        requestFileActivity(taskID: current.taskID, cursor: cursor, previous: current.previous + [current.cursor])
    }

    func refreshFileActivity() {
        guard let current = fileActivity else { return }
        requestFileActivity(taskID: current.taskID, cursor: current.cursor, previous: current.previous)
    }

    private func requestFileActivity(taskID: String, cursor: String, previous: [String]) {
        guard supportsFileActivity, tasks.contains(where: { $0.taskID == taskID && $0.fileActivityReport }) else { return }
        let requestID = UUID().uuidString
        fileActivity = FileActivityPresentation(taskID: taskID, cursor: cursor, previous: previous, requestID: requestID)
        Task {
            do {
                try await client.readFileActivity(taskID: taskID, cursor: cursor, requestID: requestID)
                if fileActivity?.requestID == requestID {
                    try await Task.sleep(for: .seconds(10))
                    _ = failFileActivity(requestID: requestID, message: "The activity page did not load in time.")
                }
            } catch {
                _ = failFileActivity(requestID: requestID, message: error.localizedDescription)
            }
        }
    }

    private func failFileActivity(requestID: String, message: String) -> Bool {
        guard fileActivity?.requestID == requestID else { return false }
        fileActivity?.requestID = nil
        fileActivity?.error = message
        return true
    }

    func showStoredData(taskID: String) {
        guard supportsStoredData, !storageLocked,
              taskID.isEmpty || tasks.contains(where: { $0.taskID == taskID && $0.storedDataReport }) else { return }
        let requestID = UUID().uuidString
        storedData = StoredDataPresentation(taskID: taskID, requestID: requestID)
        Task {
            do {
                try await client.readStoredData(taskID: taskID, requestID: requestID)
                if storedData?.requestID == requestID {
                    try await Task.sleep(for: .seconds(10))
                    _ = failStoredData(requestID: requestID, message: "The stored data view did not load in time.")
                }
            } catch {
                _ = failStoredData(requestID: requestID, message: error.localizedDescription)
            }
        }
    }

    private func failStoredData(requestID: String, message: String) -> Bool {
        guard storedData?.requestID == requestID else { return false }
        storedData?.requestID = nil
        storedData?.error = message
        return true
    }

    func focusComposer() {
        settingsVisible = false
        draftActive = selectedTaskID == nil
        composerFocusToken = UUID()
    }

    func newTask() {
        if setup.visible { setup.close() }
        if draftActive && selectedTaskID == nil {
            focusComposer()
            return
        }
        selectedTaskID = nil
        selectedConversationID = nil
        messages = []
        timeline = []
        composerText = ""
        editingTaskID = nil
        draftActive = true
        focusComposer()
    }

    func retryTask(taskID: String) {
        guard connectionState == .connected, interactionModeReady, !isSubmitting,
              let task = tasks.first(where: { $0.taskID == taskID }),
              !task.request.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        let request = task.request
        newTask()
        taskFolders = task.readScopeRoots
        submit(requestOverride: request)
    }

    func refreshState() {
        requestSnapshot(immediate: true)
        refreshConversationMessages()
    }

    private func requestSnapshot(immediate: Bool = false) {
        guard connectionState == .connected else { return }
        if snapshotRefresh == nil {
            snapshotRefresh = PresentationRefreshCoordinator(send: { [weak self] in
                guard let self else { return }
                try await client.requestState(includeCompleted: true)
            }, failed: { [weak self] error in
                self?.refreshNotice = error.localizedDescription
            })
        }
        snapshotRefresh?.request(immediate: immediate)
    }

    private func invalidateConversationView() {
        conversationRenderRevision = UUID().uuidString.lowercased()
    }

    var selectedConversationTitle: String? {
        if let metadata = navigationMetadata, metadata.id == selectedConversationID { return metadata.title }
        return conversations.first(where: { $0.id == selectedConversationID })?.title
    }

    func setConversationWindow(_ window: NSWindow?) { conversationWindow = window }

    func conversationDidRender(_ revision: String) {
        guard revision == conversationRenderRevision, loadedHistoryConversationID == selectedConversationID,
              selectedConversationID != nil, !settingsVisible else { return }
        conversationNavigation.rendered(revision: revision)
    }

    private var canNavigateConversation: Bool {
        connectionState == .connected && !storageLocked && composerText.isEmpty && !isSubmitting
            && unconfirmedRequest == nil && pendingDecision == nil && editingTaskID == nil
            && !setup.visible && !goalBuilderPresented && !modelConnectionEditorPresented
            && !fileStreamCopyPresented && deleteCandidateID == nil && errorMessage == nil
            && !universalDictationActive && (voiceState == .idle || voiceState == .wakeListening)
            && !voiceStreamActive
    }

    private var actualConversationView: ConversationViewData? {
        guard let id = selectedConversationID, loadedHistoryConversationID == id,
              let metadata = navigationMetadata, metadata.id == id else { return nil }
        return ConversationViewData(conversation: metadata, messages: messages)
    }

    private var conversationIsVisible: Bool {
        !settingsVisible && NSApplication.shared.isActive && conversationWindow?.isVisible == true
            && conversationWindow?.isMiniaturized == false && conversationWindow?.isKeyWindow == true
    }

    private func handleAdapterRequest(_ request: Sage_Ipc_V2_AdapterRequest) async -> Sage_Ipc_V2_AdapterResult {
        let payload = (try? JSONSerialization.jsonObject(with: Data(request.json.utf8))) as? [String: Any] ?? [:]
        let action = payload["action"] as? [String: Any] ?? [:]
        if request.operation == "observe_sage_wake_word"
            || (request.operation == "execute" && action["type"] as? String == "disable_sage_feature") {
            return handleWakeWordSetting(request, payload: payload, action: action)
        }
        if request.operation == "observe_airdrop_report"
            || (request.operation == "execute" && action["type"] as? String == "share_with_device") {
            return await handleAirDropRequest(request, payload: payload)
        }
        guard ["prepare_conversation_view", "check_conversation_view", "observe_conversation_view"].contains(request.operation)
                || (request.operation == "execute" && action["type"] as? String == "open_conversation") else {
            return await platformAdapter.handle(request)
        }
        var result = Sage_Ipc_V2_AdapterResult()
        result.requestID = request.requestID
        var dispatched = false
        func now() -> Int64 { Int64(Date().timeIntervalSince1970 * 1000) }
        let session = client.sessionID
        do {
            try Task.checkCancellation()
            guard ConversationNavigationState.validID(session), connectionState == .connected,
                  request.expiresAtUnixMs > now(), request.json.utf8.count <= 1024 * 1024,
                  !request.hasApplicationTarget, !request.hasBrowserTarget else { throw ConversationNavigationError.changed }
            if request.operation == "prepare_conversation_view" {
                guard !request.hasGrant, Set(payload.keys) == ["conversation_id", "metadata_digest"],
                      let id = payload["conversation_id"] as? String, let digest = payload["metadata_digest"] as? String,
                      onOpenMainConversation != nil else { throw ConversationNavigationError.changed }
                let anchor = try conversationNavigation.prepare(conversationId: id, digest: digest,
                    revision: conversationRenderRevision, canNavigate: canNavigateConversation, now: now())
                result.json = try ConversationNavigationState.encode(anchor)
            } else {
                guard let rawAnchor = payload["anchor"] as? [String: Any],
                      Set(rawAnchor.keys) == ["binding_id", "conversation_id", "metadata_digest", "view_revision", "expires_at_unix_ms"] else { throw ConversationNavigationError.changed }
                let anchor = try ConversationNavigationState.decode(ConversationViewAnchor.self,
                    String(decoding: JSONSerialization.data(withJSONObject: rawAnchor), as: UTF8.self))
                switch request.operation {
                case "check_conversation_view":
                    guard !request.hasGrant, Set(payload.keys) == ["anchor"] else { throw ConversationNavigationError.changed }
                    try conversationNavigation.check(anchor, revision: conversationRenderRevision, canNavigate: canNavigateConversation, now: now())
                    result.json = try ConversationNavigationState.encode(anchor)
                case "observe_conversation_view":
                    guard !request.hasGrant, Set(payload.keys) == ["anchor"] else { throw ConversationNavigationError.changed }
                    result.json = try ConversationNavigationState.encode(conversationNavigation.observe(anchor,
                        revision: conversationRenderRevision, actual: actualConversationView, visible: conversationIsVisible, now: now()))
                case "execute":
                    let grant = request.grant
                    guard request.hasGrant, Set(payload.keys) == ["action", "anchor", "view_json"],
                          Set(action.keys) == ["type", "id", "expected_digest"],
                          action["id"] as? String == anchor.conversationId,
                          action["expected_digest"] as? String == anchor.metadataDigest,
                          case .conversationView(let grantedID) = grant.resource, grantedID == anchor.conversationId,
                          grant.workerSession == session, grant.domain == "native", grant.policyVersion == 2,
                          ConversationNavigationState.validID(grant.runID), ConversationNavigationState.validID(grant.actionID),
                          ConversationNavigationState.validDigest(grant.actionDigest), grant.operations.count == 2,
                          Set(grant.operations) == ["control", "observe"], let json = payload["view_json"] as? String,
                          let openWindow = onOpenMainConversation else { throw ConversationNavigationError.changed }
                    let view = try ConversationViewData.decode(json, conversationId: anchor.conversationId)
                    try Task.checkCancellation()
                    guard client.sessionID == session, request.expiresAtUnixMs > now() else { throw ConversationNavigationError.changed }
                    try conversationNavigation.consume(anchor, revision: conversationRenderRevision, canNavigate: canNavigateConversation,
                        grantId: grant.grantID, grantExpiry: grant.expiresAtUnixMs, now: now())
                    // No suspension from the final fence through the actual UI
                    // transition. Keep the requesting task in its original chat.
                    dispatched = true
                    selectedConversationID = view.conversation.id
                    selectedTaskID = tasks.first(where: { $0.conversationID == view.conversation.id })?.taskID
                    historyRefresh?.reset()
                    historyRequests.reset()
                    messages = view.messages
                    navigationMetadata = view.conversation
                    loadedHistoryConversationID = view.conversation.id
                    settingsVisible = false
                    draftActive = false
                    timeline = selectedTaskID.map { timelinesByTaskID.events(for: $0) } ?? []
                    invalidateConversationView()
                    try conversationNavigation.commit(anchor, view: view, json: json, revision: conversationRenderRevision, now: now())
                    openWindow()
                    let deadline = min(now() + 2_000, request.expiresAtUnixMs, anchor.expiresAtUnixMs, grant.expiresAtUnixMs)
                    while true {
                        try Task.checkCancellation()
                        guard client.sessionID == session, now() < deadline else { throw ConversationNavigationError.changed }
                        if let observed = try? conversationNavigation.observe(anchor, revision: conversationRenderRevision,
                            actual: actualConversationView, visible: conversationIsVisible, now: now()) {
                            result.json = try ConversationNavigationState.encode(observed)
                            break
                        }
                        try await Task.sleep(for: .milliseconds(20))
                    }
                default: throw ConversationNavigationError.changed
                }
            }
            result.success = true
        } catch { result.error = error.localizedDescription }
        if request.operation == "execute" { result.effectState = dispatched ? .dispatched : .notDispatched }
        return result
    }

    private func handleWakeWordSetting(_ request: Sage_Ipc_V2_AdapterRequest,
                                       payload: [String: Any], action: [String: Any]) -> Sage_Ipc_V2_AdapterResult {
        var result = Sage_Ipc_V2_AdapterResult()
        result.requestID = request.requestID
        let rejected = SageClientError.connectionFailed("The wake-word setting changed or its authority expired.")
        var dispatched = false
        let now = Int64(Date().timeIntervalSince1970 * 1000)
        do {
            try Task.checkCancellation()
            let session = client.sessionID
            guard connectionState == .connected, ConversationNavigationState.validID(session),
                  request.expiresAtUnixMs > now, request.json.utf8.count < 2048,
                  !request.hasApplicationTarget, !request.hasBrowserTarget else { throw rejected }
            if request.operation == "execute" {
                let grant = request.grant
                let revision = wakeWordRevision.uuidString.lowercased()
                guard request.hasGrant, Set(payload.keys) == ["action", "before_revision"],
                      Set(action.keys) == ["type", "feature"],
                      action["type"] as? String == "disable_sage_feature",
                      action["feature"] as? String == "wake_word_listening",
                      payload["before_revision"] as? String == revision,
                      case .sageWakeWordRevision(let allowed) = grant.resource, allowed == revision,
                      grant.workerSession == session, grant.domain == "native", grant.policyVersion == 2,
                      grant.expiresAtUnixMs > now, grant.operations.count == 2,
                      Set(grant.operations) == ["write", "observe"],
                      ConversationNavigationState.validID(grant.grantID),
                      ConversationNavigationState.validID(grant.runID),
                      ConversationNavigationState.validID(grant.actionID),
                      ConversationNavigationState.validDigest(grant.actionDigest) else { throw rejected }
                try Task.checkCancellation()
                dispatched = true
                setWakeWordEnabled(false)
            } else {
                guard !request.hasGrant, request.json == "{}", payload.isEmpty else { throw rejected }
            }
            let state: [String: Any] = [
                "revision": wakeWordRevision.uuidString.lowercased(),
                "configured": UserDefaults.standard.bool(forKey: "wakeWordEnabled"),
                "listening_enabled": voiceInput.wakeListeningEnabled,
                "wake_capture_active": voiceInput.wakeCaptureActive
            ]
            result.json = String(decoding: try JSONSerialization.data(withJSONObject: state), as: UTF8.self)
            result.success = true
        } catch {
            result.error = error.localizedDescription
        }
        if request.operation == "execute" { result.effectState = dispatched ? .dispatched : .notDispatched }
        return result
    }

    private func handleAirDropRequest(_ request: Sage_Ipc_V2_AdapterRequest,
                                      payload: [String: Any]) async -> Sage_Ipc_V2_AdapterResult {
        var result = Sage_Ipc_V2_AdapterResult()
        result.requestID = request.requestID
        var dispatched = false
        let session = client.sessionID
        do {
            try Task.checkCancellation()
            guard UUID(uuidString: session) != nil, connectionState == .connected,
                  !request.hasApplicationTarget, !request.hasBrowserTarget,
                  request.expiresAtUnixMs > AirDropTaskRequest.now() else { throw AirDropTaskError.changed }
            let report: AirDropTaskReport
            if request.operation == "observe_airdrop_report" {
                guard !request.hasGrant, Set(payload.keys) == ["action_id", "review_digest"],
                      let id = payload["action_id"] as? String, let actionID = UUID(uuidString: id),
                      let digest = payload["review_digest"] as? String, AirDropTaskRequest.validDigest(digest) else {
                    throw AirDropTaskError.changed
                }
                report = try airDropTransfer.observeTask(actionID, reviewDigest: digest, session: session)
            } else {
                let task = try AirDropTaskRequest.decode(request, payload: payload, session: session,
                    now: AirDropTaskRequest.now(), profile: SageRuntimePaths.current().dataDirectory)
                report = try await airDropTransfer.performTask(task) {
                    try Task.checkCancellation()
                    guard connectionState == .connected, client.sessionID == session,
                          AirDropTaskRequest.now() < min(task.deadline, task.grantExpiry) else { throw AirDropTaskError.changed }
                    dispatched = true
                }
                guard client.sessionID == session else { throw AirDropTaskError.uncertain }
            }
            result.json = try report.encode()
            result.success = true
        } catch { result.error = dispatched ? AirDropTaskError.uncertain.localizedDescription : error.localizedDescription }
        if request.operation == "execute" { result.effectState = dispatched ? .dispatched : .notDispatched }
        return result
    }

    private func refreshConversationMessages() {
        guard connectionState == .connected, selectedConversationID != nil else { return }
        if historyRefresh == nil {
            historyRefresh = PresentationRefreshCoordinator(send: { [weak self] in
                guard let self, let conversationID = selectedConversationID else { return }
                var request = Sage_Ipc_V2_KnowledgeCommand()
                request.operation = "list"
                request.conversationID = conversationID
                let requestID = historyRequests.begin(conversationId: conversationID)
                try await client.knowledge(request, requestID: requestID)
            }, failed: { [weak self] error in
                self?.historyRequests.reset()
                self?.refreshNotice = error.localizedDescription
            })
        }
        historyRefresh?.request()
    }

    private func applyKnowledge(_ json: String, historyConversationID: String? = nil) {
        guard let data = try? decodeKnowledge(KnowledgeData.self, json) else { return }
        conversations = data.conversations; memories = data.memories; memoryEnabled = data.memoryEnabled
        if let coreMode = SageInteractionMode(rawValue: data.interactionMode) {
            if interactionModePending {
                if coreMode.rawValue == interactionMode {
                    interactionModePending = false
                    UserDefaults.standard.set(false, forKey: "interactionModePending")
                    interactionModeReady = true
                    interactionModeStatus = "\(coreMode.label) mode is active."
                } else {
                    interactionModeReady = false
                    interactionModeStatus = "Applying \(interactionMode.capitalized) mode… new requests are paused."
                }
            } else {
                interactionMode = coreMode.rawValue
                UserDefaults.standard.set(coreMode.rawValue, forKey: "interactionMode")
                interactionModeReady = true
                interactionModeStatus = "\(coreMode.label) mode is active."
            }
        }
        if let historyConversationID, historyConversationID == selectedConversationID,
           data.messages.allSatisfy({ $0.conversationId == historyConversationID }) {
            messages = data.messages
            loadedHistoryConversationID = historyConversationID
            if let metadata = data.conversations.first(where: { $0.id == historyConversationID }) {
                navigationMetadata = NavigationConversation(id: metadata.id, title: metadata.title, pinned: metadata.pinned, archived: metadata.archived)
            }
        }
    }

    func knowledge(_ operation: String, id: String = "", content: String = "", enabled: Bool = true) {
        if operation == "list", selectedConversationID != nil { refreshConversationMessages(); return }
        var request = Sage_Ipc_V2_KnowledgeCommand()
        request.operation = operation; request.id = id; request.content = content; request.enabled = enabled
        request.conversationID = selectedConversationID ?? ""
        Task { do { try await client.knowledge(request) } catch { errorMessage = error.localizedDescription } }
    }

    private func updateConversation(_ task: Sage_Ipc_V2_TaskUpdate, title: String? = nil, pinned: Bool? = nil, archived: Bool = false) {
        var request = Sage_Ipc_V2_KnowledgeCommand()
        request.operation = "conversation"; request.id = task.conversationID
        request.content = title ?? displayTitle(for: task); request.pinned = pinned ?? isPinned(task.taskID); request.archived = archived
        request.conversationID = selectedConversationID ?? ""
        Task {
            do {
                if archived && !isFinished(task.status) { try await client.control(taskID: controlScope(for: task.taskID), operation: .cancel) }
                try await client.knowledge(request)
                requestSnapshot()
            } catch { errorMessage = error.localizedDescription }
        }
    }

    func workflow(_ operation: String, id: String = "", name: String = "", json: String = "") {
        var request = Sage_Ipc_V2_WorkflowCommand()
        request.operation = operation; request.id = id; request.name = name; request.json = json
        request.conversationID = selectedConversationID ?? ""
        Task { do { try await client.workflow(request) } catch { errorMessage = error.localizedDescription } }
    }

    func openGoalBuilder() {
        guard !worldModelBusy, learningSessionID == nil, pendingDecision == nil else { return }
        goalBuilderPresented = true
        if goalRunSubmissionPayload != nil {
            goalStatus = "The previous submission has no confirmed response. Retry it with its original submission identity."
            return
        }
        refreshGoalSystems()
    }

    func refreshGoalSystems() {
        guard !worldModelBusy, goalRunSubmissionPayload == nil else { return }
        goalCapabilities = []
        selectedGoalCapabilityID = ""
        invalidateGoalPreview()
        goalRequest = .list
        worldModelBusy = true
        goalStatus = "Refreshing discovered application systems…"
        worldModel("list", id: UUID().uuidString.lowercased())
    }

    func goalSystemSelectionChanged() {
        guard goalRunSubmissionPayload == nil else { return }
        goalCapabilities = []
        selectedGoalCapabilityID = ""
        invalidateGoalPreview()
        if !selectedGoalSystemID.isEmpty {
            goalStatus = "Load the selected application's current verified controls."
        }
    }

    func loadGoalCapabilities() {
        guard !worldModelBusy, goalRunSubmissionPayload == nil,
              goalSystems.contains(where: { $0.id == selectedGoalSystemID }) else { return }
        goalCapabilities = []
        selectedGoalCapabilityID = ""
        invalidateGoalPreview()
        goalRequest = .system
        worldModelBusy = true
        goalStatus = "Checking current evidence for the selected application…"
        worldModel("system", id: selectedGoalSystemID)
    }

    func invalidateGoalPreview() {
        guard goalRunSubmissionPayload == nil else { return }
        goalPlanPreview = nil
        preparedGoalSynthesisPayload = nil
    }

    func previewGoal(capability: GoalCapabilityOption, value: GoalLiteralValue) {
        guard !worldModelBusy, goalRunSubmissionPayload == nil,
              capability.systemID == selectedGoalSystemID,
              let system = goalSystems.first(where: { $0.id == capability.systemID }),
              system.fingerprint == capability.systemFingerprint else { return }
        let valueType: String
        let encodedValue: Any
        switch value {
        case .number(let number):
            guard capability.input.valueType == "number", number.isFinite else {
                goalStatus = "Enter a finite number for this control."
                return
            }
            valueType = "number"
            encodedValue = number
        case .boolean(let boolean):
            guard capability.input.valueType == "boolean" else {
                goalStatus = "Choose a state that matches this control's typed input."
                return
            }
            valueType = "boolean"
            encodedValue = boolean
        }
        let seed: [String: Any] = [
            "capability_id": capability.id,
            "input_name": capability.input.name,
            "binding": [
                "source": "literal",
                "value": ["type": valueType, "value": encodedValue],
                "port": capability.input.wireObject,
            ],
        ]
        let payload: [String: Any] = [
            "system_id": capability.systemID,
            "goal_capability_id": capability.id,
            "goal_output": capability.output.name,
            "seeds": [seed],
        ]
        guard let data = try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys]),
              let json = String(data: data, encoding: .utf8) else {
            goalStatus = "Sage could not encode this bounded typed goal."
            return
        }
        preparedGoalSynthesisPayload = data
        goalPlanPreview = nil
        goalRequest = .preview
        worldModelBusy = true
        goalStatus = "Synthesizing a proposal from current restored evidence…"
        worldModel("synthesize_goal", id: UUID().uuidString.lowercased(), json: json)
    }

    func runPreparedGoal(taskDescription: String) {
        guard !worldModelBusy, goalSubmissionNeedsRetry == false,
              goalPlanPreview != nil,
              let synthesisData = preparedGoalSynthesisPayload,
              var payload = try? JSONSerialization.jsonObject(with: synthesisData) as? [String: Any] else { return }
        let request = taskDescription.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !request.isEmpty, request.utf8.count <= 512 else {
            goalStatus = "Add a task description under 512 bytes before starting."
            return
        }
        payload["request"] = request
        guard let data = try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys]) else {
            goalStatus = "Sage could not encode this reviewed goal submission."
            return
        }
        goalRunSubmissionID = UUID().uuidString.lowercased()
        goalRunSubmissionPayload = data
        dispatchGoalSubmission()
    }

    func retryGoalSubmission() {
        guard goalSubmissionNeedsRetry, goalRunSubmissionPayload != nil else { return }
        dispatchGoalSubmission()
    }

    private func dispatchGoalSubmission() {
        guard !worldModelBusy, let id = goalRunSubmissionID,
              let data = goalRunSubmissionPayload,
              let json = String(data: data, encoding: .utf8) else { return }
        goalSubmissionNeedsRetry = false
        goalRequest = .run
        worldModelBusy = true
        goalStatus = "Submitting the same declared goal. Sage will recheck the target and ask approval before each action…"
        worldModel("run_goal", id: id, json: json)
    }

    func openFileStreamCopy() {
        guard connectionState == .connected,
              !worldModelBusy,
              learningSessionID == nil,
              pendingDecision == nil else { return }
        fileStreamCopyStatus = ""
        fileStreamCopyPresented = true
    }

    func submitFileStreamCopy(sourcePath: String, destinationPath: String, overwrite: Bool) {
        guard !worldModelBusy,
              fileStreamCopySubmissionPayload == nil,
              !sourcePath.isEmpty,
              !destinationPath.isEmpty else { return }
        let payload: [String: Any] = [
            "source_path": sourcePath,
            "destination_path": destinationPath,
            "overwrite": overwrite,
            "request": "Copy the selected local file to the selected destination",
        ]
        guard let data = try? JSONSerialization.data(withJSONObject: payload, options: [.sortedKeys]) else {
            fileStreamCopyStatus = "Sage could not encode this bounded file-copy request."
            return
        }
        fileStreamCopySubmissionID = UUID().uuidString.lowercased()
        fileStreamCopySubmissionPayload = data
        fileStreamCopyNeedsRetry = false
        dispatchFileStreamCopy()
    }

    func retryFileStreamCopy() {
        guard fileStreamCopyNeedsRetry, fileStreamCopySubmissionPayload != nil else { return }
        dispatchFileStreamCopy()
    }

    private func dispatchFileStreamCopy() {
        guard !worldModelBusy,
              let id = fileStreamCopySubmissionID,
              let data = fileStreamCopySubmissionPayload,
              let json = String(data: data, encoding: .utf8) else { return }
        fileStreamCopyNeedsRetry = false
        goalRequest = .fileStreamCopy
        worldModelBusy = true
        fileStreamCopyStatus = "Submitting the exact paths. Sage will resolve them again and request approval before reading or writing."
        worldModel("run_file_stream_copy", id: id, json: json)
    }

    func worldModel(_ operation: String, id: String = "", json: String = "") {
        var request = Sage_Ipc_V2_WorldModelCommand()
        request.operation = operation
        request.id = id
        request.json = json
        Task {
            do { try await client.worldModel(request) }
            catch {
                worldModelBusy = false
                worldModelStatus = error.localizedDescription
                if let goalRequest {
                    goalRequestFailed(goalRequest, message: error.localizedDescription)
                }
                if controllerRequest != nil {
                    controllerDraftStatus = error.localizedDescription
                    controllerRequest = nil
                }
                errorMessage = error.localizedDescription
            }
        }
    }

    private func goalRequestFailed(_ request: GoalRequest, message: String) {
        switch request {
        case .run:
            // The command identity and exact payload remain stable so retry is idempotent
            // even when Core committed the task but its receipt was lost.
            goalRequest = nil
            goalSubmissionNeedsRetry = true
            goalStatus = "Sage could not confirm the result. Retry the same submission to safely recover its task: \(message)"
        case .list:
            goalRequest = nil
            goalSystems = []
            goalStatus = "Could not load discovered applications: \(message)"
        case .system:
            goalRequest = nil
            goalCapabilities = []
            selectedGoalCapabilityID = ""
            goalStatus = "Could not verify current application controls: \(message)"
        case .preview:
            goalRequest = nil
            goalPlanPreview = nil
            preparedGoalSynthesisPayload = nil
            goalStatus = "Could not prepare a current procedure preview: \(message)"
        case .fileStreamCopy:
            goalRequest = nil
            fileStreamCopyNeedsRetry = true
            fileStreamCopyStatus = "Sage could not confirm the submission. Retry the same request to recover safely: \(message)"
        }
    }

    private func applyGoalResult(_ result: [String: Any]) {
        guard let request = goalRequest else { return }
        switch request {
        case .list:
            guard let values = result["systems"] as? [Any] else {
                goalRequestFailed(request, message: "Core returned no valid system list.")
                return
            }
            let systems = values.compactMap(GoalSystemOption.init)
                .filter { $0.kind == "application" }
                .sorted { $0.label.localizedCaseInsensitiveCompare($1.label) == .orderedAscending }
            goalSystems = systems
            if !systems.contains(where: { $0.id == selectedGoalSystemID }) {
                selectedGoalSystemID = systems.first?.id ?? ""
            }
            goalCapabilities = []
            selectedGoalCapabilityID = ""
            goalPlanPreview = nil
            preparedGoalSynthesisPayload = nil
            goalRequest = nil
            goalStatus = systems.isEmpty
                ? "Discover an app from the menu bar to add controls."
                : "Load controls to continue."
        case .system:
            guard let value = result["system"],
                  let system = GoalSystemOption(value),
                  system.id == selectedGoalSystemID,
                  goalSystems.contains(where: { $0.id == system.id && $0.fingerprint == system.fingerprint }),
                  let values = result["capabilities"] as? [Any] else {
                goalRequestFailed(request, message: "The selected system changed or returned an incomplete response. Refresh it before previewing.")
                return
            }
            let capabilities = values.compactMap { GoalCapabilityOption($0, for: system) }
                .sorted { $0.label.localizedCaseInsensitiveCompare($1.label) == .orderedAscending }
            goalCapabilities = capabilities
            selectedGoalCapabilityID = capabilities.first?.id ?? ""
            goalPlanPreview = nil
            preparedGoalSynthesisPayload = nil
            goalRequest = nil
            goalStatus = capabilities.isEmpty
                ? "No current, reversibly tested application controls meet the bounded goal-builder contract."
                : "Select a tested control and typed value to preview a procedure."
        case .preview:
            guard result["requires_fresh_authority_and_runtime_review"] as? Bool == true,
                  let proposal = result["proposal"] as? [String: Any],
                  let nodes = proposal["nodes"] as? [[String: Any]],
                  !nodes.isEmpty, nodes.count <= 128,
                  let schedule = result["schedule"] as? [String: Any],
                  let waveValues = schedule["waves"] as? [[String]],
                  !waveValues.isEmpty, waveValues.count <= 128,
                  let initialAdvance = result["initial_runtime_advance"] as? [String: Any],
                  let firstWave = initialAdvance["proposal_wave"] as? [[String: Any]],
                  !firstWave.isEmpty,
                  let timeNumber = schedule["estimated_elapsed_micros"] as? NSNumber else {
                goalRequestFailed(request, message: "The proposal did not satisfy Sage's bounded preview contract.")
                return
            }
            let capabilityByID = Dictionary(goalCapabilities.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
            let nodeIDs = nodes.compactMap { $0["id"] as? String }
            let firstWaveNodeIDs = firstWave.compactMap { $0["node_id"] as? String }
            guard nodeIDs.count == nodes.count,
                  Set(nodeIDs).count == nodeIDs.count,
                  firstWaveNodeIDs.count == firstWave.count,
                  Set(firstWaveNodeIDs).count == firstWaveNodeIDs.count,
                  waveValues.flatMap({ $0 }).sorted() == nodeIDs.sorted(),
                  Set(firstWaveNodeIDs).isSubset(of: Set(nodeIDs)) else {
                goalRequestFailed(request, message: "The procedure schedule did not cover its exact bounded node set.")
                return
            }
            var capabilityByNodeID: [String: GoalCapabilityOption] = [:]
            for node in nodes {
                guard let id = node["id"] as? String,
                      let kind = node["kind"] as? [String: Any],
                      let capabilityID = kind["capability_id"] as? String,
                      let capability = capabilityByID[capabilityID] else { continue }
                capabilityByNodeID[id] = capability
            }
            let steps = nodes.compactMap { node -> GoalPlanStep? in
                guard let id = node["id"] as? String,
                      let kind = node["kind"] as? [String: Any],
                      kind["kind"] as? String == "capability_call",
                      let capabilityID = kind["capability_id"] as? String,
                      let capability = capabilityByID[capabilityID],
                      capabilityByNodeID[id] != nil,
                      let systemID = kind["system_id"] as? String,
                      systemID == capability.systemID,
                      let fingerprint = kind["system_fingerprint"] as? String,
                      fingerprint == capability.systemFingerprint,
                      let outputs = node["outputs"] as? [String: Any],
                      outputs.count == 1,
                      let outputValue = outputs[capability.output.name],
                      let declaredOutput = GoalPortOption(outputValue),
                      declaredOutput == capability.output,
                      let bindings = kind["input_bindings"] as? [String: Any],
                      bindings.count == 1,
                      let binding = bindings[capability.input.name] as? [String: Any],
                      let source = binding["source"] as? String else { return nil }
                let inputSummary: String
                if source == "literal" {
                    guard let portValue = binding["port"],
                          let port = GoalPortOption(portValue),
                          port == capability.input,
                          let typedValue = binding["value"] as? [String: Any],
                          typedValue["type"] as? String == capability.input.valueType,
                          let rawValue = typedValue["value"] else { return nil }
                    if capability.input.valueType == "number",
                       let number = rawValue as? NSNumber,
                       CFGetTypeID(number) != CFBooleanGetTypeID(),
                       number.doubleValue.isFinite {
                        inputSummary = "\(capability.input.name) = \(number.stringValue)"
                    } else if capability.input.valueType == "boolean",
                              let number = rawValue as? NSNumber,
                              CFGetTypeID(number) == CFBooleanGetTypeID() {
                        inputSummary = "\(capability.input.name) = \(number.boolValue ? "on" : "off")"
                    } else {
                        return nil
                    }
                } else if source == "result" {
                    guard let producer = binding["producer"] as? String,
                          let output = binding["output"] as? String,
                          let producerCapability = capabilityByNodeID[producer],
                          producerCapability.output.name == output,
                          producerCapability.output.valueType == capability.input.valueType,
                          producerCapability.output.privacy == capability.input.privacy,
                          producerCapability.output.maximumBytes == capability.input.maximumBytes,
                          let producerIndex = nodeIDs.firstIndex(of: producer) else { return nil }
                    inputSummary = "\(capability.input.name) from verified output of step \(producerIndex + 1)"
                } else {
                    return nil
                }
                return GoalPlanStep(
                    id: id,
                    capabilityID: capabilityID,
                    capabilityLabel: capability.label,
                    inputSummary: inputSummary,
                    effects: capability.effects,
                    verification: capability.verification,
                    restoration: capability.restoration
                )
            }
            guard steps.count == nodes.count,
                  capabilityByID[selectedGoalCapabilityID] != nil,
                  steps.contains(where: { $0.capabilityID == selectedGoalCapabilityID }) else {
                goalRequestFailed(request, message: "The synthesized procedure contains an unsupported or stale capability.")
                return
            }
            goalPlanPreview = GoalPlanPreview(
                steps: steps,
                waves: waveValues,
                estimatedElapsedMicros: timeNumber.uint64Value
            )
            goalRequest = nil
            goalStatus = "Preview prepared from current evidence. No action has run and no authority has been granted."
        case .run:
            guard let taskID = result["task_id"] as? String,
                  UUID(uuidString: taskID) != nil,
                  result["task_submitted"] as? Bool == true || result["deduplicated"] as? Bool == true else {
                goalRequestFailed(request, message: "Core returned no confirmed task identity.")
                return
            }
            goalRequest = nil
            goalRunSubmissionID = nil
            goalRunSubmissionPayload = nil
            goalSubmissionNeedsRetry = false
            goalStatus = "Started task \(taskID). Sage will request fresh approval before each action and verify every result."
            goalBuilderPresented = false
            requestSnapshot(immediate: true)
        case .fileStreamCopy:
            guard let taskID = result["task_id"] as? String,
                  UUID(uuidString: taskID) != nil,
                  result["task_submitted"] as? Bool == true || result["deduplicated"] as? Bool == true,
                  let maximumBytes = result["maximum_bytes"] as? NSNumber,
                  maximumBytes.intValue == 16 * 1024 * 1024 else {
                goalRequestFailed(request, message: "Core returned no confirmed bounded file-copy task identity.")
                return
            }
            goalRequest = nil
            fileStreamCopySubmissionID = nil
            fileStreamCopySubmissionPayload = nil
            fileStreamCopyNeedsRetry = false
            fileStreamCopyStatus = "Started task \(taskID). Review Sage's exact read and write approvals in the decision inbox."
            requestSnapshot(immediate: true)
        }
    }

    func compileControllerDraft(taskID: String) {
        guard !worldModelBusy, learningSessionID == nil else { return }
        controllerDraftTaskID = taskID
        controllerDraftStatus = "Compiling from this task's saved verification evidence…"
        controllerRequest = .compile(taskID: taskID)
        worldModelBusy = true
        worldModel("compile_controller_draft", id: taskID)
    }

    func inspectControllerDraft(_ draft: ControllerDraftRecord) {
        guard !worldModelBusy, pendingDecision == nil else { return }
        controllerRequest = .inspect(id: draft.id)
        controllerDraftStatus = "Loading the exact saved procedure for review…"
        worldModelBusy = true
        worldModel("get_controller_draft", id: draft.id)
    }

    func reviewControllerDraft(_ draft: ControllerDraftRecord) {
        guard !worldModelBusy,
              case .controllerDraft(let current)? = pendingDecision,
              current.id == draft.id else { return }
        let payload: [String: Any] = ["expected_revision": draft.revision]
        guard let data = try? JSONSerialization.data(withJSONObject: payload) else {
            controllerDraftStatus = "Sage could not prepare the controller review request."
            return
        }
        controllerRequest = .review(id: draft.id)
        controllerDraftStatus = "Passively checking the current app and rebinding every control…"
        worldModelBusy = true
        worldModel("review_controller_draft", id: draft.id, json: String(decoding: data, as: UTF8.self))
    }

    func runReviewedController(_ draft: ControllerDraftRecord) {
        guard !worldModelBusy,
              draft.status == "reviewed",
              case .controllerDraft(let current)? = pendingDecision,
              current.id == draft.id,
              current.revision == draft.revision else { return }
        let payload: [String: Any] = [
            "controller_id": draft.id,
            "expected_revision": draft.revision,
        ]
        guard let data = try? JSONSerialization.data(withJSONObject: payload) else {
            controllerDraftStatus = "Sage could not prepare the controller run request."
            return
        }
        deferDecision()
        controllerRequest = .run(id: draft.id)
        controllerDraftStatus = "Checking the exact foreground app. Every action will still require fresh approval."
        worldModelBusy = true
        worldModel("run_controller", id: UUID().uuidString.lowercased(), json: String(decoding: data, as: UTF8.self))
    }

    private func decodeControllerDraft(_ value: Any?) -> ControllerDraftRecord? {
        guard let value,
              let data = try? JSONSerialization.data(withJSONObject: value),
              let json = String(data: data, encoding: .utf8) else { return nil }
        return try? decodeKnowledge(ControllerDraftRecord.self, json)
    }

    private func decodeControllerDrafts(_ value: Any?) -> [ControllerDraftRecord]? {
        guard let value,
              let data = try? JSONSerialization.data(withJSONObject: value),
              let json = String(data: data, encoding: .utf8) else { return nil }
        return try? decodeKnowledge([ControllerDraftRecord].self, json)
    }

    private func decodeRendererCandidates(_ value: Any?) -> [RendererCandidateRecord]? {
        guard let value,
              let data = try? JSONSerialization.data(withJSONObject: value),
              let json = String(data: data, encoding: .utf8) else { return nil }
        return try? decodeKnowledge([RendererCandidateRecord].self, json)
    }

    private func decodeRendererTransportObservation(
        _ value: Any?
    ) -> RendererTransportObservationRecord? {
        guard let value,
              let data = try? JSONSerialization.data(withJSONObject: value),
              let json = String(data: data, encoding: .utf8) else { return nil }
        return try? decodeKnowledge(RendererTransportObservationRecord.self, json)
    }

    private func decodeRendererProtocolInfoObservation(
        _ value: Any?
    ) -> RendererProtocolInfoObservationRecord? {
        guard let value,
              let data = try? JSONSerialization.data(withJSONObject: value),
              let json = String(data: data, encoding: .utf8) else { return nil }
        return try? decodeKnowledge(RendererProtocolInfoObservationRecord.self, json)
    }

    private func upsertControllerDraft(_ record: ControllerDraftRecord) {
        controllerDrafts.removeAll { $0.id == record.id }
        controllerDrafts.insert(record, at: 0)
        controllerDrafts = Array(controllerDrafts.prefix(8))
    }

    func approveLearningCandidate(_ candidate: LearningCandidate) {
        guard !worldModelBusy, learningSessionID == nil else { return }
        let payload: [String: Any] = [
            "system_id": candidate.systemID,
            "system_fingerprint": candidate.systemFingerprint,
            "permitted_probes": [candidate.id: candidate.kind],
            "expires_in_seconds": 600,
        ]
        guard let data = try? JSONSerialization.data(withJSONObject: payload) else {
            worldModelStatus = "Sage could not prepare this exact-control approval."
            return
        }
        learningApprovedCandidate = candidate
        worldModelBusy = true
        worldModelStatus = "Requesting approval for one reversible test of \(candidate.label)…"
        worldModel("approve_learning_session", json: String(decoding: data, as: UTF8.self))
    }

    func runApprovedLearningProbe() {
        guard !worldModelBusy,
              let sessionID = learningSessionID,
              let candidate = learningApprovedCandidate else { return }
        if let expiresAt = learningExpiresAt, expiresAt <= Date() {
            worldModelStatus = "This learning approval expired. Scan and review the app again."
            learningSessionID = nil
            learningApprovedCandidate = nil
            learningExpiresAt = nil
            showNextDecision()
            return
        }
        guard let data = try? JSONSerialization.data(withJSONObject: ["control_id": candidate.id]) else { return }
        worldModelBusy = true
        worldModelStatus = "Testing \(candidate.label) and restoring its exact previous value…"
        worldModel("run_learning_probe", id: sessionID, json: String(decoding: data, as: UTF8.self))
    }

    func stopLearningSession() {
        guard !worldModelBusy, let sessionID = learningSessionID else { return }
        worldModelBusy = true
        worldModelStatus = "Stopping the learning session…"
        worldModel("stop_learning_session", id: sessionID)
    }

    func discoverCurrentApplication() {
        guard !worldModelBusy else { return }
        worldModelBusy = true
        worldModelStatus = "Inspecting the current app without activating controls…"
        Task {
            await start()
            guard connectionState == .connected else {
                worldModelBusy = false
                worldModelStatus = errorMessage ?? "Sage Core is unavailable."
                return
            }
            var request = Sage_Ipc_V2_WorldModelCommand()
            request.operation = "discover_current_application"
            do {
                try await client.worldModel(request)
            } catch {
                worldModelBusy = false
                worldModelStatus = error.localizedDescription
            }
        }
    }

    func discoverPairedBrowser() {
        guard !worldModelBusy else { return }
        worldModelBusy = true
        worldModelStatus = "Inspecting the foreground paired browser tab without activating controls…"
        Task {
            await start()
            guard connectionState == .connected else {
                worldModelBusy = false
                worldModelStatus = errorMessage ?? "Sage Core is unavailable."
                return
            }
            var request = Sage_Ipc_V2_WorldModelCommand()
            request.operation = "discover_paired_browser"
            do {
                try await client.worldModel(request)
            } catch {
                worldModelBusy = false
                worldModelStatus = error.localizedDescription
            }
        }
    }

    func discoverLocalMediaRenderers() {
        guard !worldModelBusy else { return }
        upnpRendererCandidates = []
        upnpRendererTransportStates = [:]
        upnpRendererProtocolSummaries = [:]
        worldModelBusy = true
        worldModelStatus = "Searching the private local network for UPnP media renderers. Results are untrusted and cannot control devices."
        Task {
            await start()
            guard connectionState == .connected else {
                worldModelBusy = false
                worldModelStatus = errorMessage ?? "Sage Core is unavailable."
                return
            }
            var request = Sage_Ipc_V2_WorldModelCommand()
            request.operation = "discover_upnp_media_renderers"
            do {
                try await client.worldModel(request)
            } catch {
                worldModelBusy = false
                worldModelStatus = error.localizedDescription
            }
        }
    }

    func discoverSagePeers() {
        guard !worldModelBusy else { return }
        LocalNetworkAccess.requestFromUserAction()
        sagePeerCandidates = []
        worldModelBusy = true
        peerDiscoveryBusy = true
        worldModelStatus = "Searching for Sage devices on the selected private LAN. Candidates remain unpaired and untrusted."
        Task {
            await start()
            guard connectionState == .connected else {
                worldModelBusy = false
                peerDiscoveryBusy = false
                worldModelStatus = errorMessage ?? "Sage Core is unavailable."
                return
            }
            var discovery = Sage_Ipc_V2_PeerCommand()
            var request = Sage_Ipc_V2_PeerDiscoveryRequest()
            request.scanDurationMs = 2_500
            discovery.discover = request
            let requestID = UUID().uuidString
            peerDiscoveryRequestID = requestID
            do {
                try await client.peerDiscovery(discovery, requestID: requestID)
            } catch {
                peerDiscoveryRequestID = nil
                worldModelBusy = false
                peerDiscoveryBusy = false
                worldModelStatus = error.localizedDescription
            }
        }
    }

    func createSagePeerInvitation() {
        guard sagePeerPairingAvailable, !peerPairingBusy else { return }
        LocalNetworkAccess.requestFromUserAction()
        peerPairingBusy = true
        peerPairingStatus = "Preparing a short-lived invitation on this private network…"
        Task {
            await start()
            guard sagePeerPairingAvailable else {
                peerPairingBusy = false
                peerPairingStatus = errorMessage ?? "Sage Core does not support pairing on this connection."
                return
            }
            var peer = Sage_Ipc_V2_PeerCommand()
            var invitation = Sage_Ipc_V2_PeerPairingInvitationRequest()
            invitation.directCompanion = client.supportsDirectCompanionPairing
            peer.createInvitation = invitation
            let requestID = UUID().uuidString
            peerPairingRequestIDs.insert(requestID)
            do {
                try await client.peerPairing(peer, requestID: requestID)
            } catch {
                peerPairingRequestIDs.remove(requestID)
                peerPairingBusy = false
                peerPairingStatus = error.localizedDescription
            }
        }
    }

    func joinSagePeerInvitation() {
        guard canJoinSagePeerInvitation else { return }
        var request = Sage_Ipc_V2_PeerPairingJoinRequest()
        if !peerPairingQRInput.hasPrefix("sage-direct:") {
            guard let candidate = sagePeerCandidates.first(where: { $0.id == selectedPeerCandidateID }) else { return }
            let hex = Array(candidate.id.utf8)
            guard hex.count == 64 else { return }
            let bytes = stride(from: 0, to: hex.count, by: 2).compactMap { offset in
                UInt8(String(decoding: hex[offset..<offset + 2], as: UTF8.self), radix: 16)
            }
            guard bytes.count == 32 else {
                peerPairingStatus = "The selected discovery identity is malformed. Search again before pairing."
                return
            }
            request.peerID = Data(bytes)
        }
        request.qrPayload = peerPairingQRInput
        peerPairingQRInput = ""
        var peer = Sage_Ipc_V2_PeerCommand()
        peer.joinInvitation = request
        peerPairingBusy = true
        peerPairingStatus = "Checking the signed invitation…"
        let requestID = UUID().uuidString
        peerPairingRequestIDs.insert(requestID)
        Task {
            await start()
            guard sagePeerPairingAvailable else {
                peerPairingBusy = false
                peerPairingStatus = errorMessage ?? "Sage Core does not support pairing on this connection."
                return
            }
            do {
                try await client.peerPairing(peer, requestID: requestID)
                request.qrPayload = ""
            } catch {
                peerPairingRequestIDs.remove(requestID)
                request.qrPayload = ""
                peerPairingBusy = false
                peerPairingStatus = error.localizedDescription
            }
        }
    }

    func resolveSagePeerConfirmation(_ confirmation: SagePeerConfirmationRecord, approved: Bool) {
        guard peerPairingConfirmation?.challengeID == confirmation.challengeID else { return }
        peerPairingConfirmation = nil
        var response = Sage_Ipc_V2_PeerPairingConfirmationResponse()
        response.challengeID = confirmation.challengeID
        response.approved = approved
        var peer = Sage_Ipc_V2_PeerCommand()
        peer.confirmation = response
        Task {
            do {
                try await client.peerPairing(peer)
                if !approved {
                    peerPairingStatus = "Pairing denied. No trust or access was created."
                }
            } catch {
                peerPairingStatus = error.localizedDescription
            }
        }
    }

    func cancelSagePeerPairing() {
        guard sagePeerPairingAvailable,
              let operationID = peerPairingInvitation?.operationID ?? currentPeerPairingOperationID else { return }
        var request = Sage_Ipc_V2_PeerPairingCancelRequest()
        request.operationID = operationID
        var peer = Sage_Ipc_V2_PeerCommand()
        peer.cancel = request
        peerPairingConfirmation = nil
        peerPairingStatus = "Cancelling pairing…"
        Task {
            do {
                try await client.peerPairing(peer)
                peerPairingInvitation = nil
            } catch {
                peerPairingStatus = error.localizedDescription
            }
        }
    }

    func observeRendererTransport(_ candidate: RendererCandidateRecord) {
        guard !worldModelBusy else { return }
        worldModelBusy = true
        worldModelStatus = "Rechecking this renderer, then reading its reported transport state…"
        Task {
            await start()
            guard connectionState == .connected else {
                worldModelBusy = false
                worldModelStatus = errorMessage ?? "Sage Core is unavailable."
                return
            }
            var request = Sage_Ipc_V2_WorldModelCommand()
            request.operation = "observe_upnp_transport"
            var identity = Sage_Ipc_V2_UpnpRendererObservationTarget()
            identity.uniqueDeviceName = candidate.uniqueDeviceName
            identity.descriptionSha256 = candidate.descriptionSha256
            request.upnpRendererObservationTarget = identity
            do {
                try await client.worldModel(request)
            } catch {
                worldModelBusy = false
                worldModelStatus = error.localizedDescription
            }
        }
    }

    func observeRendererProtocolInfo(_ candidate: RendererCandidateRecord) {
        guard !worldModelBusy, candidate.connectionManagerServiceType != nil else { return }
        worldModelBusy = true
        worldModelStatus = "Rechecking this renderer, then reading its advertised receiver formats…"
        Task {
            await start()
            guard connectionState == .connected else {
                worldModelBusy = false
                worldModelStatus = errorMessage ?? "Sage Core is unavailable."
                return
            }
            var request = Sage_Ipc_V2_WorldModelCommand()
            request.operation = "observe_upnp_protocol_info"
            var identity = Sage_Ipc_V2_UpnpRendererObservationTarget()
            identity.uniqueDeviceName = candidate.uniqueDeviceName
            identity.descriptionSha256 = candidate.descriptionSha256
            request.upnpRendererObservationTarget = identity
            do {
                try await client.worldModel(request)
            } catch {
                worldModelBusy = false
                worldModelStatus = error.localizedDescription
            }
        }
    }

    func schedule(name: String, request: String, date: Date, interval: Int, folder: String) {
        let formatter = ISO8601DateFormatter()
        let trigger: [String: Any]
        if !folder.isEmpty { trigger = ["kind": "folder_changed", "path": folder] }
        else if interval == -1 {
            let calendar = Calendar.current
            let weekday = (calendar.component(.weekday, from: date) + 5) % 7
            trigger = ["kind": "weekly", "weekdays": [weekday],
                       "hour": calendar.component(.hour, from: date), "minute": calendar.component(.minute, from: date)]
        }
        else if interval > 0 { trigger = ["kind": "interval", "seconds": interval] }
        else { trigger = ["kind": "once", "at": formatter.string(from: date)] }
        let record: [String: Any] = ["id": UUID().uuidString.lowercased(), "name": name, "request": request,
            "conversation_id": UUID().uuidString.lowercased(), "trigger": trigger, "enabled": true,
            "next_run_at": formatter.string(from: date), "last_condition": false]
        if let data = try? JSONSerialization.data(withJSONObject: record) {
            var command = Sage_Ipc_V2_WorkflowCommand()
            command.operation = "save_schedule"; command.json = String(decoding: data, as: UTF8.self)
            command.backgroundExpiresAtUnixMs = Int64(Date().addingTimeInterval(30 * 86400).timeIntervalSince1970 * 1000)
            command.maximumRuns = 100
            if !folder.isEmpty {
                var scope = Sage_Ipc_V2_ResourceScope(); scope.root = folder; scope.effects = [.read]
                command.backgroundResources = [scope]
            }
            Task { do { try await client.workflow(command) } catch { errorMessage = error.localizedDescription } }
        }
    }

    func resume(taskID: String) {
        Task { do { try await client.control(taskID: taskID, operation: .resume); refreshState() } catch { errorMessage = error.localizedDescription } }
    }

    func toggleVoiceInput() {
        if setup.ledger.active?.component == .voice { setup.cancelActiveCheck() }
        voiceNotice = nil
        if universalDictationActive {
            finishUniversalDictation()
            return
        }
        switch voiceState {
        case .listening:
            voiceInput.finishCurrentCommand()
        case .idle, .wakeListening, .processing:
            invalidateVoiceRepliesForNewInput()
            Task { await voiceInput.startFromMicrophoneButton() }
        }
    }

    func cancelVoiceInput() {
        if universalDictationActive {
            cancelUniversalDictation()
            return
        }
        voiceInput.cancelCurrentCommand()
    }

    var isUniversalDictationActive: Bool { universalDictationActive }

    func setDictationFieldControlEnabled(_ enabled: Bool) {
        dictationFieldControlEnabled = enabled
        UserDefaults.standard.set(enabled, forKey: "dictationFieldControlEnabled")
        onDictationFieldControlPreferenceChange?(enabled)
    }

    func canShowDictationControl(for field: DictationFieldAnchor) -> Bool {
        !universalDictationActive || dictationTarget?.matches(field) == true
    }

    func finishUniversalDictation() {
        guard universalDictationActive else { return }
        if case .listening = voiceState {
            voiceInput.finishCurrentCommand()
        } else {
            cancelUniversalDictation()
        }
    }

    func startUniversalDictation(expectedField: DictationFieldAnchor? = nil) {
        if setup.ledger.active?.component == .voice { setup.cancelActiveCheck() }
        if universalDictationActive {
            cancelUniversalDictation()
            return
        }

        do {
            dictationTarget = try AccessibilityDictationTarget.captureFocusedTextField(
                expectedField: expectedField
            )
        } catch {
            dictationTarget = nil
            dictationStatus = error.localizedDescription
            voiceOverlay.show(phase: .error, text: error.localizedDescription)
            return
        }

        voiceInput.cancelCurrentCommand()
        cancelStreamedVoicePrefixIfNeeded()
        voiceStreamActive = false
        universalDictationActive = true
        dictationStatus = "Listening for speech to insert into the focused field."
        invalidateVoiceRepliesForNewInput()
        universalDictationStartup?.cancel()
        universalDictationStartup = Task { [weak self] in
            guard let self, !Task.isCancelled, universalDictationActive else { return }
            await voiceInput.startFromMicrophoneButton(dictation: true)
        }
    }

    private func cancelUniversalDictation() {
        universalDictationStartup?.cancel()
        universalDictationStartup = nil
        universalDictationActive = false
        dictationTarget = nil
        voiceInput.cancelCurrentCommand()
        dictationStatus = "Dictation canceled."
        voiceOverlay.show(phase: .error, text: dictationStatus)
    }

    func setWakeWordEnabled(_ enabled: Bool) {
        let revision = UUID()
        wakeWordRevision = revision
        wakeWordEnabled = enabled
        UserDefaults.standard.set(enabled, forKey: "wakeWordEnabled")
        if enabled {
            Task { [weak self] in
                guard let self, wakeWordRevision == revision, wakeWordEnabled else { return }
                await voiceInput.enableWakeWordFromUserAction(phrase: wakePhrase)
            }
        } else {
            voiceInput.configureWakeWord(enabled: false, phrase: wakePhrase)
        }
    }

    func setWakePhrase(_ phrase: String) {
        let normalized = phrase.trimmingCharacters(in: .whitespacesAndNewlines)
        wakePhrase = normalized.isEmpty ? "Hey Sage" : normalized
        UserDefaults.standard.set(wakePhrase, forKey: "wakePhrase")
        voiceInput.updateWakePhrase(wakePhrase)
    }

    func setSpokenRepliesEnabled(_ enabled: Bool) {
        spokenRepliesEnabled = enabled
        UserDefaults.standard.set(enabled, forKey: "spokenRepliesEnabled")
        if !enabled { stopSpokenReply() }
    }

    func setSpeechVoice(_ identifier: String) {
        guard SpeechVoiceOption.available.contains(where: { $0.id == identifier }) else { return }
        stopSpokenReply()
        speechVoicePreference = identifier
        UserDefaults.standard.set(identifier, forKey: "speechVoicePreference")
        speechOutput.setVoice(identifier: identifier == "system" ? nil : identifier)
    }

    func stopSpokenReply() {
        stopCurrentSpokenReply(resumeWakeListening: true)
    }

    var microphonePermissionLabel: String {
        switch voiceInput.microphoneAuthorization {
        case .authorized: "Allowed"
        case .notDetermined: "Asked when you use the mic"
        case .denied: "Off in System Settings"
        case .restricted: "Restricted"
        @unknown default: "Unavailable"
        }
    }

    var speechPermissionLabel: String {
        switch voiceInput.speechAuthorization {
        case .authorized: "Allowed"
        case .notDetermined: "Asked after microphone access"
        case .denied: "Off in System Settings"
        case .restricted: "Restricted"
        @unknown default: "Unavailable"
        }
    }

    private func connectWithRetry() async throws {
        var finalError: Error?
        for _ in 0..<30 {
            do {
                try await client.connect()
                return
            } catch SageClientError.coreBuildMismatch {
                throw SageClientError.coreBuildMismatch
            } catch {
                finalError = error
                try await Task.sleep(for: .milliseconds(150))
            }
        }
        throw finalError ?? SageClientError.connectionFailed("SAGE Core did not open its socket")
    }

    func reconnect() {
        guard started, !reconnecting else { return }
        reconnecting = true
        interactionModeReady = false
        interactionModeStatus = "Synchronizing mode after reconnect…"
        connectionState = .starting
        Task {
            defer { reconnecting = false }
            do {
                do { try await client.connect() }
                catch SageClientError.coreBuildMismatch { throw SageClientError.coreBuildMismatch }
                catch {
                    let secret = try IPCSecretStore().loadOrCreateSecret()
                    try supervisor.startIfNeeded(secret: secret)
                    try await connectWithRetry()
                }
                guard started else { client.disconnect(); return }
        try await sendPendingInteractionMode()
                connectionState = .connected
                loadCompanionSessions()
                unlockHistory()
                refreshModelConfiguration()
                requestSnapshot(immediate: true)
                refreshConversationMessages()
            } catch {
                connectionState = .failed(error.localizedDescription)
                errorMessage = error.localizedDescription
                isSubmitting = false
                if composerText.isEmpty, let unconfirmedRequest { composerText = unconfirmedRequest }
            }
        }
    }

    private func showTaskNotification(_ content: SageNotificationContent) {
        let phase: VoiceOverlayPhase = switch content.tone {
        case .success: .success
        case .attention: .error
        }
        voiceOverlay.show(phase: phase, text: content.message)
    }

    private func consume(_ event: Sage_Ipc_V2_CoreEvent) {
        defer { synchronizeSetup(); updateSetupTaskEvidence() }
        switch event.event {
        case .intentPreview(let preview):
            guard preview.streamID == intentStreamID, preview.revision == intentRevision else { return }
            intentPreview = preview
            if voiceStreamActive,
               !voiceStreamPrefixSubmitted,
               !preview.streamedPrefix.isEmpty,
               preview.status == "prepared" {
                submit(
                    source: .voice,
                    requestOverride: preview.streamedPrefix,
                    streamedPrefix: true
                )
            }
            if preview.status == "paused" || preview.status == "stopping" { requestSnapshot() }
        case .decisionResolved(let resolution):
            removeDecision(resolution.decisionID)
        case .taskAccepted(let receipt):
            if setup.acceptTask(requestID: receipt.requestID, taskID: receipt.taskID) {
                updateSetupTaskEvidence()
                requestSnapshot()
                return
            }
            if streamedPrefixRequestIDs.remove(receipt.requestID) != nil {
                activeStreamedVoiceTaskID = receipt.taskID
                if let task = tasks.first(where: { $0.taskID == receipt.taskID }),
                   isFinished(task.status) {
                    activeStreamedVoiceTaskID = nil
                    voiceStreamPrefixSubmitted = false
                    streamedVoicePrefixText = nil
                    voiceStreamActive = false
                }
            }
            if streamedFinalRequestIDs.remove(receipt.requestID) != nil {
                voiceStreamActive = false
                voiceStreamPrefixSubmitted = false
                streamedVoicePrefixText = nil
                activeStreamedVoiceTaskID = nil
            }
            if let generation = voiceRequestGenerations.removeValue(forKey: receipt.requestID),
               generation == voiceTurnGeneration {
                voiceTaskGenerations[receipt.taskID] = generation
                voiceSentenceBuffers[receipt.taskID] = ResponseSentenceBuffer()
            }
            if detachedVoiceRequestIDs.remove(receipt.requestID) == nil {
                selectedTaskID = receipt.taskID
                timeline = timelinesByTaskID.events(for: receipt.taskID)
            }
            isSubmitting = false
            draftActive = false
            if composerText == unconfirmedRequest { composerText = "" }
            unconfirmedRequest = nil
            requestSnapshot()
        case .stateSnapshot(let snapshot):
            taskSnapshotRevision &+= 1
            receivedTaskSnapshot = true
            snapshotRefresh?.received()
            refreshNotice = nil
            storageLocked = snapshot.storageLocked
            if storageLocked {
                editorGuidance.removeAll()
                fileActivity = nil
                storedData = nil
            }
            browserCompanionConnected = snapshot.browserTabOpeningConnected
            browserConnectionCheckedAt = Date()
            historyAccess.receivedSnapshot(storageLocked: snapshot.storageLocked)
            if !snapshot.storageLocked, modelConfiguration?.storageLocked != false {
                refreshModelConfiguration()
            }
            let decisions = snapshot.pendingApprovals.map { UserDecision.approval($0) }
                + snapshot.pendingQuestions.map { UserDecision.question($0) }
            decisionInbox = Dictionary(decisions.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
            showNextDecision()
            let previousStatuses = Dictionary(tasks.map { ($0.taskID, $0.status) }, uniquingKeysWith: { first, _ in first })
            tasks = snapshot.tasks
            if tasks.allSatisfy({ isFinished($0.status) }) && !companionSharing.hasUnsettledWork && !airDropTransfer.isBusy && !peerPairingBusy { stoppingAllTasks = false }
            for task in tasks {
                settleTaskPresentation(task, previousStatus: previousStatuses[task.taskID])
            }
            stoppingTaskIDs = stoppingTaskIDs.filter { id in
                tasks.contains { $0.taskID == id && !isFinished($0.status) }
            }
            let retainedTaskIDs = Set(tasks.map(\.taskID))
            streamedResponses = streamedResponses.filter { retainedTaskIDs.contains($0.key) }
            editorGuidance = editorGuidance.filter { retainedTaskIDs.contains($0.key) }
            if snapshot.hasKnowledge { applyKnowledge(snapshot.knowledge.json) }
            synchronizeSetup()
            setup.considerFirstRun(hasHistory: !tasks.isEmpty || !conversations.isEmpty,
                canPresent: !isSubmitting && pendingDecision == nil && composerText.isEmpty
                    && !goalBuilderPresented && !fileStreamCopyPresented && !modelConnectionEditorPresented)
            updateSetupTaskEvidence()
            if let conversation = selectedConversationID,
               let latest = tasks.first(where: { $0.conversationID == conversation }),
               selectedTaskID != latest.taskID {
                selectedTaskID = latest.taskID
                timeline = timelinesByTaskID.events(for: latest.taskID)
                refreshConversationMessages()
            }
            if selectedTaskID == nil, selectedConversationID == nil, !draftActive {
                selectedTaskID = visibleTasks.first?.taskID
                let conversationID = visibleTasks.first?.conversationID ?? ""
                selectedConversationID = conversationID.isEmpty ? nil : conversationID
                refreshConversationMessages()
                if let selectedTaskID {
                    timeline = timelinesByTaskID.events(for: selectedTaskID)
                }
            }
        case .taskUpdate(let task):
            let previousStatus = tasks.first(where: { $0.taskID == task.taskID })?.status
            if let index = tasks.firstIndex(where: { $0.taskID == task.taskID }) {
                tasks[index] = task
            } else {
                tasks.insert(task, at: 0)
            }
            if task.taskID == selectedTaskID {
                timeline = timelinesByTaskID.events(for: task.taskID)
            }
            if selectedTaskID == nil, selectedConversationID == nil, !draftActive {
                selectedTaskID = task.taskID
            }
            if selectedTaskID == task.taskID, !task.conversationID.isEmpty {
                selectedConversationID = task.conversationID
            }
            if task.sageSettingsConfirmation, previousStatus != .succeeded {
                refreshModelConfiguration()
            }
            settleTaskPresentation(task, previousStatus: previousStatus)
        case .agentEvent(let agentEvent):
            guard agentEvent.kind != "notification" else { return }
            if agentEvent.kind == "undo_changed", agentEvent.title == "Undo verified",
               fileActivity?.page?.entries.contains(where: { $0.sourceTaskID == agentEvent.taskID }) == true {
                refreshFileActivity()
            }
            if agentEvent.kind == "editor_guidance" {
                if agentEvent.detail.isEmpty {
                    editorGuidance.removeValue(forKey: agentEvent.taskID)
                } else if agentEvent.detail.utf8.count <= 600, !stoppingAllTasks,
                          !stoppingTaskIDs.contains(agentEvent.taskID),
                          tasks.contains(where: { $0.taskID == agentEvent.taskID && !isFinished($0.status) }) {
                    editorGuidance[agentEvent.taskID] = agentEvent.detail
                }
                return
            }
            if !agentEvent.taskID.isEmpty {
                timelinesByTaskID.append(agentEvent, for: agentEvent.taskID)
                if selectedTaskID == nil, selectedConversationID == nil, !draftActive {
                    selectedTaskID = agentEvent.taskID
                }
                if selectedTaskID == agentEvent.taskID {
                    timeline = timelinesByTaskID.events(for: agentEvent.taskID)
                }
            } else {
                timeline.insert(agentEvent, at: 0)
                timeline = Array(timeline.prefix(200))
            }
            // Lifecycle deltas do not carry authoritative task/action facts.
            // Coalesce their invalidations; text/reference deltas remain local.
            if !agentEvent.taskID.isEmpty, TaskPresentationInvalidation.requiresSnapshot(
                kind: agentEvent.kind,
                hasKnownTask: tasks.contains(where: { $0.taskID == agentEvent.taskID })
            ) {
                requestSnapshot()
            }
        case .approvalRequest(let approval):
            let decision = UserDecision.approval(approval)
            decisionInbox[decision.id] = decision
            showNextDecision()
        case .questionRequest(let question):
            let decision = UserDecision.question(question)
            decisionInbox[decision.id] = decision
            showNextDecision()
        case .error(let error):
            if failFileActivity(requestID: error.requestID, message: error.message) { return }
            if failStoredData(requestID: error.requestID, message: error.message) { return }
            if companionAvailability.failed(request: error.requestID, detail: error.message) { return }
            if companionSharing.requests[error.requestID.lowercased()] != nil {
                companionSharing.failed(error.requestID, detail: error.message)
                return
            }
            if error.requestID == peerDiscoveryRequestID {
                peerDiscoveryRequestID = nil
                worldModelBusy = false; peerDiscoveryBusy = false
                worldModelStatus = error.message
                return
            }
            if peerPairingRequestIDs.remove(error.requestID) != nil {
                peerPairingBusy = false; peerPairingInvitation = nil; peerPairingConfirmation = nil
                currentPeerPairingOperationID = nil; peerPairingStatus = error.message
                return
            }
            if error.taskID.isEmpty { stoppingAllTasks = false }
            if setup.recognizesCancellation(error.requestID) { return }
            if error.requestID == deviceDirectoryRequestID {
                deviceDirectoryDeadline?.cancel()
                deviceDirectoryBusy = false
                deviceDirectoryRequestID = nil
                savingDeviceProfile = false
                deviceDirectoryStatus = error.message
                return
            }
            if setup.recognizes(error.requestID) {
                setup.fail(error.requestID, message: error.message)
                return
            }
            if error.requestID == modelConfigurationRequestID {
                modelConfigurationBusy = false
                modelConfigurationRequestID = nil
                modelConfigurationSaving = false
                openModelEditorAfterLoad = false
                modelConfigurationStatus = error.message
                return
            }
            historyAccess.failed(requestID: error.requestID)
            if worldModelBusy {
                worldModelBusy = false
                peerDiscoveryBusy = false
                worldModelStatus = error.message
            }
            if let goalRequest {
                goalRequestFailed(goalRequest, message: error.message)
            }
            if controllerRequest != nil {
                controllerDraftStatus = error.message
                controllerRequest = nil
            }
            if !error.requestID.isEmpty { voiceRequestGenerations.removeValue(forKey: error.requestID) }
            detachedVoiceRequestIDs.remove(error.requestID)
            if streamedPrefixRequestIDs.remove(error.requestID) != nil {
                voiceStreamPrefixSubmitted = false
                streamedVoicePrefixText = nil
                voiceNotice = "Sage could not start the prepared step. Your speech remains a draft."
            }
            if streamedFinalRequestIDs.remove(error.requestID) != nil {
                voiceStreamActive = false
                if composerText.isEmpty, let unconfirmedRequest {
                    composerText = streamedVoicePrefixText
                        .flatMap { remainingVoiceRequest(after: $0, in: unconfirmedRequest) }
                        ?? unconfirmedRequest
                }
                unconfirmedRequest = nil
                voiceNotice = "The app step may already have run. Stop the held task, then continue from the remaining request."
            }
            if composerText.isEmpty, let unconfirmedRequest { composerText = unconfirmedRequest }
            unconfirmedRequest = nil
            if !error.taskID.isEmpty { stopSpokenReplyIfNeeded(for: error.taskID) }
            if let presentation = SageNotificationPresentation.taskFailure(
                code: error.code,
                taskID: error.taskID
            ) {
                showTaskNotification(presentation)
            }
            resolvingDecision = false
            isSubmitting = false
            if error.taskID.isEmpty { errorMessage = error.message }
            requestSnapshot()
        case .knowledgeState(let state):
            let matches = historyRequests.accept(requestId: state.requestID, conversationId: state.conversationID, selectedId: selectedConversationID)
            if matches { historyRefresh?.received() }
            applyKnowledge(state.json, historyConversationID: matches ? state.conversationID : nil)
        case .fileActivityPage(let page):
            if fileActivity?.requestID == page.requestID, fileActivity?.taskID == page.taskID {
                fileActivity?.requestID = nil
                fileActivity?.page = page
            }
        case .storedDataInventory(let inventory):
            if storedData?.requestID == inventory.requestID, storedData?.taskID == inventory.taskID {
                storedData?.requestID = nil
                storedData?.inventory = inventory
            }
        case .workflowState(let state):
            if let data = try? decodeKnowledge(WorkflowData.self, state.json) {
                skills = data.skills; workflows = data.workflows; schedules = data.schedules
                skillPreview = data.skillPreview
                routineLearningEnabled = data.routineLearningEnabled ?? false
                routines = data.routines ?? []
                routineFamilies = data.routineFamilies ?? []
            }
        case .providerConnectionResult:
            break // Retained as a protocol-v2 compatibility event; Sage sends no provider probes.
        case .modelConfigurationState(let state):
            guard state.requestID == modelConfigurationRequestID else { return }
            modelConfigurationRequestID = nil
            modelConfigurationBusy = false
            modelConfiguration = state
            if modelConfigurationSaving {
                modelConnectionEditorPresented = false
                editingModelConnection = nil
                modelConfigurationStatus = "Connection saved. Hosted requests require approval before data is sent."
            } else {
                modelConfigurationStatus = ""
            }
            modelConfigurationSaving = false
            if !state.storageLocked && openModelEditorAfterLoad {
                openModelEditorAfterLoad = false
                modelConnectionEditorPresented = true
            } else if state.storageLocked && !storageLocked {
                refreshModelConfiguration()
            }
        case .deviceDirectoryState(let state):
            guard state.requestID == deviceDirectoryRequestID else { return }
            deviceDirectoryDeadline?.cancel()
            deviceDirectoryRequestID = nil
            deviceDirectoryBusy = false
            do {
                let updated = try JSONDecoder().decode(SageDeviceDirectory.self, from: Data(state.json.utf8))
                if savingDeviceProfile {
                    let previousIDs = Set(deviceDirectory?.devices.compactMap(\.id) ?? [])
                    let createdIDs = updated.devices.compactMap(\.id).filter { !previousIDs.contains($0) }
                    lastSavedDeviceID = pendingDeviceProfileID ?? (createdIDs.count == 1 ? createdIDs[0] : nil)
                }
                deviceDirectory = updated
                if savingDeviceProfile { lastSavedDeviceRevision = updated.revision }
                deviceDirectoryStatus = savingDeviceProfile ? "Device saved on this Mac." : ""
            } catch {
                deviceDirectory = nil
                deviceDirectoryStatus = "Sage could not read the device directory."
            }
            savingDeviceProfile = false
            pendingDeviceProfileID = nil
            requestSnapshot(immediate: true)
        case .worldModelState(let state):
            if setup.acceptCancellation(state.json) { return }
            if let data = state.json.data(using: .utf8),
               let value = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               value["setup_check"] != nil {
                _ = setup.acceptProbe(state.json)
                return
            }
            worldModelSnapshotJSON = state.json
            if let data = state.json.data(using: .utf8),
               let result = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                applyGoalResult(result)
                if let candidates = decodeRendererCandidates(result["renderer_candidates"]) {
                    upnpRendererCandidates = candidates
                    upnpRendererTransportStates = [:]
                    upnpRendererProtocolSummaries = [:]
                    worldModelStatus = candidates.isEmpty
                        ? "No compatible UPnP media renderers answered the bounded private-LAN scan. No device was paired or controlled."
                        : "Found \(candidates.count) UPnP media renderer candidate\(candidates.count == 1 ? "" : "s"). They remain untrusted and cannot be controlled until pairing and policy support are implemented."
                }
                if let observation = decodeRendererTransportObservation(
                    result["transport_observation"]
                ) {
                    let state = observation.state.replacingOccurrences(of: "_", with: " ")
                    let status = observation.status.replacingOccurrences(of: "_", with: " ")
                    upnpRendererTransportStates[observation.uniqueDeviceName] =
                        "\(state) · \(status) · speed \(observation.currentSpeed)"
                    worldModelStatus = "Renderer reports \(state) (\(status), speed \(observation.currentSpeed)). This is an untrusted read-only observation; no playback command was sent."
                }
                if let observation = decodeRendererProtocolInfoObservation(
                    result["protocol_info_observation"]
                ) {
                    let formats = observation.sink
                        .map(\.contentFormat)
                        .reduce(into: [String]()) { values, format in
                            if !values.contains(format) { values.append(format) }
                        }
                    let summary = formats.isEmpty
                        ? "No receiver formats advertised"
                        : formats.prefix(8).joined(separator: ", ")
                    upnpRendererProtocolSummaries[observation.uniqueDeviceName] = summary
                    worldModelStatus = "Renderer advertises receiver formats: \(summary). This is untrusted compatibility evidence; no media was sent and a working path is not yet proven."
                }
                if let summaries = decodeControllerDrafts(result["controller_drafts"]) {
                    controllerDrafts = summaries
                }
                if let record = decodeControllerDraft(result["controller_draft"]) {
                    upsertControllerDraft(record)
                    switch controllerRequest {
                    case .compile(let taskID):
                        controllerDraftTaskID = taskID
                        controllerDraftStatus = "Saved a \(record.stepCount)-step unreviewed controller draft. Fresh review is still required; this draft grants no access."
                    case .inspect:
                        let decision = UserDecision.controllerDraft(record)
                        deferredDecisions.remove(decision.id)
                        decisionInbox[decision.id] = decision
                        showNextDecision()
                        NSApplication.shared.activate(ignoringOtherApps: true)
                    case .review:
                        let decision = UserDecision.controllerDraft(record)
                        decisionInbox[decision.id] = decision
                        pendingDecision = decision
                        controllerDraftStatus = result["fresh_rebind_verified"] as? Bool == true
                            ? "Every stored control matched the fresh interface. No action ran and no permission was granted."
                            : "Controller draft updated. No access was granted."
                    case .run:
                        break
                    case nil:
                        break
                    }
                    controllerRequest = nil
                }
                if case .run(let controllerID) = controllerRequest,
                   result["controller_id"] as? String == controllerID,
                   result["task_submitted"] as? Bool == true,
                   let taskID = result["task_id"] as? String {
                    controllerDraftStatus = "Started task \(taskID). Sage will request fresh approval before each controller action."
                    controllerRequest = nil
                    requestSnapshot(immediate: true)
                }
                if let details = result["safe_learning_candidate_details"] as? [[String: Any]],
                   let system = result["system"] as? [String: Any],
                   let systemID = system["id"] as? String,
                   let fingerprint = system["fingerprint"] as? String {
                    let systemLabel = system["label"] as? String ?? "current app"
                    learningCandidates = details.compactMap { detail in
                        guard let id = detail["id"] as? String,
                              let kind = detail["kind"] as? String,
                              let role = detail["role"] as? String,
                              let label = detail["label"] as? String else { return nil }
                        return LearningCandidate(
                            id: id,
                            kind: kind,
                            role: role,
                            label: label,
                            systemID: systemID,
                            systemFingerprint: fingerprint,
                            systemLabel: systemLabel
                        )
                    }
                    decisionInbox = decisionInbox.filter { key, value in
                        if case .learning = value { return false }
                        return true
                    }
                    for candidate in learningCandidates {
                        decisionInbox[candidate.decisionID] = .learning(candidate)
                    }
                    showNextDecision()
                    if worldModelBusy, let controls = result["observed_controls"] as? Int {
                        let candidateCount = learningCandidates.count
                        let hypotheses = result["passive_capability_hypotheses"] as? Int ?? 0
                        let skipped = result["skipped_controls"] as? Int ?? 0
                        let truncation = result["discovery_truncated"] as? Bool == true ? " The scan was bounded; inspect again to refresh the current interface." : ""
                        worldModelStatus = "\(systemLabel): \(controls) controls observed; \(skipped) omitted; \(hypotheses) non-executable hypotheses recorded (\(candidateCount) support a possible reversible test). No controls were changed.\(truncation)"
                    }
                }
                if worldModelBusy,
                   result["execution_available"] as? Bool == false,
                   result["learning_available"] as? Bool == false,
                   let controls = result["observed_controls"] as? Int,
                   let system = result["system"] as? [String: Any] {
                    let systemLabel = system["label"] as? String ?? "Paired browser origin"
                    let skipped = result["skipped_controls"] as? Int ?? 0
                    let truncation = result["truncated"] as? Bool == true ? " The scan reached its safety limit." : ""
                    worldModelStatus = "\(systemLabel): \(controls) visible controls recorded as private evidence; \(skipped) labels were omitted. No controls were activated or enabled for execution.\(truncation)"
                }
                if let session = result["session"] as? [String: Any],
                   let sessionID = session["id"] as? String {
                    learningSessionID = sessionID
                    if let candidate = learningApprovedCandidate {
                        decisionInbox.removeValue(forKey: candidate.decisionID)
                        showNextDecision()
                    }
                    if let expires = session["expires_at"] as? String {
                        let formatter = DateFormatter()
                        formatter.locale = Locale(identifier: "en_US_POSIX")
                        formatter.calendar = Calendar(identifier: .gregorian)
                        formatter.timeZone = TimeZone(secondsFromGMT: 0)
                        for suffix in [".SSSSSSSSSXXXXX", ".SSSXXXXX", "XXXXX"] {
                            formatter.dateFormat = "yyyy-MM-dd'T'HH:mm:ss\(suffix)"
                            if let date = formatter.date(from: expires) {
                                learningExpiresAt = date
                                break
                            }
                        }
                    }
                    if let permitted = session["permitted_probes"] as? [String: String],
                       let controlID = permitted.keys.first,
                       let candidate = learningCandidates.first(where: { $0.id == controlID }) {
                        learningApprovedCandidate = candidate
                    }
                    let label = learningApprovedCandidate?.label ?? "approved control"
                    worldModelStatus = "Approved for \(label): one probe at a time, up to 20 probes or 10 minutes. Each probe must restore and verify the original value."
                }
                if result["probe_id"] is String, result["restoration_verified"] as? Bool == true {
                    let label = learningApprovedCandidate?.label ?? "approved control"
                    worldModelStatus = "Verified that \(label) changed and returned to its exact previous value. Sage recorded the three readbacks as local evidence."
                }
                if result["stopped"] as? Bool == true {
                    learningSessionID = nil
                    learningApprovedCandidate = nil
                    learningExpiresAt = nil
                    worldModelStatus = "Learning approval stopped."
                    showNextDecision()
                }
                if worldModelBusy { worldModelBusy = false }
            } else if let goalRequest {
                worldModelBusy = false
                goalRequestFailed(goalRequest, message: "Core returned an unreadable goal operation response.")
            }
        case .peerDiscoveryState(let state):
            peerDiscoveryRequestID = nil
            worldModelBusy = false
            peerDiscoveryBusy = false
            let now = Int64(Date().timeIntervalSince1970 * 1_000)
            sagePeerCandidates = state.candidates.compactMap { candidate in
                guard candidate.peerID.count == 32,
                      !candidate.pairingAddress.isEmpty,
                      candidate.pairingAddress.count <= 64,
                      candidate.expiresAtUnixMs > now else { return nil }
                let identity = candidate.peerID
                    .map { String(format: "%02x", $0) }
                    .joined()
                return SagePeerCandidateRecord(
                    id: identity,
                    pairingAddress: candidate.pairingAddress,
                    expiresAtUnixMs: candidate.expiresAtUnixMs
                )
            }
            worldModelStatus = sagePeerCandidates.isEmpty
                ? "No Sage peer candidates answered on \(state.interfaceIpv4). This scan did not pair or trust any device."
                : "Found \(sagePeerCandidates.count) signed Sage peer candidate(s) on \(state.interfaceIpv4). They remain unpaired; no trust or authority was granted."
        case .peerPairingState(let state):
            if !state.requestID.isEmpty {
                peerPairingRequestIDs.remove(state.requestID)
            }
            currentPeerPairingOperationID = state.operationID
            peerPairingBusy = true
            let now = Int64(Date().timeIntervalSince1970 * 1_000)
            switch state.phase {
            case "invitation":
                guard state.qrPayload.utf8.count <= 512,
                      !state.invitationID.isEmpty,
                      state.expiresAtUnixMs > now else {
                    peerPairingInvitation = nil
                    peerPairingBusy = false
                    peerPairingStatus = "Core returned an invalid or expired QR invitation."
                    return
                }
                peerPairingInvitation = SagePeerInvitationRecord(
                    operationID: state.operationID,
                    invitationID: state.invitationID,
                    qrPayload: state.qrPayload,
                    inviterID: state.peerID.count == 32
                        ? state.peerID.map { String(format: "%02x", $0) }.joined()
                        : nil,
                    expiresAtUnixMs: state.expiresAtUnixMs
                )
                peerPairingStatus = state.detail
            case "connecting":
                peerPairingStatus = state.detail
            case "confirm_inviter", "confirm_code":
                guard state.peerID.count == 32,
                      !state.challengeID.isEmpty,
                      state.expiresAtUnixMs > now else {
                    peerPairingStatus = "The peer confirmation is malformed or expired. Pairing will fail closed."
                    return
                }
                let peerID = state.peerID.map { String(format: "%02x", $0) }.joined()
                peerPairingConfirmation = SagePeerConfirmationRecord(
                    operationID: state.operationID,
                    challengeID: state.challengeID,
                    phase: state.phase,
                    peerID: peerID,
                    authenticationCode: state.authenticationCode,
                    expiresAtUnixMs: state.expiresAtUnixMs
                )
                peerPairingStatus = state.phase == "confirm_code"
                    ? "Compare the same six-word code on both Sage devices before approving."
                    : "Check that this full device fingerprint matches the invitation owner before continuing."
            case "paired":
                peerPairingConfirmation = nil
                peerPairingInvitation = nil
                peerPairingBusy = false
                peerPairingStatus = state.detail
                currentPeerPairingOperationID = nil
            case "failed", "cancelled":
                peerPairingConfirmation = nil
                peerPairingInvitation = nil
                peerPairingBusy = false
                peerPairingStatus = state.detail
                currentPeerPairingOperationID = nil
            default:
                peerPairingStatus = state.detail
            }
        case .notification(let notification):
            isSubmitting = false
            if let presentation = SageNotificationPresentation.taskCompletion(
                title: notification.title,
                taskID: notification.taskID
            ) {
                showTaskNotification(presentation)
            }
            requestSnapshot()
            refreshConversationMessages()
        case .modelResponseDelta(let delta):
            presentResponse(delta.text, taskID: delta.taskID, finished: delta.finished)
            if spokenRepliesEnabled,
               voiceTaskGenerations[delta.taskID] == voiceTurnGeneration {
                var sentenceBuffer = voiceSentenceBuffers[delta.taskID] ?? ResponseSentenceBuffer()
                let sentences = delta.finished
                    ? sentenceBuffer.finishCumulative(delta.text)
                    : sentenceBuffer.appendCumulative(delta.text)
                voiceSentenceBuffers[delta.taskID] = sentenceBuffer
                if !sentences.isEmpty {
                    beginSpeakingVoiceTask(delta.taskID, generation: voiceTurnGeneration)
                    for sentence in sentences { speechOutput.enqueue(sentence) }
                }
                if delta.finished {
                    if activeSpeechTaskID == delta.taskID {
                        speechOutput.finishStream()
                    } else {
                        voiceTaskGenerations.removeValue(forKey: delta.taskID)
                        voiceSentenceBuffers.removeValue(forKey: delta.taskID)
                    }
                }
            }
            if delta.finished { requestSnapshot(); refreshConversationMessages() }
        // Companion frames use their own ordered, bounded presentation lane.
        case .companionState, .permissionRequest, nil:
            break
        }
    }

    private func settleTaskPresentation(
        _ task: Sage_Ipc_V2_TaskUpdate, previousStatus: Sage_Ipc_V2_TaskStatus?
    ) {
        if isFinished(task.status) {
            editorGuidance.removeValue(forKey: task.taskID)
            stoppingTaskIDs.remove(task.taskID)
            if previousStatus != task.status {
                refreshModelConfiguration()
                if deviceDirectoryAvailable && !deviceDirectoryBusy { loadDeviceDirectory() }
            }
            if task.taskID == activeStreamedVoiceTaskID {
                activeStreamedVoiceTaskID = nil
                voiceStreamPrefixSubmitted = false
                streamedVoicePrefixText = nil
                voiceStreamActive = false
            }
            if previousStatus != task.status, task.taskID == selectedTaskID {
                refreshConversationMessages()
            }
        }
        if [.failed, .cancelled, .interrupted].contains(task.status) {
            stopSpokenReplyIfNeeded(for: task.taskID)
        }
    }

    private func presentResponse(_ text: String, taskID: String, finished: Bool) {
        pendingResponseText[taskID] = text
        if finished {
            flushResponsePresentation()
            return
        }
        guard responsePresentation == nil else { return }
        responsePresentation = Task { [weak self] in
            do { try await Task.sleep(for: .milliseconds(50)) } catch { return }
            self?.flushResponsePresentation()
        }
    }

    private func flushResponsePresentation() {
        responsePresentation?.cancel()
        responsePresentation = nil
        for (taskID, text) in pendingResponseText {
            streamedResponses[taskID] = text
        }
        pendingResponseText.removeAll(keepingCapacity: true)
    }

    private func configureVoiceInput() {
        voiceInput.onStateChange = { [weak self] state in
            guard let self else { return }
            voiceState = state
            switch state {
            case .idle, .wakeListening:
                voiceTranscript = ""
                voiceOverlay.hide()
            case .listening:
                if universalDictationActive {
                    let targetLabel = dictationTarget?.roleLabel ?? "focused field"
                    voiceOverlay.show(
                        phase: .listening,
                        text: voiceTranscript.isEmpty ? "Dictating into the current \(targetLabel)" : voiceTranscript
                    )
                } else {
                    voiceStreamActive = true
                    voiceOverlay.show(phase: .listening, text: voiceTranscript)
                }
            case .processing:
                voiceOverlay.show(
                    phase: .processing,
                    text: universalDictationActive ? "Checking the focused field…" : voiceTranscript
                )
            }
        }
        voiceInput.onTranscript = { [weak self] transcript in
            guard let self else { return }
            voiceTranscript = transcript
            if universalDictationActive {
                dictationStatus = transcript.isEmpty ? "Listening…" : "Speech detected. Finish dictating to insert it."
                voiceOverlay.show(
                    phase: .listening,
                    text: transcript.isEmpty ? "Listening for dictation" : transcript
                )
                return
            }
            if transcript.isEmpty {
                if voiceState == .idle || voiceState == .wakeListening {
                    cancelStreamedVoicePrefixIfNeeded()
                } else {
                    prepareIntent(transcript, voice: true)
                }
                return
            }
            voiceOverlay.show(phase: .listening, text: transcript)
            prepareIntent(transcript, voice: true)
            if VoiceReflex.parse(transcript) != nil { stopSpokenReply() }
        }
        voiceInput.onCommand = { [weak self] command, _ in
            guard let self else { return }
            voiceTranscript = command
            if universalDictationActive {
                universalDictationActive = false
                let target = dictationTarget
                dictationTarget = nil
                guard let target else {
                    dictationStatus = "The original field is no longer available. Nothing was inserted."
                    voiceOverlay.show(phase: .error, text: dictationStatus)
                    return
                }
                do {
                    let result = try target.insert(command)
                    guard result.characterCount > 0 else {
                        dictationStatus = "No speech was recognized. Nothing was inserted."
                        voiceOverlay.show(phase: .error, text: dictationStatus)
                        return
                    }
                    dictationStatus = result.cursorRestored
                        ? "Inserted \(result.characterCount) characters into the focused field."
                        : "Text was inserted, but Sage could not restore the cursor position."
                    voiceOverlay.show(phase: .success, text: dictationStatus)
                } catch {
                    dictationStatus = error.localizedDescription
                    voiceOverlay.show(phase: .error, text: dictationStatus)
                }
                return
            }
            if VoiceReflex.requestsGlobalStop(command) { stopAllTasks(); return }
            let correction: Bool
            switch VoiceReflex.parse(command) {
            case .stop?, .hold?:
                prepareIntent(command, voice: true)
                voiceStreamActive = false
                return
            case .correction(let replacement)?:
                guard !replacement.isEmpty else { return }
                composerText = replacement
                correction = true
            case nil:
                composerText = command
                correction = false
            }
            voiceOverlay.show(phase: .processing, text: command)
            let finalizeStream = voiceStreamPrefixSubmitted
            voiceStreamActive = false
            submit(source: .voice, finalizeStream: finalizeStream, voiceCorrection: correction)
        }
        voiceInput.onEmptyCommand = { [weak self] in
            guard let self, universalDictationActive else { return }
            universalDictationActive = false
            dictationTarget = nil
            dictationStatus = "No speech was recognized. Nothing was inserted."
            voiceOverlay.show(phase: .error, text: dictationStatus)
        }
        voiceInput.onError = { [weak self] message in
            guard let self else { return }
            if universalDictationActive {
                universalDictationActive = false
                dictationTarget = nil
                dictationStatus = message
                voiceOverlay.show(phase: .error, text: message)
                return
            }
            cancelStreamedVoicePrefixIfNeeded()
            voiceNotice = message
            voiceOverlay.show(phase: .error, text: message)
        }
        voiceInput.onWakeWordUnavailable = { [weak self] in
            guard let self else { return }
            wakeWordEnabled = false
            UserDefaults.standard.set(false, forKey: "wakeWordEnabled")
        }
        speechOutput.onStreamDrained = { [weak self] in
            guard let self else { return }
            guard let taskID = activeSpeechTaskID else { return }
            activeSpeechTaskID = nil
            isSpeaking = false
            voiceTaskGenerations.removeValue(forKey: taskID)
            voiceSentenceBuffers.removeValue(forKey: taskID)
            voiceInput.resumeWakeListeningAfterSpeech()
        }
    }

    private func voiceInteractionExecuting(_ transcript: String) {
        voiceOverlay.show(phase: .executing, text: transcript)
    }

    private func beginSpeakingVoiceTask(_ taskID: String, generation: Int) {
        guard generation == voiceTurnGeneration else { return }
        if activeSpeechTaskID != taskID {
            stopCurrentSpokenReply(resumeWakeListening: false)
            activeSpeechTaskID = taskID
            isSpeaking = true
            speechOutput.beginStream()
            voiceInput.pauseWakeListening()
        }
    }

    private func stopSpokenReplyIfNeeded(for taskID: String) {
        guard activeSpeechTaskID == taskID || voiceTaskGenerations[taskID] != nil else { return }
        if activeSpeechTaskID == taskID {
            stopCurrentSpokenReply(resumeWakeListening: true)
        } else {
            voiceTaskGenerations.removeValue(forKey: taskID)
            voiceSentenceBuffers.removeValue(forKey: taskID)
        }
    }

    private func stopCurrentSpokenReply(resumeWakeListening: Bool) {
        let taskID = activeSpeechTaskID
        speechOutput.stopImmediately()
        activeSpeechTaskID = nil
        isSpeaking = false
        if let taskID {
            voiceTaskGenerations.removeValue(forKey: taskID)
            voiceSentenceBuffers.removeValue(forKey: taskID)
        }
        if resumeWakeListening { voiceInput.resumeWakeListeningAfterSpeech() }
    }

    private func clearSpokenReplyState() {
        activeSpeechTaskID = nil
        isSpeaking = false
        voiceRequestGenerations.removeAll()
        voiceTaskGenerations.removeAll()
        voiceSentenceBuffers.removeAll()
    }

    private func invalidateVoiceRepliesForNewInput() {
        stopCurrentSpokenReply(resumeWakeListening: false)
        voiceTurnGeneration += 1
        voiceRequestGenerations.removeAll()
        voiceTaskGenerations.removeAll()
        voiceSentenceBuffers.removeAll()
    }

    private func persistTaskMetadata() {
        guard let data = try? JSONEncoder().encode(taskMetadata) else { return }
        UserDefaults.standard.set(data, forKey: Self.taskMetadataKey)
    }

    private func isFinished(_ status: Sage_Ipc_V2_TaskStatus) -> Bool {
        [.succeeded, .answered, .partial, .failed, .cancelled, .interrupted].contains(status)
    }

    private var selectedTaskIsActive: Bool {
        guard let selectedTaskID,
              let task = tasks.first(where: { $0.taskID == selectedTaskID }) else {
            return false
        }
        return !isFinished(task.status)
    }
}
