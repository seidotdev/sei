//! The folder in which the owner edits the files of Bots with any editor. What counts is in the
//! database. A file that was saved whole is taken over by itself, unless that could undo something
//! that whoever saved it had not seen, or bring back what was purged: then it waits for the owner,
//! and the folder is left as it is.
use super::{Result, StoreError, StorePool, files, memory, transfer};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    files::{FolderView, LONGEST, LeftOut, MEMORY, MOST, SHARED, SOUL, TOPICS, named},
    id::AgentId,
    memory::Note,
    store::FeedCard,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    time::Duration,
};

const DIR: &str = "files";
/// Where a folder goes that does not belong to this state of the Space.
const OLD: &str = "files.old-";
const MARK: &str = ".sei.json";
/// A file that was written to since may not be whole yet.
const SETTLED: Duration = Duration::from_secs(1);
/// Editors take a file away for a moment when they save it.
pub const GONE: Duration = Duration::from_secs(10);

/// What a look at the folder came to.
#[derive(Debug, Default)]
pub struct Looked {
    /// Something there is not settled yet, so look again soon.
    pub again: bool,
    /// What Sei cannot read as a file of a Bot.
    pub odd: Vec<LeftOut>,
    /// This folder was not of this state of the Space, and lies here now.
    pub aside: Option<PathBuf>,
}

enum OnDisk {
    Text { raw: String, clean: String },
    Busy,
    Odd,
}

/// What lies there for one Bot, or of the shared files.
struct Whose {
    bot: Option<String>,
    slug: String,
    there: bool,
    disk: BTreeMap<String, OnDisk>,
}

impl Whose {
    fn place(&self, path: &str) -> String {
        place(self.bot.as_ref().map(|_| self.slug.as_str()), path)
    }
}

/// Where the file lies in the folder.
fn place(slug: Option<&str>, path: &str) -> String {
    match slug {
        Some(slug) => format!("bots/{slug}/{path}"),
        None => path.to_owned(),
    }
}

/// Write this version there, or take the file away, if what lies there is still what it was.
struct Put {
    bot: Option<String>,
    path: String,
    place: String,
    was: Option<String>,
    text: Option<String>,
    version: i64,
    /// It never lay there before, so no editor has another version of it.
    fresh: bool,
}

#[derive(Clone, Default, PartialEq)]
struct Row {
    id: String,
    placed: i64,
    seen: Option<i64>,
    held: Option<String>,
    why: Option<String>,
    fits: bool,
    answer: Option<String>,
    careful: bool,
    gone_at: Option<i64>,
}

impl Row {
    fn holds(&mut self, sha: &str, why: &str, fits: bool) {
        if self.held.as_deref() != Some(sha) || self.why.as_deref() != Some(why) {
            self.id = String::new();
        }
        self.held = Some(sha.to_owned());
        self.why = Some(why.to_owned());
        self.fits = fits;
    }

    fn holds_nothing(&mut self) {
        (self.held, self.why, self.fits, self.answer) = (None, None, false, None);
    }
}

fn is_notes(path: &str) -> bool {
    path == MEMORY || path.starts_with(TOPICS)
}

fn topic(path: &str) -> Option<&str> {
    path.strip_prefix(TOPICS)?.strip_suffix(".md")
}

/// Whether two texts of a file are the same but for how they end.
fn same(one: &str, other: &str) -> bool {
    one.trim_end() == other.trim_end()
}

fn sha(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

/// Files that editors make beside the one that is edited.
fn passing(name: &str) -> bool {
    name.starts_with(['.', '~', '#']) || name.ends_with('~') || {
        let end = name.rsplit('.').next().unwrap_or_default().to_lowercase();
        ["tmp", "temp", "swp", "swo", "swx", "bak", "orig", "part"].contains(&end.as_str())
    }
}

/// The text of a file as it is compared and kept. `None`: it is not whole, or no text.
fn read(at: &Path, meta: &fs::Metadata) -> io::Result<Option<String>> {
    let bytes = fs::read(at)?;
    if bytes.len() as u64 != meta.len() {
        return Ok(None);
    }
    let text = String::from_utf8(bytes).map_err(|_| ErrorKind::InvalidData)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    Ok(Some(text.replace("\r\n", "\n")))
}

/// What lies below `dir`. A link is never followed.
fn walk(
    root: &Path,
    dir: &Path,
    before: &str,
    clean: &dyn Fn(&str) -> String,
    found: &mut BTreeMap<String, OnDisk>,
    odd: &mut Vec<LeftOut>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let at = entry?.path();
        let shown = || at.strip_prefix(root).unwrap_or(&at).to_string_lossy();
        let mut not = |why: &str| {
            odd.push(LeftOut {
                path: shown().into_owned(),
                why: why.into(),
            });
        };
        let name = at.file_name().unwrap_or_default().to_string_lossy();
        if passing(&name) {
            continue;
        }
        let path = format!("{before}{name}");
        let meta = match fs::symlink_metadata(&at) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            meta => meta?,
        };
        if meta.is_dir() {
            if path.split('/').count() < 8 {
                walk(root, &at, &format!("{path}/"), clean, found, odd)?;
            }
            continue;
        }
        let why = match named(&path) {
            _ if !meta.is_file() => Some("it is a link, which Sei does not follow"),
            Err(why) => Some(why),
            Ok(()) if meta.len() > 2 * LONGEST as u64 => Some("a file has at most 32,000 bytes"),
            Ok(()) if found.len() as i64 >= 2 * MOST => Some("there are too many files"),
            Ok(()) => None,
        };
        if let Some(why) = why {
            not(why);
            found.insert(path, OnDisk::Odd);
            continue;
        }
        // One from the future was not written just now either.
        let fresh = meta.modified()?.elapsed().is_ok_and(|age| age < SETTLED);
        let seen = match read(&at, &meta) {
            _ if fresh => OnDisk::Busy,
            Ok(None) => OnDisk::Busy,
            Ok(Some(raw)) if raw.trim().is_empty() => {
                not("it is empty; delete the file if you do not want it");
                OnDisk::Odd
            }
            Ok(Some(raw)) => OnDisk::Text {
                clean: clean(&raw),
                raw,
            },
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) if e.kind() == ErrorKind::InvalidData => {
                not("it is not text in UTF-8");
                OnDisk::Odd
            }
            Err(e) => {
                not(&e.to_string());
                OnDisk::Odd
            }
        };
        found.insert(path, seen);
    }
    Ok(())
}

