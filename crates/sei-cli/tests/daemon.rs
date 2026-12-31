//! The `sei` binary against real daemons in temporary Spaces.
use sei_link::{
    frame,
    local::{self, Connection, LinkError},
    uds,
};
use sei_os::net::{UnixListener, UnixStream, blocking};
use sei_types::{envelope::Envelope, error::ErrorCode};
use serde_json::json;
use std::{
    fs,
    path::Path,
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SEI: &str = env!("CARGO_BIN_EXE_sei");

fn sei(home: Option<&Path>, env_home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(SEI);
    command.env("SEI_HOME", env_home);
    if let Some(home) = home {
        command.arg("--home").arg(home);
    }
    command.args(args).output().unwrap()
}

fn good(out: &Output) {
    assert!(out.status.success(), "{out:?}");
}

fn launch(home: &Path) -> Result<Child, LinkError> {
    let mut command = Command::new(SEI);
    command.arg("--home").arg(home).args(["daemon", "run"]);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    Ok(command.spawn()?)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn client(home: &Path) -> Connection {
    local::connect(home, true, Some(&launch))
        .await
        .unwrap()
        .unwrap()
}

/// The daemon is gone and its single-writer lock is free.
fn wait_exit(home: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let dead = uds::is_dead(&home.join(uds::SOCKET)).unwrap();
        let lock = fs::File::open(home.join("sei.lock")).unwrap();
        if dead && lock.try_lock().is_ok() {
            return;
        }
        assert!(Instant::now() < deadline, "the daemon did not exit");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Another name of that folder, which on Windows needs no special right only as a junction.
fn folder_link(to: &Path, at: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(to, at).unwrap();
    #[cfg(windows)]
    {
        let made = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            // It takes what follows a / for an option.
            .arg(at.components().collect::<std::path::PathBuf>())
            .arg(to)
            .output();
        assert!(made.unwrap().status.success());
    }
}

fn running(home: &Path) -> bool {
    !uds::is_dead(&home.join(uds::SOCKET)).unwrap()
}

#[test]
fn cli_help_and_version_never_start_or_probe_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("never-created");
    for args in [["-h"], ["--help"], ["-v"], ["--version"]] {
        let out = sei(None, &missing, &args);
        assert!(out.status.success(), "{args:?}");
    }
    assert!(!missing.exists());
    // An existing Space with a listening endpoint is not even probed.
    let space = dir.path().join("space");
    fs::create_dir(&space).unwrap();
    let listener = blocking::UnixListener::bind(space.join(uds::SOCKET)).unwrap();
    listener.set_nonblocking(true).unwrap();
    for args in [["-h"], ["--version"]] {
        good(&sei(None, &space, &args));
    }
    assert!(listener.accept().is_err(), "no connection was made");
    // A version query mixed with a command is a usage error, not a silent success.
    assert_eq!(
        sei(None, &space, &["-v", "daemon", "status"]).status.code(),
        Some(2)
    );
}

#[test]
fn a_space_of_a_newer_sei_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("space");
    local::prepare_home(&home).unwrap();
    let socket = home.join(uds::SOCKET);
    runtime().block_on(async {
        let listener = UnixListener::bind(&socket).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let (dev, ino) = sei_os::fs::id(&home).unwrap();
        let answers = async |version: u64| {
            let (mut stream, _) = listener.accept().await.unwrap();
            let Ok(Some(Envelope::Request { id, .. })) = frame::read(&mut stream).await else {
                panic!("expected a greeting");
            };
            let ready = json!({ "protocol_version": version, "daemon_version": "99.0",
                "home": { "dev": dev, "ino": ino } });
            let answer = json!({ "t": "res", "id": id, "ok": true, "result": ready });
            let answer: Envelope = serde_json::from_value(answer).unwrap();
            frame::write(&mut stream, &answer).await.unwrap();
        };
        for version in [local::PROTOCOL_VERSION + 1, 1] {
            let (said, ()) = tokio::join!(local::connect(&home, false, None), answers(version));
            let Err(LinkError::Refused(e)) = said else {
                panic!("it was used");
            };
            assert!(e.message.contains("99.0"), "{}", e.message);
        }
        // Too old for anything else, but it can still be replaced or stopped.
        let (old, ()) = tokio::join!(local::connect_to_end(&home, false), answers(1));
        assert!(old.unwrap().is_some());
        let newer = answers(local::PROTOCOL_VERSION + 1);
        let (newer, ()) = tokio::join!(local::connect_to_end(&home, false), newer);
        assert!(matches!(newer, Err(LinkError::Refused(_))));
    });
}

#[test]
fn uds_socket_enforces_0600_permissions_hello_first_and_frame_cap() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("space");
    assert!(
        sei(Some(&home), &home, &["daemon", "start"])
            .status
            .success()
    );
    let socket = home.join(uds::SOCKET);
    #[cfg(unix)]
    assert!(sei_os::fs::is_private(&socket).unwrap());
    assert!(sei_os::fs::is_private_folder(&home).unwrap());
    runtime().block_on(async {
        // Any method before session.hello is refused and the connection closes.
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let request = Envelope::Request {
            id: "1".into(),
            method: "daemon.status".into(),
            idempotency_key: None,
            traceparent: None,
            params: json!({}),
        };
        frame::write(&mut stream, &request).await.unwrap();
        let Some(Envelope::Response { reply, .. }) = frame::read(&mut stream).await.unwrap() else {
            panic!("expected a response");
        };
        let reply = serde_json::to_value(reply).unwrap();
        assert_eq!(reply["error"]["code"], "UNAUTHORIZED");
        assert!(frame::read(&mut stream).await.unwrap().is_none());

        // A header above 4 MiB disconnects before any body is read.
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        stream
            .write_all(&(frame::MAX_FRAME + 1).to_be_bytes())
            .await
            .unwrap();
        let mut rest = Vec::new();
        assert_eq!(stream.read_to_end(&mut rest).await.unwrap(), 0);
    });
    assert!(running(&home), "bad peers do not take the daemon down");
    // One from before the versions that are still understood learns what to do.
    runtime().block_on(async {
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let hello = Envelope::Request {
            id: "1".into(),
            method: "session.hello".into(),
            idempotency_key: None,
            traceparent: None,
            params: json!({ "protocol_version": 0 }),
        };
        frame::write(&mut stream, &hello).await.unwrap();
        let said = serde_json::to_value(frame::read(&mut stream).await.unwrap()).unwrap();
        let why = said["error"]["message"].as_str().unwrap_or_default();
        assert!(why.contains("Upgrade the client"), "{said}");
    });
    // A client that waits between two requests is told that the next one will not run.
    runtime().block_on(async {
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let hello = Envelope::Request {
            id: "1".into(),
            method: "session.hello".into(),
            idempotency_key: None,
            traceparent: None,
            params: json!({ "protocol_version": local::PROTOCOL_VERSION, "keep_alive": true }),
        };
        frame::write(&mut stream, &hello).await.unwrap();
        let ready = serde_json::to_value(frame::read(&mut stream).await.unwrap()).unwrap();
        assert_eq!(ready["ok"], true, "{ready}");
        // The daemon does not know where the client is.
        let backup = Envelope::Request {
            id: "2".into(),
            method: "daemon.db_backup".into(),
            idempotency_key: None,
            traceparent: None,
            params: json!({ "path": "copy.db" }),
        };
        frame::write(&mut stream, &backup).await.unwrap();
        let said = serde_json::to_value(frame::read(&mut stream).await.unwrap()).unwrap();
        assert_eq!(said["error"]["code"], "INVALID_PARAMS", "{said}");
        assert!(
            sei(Some(&home), &home, &["daemon", "stop"])
                .status
                .success()
        );
        let last = serde_json::to_value(frame::read(&mut stream).await.unwrap()).unwrap();
        assert_eq!(
            (&last["id"], &last["error"]["code"]),
            (&json!(""), &json!("DAEMON_SHUTTING_DOWN"))
        );
    });
    wait_exit(&home);
}

