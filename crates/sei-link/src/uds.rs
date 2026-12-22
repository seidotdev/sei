//! The Space's public endpoint, `$SEI_HOME/daemon.sock`.
//!
//! Only a publisher changes the public name, by one `link` or one `rename`. An exiting daemon
//! never removes it, so it cannot delete a successor's live socket.
use std::{
    fs, io,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
};

pub const SOCKET: &str = "daemon.sock";

/// Why the endpoint could not be published.
#[derive(Debug)]
pub enum PublishError {
    /// A live daemon answers on the endpoint, or its state could not be proven dead.
    Incumbent,
    Io(io::Error),
}

impl From<io::Error> for PublishError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Only a missing file or a refused connection proves that no daemon serves the endpoint.
/// Timeouts and permission errors prove nothing.
pub fn is_dead(path: &Path) -> io::Result<bool> {
    match UnixStream::connect(path) {
        Ok(_) => Ok(false),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

/// Publish a new listener as `home/daemon.sock`:
/// bind a private name, link it to the public name, and on a conflict replace the public
/// name with one `rename` only after two probes and an unchanged inode prove it dead.
pub fn publish(home: &Path) -> Result<UnixListener, PublishError> {
    let public = home.join(SOCKET);
    let (listener, cleanup) = bind(home)?;
    let private = &cleanup.0;
    let ours = fs::symlink_metadata(private)?;
    match fs::hard_link(private, &public) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let before = fs::symlink_metadata(&public)?;
            if !is_dead(&public)? {
                return Err(PublishError::Incumbent);
            }
            let after = fs::symlink_metadata(&public)?;
            if (after.dev(), after.ino()) != (before.dev(), before.ino()) || !is_dead(&public)? {
                // Someone else replaced it in between. Their endpoint wins.
                return Err(PublishError::Incumbent);
            }
            fs::rename(private, &public)?;
        }
        Err(e) => return Err(e.into()),
    }
    let published = fs::symlink_metadata(&public)?;
    if (published.dev(), published.ino()) != (ours.dev(), ours.ino()) {
        return Err(PublishError::Incumbent);
    }
    drop(cleanup);
    Ok(listener)
}

/// Put a new listener in place of the live daemon's, in one step: for its successor, which it
/// has agreed to, or for that daemon itself when the successor gave up. Connections wait in the
/// listener until its owner accepts them.
pub fn take_over(home: &Path) -> io::Result<UnixListener> {
    let (listener, private) = bind(home)?;
    fs::rename(&private.0, home.join(SOCKET))?;
    Ok(listener)
}

/// Which file the public name is now.
pub fn endpoint(home: &Path) -> io::Result<(u64, u64)> {
    let file = fs::symlink_metadata(home.join(SOCKET))?;
    Ok((file.dev(), file.ino()))
}

fn bind(home: &Path) -> io::Result<(UnixListener, Private)> {
    let private = home.join(format!(
        ".s{:010x}",
        ulid::Ulid::generate().random() & 0xff_ffff_ffff
    ));
    let listener = UnixListener::bind(&private)?;
    let private = Private(private);
    fs::set_permissions(&private.0, fs::Permissions::from_mode(0o600))?;
    Ok((listener, private))
}

/// Removes only this publisher's private name.
struct Private(PathBuf);

impl Drop for Private {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Accept only peers running as this user.
pub async fn accept(
    listener: &tokio::net::UnixListener,
) -> io::Result<Option<tokio::net::UnixStream>> {
    let (stream, _) = listener.accept().await?;
    let same_user = stream.peer_cred()?.uid() == nix::unistd::geteuid().as_raw();
    Ok(same_user.then_some(stream))
}
