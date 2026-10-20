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
            "A different version of Sage Core is still running. Finish any active tasks, quit Sage, stop the older sage-core process in Activity Monitor, then reopen this copy of Sage."
        }
    }
}
