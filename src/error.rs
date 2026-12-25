use thiserror::Error;

#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("Gemini desktop window not found: {0}")]
    WindowNotFound(String),

    #[error("Operation timed out: {0}")]
    Timeout(String),

    #[error("Request cancelled: {0}")]
    Cancelled(String),

    #[error("User confirmation required ({reason}): {detail}")]
    Blocked { reason: String, detail: String },

    #[error("Gemini Web login required: {0}")]
    LoginRequired(String),

    #[error("Account '{account_id}' quota exhausted for {model}: {reason}")]
    QuotaExhausted {
        account_id: String,
        model: String,
        reason: String,
        reset_hint: Option<String>,
        cooldown_secs: u64,
    },

    #[error("Failed to capture reply: {0}")]
    CaptureFailed(String),

    #[error("Driver unavailable: {0}")]
    DriverUnavailable(String),

    #[allow(dead_code)]
    #[error("Not implemented yet: {0}")]
    NotImplemented(String),

    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl BridgeError {
    pub fn exit_code(&self) -> i32 {
        match self {
            BridgeError::Timeout(_) => 2,
            BridgeError::Blocked { .. } | BridgeError::LoginRequired(_) => 3,
            BridgeError::QuotaExhausted { .. } => 4,
            BridgeError::Cancelled(_) => 130,
            _ => 1,
        }
    }

    pub fn error_code(&self) -> &'static str {
        match self {
            BridgeError::WindowNotFound(_) => "WINDOW_NOT_FOUND",
            BridgeError::Timeout(_) => "TIMEOUT",
            BridgeError::Cancelled(_) => "CLIENT_CANCELLED",
            BridgeError::Blocked { .. } => "BLOCKED",
            BridgeError::LoginRequired(_) => "LOGIN_REQUIRED",
            BridgeError::QuotaExhausted { .. } => "QUOTA_EXHAUSTED",
            BridgeError::CaptureFailed(_) => "CAPTURE_FAILED",
            BridgeError::DriverUnavailable(_) => "DRIVER_UNAVAILABLE",
            BridgeError::NotImplemented(_) => "NOT_IMPLEMENTED",
            BridgeError::Other(_) => "INTERNAL_ERROR",
        }
    }
}
