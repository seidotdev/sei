//! The links between clients and the daemon.
pub mod blob;
mod dns;
pub mod frame;
pub mod host;
pub mod identity;
pub mod local;
pub mod peer;
pub mod remote;
pub mod spaces;
#[cfg(unix)]
pub mod streams;
pub mod terminal;
#[cfg(unix)]
pub mod uds;

pub use sei_client_core::{follow, live, notice, offer, rpc};
