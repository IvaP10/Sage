import Foundation

enum SetupComponent: String, CaseIterable, Identifiable {
    case model, voice, appControls, browser, files
    var id: String { rawValue }
    var submitsTask: Bool { self == .model || self == .files }
}

enum SetupCheckPhase: Equatable {
    case notChecked, checking, passed, failed
}

struct SetupCheckRecord: Equatable {
    var phase: SetupCheckPhase = .notChecked
    var detail = ""
    var context = ""
    var checkedAt: Date?
    var expiresAt: Date?

    func isFresh(context: String, now: Date) -> Bool {
        phase == .passed && self.context == context && expiresAt.map { $0 > now } == true
    }
}

struct ActiveSetupCheck: Equatable {
    let id: String
    let component: SetupComponent
    let context: String
    let startedAt: Date
    let deadline: Date
    var taskID: String?
}

enum SetupTaskState: Equatable { case active, answered, succeeded, failed }
struct SetupTaskEvidence {
    let taskID: String
    let state: SetupTaskState
    let totalActions: UInt32
    let verifiedActions: UInt32
    let finalOutcome: String
}

enum SetupTaskReceipt: Equatable { case unrelated, tracking, cancel }

/// Permission/configuration flags are deliberately absent: only completed
/// checks can create a passed record. Proofs are volatile and context-bound.
struct SetupCheckLedger {
    private(set) var records: [SetupComponent: SetupCheckRecord] = [:]
    private(set) var active: ActiveSetupCheck?
    private var cancelledSubmissions: Set<String> = []
    private var recentIDs: [String] = []
    private var retiredTasks: [(id: String, cancel: Bool)] = []

    var canBegin: Bool { active == nil && cancelledSubmissions.count < 16 }

    mutating func begin(_ component: SetupComponent, context: String, now: Date = Date()) -> String? {
        guard canBegin, !context.isEmpty else { return nil }
        let id = UUID().uuidString.lowercased()
        recentIDs.append(id)
        if recentIDs.count > 64 { recentIDs.removeFirst() }
        let timeout: TimeInterval = component == .model ? 300 : (component == .voice || component == .files ? 30 : 10)
        active = ActiveSetupCheck(id: id, component: component, context: context, startedAt: now,
                                 deadline: now.addingTimeInterval(timeout))
        records[component] = SetupCheckRecord(phase: .checking, detail: "Checking…", context: context)
        return id
    }

    mutating func acceptTask(requestID: String, taskID: String, context: String, now: Date = Date()) -> SetupTaskReceipt {
        if let retired = retiredTasks.first(where: { $0.id == requestID }) { return retired.cancel ? .cancel : .tracking }
        if cancelledSubmissions.remove(requestID) != nil { retire(requestID, cancel: true); return .cancel }
        guard var check = active, check.id == requestID, check.component.submitsTask else { return .unrelated }
        guard let taskUUID = UUID(uuidString: taskID), taskUUID != UUID(uuid: (0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0)), check.context == context, check.deadline > now else {
            fail(requestID, message: "The connection changed. Run the check again.")
            return .cancel
        }
        if let prior = check.taskID, prior != taskID {
            fail(requestID, message: "The check returned a different task. Run it again.")
            return .cancel
        }
        check.taskID = taskID
        active = check
        return .tracking
    }

    @discardableResult
    mutating func acceptTaskEvidence(_ evidence: SetupTaskEvidence, context: String, now: Date = Date()) -> Bool {
        guard let check = active, check.component.submitsTask, check.taskID == evidence.taskID else { return false }
        guard check.context == context, check.deadline > now else {
            fail(check.id, message: "The check is no longer current. Run it again.")
            return true
        }
        if evidence.state == .active { return true }
        let valid: Bool
        switch check.component {
        case .model:
            valid = evidence.state == .answered && evidence.totalActions == 0 && evidence.verifiedActions == 0
                && evidence.finalOutcome == "Model connection checked."
        case .files:
            valid = evidence.state == .succeeded && evidence.totalActions == 1 && evidence.verifiedActions == 1
        default: valid = false
        }
        if valid {
            pass(check, detail: check.component == .model ? "The selected model answered the test request." : "The selected folder returned a verified page of up to 16 names.", now: now, expiresAt: now.addingTimeInterval(300))
        } else {
            fail(check.id, message: evidence.finalOutcome.isEmpty ? "The check did not finish successfully." : evidence.finalOutcome)
        }
        return true
    }

