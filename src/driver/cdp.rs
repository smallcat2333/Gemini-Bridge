use crate::driver::{BoxFuture, Driver, DriverKind, SessionTarget, TurnState};
use crate::error::BridgeError;

/// CDP driver stub — full WebSocket implementation will be built if CDP debugging is enabled.
#[allow(dead_code)]
pub struct CdpDriver {
    pub port: u16,
}

impl Driver for CdpDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Cdp
    }

    fn switch_or_new_session<'a>(
        &'a self,
        _target: SessionTarget,
    ) -> BoxFuture<'a, Result<String, BridgeError>> {
        Box::pin(async {
            Err(BridgeError::NotImplemented(
                "CDP driver is scheduled for Stage 2 after probe verification".into(),
            ))
        })
    }

    fn send_prompt<'a>(&'a self, _prompt: &'a str) -> BoxFuture<'a, Result<(), BridgeError>> {
        Box::pin(async {
            Err(BridgeError::NotImplemented(
                "CDP driver is scheduled for Stage 2 after probe verification".into(),
            ))
        })
    }

    fn poll_state<'a>(&'a self) -> BoxFuture<'a, Result<TurnState, BridgeError>> {
        Box::pin(async {
            Err(BridgeError::NotImplemented(
                "CDP driver is scheduled for Stage 2 after probe verification".into(),
            ))
        })
    }

    fn capture_last_reply<'a>(&'a self) -> BoxFuture<'a, Result<String, BridgeError>> {
        Box::pin(async {
            Err(BridgeError::NotImplemented(
                "CDP driver is scheduled for Stage 2 after probe verification".into(),
            ))
        })
    }
}
