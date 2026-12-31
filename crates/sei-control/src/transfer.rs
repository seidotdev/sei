//! Taking a Space to another machine, copying its history, and bringing it back after its keys can
//! no longer be trusted. All of it works on a Space that nothing serves at the moment, so only
//! somebody on its machine can do it, never a paired device.
use crate::{daemon::error, provider::Config};
use data_encoding::{BASE64, HEXLOWER};
use sei_crypto::Signer;
use sei_link::{
    identity::{self, Host, read_private, write_private},
    notice::{Handoff, Keys, Kind, Receipt, Request, Signed, decode, encode},
};
use sei_store::{
    DeviceStore, SessionStore, StopStore,
    sqlite::{StoreError, StorePool},
};
use sei_types::{
    error::{ErrorCode, SeiError},
    schema::RevocationReason,
    store::{StopScope, StoreCaller},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs, io,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

/// This directory waits for a Space. Nothing may be started in it meanwhile.
const REQUEST: &str = "request.json";
/// The Space is on its way to somebody.
const HANDOFF: &str = "handoff.json";
/// It arrived there.
const RETIRED: &str = "retired.json";
/// The proof that a Space arrived here.
const RECEIVED: &str = "received.json";
/// The proof that one never will.
const CANCELLED: &str = "cancelled.json";
/// Each move this Space made, for devices that missed it.
const MOVES: &str = "moves.json";
/// Who may bring the Space back.
const RECOVERY: &str = "recovery.json";
const INCOMING: &str = "incoming";
/// In there: its parts are being put in their places.
const PLACING: &str = "placing";
/// History of other Spaces, each as a frozen Space of its own.
const HISTORY: &str = "history";
/// Records about history, in the order they are put in place. The database comes last.
const PARTS: [&str; 4] = ["blobs", "purge", "revoked", HISTORY];
const DB: &str = "sei.db";

pub const REQUEST_PREFIX: &str = "sei-request:";
pub const RECEIPT_PREFIX: &str = "sei-receipt:";
/// Its length is read before anything in the package was verified.
const MANIFEST: u32 = 256 << 20;

#[derive(Serialize, Deserialize)]
struct Manifest {
    /// The key that signed the handoff.
    signing: String,
    handoff: Signed,
    moves: Vec<Signed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    telemetry: Option<crate::telemetry::Passed>,
    files: Vec<File>,
}

#[derive(Serialize, Deserialize)]
struct File {
    path: String,
    size: u64,
    sha256: String,
}

fn failed(e: impl std::fmt::Display) -> SeiError {
    error(ErrorCode::Internal, &e.to_string())
}

fn refuse(message: &str) -> SeiError {
    error(ErrorCode::Conflict, message)
}

fn invalid(e: impl std::fmt::Display) -> SeiError {
    error(ErrorCode::InvalidParams, &e.to_string())
}

/// A record in the Space's directory, if it is there.
fn record<T: serde::de::DeserializeOwned>(home: &Path, name: &str) -> Result<Option<T>, SeiError> {
    match read_private(&home.join(name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some).map_err(failed),
    }
}

fn keep(home: &Path, name: &str, value: &impl Serialize) -> Result<(), SeiError> {
    write_private(&home.join(name), value, true).map_err(failed)
}

fn forget(home: &Path, name: &str) -> Result<(), SeiError> {
    match fs::remove_file(home.join(name)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(failed(e)),
        _ => sei_os::fs::sync_folder(home).map_err(failed),
    }
}

/// The Space, for as long as nothing serves it.
fn open(home: &Path) -> Result<StorePool, SeiError> {
    if !home.join(DB).is_file() {
        return Err(refuse("there is no Space in this directory"));
    }
    crate::programs::enter(home, None)?;
    StorePool::open(home).map_err(|e| match e {
        StoreError::WriterActive => {
            refuse("this Space is in use; stop it first with `sei daemon stop`")
        }
        e => e.into(),
    })
}

/// Why nothing may go on in a Space, for its daemon. `Err` if it must not even be shown.
pub(crate) enum Held {
    /// It went to another host, which this statement names.
    Moved(Signed),
    Leaving,
    /// A copy, or an older state of the Space.
    Copy,
}

/// Whether a Space may be started here at all.
pub(crate) fn check_start(home: &Path) -> Result<(), SeiError> {
    if home.join(REQUEST).exists() {
        return Err(refuse(
            "this directory waits for a Space from another machine; finish that with \
             `sei space import`, or give it up with `sei space receive --cancel`",
        ));
    }
    Ok(())
}

pub(crate) fn held(home: &Path, store: &StorePool) -> Result<Option<Held>, SeiError> {
    if let Some(handoff) = record(home, RETIRED)? {
        return Ok(Some(Held::Moved(handoff)));
    }
    if home.join(HANDOFF).exists() {
        // It was written down first, so the rest may not have happened.
        store.freeze(true)?;
        return Ok(Some(Held::Leaving));
    }
    Ok(store.frozen()?.then_some(Held::Copy))
}

pub(crate) fn moves(home: &Path) -> Result<Vec<Signed>, SeiError> {
    Ok(record(home, MOVES)?.unwrap_or_default())
}

/// The history that was copied here from other Spaces.
pub(crate) fn histories(home: &Path) -> Vec<StorePool> {
    let mut found = Vec::new();
    let copies = fs::read_dir(home.join(HISTORY));
    for copy in copies.into_iter().flatten().flatten() {
        match StorePool::open(&copy.path()) {
            Ok(pool) => found.push(pool),
            Err(e) => crate::log!("sei: copied history is not shown: {e}"),
        }
        found.extend(histories(&copy.path()));
    }
    found
}

/// Have an empty directory wait for a Space. Gives the text to take to the Space's machine.
pub fn receive(home: &Path) -> Result<String, SeiError> {
    let home = sei_link::local::prepare_home(home).map_err(failed)?;
    let request = match record(&home, REQUEST)? {
        Some(request) => request,
        None => {
            fresh(&home)?;
            let request = Request {
                transfer: ulid::Ulid::generate().to_string(),
                keys: Host::open(&home).map_err(failed)?.keys(),
                addresses: crate::daemon::will_answer(Config::read(&home).map_err(failed)?.listen),
                telemetry: Some(crate::telemetry::await_space(&home)?),
            };
            keep(&home, REQUEST, &request)?;
            request
        }
    };
    encode(REQUEST_PREFIX, &request).map_err(failed)
}

/// Give the request up. The text proves to the Space's machine that the Space can go on there.
pub fn cancel(home: &Path) -> Result<String, SeiError> {
    if let Some(request) = record::<Request>(home, REQUEST)? {
        if home.join(DB).exists() {
            return Err(refuse(
                "the Space has arrived here; finish it with `sei space import`",
            ));
        }
        let receipt = Receipt {
            transfer: request.transfer,
            accepted: false,
        };
        let host = Host::open(home).map_err(failed)?;
        let receipt = receipt.sign(&host.signing).map_err(failed)?;
        keep(home, CANCELLED, &receipt)?;
        // Without its key, no package for this request opens a Space here any more.
        forget(home, identity::FILE)?;
        forget(home, identity::BEFORE)?;
        crate::telemetry::await_no_more(home)?;
        clear(home)?;
        forget(home, REQUEST)?;
    }
    let receipt = record::<Signed>(home, CANCELLED)?;
    let receipt = receipt.ok_or_else(|| refuse("this directory does not wait for a Space"))?;
    encode(RECEIPT_PREFIX, &receipt).map_err(failed)
}

/// A Space only ever arrives where there is none. Two histories are never made one.
fn fresh(home: &Path) -> Result<(), SeiError> {
    if home.join(DB).exists() || PARTS.iter().any(|part| home.join(part).exists()) {
        return Err(refuse(
            "there is a Space in this directory already, and two are never merged; \
             choose an empty one with --home",
        ));
    }
    Ok(())
}

pub enum To {
    Move(String),
    Clone(String),
    Backup,
}

/// Write the Space to an encrypted package. With a move, it stops here before anything is written.
pub fn export(home: &Path, file: &Path, passphrase: &str, to: To) -> Result<(), SeiError> {
    let (kind, to) = match to {
        To::Move(to) => (Kind::Move, Some(to)),
        To::Clone(to) => (Kind::Clone, Some(to)),
        To::Backup => (Kind::Backup, None),
    };
    let to: Option<Request> =
        (to.map(|to| decode(REQUEST_PREFIX, &to)).transpose()).map_err(invalid)?;
    if passphrase.chars().count() < 12 {
        return Err(invalid(
            "the passphrase is all that protects the copy; use at least 12 characters",
        ));
    }
    if file.exists() {
        return Err(refuse("that file exists already; nothing was written"));
    }
    let pool = open(home)?;
    if home.join(RETIRED).exists() {
        return Err(refuse(
            "this Space moved to another machine; export it there",
        ));
    }
    match record::<Request>(home, HANDOFF)? {
        // The package was lost, or never finished.
        Some(before) if kind == Kind::Move && Some(&before) == to.as_ref() => {}
        Some(_) => {
            return Err(refuse(
                "this Space is on its way to another machine; finish that first with \
                 `sei space complete`",
            ));
        }
        None if pool.frozen()? => {
            return Err(refuse(
                "this is a copy or an older state of a Space, so it is not passed on",
            ));
        }
        None => {}
    }
    if pool.facts()?.running > 0 {
        return Err(refuse(
            "a turn has not ended here; run `sei agents`, stop it, and then `sei daemon stop`",
        ));
    }
    let host = Host::open(home).map_err(failed)?;
    if to.as_ref().is_some_and(|to| to.keys == host.keys()) {
        return Err(refuse("a Space does not move to where it is"));
    }
    if kind == Kind::Move {
        // In this order, whatever happens next this host never goes on by itself.
        keep(home, HANDOFF, &to)?;
        pool.freeze(true)?;
    }
    let facts = pool.facts()?;
    // The daemon empties this directory when it starts.
    let scratch = sei_os::fs::below(home, crate::daemon::TMP).map_err(failed)?;
    let scratch = scratch.join(format!("export-{}", ulid::Ulid::generate()));
    let done = (|| {
        sei_os::fs::home(&scratch).map_err(failed)?;
        let mut sources = Vec::new();
        collect(home, &pool, "", &scratch, &mut sources)?;
        let mut files = Vec::new();
        for (path, source) in &sources {
            let mut hash = Sha256::new();
            let size = io::copy(&mut fs::File::open(source).map_err(failed)?, &mut hash);
            files.push(File {
                path: path.clone(),
                size: size.map_err(failed)?,
                sha256: HEXLOWER.encode(&hash.finalize()),
            });
        }
        let telemetry = (to.as_ref())
            .filter(|_| kind == Kind::Move)
            .and_then(|to| crate::telemetry::pass(home, to.telemetry.as_deref()));
        let handoff = Handoff {
            kind,
            space_id: facts.space_id,
            generation: facts.generation,
            to,
            snapshot: digest(&files)?,
        };
        let manifest = Manifest {
            signing: host.keys().signing,
            handoff: handoff.sign(&host.signing).map_err(failed)?,
            moves: moves(home)?,
            telemetry,
            files,
        };
        write_package(file, passphrase, &manifest, &sources).map_err(failed)
    })();
    let _ = fs::remove_dir_all(&scratch);
    done
}

/// What a Space consists of, by its name in the package. Its keys, credentials, settings,
/// approvals and folders are not part of it.
fn collect(
    home: &Path,
    pool: &StorePool,
    prefix: &str,
    scratch: &Path,
    files: &mut Vec<(String, PathBuf)>,
) -> Result<(), SeiError> {
    let copy = scratch.join(format!("{}.db", files.len()));
    pool.backup(&copy)?;
    files.push((format!("{prefix}{DB}"), copy));
    for object in pool.objects()? {
        let name = object
            .to_str()
            .ok_or_else(|| failed("an object's name is not text"))?;
        files.push((format!("{prefix}{name}"), home.join(&object)));
    }
    for part in ["purge", "revoked"] {
        for name in names(&home.join(part)).map_err(failed)? {
            if name.ends_with(".json") {
                files.push((
                    format!("{prefix}{part}/{name}"),
                    home.join(part).join(&name),
                ));
            }
        }
    }
    for name in names(&home.join(HISTORY)).map_err(failed)? {
        let copy = home.join(HISTORY).join(&name);
        let prefix = format!("{prefix}{HISTORY}/{name}/");
        collect(&copy, &open(&copy)?, &prefix, scratch, files)?;
    }
    Ok(())
}

fn names(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(names),
        entries => entries?,
    };
    for entry in entries {
        let name = entry?.file_name().into_string();
        names.push(name.map_err(|_| io::Error::other("a file's name is not text"))?);
    }
    names.sort();
    Ok(names)
}

