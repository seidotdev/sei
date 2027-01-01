//! Which of several `sei` programs on one machine opens a Space.
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

const OWN: &str = env!("CARGO_BIN_EXE_sei");

struct Here {
    dir: tempfile::TempDir,
    /// Another build: other bytes, which do the same.
    new: PathBuf,
}

impl Here {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let new = dir.path().join("new/sei");
        fs::create_dir(new.parent().unwrap()).unwrap();
        other(&new);
        let new = sei_os::fs::full(&new).unwrap();
        Self { dir, new }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn run(&self, program: impl AsRef<std::ffi::OsStr>, space: &str, args: &[&str]) -> Output {
        let mut command = Command::new(program);
        command.arg("--home").arg(self.at(space)).args(args);
        command
            .env("HOME", self.dir.path())
            .env("USERPROFILE", self.dir.path());
        command.stdin(std::process::Stdio::null()).output().unwrap()
    }

    fn done(&self, program: impl AsRef<std::ffi::OsStr>, space: &str, args: &[&str]) -> String {
        let out = self.run(program, space, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn refused(&self, program: impl AsRef<std::ffi::OsStr>, space: &str, args: &[&str]) -> String {
        let out = self.run(program, space, args);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stderr).unwrap()
    }

    /// Starts the daemon with `program`, and says which one runs then.
    fn started(&self, program: impl AsRef<std::ffi::OsStr>, space: &str) -> PathBuf {
        self.done(&program, space, &["daemon", "start"]);
        self.running(program, space)
    }

    fn running(&self, program: impl AsRef<std::ffi::OsStr>, space: &str) -> PathBuf {
        let said = self.done(program, space, &["daemon", "status"]);
        let status = said.lines().next().unwrap().split_once(": ").unwrap().1;
        let status: Value = serde_json::from_str(status).unwrap();
        PathBuf::from(status["program"]["path"].as_str().unwrap())
    }

    fn stop(&self, space: &str) {
        self.done(OWN, space, &["daemon", "stop"]);
        let deadline = Instant::now() + Duration::from_secs(20);
        let lock = fs::File::open(self.at(space).join("sei.lock")).unwrap();
        while lock.try_lock().is_err() {
            assert!(Instant::now() < deadline, "it still runs");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn files(&self, space: &str) -> Vec<(PathBuf, Vec<u8>)> {
        let mut all = Vec::new();
        for name in ["sei.db", "sei.db-wal", "program.json"] {
            let file = self.at(space).join(name);
            all.extend(fs::read(&file).map(|bytes| (file, bytes)));
        }
        all
    }

    fn record(&self, space: &str, change: impl FnOnce(&mut Value)) {
        let file = self.at(space).join("program.json");
        let mut record = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        change(&mut record);
        fs::write(file, record.to_string()).unwrap();
    }
}

const NAME: &str = if cfg!(windows) { "sei.exe" } else { "sei" };

fn other(at: &Path) {
    // Windows holds on to a program for a moment after it ran.
    let until = Instant::now() + Duration::from_secs(10);
    while let Err(e) = fs::copy(OWN, at) {
        assert!(cfg!(windows) && Instant::now() < until, "{e}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let file = fs::OpenOptions::new().append(true).open(at).unwrap();
    std::io::Write::write_all(&mut &file, b"another build").unwrap();
}

fn own() -> PathBuf {
    sei_os::fs::full(Path::new(OWN)).unwrap()
}

#[test]
fn each_space_goes_on_with_its_own_program_until_a_person_changes_that() {
    let here = Here::new();
    for space in ["a", "b"] {
        assert_eq!(here.started(OWN, space), own());
    }
    here.stop("b");
    // One of them moves on, under its running daemon.
    here.done(&here.new, "a", &["daemon", "upgrade"]);
    assert_eq!(here.running(OWN, "a"), here.new);
    let record = fs::read_to_string(here.at("a/program.json")).unwrap();
    let last: Value = serde_json::from_str(&record).unwrap();
    assert_eq!(last["was"]["file"], json!(own()));
    assert_eq!(last["next"], Value::Null);
    here.stop("a");
    // Whichever is called starts the one of the Space.
    assert_eq!(here.started(OWN, "a"), here.new);
    here.stop("a");
    let before = here.files("b");
    for args in [
        &["daemon", "run"][..],
        &["daemon", "run", "--explicit"],
        &["daemon", "run", "--replaces", "01MB4PFFDVPCBKE21SGCP555WN"],
    ] {
        let said = here.refused(&here.new, "b", args);
        assert!(said.contains("does not open it"), "{said}");
        // Of the other Space it says nothing.
        assert!(!said.contains(here.at("a").to_str().unwrap()), "{said}");
    }
    assert_eq!(here.files("b"), before);
    assert_eq!(here.started(&here.new, "b"), own());
    // What let one take over counts once.
    here.stop("b");
    here.record("b", |record| {
        record["next"] =
            json!({ "file": here.new, "version": "9.0.0", "launch": 1, "replaces": "L1" });
    });
    let before = here.files("b");
    let said = here.refused(&here.new, "b", &["daemon", "run", "--replaces", "L2"]);
    assert!(said.contains("does not open it"), "{said}");
    here.refused(&here.new, "b", &["daemon", "run"]);
    assert_eq!(here.files("b"), before);
    assert_eq!(here.started(OWN, "b"), own());
    assert!(
        !fs::read_to_string(here.at("b/program.json"))
            .unwrap()
            .contains("L1")
    );
    // Without a daemon, too, it takes a person to change it, and they can go back.
    here.stop("b");
    here.done(&here.new, "b", &["daemon", "upgrade"]);
    assert_eq!(here.started(OWN, "b"), here.new);
    here.done(OWN, "b", &["daemon", "upgrade"]);
    assert_eq!(here.running(&here.new, "b"), own());
    here.stop("b");
    // An installer puts the next version in the same place, and the Space goes on with it.
    here.done(&here.new, "b", &["daemon", "upgrade"]);
    fs::remove_file(&here.new).unwrap();
    other(&here.new);
    assert_eq!(here.started(&here.new, "b"), here.new);
    here.stop("b");
}

#[test]
fn what_is_not_known_for_sure_opens_nothing() {
    let here = Here::new();
    assert_eq!(here.started(OWN, "a"), own());
    here.stop("a");
    let file = here.at("a/program.json");
    let good = fs::read(&file).unwrap();
    let refused = |why: &str| {
        let before = here.files("a");
        for program in [Path::new(OWN), &here.new] {
            for args in [
                &["agents"][..],
                &["daemon", "run"],
                &["space", "export", "x"],
            ] {
                let said = here.refused(program, "a", args);
                assert!(said.contains(why) || args[0] == "space", "{args:?}: {said}");
            }
        }
        assert_eq!(here.files("a"), before);
    };
    fs::remove_file(&file).unwrap();
    refused("is gone, so it is not known");
    fs::write(&file, &good[..good.len() / 2]).unwrap();
    refused("cannot be read");
    // While a daemon has the Space, what it writes can look like that. Whoever started another one waits.
    let lock = fs::File::open(here.at("a/sei.lock")).unwrap();
    lock.lock().unwrap();
    let second = here.run(OWN, "a", &["daemon", "run"]);
    assert_eq!(second.status.code(), Some(75), "{second:?}");
    drop(lock);
    // A person says which one, and that is enough.
    here.done(OWN, "a", &["daemon", "upgrade"]);
    assert_eq!(here.started(&here.new, "a"), own());
    here.stop("a");
    // The program of the Space was removed, or takes other arguments than this one knows.
    here.record("a", |record| record["file"] = json!(here.at("gone/sei")));
    let said = here.refused(OWN, "a", &["agents"]);
    assert!(said.contains("which is gone or was changed"), "{said}");
    here.record("a", |record| {
        record["file"] = json!(here.new);
        record["launch"] = json!(2);
    });
    let said = here.refused(OWN, "a", &["agents"]);
    assert!(said.contains("which this one cannot start"), "{said}");
    // The new one changed the database, and ended before it had written down that it opened it.
    here.record("a", |record| {
        let next = json!({ "file": here.new, "version": "9.0.0", "launch": 1, "replaces": "L1" });
        *record = json!({ "id": record["id"], "file": own(), "version": "0.1.0", "launch": 1,
            "database": 3, "next": next });
    });
    assert_eq!(here.started(OWN, "a"), here.new);
    here.stop("a");
    // What it had is gone. That is no new Space.
    let db = here.at("a/sei.db");
    for empty in [true, false] {
        for name in ["sei.db", "sei.db-wal", "sei.db-shm"] {
            let _ = fs::remove_file(here.at("a").join(name));
        }
        if empty {
            fs::write(&db, "").unwrap();
        }
        for program in [Path::new(OWN), &here.new] {
            for args in [&["agents"][..], &["daemon", "run"], &["daemon", "upgrade"]] {
                let said = here.refused(program, "a", args);
                assert!(said.contains("is gone or empty"), "{args:?}: {said}");
            }
        }
        assert_eq!(fs::read(&db).ok(), empty.then(Vec::new));
    }
}

#[test]
fn a_copy_of_ours_is_there_for_as_long_as_something_needs_it() {
    use sei_control::programs::{Program, add, tidy};
    let here = Here::new();
    let all = here.at(match cfg!(windows) {
        true => "AppData/Local/Sei/programs",
        false => ".local/share/sei/programs",
    });
    let kept = |from: &Path| {
        let made = add(&all, from, "9.0.0", 1, "mark").unwrap();
        let Program::Kept(digest) = made.program else {
            panic!("{made:?}");
        };
        all.join(digest)
    };
    let (one, two) = (kept(Path::new(OWN)), kept(&here.new));
    assert_eq!(kept(&here.new), two);
    let program = sei_os::fs::full(&one).unwrap().join(NAME);
    sei_link::local::prepare_home(&here.at("a")).unwrap();
    here.done(&program, "a", &["daemon", "upgrade"]);
    // It is not removed while it is being started.
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                tidy(&all).unwrap();
            }
        });
        assert_eq!(here.started(OWN, "a"), one.join(NAME));
        done.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    for copy in [&one, &two] {
        fs::remove_file(copy.join("chosen/mark")).unwrap();
    }
    // The Space that uses it is not named there.
    let marks: Vec<_> = fs::read_dir(one.join("chosen")).unwrap().collect();
    assert_eq!(marks.len(), 1);
    assert_eq!(fs::read(marks[0].as_ref().unwrap().path()).unwrap(), b"");
    tidy(&all).unwrap();
    assert!(one.exists() && !two.exists());
    // Its Space moves on twice, so nothing goes back to it. What runs from it still holds it.
    let held = Command::new(&program)
        .args([
            "--home".as_ref(),
            here.at("b").as_os_str(),
            "daemon".as_ref(),
            "run".as_ref(),
            "--explicit".as_ref(),
        ])
        .env("HOME", here.dir.path())
        .env("USERPROFILE", here.dir.path())
        .spawn();
    let mut held = held.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !here.at("b/program.json").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    here.done(OWN, "a", &["daemon", "upgrade"]);
    here.done(&here.new, "a", &["daemon", "upgrade"]);
    here.stop("a");
    for mark in fs::read_dir(one.join("chosen")).unwrap() {
        fs::remove_file(mark.unwrap().path()).unwrap();
    }
    tidy(&all).unwrap();
    assert!(one.exists());
    here.done(OWN, "b", &["daemon", "stop"]);
    held.wait().unwrap();
    // Whatever a removal left halfway goes with it.
    fs::create_dir(all.join(".gone-x")).unwrap();
    // Windows can hold a program for a moment after it ended. The next time gets it.
    let until = Instant::now() + Duration::from_secs(20);
    while one.exists() || all.join(".gone-x").exists() {
        assert!(Instant::now() < until);
        tidy(&all).unwrap();
        std::thread::sleep(Duration::from_millis(50));
    }
    // A copy that somebody changed is none.
    let changed = kept(&here.new);
    here.done(changed.join(NAME), "c", &["daemon", "start"]);
    here.stop("c");
    #[cfg(unix)]
    fs::set_permissions(
        changed.join(NAME),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    other(&changed.join(NAME));
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(changed.join(NAME))
        .unwrap();
    std::io::Write::write_all(&mut file, b"!").unwrap();
    drop(file);
    let said = here.refused(OWN, "c", &["agents"]);
    assert!(said.contains("which is gone or was changed"), "{said}");
    let said = here.refused(changed.join(NAME), "c", &["daemon", "run"]);
    assert!(said.contains("was changed after Sei kept it"), "{said}");
}