#[test]
fn home_flag_wins_and_two_spaces_run_side_by_side() {
    let dir = tempfile::tempdir().unwrap();
    let (one, two) = (dir.path().join("one"), dir.path().join("two"));
    // --home overrides SEI_HOME.
    good(&sei(Some(&one), &two, &["daemon", "start"]));
    assert!(running(&one));
    assert!(!two.exists());
    good(&sei(None, &two, &["daemon", "start"]));
    assert!(running(&two));
    good(&sei(Some(&one), &two, &["daemon", "stop"]));
    wait_exit(&one);
    assert!(running(&two), "stopping one Space leaves the other running");
    good(&sei(None, &two, &["daemon", "stop"]));
    wait_exit(&two);
}

#[test]
fn racing_cold_starts_through_aliases_share_one_daemon_that_exits_with_its_last_client() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("space");
    let alias = dir.path().join("alias");
    local::prepare_home(&home).unwrap();
    folder_link(&home, &alias);
    let starters: Vec<_> = [home.clone(), alias.clone(), home.clone(), alias.clone()]
        .into_iter()
        .map(|path| {
            std::thread::spawn(move || {
                let rt = runtime();
                let connection = rt.block_on(client(&path));
                (rt, connection)
            })
        })
        .collect();
    let clients: Vec<_> = starters.into_iter().map(|t| t.join().unwrap()).collect();
    let generations: Vec<String> = clients
        .iter()
        .map(|(_, c)| c.generation().to_owned())
        .collect();
    assert!(
        generations.iter().all(|g| *g == generations[0]),
        "{generations:?}"
    );

    // A second daemon for the same directory cannot start.
    let out = Command::new(SEI)
        .arg("--home")
        .arg(&alias)
        .args(["daemon", "run"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(running(&home));

    // The daemon stays while any client remains and exits after the last one leaves.
    let mut clients = clients;
    let last = clients.pop().unwrap();
    drop(clients);
    std::thread::sleep(Duration::from_millis(200));
    assert!(running(&home));
    drop(last);
    wait_exit(&home);
}

#[test]
fn after_a_crash_or_an_upgrade_there_is_one_daemon_again() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("space");
    local::prepare_home(&home).unwrap();
    let rt = runtime();
    let mut first = launch(&home).unwrap();
    let connection = rt.block_on(client(&home));
    let mut last = connection.generation().to_owned();
    // It cannot tidy up: its endpoint and the log of its database stay.
    first.kill().unwrap();
    first.wait().unwrap();
    drop(connection);
    assert!(home.join(uds::SOCKET).symlink_metadata().is_ok());
    // Windows frees what a process had open a moment after it is gone.
    let ended = Instant::now();
    wait_exit(&home);
    eprintln!("GONE AFTER {:?}", ended.elapsed());
    let starters = [(); 4].map(|()| {
        let home = home.clone();
        std::thread::spawn(move || {
            let rt = runtime();
            let connection = rt.block_on(client(&home));
            (rt, connection)
        })
    });
    let clients = starters.map(|t| t.join().unwrap());
    let now = clients[0].1.generation().to_owned();
    assert_ne!(now, last);
    assert!(clients.iter().all(|(_, c)| c.generation() == now));
    last = now;

    let run = |args: &[&str]| sei(Some(&home), &home, args);
    good(&run(&["daemon", "start"]));
    drop(clients);
    for _ in 0..3 {
        let out = run(&["daemon", "upgrade"]);
        assert!(out.status.success(), "{out:?}");
        // The next one answers at once, and nothing is there beside it.
        let connection = rt.block_on(local::connect(&home, false, None));
        let now = connection.unwrap().unwrap().generation().to_owned();
        assert_ne!(now, last);
        last = now;
        assert!(!run(&["daemon", "run"]).status.success());
    }
    good(&run(&["daemon", "db", "verify"]));
    good(&run(&["daemon", "stop"]));
    wait_exit(&home);
}

