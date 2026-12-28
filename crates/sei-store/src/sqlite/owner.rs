//! Whose a Space is. A number says that on Unix, and each record keeps it. On Windows no number does,
//! so there a Space keeps once who made it, and [`WINDOWS_USER`] in a record means that one.
use super::{Result, StoreError};
use rusqlite::{Connection, OptionalExtension};
use sei_types::store::WINDOWS_USER;

/// The first format that keeps it.
const SINCE: i64 = 37;

/// What a new Space keeps.
pub(super) fn of_new() -> Result<Option<String>> {
    Ok(if cfg!(windows) {
        Some(sei_os::user()?)
    } else {
        None
    })
}

/// What the Space keeps, if there is one yet.
fn kept(db: &Connection) -> Result<Option<Option<String>>> {
    let sql = "SELECT local_owner FROM space_state WHERE singleton=1";
    let mut query = db.prepare_cached(sql)?;
    Ok(query.query_row([], |r| r.get(0)).optional()?)
}

/// Refuse to serve a Space that is somebody else's, before anything in it is changed.
pub(super) fn check(db: &Connection, version: i64) -> Result<()> {
    let kept = if version >= SINCE {
        kept(db)?
    } else {
        let sql = "SELECT NULL FROM space_state WHERE singleton=1";
        db.query_row(sql, [], |r| r.get(0)).optional()?
    };
    match kept {
        Some(kept) if kept != of_new()? => Err(StoreError::NotYours),
        _ => Ok(()),
    }
}

/// The number in records for who runs this process.
pub fn local_user() -> u32 {
    #[cfg(unix)]
    return nix::unistd::geteuid().as_raw();
    #[cfg(windows)]
    return WINDOWS_USER;
}

/// Whether a local user in a record, or one who asks, is who runs this process and whose this Space
/// is. The socket has proved the first for whoever asks.
pub(super) fn is_here(db: &Connection, uid: u32) -> Result<bool> {
    let is_us = uid == local_user() && (cfg!(windows) || uid != WINDOWS_USER);
    Ok(is_us && kept(db)?.unwrap_or_default() == of_new()?)
}
