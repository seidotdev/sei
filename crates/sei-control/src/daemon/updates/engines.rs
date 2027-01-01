//! The copies of harnesses that Sei keeps for work in its sandboxes. What runs there can read such a
//! copy and never write it, so nothing changes one but this. A copy that is the user's own is left alone.
use super::*;
use crate::daemon::harnesses::{Brought, carries, trial};
use crate::update::{Copy, Engine, Failed, Managed, Version};
use sei_store::PluginStore;
use sei_worker::{harness::installer, sandbox::Sandbox};
use std::fs;
use std::path::Component;

const FOLDER: &str = "harnesses";
/// So a sandbox shows all that is in a copy, and nothing beside it.
const INSIDE: &str = "node_modules";
/// What is unpacked is never more.
const LARGEST: u64 = 4 << 30;
const MOST: usize = 100_000;

fn folder(home: &Path, build: &str) -> PathBuf {
    home.join(FOLDER).join(build)
}

fn program(home: &Path, build: &str, copy: &Copy) -> PathBuf {
    folder(home, build).join(INSIDE).join(&copy.program)
}

/// Only names, one below the other.
fn below(path: &Path) -> bool {
    path.components()
        .all(|part| matches!(part, Component::Normal(_)))
        && path.file_name().is_some()
}

/// Stands for the names and all bytes of what is in `folder`.
fn contents(folder: &Path) -> io::Result<String> {
    let (mut left, mut files) = (vec![folder.to_owned()], Vec::new());
    while let Some(at) = left.pop() {
        for one in fs::read_dir(&at)? {
            let one = one?;
            match one.file_type()? {
                kind if kind.is_dir() => left.push(one.path()),
                kind if kind.is_file() => files.push(one.path()),
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
    }
    files.sort();
    let mut all = Sha256::new();
    for file in files {
        let name = file.strip_prefix(folder).map_err(io::Error::other)?;
        let mut one = Sha256::new();
        io::copy(&mut fs::File::open(&file)?, &mut one)?;
        all.update(name.as_os_str().as_encoded_bytes());
        all.update([0]);
        all.update(one.finalize());
    }
    Ok(data_encoding::HEXLOWER.encode(&all.finalize()))
}

/// Whether the copy still is what was unpacked. All of it is read only when something about its
/// files is not as it was the last time.
async fn intact(updates: &Arc<Updates>, build: &str, copy: &Copy) -> Result<bool, String> {
    let known = updates.sound.lock().unwrap().get(build).cloned();
    let (home, own, copy) = (updates.home.clone(), build.to_owned(), copy.clone());
    let looked = tokio::task::spawn_blocking(move || {
        let (at, all) = (program(&home, &own, &copy), folder(&home, &own));
        let real = at.canonicalize()?;
        if !real.starts_with(home.canonicalize()?.join(FOLDER).join(&own)) {
            return Ok(None);
        }
        let print = Sandbox::print(&home, &at)?;
        let same = known.as_ref() == Some(&print)
            || contents(&all.join(INSIDE))? == copy.sum && Sandbox::print(&home, &at)? == print;
        Ok::<_, io::Error>(same.then_some(print))
    });
    let print = match looked.await.map_err(|e| e.to_string())? {
        Ok(print) => print,
        Err(e) if [io::ErrorKind::NotFound, io::ErrorKind::InvalidData].contains(&e.kind()) => None,
        Err(e) => return Err(format!("the copy of it that Sei keeps cannot be read: {e}")),
    };
    let sound = print.is_some();
    let mut all = updates.sound.lock().unwrap();
    match print {
        Some(print) => all.insert(build.to_owned(), print),
        None => all.remove(build),
    };
    Ok(sound)
}

fn named<'a>(state: &'a State, harness: &str) -> Option<(&'a str, &'a Engine)> {
    let of = state.offers.iter().filter(|e| e.harness == harness);
    let best = of.max_by_key(|e| Version::read(&e.version))?;
    Some((&best.version, best))
}

/// Which copy a turn in a sandbox begins with, or None for what the user installed. A conversation
/// stays with what it began with until the newer one was seen to go on with such a conversation.
pub(in crate::daemon) async fn choose(
    shared: &Shared,
    name: &str,
    brought: &Brought,
) -> Result<Option<(String, PathBuf)>, String> {
    let updates = &shared.updates;
    let state = match updates.state() {
        Ok(state) => state,
        Err(_) if !matches!(brought.was, Some(Some(_))) => return Ok(None),
        Err(e) => return Err(e.message),
    };
    let none = Managed::default();
    let managed = state.engines.get(name).unwrap_or(&none);
    let current = managed.current.iter();
    let order: Vec<&String> = match (&brought.with, &brought.was) {
        (Some(with), _) => vec![with],
        (None, Some(None)) => return Ok(None),
        (None, Some(Some(was))) if managed.follows.contains(was) => current.chain([was]).collect(),
        (None, Some(Some(was))) => vec![was],
        (None, None) if managed.on => current.chain(&managed.before).collect(),
        (None, None) => return Ok(None),
    };
    for build in order {
        let Some(copy) = managed
            .copies
            .get(build)
            .filter(|_| !state.withdrawn(build))
        else {
            continue;
        };
        if intact(updates, build, copy).await? {
            return Ok(Some((build.clone(), program(&updates.home, build, copy))));
        }
        let (home, own) = (updates.home.clone(), build.clone());
        let aside = tokio::task::spawn_blocking(move || {
            let (at, to) = (folder(&home, &own), home.join(FOLDER).join("changed"));
            match fs::remove_dir_all(&to) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            match fs::rename(at, to) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        });
        let text = format!(
            "The copy of {name} {} that Sei keeps was changed by something other than Sei. It is not \
             used any more, and is in {} for you to look at.",
            copy.version,
            updates.home.join(FOLDER).join("changed").display()
        );
        aside
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{text} It is still in place: {e}"))?;
        let kept = updates.change(|state| {
            let managed = state.engines.entry(name.into()).or_default();
            managed.copies.remove(build);
            if managed.current.as_ref() == Some(build) {
                managed.current = managed.before.take();
                managed.follows.clear();
                managed.stays.clear();
            }
            managed.changed = Some(text);
        });
        kept.map_err(|e| e.message)?;
    }
    match (&brought.with, &brought.was) {
        (Some(_), _) => Err(format!(
            "the copy of {name} to try is not there as it was signed"
        )),
        (_, Some(Some(was))) if state.withdrawn(was) => Err(format!(
            "the copy of {name} that this conversation goes on with was withdrawn, and no other was \
             seen to go on with it. What was said stays; begin a new conversation for more work"
        )),
        (_, Some(Some(was))) => {
            let wants = updates.change(|state| {
                let managed = state.engines.entry(name.into()).or_default();
                managed.wants.insert(was.clone());
            });
            wants.map_err(|e| e.message)?;
            Err(format!(
                "the copy of {name} that this conversation goes on with is not there any more, and no \
                 other was seen to go on with it. `sei provider manage {name}` gets it again if it still \
                 is to be had. What was said stays; a new conversation can begin at once"
            ))
        }
        _ => Ok(None),
    }
}

struct Summed<'a, R>(R, &'a mut Sha256);

