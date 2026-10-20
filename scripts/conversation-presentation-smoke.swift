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
        let missing = "No model is connected for this request. Connect your on-device LLM in Settings."
        precondition(SageErrorPresentation.conversationCopy(for: "model provider failed: " + missing) == missing)
        for (raw, expected) in [
            ("model provider failed: The selected model endpoint returned HTTP 404.", "The selected model endpoint returned HTTP 404."),
            ("execution failed: Enable Accessibility for Sage in System Settings to use this action", "Enable Accessibility for Sage in System Settings to use this action"),
            ("verification failed: The URL was dispatched once but could not be verified.", "The URL was dispatched once but could not be verified."),
        ] {
            precondition(SageErrorPresentation.conversationCopy(for: raw) == expected)
        }
        precondition(ConversationTitle.suggested(from: "open chrome and search youtube") == "Open chrome")
        print("Conversation presentation: missing models, actual HTTP errors, Accessibility denial and uncertain navigation remain distinct.")
    }
}