fn rows(db: &Connection, bot: Option<&str>) -> Result<BTreeMap<String, Row>> {
    let mut query = db.prepare_cached(
        "SELECT path,id,placed,seen,held,why,fits,answer,careful,gone_at FROM bot_folder WHERE coalesce(bot_id,'')=coalesce(?,'')",
    )?;
    let rows = query.query_map([bot], |r| {
        let row = Row {
            id: r.get(1)?,
            placed: r.get(2)?,
            seen: r.get(3)?,
            held: r.get(4)?,
            why: r.get(5)?,
            fits: r.get(6)?,
            answer: r.get(7)?,
            careful: r.get(8)?,
            gone_at: r.get(9)?,
        };
        Ok((r.get(0)?, row))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn keep(tx: &Transaction<'_>, bot: Option<&str>, path: &str, row: &Row) -> Result<()> {
    if row.placed == 0 && row.held.is_none() && !row.careful {
        tx.execute(
            "DELETE FROM bot_folder WHERE coalesce(bot_id,'')=coalesce(?,'') AND path=?",
            (bot, path),
        )?;
        return Ok(());
    }
    let id = match row.id.is_empty() {
        true => format!("fol_{}", ulid::Ulid::generate()),
        false => row.id.clone(),
    };
    tx.execute(
        "INSERT INTO bot_folder(id,bot_id,path,placed,seen,held,why,fits,answer,careful,gone_at) VALUES(?,?,?,?,?,?,?,?,?,?,?)
         ON CONFLICT(coalesce(bot_id,''),path) DO UPDATE SET id=excluded.id,placed=excluded.placed,seen=excluded.seen,held=excluded.held,
           why=excluded.why,fits=excluded.fits,answer=excluded.answer,careful=excluded.careful,gone_at=excluded.gone_at",
        (
            id, bot, path, row.placed, row.seen, &row.held, &row.why, row.fits, &row.answer, row.careful, row.gone_at,
        ),
    )?;
    Ok(())
}

/// Which files there are now, as they lie in the folder.
fn wanted(db: &Connection, bot: Option<&str>) -> Result<BTreeMap<String, (i64, String)>> {
    let own = files::newest(db, bot)?.into_iter();
    let mut all: BTreeMap<_, _> = own.map(|(path, n, text)| (path, (n, text))).collect();
    if let Some(bot) = bot {
        let topics = memory::at(db, bot, None)?;
        let topics = topics.topics().into_keys();
        let notes = topics.map(|topic| format!("{TOPICS}{topic}.md"));
        for path in notes.chain([SOUL.into(), MEMORY.into()]) {
            let file = files::at(db, Some(bot), &path, None)?;
            if let Some(text) = file.text.filter(|text| !text.is_empty()) {
                all.insert(path, (file.version, text));
            }
        }
    }
    Ok(all)
}

/// What the file said in that version, if that is still known.
fn then(db: &Connection, bot: Option<&str>, path: &str, version: i64) -> Result<Option<String>> {
    match files::at(db, bot, path, Some(version)) {
        Ok(file) => Ok(file.text),
        Err(StoreError::CannotRun(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The lines of a file, or its notes.
fn units(db: &Connection, path: &str, text: &str) -> Result<BTreeSet<String>> {
    if is_notes(path)
        && let Ok(notes) = memory::listed(db, text)?
    {
        return Ok(notes.into_iter().map(|(_, text)| text).collect());
    }
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    Ok(lines.map(str::to_owned).collect())
}

/// Whether whoever saved this had read the version that lies there, and not an earlier one that an
/// editor still had: then nothing is missing that Sei put there since, and nothing is back.
fn had_read(
    db: &Connection,
    bot: Option<&str>,
    path: &str,
    row: &Row,
    placed: &str,
    saved: &str,
) -> Result<bool> {
    let Some(seen) = row.seen else {
        return Ok(false);
    };
    if seen == row.placed {
        return Ok(true);
    }
    let sql = match path {
        MEMORY => {
            "SELECT text FROM bot_notes WHERE bot_id=?1 AND ?2 IS NOT NULL AND kind='note' AND topic IS NULL AND from_version<?4 AND coalesce(until_version,?4)>?3"
        }
        _ if is_notes(path) => {
            "SELECT text FROM bot_notes WHERE bot_id=?1 AND kind='note' AND 'memory/'||topic||'.md'=?2 AND from_version<?4 AND coalesce(until_version,?4)>?3"
        }
        SOUL => {
            "SELECT text FROM bot_notes WHERE bot_id=?1 AND ?2 IS NOT NULL AND kind='specialty' AND from_version<?4 AND coalesce(until_version,?4)>?3"
        }
        _ => {
            "SELECT coalesce(text,'') FROM bot_files WHERE coalesce(bot_id,'')=coalesce(?1,'') AND path=?2 AND version>=?3 AND version<?4"
        }
    };
    let here = units(db, path, placed)?;
    let mut before = BTreeSet::new();
    let mut query = db.prepare_cached(sql)?;
    let texts = query.query_map((bot, path, seen, row.placed), |r| r.get::<_, String>(0))?;
    for text in texts {
        let text = text?;
        match is_notes(path) {
            true => _ = before.insert(memory::plain(&text)),
            false => before.extend(units(db, path, &text)?),
        }
    }
    let first = units(db, path, &then(db, bot, path, seen)?.unwrap_or_default())?;
    let saved = units(db, path, saved)?;
    let new = here.difference(&first).all(|line| saved.contains(line));
    let back = before.difference(&here).any(|line| saved.contains(line));
    Ok(new && !back)
}

/// Have the file say this from now on, or be gone. Returns why not.
fn store(
    tx: &Transaction<'_>,
    bot: Option<&str>,
    path: &str,
    text: Option<&str>,
    notes: Option<(&[Note], bool)>,
) -> Result<Option<String>> {
    let source = json!({ "from": "folder" });
    tx.execute_batch("SAVEPOINT saved")?;
    let done = match (is_notes(path), bot, text) {
        (true, Some(bot), Some(text)) => {
            let (base, forced) = notes.unwrap_or_default();
            memory::edited(tx, bot, topic(path), base, text, forced, &source)
        }
        (true, Some(bot), None) => memory::forget_topic(tx, bot, topic(path)).map(|()| None),
        _ => files::write(tx, bot, path, text, &source).map(|()| None),
    };
    let why = match done {
        Ok(why) => why.map(str::to_owned),
        Err(StoreError::CannotRun(why)) => Some(format!("refused: {why}")),
        Err(StoreError::Refused(why)) => Some(format!("refused: {why}")),
        Err(e) => return Err(e),
    };
    if why.is_some() {
        tx.execute_batch("ROLLBACK TO saved")?;
    }
    tx.execute_batch("RELEASE saved")?;
    Ok(why)
}

struct Decision {
    puts: Vec<Put>,
    again: bool,
}

/// Compare what lies there with what counts, and take over what was saved.
fn decide(tx: &Transaction<'_>, all: &[Whose], gone_after: i64) -> Result<Decision> {
    let clock: i64 = tx.query_row("SELECT unixepoch('now')", [], |r| r.get(0))?;
    let mut done = Decision {
        puts: Vec::new(),
        again: false,
    };
    for whose in all {
        let bot = whose.bot.as_deref();
        let before = rows(tx, bot)?;
        let mut now = before.clone();
        let wanted = wanted(tx, bot)?;
        let mut careful = before.values().any(|row| row.careful);
        let mut gone = Vec::new();
        let paths: BTreeSet<&String> = (whose.disk.keys())
            .chain(wanted.keys())
            .chain(before.keys())
            .collect();
        for path in paths {
            let known = before.contains_key(path);
            let row = now.entry(path.clone()).or_default();
            let counts = wanted.get(path);
            let mut put = |text: Option<&(i64, String)>, was: Option<&str>| {
                done.puts.push(Put {
                    bot: whose.bot.clone(),
                    path: path.clone(),
                    place: whose.place(path),
                    was: was.map(str::to_owned),
                    text: text.map(|(_, text)| text.clone()),
                    version: text.map_or(0, |(version, _)| *version),
                    fresh: !known,
                });
            };
            let placed = match row.placed {
                0 => None,
                version => then(tx, bot, path, version)?,
            };
            let (raw, clean) = match whose.disk.get(path) {
                Some(OnDisk::Busy) => {
                    done.again = true;
                    continue;
                }
                Some(OnDisk::Odd) => continue,
                Some(OnDisk::Text { raw, clean }) => (raw, clean),
                None => {
                    let as_it_was = |text: &String| placed.as_ref().is_some_and(|p| same(p, text));
                    match counts {
                        None => (row.placed, row.seen) = (0, None),
                        Some((_, text)) if whose.there && row.placed > 0 && as_it_was(text) => {
                            let since = *row.gone_at.get_or_insert(clock);
                            match clock - since >= gone_after {
                                true => gone.push(path.clone()),
                                false => done.again = true,
                            }
                            continue;
                        }
                        counts => put(counts, None),
                    }
                    row.holds_nothing();
                    row.gone_at = None;
                    continue;
                }
            };
            row.gone_at = None;
            if let Some((version, text)) = counts
                && same(text, clean)
            {
                row.placed = *version;
                if !known {
                    row.seen = Some(*version);
                }
                row.holds_nothing();
                if raw != clean {
                    put(counts, Some(raw));
                }
                continue;
            }
            let base = match (is_notes(path), bot, row.placed) {
                (true, Some(bot), 1..) => Some(memory::at(tx, bot, Some(row.placed))?.notes),
                _ => None,
            };
            let untouched = match (&placed, &base) {
                (Some(_), Some(base)) => memory::unchanged(tx, topic(path), base, clean)?,
                (Some(placed), None) => same(placed, clean),
                (None, _) => false,
            };
            if untouched {
                match counts {
                    Some((version, text)) if placed.as_ref().is_some_and(|p| same(p, text)) => {
                        row.placed = *version;
                    }
                    counts => put(counts, Some(raw)),
                }
                row.holds_nothing();
                continue;
            }

            let sum = sha(raw);
            let answer = (row.answer.take()).filter(|_| row.held.as_deref() == Some(&sum));
            let answer = answer.as_deref();
            if answer == Some("keep") {
                put(counts, Some(raw));
                row.holds_nothing();
                continue;
            }
            if answer == Some("trust") {
                (careful, row.careful) = (false, false);
                tx.execute(
                    "UPDATE bot_folder SET careful=0 WHERE coalesce(bot_id,'')=coalesce(?,'')",
                    [bot],
                )?;
            }
            let forced = matches!(answer, Some("take" | "trust"));
            let merged = |from: &str| {
                let (_, text) = counts?;
                diffy::merge(from, text, clean).ok()
            };
            let seen = match row.seen {
                Some(seen) => then(tx, bot, path, seen)?,
                None => None,
            };
            // Without its notes it cannot be compared with others.
            if is_notes(path)
                && let Err(why) = memory::listed(tx, clean)?
            {
                row.holds(&sum, &format!("refused: {why}"), false);
                continue;
            }
            let mut fits = None;
            let mut text = Some(clean.clone());
            let why = if forced {
                None
            } else if answer == Some("both") {
                text = seen.as_deref().or(placed.as_deref()).and_then(merged);
                text.is_none().then_some("both")
            } else {
                let there = counts.map_or("", |(_, text)| text);
                let there = units(tx, path, there)?;
                let adds = !units(tx, path, clean)?.is_subset(&there);
                if adds && (row.careful || careful && row.placed == 0) {
                    Some("careful")
                } else if let Some(placed) = &placed {
                    if !had_read(tx, bot, path, row, placed, clean)? {
                        fits = seen.as_deref().filter(|_| base.is_none()).and_then(merged);
                        Some("old")
                    } else if counts.is_none() {
                        Some("deleted")
                    } else if base.is_none() && counts.is_some_and(|(_, text)| !same(text, placed))
                    {
                        text = merged(placed);
                        text.is_none().then_some("both")
                    } else {
                        None
                    }
                } else {
                    counts.is_some().then_some("other")
                }
            };
            if let Some(why) = why {
                row.holds(&sum, why, fits.is_some());
                continue;
            }
            let live = match (is_notes(path), bot) {
                (true, Some(bot)) => memory::at(tx, bot, None)?.notes,
                _ => Vec::new(),
            };
            let base = match (forced, base) {
                (false, Some(base)) => base,
                _ => live,
            };
            if let Some(why) = store(tx, bot, path, text.as_deref(), Some((&base, forced)))? {
                row.holds(&sum, &why, false);
                continue;
            }
            let file = files::at(tx, bot, path, None)?;
            let after =
                (file.text.filter(|text| !text.is_empty())).map(|text| (file.version, text));
            let as_saved = match (is_notes(path), bot) {
                (true, Some(bot)) => {
                    memory::unchanged(tx, topic(path), &memory::at(tx, bot, None)?.notes, clean)?
                }
                _ => after.as_ref().is_some_and(|(_, text)| same(text, clean)),
            };
            // An editor that does not load what is put there now has read nothing newer than before.
            row.seen = match as_saved {
                true => Some(file.version),
                false => Some(row.placed).filter(|placed| *placed > 0),
            };
            row.placed = file.version;
            row.holds_nothing();
            if raw != clean || !as_saved {
                put(after.as_ref(), Some(raw));
            }
        }
        let alone = gone.len() == 1;
        for path in gone {
            let row = now.entry(path.clone()).or_default();
            let answer = row.answer.take();
            let back = answer.as_deref() == Some("keep");
            if !back && !alone && answer.is_none() {
                row.holds("", "gone", false);
                continue;
            }
            row.gone_at = None;
            row.holds_nothing();
            if !back && store(tx, bot, &path, None, None)?.is_none() {
                (row.placed, row.seen) = (0, None);
                continue;
            }
            let text = wanted.get(&path);
            done.puts.push(Put {
                bot: whose.bot.clone(),
                place: whose.place(&path),
                path,
                was: None,
                version: text.map_or(0, |(version, _)| *version),
                text: text.map(|(_, text)| text.clone()),
                fresh: false,
            });
        }
        for (path, row) in &now {
            if !careful && row.careful {
                keep(
                    tx,
                    bot,
                    path,
                    &Row {
                        careful,
                        ..row.clone()
                    },
                )?;
            } else if before.get(path) != Some(row) {
                keep(tx, bot, path, row)?;
            }
        }
    }
    Ok(done)
}

/// Whether what lies there is still what it was. Nothing on the way there is a link.
fn as_it_was(root: &Path, place: &str, was: Option<&str>) -> io::Result<bool> {
    let mut at = root.to_owned();
    let (dirs, name) = place.rsplit_once('/').unwrap_or(("", place));
    for part in dirs.split('/').filter(|part| !part.is_empty()) {
        at.push(part);
        match fs::symlink_metadata(&at) {
            Ok(meta) if !meta.is_dir() => return Ok(false),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(was.is_none()),
            meta => _ = meta?,
        }
    }
    at.push(name);
    match (fs::symlink_metadata(&at), was) {
        (Err(e), was) if e.kind() == ErrorKind::NotFound => Ok(was.is_none()),
        (Err(e), _) => Err(e),
        (Ok(meta), Some(was)) if meta.is_file() => {
            Ok(read(&at, &meta).ok().flatten().as_deref() == Some(was))
        }
        _ => Ok(false),
    }
}

// shortcut: who saves in the moment between the comparison and the rename loses that save to what
// Sei puts there; exchange the two files in one step once that ever happens.
fn put(root: &Path, put: &Put) -> io::Result<bool> {
    if !as_it_was(root, &put.place, put.was.as_deref())? {
        return Ok(false);
    }
    let at = root.join(&put.place);
    let dir = at.parent().unwrap_or(root);
    let Some(text) = &put.text else {
        match fs::remove_file(&at) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => return Ok(true),
        }
    };
    fs::create_dir_all(dir)?;
    let mut staged = tempfile::Builder::new().prefix(".sei-").tempfile_in(dir)?;
    staged.write_all(text.trim_end().as_bytes())?;
    staged.write_all(b"\n")?;
    staged.as_file().sync_all()?;
    staged.persist(&at).map_err(|e| e.error)?;
    Ok(true)
}

/// What the folder says it belongs to.
fn marked(root: &Path) -> Option<(String, i64)> {
    let mark: Value = serde_json::from_slice(&fs::read(root.join(MARK)).ok()?).ok()?;
    Some((mark["space"].as_str()?.to_owned(), mark["rev"].as_i64()?))
}

fn mark(root: &Path, space: &str, rev: i64) -> io::Result<()> {
    let mut staged = tempfile::Builder::new().prefix(".sei-").tempfile_in(root)?;
    staged.write_all(json!({ "space": space, "rev": rev }).to_string().as_bytes())?;
    staged.as_file().sync_all()?;
    staged.persist(root.join(MARK)).map_err(|e| e.error)?;
    Ok(())
}

fn state(db: &Connection) -> Result<(String, i64)> {
    let sql = "SELECT space_id,folder_rev FROM space_state";
    Ok(db.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))?)
}

/// Text of this file was purged: nothing of it stays there, and what an editor still has does not
/// come back by itself.
pub(super) fn purged(tx: &Transaction<'_>, bot: Option<&str>, path: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO bot_folder(id,bot_id,path,careful,wipe) SELECT ?1,?2,?3,1,1 WHERE ?2 IS NULL OR EXISTS(SELECT 1 FROM agents WHERE id=?2)
         ON CONFLICT(coalesce(bot_id,''),path) DO UPDATE SET id=excluded.id,placed=0,seen=NULL,held=NULL,why=NULL,fits=0,answer=NULL,
           careful=1,wipe=1,gone_at=NULL",
        (format!("fol_{}", ulid::Ulid::generate()), bot, path),
    )?;
    Ok(())
}

/// The folder, and those that were set aside.
fn folders(home: &Path) -> Result<Vec<PathBuf>> {
    let mut all = Vec::new();
    for entry in fs::read_dir(home)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name == DIR || name.starts_with(OLD)) && entry.file_type()?.is_dir() {
            all.push(entry.path());
        }
    }
    Ok(all)
}

/// Remove the file, and what an editor made of it: its copies, and all that is only passing.
fn wipe(root: &Path, slug: Option<&str>, path: &str, known: &BTreeSet<String>) -> io::Result<()> {
    let at = root.join(place(slug, path));
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = name.strip_suffix(".md").unwrap_or(name).to_lowercase();
    let top = root.join(slug.map_or(SHARED.into(), |slug| format!("bots/{slug}")));
    let mut dirs = vec![top.clone()];
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let one = entry.path();
            if entry.file_type()?.is_dir() {
                dirs.push(one);
                continue;
            }
            let inside = one.strip_prefix(&top).unwrap_or(&one).to_string_lossy();
            let inside = inside.replace('\\', "/");
            let inside = match slug {
                Some(_) => inside,
                None => format!("{SHARED}{inside}"),
            };
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let copy = one.parent() == at.parent()
                && (name.starts_with(&stem) || stem.len() > 3 && name.contains(&stem));
            if one == at || passing(&name) || copy && !known.contains(&inside) {
                match fs::remove_file(&one) {
                    Err(e) if e.kind() != ErrorKind::NotFound => {
                        return Err(io::Error::new(e.kind(), format!("{}: {e}", one.display())));
                    }
                    _ => {}
                }
            }
        }
        sei_os::fs::sync_folder(&dir)?;
    }
    Ok(())
}

