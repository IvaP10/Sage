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
        case .succeeded: "Action completed"
        case .answered: "Answered"
        case .partial, .failed, .cancelled, .interrupted: "Action not completed"
        default: "Waiting for state"
        }
    }

    static func label(_ task: Sage_Ipc_V2_TaskUpdate) -> String {
        if task.status == .succeeded {
            return responseContent(for: task, answer: "") ?? "Action not completed"
        }
        return label(task.status)
    }

    static func response(for task: Sage_Ipc_V2_TaskUpdate, messages: [ConversationMessage], streamed: String?) -> String? {
        if messages.contains(where: { $0.taskId == task.taskID && $0.role == "assistant" }) { return nil }
        return responseContent(for: task, answer: task.finalOutcome.isEmpty ? (streamed ?? "") : task.finalOutcome)
    }

    static func content(for message: ConversationMessage, tasks: [Sage_Ipc_V2_TaskUpdate]) -> String? {
        guard message.role == "assistant" else { return message.content }
        guard let task = tasks.first(where: { $0.taskID == message.taskId }) else {
            return SageErrorPresentation.conversationCopy(for: message.content)
        }
        return responseContent(for: task, answer: message.content)
    }

    private static func responseContent(for task: Sage_Ipc_V2_TaskUpdate, answer: String) -> String? {
        guard isFinished(task.status) else { return nil }
        if task.status == .answered { return answer.isEmpty ? nil : answer }
        let completed = task.status == .succeeded && task.totalActions > 0
            && verifiedCount(task) == task.totalActions
            && (!task.hasExecutionFacts || (task.executionFacts.failed == 0
                && task.executionFacts.pending == 0 && task.executionFacts.uncertain == 0
                && task.executionFacts.undone == 0))
        guard completed else {
            // This claim is available only when Core reports no admitted or
            // uncertain effects. Partial runs retain their cautious outcome.
            if task.status == .failed && task.totalActions == 0 && task.completedActions == 0
                && (!task.hasExecutionFacts || (task.executionFacts.verified == 0
                    && task.executionFacts.failed == 0 && task.executionFacts.pending == 0
                    && task.executionFacts.uncertain == 0 && task.executionFacts.undone == 0)),
                let reason = SageErrorPresentation.preparationFailureCopy(
                    for: task.finalOutcome.isEmpty ? answer : task.finalOutcome
                ) {
                return "\(reason) No action ran."
            }
            return "Action not completed"
        }
        // Observation requests need their answer (for example, search results
        // or saved settings). Mutations retain the concise execution outcome.
        // Only Core classifies the graph; model text cannot enable this path.
        if task.readOnlyTask && !answer.isEmpty { return answer }
        return "Action completed"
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
