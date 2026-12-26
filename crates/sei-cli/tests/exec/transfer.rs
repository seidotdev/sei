//! A Space that goes to another machine, is copied, or is brought back. Every machine here is a
//! temporary directory.
use super::page::relay;
use super::remote::{configure, configure_far, paired, run, there};
use super::*;
use std::io::Write;

pub const PASS: &str = "correct horse battery";

/// `args` with a passphrase or a code on stdin.
pub fn secret(dir: &Path, args: &[&str], secret: &str) -> (i32, String, String) {
    let mut child = command(dir, "edit", args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let line = format!("{secret}\n");
    // It may refuse before it asks.
    let _ = child.stdin.take().unwrap().write_all(line.as_bytes());
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap(),
        text(&out.stdout).trim().to_owned(),
        text(&out.stderr),
    )
}

pub fn done((code, out, said): (i32, String, String)) -> String {
    assert_eq!(code, 0, "{said}");
    out
}

fn refused((code, out, said): (i32, String, String), why: &str) {
    assert!(code != 0 && out.is_empty(), "{code} {out}");
    assert!(said.contains(why), "{said}");
}

/// Run one turn and return its Session.
fn turn(dir: &Path, args: &[&str]) -> String {
    let result = done(run(dir, &[args, &["--pass-env", "FAKE_CODEX"]].concat()));
    let result: serde_json::Value = serde_json::from_str(&result).unwrap();
    result["session"]["session_id"].as_str().unwrap().to_owned()
}

pub fn stop(dir: &Path) {
    done(run(dir, &["daemon", "stop"]));
    wait_for("the daemon to leave", || daemon_gone(dir));
}

pub fn receive() -> (tempfile::TempDir, String) {
    receive_with(|_| {})
}

/// The same after `configure` made its settings.
fn receive_with(configure: impl FnOnce(&Path)) -> (tempfile::TempDir, String) {
    use std::os::unix::fs::DirBuilderExt;
    let dir = tempfile::tempdir().unwrap();
    let mut private = fs::DirBuilder::new();
    private
        .mode(0o700)
        .create(dir.path().join("space"))
        .unwrap();
    configure(dir.path());
    let request = done(run(dir.path(), &["space", "receive"]));
    // Asked again, it is the same request.
    assert_eq!(done(run(dir.path(), &["space", "receive"])), request);
    (dir, request)
}

fn sessions(dir: &Path, more: &[&str]) -> Vec<serde_json::Value> {
    let list = done(run(dir, &[&["agents", "--json"], more].concat()));
    serde_json::from_str(&list).unwrap()
}

/// A Space with one finished Session, and that Session.
pub fn used() -> (tempfile::TempDir, String, String) {
    let (dir, _repo, project) = space();
    let session = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit first"],
    );
    (dir, project, session)
}