/// What waits in the folder for the owner.
pub(super) fn cards(db: &Connection) -> Result<Vec<FeedCard>> {
    let home = db.path().map(Path::new).and_then(Path::parent);
    let home = home.unwrap_or(Path::new(""));
    let mut query = db.prepare_cached(
        "SELECT f.id,f.bot_id,f.path,f.why,f.fits,a.title,a.slug,
           iif(f.why='gone',(SELECT json_group_array(g.path) FROM bot_folder g WHERE g.why='gone' AND coalesce(g.bot_id,'')=coalesce(f.bot_id,'')),NULL)
         FROM bot_folder f LEFT JOIN agents a ON a.id=f.bot_id
         WHERE f.held IS NOT NULL AND f.answer IS NULL AND a.deleted_at IS NULL AND coalesce(a.status,'')<>'archived'
           AND (f.why<>'gone' OR f.id=(SELECT min(g.id) FROM bot_folder g WHERE g.why='gone' AND coalesce(g.bot_id,'')=coalesce(f.bot_id,'')))
         ORDER BY f.id",
    )?;
    let rows = query.query_map([], |r| {
        let id: String = r.get(0)?;
        let bot: Option<String> = r.get(1)?;
        let (path, why): (String, String) = (r.get(2)?, r.get(3)?);
        let (fits, title): (bool, Option<String>) = (r.get(4)?, r.get(5)?);
        let slug: Option<String> = r.get(6)?;
        let gone: Option<String> = r.get(7)?;
        Ok((id, bot, path, why, fits, title, slug, gone))
    })?;
    let mut cards = Vec::new();
    for row in rows {
        let (card_id, bot, path, why, fits, title, slug, gone) = row?;
        let gone: Vec<String> = match gone {
            Some(gone) => serde_json::from_str(&gone)?,
            None => Vec::new(),
        };
        let refused = why.strip_prefix("refused: ");
        let said = match why.as_str() {
            "old" => {
                "Sei had put a newer version there. This was saved without all of it, maybe by an \
                 editor that still had an older one."
            }
            "careful" => {
                "Text of this folder was purged. This could be some of it that an editor still had, \
                 so look at it first."
            }
            "both" => "It was changed in Sei too, in the same place.",
            "deleted" => "It was deleted in Sei meanwhile.",
            "unclear" => {
                "Sei cannot tell which of its notes some of these are. As it was saved, those are new \
                 ones of yours, and the old ones go."
            }
            "other" => "Sei has a file of that name that says something else.",
            "gone" => {
                "They were taken away at once, which can also be a move that did not end well."
            }
            _ => refused.unwrap_or_default(),
        };
        let option = |id: &str, label: &str| super::feed::option(id, label, None);
        let mut options = match why.as_str() {
            "gone" => vec![option("take", "Delete them, until you restore one")],
            _ if refused.is_some() => Vec::new(),
            _ => vec![option("take", "As it was saved there")],
        };
        if fits {
            options.insert(0, option("both", "Put both changes together"));
        }
        if why == "careful" {
            options.push(option("trust", "As it was saved, and ask no more here"));
        }
        options.push(match why.as_str() {
            "gone" => option("keep", "Put them back"),
            _ => option("keep", "As Sei has it"),
        });
        let whose = title.unwrap_or_else(|| "The Bots".into());
        let at = home.join(DIR).join(place(slug.as_deref(), &path));
        let what = match gone.len() {
            0 => format!("{whose}: {path} was saved in the folder, and waits for you"),
            n => format!("{whose}: {n} files are gone from the folder"),
        };
        cards.push(FeedCard {
            card_id,
            kind: "file".into(),
            version: String::new(),
            needs_you: true,
            title: what,
            project_id: None,
            work_item_id: None,
            session_id: None,
            lead: bot,
            options,
            details: json!({ "path": path, "why": said, "file": at, "gone": gone,
                "name": place(slug.as_deref(), &path).trim_start_matches("bots/") }),
            blocks: 0,
            created_at: String::new(),
        });
    }
    Ok(cards)
}