    @discardableResult
    mutating func acceptProbe(
        id: String, component: SetupComponent, context: String, binding: String,
        checkedAt: Date, expiresAt: Date, controlCount: Int?, now: Date = Date()
    ) -> Bool {
        guard let check = active, check.id == id, check.component == component,
              component == .browser || component == .appControls else { return false }
        guard check.context == context, check.deadline > now,
              checkedAt >= check.startedAt.addingTimeInterval(-5), checkedAt <= now.addingTimeInterval(5),
              expiresAt > now, expiresAt <= checkedAt.addingTimeInterval(60),
              binding.utf8.count == 64, binding.utf8.allSatisfy({ (48...57).contains($0) || (97...102).contains($0) }),
              component != .appControls || controlCount.map({ (1...48).contains($0) }) == true else {
            fail(id, message: "The component check was stale or incomplete. Try again.")
            return true
        }
        pass(check, detail: component == .browser ? "The paired page returned a fresh connection binding." : "Read \(controlCount ?? 0) supported controls without changing them.",
             now: checkedAt, expiresAt: expiresAt)
        return true
    }

    @discardableResult
    mutating func acceptVoice(id: String, context: String, text: String, now: Date = Date()) -> Bool {
        guard let check = active, check.id == id, check.component == .voice else { return false }
        guard check.context == context, check.deadline > now,
              !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, text.utf8.count <= 16_384 else {
            fail(id, message: "No current on-device transcript was received. Try again.")
            return true
        }
        pass(check, detail: "The microphone and on-device transcription produced speech text.", now: now, expiresAt: now.addingTimeInterval(300))
        return true
    }

    mutating func fail(_ id: String, message: String) {
        guard let check = active, check.id == id else { return }
        if check.component.submitsTask && check.taskID != nil { retire(id, cancel: true) }
        records[check.component] = SetupCheckRecord(phase: .failed, detail: Self.userMessage(message), context: check.context)
        active = nil
    }

    mutating func cancel(message: String = "Check stopped.") -> String? {
        guard let check = active else { return nil }
        if check.component.submitsTask && check.taskID == nil { cancelledSubmissions.insert(check.id) }
        fail(check.id, message: message)
        return check.taskID
    }

    mutating func expire(now: Date = Date()) -> String? {
        guard let check = active, check.deadline <= now else { return nil }
        return cancel(message: "The check timed out. Try again when the component is available.")
    }

    mutating func invalidate(_ component: SetupComponent) {
        records[component] = nil
    }

    mutating func invalidateAll() {
        records = [:]
    }

    mutating func changedSession() { recentIDs = []; retiredTasks = [] }

    mutating func acknowledgedCancellation(_ id: String) { cancelledSubmissions.remove(id); retire(id, cancel: true) }

    func recognizes(_ id: String) -> Bool { recentIDs.contains(id) || cancelledSubmissions.contains(id) }

    /// Only call before a payload could have been transmitted.
    mutating func discardUnsubmitted(_ id: String) { cancelledSubmissions.remove(id) }

    private mutating func pass(_ check: ActiveSetupCheck, detail: String, now: Date, expiresAt: Date) {
        if check.component.submitsTask { retire(check.id, cancel: false) }
        records[check.component] = SetupCheckRecord(phase: .passed, detail: detail, context: check.context, checkedAt: now, expiresAt: expiresAt)
        active = nil
    }

    private mutating func retire(_ id: String, cancel: Bool) {
        retiredTasks.removeAll { $0.id == id }
        retiredTasks.append((id, cancel))
        if retiredTasks.count > 64 { retiredTasks.removeFirst() }
    }

    private static func userMessage(_ message: String) -> String {
        var text = message.trimmingCharacters(in: .whitespacesAndNewlines)
        for prefix in ["execution failed: ", "executor unavailable: ", "invalid action: ", "protocol error: ", "permission required: ", "model error: ", "operation timed out: "] {
            if text.hasPrefix(prefix) { text.removeFirst(prefix.count) }
        }
        return text.isEmpty ? "The check did not finish. Try again." : String(text.prefix(500))
    }
}
