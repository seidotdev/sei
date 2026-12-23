//! What a plugin for Sei says about itself, and how it talks to Sei. This contract has a version
//! of its own: a plugin made for one version works with each later one of the same major version.
pub mod harness;
pub mod hook;
pub mod manifest;
pub mod panel;
pub mod request;
pub mod schema;
mod serve;
pub mod wire;
pub mod workflow;

pub use manifest::{Access, Capability, Effect, File, Manifest};
pub use serve::{Host, serve};

/// The version of the contract that this describes.
pub const CONTRACT: (u32, u32) = (1, 0);

/// Why a plugin, or what it says, cannot be used. For the author and the user to read.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Invalid(pub String);

fn no<T>(why: impl Into<String>) -> Result<T, Invalid> {
    Err(Invalid(why.into()))
}