impl StorePool {
    fn home(&self) -> &Path {
        self.path.parent().expect("the database lies in the Space")
    }

    /// Make the folder, unless it is there, and say where it is. The next look fills it.
    pub fn make_folder(&self) -> Result<PathBuf> {
        let _serial = self.purge_lock.lock().unwrap();
        let root = self.home().join(DIR);
        if !root.exists() {
            // No editor ever had any of it.
            if folders(self.home())?.is_empty() {
                self.writer.transaction(None, |tx| {
                    let first =
                        "DELETE FROM bot_folder WHERE (SELECT folder_rev FROM space_state)=0";
                    tx.execute(first, [])?;
                    Ok(())
                })?;
            }
            self.begin(&root)?;
        }
        Ok(root)
    }

    /// Whatever lay there before, editors may still have it.
    fn begin(&self, root: &Path) -> Result<()> {
        let (space, rev) = self.writer.transaction(None, |tx| {
            tx.execute(
                "UPDATE bot_folder SET placed=0,seen=NULL,held=NULL,why=NULL,fits=0,answer=NULL,gone_at=NULL",
                [],
            )?;
            tx.execute("UPDATE space_state SET folder_rev=folder_rev+1", [])?;
            state(tx)
        })?;
        sei_os::fs::home(root)?;
        mark(root, &space, rev)?;
        Ok(())
    }

