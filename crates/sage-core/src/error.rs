use thiserror::Error;

pub type CoreResult<T> = Result<T, CoreError>;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("authentication failed")]
    AuthenticationFailed,
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("temporarily unavailable: {0}")]
    Busy(String),
    #[error("invalid action: {0}")]
    InvalidAction(String),
    #[error("policy denied action: {0}")]
    PolicyDenied(String),
    #[error("permission is required: {0}")]
    PermissionRequired(String),
    #[error("capability rejected: {0}")]
    CapabilityRejected(String),
    #[error("approval rejected: {0}")]
    ApprovalRejected(String),
    #[error("executor unavailable: {0}")]
    ExecutorUnavailable(String),
    #[error("execution failed: {0}")]
    ExecutionFailed(String),
    #[error("verification failed: {0}")]
    VerificationFailed(String),
    #[error("model provider failed: {0}")]
    Model(String),
    #[error("model argument proposal rejected: {0}")]
    ModelArguments(crate::model_arguments::ArgumentFeedback),
    #[error("storage failed: {0}")]
    Storage(String),
    #[error("secret store failed: {0}")]
    SecretStore(String),
    #[error("I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("task not found: {0}")]
    TaskNotFound(String),
    #[error("task was cancelled")]
    Cancelled,
    #[error("operation timed out: {0}")]
    Timeout(String),
}

impl From<rusqlite::Error> for CoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(format!(
            "Database operation failed ({:?})",
            error.sqlite_error_code()
        ))
    }
}

#[cfg(feature = "qwen35-evaluation")]
impl From<sage_qwen35_runtime::Qwen35Error> for CoreError {
    fn from(error: sage_qwen35_runtime::Qwen35Error) -> Self {
        match error {
            sage_qwen35_runtime::Qwen35Error::Model(message) => Self::Model(message),
            sage_qwen35_runtime::Qwen35Error::ResourceUnavailable(message) => Self::Busy(message),
            sage_qwen35_runtime::Qwen35Error::Cancelled => Self::Cancelled,
        }
    }
}

#[cfg(feature = "qwen35-evaluation")]
impl From<sage_model_package::PackageError> for CoreError {
    fn from(error: sage_model_package::PackageError) -> Self {
        Self::Model(error.to_string())
    }
}

#[cfg(feature = "qwen35-evaluation")]
impl From<sage_qwen_tokenizer::TokenizerError> for CoreError {
    fn from(error: sage_qwen_tokenizer::TokenizerError) -> Self {
        Self::Model(error.to_string())
    }
}
