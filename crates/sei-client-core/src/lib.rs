//! What every client of Sei says and understands, without opening a file or a connection. So a
//! browser runs the same code as the command line.
pub mod follow;
pub mod hail;
pub mod keys;
pub mod known;
pub mod link;
pub mod live;
pub mod notice;
pub mod offer;
/// A web page is not woken by Apple or Google.
#[cfg(not(target_arch = "wasm32"))]
pub mod push;
pub mod rpc;
#[cfg(target_arch = "wasm32")]
mod way;
#[cfg(target_arch = "wasm32")]
mod web;

use sei_types::error::{ErrorCode, SeiError};
use std::time::Duration;

/// Why a client got no answer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The Space said no, or what answered is not the Space.
    #[error("{0}")]
    Refused(SeiError),
    /// It can be there later.
    #[error("{0}")]
    Unreachable(String),
    /// What came makes no sense, so the connection is over.
    #[error("{0}")]
    Broken(String),
}

impl Error {
    pub(crate) fn refused(code: ErrorCode, message: &str) -> Self {
        Self::Refused(refusal(code, message))
    }

    /// Whether a new connection could go better, with nobody doing anything first.
    pub fn passes(&self) -> bool {
        match self {
            Self::Refused(e) => matches!(
                e.code,
                ErrorCode::DaemonShuttingDown | ErrorCode::SlowConsumer
            ),
            Self::Unreachable(_) | Self::Broken(_) => true,
        }
    }
}

fn refusal(code: ErrorCode, message: &str) -> SeiError {
    SeiError {
        code,
        message: message.into(),
        retryable: false,
        details: None,
    }
}

impl From<sei_crypto::Error> for Error {
    fn from(e: sei_crypto::Error) -> Self {
        Self::Broken(e.to_string())
    }
}

/// How long to wait before try number `lost` after a connection was lost, counted from 0.
pub fn backoff(lost: u32) -> Duration {
    Duration::from_millis(250 << lost.min(7)).min(Duration::from_secs(30))
}