fn digest(files: &[File]) -> Result<String, SeiError> {
    let files = serde_json::to_vec(files).map_err(failed)?;
    Ok(HEXLOWER.encode(&Sha256::digest(files)))
}

fn write_package(
    file: &Path,
    passphrase: &str,
    manifest: &Manifest,
    sources: &[(String, PathBuf)],
) -> io::Result<()> {
    let tmp = file.with_extension(format!("{}.tmp", ulid::Ulid::generate()));
    let written = (|| {
        let to = sei_os::fs::create(&tmp)?;
        let mut to = sei_crypto::Seal::new(io::BufWriter::new(to), passphrase.as_bytes())?;
        let head = serde_json::to_vec(manifest)?;
        let length = u32::try_from(head.len())
            .ok()
            .filter(|len| *len <= MANIFEST);
        let length = length.ok_or_else(|| io::Error::other("too many files for one package"))?;
        to.write_all(&length.to_be_bytes())?;
        to.write_all(&head)?;
        for ((_, source), listed) in sources.iter().zip(&manifest.files) {
            // Nothing else writes here now, but a package that is not whole is worth nothing.
            let mut from = fs::File::open(source)?.take(listed.size);
            if io::copy(&mut from, &mut to)? != listed.size {
                return Err(io::Error::other("a file changed while it was copied"));
            }
        }
        to.finish()?.get_ref().sync_all()?;
        fs::hard_link(&tmp, file)?;
        let parent = file.parent().filter(|dir| !dir.as_os_str().is_empty());
        sei_os::fs::sync_folder(parent.unwrap_or(Path::new(".")))
    })();
    let _ = fs::remove_file(&tmp);
    written
}