#[test]
fn explicit_start_and_stop_apply_only_to_the_observed_launch() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("space");
    let rt = runtime();
    let first = rt.block_on(client(&home));
    let old = first.generation().to_owned();
    drop(first);
    wait_exit(&home);

    let mut connection = rt.block_on(client(&home));
    assert_ne!(connection.generation(), old);
    // Start and stop that name an earlier launch change nothing.
    for method in ["daemon.start", "daemon.stop"] {
        let stale = rt.block_on(connection.call(method, json!({ "generation": old })));
        assert!(matches!(stale, Err(LinkError::Refused(e)) if e.code == ErrorCode::Conflict));
    }
    let current = connection.generation().to_owned();
    rt.block_on(connection.call("daemon.start", json!({ "generation": current })))
        .unwrap();
    drop(connection);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        running(&home),
        "an explicitly started daemon stays after its clients leave"
    );
    assert!(
        sei(Some(&home), &home, &["daemon", "stop"])
            .status
            .success()
    );
    wait_exit(&home);
}

#[test]
fn whoever_holds_the_service_leaves_after_it_and_does_not_end_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("space");
    // Two windows of an application, say.
    let mut held = [(); 2].map(|()| {
        Command::new(SEI)
            .arg("--home")
            .arg(&home)
            .args(["daemon", "start", "--hold"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    });
    let deadline = Instant::now() + Duration::from_secs(40);
    while uds::is_dead(&home.join(uds::SOCKET)).unwrap_or(true) {
        assert!(Instant::now() < deadline, "no service");
        std::thread::sleep(Duration::from_millis(25));
    }
    let launch = || {
        let rt = runtime();
        let connection = rt.block_on(local::connect(&home, false, None));
        connection.unwrap().unwrap().generation().to_owned()
    };
    let first = launch();
    std::thread::sleep(Duration::from_secs(4));
    assert!(held.iter_mut().all(|one| one.try_wait().unwrap().is_none()));
    held[0].kill().unwrap();
    held[0].wait().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(launch(), first, "one service for both, and it goes on");
    assert!(
        sei(Some(&home), &home, &["daemon", "stop"])
            .status
            .success()
    );
    wait_exit(&home);
    assert!(held[1].wait().unwrap().success());
}

#[test]
fn a_socket_that_leads_to_another_space_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (one, two) = (dir.path().join("one"), dir.path().join("two"));
    good(&sei(Some(&one), &one, &["daemon", "start"]));
    local::prepare_home(&two).unwrap();
    // Space two's endpoint name points at Space one's live socket.
    fs::hard_link(one.join(uds::SOCKET), two.join(uds::SOCKET)).unwrap();
    let result = runtime().block_on(local::connect(&two, false, None));
    assert!(matches!(result, Err(LinkError::WrongSpace)));
    let out = sei(Some(&two), &two, &["daemon", "status"]);
    assert_eq!(out.status.code(), Some(4));
    good(&sei(Some(&one), &one, &["daemon", "stop"]));
    wait_exit(&one);
}

