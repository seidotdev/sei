//! The links between clients and the daemon.
pub mod blob;
mod dns;
pub mod frame;
pub mod host;
pub mod identity;
pub mod local;
mod outside;
pub mod peer;
mod route;
pub mod spaces;
pub mod streams;
pub mod terminal;
pub mod uds;

pub use sei_client_core::{follow, live, notice, offer, rpc};