#[test]
fn a_moved_space_goes_on_in_one_place_only_and_paired_devices_follow() {
    let (from, project, session) = used();
    let (relay, _) = relay(None, None);
    configure(from.path(), Some(&relay));
    let _from = Resident(from.path().to_owned());
    let (sent_on, _) = paired(from.path(), "sent on", &[]);
    let (by_link, _) = paired(from.path(), "by link", &[]);
    for device in [&sent_on, &by_link] {
        done(there(device.path(), &["agents"]));
    }
    // Where it will answer is asked for with the request.
    let (to, request) = receive_with(|to| configure(to, Some(&relay)));
    let (other, elsewhere) = receive();
    let file = from.path().join("space.package");
    let file = file.to_str().unwrap();
    let send = ["space", "export", file, "--move-to", &request];
    // Not while it is in use, and nothing starts where a Space is awaited.
    refused(secret(from.path(), &send, PASS), "in use");
    refused(run(to.path(), &["agents"]), "waits for a Space");
    stop(from.path());
    refused(secret(from.path(), &send, "short"), "at least 12");
    done(secret(from.path(), &send, PASS));

    // From here on it is stopped, also after a restart, and only this machine can have it.
    for _ in 0..2 {
        let (code, out, said) = run(from.path(), &["exec", "--project", &project, "go"]);
        assert!(code == 5 && out.is_empty(), "{code} {out} {said}");
        assert!(said.contains("on its way"), "{said}");
        assert!(run(from.path(), &["logs", &session]).1.contains("first"));
        stop(from.path());
    }
    let again = from.path().join("again.package");
    let again = again.to_str().unwrap();
    for target in ["--move-to", "--clone-to"] {
        let args = ["space", "export", again, target, &elsewhere];
        refused(secret(from.path(), &args, PASS), "on its way");
    }
    // Lost the file: the same machine may get another one.
    done(secret(
        from.path(),
        &["space", "export", again, "--move-to", &request],
        PASS,
    ));

    let take = ["space", "import", file];
    refused(
        secret(to.path(), &take, "not the passphrase"),
        "passphrase is wrong",
    );
    refused(secret(other.path(), &take, PASS), "not for this directory");
    let receipt = done(secret(to.path(), &take, PASS));
    assert_eq!(done(secret(to.path(), &take, PASS)), receipt);
    assert_eq!(
        done(secret(to.path(), &["space", "import", again], PASS)),
        receipt
    );
    refused(
        run(to.path(), &["space", "receive", "--cancel"]),
        "does not wait",
    );
    let _to = Resident(to.path().to_owned());
    assert_eq!(sessions(to.path(), &[])[0]["session_id"], session);
    assert!(run(to.path(), &["logs", &session]).1.contains("first"));
    // Its devices came along, so it can be reached at once.
    done(run(to.path(), &["space", "set-relay", &relay]));

    // A text from another machine, or made up, ends nothing.
    let wrong = done(run(other.path(), &["space", "receive", "--cancel"]));
    refused(
        run(from.path(), &["space", "complete", &wrong]),
        "not from the machine",
    );
    // Before the end, devices are not sent anywhere, and what they see cannot go on.
    done(run(from.path(), &["daemon", "start"]));
    let (code, _, said) = there(sent_on.path(), &["session", "send", &session, "go"]);
    assert!(code == 5 && said.contains("on its way"), "{code} {said}");
    stop(from.path());
    done(run(from.path(), &["space", "complete", &receipt]));
    done(run(from.path(), &["space", "complete", &receipt]));
    let (_, said, _) = run(from.path(), &["exec", "--project", &project, "go"]);
    assert!(said.is_empty());

    // One device is sent on by the old machine, and one gets the link.
    let send = ["session", "send", &session, "fake:edit after"];
    done(there(sent_on.path(), &send));
    let link = done(run(to.path(), &["space", "link"]));
    assert_eq!(
        done(run(by_link.path(), &["space", "add", &link])),
        "work is reached at its new address from now on."
    );
    refused(
        run(by_link.path(), &["space", "add", &link]),
        "newer address",
    );
    refused(run(other.path(), &["space", "add", &link]), "not paired");
    done(there(by_link.path(), &["agents"]));
    // The old machine is not needed any more.
    stop(from.path());
    for device in [&sent_on, &by_link] {
        done(there(device.path(), &["logs", &session]));
    }
    // Nor does it ever go on, whatever is tried there.
    refused(
        secret(from.path(), &["space", "export", again], PASS),
        "exists",
    );
    let third = from.path().join("third.package");
    let args = ["space", "export", third.to_str().unwrap()];
    refused(secret(from.path(), &args, PASS), "moved to another machine");
}