    /// Take over what was saved in the folder, and put there what changed elsewhere. `last` is what
    /// the look before found, so that one that finds nothing new costs little. `clean` takes secrets
    /// out of a text. Nothing happens without a folder, or in a copy that must not go on.
    pub fn look_at_folder(
        &self,
        last: &mut Option<String>,
        clean: &dyn Fn(&str) -> String,
        gone_after: Duration,
    ) -> Result<Option<Looked>> {
        let _serial = self.purge_lock.lock().unwrap();
        let root = self.home().join(DIR);
        if !fs::symlink_metadata(&root).is_ok_and(|meta| meta.is_dir())
            || self.read(transfer::is_frozen)?
        {
            return Ok(None);
        }
        let mut looked = Looked::default();
        let (space, rev) = self.read(state)?;
        // Of another Space, or of a later state of this one, which was put back since.
        if marked(&root).is_none_or(|(of, at)| of != space || at > rev) {
            let taken = |n: &u32| self.home().join(format!("{OLD}{n}")).exists();
            let n = (1..).find(|n| !taken(n)).unwrap_or_default();
            let aside = self.home().join(format!("{OLD}{n}"));
            fs::rename(&root, &aside)?;
            self.begin(&root)?;
            looked.aside = Some(aside);
        }
        let bots: Vec<(String, String)> = self.read(|db| {
            let mut query = db.prepare_cached(
                "SELECT id,slug FROM agents WHERE kind='bot' AND bot_role IS NOT NULL AND deleted_at IS NULL AND status<>'archived' ORDER BY slug",
            )?;
            let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })?;
        let mut all = Vec::new();
        let own = bots.into_iter().map(|(bot, slug)| (Some(bot), slug));
        for (bot, slug) in own.chain([(None, String::new())]) {
            let (dir, before) = match bot {
                Some(_) => (root.join("bots").join(&slug), ""),
                None => (root.join("shared"), SHARED),
            };
            let there = fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir());
            let mut disk = BTreeMap::new();
            if there {
                walk(&root, &dir, before, clean, &mut disk, &mut looked.odd)?;
            }
            all.push(Whose {
                bot,
                slug,
                there,
                disk,
            });
        }
        let found = self.found(&all)?;
        if last.as_ref() == Some(&found) {
            return Ok(Some(looked));
        }
        let gone_after = i64::try_from(gone_after.as_secs()).unwrap_or(i64::MAX);
        let before = self.read(state)?.1;
        let done = self.writer.transaction(None, move |tx| {
            let changes = tx.total_changes();
            let done = decide(tx, &all, gone_after)?;
            if tx.total_changes() > changes || !done.puts.is_empty() {
                tx.execute("UPDATE space_state SET folder_rev=folder_rev+1", [])?;
            }
            Ok(done)
        })?;
        looked.again = done.again;
        let mut lies = Vec::new();
        for one in done.puts {
            match put(&root, &one) {
                Ok(true) => lies.push(one),
                // It was saved again right now, so the next look sees that.
                Ok(false) => looked.again = true,
                Err(e) => {
                    looked.again = true;
                    looked.odd.push(LeftOut {
                        path: one.place,
                        why: e.to_string(),
                    });
                }
            }
        }
        if !lies.is_empty() {
            self.writer.transaction(None, move |tx| {
                for one in &lies {
                    let bot = one.bot.as_deref();
                    let mut row = rows(tx, bot)?.remove(&one.path).unwrap_or_default();
                    row.placed = one.version;
                    row.seen = match one.text {
                        None => None,
                        Some(_) if one.fresh => Some(one.version),
                        Some(_) => row.seen,
                    };
                    keep(tx, bot, &one.path, &row)?;
                }
                Ok(())
            })?;
        }
        let (_, rev) = self.read(state)?;
        if rev != before {
            mark(&root, &space, rev)?;
        }
        *last = match looked.again {
            true => None,
            false => Some(found),
        };
        Ok(Some(looked))
    }

    /// All that a look depends on, as one digest.
    fn found(&self, all: &[Whose]) -> Result<String> {
        let mut sum = Sha256::new();
        for whose in all {
            sum.update(format!("{:?}/{}/{}\n", whose.bot, whose.slug, whose.there));
            for (path, seen) in &whose.disk {
                let text = match seen {
                    OnDisk::Text { raw, .. } => raw.as_str(),
                    OnDisk::Busy => "busy",
                    OnDisk::Odd => "odd",
                };
                sum.update(format!("{path}\0{}\0{text}\0", text.len()));
            }
        }
        let state: String = self.read(|db| {
            Ok(db.query_row(
                "SELECT json_array((SELECT max(id) FROM bot_files),(SELECT sum(notes_version) FROM agents),(SELECT count(*) FROM bot_files),
                   (SELECT count(*) FROM bot_notes),(SELECT group_concat(id||coalesce(answer,'')||placed||careful) FROM bot_folder))",
                [],
                |r| r.get(0),
            )?)
        })?;
        sum.update(state);
        Ok(format!("{:x}", sum.finalize()))
    }

    /// What lies there now for a file, to compare it.
    pub fn saved_in_folder(&self, bot: Option<AgentId>, path: &str) -> Result<Option<String>> {
        named(path).map_err(StoreError::CannotRun)?;
        let slug = match bot {
            None => None,
            Some(bot) => self.read(|db| {
                let sql = "SELECT slug FROM agents WHERE id=?";
                Ok(db
                    .query_row(sql, [bot.to_string()], |r| r.get::<_, Option<String>>(0))
                    .optional()?)
            })?,
        };
        let root = self.home().join(DIR);
        let at = place(slug.flatten().as_deref(), path);
        let real = sei_os::fs::full(&root.join(&at));
        let inside =
            |real: &PathBuf| sei_os::fs::full(&root).is_ok_and(|root| real.starts_with(root));
        let Some(real) = real.ok().filter(inside) else {
            return Ok(None);
        };
        let meta = fs::metadata(&real)?;
        if !meta.is_file() || meta.len() > 2 * LONGEST as u64 {
            return Ok(None);
        }
        Ok(read(&real, &meta)?)
    }

    /// The folder, and what of it Sei did not take over.
    pub fn folder(&self) -> Result<FolderView> {
        let home = self.home();
        let root = home.join(DIR);
        let all = folders(home)?.into_iter().filter(|dir| *dir != root);
        Ok(FolderView {
            path: root.exists().then(|| root.display().to_string()),
            aside: all.map(|dir| dir.display().to_string()).collect(),
            waits: self.read(cards)?.len(),
            odd: Vec::new(),
        })
    }

    /// Say what is done with what waits. The next look does it, if it is still what was looked at.
    pub fn answer_saved(&self, id: &str, answer: &str) -> Result<()> {
        let (id, answer) = (id.to_owned(), answer.to_owned());
        self.writer.transaction(None, move |tx| {
            let gone = tx.execute(
                "UPDATE bot_folder SET answer=?2 WHERE answer IS NULL AND held IS NOT NULL AND (?2<>'both' OR fits=1)
                   AND (?2<>'trust' OR why='careful') AND (?2<>'take' OR why NOT LIKE 'refused:%')
                   AND (id=?1 OR why='gone' AND coalesce(bot_id,'')=(SELECT coalesce(bot_id,'') FROM bot_folder WHERE id=?1 AND why='gone'))",
                (id, answer),
            )?;
            match gone {
                0 => Err(files::CHANGED),
                _ => Ok(()),
            }
        })
    }

    /// Clear the folder of what was purged. An error keeps the purge unfinished.
    pub(super) fn wipe_folder(&self) -> Result<()> {
        let left = self.read(|db| {
            let mut query = db.prepare(
                "SELECT f.bot_id,a.slug,f.path FROM bot_folder f LEFT JOIN agents a ON a.id=f.bot_id WHERE f.wipe=1",
            )?;
            let rows = query.query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })?;
        let folders = match left.is_empty() {
            true => return Ok(()),
            false => folders(self.home())?,
        };
        for (bot, slug, path) in &left {
            let known: BTreeSet<String> = self.read(|db| {
                let all = rows(db, bot.as_deref())?.into_iter();
                Ok(all
                    .filter(|(_, row)| row.placed > 0)
                    .map(|(path, _)| path)
                    .collect())
            })?;
            for root in &folders {
                wipe(root, slug.as_deref(), path, &known)?;
            }
        }
        self.writer.transaction(None, |tx| {
            tx.execute("UPDATE bot_folder SET wipe=0", [])?;
            Ok(())
        })
    }
}
