//! The execution plane: managed checkouts on disk and the repository hooks and services that
//! run in them. It never touches the store.
pub mod checkout;
pub mod hooks;
pub mod loss;
