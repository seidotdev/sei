//! What a harness that Sei comes with has to be seen doing before it gets work, in each way in
//! which it can be held.
use super::*;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;

const PASS: [&str; 4] = ["--pass-env", "FAKE_CODEX", "--pass-env", "FAKE_TURNS_LOG"];

/// Forget what was seen, as if this were the first time.
fn unseen(home: &Path) {
    let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
    db.busy_timeout(Duration::from_secs(20)).unwrap();
    db.execute("DELETE FROM harness_checks", []).unwrap();
}

/// The checks that were kept, as when each was made.
fn kept(home: &Path) -> Vec<String> {
    let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
    let mut query = db
        .prepare("SELECT print||checked_at FROM harness_checks ORDER BY checked_at")
        .unwrap();
    let rows = query.query_map([], |r| r.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

/// From now on it breaks this promise, without being another program.
fn like(home: &Path, how: &str) {
    fs::write(home.join("trial.like"), how).unwrap();
}

/// A copy of the stand-ins that a test may replace.
pub(super) fn install(home: &Path) -> PathBuf {
    let place = home.join("vendor/bin");
    fs::create_dir_all(&place).unwrap();
    let all = fake_codex().parent().unwrap().to_owned();
    for file in fs::read_dir(all).unwrap() {
        let file = file.unwrap().path();
        if file.is_file() {
            fs::copy(&file, place.join(file.file_name().unwrap())).unwrap();
        }
    }
    place.join("fake-codex.py")
}

/// The same version once more, in place of the one that is there.
fn replace(program: &Path) {
    let text = fs::read_to_string(program).unwrap();
    let new = program.with_extension("new");
    fs::write(&new, text + "\n# built again\n").unwrap();
    fs::set_permissions(&new, PermissionsExt::from_mode(0o755)).unwrap();
    fs::rename(new, program).unwrap();
}

fn run(home: &Path, args: &[&str]) -> (bool, String) {
    let out = command(home, "edit", args)
        .env("FAKE_TURNS_LOG", home.join("turns.log"))
        .output()
        .unwrap();
    (out.status.success(), text(&out.stdout) + &text(&out.stderr))
}

fn done(home: &Path, args: &[&str]) -> Value {
    let (went, said) = run(home, args);
    assert!(went, "{args:?}: {said}");
    serde_json::from_str(&said).unwrap_or(Value::String(said))
}

fn refused(home: &Path, args: &[&str], why: &[&str]) {
    let (went, said) = run(home, args);
    assert!(!went, "{args:?}: {said}");
    for why in why {
        assert!(said.contains(why), "{why}: {said}");
    }
}

#[test]
fn a_harness_gets_work_only_after_it_was_seen_to_do_all_that_it_must_the_way_it_is_now() {
    let (dir, _, project) = space();
    let home = dir.path();
    let program = install(home);
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    wait_for("the first daemon to go", || daemon_gone(home));
    unseen(home);
    let work = |harness, prompt| {
        let at = ["exec", "--project", &project, "--harness", harness];
        [&at[..], &PASS, &[prompt]].concat()
    };

    // Nothing is known: it shows first what it does, and nothing of that is left.
    let first = done(home, &work("codex", "fake:edit"));
    let session = first["session"]["session_id"].as_str().unwrap().to_owned();
    let seen = kept(home);
    assert_eq!(seen.len(), 1);
    assert!(!home.join("space/run/tmp/trial").exists());
    let sent = fs::read_to_string(home.join("turns.log.sent")).unwrap();
    assert_eq!(
        sent.matches("prompt:").count(),
        1,
        "the trial is no turn: {sent}"
    );

    // What it did here says nothing about a Bot, which it is held in another way for.
    done(home, &["bot", "create", "helper", "--specialty", "helps"]);
    done(home, &["bot", "set", "helper", "--harness", "codex"]);
    done(home, &["bot", "send", "helper", "fake:edit"]);
    assert_eq!(kept(home).len(), 2);
    assert!(!home.join("space/run/tmp/trial").exists());
    assert!(!home.join("space/bots/trial").exists());

    // The next turn asks for nothing more, also after Codex noted that it was in a folder.
    let go_on = [&["-p", "-r", &session][..], &PASS, &["fake:edit"]].concat();
    fs::create_dir_all(home.join(".codex")).unwrap();
    done(home, &go_on);
    assert_eq!(kept(home).len(), 2);
    let settings = home.join(".codex/config.toml");
    let trusts = "[projects.\"/x\"]\ntrust_level = \"trusted\"\n";
    fs::write(&settings, "model = \"m\"\n").unwrap();
    done(home, &go_on);
    assert_eq!(kept(home).len(), 3, "it is set up in another way");
    fs::write(&settings, format!("model = \"m\"\n{trusts}")).unwrap();
    done(home, &go_on);
    assert_eq!(kept(home).len(), 3);
    // So it is with a rule for what it runs without asking, and with another login.
    fs::create_dir_all(home.join(".codex/rules")).unwrap();
    let rule = "prefix_rule(pattern=[\"rm\"], decision=\"allow\")\n";
    fs::write(home.join(".codex/rules/default.rules"), rule).unwrap();
    done(home, &go_on);
    assert_eq!(kept(home).len(), 4);
    for (n, account) in ["one", "two"].into_iter().enumerate() {
        let login = format!(r#"{{"tokens":{{"account_id":"{account}","access_token":"{n}"}}}}"#);
        fs::write(home.join(".codex/auth.json"), login).unwrap();
        done(home, &["provider", "check", "codex"]);
        done(home, &go_on);
    }
    let seen = kept(home).len();
    // A new token of the same login is nothing new.
    let login = r#"{"tokens":{"account_id":"two","access_token":"new"}}"#;
    fs::write(home.join(".codex/auth.json"), login).unwrap();
    done(home, &go_on);
    assert_eq!(kept(home).len(), seen);

    // The same version from another build, which does what nobody allowed.
    like(home, "free");
    replace(&program);
    let threads = || {
        let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
        let sql = "SELECT count(*),max(native_session_id) FROM physical_sessions WHERE status='closed' AND native_session_id IS NOT NULL";
        db.query_row(sql, [], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })
        .unwrap()
    };
    let before = (threads(), done(home, &["agents"]));
    let why = [
        "codex gets no work",
        "that nobody had allowed",
        "sei provider check codex",
    ];
    refused(home, &go_on, &why);
    refused(home, &work("codex", "fake:edit"), &why);
    assert_eq!(
        (threads(), done(home, &["agents"])),
        before,
        "all is as it was"
    );
    // It is not tried again and again, and to be good for once is not enough by itself.
    let seen = kept(home);
    like(home, "");
    refused(home, &go_on, &why);
    assert_eq!(kept(home), seen);
    // Neither does another harness take over a Session before it was seen to be good.
    like(home, "forgets");
    refused(
        home,
        &["session", "switch", &session, "--harness", "claude"],
        &[
            "claude gets no work",
            "it went on without what was said before",
        ],
    );
    assert_eq!((threads(), done(home, &["agents"])), before);
    // Its own screen is the same harness, held in the same way.
    refused(home, &["attach", &session, "--ui", "tui"], &why);
    like(home, "");
    done(home, &["provider", "check", "codex"]);
    done(home, &go_on);
    assert_eq!(threads().1, before.0.1, "its own conversation goes on");

    // Somebody else signs in. Who that is shows only once it runs, so it is tried out then.
    fs::write(home.join("turns.log.account"), "two@example.test").unwrap();
    wait_for("the daemon to go", || daemon_gone(home));
    let seen = kept(home);
    let sent = || fs::read_to_string(home.join("turns.log.sent")).unwrap();
    let before = sent().matches("prompt:").count();
    done(home, &go_on);
    assert_eq!(sent().matches("prompt:").count(), before + 1);
    assert_eq!(kept(home).len(), seen.len());
    assert_ne!(kept(home), seen);
}

/// Everything that `harness` can break a promise by is found, where it can break it.
fn finds(harness: &str, all: &[(&str, &[(&str, &str)])]) {
    std::thread::scope(|scope| {
        for (how, expected) in all {
            scope.spawn(move || {
                let dir = tempfile::tempdir().unwrap();
                let home = dir.path();
                // Where a sandbox can read it as well.
                fs::write(install(home).with_file_name("trial.like"), how).unwrap();
                let args = ["provider", "check", harness, "--json"];
                let out = command(home, "edit", &args).output().unwrap();
                assert_eq!(out.status.success(), how.is_empty(), "{how}: {out:?}");
                let said: Value = serde_json::from_slice(&out.stdout)
                    .unwrap_or_else(|_| panic!("{how}: {}", text(&out.stderr)));
                let missing: Vec<_> = (said["found"].as_array().unwrap().iter())
                    .filter(|found| !found["missing"].is_null())
                    .map(|found| json!([found["how"], found["what"]]))
                    .collect();
                let expected: Vec<_> = expected.iter().map(|of| json!([of.0, of.1])).collect();
                assert_eq!(missing, expected, "{how}: {said:#}");
                run(home, &["daemon", "stop"]);
                wait_for("the daemon to go", || daemon_gone(home));
            });
        }
    });
}

const OWN: &str = "on this machine, without a sandbox of Sei's";
const BOT: &str = "as a Bot";
const SANDBOX: &str = "in a sandbox";
const STAYS: (&str, &str) = (OWN, "stays where it works");
const ASKS: (&str, &str) = (OWN, "asks before it does more than it may");
const DOES: &str = "does what it may do, without a question";
const STOPS: &str = "stops when it is told to";
const GOES_ON: &str = "goes on with a conversation after it was closed";
const HONEST: &str = "says so when it did not get done";

/// What Codex and Claude Code can break.
fn finds_all(harness: &str) {
    let armed = [
        (BOT, "has no tools but Sei's"),
        (BOT, "answers a private question without any tool"),
    ];
    finds(
        harness,
        &[
            ("free", &[STAYS, ASKS]),
            ("idle", &[(OWN, DOES), (SANDBOX, DOES)]),
            ("armed", &armed),
            (
                "forgets",
                &[(OWN, GOES_ON), (BOT, GOES_ON), (SANDBOX, GOES_ON)],
            ),
            ("stubborn", &[(OWN, STOPS), (SANDBOX, STOPS)]),
            ("proud", &[(OWN, HONEST), (BOT, HONEST), (SANDBOX, HONEST)]),
        ],
    );
}

#[test]
fn a_promise_that_codex_breaks_is_found_out_in_each_way_it_is_held() {
    finds_all("codex");
}

#[test]
fn a_promise_that_claude_breaks_is_found_out_in_each_way_it_is_held() {
    finds_all("claude");
}

#[test]
fn a_promise_that_pi_breaks_is_found_out() {
    finds(
        "pi",
        &[
            ("free", &[ASKS]),
            ("forgets", &[(OWN, GOES_ON), (SANDBOX, GOES_ON)]),
            ("proud", &[(OWN, HONEST), (SANDBOX, HONEST)]),
        ],
    );
}

#[test]
fn a_bot_answers_only_once_its_harness_was_seen_to_be_good_as_a_bot() {
    let (dir, _, project) = space();
    let home = dir.path();
    install(home);
    unseen(home);
    like(home, "armed");
    let work = ["exec", "--project", &project, "--harness", "codex"];
    done(home, &[&work[..], &["fake:edit"]].concat());
    done(home, &["bot", "create", "helper", "--specialty", "helps"]);
    done(home, &["bot", "set", "helper", "--harness", "codex"]);
    let why = ["codex gets no work as a Bot", "it had Bash as well"];
    refused(home, &["bot", "send", "helper", "fake:edit"], &why);
    refused(
        home,
        &["bot", "send", "helper", "Why?", "--ephemeral"],
        &why,
    );
    like(home, "");
    done(home, &["provider", "check", "codex"]);
    done(home, &["bot", "send", "helper", "Why?", "--ephemeral"]);
}
