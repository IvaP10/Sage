import Foundation

enum SageClientError: LocalizedError {
    case connectionFailed(String)
    case authenticationFailed(String)
    case protocolError(String)
    case coreBuildMismatch

    var errorDescription: String? {
        switch self {
        case .connectionFailed(let message), .authenticationFailed(let message), .protocolError(let message):
            message
        case .coreBuildMismatch:
            "A different Sage Core build is still running. Reopen the Sage build that started it and let any active task finish before updating."
        }
    }
}
