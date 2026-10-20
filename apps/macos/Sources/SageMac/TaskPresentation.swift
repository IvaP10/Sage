import Foundation

/// Presentation is derived from broker facts. A model answer and a cancelled
/// request must never be displayed as proof that effects were completed or undone.
enum TaskPresentation {
    static func isFinished(_ status: Sage_Ipc_V2_TaskStatus) -> Bool {
        [.succeeded, .answered, .partial, .failed, .cancelled, .interrupted].contains(status)
    }

    static func label(_ status: Sage_Ipc_V2_TaskStatus) -> String {
        switch status {
        case .pending: "Queued"
        case .planning: "Preparing"
        case .running: "Running"
        case .waitingForApproval: "Waiting for your approval"
        case .waitingForUser: "Waiting for your answer"
        case .paused: "Paused"
        case .succeeded: "Completed"
        case .answered: "Answered"
        case .partial: "Partially completed"
        case .failed: "Couldn't complete"
        case .cancelled: "Stopped"
        case .interrupted: "Interrupted"
        default: "Waiting for state"
        }
    }

    static func response(for task: Sage_Ipc_V2_TaskUpdate, messages: [ConversationMessage], streamed: String?) -> String? {
        if messages.contains(where: { $0.taskId == task.taskID && $0.role == "assistant" }) { return nil }
        let text = isFinished(task.status) && !task.finalOutcome.isEmpty
            ? task.finalOutcome : (streamed?.isEmpty == false ? streamed! : task.finalOutcome)
        return text.isEmpty ? nil : SageErrorPresentation.conversationCopy(for: text)
    }

    static func failureCopy(for task: Sage_Ipc_V2_TaskUpdate) -> String {
        let candidate = [task.finalOutcome, task.summary]
            .first(where: { !$0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty })
        guard let candidate else { return "Sage couldn't complete this task." }
        return SageErrorPresentation.conversationCopy(for: candidate)
    }

    static func technicalDetails(for task: Sage_Ipc_V2_TaskUpdate) -> String? {
        let details = [task.finalOutcome, task.summary]
            .filter { SageErrorPresentation.isDiagnostic($0) }
            .reduce(into: [String]()) { result, item in
                if !result.contains(item) { result.append(item) }
            }
        return details.isEmpty ? nil : details.joined(separator: "\n\n")
    }

    static func verifiedCount(_ task: Sage_Ipc_V2_TaskUpdate) -> UInt32 {
        task.hasExecutionFacts ? task.executionFacts.verified : task.completedActions
    }

    static func progress(_ task: Sage_Ipc_V2_TaskUpdate) -> Double? {
        guard task.totalActions > 0 else { return nil }
        return min(1, Double(verifiedCount(task)) / Double(task.totalActions))
    }

    static func needsAttention(_ task: Sage_Ipc_V2_TaskUpdate) -> Bool {
        [.waitingForApproval, .waitingForUser, .paused, .interrupted, .partial, .failed].contains(task.status)
            || task.executionFacts.uncertain > 0
            || task.undoState == "uncertain"
    }
}
