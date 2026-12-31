//! Which `sei` program opens a Space. Each Space has written down its own, in `program.json`, so that
//! a newer one beside it, or one that another Space moved to, never changes this one's database.
//!
//! A program is either somebody else's file, such as Cargo's or Homebrew's, or a copy that Sei keeps
//! itself, in a folder that is named after its digest. Sei never writes to somebody else's.
use sei_link::identity::{read_private, write_private};
use sei_store::sqlite::{DATABASE_VERSION, StorePool};
use sei_types::error::{ErrorCode, SeiError};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// How a program is told to serve a Space: the arguments and the input of `sei daemon run`. It counts
/// up when a program of before can no longer start one of after, or the other way round.
const LAUNCH: u32 = 1;
const FILE: &str = "program.json";
const NAME: &str = if cfg!(windows) { "sei.exe" } else { "sei" };
const ABOUT: &str = "about.json";
const CHOSEN: &str = "chosen";
const IN_USE: &str = "in-use";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Program {
    /// The digest of a copy that Sei keeps.
    Kept(String),
    /// A file of somebody else. Whoever put it there may put a new version in its place.
    File(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chosen {
    #[serde(flatten)]
    pub program: Program,
    pub version: String,
    pub launch: u32,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Next {
    #[serde(flatten)]
    to: Chosen,
    /// The launch of the daemon that agreed to leave. It counts for no other.
    replaces: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    /// By this the copies know that a Space needs them. It says nothing about the Space.
    id: String,
    #[serde(flatten)]
    now: Chosen,
    /// The format of the database under `now`.
    database: i64,
    #[serde(default)]
    was: Option<Chosen>,
    #[serde(default)]
    next: Option<Next>,
}

#[derive(Serialize, Deserialize)]
struct About {
    version: String,
    launch: u32,
}

fn no(why: impl Into<String>) -> SeiError {
    crate::daemon::error(ErrorCode::Conflict, &why.into())
}

fn failed(e: io::Error) -> SeiError {
    no(format!(
        "could not tell which version of Sei this Space uses: {e}"
    ))
}

/// Where the copies are, of all Spaces of this user.
pub fn kept() -> io::Result<PathBuf> {
    let home = std::env::home_dir().ok_or_else(|| io::Error::other("no home directory"))?;
    Ok(match cfg!(windows) {
        true => home.join("AppData/Local/Sei/programs"),
        false => home.join(".local/share/sei/programs"),
    })
}

fn digest(of: &Path) -> io::Result<String> {
    let mut file = fs::File::open(of)?;
    let mut sum = ring::digest::Context::new(&ring::digest::SHA256);
    let mut part = vec![0; 1 << 20];
    loop {
        match io::Read::read(&mut file, &mut part)? {
            0 => return Ok(data_encoding::HEXLOWER.encode(sum.finish().as_ref())),
            n => sum.update(&part[..n]),
        }
    }
}

/// Homebrew has each version in a folder of its own, and a link to the current one.
fn homebrew(real: &Path) -> Option<PathBuf> {
    let parts: Vec<_> = real.components().collect();
    let cellar = parts.iter().position(|part| part.as_os_str() == "Cellar")?;
    let mut at: PathBuf = parts[..cellar].iter().collect();
    at.extend(["opt".as_ref(), parts.get(cellar + 1)?.as_os_str()]);
    at.extend(parts.get(cellar + 3..)?);
    (sei_os::fs::full(&at).ok()? == real).then_some(at)
}

/// Who put this file there, as far as it shows.
fn by(program: &Program) -> Option<&'static str> {
    let Program::File(at) = program else {
        return Some("sei");
    };
    let cargo = at.parent()?.parent()?.join(".crates2.json");
    match at.components().any(|part| part.as_os_str() == "opt")
        && homebrew(&at.canonicalize().ok()?).is_some()
    {
        true => Some("homebrew"),
        false => cargo.is_file().then_some("cargo"),
    }
}

/// This program.
fn own() -> io::Result<Chosen> {
    let real = sei_os::fs::full(&std::env::current_exe()?)?;
    let mut program = Program::File(homebrew(&real).unwrap_or_else(|| real.clone()));
    // One whose bytes are not those of its name is just some file.
    if let Some(name) = kept_as(&real)
        && digest(&real)? == name
    {
        program = Program::Kept(name);
    }
    Ok(Chosen {
        program,
        version: env!("CARGO_PKG_VERSION").into(),
        launch: LAUNCH,
    })
}

/// The digest in the name of the folder, if `real` is one of the copies.
fn kept_as(real: &Path) -> Option<String> {
    let folder = real.parent()?;
    let all = sei_os::fs::full(&kept().ok()?).ok()?;
    let name = folder.file_name()?.to_str()?;
    (folder.parent()? == all && real.file_name()? == NAME && is_digest(name)).then(|| name.into())
}

fn is_digest(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

fn file(of: &Program) -> io::Result<PathBuf> {
    Ok(match of {
        Program::Kept(digest) => kept()?.join(digest).join(NAME),
        Program::File(at) => at.clone(),
    })
}

fn read(home: &Path) -> Result<Option<Record>, SeiError> {
    match read_private(&home.join(FILE)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(no(format!(
            "{} cannot be read, so it is not known which version of Sei this Space uses: {e}. To use \
             this one, version {}, run `sei daemon upgrade`",
            home.join(FILE).display(),
            env!("CARGO_PKG_VERSION")
        ))),
        read => read.map(Some).map_err(failed),
    }
}

/// The program of this Space, if it is another one than `own`.
fn other(home: &Path, own: &Chosen, replaces: Option<&str>) -> Result<Option<Chosen>, SeiError> {
    let database = StorePool::chosen(home)?;
    let Some(record) = read(home)? else {
        let upgrade = "run `sei daemon upgrade` to have this one, version";
        let version = &own.version;
        return match database {
            Some((_, true)) => Err(no(format!(
                "{} is gone, so it is not known which version of Sei this Space uses; {upgrade} \
                 {version}, open it",
                home.join(FILE).display()
            ))),
            Some((format, false)) if format < DATABASE_VERSION => Err(no(format!(
                "an earlier version of Sei used this Space last; {upgrade} {version}, take it over. \
                 That changes its database, and the earlier one cannot open it any more"
            ))),
            _ => Ok(None),
        };
    };
    let format = database.map_or(0, |(format, _)| format);
    let to_next = |next: &Next| next.to.program == own.program && replaces == Some(&next.replaces);
    let now = match record.next {
        Some(next) if to_next(&next) => return Ok(None),
        // It had begun, and ended before it could say so. The one before cannot open it any more.
        Some(next) if format > record.database => next.to,
        _ => record.now,
    };
    Ok((now.program != own.program).then_some(now))
}

/// Whether a daemon has the Space. What it writes as it begins can look like something unknown.
pub(crate) fn held(home: &Path) -> bool {
    let lock = fs::File::open(home.join("sei.lock"));
    lock.is_ok_and(|lock| matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)))
}

/// What to start for the Space at `home`. `None` is this program.
pub fn start(home: &Path) -> Result<Option<PathBuf>, SeiError> {
    let own = own().map_err(failed)?;
    let other = match other(home, &own, None) {
        // Started now, this one finds out that another daemon has the Space, and says that.
        Err(_) if held(home) => None,
        other => other?,
    };
    let Some(other) = other else {
        return Ok(None);
    };
    let at = file(&other.program).map_err(failed)?;
    let instead = format!(
        "To have this one, version {}, open it instead, run `sei daemon upgrade`",
        own.version
    );
    let sound = match &other.program {
        Program::Kept(name) => digest(&at).is_ok_and(|found| found == *name),
        Program::File(_) => at.is_file(),
    };
    if !sound {
        return Err(no(format!(
            "this Space uses version {} of Sei, at {}, which is gone or was changed. {instead}",
            other.version,
            at.display()
        )));
    }
    if other.launch != LAUNCH {
        return Err(no(format!(
            "this Space uses version {} of Sei, which this one cannot start. Use {}. {instead}",
            other.version,
            at.display()
        )));
    }
    Ok(Some(at))
}

/// Whether this program may open the Space at `home`: before it does, and whoever started it.
pub(crate) fn enter(home: &Path, replaces: Option<&str>) -> Result<(), SeiError> {
    let own = own().map_err(failed)?;
    match other(home, &own, replaces)? {
        None => Ok(()),
        Some(other) => Err(no(format!(
            "this Space uses version {} of Sei, at {}, so this one, version {}, does not open it. To \
             change that, run `sei daemon upgrade` with this one",
            other.version,
            file(&other.program).map_err(failed)?.display(),
            own.version
        ))),
    }
}

/// This program has the Space open. From now on no other one opens it.
pub(crate) fn entered(home: &Path, store: &StorePool) -> Result<(), SeiError> {
    let own = own().map_err(failed)?;
    write(home, |old| {
        let (id, was) = match old {
            Some(old) if old.now.program == own.program => (old.id, old.was),
            Some(old) => (old.id, Some(old.now)),
            None => (new_id(), None),
        };
        let (now, next) = (own, None);
        let database = DATABASE_VERSION;
        Record {
            id,
            now,
            database,
            was,
            next,
        }
    })?;
    store.program_chosen()?;
    if let Err(e) = kept().and_then(|all| tidy(&all)) {
        crate::log!("sei: versions that nothing uses any more stay: {e}");
    }
    Ok(())
}

/// Have this program open the Space at `home` from now on. Nothing serves it.
pub fn choose(home: &Path) -> Result<(), SeiError> {
    let own = own().map_err(failed)?;
    let format = StorePool::chosen(home)?.map_or(0, |(format, _)| format);
    write(home, |old| match old {
        Some(old) if old.now.program == own.program => Record {
            now: own,
            next: None,
            ..old
        },
        Some(old) => Record {
            was: Some(old.now),
            now: own,
            database: format,
            id: old.id,
            next: None,
        },
        None => Record {
            id: new_id(),
            now: own,
            database: format,
            was: None,
            next: None,
        },
    })
}

/// Have this program take the Space over from the daemon of the launch `replaces`, once.
pub fn hand_over(home: &Path, replaces: &str) -> Result<(), SeiError> {
    let own = own().map_err(failed)?;
    let format = StorePool::chosen(home)?.map_or(0, |(format, _)| format);
    let next = Some(Next {
        to: own.clone(),
        replaces: replaces.into(),
    });
    write(home, |old| match old {
        Some(old) => Record { next, ..old },
        // The one that runs now is from before this was written down.
        None => Record {
            id: new_id(),
            now: own,
            database: format,
            was: None,
            next,
        },
    })
}

fn new_id() -> String {
    ulid::Ulid::generate().to_string()
}

/// A copy has all of its marks before the Space says that it uses it, and loses them after.
fn write(home: &Path, to: impl FnOnce(Option<Record>) -> Record) -> Result<(), SeiError> {
    // One that cannot be read is replaced: a person said so, or the database is open already.
    let old = read(home).unwrap_or_default();
    let kept_by = |record: &Record| {
        let all = [
            Some(&record.now),
            record.was.as_ref(),
            record.next.as_ref().map(|next| &next.to),
        ];
        let kept = all
            .into_iter()
            .flatten()
            .filter_map(|one| match &one.program {
                Program::Kept(digest) => Some(digest.clone()),
                Program::File(_) => None,
            });
        kept.collect::<Vec<_>>()
    };
    let before = old.as_ref().map(kept_by).unwrap_or_default();
    let same = old.as_ref().map(serde_json::to_value);
    let new = to(old);
    let after = kept_by(&new);
    let mark =
        |digest: &String| Ok::<_, io::Error>(kept()?.join(digest).join(CHOSEN).join(&new.id));
    for digest in &after {
        let _all = kept().and_then(|all| lock(&all)).map_err(failed)?;
        fs::write(mark(digest).map_err(failed)?, []).map_err(failed)?;
    }
    if same.transpose().ok().flatten() != serde_json::to_value(&new).ok() {
        write_private(&home.join(FILE), &new, true).map_err(failed)?;
    }
    for digest in before.iter().filter(|one| !after.contains(one)) {
        let _ = mark(digest).and_then(fs::remove_file);
    }
    Ok(())
}

/// Held while copies come and go.
fn lock(all: &Path) -> io::Result<fs::File> {
    sei_os::fs::home(all)?;
    if !sei_os::fs::is_private_folder(all)? {
        let why = format!("{} is a link or not yours alone", all.display());
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    let file = sei_os::fs::private(&mut options).open(all.join("lock"))?;
    file.lock()?;
    Ok(file)
}

/// Keep a copy of the program `from` in `all`, for the Space of the mark `id`.
pub fn add(all: &Path, from: &Path, version: &str, launch: u32, id: &str) -> io::Result<Chosen> {
    let _all = lock(all)?;
    let new = all.join(format!(".new-{}", ulid::Ulid::generate()));
    sei_os::fs::folder(&new)?;
    let made = (|| {
        let at = new.join(NAME);
        // Windows only lets one that writes a file have it put on the disk.
        let mut file = sei_os::fs::create(&at)?;
        io::copy(&mut fs::File::open(from)?, &mut file)?;
        #[cfg(unix)]
        fs::set_permissions(&at, std::os::unix::fs::PermissionsExt::from_mode(0o500))?;
        file.sync_all()?;
        drop(file);
        let digest = digest(&at)?;
        let to = all.join(&digest);
        match to.exists() {
            true if self::digest(&to.join(NAME))? != digest => {
                return Err(io::Error::other(format!("{} was changed", to.display())));
            }
            true => {}
            false => {
                let about = About {
                    version: version.into(),
                    launch,
                };
                write_private(&new.join(ABOUT), &about, true)?;
                sei_os::fs::folder(&new.join(CHOSEN))?;
                sei_os::fs::create(&new.join(IN_USE))?;
                moved(&new, &to)?;
                sei_os::fs::sync_folder(all)?;
            }
        }
        fs::write(to.join(CHOSEN).join(id), [])?;
        Ok(Chosen {
            program: Program::Kept(digest),
            version: version.into(),
            launch,
        })
    })();
    let _ = fs::remove_dir_all(&new);
    made
}

/// Windows does not move a folder while something reads a file in it, and virus scanners read every
/// new program.
fn moved(from: &Path, to: &Path) -> io::Result<()> {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        match fs::rename(from, to) {
            Err(e)
                if cfg!(windows)
                    && matches!(e.raw_os_error(), Some(5 | 32))
                    && std::time::Instant::now() < until =>
            {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            done => return done,
        }
    }
}

/// Remove the copies in `all` that no Space has chosen and no process runs from. One where that does not show
/// stays.
pub fn tidy(all: &Path) -> io::Result<()> {
    if !all.exists() {
        return Ok(());
    }
    let _all = lock(all)?;
    for one in fs::read_dir(all)? {
        let (at, name) = one.map(|one| (one.path(), one.file_name()))?;
        let name = name.to_string_lossy();
        if name.starts_with(".new-") || name.starts_with(".gone-") {
            let _ = fs::remove_dir_all(&at);
        } else if is_digest(&name) && unused(&at) {
            let gone = all.join(format!(".gone-{name}"));
            if fs::rename(&at, &gone).is_ok() {
                let _ = fs::remove_dir_all(&gone);
            }
        }
    }
    Ok(())
}

fn unused(at: &Path) -> bool {
    let free = fs::read_dir(at.join(CHOSEN)).is_ok_and(|mut chosen| chosen.next().is_none());
    free && fs::File::open(at.join(IN_USE)).is_ok_and(|file| file.try_lock().is_ok())
}

/// Keep the copy that this process runs from for as long as it runs: it starts more of itself.
pub fn hold() {
    let at = std::env::current_exe().and_then(|at| sei_os::fs::full(&at));
    let Some(at) = at.ok().filter(|at| kept_as(at).is_some()) else {
        return;
    };
    // Inside a sandbox it is not to be seen. Whoever made that holds it.
    if let Ok(file) = fs::File::open(at.with_file_name(IN_USE))
        && file.lock_shared().is_ok()
    {
        std::mem::forget(file);
    }
}

/// What a person may want to know of it.
pub(crate) fn about() -> serde_json::Value {
    match own() {
        Ok(own) => {
            serde_json::json!({ "version": own.version, "path": file(&own.program).ok(), "installed_by": by(&own.program) })
        }
        Err(_) => serde_json::json!({ "version": env!("CARGO_PKG_VERSION") }),
    }
}
