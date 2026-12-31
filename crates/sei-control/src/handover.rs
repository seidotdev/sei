//! What a change to another version of Sei has come to. The version that leaves writes it down before it
//! lets go of the Space, and the next one removes it once somebody outside has seen it at work. As long as
//! it is there, whatever starts Sei for this Space first decides here which version that is.
use crate::daemon::error;
use crate::programs::{self, Chosen};
use crate::update::{Failed, Limit, State, TRIES as GIVE_UP, Version, now_ms};
use sei_link::identity::{read_private, write_private};
use sei_store::sqlite::{DATABASE_VERSION, StorePool};
use sei_types::error::{ErrorCode, SeiError};
use sei_types::schema::SUPPORTED_MAX_SCHEMA_VERSION;
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

const FILE: &str = "handover.json";
const FORMAT: u32 = 1;
/// So often the new version is started again before it counts as one that does not work.
const STARTS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Trying,
    /// Neither version is known to be safe. Nothing opens the database until a person or a signed
    /// version mends it.
    Restricted,
}

/// The version that left, and what it could read: said by itself, not by the one after it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Old {
    #[serde(flatten)]
    chosen: Chosen,
    build: String,
    database: i64,
    events: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    format: u32,
    space: String,
    generation: String,
    old: Old,
    new: Chosen,
    new_build: String,
    stage: Stage,
    starts: u32,
    why: String,
}

fn no(why: impl Into<String>) -> SeiError {
    error(ErrorCode::Conflict, &why.into())
}

fn read(home: &Path) -> Result<Option<Record>, SeiError> {
    let unknown = |why: String| {
        no(format!(
            "{} says how far a change of version came, and cannot be used: {why}. {MEND}",
            home.join(FILE).display()
        ))
    };
    let record: Record = match read_private(&home.join(FILE)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        read => read.map_err(|e| unknown(e.to_string()))?,
    };
    if record.format != FORMAT {
        return Err(unknown("another version wrote it".into()));
    }
    if programs::id(home)?.as_ref() != Some(&record.space) {
        return Err(unknown("it is of another Space".into()));
    }
    Ok(Some(record))
}

const MEND: &str = "Nothing opens this Space until it is mended, and all that is stored stays as it is. \
                    `sei update apply` gets a signed version for that, and `sei daemon upgrade`, run \
                    with a version that works, takes the Space over";

fn write(home: &Path, record: &Record) -> Result<(), SeiError> {
    write_private(&home.join(FILE), record, true).map_err(|e| {
        no(format!(
            "could not write down how far the change of version came: {e}"
        ))
    })
}

/// The daemon of the launch `generation` is about to let go. What cannot be written down does not begin.
pub(crate) fn begin(home: &Path, generation: &str) -> Result<(), SeiError> {
    let Some(new) = programs::successor(home, generation)? else {
        return Ok(());
    };
    let new_build = programs::build(&new)?;
    let (space, old) = (programs::id(home)?, programs::mine()?);
    let (Some(space), Some(build)) = (space, programs::own_build()) else {
        return Err(no("it is not known which version of Sei this is"));
    };
    if new_build == build {
        return Ok(());
    }
    let old = Old {
        chosen: old,
        build: build.into(),
        database: DATABASE_VERSION,
        events: SUPPORTED_MAX_SCHEMA_VERSION,
    };
    let record = Record {
        format: FORMAT,
        space,
        generation: generation.into(),
        old,
        new,
        new_build,
        stage: Stage::Trying,
        starts: 0,
        why: String::new(),
    };
    write(home, &record)
}

/// The version and build that this one came back for, because that one ended before it had the Space.
pub(crate) fn came_back(home: &Path) -> Option<(String, String)> {
    let record = read(home).ok().flatten()?;
    (programs::own_build() == Some(&record.old.build))
        .then_some((record.new.version, record.new_build))
}

/// Somebody outside has seen this version at work, or a person chose one: it is over.
pub(crate) fn over(home: &Path) -> io::Result<()> {
    match fs::remove_file(home.join(FILE)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => sei_os::fs::sync_folder(home),
    }
}

/// Whether neither version may open the Space.
pub fn restricted(home: &Path) -> bool {
    match read(home) {
        Ok(record) => record.is_some_and(|record| record.stage == Stage::Restricted),
        Err(_) => true,
    }
}