/// Sei empties a folder of its own when it starts, and only that.
#[test]
fn nothing_outside_of_a_space_is_removed_through_a_link_in_it() {
    let dir = tempfile::tempdir().unwrap();
    for (n, part) in ["run", "run/tmp"].into_iter().enumerate() {
        let (home, outside) = (
            dir.path().join(format!("s{n}")),
            dir.path().join(format!("o{n}")),
        );
        let start = || sei(Some(&home), dir.path(), &["daemon", "start"]);
        let stop = || sei(Some(&home), dir.path(), &["daemon", "stop"]);
        good(&start());
        assert!(stop().status.success());
        wait_exit(&home);
        for kept in ["old", "tmp/old", "w"] {
            fs::create_dir_all(outside.join(kept)).unwrap();
            fs::write(outside.join(kept).join("theirs"), "").unwrap();
        }
        fs::remove_dir_all(home.join(part)).unwrap();
        folder_link(&outside, &home.join(part));
        let started = start();
        // Whether or not it says no.
        let _ = stop();
        // A daemon started directly must not remove files while looking for old Workers.
        assert!(
            !sei(Some(&home), dir.path(), &["daemon", "run"])
                .status
                .success()
        );
        for kept in ["old/theirs", "tmp/old/theirs", "w/theirs"] {
            assert!(outside.join(kept).exists(), "{part}: {kept}");
        }
        assert!(!started.status.success(), "{part}");
        let why = String::from_utf8_lossy(&started.stderr).into_owned();
        assert!(why.contains("run"), "{why}");
    }
}

