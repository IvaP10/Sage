import Foundation

@main
struct SetupCheckSmoke {
    static let now = Date(timeIntervalSince1970: 10_000)
    static let taskID = UUID().uuidString.lowercased()
    static func evidence(_ state: SetupTaskState = .answered, total: UInt32 = 0, verified: UInt32 = 0, text: String = "Model connection checked.") -> SetupTaskEvidence {
        SetupTaskEvidence(taskID: taskID, state: state, totalActions: total, verifiedActions: verified, finalOutcome: text)
    }

    static func main() {
        let suite = "sage-setup-cancel-" + UUID().uuidString
        let defaults = UserDefaults(suiteName: suite)!
        defer { defaults.removePersistentDomain(forName: suite) }
        let key = "pending"
        let identity = SetupSubmissionIdentity(id: UUID().uuidString.lowercased(), digest: String(repeating: "a", count: 64))!
        precondition(SetupSubmissionIdentity.digest(Data([0x10, 1, 0x48, 1, 0x50, 3])) == "856e3e7aa1c3edf1b607bd2d94c54314f6f0caed21ef5ea86ecb4882db245149")
        var outbox = SetupSubmissionOutbox(defaults: defaults, key: key)
        precondition(outbox.canStage && outbox.pending.isEmpty)
        precondition(outbox.stage(identity) && outbox.stage(identity))
        precondition(outbox.entries.count == 1 && outbox.pending.isEmpty)
        let collision = SetupSubmissionIdentity(id: identity.id, digest: String(repeating: "b", count: 64))!
        precondition(!outbox.stage(collision))
        // An interrupted app restart treats every unresolved submission as a
        // cancellation without retaining its model/folder payload.
        var reopened = SetupSubmissionOutbox(defaults: defaults, key: key)
        precondition(reopened.pending == [identity])
        precondition(!reopened.acknowledge(id: identity.id, digest: collision.digest))
        precondition(reopened.acknowledge(id: identity.id, digest: identity.digest))
        precondition(SetupSubmissionOutbox(defaults: defaults, key: key).pending.isEmpty)
        for _ in 0..<16 {
            precondition(reopened.stage(SetupSubmissionIdentity(id: UUID().uuidString.lowercased(), digest: identity.digest)!))
        }
        precondition(!reopened.canStage)
        precondition(!reopened.stage(SetupSubmissionIdentity(id: UUID().uuidString.lowercased(), digest: identity.digest)!))
        reopened.cancel(reopened.entries[0].id)
        precondition(reopened.pending.count == 1)
        defaults.set(Data("[{\"id\":\"bad\",\"digest\":\"bad\"}]".utf8), forKey: key)
        precondition(!SetupSubmissionOutbox(defaults: defaults, key: key).canStage)

        var ledger = SetupCheckLedger()
        precondition(ledger.records.isEmpty && ledger.canBegin)
        let id = ledger.begin(.model, context: "model:1", now: now)!
        precondition(ledger.begin(.files, context: "folder", now: now) == nil)
        precondition(!ledger.acceptTaskEvidence(evidence(), context: "model:1", now: now))
        precondition(ledger.acceptTask(requestID: "other", taskID: taskID, context: "model:1", now: now) == .unrelated)
        precondition(ledger.acceptTask(requestID: id, taskID: taskID, context: "model:1", now: now) == .tracking)
        precondition(ledger.acceptTaskEvidence(evidence(), context: "model:1", now: now))
        let model = ledger.records[.model]!
        precondition(model.isFresh(context: "model:1", now: now))
        precondition(!model.isFresh(context: "model:2", now: now))
        precondition(!model.isFresh(context: "model:1", now: now.addingTimeInterval(300)))
        precondition(ledger.acceptTask(requestID: id, taskID: taskID, context: "model:1", now: now) == .tracking)
        precondition(!ledger.acceptTaskEvidence(evidence(), context: "model:1", now: now))

        for invalid in [evidence(.succeeded), evidence(total: 1), evidence(verified: 1), evidence(text: "looks fine"), evidence(.failed)] {
            var invalidLedger = SetupCheckLedger()
            let request = invalidLedger.begin(.model, context: "model", now: now)!
            _ = invalidLedger.acceptTask(requestID: request, taskID: taskID, context: "model", now: now)
            precondition(invalidLedger.acceptTaskEvidence(invalid, context: "model", now: now))
            precondition(invalidLedger.records[.model]?.phase == .failed)
        }
        for invalidID in ["not-a-task", "00000000-0000-0000-0000-000000000000"] {
            var invalidLedger = SetupCheckLedger()
            let request = invalidLedger.begin(.model, context: "model", now: now)!
            precondition(invalidLedger.acceptTask(requestID: request, taskID: invalidID, context: "model", now: now) == .cancel)
        }
        for badEvidence in [evidence(.succeeded, total: 0, verified: 0), evidence(.succeeded, total: 1, verified: 0), evidence(.answered, total: 1, verified: 1)] {
            var folder = SetupCheckLedger()
            let request = folder.begin(.files, context: "folder", now: now)!
            _ = folder.acceptTask(requestID: request, taskID: taskID, context: "folder", now: now)
            _ = folder.acceptTaskEvidence(badEvidence, context: "folder", now: now)
            precondition(folder.records[.files]?.phase == .failed)
        }
        var folder = SetupCheckLedger()
        let folderID = folder.begin(.files, context: "folder", now: now)!
        _ = folder.acceptTask(requestID: folderID, taskID: taskID, context: "folder", now: now)
        _ = folder.acceptTaskEvidence(evidence(.succeeded, total: 1, verified: 1), context: "folder", now: now)
        precondition(folder.records[.files]?.isFresh(context: "folder", now: now) == true)

        var cancelled = SetupCheckLedger()
        let cancelledID = cancelled.begin(.model, context: "model", now: now)!
        precondition(cancelled.cancel() == nil)
        precondition(cancelled.acceptTask(requestID: cancelledID, taskID: taskID, context: "model", now: now) == .cancel)
        precondition(cancelled.acceptTask(requestID: cancelledID, taskID: taskID, context: "model", now: now) == .cancel)
        precondition(cancelled.records[.model]?.phase == .failed)
        let tracked = cancelled.begin(.files, context: "folder", now: now)!
        _ = cancelled.acceptTask(requestID: tracked, taskID: taskID, context: "folder", now: now)
        precondition(cancelled.expire(now: now.addingTimeInterval(30)) == taskID)
        precondition(cancelled.acceptTask(requestID: tracked, taskID: taskID, context: "folder", now: now) == .cancel)

        var bounded = SetupCheckLedger()
        var ids: [String] = []
        for _ in 0..<16 { ids.append(bounded.begin(.model, context: "model", now: now)!); _ = bounded.cancel() }
        precondition(!bounded.canBegin)
        bounded.discardUnsubmitted(ids[0])
        precondition(bounded.canBegin)
        bounded.changedSession()
        precondition(bounded.canBegin && bounded.recognizes(ids[1]))
        precondition(bounded.acceptTask(requestID: ids[1], taskID: taskID, context: "new-session", now: now) == .cancel)
        bounded.acknowledgedCancellation(ids[2])
        precondition(bounded.acceptTask(requestID: ids[2], taskID: taskID, context: "new-session", now: now) == .cancel)

        for component in [SetupComponent.browser, .appControls] {
            for variation in 0..<9 {
                var probe = SetupCheckLedger()
                let request = probe.begin(component, context: "session", now: now)!
                precondition(probe.acceptProbe(id: "wrong", component: component, context: "session", binding: String(repeating: "a", count: 64), checkedAt: now, expiresAt: now.addingTimeInterval(60), controlCount: 2, now: now) == false)
                let accepted = probe.acceptProbe(id: request, component: component, context: variation == 1 ? "changed" : "session",
                    binding: variation == 2 ? String(repeating: "A", count: 64) : String(repeating: "a", count: 64),
                    checkedAt: variation == 3 ? now.addingTimeInterval(-6) : (variation == 4 ? now.addingTimeInterval(6) : now),
                    expiresAt: variation == 5 ? now : (variation == 6 ? now.addingTimeInterval(61) : now.addingTimeInterval(60)),
                    controlCount: variation == 7 ? 0 : (variation == 8 ? 49 : 2), now: now)
                precondition(accepted)
                let expected = variation == 0 || (component == .browser && (variation == 7 || variation == 8))
                precondition((probe.records[component]?.phase == .passed) == expected)
            }
        }
        for variation in 0..<4 {
            var voice = SetupCheckLedger()
            let request = voice.begin(.voice, context: "locale", now: now)!
            precondition(voice.acceptVoice(id: request, context: variation == 1 ? "changed" : "locale",
                text: variation == 2 ? "  " : (variation == 3 ? String(repeating: "x", count: 16_385) : "Hello Sage"), now: now))
            precondition((voice.records[.voice]?.phase == .passed) == (variation == 0))
        }
        ledger.invalidate(.model)
        precondition(ledger.records[.model] == nil)
        folder.invalidateAll()
        precondition(folder.records.isEmpty)
        var failedProbe = SetupCheckLedger()
        let failedID = failedProbe.begin(.browser, context: "session", now: now)!
        failedProbe.fail(failedID, message: "executor unavailable: Pair a browser tab with Sage.")
        precondition(failedProbe.records[.browser]?.detail == "Pair a browser tab with Sage.")
        print("Setup check contracts passed: isolated results, freshness, context, cancellation, replay, bounded pending checks and probe validation.")
    }
}