/// Whether a change of version is not over yet.
pub fn pending(home: &Path) -> bool {
    !matches!(read(home), Ok(None))
}

/// Why nobody may open the Space, whoever started it.
pub(crate) fn enter(home: &Path) -> Result<(), SeiError> {
    match read(home)?.filter(|record| record.stage == Stage::Restricted) {
        Some(record) => Err(no(stuck(&record))),
        None => Ok(()),
    }
}

/// Try the version that is here and waits, instead of the one that did not start.
pub(crate) fn again(home: &Path) -> Result<(), SeiError> {
    // One that cannot be read says nothing of what the version before could open: then there is no way
    // back, and only a version that works ends this.
    let record = read(home).ok().flatten();
    let new = programs::take_ready(home)?;
    let Some(record) = record else {
        return over(home).map_err(|e| no(e.to_string()));
    };
    let new_build = programs::build(&new)?;
    let record = Record {
        new,
        new_build,
        stage: Stage::Trying,
        starts: 0,
        why: String::new(),
        ..record
    };
    write(home, &record)
}

fn stuck(record: &Record) -> String {
    format!(
        "version {} of Sei did not start, and version {} cannot take this Space back: {}. {MEND}",
        record.new.version, record.old.chosen.version, record.why
    )
}

/// Decide which version starts for the Space at `home`, which nothing serves. The caller is the only one
/// that starts something for it. An error: none of them does.
pub(crate) fn settle(home: &Path) -> Result<(), SeiError> {
    let Some(mut record) = read(home)? else {
        return Ok(());
    };
    if record.stage == Stage::Trying && record.starts < STARTS {
        record.starts += 1;
        return write(home, &record);
    }
    if record.stage == Stage::Trying {
        match unsafe_to_return(home, &record.old) {
            Ok(None) => {
                gave_up(home, &record)?;
                programs::restore(home, &record.old.chosen)?;
                over(home).map_err(|e| no(e.to_string()))?;
                crate::log!(
                    "sei: version {} did not work, so version {} serves this Space again",
                    record.new.version,
                    record.old.chosen.version
                );
                return Ok(());
            }
            Ok(Some(why)) => record.why = why,
            Err(e) => record.why = e.message,
        }
        record.stage = Stage::Restricted;
        write(home, &record)?;
        // Else it would be taken for what mends this.
        gave_up(home, &record)?;
        // Copies of what may have been purged since. The database itself was just read.
        if let Err(e) = StorePool::drop_copies(home) {
            crate::log!("sei: copies of the database from the change of version stay: {e}");
        }
    }
    Err(no(stuck(&record)))
}

/// Why the version before must not serve the Space again, if it must not.
fn unsafe_to_return(home: &Path, old: &Old) -> Result<Option<String>, SeiError> {
    if programs::build(&old.chosen).ok().as_ref() != Some(&old.build) {
        return Ok(Some("it is gone or was changed".into()));
    }
    let state = State::read(home)
        .map_err(|e| no(format!("it is not known whether it was withdrawn: {e}")))?;
    if state.withdrawn(&old.build)
        || state
            .limits(&old.build)
            .contains(&Limit::Write(old.database))
    {
        return Ok(Some("it was withdrawn".into()));
    }
    let least = state.least.as_deref().and_then(Version::read);
    if Version::read(&old.chosen.version) < least {
        return Ok(Some("it is older than what is safe".into()));
    }
    match StorePool::fits(home, old.database, old.events)? {
        true => Ok(None),
        false => Ok(Some("the newer one changed what is stored".into())),
    }
}

/// Nothing takes that build by itself again.
fn gave_up(home: &Path, record: &Record) -> Result<(), SeiError> {
    let wrong = |e: io::Error| no(format!("could not write down that it failed: {e}"));
    let mut state = State::read(home).map_err(wrong)?;
    let of = (record.new.version.clone(), record.new_build.clone());
    never_again(&mut state, of);
    state.write(home).map_err(wrong)
}

pub(crate) fn never_again(state: &mut State, (version, build): (String, String)) {
    let failed = Failed {
        times: GIVE_UP,
        last_ms: now_ms(),
        why: format!("version {version} of Sei did not start for this Space"),
        dead: true,
    };
    state.failed.insert(build, failed);
    (state.ready, state.approved, state.waits) = (None, None, None);
}