impl<R: io::Read> io::Read for Summed<'_, R> {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(to)?;
        self.1.update(&to[..n]);
        Ok(n)
    }
}

/// Unpack what was signed, and nothing that would be outside of its folder. No script of it runs.
fn unpack(home: &Path, part: &Path, engine: &Engine) -> io::Result<Copy> {
    let no = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_owned());
    let copy = |sum| Copy {
        version: engine.version.clone(),
        program: engine.program.clone(),
        sum,
    };
    if !below(Path::new(&engine.program)) {
        return Err(no("it does not say which program is in it"));
    }
    let all = home.join(FOLDER);
    sei_os::fs::folder(&all)?;
    let new = all.join("new");
    match fs::remove_dir_all(&new) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let inside = new.join(INSIDE);
    fs::create_dir_all(&inside)?;
    let mut sum = Sha256::new();
    let read = Summed(fs::File::open(part)?, &mut sum);
    let packed = flate2::read::GzDecoder::new(io::BufReader::new(read));
    let mut packed = tar::Archive::new(packed);
    let (mut size, mut count) = (0u64, 0);
    for one in packed.entries()? {
        let mut one = one?;
        let path = one.path()?.into_owned();
        count += 1;
        size = size.saturating_add(one.size());
        if count > MOST || size > LARGEST {
            return Err(no("there is too much in it"));
        }
        let kind = one.header().entry_type();
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() || !below(&path) {
            return Err(no(
                "there is something in it that is no file in a folder of its own",
            ));
        }
        let at = inside.join(&path);
        fs::create_dir_all(at.parent().unwrap_or(&inside))?;
        let mut how = fs::OpenOptions::new();
        how.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let runs = one.header().mode()? & 0o111 != 0;
            how.mode(if runs { 0o755 } else { 0o644 });
        }
        let mut to = how.open(&at)?;
        io::copy(&mut one, &mut to)?;
        to.sync_all()?;
    }
    // Of the bytes that were unpacked, and not of what the file was before or is after.
    io::copy(&mut packed.into_inner().into_inner(), &mut io::sink())?;
    if data_encoding::HEXLOWER.encode(&sum.finalize()) != engine.build {
        return Err(no("it is not what was signed"));
    }
    if !inside.join(&engine.program).symlink_metadata()?.is_file() {
        return Err(no("the program is not in it"));
    }
    let made = copy(contents(&inside)?);
    let to = folder(home, &engine.build);
    match fs::remove_dir_all(&to) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs::rename(new, to)?;
    Ok(made)
}

