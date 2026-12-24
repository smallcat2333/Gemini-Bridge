use thiserror::Error;

#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("Gemini desktop window not found: {0}")]
    WindowNotFound(String),

    #[error("Operation timed out: {0}")]
    Timeout(String),

    #[error("User confirmation required ({reason}): {detail}")]
    Blocked { reason: String, detail: String },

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
            BridgeError::Blocked { .. } => 3,
            _ => 1,
        }
    }

    pub fn error_code(&self) -> &'static str {
        match self {
            BridgeError::WindowNotFound(_) => "WINDOW_NOT_FOUND",
            BridgeError::Timeout(_) => "TIMEOUT",
            BridgeError::Blocked { .. } => "BLOCKED",
            BridgeError::CaptureFailed(_) => "CAPTURE_FAILED",
            BridgeError::DriverUnavailable(_) => "DRIVER_UNAVAILABLE",
            BridgeError::NotImplemented(_) => "NOT_IMPLEMENTED",
            BridgeError::Other(_) => "INTERNAL_ERROR",
        }
    }
}
