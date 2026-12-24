pub mod cdp;
pub mod uia;

use crate::error::BridgeError;
use std::future::Future;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverKind {
    Cdp,
    Uia,
}

impl DriverKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            DriverKind::Cdp => "cdp",
            DriverKind::Uia => "uia",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTarget {
    Current,
    NewChat {
        task_mode: bool,
        folder: Option<String>,
    },
    Title(String),
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnState {
    Idle,
    Sending,
    Generating,
    Completed,
    Blocked { reason: String, detail: String },
    TimedOut,
    Error(String),
}

/// Unified driver abstraction for controlling the local Gemini desktop app.
/// Concrete implementations are completed in Stage 2 after Stage 1 probe confirmation.
pub trait Driver: Send + Sync {
    fn kind(&self) -> DriverKind;

    fn switch_or_new_session<'a>(
        &'a self,
        target: SessionTarget,
    ) -> BoxFuture<'a, Result<String, BridgeError>>;

    fn send_prompt<'a>(&'a self, prompt: &'a str) -> BoxFuture<'a, Result<(), BridgeError>>;

    fn poll_state<'a>(&'a self) -> BoxFuture<'a, Result<TurnState, BridgeError>>;

    fn capture_last_reply<'a>(&'a self) -> BoxFuture<'a, Result<String, BridgeError>>;
}