async fn bring(updates: &Arc<Updates>, engine: &Engine) -> Result<(), String> {
    let (at, _) = updates.from.as_ref().ok_or("there is nowhere to get it")?;
    let url = match &engine.url {
        Some(url) => url.clone(),
        None => (at.join(&format!("targets/{}.{}", engine.build, engine.name)))
            .map_err(|e| e.to_string())?,
    };
    let what = format!("{} {}", engine.harness, engine.version);
    let part = fetch(updates, &what, &engine.build, engine.size, Source::At(url)).await?;
    let (home, engine, from) = (updates.home.clone(), engine.clone(), part.clone());
    let build = engine.build.clone();
    let harness = engine.harness.clone();
    let copy = tokio::task::spawn_blocking(move || unpack(&home, &from, &engine));
    let copy = copy.await.map_err(|e| e.to_string())?;
    let _ = tokio::fs::remove_file(&part).await;
    let copy = copy.map_err(|e| format!("it could not be unpacked: {e}"))?;
    let kept = updates.change(|state| {
        let managed = state.engines.entry(harness).or_default();
        managed.wants.remove(&build);
        managed.failed = None;
        managed.copies.insert(build, copy);
    });
    kept.map_err(|e| e.message)
}

/// One after the other: get the newest, try it, have new conversations begin with it, and see whether
/// it goes on with the older ones. The caller has `busy`. `asked`: a person waits for it.
async fn step(shared: &Shared, name: &str, asked: bool) -> Result<(), String> {
    let updates = &shared.updates;
    let text = |e: SeiError| e.message;
    let state = updates.state().map_err(text)?;
    let managed = state.engines.get(name).cloned().unwrap_or_default();
    let rests = managed.failed.as_ref().is_some_and(|failed| {
        let wait = updates.paced(HOUR << failed.times.min(update::TRIES));
        (0..wait).contains(&(now_ms() - failed.last_ms))
    });
    if rests && !asked {
        return Ok(());
    }
    let version = |build: &String| {
        managed
            .copies
            .get(build)
            .and_then(|c| Version::read(&c.version))
    };
    let now = managed
        .current
        .as_ref()
        .filter(|b| !state.withdrawn(b))
        .and_then(version);
    let newest = named(&state, name).map(|(_, e)| e).filter(|e| {
        managed.on
            && state.offered(&e.build)
            && !managed.bad.contains_key(&e.build)
            && now < Version::read(&e.version)
    });
    let again =
        (state.offers.iter()).filter(|e| e.harness == name && managed.wants.contains(&e.build));
    let again = again.filter(|e| state.offered(&e.build));
    let lacks: Vec<_> = (again.chain(newest))
        .filter(|e| !managed.copies.contains_key(&e.build))
        .collect();
    let may = asked || updates.policy(&state) == Policy::Auto;
    if !lacks.is_empty() && may && (asked || !metered(updates).await) {
        for engine in lacks {
            let mut halt = updates.halt.subscribe();
            tokio::select! {
                got = bring(updates, engine) => got?,
                _ = halt.changed() => return Err(HALTED.into()),
            }
        }
    }
    let there = |build: &str| {
        let state = updates.state().map_err(text)?;
        let copies = state
            .engines
            .get(name)
            .map(|m| m.copies.contains_key(build));
        Ok::<_, String>(copies == Some(true))
    };
    // What was signed can have run out while it came.
    if let Some(new) = newest
        && there(&new.build)?
        && updates.state().map_err(text)?.offered(&new.build)
    {
        let with = Brought::with(&new.build);
        let missing = trial(shared, name, &with).await.map_err(text)?;
        let kept = updates.change(|state| {
            let offered = state.offered(&new.build);
            let managed = state.engines.entry(name.into()).or_default();
            if missing.is_empty() && !offered {
                // It goes again below, and is brought anew when it is signed again.
            } else if missing.is_empty() {
                managed.before = managed.current.replace(new.build.clone());
                managed.follows.clear();
                managed.stays.clear();
            } else {
                managed.copies.remove(&new.build);
                managed.bad.insert(new.build.clone(), missing.join("; "));
            }
        });
        kept.map_err(text)?;
    }
    let used = shared.store.engines_used().await.map_err(text)?;
    let state = updates.state().map_err(text)?;
    let managed = state.engines.get(name).cloned().unwrap_or_default();
    let done = |b: &String| managed.follows.contains(b) || managed.stays.contains_key(b);
    let to_see = (used.iter()).filter(|b| managed.copies.contains_key(*b) && !done(b));
    if let Some(current) = managed.current.as_ref().filter(|b| !state.withdrawn(b)) {
        for old in to_see.filter(|b| *b != current && !state.withdrawn(b)) {
            let (from, to) = (Brought::with(old), Brought::with(current));
            let why = carries(shared, name, &from, &to).await.map_err(text)?;
            let kept = updates.change(|state| {
                let managed = state.engines.entry(name.into()).or_default();
                match why {
                    None => drop(managed.follows.insert(old.clone())),
                    Some(why) => drop(managed.stays.insert(old.clone(), why)),
                }
            });
            kept.map_err(text)?;
        }
    }
    sweep(updates, name, &used).await
}