#[test]
fn a_move_that_was_given_up_lets_the_space_go_on() {
    let (from, project, _) = used();
    let (to, request) = receive();
    let file = from.path().join("space.package");
    let file = file.to_str().unwrap();
    done(secret(
        from.path(),
        &["space", "export", file, "--move-to", &request],
        PASS,
    ));
    let receipt = done(run(to.path(), &["space", "receive", "--cancel"]));
    assert_eq!(
        done(run(to.path(), &["space", "receive", "--cancel"])),
        receipt
    );
    // It said that it never will, so it cannot.
    refused(
        secret(to.path(), &["space", "import", file], PASS),
        "not for this directory",
    );
    // The database itself says that it is on its way, for whoever copies only that.
    let state = || {
        let db = rusqlite::Connection::open(from.path().join("space/sei.db")).unwrap();
        db.query_row("SELECT transfer_state FROM space_state", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap()
    };
    assert_eq!(state(), "frozen");
    done(run(from.path(), &["space", "complete", &receipt]));
    assert_ne!(state(), "frozen");

    // Sent to the same machine once more, it is not let go by what that said the first time.
    let again = done(run(to.path(), &["space", "receive"]));
    assert_ne!(again, request);
    let file = from.path().join("again.package");
    let file = file.to_str().unwrap();
    let send = ["space", "export", file, "--move-to", &again];
    done(secret(from.path(), &send, PASS));
    refused(
        run(from.path(), &["space", "complete", &receipt]),
        "not from the machine",
    );
    assert_eq!(state(), "frozen");
    let receipt = done(run(to.path(), &["space", "receive", "--cancel"]));
    done(run(from.path(), &["space", "complete", &receipt]));
    turn(
        from.path(),
        &["exec", "--project", &project, "fake:edit after"],
    );
}

#[test]
fn a_copy_is_read_in_a_new_space_and_goes_on_with_nothing() {
    let (from, project, session) = used();
    let (to, request) = receive();
    let file = from.path().join("space.package");
    let file = file.to_str().unwrap();
    done(secret(
        from.path(),
        &["space", "export", file, "--clone-to", &request],
        PASS,
    ));
    // The Space itself goes on.
    turn(
        from.path(),
        &["exec", "--project", &project, "fake:edit later"],
    );
    done(secret(to.path(), &["space", "import", file], PASS));

    assert!(sessions(to.path(), &[]).is_empty());
    let copied = sessions(to.path(), &["--copied"]);
    assert_eq!(
        (copied.len(), &copied[0]["session_id"]),
        (1, &serde_json::json!(session))
    );
    assert!(run(to.path(), &["logs", &session]).1.contains("first"));
    done(run(to.path(), &["diary", "read", "--agent", &session]));
    for args in [
        &["session", "send", &session, "go"][..],
        &["resume", &session, "go"],
        &["session", "fork", &session, "--at-seq", "1"],
        &["session", "queue", "resume", &session],
        &["stop", &session],
    ] {
        let (code, out, said) = run(to.path(), args);
        assert!(code != 0 && out.is_empty(), "{args:?}: {out} {said}");
    }
    // It is a Space of its own, and takes no second one in.
    let repo = to.path().join("demo");
    git_repo(&repo);
    let project = add(to.path(), &repo);
    allow(to.path(), &project, &["FAKE_CODEX"]);
    let own = turn(to.path(), &["exec", "--project", &project, "fake:edit own"]);
    assert_eq!(sessions(to.path(), &[])[0]["session_id"], own);
    refused(run(to.path(), &["space", "receive"]), "never merged");
    refused(
        secret(to.path(), &["space", "import", file], PASS),
        "not for this directory",
    );
}

#[test]
fn a_backup_opens_only_with_what_was_purged_since() {
    let (from, _project, session) = used();
    let file = from.path().join("space.package");
    let file = file.to_str().unwrap();
    done(secret(from.path(), &["space", "export", file], PASS));
    let at_backup = from.path().join("older");
    let copy = |to: &Path| {
        let args = ["-R", from.path().join("space").to_str().unwrap()].map(str::to_owned);
        let done = Command::new("cp").args(args).arg(to).status().unwrap();
        assert!(done.success());
    };
    let home = from.path().join("space");
    let db = rusqlite::Connection::open(home.join("sei.db")).unwrap();
    let event: String = db
        .query_row(
            "SELECT id FROM timeline_events WHERE kind='message.user' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    drop(db);
    purge(&home, &session, &event);
    let to = tempfile::tempdir().unwrap();
    let import = ["space", "import", file];
    refused(secret(to.path(), &import, PASS), "this is a backup");
    // Records of another Space, and of an earlier state than the backup's, show nothing.
    let (stranger, _, _) = used();
    done(secret(
        stranger.path(),
        &[
            "space",
            "export",
            stranger.path().join("x").to_str().unwrap(),
        ],
        PASS,
    ));
    let records = |home: &Path| {
        let home = home.to_str().unwrap().to_owned();
        secret(
            to.path(),
            &["space", "import", file, "--records", &home],
            PASS,
        )
    };
    refused(
        records(&stranger.path().join("space")),
        "not made from that directory",
    );
    done(records(&home));
    let logs = run(to.path(), &["logs", &session]).1;
    assert!(!logs.contains("first"), "{logs}");
    assert_eq!(sessions(to.path(), &["--copied"]).len(), 1);

    // A later backup knows more than an older copy of the directory.
    copy(&at_backup);
    fs::remove_dir_all(at_backup.join("purge")).unwrap();
    let later = from.path().join("later.package");
    let later = later.to_str().unwrap();
    done(secret(from.path(), &["space", "export", later], PASS));
    let to = tempfile::tempdir().unwrap();
    let older = at_backup.to_str().unwrap();
    let args = ["space", "import", later, "--records", older];
    refused(secret(to.path(), &args, PASS), "older than the backup");
}

#[test]
fn an_older_database_put_back_is_read_only_with_all_records_and_closed_without_them() {
    let (dir, project, session) = used();
    stop(dir.path());
    let home = dir.path().join("space");
    let events: Vec<String> = {
        let db = rusqlite::Connection::open(home.join("sei.db")).unwrap();
        db.pragma_update(None, "wal_checkpoint", "TRUNCATE")
            .unwrap();
        let mut query = db
            .prepare("SELECT id FROM timeline_events WHERE kind LIKE 'message.%' LIMIT 2")
            .unwrap();
        let ids = query.query_map([], |r| r.get(0)).unwrap();
        ids.map(Result::unwrap).collect()
    };
    let older = dir.path().join("older.db");
    fs::copy(home.join("sei.db"), &older).unwrap();
    for event in &events {
        purge(&home, &session, event);
    }
    let put_back = || {
        for ext in ["-wal", "-shm"] {
            let _ = fs::remove_file(home.join(format!("sei.db{ext}")));
        }
        fs::copy(&older, home.join("sei.db")).unwrap();
    };
    let clone = || {
        let (_to, text) = receive();
        let file = dir.path().join("clone.package");
        let args = [
            "space",
            "export",
            file.to_str().unwrap(),
            "--clone-to",
            &text,
        ];
        let refused = secret(dir.path(), &args, PASS);
        assert!(!file.exists());
        refused
    };

    put_back();
    let logs = done(run(dir.path(), &["logs", &session]));
    assert!(!logs.contains("first"), "{logs}");
    let more = ["exec", "--project", &project, "fake:edit more"];
    assert_eq!(run(dir.path(), &more).0, 5);
    stop(dir.path());
    refused(clone(), "older state of a Space");

    // The later record still shows that the database is an older one, but not what else is gone.
    let mut records: Vec<_> = (fs::read_dir(home.join("purge")).unwrap())
        .map(|entry| entry.unwrap().path())
        .collect();
    records.sort();
    assert_eq!(records.len(), 2);
    let first = fs::read(&records[0]).unwrap();
    for damaged in [None, Some(&first[..first.len() / 2])] {
        put_back();
        fs::remove_file(&records[0]).unwrap();
        if let Some(damaged) = damaged {
            fs::write(&records[0], damaged).unwrap();
        }
        let (code, out, _) = run(dir.path(), &["logs", &session]);
        assert!(code != 0 && out.is_empty(), "{code}: {out}");
        let (code, out, _) = clone();
        assert!(code != 0 && out.is_empty(), "{code}: {out}");
        assert_eq!(
            fs::read(home.join("sei.db")).unwrap(),
            fs::read(&older).unwrap()
        );
        fs::write(&records[0], &first).unwrap();
    }
}

#[test]
fn recovery_needs_the_code_and_the_last_state_and_ends_every_pairing() {
    let (dir, project, session) = used();
    configure(dir.path(), None);
    let _stop = Resident(dir.path().to_owned());
    let recover = |code: &str| secret(dir.path(), &["space", "recover", "--old-host-is-off"], code);
    refused(recover("AAAA"), "no recovery code");
    let first = done(run(dir.path(), &["space", "recovery-code"]));
    let code = done(run(dir.path(), &["space", "recovery-code"]));
    let (device, _) = paired(dir.path(), "phone", &[]);
    done(there(device.path(), &["agents"]));
    // One that lets another one in, which goes along with it.
    let (full, _) = paired(dir.path(), "tablet", &["--allow", "all"]);
    let made = done(there(
        full.path(),
        &["device", "pair", "--json", "--allow", "all"],
    ));
    let made: serde_json::Value = serde_json::from_str(&made).unwrap();
    let guest = tempfile::tempdir().unwrap();
    let link = made["link"].as_str().unwrap();
    done(run(
        guest.path(),
        &["space", "add", link, "--name", "work", "--label", "guest"],
    ));
    refused(recover(&code), "in use");
    stop(dir.path());
    refused(run(dir.path(), &["space", "recover"]), "--old-host-is-off");
    refused(recover(&first), "not this Space's recovery code");
    let home = dir.path().join("space");
    let before = fs::read(home.join("host-identity.json")).unwrap();
    // Any copy of the database is refused, even with the code.
    let real = dir.path().join("real.db");
    fs::rename(home.join("sei.db"), &real).unwrap();
    {
        fs::copy(&real, home.join("sei.db")).unwrap();
        let db = rusqlite::Connection::open(home.join("sei.db")).unwrap();
        db.execute("UPDATE space_state SET transfer_state='frozen'", [])
            .unwrap();
    }
    refused(recover(&code), "not the last state");
    for ext in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(home.join(format!("sei.db{ext}")));
    }
    fs::rename(&real, home.join("sei.db")).unwrap();

    // As it is written down by hand.
    done(recover(&code.to_lowercase().replace('-', " ")));
    refused(recover(&code), "no recovery code");
    assert!(!home.join("host-identity.json").exists());
    let devices = done(run(dir.path(), &["device", "list"]));
    for name in ["phone", "tablet", "guest"] {
        let one = devices.lines().find(|line| line.contains(name));
        assert!(
            one.is_some_and(|line| line.contains("revoked")),
            "{devices}"
        );
    }
    let (second, _) = paired(dir.path(), "new phone", &[]);
    assert_ne!(fs::read(home.join("host-identity.json")).unwrap(), before);
    assert_ne!(there(device.path(), &["agents"]).0, 0);
    done(there(second.path(), &["logs", &session]));
    // Nothing goes on by itself until a person has looked.
    let edit = ["exec", "--project", &project, "fake:edit after"];
    refused(run(dir.path(), &edit), "sei estop --status");
    let stops = done(run(dir.path(), &["estop", "--status", "--json"]));
    let stops: serde_json::Value = serde_json::from_str(&stops).unwrap();
    let at = stops["stops"][0]["at"].as_str().unwrap();
    done(run(dir.path(), &["estop", "--release", "--at", at]));
    // The turn that starts the daemon does not wait for it: the new device keeps it up.
    stop(dir.path());
    turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit after"],
    );
}

