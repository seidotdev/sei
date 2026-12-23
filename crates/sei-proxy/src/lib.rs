//! What a request for an outside service goes through, so that whoever makes it never holds the
//! credential: where that is kept, which addresses it may reach, what a push would change, and
//! an answer without the secret in it. Who may ask for what is the daemon's to decide.
pub mod credential;
pub mod egress;
pub mod git;
pub mod through;

pub use credential::{Aws, Credential, Kind, Oauth, Secret};
pub use egress::{Egress, Refused, Socket, Stream};
