//! What a daemon says about itself. One that was started in the background has no terminal, so it
//! also goes to a private file, which no program that the daemon starts gets to see.
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use sei_worker::stream::Redactor;

/// The file in the Space's directory. The one before it has `.1` at its end.
pub const NAME: &str = "daemon.log";
/// A file that is larger makes room for a new one.
const LARGEST: u64 = 4 << 20;

struct Kept {
    path: PathBuf,
    file: File,
}

static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
/// What no line may show. shortcut: none is forgotten before the daemon ends; forget old tokens
/// once a daemon gets so many that it matters.
static SECRETS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Unlike `eprintln!`, this does not end the task when a disk is full or nobody listens.
macro_rules! log {
    ($($said:tt)*) => { $crate::log::say(format_args!($($said)*)) };
}
pub(crate) use log;

/// From now on also write to the file in `home`, without any of these secrets.
pub(crate) fn keep(home: &Path, secrets: impl IntoIterator<Item = String>) -> io::Result<()> {
    let path = home.join(NAME);
    hide(secrets);
    let kept = Kept {
        file: open(&path)?,
        path,
    };
    let first = lock(&KEPT).replace(kept).is_none();
    if first {
        let usual = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |fault| {
            // What the panic says can quote data; where it happened is enough to find it.
            let at = fault.location().map(ToString::to_string);
            last_words(&format!("sei: a fault at {}", at.unwrap_or_default()));
            usual(fault);
        }));
    }
    Ok(())
}

/// No line shows these from now on. For whatever is read after the daemon started.
pub(crate) fn hide(secrets: impl IntoIterator<Item = String>) {
    let mut known = lock(&SECRETS);
    for secret in secrets {
        if !known.contains(&secret) {
            known.push(secret);
        }
    }
}

/// Also after somebody had a fault with it.
fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Write it down unless that takes long: whoever has the fault may be writing here right now.
fn last_words(said: &str) {
    let until = Instant::now() + Duration::from_millis(500);
    loop {
        match KEPT.try_lock() {
            Ok(mut kept) => return put(&mut kept, said),
            Err(TryLockError::Poisoned(kept)) => return put(&mut kept.into_inner(), said),
            Err(TryLockError::WouldBlock) if Instant::now() > until => return,
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn open(path: &Path) -> io::Result<File> {
    if std::fs::symlink_metadata(path).is_ok_and(|is| is.len() > LARGEST) {
        std::fs::rename(path, path.with_extension("log.1"))?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
        .open(path)
}

pub(crate) fn say(said: std::fmt::Arguments<'_>) {
    // One line each, whatever a message quotes.
    let said = clean(&said.to_string().replace(['\n', '\r'], " "));
    let _ = writeln!(io::stderr(), "{said}");
    put(&mut lock(&KEPT), &said);
}

/// Without what no line may show.
pub(crate) fn clean(said: &str) -> String {
    let known = lock(&SECRETS).clone();
    Redactor::new(known).all(said).text
}

fn put(kept: &mut Option<Kept>, said: &str) {
    let Some(kept) = kept else { return };
    if kept.file.metadata().is_ok_and(|is| is.len() > LARGEST)
        && let Ok(next) = open(&kept.path)
    {
        kept.file = next;
    }
    let line = format!("{:.0} {said}\n", jiff::Timestamp::now());
    let _ = kept.file.write_all(line.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn what_a_daemon_says_is_kept_private_bounded_and_without_secrets() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(NAME);
        std::fs::write(&path, vec![b'x'; LARGEST as usize + 1]).unwrap();
        keep(home.path(), ["hunter2-hunter2".to_owned()]).unwrap();
        log!("sei: no luck\nwith hunter2-hunter2");
        // Read only after the daemon started.
        hide(["swordfish-swordfish".to_owned()]);
        log!("sei: later swordfish-swordfish");
        // Also of somebody who is writing here right then, and others go on after that.
        let writing = || {
            let _held = KEPT.lock();
            panic!("while it writes");
        };
        assert!(std::thread::spawn(writing).join().is_err());
        let _ = std::thread::spawn(|| panic!("quotes a prompt")).join();
        log!("sei: goes on");
        let text = std::fs::read_to_string(&path).unwrap();
        *lock(&KEPT) = None;
        let line = text.lines().find(|l| l.contains("no luck")).unwrap();
        assert!(line.contains("sei: no luck with "), "{line}");
        assert!(line.starts_with("20"), "{line}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("sei: later "), "{text}");
        assert!(!text.contains("swordfish"), "{text}");
        assert!(text.contains("sei: goes on"), "{text}");
        assert!(text.contains("sei: a fault at "), "{text}");
        assert!(!text.contains("quotes a prompt"), "{text}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(path.with_extension("log.1").exists());
    }
}