/// Remove what no conversation goes on with and nothing goes back to.
async fn sweep(updates: &Arc<Updates>, name: &str, used: &[String]) -> Result<(), String> {
    let kept = updates.change(|state| {
        let managed = state.engines.entry(name.into()).or_default();
        let stays = [managed.current.clone(), managed.before.clone()];
        (managed.copies).retain(|b, _| used.contains(b) || stays.contains(&Some(b.clone())));
        let all = state.engines.values().flat_map(|m| m.copies.keys());
        all.cloned().collect::<Vec<_>>()
    });
    let (kept, home) = (kept.map_err(|e| e.message)?, updates.home.clone());
    let swept = tokio::task::spawn_blocking(move || {
        for one in fs::read_dir(home.join(FOLDER)).into_iter().flatten() {
            let one = one?;
            let name = one.file_name().to_string_lossy().into_owned();
            if name != "changed" && !kept.contains(&name) {
                fs::remove_dir_all(one.path())?;
            }
        }
        Ok::<_, io::Error>(())
    });
    let swept = swept.await.map_err(|e| e.to_string())?;
    swept.map_err(|e| format!("a copy of a harness was left: {e}"))
}

/// Do one harness, and write down why it did not go on.
async fn tried(shared: &Shared, name: &str, asked: bool) -> Result<(), SeiError> {
    let went = step(shared, name, asked).await;
    if let Some(going) = &mut *shared.updates.going.lock().unwrap() {
        going.ended = true;
        going.why = went.as_ref().err().cloned();
    }
    let Err(why) = went else {
        return Ok(());
    };
    shared.updates.change(|state| {
        let managed = state.engines.entry(name.into()).or_default();
        let failed = managed.failed.get_or_insert_with(Failed::default);
        failed.times += 1;
        failed.last_ms = now_ms();
        failed.why.clone_from(&why);
    })?;
    Err(no(format!("{name}: {why}")))
}

