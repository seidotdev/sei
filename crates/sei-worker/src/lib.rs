//! The execution plane: managed checkouts on disk, the repository hooks and services that run
//! in them, and the vendor harnesses that do the work. It never touches the store.
pub mod carry;
pub mod checkout;
pub mod checkpoint;
pub mod delivery;
#[cfg_attr(windows, path = "files/windows.rs")]
pub mod files;
#[cfg(target_os = "linux")]
mod filter;
pub mod harness;
pub mod hooks;
pub mod lent;
pub mod link;
pub mod loss;
pub mod native;
pub mod plugin;
pub mod policy;
pub mod process;
pub mod proxy;
pub mod sandbox;
pub mod served;
pub mod session;
pub mod stream;
#[cfg_attr(windows, path = "terminal/windows.rs")]
pub mod terminal;
pub mod verify;