#[cfg(unix)]
#[test]
fn back_to_back_commands_wait_for_the_previous_daemon_to_leave() {
    let dir = tempfile::tempdir().unwrap();
    let (home, folder) = (dir.path().join("space"), dir.path().join("notes"));
    std::fs::create_dir_all(&folder).unwrap();
    let added = sei(
        Some(&home),
        dir.path(),
        &["project", "add", folder.to_str().unwrap()],
    );
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    let project: serde_json::Value = serde_json::from_slice(&added.stdout).unwrap();
    let id = project["project_id"].as_str().unwrap();
    // Each command starts right after the previous one's daemon begins to shut down.
    for _ in 0..10 {
        let out = sei(Some(&home), dir.path(), &["project", "inspect", id]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn a_space_from_a_newer_version_is_refused_with_a_reason_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("space");
    let run = |args: &[&str]| sei(Some(&home), &home, args);
    let out = run(&["daemon", "upgrade"]);
    assert!(out.status.success(), "no daemon runs yet");
    good(&run(&["agents"]));
    wait_exit(&home);
    let path = home.join("sei.db");
    // The newer version went without merging its log into the database.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA wal_autocheckpoint=0; PRAGMA user_version=99")
        .unwrap();
    let log = home.join("sei.db-wal");
    let kept = [&path, &log].map(|f| fs::read(f).unwrap());
    drop(db);
    for (file, bytes) in [&path, &log].into_iter().zip(&kept) {
        // Windows can still have it in use for a moment after whoever had it open has ended.
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Err(e) = fs::remove_file(file)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            assert!(Instant::now() < deadline, "{e}");
            std::thread::sleep(Duration::from_millis(25));
        }
        std::io::Write::write_all(&mut sei_os::fs::create(file).unwrap(), bytes).unwrap();
    }
    assert!(!kept[1].is_empty());
    for args in [
        &["agents"][..],
        &["daemon", "start"],
        &["daemon", "upgrade"],
    ] {
        let out = run(args);
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(5), "{args:?}: {said}");
        assert!(said.contains("newer version of Sei"), "{said}");
    }
    assert_eq!([&path, &log].map(|f| fs::read(f).unwrap()), kept);
}

#[test]
fn the_database_can_be_copied_and_checked_while_the_daemon_runs() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("space");
    let run = |args: &[&str]| sei(None, &home, args);
    let said = |out: &Output| String::from_utf8_lossy(&out.stdout).into_owned();
    good(&run(&["daemon", "start"]));
    let copy = dir.path().join("copy.db");
    let backup = ["daemon", "db", "backup", copy.to_str().unwrap()];
    let made = run(&backup);
    assert!(made.status.success(), "{made:?}");
    assert!(sei_os::fs::is_private(&copy).unwrap());
    // Never in the place of another one.
    assert!(!run(&backup).status.success());

    let whole = run(&["daemon", "db", "verify"]);
    assert!(whole.status.success(), "{whole:?}");
    assert!(said(&whole).contains("database: whole") && said(&whole).contains("none yet"));
    for part in ["backups", "backups/auto"] {
        sei_os::fs::folder(&home.join(part)).unwrap();
    }
    fs::write(home.join("backups/auto/1.db"), "no database").unwrap();
    let broken = run(&["daemon", "db", "verify"]);
    assert_eq!(broken.status.code(), Some(1), "{broken:?}");
    assert!(said(&broken).contains("backup: DAMAGED"), "{broken:?}");
    assert!(said(&run(&["daemon", "status"])).contains("\"storage\":[]"));
    good(&run(&["daemon", "stop"]));
    wait_exit(&home);
}

#[cfg(windows)]
#[test]
fn a_command_works_right_after_the_daemon_of_the_one_before_begins_to_leave() {
    let dir = tempfile::tempdir().unwrap();
    let (home, folder) = (dir.path().join("space"), dir.path().join("notes"));
    fs::create_dir(&folder).unwrap();
    for _ in 0..10 {
        let out = sei(Some(&home), &home, &["agents"]);
        assert!(out.status.success(), "{out:?}");
    }
    let out = sei(
        Some(&home),
        &home,
        &["project", "add", folder.to_str().unwrap()],
    );
    assert!(out.status.success(), "{out:?}");
}

/// Two folders are the two machines. What a Space on Unix does is tested with its agents.
#[cfg(windows)]
#[test]
fn a_space_on_windows_moves_to_another_machine_of_its_user() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = (dir.path().join("from"), dir.path().join("to"));
    let package = dir.path().join("space.package");
    let run = |home: &Path, args: &[&str]| {
        let mut command = Command::new(SEI);
        command.arg("--home").arg(home).args(args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let _ = writeln!(child.stdin.take().unwrap(), "correct horse battery");
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    run(&from, &["agents"]);
    wait_exit(&from);
    let request = run(&to, &["space", "receive"]);
    let file = package.to_str().unwrap();
    run(&from, &["space", "export", file, "--move-to", &request]);
    // Anybody may read what is made in this folder, unless Sei sees to it.
    assert!(sei_os::fs::is_private(&package).unwrap());
    run(&to, &["space", "import", file]);
    run(&to, &["agents"]);
    wait_exit(&to);
    let gone = sei(Some(&from), &from, &["project", "add", "."]);
    let said = String::from_utf8_lossy(&gone.stderr);
    assert!(
        said.contains("on its way") || said.contains("moved"),
        "{said}"
    );
}