pub(super) async fn drive(shared: &Arc<Shared>) -> Result<(), SeiError> {
    let updates = &shared.updates;
    let state = updates.state()?;
    let serves = shared.life.lock().unwrap().phase == Phase::Serving;
    if state.engines.is_empty() || !serves || cfg!(windows) {
        return Ok(());
    }
    let Ok(_busy) = updates.busy.try_lock() else {
        return Ok(());
    };
    for name in state.engines.keys() {
        tried(shared, name, false).await?;
    }
    Ok(())
}

/// Have Sei keep a copy of a harness for its sandboxes, or no longer begin conversations with one.
pub(in crate::daemon) async fn manage(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let harness = params["name"].as_str().unwrap_or_default();
    let harness = installer::named(harness)?;
    let (name, updates) = (harness.name, &shared.updates);
    if params["stop"] == true {
        updates.change(|state| {
            if let Some(managed) = state.engines.get_mut(name) {
                managed.on = false;
            }
        })?;
        return Ok(about(&updates.state()?, name));
    }
    if cfg!(windows) {
        return Err(no(
            "Sei keeps a copy only for its own sandboxes, and there are none on Windows itself",
        ));
    }
    may_ask(updates, None)?;
    let _busy = alone(updates).await?;
    look(updates, None).await?;
    let state = updates.state()?;
    let newest = named(&state, name).map(|(version, _)| version).ok_or_else(|| {
        no(format!(
            "there is no {name} for {} that the makers of Sei signed as one it may keep; what you \
             installed is used as before",
            update::platform()
        ))
    })?;
    if let Some(why) = harness.refuses(newest) {
        return Err(no(why));
    }
    updates.change(|state| {
        let managed = state.engines.entry(name.into()).or_default();
        managed.on = true;
        // Whoever asks again wants it tried again, and has seen what is wrong.
        managed.bad.clear();
        managed.stays.clear();
        (managed.failed, managed.changed) = (None, None);
    })?;
    tried(shared, name, true).await?;
    Ok(about(&updates.state()?, name))
}

