import Foundation

@main
struct ConversationPresentationSmoke {
    static func main() throws {
        let identity = String(repeating: "a", count: 64)
        let feature = try SageBuildIdentity.feature(expectedID: identity)
        try SageBuildIdentity.requireMatch(expectedFeature: feature, negotiated: [feature!])
        for features in [[], ["runtime_build_v1." + String(repeating: "b", count: 64)]] {
            do {
                try SageBuildIdentity.requireMatch(expectedFeature: feature, negotiated: features)
                preconditionFailure("A packaged UI must reject a missing or different Core build")
            } catch SageClientError.coreBuildMismatch {}
        }
        do {
            _ = try SageBuildIdentity.feature(expectedID: "invalid")
            preconditionFailure("An invalid package identity must fail")
        } catch SageClientError.protocolError {}
        for raw in [
            "model provider failed: No model is connected for this request.",
            "model argument proposal rejected: fixture: /value: Use the declared JSON type.",
            "model provider failed: The selected model endpoint returned HTTP 404.",
            "execution failed: Enable Accessibility for Sage in System Settings to use this action",
            "verification failed: The URL was dispatched once but could not be verified.",
            "The app started, but macOS did not bring it to the foreground",
        ] {
            precondition(SageErrorPresentation.conversationCopy(for: raw) == "Action not completed")
        }
        precondition(ConversationTitle.suggested(from: "open chrome and search youtube") == "Open chrome")
        let readback = "The action's effects could not be verified. execution failed: Browser windows could not be read (Accessibility error -25204)."
        precondition(SageErrorPresentation.conversationCopy(for: readback) == "Action not completed")
        precondition(SageErrorPresentation.conversationCopy(for: "The capital of France is Paris.") == "The capital of France is Paris.")
        precondition(SageErrorPresentation.preparationFailureCopy(for: "model provider failed: The selected model returned prose instead of an argument proposal.") == "The model couldn't prepare the action.")
        precondition(SageErrorPresentation.preparationFailureCopy(for: "model argument proposal rejected: fixture: /tool_calls: Use structured arguments.") == "The model couldn't prepare the action.")
        precondition(SageErrorPresentation.preparationFailureCopy(for: "model provider failed: endpoint unavailable") == "The model request failed.")
        precondition(SageErrorPresentation.preparationFailureCopy(for: "verification failed: effect unknown") == nil)
        print("Conversation presentation: action errors use a plain result and ordinary answers retain their content.")
    }
}
