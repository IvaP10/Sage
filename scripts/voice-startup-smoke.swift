import Foundation

@main
enum VoiceStartupSmoke {
    @MainActor
    static func main() async {
        let controller = VoiceInputController()
        controller.onError = { message in
            preconditionFailure("A canceled startup reached speech authorization: \(message)")
        }
        controller.onStateChange = { state in
            precondition(state == .idle, "Canceled startup must not start audio")
        }
        // Cancel before this actor yields. The actual production entry point
        // must return before asking for permission or creating an audio engine.
        let startup = Task { @MainActor in
            await controller.startFromMicrophoneButton(dictation: true)
        }
        startup.cancel()
        await startup.value
        precondition(controller.state == .idle)
        print("Canceled dictation startup stayed idle without requesting microphone or speech access.")
    }
}