/// Where a file of a package goes. A name can lead nowhere but to where Sei itself puts such files.
fn target(root: &Path, name: &str) -> Option<PathBuf> {
    let plain = |part: &str| {
        !part.starts_with('.')
            && part.len() <= 128
            && !part.is_empty()
            && (part.bytes()).all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    let mut parts: Vec<_> = name.split('/').collect();
    if !parts.iter().all(|part| plain(part)) {
        return None;
    }
    while parts.len() > 2 && parts[0] == HISTORY {
        parts.drain(..2);
    }
    let known = match parts[..] {
        [DB] => true,
        ["purge" | "revoked", file] => file.ends_with(".json"),
        ["blobs", _, ..] => parts.len() > 1,
        _ => false,
    };
    let path = root.join(name);
    let below = path
        .strip_prefix(root)
        .is_ok_and(|path| path.components().all(|c| matches!(c, Component::Normal(_))));
    (known && below).then_some(path)
}

/// What a package became.
pub enum Imported {
    /// The Space goes on here. The text proves that to the machine it left.
    Moved(String),
    /// Its history can be read in the new Space here.
    Copied { space_id: String },
}

/// Open a package in a directory that has no Space. Nothing of it can be seen before all of it was
/// verified. `records` is the directory a backup was made from: what was purged and revoked there
/// since is in no backup.
pub fn import(
    home: &Path,
    file: &Path,
    passphrase: &str,
    records: Option<&Path>,
) -> Result<Imported, SeiError> {
    let home = sei_link::local::prepare_home(home).map_err(failed)?;
    let package = fs::File::open(file).map_err(invalid)?;
    let mut package = sei_crypto::Open::new(io::BufReader::new(package), passphrase.as_bytes())
        .map_err(invalid)?;
    let (manifest, handoff) = read_manifest(&mut package)?;
    let request = record::<Request>(&home, REQUEST)?;
    // Asked again, such as after a lost answer.
    if handoff.kind == Kind::Move
        && home.join(DB).exists()
        && let Some(receipt) = record::<Signed>(&home, RECEIVED)?
        && let Some(to) = &handoff.to
        && Receipt::open(&receipt, &to.keys.signing)
            .is_ok_and(|r| r.accepted && r.transfer == to.transfer)
    {
        crate::telemetry::take(&home, manifest.telemetry);
        forget(&home, REQUEST)?;
        remove(&home.join(INCOMING)).map_err(failed)?;
        let text = encode(RECEIPT_PREFIX, &receipt).map_err(failed)?;
        return Ok(Imported::Moved(text));
    }
    let transfer = match (&handoff.to, handoff.kind, records) {
        (None, Kind::Backup, Some(_)) if request.is_some() => {
            return Err(refuse(
                "this directory waits for another package; choose an empty one with --home",
            ));
        }
        (None, Kind::Backup, Some(_)) => ulid::Ulid::generate().to_string(),
        (None, Kind::Backup, None) => {
            return Err(refuse(
                "this is a backup. By itself it does not show what was purged or revoked after it \
                 was made, so nothing in it is shown. If the directory it was made from is still \
                 there, name it with --records",
            ));
        }
        (Some(to), Kind::Move | Kind::Clone, None) if Some(to) == request.as_ref() => {
            to.transfer.clone()
        }
        (Some(_), Kind::Move | Kind::Clone, None) => {
            return Err(refuse(
                "this package is not for this directory, or not for its present request",
            ));
        }
        _ => return Err(invalid("--records goes with a backup only")),
    };
    let stage = home.join(INCOMING);
    if home.join(DB).exists() {
        fresh(&home)?;
    }
    clear(&home)?;
    fresh(&home)?;
    unpack(&mut package, &manifest.files, &stage)?;
    if let Some(records) = records {
        take_records(records, &manifest, &stage)?;
    }
    let pool = StorePool::open(&stage)?;
    check(&pool, &handoff)?;
    if handoff.kind == Kind::Move {
        let host = Host::open(&home).map_err(failed)?;
        pool.take_over()?;
        close(pool, &stage)?;
        let mut moves = manifest.moves;
        moves.push(manifest.handoff);
        keep(&home, MOVES, &moves)?;
        let receipt = Receipt {
            transfer,
            accepted: true,
        };
        let receipt = receipt.sign(&host.signing).map_err(failed)?;
        keep(&home, RECEIVED, &receipt)?;
        fs::write(stage.join(PLACING), []).map_err(failed)?;
        for part in PARTS.iter().chain([&DB]) {
            match fs::rename(stage.join(part), home.join(part)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound && *part != DB => {}
                moved => moved.map_err(failed)?,
            }
        }
        // Which program it had is of the machine that it came from.
        crate::programs::choose(&home)?;
        crate::telemetry::take(&home, manifest.telemetry);
        forget(&home, CANCELLED)?;
        forget(&home, REQUEST)?;
        remove(&stage).map_err(failed)?;
        let text = encode(RECEIPT_PREFIX, &receipt).map_err(failed)?;
        return Ok(Imported::Moved(text));
    }
    close(pool, &stage)?;
    let history = home.join(HISTORY);
    sei_os::fs::folder(&history).map_err(failed)?;
    let name = format!("{}-{transfer}", handoff.space_id);
    fs::rename(&stage, history.join(name)).map_err(failed)?;
    crate::telemetry::take(&home, None);
    forget(&home, CANCELLED)?;
    forget(&home, REQUEST)?;
    Ok(Imported::Copied {
        space_id: handoff.space_id,
    })
}

/// Take away what an import left that stopped halfway. Nothing of it was ever in use.
fn clear(home: &Path) -> Result<(), SeiError> {
    let stage = home.join(INCOMING);
    if stage.join(PLACING).exists() {
        for part in PARTS {
            remove(&home.join(part)).map_err(failed)?;
        }
    }
    forget(home, MOVES)?;
    remove(&stage).map_err(failed)
}

fn remove(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn read_manifest(package: &mut impl Read) -> Result<(Manifest, Handoff), SeiError> {
    let mut length = [0; 4];
    (package.read_exact(&mut length))
        .map_err(|_| invalid("the passphrase is wrong, or the file is damaged"))?;
    let length = u32::from_be_bytes(length);
    if length > MANIFEST {
        return Err(invalid("the package is damaged"));
    }
    let mut head = Vec::new();
    (package.take(length.into()))
        .read_to_end(&mut head)
        .map_err(invalid)?;
    let manifest: Manifest = serde_json::from_slice(&head).map_err(invalid)?;
    let handoff = Handoff::open(&manifest.handoff, &manifest.signing).map_err(invalid)?;
    if handoff.snapshot != digest(&manifest.files)? {
        return Err(invalid("the package does not hold what was signed"));
    }
    Ok((manifest, handoff))
}

fn unpack(package: &mut impl Read, files: &[File], stage: &Path) -> Result<(), SeiError> {
    let private = sei_os::fs::home;
    private(stage).map_err(failed)?;
    for listed in files {
        let path = target(stage, &listed.path)
            .ok_or_else(|| invalid("the package has a file that belongs to no Space"))?;
        private(path.parent().expect("below the stage")).map_err(failed)?;
        let mut to = sei_os::fs::create(&path).map_err(failed)?;
        let mut hash = Sha256::new();
        let mut from = package.by_ref().take(listed.size);
        let mut buffer = vec![0; 64 * 1024];
        let mut size = 0;
        loop {
            let read = from.read(&mut buffer).map_err(invalid)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
            to.write_all(&buffer[..read]).map_err(failed)?;
            size += read as u64;
        }
        if size != listed.size || HEXLOWER.encode(&hash.finalize()) != listed.sha256 {
            return Err(invalid("the package is damaged"));
        }
        to.sync_all().map_err(failed)?;
    }
    // Reading the end is what shows that it is there.
    match package.read(&mut [0]) {
        Ok(0) => Ok(()),
        Ok(_) => Err(invalid("the package has more in it than it says")),
        Err(e) => Err(invalid(e)),
    }
}

/// Add what was purged and revoked since a backup, from the directory it was made from. That has to
/// know everything the backup knows, or it is not that Space's latest state either.
fn take_records(records: &Path, manifest: &Manifest, stage: &Path) -> Result<(), SeiError> {
    if !records.join(identity::FILE).is_file()
        || identity::signing(records).map_err(failed)? != manifest.signing
    {
        return Err(refuse("the backup was not made from that directory"));
    }
    for part in ["purge", "revoked"] {
        let there = names(&records.join(part)).map_err(failed)?;
        let there: HashSet<_> = (there.into_iter())
            .filter(|name| name.ends_with(".json"))
            .collect();
        for name in names(&stage.join(part)).map_err(failed)? {
            let same = there.contains(&name)
                && fs::read(records.join(part).join(&name)).map_err(failed)?
                    == fs::read(stage.join(part).join(&name)).map_err(failed)?;
            if !same {
                return Err(refuse(
                    "that directory is older than the backup, so it cannot show what was purged \
                     or revoked later",
                ));
            }
        }
        if !there.is_empty() {
            sei_os::fs::home(&stage.join(part)).map_err(failed)?;
        }
        for name in there {
            fs::copy(records.join(part).join(&name), stage.join(part).join(&name))
                .map_err(failed)?;
        }
    }
    Ok(())
}

/// Whether the Space that was unpacked is the one the handoff speaks of, and whole.
fn check(pool: &StorePool, handoff: &Handoff) -> Result<(), SeiError> {
    let facts = pool.facts()?;
    if (facts.space_id.as_str(), facts.generation) != (&handoff.space_id, handoff.generation) {
        return Err(invalid("the package holds another Space than it says"));
    }
    pool.verify()?;
    pool.objects()?;
    Ok(())
}

/// Have everything in the database file itself, so that the file can be put in its place.
fn close(pool: StorePool, dir: &Path) -> Result<(), SeiError> {
    drop(pool);
    let log = fs::metadata(dir.join("sei.db-wal")).map_or(0, |meta| meta.len());
    if log > 0 {
        return Err(failed("the copied database was not closed; try again"));
    }
    // Windows flushes only what may be written.
    let db = fs::OpenOptions::new().write(true).open(dir.join(DB));
    db.and_then(|db| db.sync_all()).map_err(failed)
}

/// Tell the machine a Space left how that ended. Gives whether the Space goes on here.
pub fn complete(home: &Path, receipt: &str) -> Result<bool, SeiError> {
    let receipt: Signed = decode(RECEIPT_PREFIX, receipt).map_err(invalid)?;
    let request = record::<Request>(home, HANDOFF)?;
    let request = request.ok_or_else(|| refuse("this Space is not on its way anywhere"))?;
    let receipt = Receipt::open(&receipt, &request.keys.signing)
        .ok()
        .filter(|receipt| receipt.transfer == request.transfer)
        .ok_or_else(|| refuse("that is not from the machine this Space was sent to"))?;
    let pool = open(home)?;
    if home.join(RETIRED).exists() {
        return Ok(false);
    }
    if receipt.accepted {
        let facts = pool.facts()?;
        let handoff = Handoff {
            kind: Kind::Move,
            space_id: facts.space_id,
            generation: facts.generation,
            to: Some(request),
            snapshot: String::new(),
        };
        let host = Host::open(home).map_err(failed)?;
        keep(home, RETIRED, &handoff.sign(&host.signing).map_err(failed)?)?;
        sei_store::sqlite::telemetry::Telemetry::erase(home)?;
        return Ok(false);
    }
    // As long as the request is there, a start would stop it again.
    pool.freeze(false)?;
    forget(home, HANDOFF)?;
    Ok(true)
}

/// Make a code that can bring this Space back, in place of any earlier one. Only its public half
/// stays here, so whoever has the disk cannot use it.
pub fn recovery_code(home: &Path) -> Result<String, SeiError> {
    if !home.join(DB).is_file() {
        return Err(refuse("there is no Space in this directory"));
    }
    let signer = Signer::generate().map_err(failed)?;
    keep(home, RECOVERY, &BASE64.encode(&signer.public()))?;
    let code = data_encoding::BASE32_NOPAD.encode(&*signer.private());
    let groups: Vec<_> = (code.as_bytes().chunks(4))
        .map(String::from_utf8_lossy)
        .collect();
    Ok(groups.join("-"))
}

/// Go on with a Space whose keys or host can no longer be trusted, under new keys. Every device
/// has to be paired again. `home` must be the Space's own directory in its last state: whatever
/// is missing from it cannot be known here, so a copy is refused.
pub async fn recover(home: &Path, code: &str) -> Result<(), SeiError> {
    let code: String = (code.chars())
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let private = data_encoding::BASE32_NOPAD.decode(code.as_bytes()).ok();
    let private = private.and_then(|code| <[u8; 32]>::try_from(code).ok());
    let expected: Option<String> = record(home, RECOVERY)?;
    let expected = expected.ok_or_else(|| {
        refuse("no recovery code was ever made for this Space, so it cannot be recovered")
    })?;
    if private.map(|key| BASE64.encode(&Signer::from_private(&key).public())) != Some(expected) {
        return Err(error(
            ErrorCode::Unauthorized,
            "that is not this Space's recovery code",
        ));
    }
    let pool = open(home)?;
    if held(home, &pool)?.is_some() {
        return Err(refuse(
            "this is not the last state of the Space, or it went to another machine. What is \
             missing cannot be made up for, so it stays as it is",
        ));
    }
    pool.verify()?;
    pool.objects()?;
    // Turns that the lost host left running can no longer be asked about.
    pool.reconcile_sessions(&[]).await?;
    // Each takes along those that it let in.
    while let Some(device) = (pool.devices().await?.into_iter()).find(|d| d.revoked_at.is_none()) {
        pool.revoke_device(device.id, RevocationReason::Rotated)
            .await?;
    }
    pool.take_over()?;
    // What may go on by itself is for a person to say again, one by one.
    let key = format!("recovered {}", jiff::Timestamp::now());
    (pool.stop(&StoreCaller::Host, &key, StopScope::Space)).await?;
    forget(home, MOVES)?;
    // They are made anew with the next invitation. The certificate for the official relay names one.
    forget(home, crate::daemon::CERTIFICATE)?;
    forget(home, identity::BEFORE)?;
    forget(home, identity::FILE)?;
    forget(home, RECOVERY)?;
    // It is no reason to stop here. What cannot be read sends nothing.
    if let Err(e) = crate::telemetry::recovered(home) {
        crate::log!("sei: {}", e.message);
    }
    Ok(())
}

/// Whose request a text is, to compare by eye.
pub fn fingerprint(request: &str) -> Result<String, SeiError> {
    let request: Request = decode(REQUEST_PREFIX, request).map_err(invalid)?;
    let Keys { endpoint, signing } = request.keys;
    let hash = Sha256::digest(format!("{endpoint} {signing}"));
    Ok(HEXLOWER.encode(&hash[..8]))
}
