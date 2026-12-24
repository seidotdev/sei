//! What a daemon says about itself. One that was started in the background has no terminal, so it
//! also goes to a private file, which no program that the daemon starts gets to see.
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sei_worker::stream::Redactor;

/// The file in the Space's directory. The one before it has `.1` at its end.
pub const NAME: &str = "daemon.log";
/// A file that is larger makes room for a new one.
const LARGEST: u64 = 4 << 20;

struct Kept {
    path: PathBuf,
    file: File,
    redactor: Arc<Redactor>,
}

static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

/// Unlike `eprintln!`, this does not end the task when a disk is full or nobody listens.
macro_rules! log {
    ($($said:tt)*) => { $crate::log::say(format_args!($($said)*)) };
}
pub(crate) use log;

/// From now on also write to the file in `home`, without any of these secrets.
pub(crate) fn keep(home: &Path, secrets: impl IntoIterator<Item = String>) -> io::Result<()> {
    let path = home.join(NAME);
    let kept = Kept {
        file: open(&path)?,
        redactor: Redactor::new(secrets),
        path,
    };
    let first = KEPT.lock().unwrap().replace(kept).is_none();
    if first {
        let usual = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |fault| {
            // What the panic says can quote data; where it happened is enough to find it.
            let at = fault.location().map(ToString::to_string);
            say(format_args!("sei: a fault at {}", at.unwrap_or_default()));
            usual(fault);
        }));
    }
    Ok(())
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
    let said = said.to_string().replace(['\n', '\r'], " ");
    let _ = writeln!(io::stderr(), "{said}");
    let Ok(mut kept) = KEPT.lock() else { return };
    let Some(kept) = kept.as_mut() else { return };
    if kept.file.metadata().is_ok_and(|is| is.len() > LARGEST)
        && let Ok(next) = open(&kept.path)
    {
        kept.file = next;
    }
    let said = kept.redactor.all(&said).text;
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
        let _ = std::thread::spawn(|| panic!("quotes a prompt")).join();
        let text = std::fs::read_to_string(&path).unwrap();
        *KEPT.lock().unwrap() = None;
        let line = text.lines().find(|l| l.contains("no luck")).unwrap();
        assert!(line.contains("sei: no luck with "), "{line}");
        assert!(line.starts_with("20"), "{line}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("sei: a fault at "), "{text}");
        assert!(!text.contains("quotes a prompt"), "{text}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(path.with_extension("log.1").exists());
    }
}