/// What is said of the copies of one harness. Null: Sei keeps none.
fn about(state: &State, name: &str) -> Value {
    let Some(managed) = state.engines.get(name) else {
        return Value::Null;
    };
    let version = |build: &Option<String>| {
        let copy = managed.copies.get(build.as_ref()?)?;
        Some(copy.version.clone())
    };
    let newer = named(state, name).filter(|(_, e)| !managed.copies.contains_key(&e.build));
    let bad = newer.and_then(|(_, e)| managed.bad.get(&e.build));
    json!({ "on": managed.on, "version": version(&managed.current), "before": version(&managed.before),
        "newest": newer.map(|(version, _)| version), "newest_lacks": bad,
        "why": managed.failed.as_ref().map(|failed| &failed.why), "changed": managed.changed,
        "stay_behind": managed.stays.values().collect::<Vec<_>>() })
}

/// Say with each harness what Sei keeps of it.
pub(in crate::daemon) fn along(shared: &View, listed: &mut Value) {
    let Ok(state) = shared.updates.state() else {
        return;
    };
    for view in listed["providers"].as_array_mut().into_iter().flatten() {
        let name = view["name"].as_str().unwrap_or_default();
        view["kept"] = about(&state, name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(entries: &[(&str, tar::EntryType)]) -> Vec<u8> {
        let to = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut all = tar::Builder::new(to);
        for (name, kind) in entries {
            let mut head = tar::Header::new_gnu();
            // As somebody would write it who means harm.
            head.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
            head.set_entry_type(*kind);
            head.set_mode(0o755);
            head.set_size(if kind.is_file() { 2 } else { 0 });
            if kind.is_symlink() {
                head.set_link_name("/etc/passwd").unwrap();
            }
            head.set_cksum();
            all.append(&head, if kind.is_file() { &b"hi"[..] } else { b"" })
                .unwrap();
        }
        all.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn what_is_unpacked_stays_in_its_folder_and_every_change_shows() {
        use tar::EntryType::{Regular, Symlink};
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let engine = |build: &str, program: &str| Engine {
            harness: "codex".into(),
            build: build.into(),
            name: "codex.tgz".into(),
            size: 1,
            version: "1.2.3".into(),
            channel: update::Channel::Stable,
            url: None,
            program: program.into(),
        };
        let part = home.join("part");
        let unpacks = |entries: &[_], program: &str| {
            let bytes = packed(entries);
            fs::write(&part, &bytes).unwrap();
            let build = data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes));
            unpack(home, &part, &engine(&build, program)).map(|copy| (copy, build))
        };
        for bad in [
            &[("p/run", Regular), ("../../out", Regular)][..],
            &[("p/run", Regular), ("/tmp/sei-out", Regular)],
            &[("p/run", Regular), ("p/more", Symlink)],
            &[("p/run", Regular), ("p/run", Regular)],
            &[("p/other", Regular)],
        ] {
            assert!(unpacks(bad, "p/run").is_err());
        }
        // It would be found there, by a way that leads out first.
        assert!(unpacks(&[("p/run", Regular)], "../node_modules/p/run").is_err());
        // Nor what is other bytes than those that were signed.
        fs::write(&part, packed(&[("p/run", Regular)])).unwrap();
        let other = data_encoding::HEXLOWER.encode(&Sha256::digest("other"));
        assert!(unpack(home, &part, &engine(&other, "p/run")).is_err());
        let there = fs::read_dir(home.join(FOLDER)).unwrap();
        assert!(!home.join("out").exists());
        assert!(
            there
                .into_iter()
                .all(|one| one.unwrap().file_name() == "new")
        );

        let (copy, build) = unpacks(&[("p/run", Regular), ("p/lib", Regular)], "p/run").unwrap();
        let inside = folder(home, &build).join(INSIDE);
        assert_eq!(contents(&inside).unwrap(), copy.sum);
        fs::write(inside.join("p/lib"), "ho").unwrap();
        assert_ne!(contents(&inside).unwrap(), copy.sum);
        fs::write(inside.join("p/lib"), "hi").unwrap();
        assert_eq!(contents(&inside).unwrap(), copy.sum);
        fs::write(inside.join("p/more"), "").unwrap();
        assert_ne!(contents(&inside).unwrap(), copy.sum);
    }
}
