//! How a Space hears of a newer version of Sei, gets it and takes it, and what a withdrawn one does.
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

#[path = "update/maker.rs"]
mod maker;
// A machine runs Sessions of others only in a sandbox.
#[cfg(unix)]
#[path = "update/workers.rs"]
mod workers;
use maker::*;
/// With what the makers sign.
#[path = "../examples/sign-updates.rs"]
mod sign_updates;

const OWN: &str = env!("CARGO_BIN_EXE_sei");
/// In the tests nothing waits longer, in milliseconds.
const PACE: &str = "400";

struct Here {
    dir: tempfile::TempDir,
    maker: Maker,
    /// Another build: other bytes, which do the same.
    new: Vec<u8>,
    metered: bool,
    /// Where which build ends as one that fails.
    crash: Option<String>,
}

impl Drop for Here {
    fn drop(&mut self) {
        let _ = self.run(OWN, &["daemon", "stop"]);
    }
}

impl Here {
    fn new() -> Self {
        let mut new = fs::read(OWN).unwrap();
        new.extend(b"another build");
        Self {
            dir: tempfile::tempdir().unwrap(),
            maker: Maker::new(),
            new,
            metered: false,
            crash: None,
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn run(&self, program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Output {
        self.command(program, args).output().unwrap()
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Command {
        self.on(self.dir.path(), program, args)
    }

    /// On a machine that has its files in `dir`.
    fn on(&self, dir: &Path, program: impl AsRef<std::ffi::OsStr>, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command.arg("--home").arg(dir.join("space")).args(args);
        for agent in sei_link::local::AGENTS.iter().chain(&["CI"]) {
            command.env_remove(agent);
        }
        command
            .env("HOME", dir)
            .env("USERPROFILE", dir)
            // Nobody's account is used here, whatever this machine has.
            .env("SEI_CODEX_BIN", self.at("none"))
            .env("SEI_CLAUDE_BIN", self.at("none"))
            .env("SEI_TEST_LOOPBACK", "1")
            .env("SEI_TEST_UPDATES", &self.maker.url)
            .env(
                "SEI_TEST_UPDATES_ROOT",
                self.maker.dir.path().join("metadata/1.root.json"),
            )
            .env("SEI_TEST_UPDATES_PACE", PACE)
            .env("SEI_TEST_METERED", if self.metered { "1" } else { "0" });
        if let Some(crash) = &self.crash {
            command.env("SEI_TEST_CRASH", crash);
        }
        command.stdin(Stdio::null());
        command
    }

    #[track_caller]
    fn done(&self, args: &[&str]) -> String {
        let out = self.run(OWN, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    #[track_caller]
    fn refused(&self, args: &[&str], why: &str) {
        let out = self.run(OWN, args);
        let said = String::from_utf8(out.stderr).unwrap();
        assert!(
            !out.status.success() && said.contains(why),
            "{args:?}: {said}"
        );
        assert!(!said.contains('\u{1b}'), "{said}");
    }

    #[track_caller]
    fn status(&self) -> Value {
        serde_json::from_str(&self.done(&["update", "status", "--json"])).unwrap()
    }

    fn until(&self, what: &str, is: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            let status = self.status();
            if is(&status) {
                return status;
            }
            assert!(Instant::now() < deadline, "{what}: {status:#}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn stop(&self) {
        self.done(&["daemon", "stop"]);
        let deadline = Instant::now() + Duration::from_secs(20);
        let lock = fs::File::open(self.at("space/sei.lock")).unwrap();
        while lock.try_lock().is_err() {
            assert!(Instant::now() < deadline, "it still runs");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn running(&self) -> PathBuf {
        self.status()["program"]["path"].as_str().unwrap().into()
    }

    /// Where a copy of these bytes is when Sei keeps one.
    fn kept(&self, bytes: &[u8]) -> PathBuf {
        let all = self.at(match cfg!(windows) {
            true => "AppData/Local/Sei/programs",
            false => ".local/share/sei/programs",
        });
        all.join(sha(bytes))
            .join(if cfg!(windows) { "sei.exe" } else { "sei" })
    }

    /// Whether something serves the Space, without starting it.
    fn answers(&self) -> bool {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let space = self.at("space");
        let found = sei_link::local::connect(&space, false, None);
        matches!(runtime.block_on(found), Ok(Some(_)))
    }

    fn cards(&self) -> String {
        self.done(&["daemon", "status"])
    }
}

const TOLD: &str = "Sei looks once a day";

#[test]
fn it_looks_only_after_that_was_said_and_says_nothing_of_who_asks() {
    let here = Here::new();
    here.maker
        .says(&[release("9.0.0", b"a program", json!({}))], &[]);
    let quiet = |why: &str| {
        let before = here.maker.is().asked.len();
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(here.maker.is().asked.len(), before, "{why}");
    };
    // An agent is not who has to know, so nobody was told.
    let mut agent = Command::new(OWN);
    agent
        .arg("--home")
        .arg(here.at("space"))
        .args(["daemon", "start"]);
    for (name, value) in [
        ("HOME", here.dir.path().to_str().unwrap()),
        ("USERPROFILE", here.dir.path().to_str().unwrap()),
        ("SEI_TEST_LOOPBACK", "1"),
        ("SEI_TEST_UPDATES", &*here.maker.url),
        ("SEI_TEST_UPDATES_PACE", PACE),
        ("SEI_CLI_RUN", "a-run"),
    ] {
        agent.env(name, value);
    }
    agent.env(
        "SEI_TEST_UPDATES_ROOT",
        here.maker.dir.path().join("metadata/1.root.json"),
    );
    let out = agent.stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success() && !String::from_utf8(out.stderr).unwrap().contains(TOLD));
    quiet("nobody was told");
    // Whoever is told can say no at once.
    let out = here.run(OWN, &["update", "set", "off"]);
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(
        said.contains(TOLD) && said.contains("sei update set off"),
        "{said}"
    );
    let before = here.maker.is().asked.len();
    quiet("it is off");
    assert_eq!(before, 0);
    assert!(
        here.done(&["update", "status"])
            .contains("turned off for this Space")
    );

    here.done(&["update", "set", "remind"]);
    let is = here.until("the new version", |is| is["found"]["version"] == "9.0.0");
    assert_eq!((&is["ready"], &is["looks"]), (&Value::Null, &json!(true)));
    // It says so once, and gets nothing by itself.
    let told = |args: &[&str]| String::from_utf8(here.run(OWN, args).stderr).unwrap();
    let said = [told(&["agents"]), told(&["agents"])].concat();
    assert!(
        said.matches("Version 9.0.0 of Sei is there").count() <= 1,
        "{said}"
    );
    assert_eq!(here.maker.gets(), 0);
    for head in &here.maker.is().asked {
        let (first, rest) = head.split_once("\r\n").unwrap();
        assert!(first.starts_with("GET /sei/metadata/"), "{head}");
        let mut names: Vec<_> = rest
            .split("\r\n")
            .filter_map(|line| line.split_once(':'))
            .collect();
        names.sort();
        assert_eq!(names.len(), 2, "{head}");
        assert_eq!(names[1], ("user-agent", " sei"), "{head}");
        assert!(!head.contains(env!("CARGO_PKG_VERSION")), "{head}");
    }
    // A place that sends it elsewhere is not followed.
    here.maker.is().elsewhere = true;
    here.refused(&["update", "check"], "302");
    assert!(
        !here
            .maker
            .is()
            .asked
            .iter()
            .any(|head| head.contains("/other"))
    );
    here.maker.is().elsewhere = false;

    here.stop();
    here.done(&["daemon", "start", "--offline"]);
    quiet("it is offline");
    here.refused(&["update", "check"], "offline");
    here.refused(&["update", "get"], "offline");
}

#[test]
fn a_newer_one_is_checked_and_waits_until_somebody_approves_it() {
    let here = Here::new();
    here.done(&["daemon", "start"]);
    here.done(&["update", "set", "pin"]);
    let first = here.running();
    let new = |more: Value| release("9.0.0", &here.new, more);
    let kept = here.kept(&here.new);
    let all = [
        release("9.1.0", b"a preview", json!({ "channel": "preview" })),
        release("9.2.0", b"of another", json!({ "platform": "other" })),
        release("9.3.0", b"of another", json!({ "product": "other" })),
        release("9.4.0", b"no database", json!({ "database": 1 })),
        release("9.5.0", b"another launch", json!({ "launch": 2 })),
        release("0.1.0", b"an old one", json!({})),
        new(json!({ "rollout": 0 })),
    ];
    // Whoever may only withdraw releases nothing, and whoever releases withdraws nothing.
    let theirs = Target {
        name: "withdrawals/7".into(),
        ..release("9.9.0", b"theirs", json!({}))
    };
    let mut top = Vec::from(all);
    top.push(Target {
        name: "word".into(),
        ..word(1, &sha(&here.new), "withdrawn", json!([]))
    });
    here.maker.says(&top, &[theirs]);
    here.done(&["update", "check"]);
    // Not everybody gets it yet. Whoever asks does.
    assert_eq!(here.status()["found"], Value::Null);
    for (version, why) in [
        ("9.1.0", "it is a preview"),
        ("9.4.0", "cannot open the database"),
        ("9.5.0", "cannot start it"),
        ("0.1.0", "not newer"),
        ("9.2.0", "there is no version"),
        ("9.9.0", "there is no version"),
    ] {
        here.refused(&["update", "get", version], why);
    }
    // It breaks off, and the next time goes on from there.
    here.maker.is().breaks = Some(1000);
    here.refused(&["update", "get"], "");
    here.maker.is().breaks = None;
    let is = here.status();
    assert_eq!(
        (&is["ready"], is["failed"]["times"].as_u64()),
        (&Value::Null, None)
    );
    here.done(&["update", "get"]);
    let asked = here.maker.is().asked.clone();
    assert!(
        asked.iter().any(|one| one.contains("range: bytes=1000-")),
        "{asked:?}"
    );
    assert_eq!(here.status()["ready"]["version"], "9.0.0");
    assert_eq!(fs::read(&kept).unwrap(), here.new);
    assert_eq!(here.running(), first);

    let asks = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let link = sei_link::local::connect(&here.at("space"), false, None).await;
            let mut link = link.unwrap().unwrap();
            link.call_keyed("update.approve", json!({}), None).await
        })
    };
    // Only what was checked is approved: not when it was changed since, and not another one.
    for other in [false, true] {
        if other {
            let file = here.at("space/program.json");
            let mut record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            let ready = &mut record["ready"]["kept"];
            assert_eq!(*ready, *sha(&here.new));
            *ready = json!(sha(b"another"));
            fs::write(&file, record.to_string()).unwrap();
        } else {
            #[cfg(unix)]
            fs::set_permissions(&kept, std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .unwrap();
            let mut file = fs::OpenOptions::new().append(true).open(&kept).unwrap();
            std::io::Write::write_all(&mut file, b"!").unwrap();
        }
        let said = asks().unwrap_err().to_string();
        assert!(said.contains("was changed or is another one"), "{said}");
        here.done(&["update", "get"]);
        assert_eq!(fs::read(&kept).unwrap(), here.new);
    }

    // Being here is no permission.
    let takes = |why: &str| {
        let out = here.run(&kept, &["daemon", "upgrade"]);
        let said = String::from_utf8(out.stderr).unwrap();
        assert!(!out.status.success() && said.contains(why), "{why}: {said}");
        assert_eq!(here.running(), first);
    };
    takes("nobody approved it");
    let approve = || asks().unwrap();
    approve();
    here.done(&["update", "set", "remind"]);
    takes("nobody approved it");
    approve();
    let file = here.at("space/updates.json");
    let mut late: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    // The daemon writes this file too, each time that it looks.
    here.stop();
    late["approved"]["until_ms"] = json!(1);
    fs::write(&file, late.to_string()).unwrap();
    takes("too long ago");

    // It was withdrawn since, so nothing is left of it.
    let gone = word(2, &sha(&here.new), "withdrawn", json!([]));
    here.maker.says(&[new(json!({}))], &[gone]);
    here.refused(&["update", "apply"], "there is no newer version");
    assert!(here.status()["ready"].is_null() && !kept.exists());
    here.refused(&["update", "apply", "9.0.0"], "it was withdrawn");
    // What was said before does not come back, and a later word clears it.
    let word_ = |number, is| word(number, &sha(&here.new), is, json!([]));
    here.maker.says(&[new(json!({}))], &[word_(1, "cleared")]);
    here.refused(&["update", "apply", "9.0.0"], "it was withdrawn");
    let needs = json!({ "needs": ["to be signed by somebody else"] });
    here.maker.says(&[new(needs)], &[word_(3, "cleared")]);
    here.refused(&["update", "apply"], "somebody else");
    assert!(!kept.exists());
    // Nobody can tell whether that is still so.
    let (timestamp, at) = ("metadata/timestamp.json", here.maker.dir.path());
    let good = fs::read(at.join(timestamp)).unwrap();
    here.maker.says_for(-1, &[], &[]);
    here.refused(&["update", "apply", "--agree"], "xpired");
    here.maker.put(timestamp, &good[..good.len() - 9]);
    here.refused(&["update", "apply", "--agree"], "");
    here.maker.says(
        &[new(json!({ "needs": ["to be signed by somebody else"] }))],
        &[],
    );
    assert_eq!(here.running(), first);
    // It can be brought in a folder, and is checked all the same.
    here.stop();
    here.done(&["daemon", "start", "--offline"]);
    let asked = here.maker.is().asked.len();
    let from = at.to_str().unwrap();
    let name = format!("targets/{}.sei-9.0.0-{}", sha(&here.new), platform());
    let mut other = here.new.clone();
    other[0] ^= 1;
    here.maker.put(&name, &other);
    here.refused(
        &["update", "apply", "--agree", "--from", from],
        "not what was signed",
    );
    here.maker.put(&name, &here.new);
    let said = here.done(&["update", "apply", "--agree", "--from", from]);
    assert!(said.contains("now runs version"), "{said}");
    assert_eq!(here.running(), sei_os::fs::full(&kept).unwrap());
    assert_eq!(here.maker.is().asked.len(), asked);
    let is = here.status();
    assert_eq!(
        (&is["keeps_itself"], &is["ready"]),
        (&json!(true), &Value::Null)
    );
    // What was chosen before stays, although Sei keeps this one itself.
    assert_eq!(is["policy"], "remind");
}

#[test]
fn by_itself_it_only_brings_what_may_come_and_gives_up_on_what_does_not() {
    let mut here = Here::new();
    here.metered = true;
    here.done(&["daemon", "start"]);
    here.maker
        .says(&[release("9.0.0", b"the right one", json!({}))], &[]);
    here.done(&["update", "set", "auto"]);
    here.until("the new version", |is| is["found"]["version"] == "9.0.0");
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(here.maker.gets(), 0, "the network costs something");
    here.stop();
    here.metered = false;
    here.done(&["daemon", "start"]);
    let is = here.until("the copy", |is| is["ready"]["version"] == "9.0.0");
    assert_eq!(is["looks"], true);
    let kept = here.kept(b"the right one");
    assert!(kept.exists());
    assert_eq!(here.running(), sei_os::fs::full(Path::new(OWN)).unwrap());
    // It is not asked for again and again.
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(here.maker.gets(), 1);

    // While it waits, it is withdrawn.
    let gone = word(1, &sha(b"the right one"), "withdrawn", json!([]));
    let old = here.maker.dir.path().join(format!(
        "targets/{}.sei-9.0.1-{}",
        sha(b"bad one"),
        platform()
    ));
    here.maker
        .says(&[release("9.0.1", b"bad one", json!({}))], &[gone]);
    fs::write(old, b"BAD ONE").unwrap();
    let is = here.until("to give up", |is| is["failed"]["gave_up"] == true);
    assert!(is["ready"].is_null() && !kept.exists());
    assert_eq!(is["failed"]["times"], 5);
    let gets = here.maker.gets();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(here.maker.gets(), gets);

    // A preview comes to whoever wants that. Leaving it goes back to nothing older.
    here.done(&["update", "set", "pin"]);
    let preview = release(
        "9.1.0-preview.2",
        b"a preview",
        json!({ "channel": "preview" }),
    );
    here.maker.says(
        &[
            preview,
            release("9.1.0-preview.1", b"x", json!({ "channel": "preview" })),
        ],
        &[],
    );
    here.done(&["update", "set", "--channel", "preview"]);
    here.until("the preview", |is| {
        is["found"]["version"] == "9.1.0-preview.2"
    });
    here.done(&["update", "set", "--channel", "stable"]);
    assert_eq!(here.status()["found"], Value::Null);
    // It is urgent, and still nothing comes by itself. One time a person lets it through.
    let asks = json!({ "needs": ["more"] });
    here.maker.says(&[release("9.1.5", b"asks", asks)], &[]);
    here.until("one that asks for more", |is| {
        is["found"]["version"] == "9.1.5"
    });
    assert!(
        !here.cards().contains("asks for more"),
        "it was told to stay"
    );
    let urgent = json!({ "urgent": true, "rollout": 0 });
    here.maker.says(&[release("9.2.0", b"urgent", urgent)], &[]);
    here.until("the urgent one", |is| is["found"]["version"] == "9.2.0");
    assert!(here.cards().contains("cannot wait"), "{}", here.cards());
    assert_eq!(here.maker.gets(), gets);
    // It goes on when that command is gone, also where nothing else keeps the daemon.
    here.stop();
    here.maker.is().slow = true;
    let mut asks = here
        .command(OWN, &["update", "get"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    while here.maker.gets() == gets {
        std::thread::sleep(Duration::from_millis(20));
    }
    asks.kill().unwrap();
    asks.wait().unwrap();
    here.until("what was asked for", |is| is["ready"]["version"] == "9.2.0");
    assert_eq!(
        (here.maker.gets(), here.status()["policy"].as_str()),
        (gets + 1, Some("pin"))
    );
    // A pause says when it ends, and is over then.
    here.refused(&["update", "set", "pause"], "--days");
    here.done(&["update", "set", "remind"]);
    here.done(&["update", "set", "pause", "--days", "3"]);
    assert_eq!(here.status()["policy"], "pause");
    assert!(here.done(&["update", "status"]).contains("pause until"));
    here.stop();
    let file = here.at("space/updates.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    state["until_ms"] = json!(1);
    fs::write(&file, state.to_string()).unwrap();
    here.done(&["daemon", "start"]);
    assert_eq!(here.status()["policy"], "remind");
    // What cannot be read stops all of this, and somebody chooses anew.
    here.stop();
    fs::write(&file, "{").unwrap();
    here.done(&["daemon", "start"]);
    assert!(here.cards().contains("cannot be read"), "{}", here.cards());
    here.refused(&["update", "check"], "cannot be read");
    here.done(&["update", "set", "remind"]);
    here.done(&["update", "check"]);
    let unsafe_ = json!({ "least": "9.3.1" });
    here.maker.says(&[release("9.3.0", b"old", unsafe_)], &[]);
    here.refused(&["update", "get", "9.3.0"], "older than what is safe");
    // Nobody can lower that again.
    here.maker.says(&[release("9.3.0", b"old", json!({}))], &[]);
    here.refused(&["update", "get", "9.3.0"], "older than what is safe");
}

#[test]
fn a_withdrawn_one_begins_none_of_what_was_named_until_that_is_taken_back() {
    let here = Here::new();
    here.done(&["daemon", "start"]);
    here.done(&["update", "set", "pin"]);
    let own = sha(&fs::read(OWN).unwrap());
    let project = here.at("project");
    fs::create_dir(&project).unwrap();
    let made = here.done(&["project", "add", project.to_str().unwrap()]);
    let made: Value = serde_json::from_str(&made).unwrap();
    let project = made["project_id"].as_str().unwrap().to_owned();
    let runs = |with: &str| {
        let out = here.run(
            OWN,
            &["exec", "--harness", with, "--project", &project, "hello"],
        );
        assert!(!out.status.success());
        let said = String::from_utf8(out.stderr).unwrap();
        !said.contains("withdrawn because of how it runs")
    };
    let limits = json!([{ "run": "codex" }, { "run": "*" }, { "send": "everything" }, { "stop": "now" },
        { "send": "push" }]);
    here.maker.says(
        &[],
        &[
            word(1, &own, "withdrawn", json!([])),
            word(2, &sha(b"x"), "withdrawn", limits.clone()),
        ],
    );
    here.done(&["update", "check"]);
    // To be withdrawn alone stops nothing here.
    assert!(
        here.cards().contains("was withdrawn: it loses[31m things"),
        "{}",
        here.cards()
    );
    assert!(runs("codex") && runs("claude"));
    here.maker.says(&[], &[word(3, &own, "withdrawn", limits)]);
    here.done(&["update", "check"]);
    let named = |is: Value| {
        assert_eq!(
            is["withdrawn"]["limits"],
            json!([{ "run": "codex" }, { "send": "push" }])
        );
        assert_eq!(is["withdrawn"]["unclear"], true);
    };
    named(here.status());
    assert!(!runs("codex") && runs("claude"));
    // Neither time, nor being offline, nor somebody's choice ends that.
    here.done(&["update", "set", "off"]);
    here.stop();
    here.done(&["daemon", "start", "--offline"]);
    named(here.status());
    assert!(!runs("codex"));
    // Nor does it end when the rest of what is known here is lost.
    here.stop();
    let (file, against) = (
        here.at("space/updates.json"),
        here.at("space/withdrawn.json"),
    );
    let said = fs::read(&against).unwrap();
    fs::write(&file, "{").unwrap();
    here.done(&["daemon", "start", "--offline"]);
    assert!(!runs("codex") && runs("claude"));
    here.stop();
    fs::write(&against, "{").unwrap();
    here.done(&["daemon", "start", "--offline"]);
    let unknown = "what was withdrawn of Sei cannot be read";
    let begins = [
        "exec",
        "--harness",
        "claude",
        "--project",
        &project,
        "hello",
    ];
    here.refused(&begins, unknown);
    here.refused(&["update", "set", "pin"], unknown);
    fs::write(&against, said).unwrap();
    here.stop();
    here.done(&["daemon", "start"]);
    here.done(&["update", "set", "pin"]);
    named(here.status());
    here.maker.says(&[], &[word(2, &own, "cleared", json!([]))]);
    here.done(&["update", "check"]);
    assert!(!runs("codex"));
    here.maker.says(&[], &[word(4, &own, "cleared", json!([]))]);
    here.done(&["update", "check"]);
    assert!(runs("codex") && here.status()["withdrawn"].is_null());
    assert!(!here.cards().contains("was withdrawn"));

    // It writes no database any more, and still opens the one that it has.
    let db = rusqlite::Connection::open(here.at("space/sei.db")).unwrap();
    let format: i64 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    drop(db);
    here.maker.says(
        &[],
        &[word(5, &own, "withdrawn", json!([{ "write": format }]))],
    );
    here.done(&["update", "check"]);
    here.stop();
    here.done(&["daemon", "start"]);
    here.stop();
    let db = rusqlite::Connection::open(here.at("space/sei.db")).unwrap();
    db.pragma_update(None, "user_version", format - 1).unwrap();
    drop(db);
    fs::write(&file, "{").unwrap();
    here.refused(
        &["daemon", "run", "--explicit"],
        "because of the database that it writes",
    );
}

/// Wait for something that no command is asked about: each would start what is missing.
#[track_caller]
fn comes(what: &str, is: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while !is() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_new_one_takes_over_by_itself_and_what_was_chosen_stays() {
    let here = Here::new();
    here.done(&["daemon", "start"]);
    let was = here.running();
    here.done(&["update", "set", "auto"]);
    here.maker
        .says(&[release("9.0.0", &here.new, json!({}))], &[]);
    let kept = sei_os::fs::full(here.dir.path()).unwrap();
    here.until("the new version to serve", |is| {
        let runs = is["program"]["path"].as_str().unwrap_or_default();
        Path::new(runs).starts_with(&kept)
    });
    assert_ne!(here.running(), was);
    assert_eq!(
        here.running(),
        sei_os::fs::full(&here.kept(&here.new)).unwrap()
    );
    let is = here.status();
    assert_eq!(
        (&is["policy"], &is["ready"], &is["waits"], &is["failed"]),
        (&json!("auto"), &Value::Null, &Value::Null, &Value::Null)
    );
    // It stays without anybody, as the one before did.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(here.answers(), "it left with its last client");
    comes("the change to be over", || {
        !here.at("space/handover.json").exists()
    });
}

#[test]
fn one_that_does_not_start_gives_the_space_back_and_does_not_come_again() {
    for point in ["begun", "opened", "seen"] {
        let mut here = Here::new();
        let bad = sha(&here.new);
        here.crash = Some(format!("{point} {bad}"));
        here.done(&["daemon", "start"]);
        let was = here.running();
        here.maker
            .says(&[release("9.0.0", &here.new, json!({}))], &[]);
        here.done(&["update", "set", "auto"]);
        // Nobody asks for anything meanwhile: this comes back by itself.
        let file = here.at("space/updates.json");
        comes("to give it up", || {
            let state = fs::read(&file).unwrap_or_default();
            let state: Value = serde_json::from_slice(&state).unwrap_or_default();
            state["failed"][&bad]["dead"] == true
        });
        comes("the version before", || here.answers());
        assert_eq!(here.running(), was, "{point}");
        let is = here.status();
        assert_eq!(is["ready"], Value::Null, "{point}: {is:#}");
        assert!(!here.at("space/handover.json").exists());
        let gets = here.maker.gets();
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!((here.maker.gets(), here.running()), (gets, was));
    }
}

#[test]
fn where_neither_may_open_the_space_only_a_signed_one_mends_it() {
    let mut here = Here::new();
    let bad = sha(&here.new);
    here.crash = Some(format!("seen {bad}"));
    here.done(&["daemon", "start"]);
    let was = fs::read(OWN).unwrap();
    // The one that runs was withdrawn: nothing goes back to it.
    let gone = || word(1, &sha(&was), "withdrawn", json!([]));
    here.maker
        .says(&[release("9.0.0", &here.new, json!({}))], &[gone()]);
    here.done(&["update", "set", "auto"]);
    let stage = || {
        let record = fs::read(here.at("space/handover.json")).unwrap_or_default();
        let record: Value = serde_json::from_slice(&record).unwrap_or_default();
        record["stage"].as_str().unwrap_or_default().to_owned()
    };
    comes("neither to serve it", || stage() == "restricted");
    let before = fs::read(here.at("space/sei.db")).unwrap();
    here.refused(&["agents"], "it was withdrawn");
    here.refused(&["agents"], "sei update apply");
    // Nor with a daemon that something else starts.
    here.refused(&["daemon", "run"], "it was withdrawn");
    for copy in ["sei.db.before-upgrade", "sei.db.before-upgrade.new"] {
        assert!(!here.at("space").join(copy).exists());
    }
    // Whatever keeps it running is not told to try again, and it opens nothing.
    let mut kept = here
        .command(OWN, &["daemon", "start", "--hold"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(kept.try_wait().unwrap().is_none(), "it ended");
    assert_eq!(fs::read(here.at("space/sei.db")).unwrap(), before);
    assert_eq!(stage(), "restricted");
    // A signed one that works comes by itself, since that is what this Space does.
    let mut mends = fs::read(OWN).unwrap();
    mends.extend(b"one that works");
    let all = [
        release("9.0.0", &here.new, json!({})),
        release("9.0.1", &mends, json!({})),
    ];
    here.maker.says(&all, &[gone()]);
    comes("the one that works", || {
        !here.at("space/handover.json").exists()
    });
    let runs = here.running();
    let _ = kept.kill();
    let _ = kept.wait();
    assert_eq!(runs, sei_os::fs::full(&here.kept(&mends)).unwrap());
}

#[test]
fn a_change_that_nobody_can_tell_the_state_of_stops_everything_until_a_person_mends_it() {
    let here = Here::new();
    here.done(&["daemon", "start"]);
    here.stop();
    let file = here.at("space/handover.json");
    for bad in ["{", "{\"format\":99}", "{\"format\":1}"] {
        fs::write(&file, bad).unwrap();
        here.refused(&["agents"], "cannot be used");
        // Also whoever is started without anybody deciding what.
        let out = here.run(OWN, &["daemon", "run"]);
        assert!(!out.status.success(), "{bad}: {out:?}");
        assert_eq!(fs::read(&file).unwrap(), bad.as_bytes());
    }
    // One that is signed and here takes it over.
    here.maker
        .says(&[release("9.0.0", &here.new, json!({}))], &[]);
    let said = here.done(&["update", "apply", "--agree"]);
    assert!(said.contains("now runs version"), "{said}");
    assert_eq!(
        here.running(),
        sei_os::fs::full(&here.kept(&here.new)).unwrap()
    );
    assert!(!file.exists());
}

#[test]
fn what_the_makers_sign_with_their_own_tool_is_believed_and_no_key_does_more_than_its_part() {
    let mut here = Here::new();
    here.metered = true; // so that nothing is brought by itself
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let at = here.maker.dir.path().to_str().unwrap().to_owned();
    let signs = |args: &[&str]| {
        let done = runtime.block_on(sign_updates::run(args));
        done.map_err(|e| e.to_string())
    };
    let file = |name: &str, bytes: &[u8]| {
        fs::write(here.at(name), bytes).unwrap();
        here.at(name).to_str().unwrap().to_owned()
    };
    let maker = &here.maker;
    let release = file("release.key", &maker.release.1);
    let machine = file("machine.key", &maker.machine.1);
    let alarm = file("alarm.key", &maker.alarm.1);
    let public = maker.alarm.public()["keyval"]["public"].clone();
    let (one, two) = (b"the eighth".to_vec(), here.new.clone());
    file("sei-8.0.0", &one);
    file("sei-9.0.0", &two);
    let about = |version: &str| {
        json!({ "platform": platform(), "channel": "stable",
        "version": version, "launch": 1, "database": 9999 })
    };
    let says = |version: &str, tried: Value| {
        let target = json!({ "file": format!("sei-{version}"), "about": about(version) });
        let is = json!({ "targets": [target], "tried": tried });
        file("release.json", is.to_string().as_bytes())
    };

    let first = says("8.0.0", json!([]));
    let why = signs(&["release", &at, &first, &release]).unwrap_err();
    assert!(why.contains("nobody could withdraw it"), "{why}");
    let public = public.as_str().unwrap();
    assert!(signs(&["release", &at, &first, &alarm, public]).is_err());
    signs(&["release", &at, &first, &release, public]).unwrap();
    let why = signs(&["now", &at, &machine]).unwrap_err();
    assert!(why.contains("sign withdrawals first"), "{why}");
    let old = json!({ "build": sha(b"long gone"), "is": "withdrawn", "why": "it lost input" });
    let old = file("word.json", old.to_string().as_bytes());
    assert!(signs(&["withdraw", &at, &old, &release]).is_err());
    signs(&["withdraw", &at, &old, &alarm]).unwrap();
    assert!(signs(&["now", &at, &release]).is_err());
    signs(&["now", &at, &machine]).unwrap();
    here.done(&["daemon", "start"]);
    here.until("the first", |is| is["found"]["version"] == "8.0.0");

    // The one after says which of the two were run together. That speaks of nothing else.
    let pair = |space: &str, worker: &str, works: bool| {
        json!({ "space": space, "worker": worker, "works": works, "does": ["codex"],
            "protocol": [1, 1] })
    };
    let others = pair(&sha(b"a"), &sha(b"b"), true);
    let tried = json!([pair("sei-9.0.0", "sei-8.0.0", true), others]);
    signs(&["release", &at, &says("9.0.0", tried), &release]).unwrap();
    signs(&["now", &at, &machine]).unwrap();
    here.until("the second", |is| is["found"]["version"] == "9.0.0");
    let kept: Value =
        serde_json::from_slice(&fs::read(here.at("space/updates.json")).unwrap()).unwrap();
    let pairs = kept["pairs"].as_object().unwrap();
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    let known = &pairs[&format!("{}:{}", sha(&two), sha(&one))];
    assert_eq!(known["works"], true);

    // Whoever looks reads it in one way only, so that is how it is signed.
    let bad = [
        json!({ "build": "z".repeat(64), "is": "withdrawn" }),
        json!({ "build": sha(&two), "is": "withdrawn", "product": "Sei" }),
        json!({ "build": sha(&two), "is": "withdrawn", "limits": [{ "write": 9999 }, { "send": "mail" }] }),
    ];
    for bad in bad {
        let bad = file("word.json", bad.to_string().as_bytes());
        assert!(signs(&["withdraw", &at, &bad, &alarm]).is_err());
    }
    let build = sha(&two).to_uppercase();
    let word = json!({ "build": build, "is": "withdrawn", "why": "it loses input" });
    signs(&[
        "withdraw",
        &at,
        &file("word.json", word.to_string().as_bytes()),
        &alarm,
    ])
    .unwrap();
    signs(&["now", &at, &machine]).unwrap();
    here.until("the one before", |is| is["found"]["version"] == "8.0.0");
}