#[test]
fn a_change_of_relay_needs_no_new_pairing() {
    let (dir, _project, _) = used();
    let ((first, at_first), (second, at_second)) = (relay(None, None), relay(None, None));
    // Only the relay leads to the Space from where its devices are.
    let far = configure_far(dir.path(), Some(&first));
    let _stop = Resident(dir.path().to_owned());
    let (here, _) = paired(dir.path(), "here", &[]);
    let (away, _) = paired(dir.path(), "away", &[]);
    for device in [&here, &away] {
        done(there(device.path(), &["agents"]));
    }
    let set = |url: &str| run(dir.path(), &["space", "set-relay", url]);
    refused(set("http://127.0.0.1:1"), "nothing was changed");
    refused(set("relay.example"), "https://");
    done(set(&second));
    // Neither was there to hear of it. The Space is at the first one no more, and its address,
    // signed, is all that they need.
    assert_ne!(there(here.path(), &["agents"]).0, 0);
    let link = done(run(dir.path(), &["space", "link"]));
    for device in [&here, &away] {
        done(run(device.path(), &["space", "add", &link]));
        done(there(device.path(), &["agents"]));
        assert!(run(device.path(), &["space", "list"]).1.contains(&second));
    }
    assert!(!at_second.lock().unwrap().is_empty());

    // A chosen Space is used until another one is.
    refused(
        run(here.path(), &["space", "switch", "nowhere"]),
        "not paired",
    );
    done(run(here.path(), &["space", "switch", "work"]));
    assert_eq!(sessions(here.path(), &[]).len(), 1);
    refused(run(here.path(), &["space", "link"]), "--host local");
    assert!(sessions(here.path(), &["--host", "local"]).is_empty());
    done(run(here.path(), &["space", "remove", "work"]));
    assert!(sessions(here.path(), &[]).is_empty());

    // Back on the same network, a device finds the Space there and learns the rest.
    drop(far);
    wait_for("it to learn an address on the network", || {
        done(there(away.path(), &["agents"]));
        run(away.path(), &["space", "list"])
            .1
            .contains("  127.0.0.1:")
    });
    done(set(&first));
    done(there(away.path(), &["agents"]));
    assert!(run(away.path(), &["space", "list"]).1.contains(&first));

    // A Space that goes offline leaves the relay it is at. A device that hears of it goes to none
    // either, also not to another one.
    done(run(dir.path(), &["daemon", "start", "--offline"]));
    done(there(away.path(), &["agents"]));
    let list = run(away.path(), &["space", "list"]).1;
    assert!(!list.contains("http"), "{list}");
    let seen = || at_first.lock().unwrap().len() + at_second.lock().unwrap().len();
    let before = seen();
    done(there(away.path(), &["agents"]));
    let ping = done(run(away.path(), &["host", "ping", "work"]));
    assert!(
        ping.ends_with("connected (lan)") && !ping.contains("relay"),
        "{ping}"
    );
    assert_eq!(seen(), before);
    done(run(dir.path(), &["daemon", "stop"]));
    let (code, _, said) = there(away.path(), &["agents"]);
    assert!(code != 0 && said.contains("sei relay login"), "{said}");
    assert_eq!(seen(), before);
}
