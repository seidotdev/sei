//! A Space used from another machine: both are temporary Spaces here, over loopback only.
use super::*;
use sei_link::{local::LinkError, offer::Offer};
use sei_types::error::ErrorCode;
use std::net::UdpSocket;

/// A relay in this process, for the rest of the test run, and whom it let in.
pub fn relay() -> (String, quic::Seen) {
    let (told, at) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let (_server, url, seen) = quic::relay().await;
            told.send((url, seen)).unwrap();
            std::future::pending::<()>().await;
        });
    });
    at.recv().unwrap()
}

/// The settings of a Space that devices reach on this machine only, and through `relay`.
pub fn configure(dir: &Path, relay: Option<&str>) {
    drop(configure_far(dir, relay));
}

/// The same for one that only the relay leads to, for as long as what this returns is there: it has
/// the port that the Space would use.
#[must_use]
pub fn configure_far(dir: &Path, relay: Option<&str>) -> UdpSocket {
    let relay = relay.map_or(String::new(), |url| {
        format!("[relay]\nendpoint = \"{url}\"\n")
    });
    let taken = UdpSocket::bind("127.0.0.1:0").unwrap();
    let at = taken.local_addr().unwrap();
    let config = format!("listen = \"{at}\"\n{relay}");
    fs::write(dir.join("space/config.toml"), config).unwrap();
    taken
}

/// Change what `device` keeps of the Space it calls `work`.
pub fn forge(device: &Path, change: impl FnOnce(&mut serde_json::Value)) {
    let known = device.join("space/spaces.json");
    let mut file: serde_json::Value = serde_json::from_slice(&fs::read(&known).unwrap()).unwrap();
    change(&mut file["spaces"][0]);
    fs::write(&known, file.to_string()).unwrap();
}

pub fn run(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let out = sei(dir, "hang", args);
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
    (
        out.status.code().unwrap(),
        text(&out.stdout),
        text(&out.stderr),
    )
}

pub fn invite(dir: &Path, more: &[&str]) -> String {
    let (code, made, said) = run(dir, &[&["device", "pair", "--json"], more].concat());
    assert_eq!(code, 0, "{said}");
    let made: serde_json::Value = serde_json::from_str(&made).unwrap();
    made["link"].as_str().unwrap().to_owned()
}

/// Another machine, paired with the Space in `dir` as `work`, and its device ID there.
pub fn paired(dir: &Path, label: &str, more: &[&str]) -> (tempfile::TempDir, String) {
    let device = tempfile::tempdir().unwrap();
    let link = invite(dir, more);
    let add = ["space", "add", &link, "--name", "work", "--label", label];
    let (code, _, said) = run(device.path(), &add);
    assert_eq!(code, 0, "{said}");
    let id = devices(dir)
        .into_iter()
        .find(|d| d["label"] == label)
        .unwrap();
    (device, id["id"].as_str().unwrap().to_owned())
}

pub fn devices(dir: &Path) -> Vec<serde_json::Value> {
    let (_, list, _) = run(dir, &["device", "list", "--json"]);
    let list: serde_json::Value = serde_json::from_str(&list).unwrap();
    list["devices"].as_array().unwrap().clone()
}

/// `args` for the paired Space.
pub fn there(device: &Path, args: &[&str]) -> (i32, String, String) {
    run(device, &[&["--host", "work"], args].concat())
}

#[test]
fn an_invitation_lets_one_device_in_once_and_ends_after_five_wrong_tokens() {
    let (dir, _repo, _project) = space();
    configure(dir.path(), Some(&relay().0));
    // Also when this fails: a paired device keeps the daemon up.
    let _stop = Resident(dir.path().to_owned());
    for preset in ["admin", "member", "observer"] {
        let (code, _, said) = run(dir.path(), &["device", "pair", "--preset", preset]);
        assert_eq!(code, 3, "{said}");
    }
    // Nobody has a command open: only an open invitation keeps the daemon up.
    let link = invite(dir.path(), &[]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!daemon_gone(dir.path()));
    let device = tempfile::tempdir().unwrap();
    let add = |link: &str, name| run(device.path(), &["space", "add", link, "--name", name]);
    let mut wrong = Offer::parse(&link).unwrap();
    // An invitation that does not exist costs the real one nothing.
    wrong.offer = "0".repeat(64);
    for _ in 0..6 {
        assert_eq!(add(&wrong.link().unwrap(), "work").0, 3);
    }
    wrong = Offer::parse(&link).unwrap();
    wrong.token = "0".repeat(64);
    for _ in 0..4 {
        let (code, _, said) = add(&wrong.link().unwrap(), "work");
        assert!(code == 3 && said.contains("token"), "{said}");
    }
    assert!(devices(dir.path()).is_empty());
    // Nobody comes near the Space with what a relay does not take. The usual reason is a clock.
    wrong = Offer::parse(&link).unwrap();
    wrong.grant = Some("another".into());
    wrong.paths.addresses.clear();
    let (code, _, said) = add(&wrong.link().unwrap(), "work");
    assert!(
        code == 4 && said.contains("the clock of the Space's machine"),
        "{said}"
    );
    // After four the right one still works, once.
    let (code, _, said) = add(&link, "work");
    assert_eq!(code, 0, "{said}");
    assert_eq!(add(&link, "again").0, 3);
    assert_eq!(devices(dir.path()).len(), 1);
    let link = invite(dir.path(), &[]);
    wrong = Offer::parse(&link).unwrap();
    wrong.token = "0".repeat(64);
    for _ in 0..5 {
        assert_eq!(add(&wrong.link().unwrap(), "other").0, 3);
    }
    assert_eq!(add(&link, "other").0, 3);
    assert_eq!(devices(dir.path()).len(), 1);
    // The device kept nothing of what did not work, and its keys are its own.
    assert_eq!(run(device.path(), &["space", "list"]).1.lines().count(), 1);
    use std::os::unix::fs::PermissionsExt;
    for file in [
        dir.path().join("space/host-identity.json"),
        device.path().join("space/spaces.json"),
    ] {
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // A paired device can come at any time, so the daemon stays. It works through the relay too.
    assert!(daemon_status(dir.path())["remote"] == true);
    // It knows no address there any more, as after moving to another network.
    forge(device.path(), |known| {
        known["addresses"] = serde_json::json!([])
    });
    let (code, told, said) = run(device.path(), &["host", "ping", "work"]);
    assert!(
        code == 0 && told.starts_with("relay") && told.contains("lets this device in"),
        "{told} {said}"
    );
    assert!(told.contains("\nconnected ("), "{told}");
    assert_eq!(there(device.path(), &["agents"]).0, 0);
    // The Space told it the right address on that way.
    let (_, told, _) = run(device.path(), &["host", "ping", "work"]);
    assert!(
        told.starts_with("lan") && told.contains(" answers"),
        "{told}"
    );
    // Nobody is connected, once a command has ended.
    let last = devices(dir.path()).remove(0);
    assert_eq!(last["way"], serde_json::Value::Null);

    // Without the last device nothing keeps the daemon up.
    let (code, _, said) = run(
        dir.path(),
        &["device", "revoke", last["id"].as_str().unwrap()],
    );
    assert_eq!(code, 0, "{said}");
    wait_for("the daemon to leave", || daemon_gone(dir.path()));
}

#[test]
fn device_scope_enforces_project_and_agent_allowlist() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    configure(dir.path(), None);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let other = dir.path().join("other");
    git_repo(&other);
    let private = add(dir.path(), &other);
    allow(dir.path(), &private, &["FAKE_CODEX"]);
    let shown = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit shown"],
    );
    let args = [
        "exec",
        "--project",
        &private,
        "--pass-env",
        "FAKE_CODEX",
        "fake:edit hidden",
    ];
    let (code, made, said) = run(dir.path(), &args);
    assert_eq!(code, 0, "{said}");
    let made: serde_json::Value = serde_json::from_str(&made).unwrap();
    let hidden = made["session"]["session_id"].as_str().unwrap().to_owned();
    let (device, id) = paired(dir.path(), "limited", &["--scope", &project]);
    let device = device.path();
    let grants = devices(dir.path())[0]["scopes_json"].to_string();
    assert!(!grants.contains("manage"), "{grants}");

    let (_, list, _) = there(device, &["agents", "--json"]);
    let list: Vec<serde_json::Value> = serde_json::from_str(&list).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["session_id"], shown);
    assert_eq!(there(device, &["logs", &shown]).0, 0);
    assert_eq!(there(device, &["session", "status", &shown]).0, 0);
    let search = ["diary", "search", "edit", "--agent"];
    assert_eq!(there(device, &[&search[..], &[&shown]].concat()).0, 0);

    // It may watch, stop and take back, but have nothing run: that could reach the other project.
    let running = busy(dir.path(), &project, "fake:hang first", &log);
    let (first, second) = (
        queued(dir.path(), &running, "fake:edit one"),
        queued(dir.path(), &running, "fake:edit two"),
    );
    for args in [
        &["send", &running, "fake:edit stolen"][..],
        &["send", &running, "stolen", "--urgency", "steer"],
        &["send", &shown, "fake:edit stolen"],
        &["switch", &shown, "--harness", "claude"],
        &["queue", "resume", &running],
        &["queue", "steer", &first],
        &["queue", "jump", &second],
        &["queue", "move", &second, "--before", &first],
    ] {
        let (code, out, said) = there(device, &[&["session"], args].concat());
        assert!(code == 3 && out.is_empty(), "{args:?}: {code} {out} {said}");
        assert!(said.contains("confined to its project"), "{args:?}: {said}");
    }
    let pending = "pending".to_owned();
    let both = [(first.clone(), pending.clone()), (second.clone(), pending)];
    assert_eq!(waiting(dir.path(), &running), both);
    assert_eq!(there(device, &["session", "queue", "recall", &first]).0, 0);
    assert_eq!(there(device, &["stop", &running]).0, 0);
    assert!(!live(dir.path(), &running));
    assert_eq!(turns(&log).last().unwrap(), "hang");
    assert_eq!(session(dir.path(), &["queue", "recall", &second]).0, 0);

    // What it was not given, by every way to it. Names lead nowhere either.
    let title = list[0]["title"]
        .as_str()
        .unwrap_or("hidden")
        .replace("shown", "hidden");
    let missing = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    for target in [&hidden, missing] {
        for args in [
            &["logs", target][..],
            &["attach", target],
            &["session", "status", target],
            &["session", "queue", "list", target],
            &["session", "queue", "resume", target],
            &["session", "send", target, "go"],
            &["session", "switch", target, "--harness", "claude"],
            &["session", "fork", target, "--at-seq", "1"],
            &[
                "session", "rewind", target, "--at-seq", "1", "--target", "chat", "--yes",
            ],
            &["usage", "--agent", target],
            &["diary", "read", "--agent", target],
            &["diary", "search", "edit", "--agent", target],
            &["stop", target],
        ] {
            let (code, out, said) = there(device, args);
            assert!(code == 3 && out.is_empty(), "{args:?}: {code} {out} {said}");
        }
    }
    assert_ne!(there(device, &["logs", &title]).0, 0);
    // The whole Space, its machine, and access itself.
    let path = other.to_str().unwrap();
    let bot = run(dir.path(), &["bot", "status", "@sei", "--json"]).1;
    let bot: serde_json::Value = serde_json::from_str(&bot).unwrap();
    let sei = bot["id"].as_str().unwrap();
    for args in [
        &["daemon", "status"][..],
        &["provider", "list"],
        &["provider", "update", "codex"],
        &["device", "list"],
        &["device", "revoke", &id],
        &["device", "pair"],
        &["project", "add", path],
        &["project", "env", &project],
        &["exec", "--project", &project, "go"],
        &["session", "send", &shown, "go", "--pass-env", "FAKE_CODEX"],
        &["session", "fork", &shown, "--at-seq", "1", "--code"],
        &["session", "export-native", &shown, "--to", "codex"],
        // A Bot may talk about every project.
        &["bot", "list"],
        &["logs", sei],
        &["session", "send", sei, "go"],
        &["bot", "pause", "@sei"],
    ] {
        let (code, out, said) = there(device, args);
        assert!(code == 3 && out.is_empty(), "{args:?}: {code} {out} {said}");
    }
    assert!(devices(dir.path())[0]["revoked_at"].is_null());

    // A device with access to everything still cannot do what belongs to the machine.
    let (all, _) = paired(dir.path(), "all", &[]);
    let (_, list, _) = there(all.path(), &["agents", "--json"]);
    let list: Vec<serde_json::Value> = serde_json::from_str(&list).unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(there(all.path(), &["device", "list"]).0, 0);
    assert_eq!(there(all.path(), &["device", "pair"]).0, 3);
    assert_eq!(there(all.path(), &["project", "add", path]).0, 3);
    // A Session granted by itself gives nothing else of its project.
    let second = turn(
        dir.path(),
        &["exec", "--project", &project, "fake:edit second"],
    );
    let (one, _) = paired(dir.path(), "one", &["--scope", &second]);
    assert_eq!(there(one.path(), &["logs", &second]).0, 0);
    assert_eq!(there(one.path(), &["logs", &shown]).0, 3);
    // Nothing that does not exist can be granted.
    let none = ["device", "pair", "--scope", missing];
    assert_ne!(run(dir.path(), &none).0, 0);
}

#[test]
fn device_revoke_disconnects_within_1s_and_leaves_every_other_device_alone() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    configure(dir.path(), None);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let id = busy(dir.path(), &project, "fake:hang first", &log);
    let (lost, lost_id) = paired(dir.path(), "lost", &[]);
    let (kept, _) = paired(dir.path(), "kept", &[]);
    let follow = |device: &Path| {
        let mut child = command(device, "hang", &["--host", "work", "attach", &id])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (out, err) = (watch_stdout(&mut child), watch_stderr(&mut child));
        (child, out, err)
    };
    let mut following = [follow(lost.path()), follow(kept.path())];
    for (_, out, err) in &following {
        wait_for("both to see the turn", || {
            out.lock().unwrap().contains("first") || err.lock().unwrap().contains("first")
        });
    }
    // Each device's input waits behind the turn.
    let send = |device: &Path, text| {
        let (code, item, said) = there(device, &["session", "send", &id, text]);
        assert_eq!(code, 0, "{said}");
        item
    };
    let from_lost = send(lost.path(), "fake:edit stolen");
    let from_kept = send(kept.path(), "fake:edit mine");

    let revoke = ["device", "revoke", &lost_id, "--reason", "lost_device"];
    assert_eq!(run(dir.path(), &revoke).0, 0);
    let start = Instant::now();
    let (child, _, said) = &mut following[0];
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(start.elapsed() < Duration::from_secs(1), "still connected");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(3));
    wait_for("the reason", || said.lock().unwrap().contains("revoked"));
    assert!(following[1].0.try_wait().unwrap().is_none());
    // Its key is known, and never let in again.
    let (code, _, said) = there(lost.path(), &["agents"]);
    assert!(code == 3 && said.contains("revoked"), "{code} {said}");
    assert_eq!(there(kept.path(), &["agents"]).0, 0);
    assert!(live(dir.path(), &id), "what runs goes on");
    // Revoking again changes nothing.
    assert_eq!(run(dir.path(), &revoke).0, 0);
    let (paused, pending) = ("paused".to_owned(), "pending".to_owned());
    let queue = waiting(dir.path(), &id);
    assert_eq!(
        queue,
        [
            (from_lost.clone(), paused.clone()),
            (from_kept.clone(), pending)
        ]
    );

    // Not even letting the queue go on sends it. Taking it back lets the other one through.
    run_stop(dir.path(), &id);
    let (_, _, said) = session(dir.path(), &["queue", "resume", &id]);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        waiting(dir.path(), &id)[0],
        (from_lost.clone(), paused),
        "{said}"
    );
    assert_eq!(turns(&log), ["hang"]);
    assert_eq!(session(dir.path(), &["queue", "recall", &from_lost]).0, 0);
    let (_, _, said) = session(dir.path(), &["queue", "resume", &id]);
    let done = ["queue", "list", &id, "--item", &from_kept, "--wait"];
    let (code, _, why) = session(dir.path(), &done);
    assert_eq!(code, 0, "{said} {why}");
    let history = run(dir.path(), &["logs", &id]).1;
    assert!(
        history.contains("mine") && !history.contains("stolen"),
        "{history}"
    );
    let _ = following[1].0.kill();
    let _ = following[1].0.wait();
}

/// Pi runs only for somebody at this machine's terminal. A device cannot say that it is one.
#[test]
fn a_device_cannot_pass_for_somebody_at_the_terminal() {
    let (dir, repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    configure(dir.path(), None);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let mut start = command(
        dir.path(),
        "",
        &[
            "exec",
            "--project",
            &project,
            "--harness",
            "pi",
            "--pass-env",
            "FAKE_TURNS_LOG",
            "hello",
        ],
    );
    start.env("FAKE_TURNS_LOG", &log);
    let (code, shown) = at_terminal(start);
    assert_eq!(code, 0, "{shown}");
    let from = shown.find("agt_").unwrap();
    let on_pi = shown[from..from + 30].to_owned();
    let on_codex = turn(dir.path(), &["exec", "--project", &project, "fake:edit a"]);
    let (device, _) = paired(dir.path(), "all", &[]);
    let write = r#"fake:files [["sei_write", {"path": "made.txt", "content": "far"}]]"#;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let home = device.path().join("space");
        let mut link = sei_link::spaces::connect(&home, "work").await.unwrap();
        for (n, (method, params)) in [
            (
                "agent.send",
                serde_json::json!({ "target": on_pi, "content": write, "interactive": true, "background": false }),
            ),
            (
                "agent.switch_provider",
                serde_json::json!({ "target": on_codex, "harness": "pi", "interactive": true }),
            ),
            (
                "session.resume",
                serde_json::json!({ "target": on_pi, "prompt": write, "interactive": true }),
            ),
            (
                "session.exec",
                serde_json::json!({ "project_id": project, "harness": "pi", "prompt": write, "interactive": true }),
            ),
            (
                "agent.purge",
                serde_json::json!({ "target": on_codex, "step": "review" }),
            ),
            (
                "agent.purge",
                serde_json::json!({ "target": on_codex, "step": "allow", "interactive": true }),
            ),
            (
                "diary.erase_event",
                serde_json::json!({ "event_id": "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV", "step": "run", "interactive": true }),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            match link.call_keyed(method, params, Some(format!("k{n}"))).await {
                Err(LinkError::Refused(e)) => assert_eq!(e.code, ErrorCode::ScopeForbidden, "{method}"),
                got => panic!("{method}: {got:?}"),
            }
        }
    });
    assert!(!repo.join("made.txt").exists());
    assert!(waiting(dir.path(), &on_pi).is_empty());
}

/// A phone gets the start of what is large, and all of it only when it asks.
#[test]
fn bounded_payload_wire_projection_truncates_over_16kb_and_lazy_fetches_full_body() {
    use sha2::{Digest, Sha256};
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    configure(dir.path(), None);
    let _daemon = resident(dir.path(), &dir.path().join("turns.log"));
    let id = turn(dir.path(), &["exec", "--project", &project, "fake:sizes"]);
    let (device, _) = paired(dir.path(), "phone", &["--scope", &project]);
    let (stranger, _) = paired(
        dir.path(),
        "stranger",
        &["--scope", &{
            let other = dir.path().join("other");
            git_repo(&other);
            add(dir.path(), &other)
        }],
    );
    let output = |lines: u32| (0..lines).map(|n| format!("{n}\n")).collect::<String>();
    let whole = [output(10), output(9_000), output(200_000)];
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let connect = async |device: &Path| {
            let home = device.join("space");
            sei_link::spaces::connect(&home, "work").await.unwrap()
        };
        let mut link = connect(device.path()).await;
        let mut results = Vec::new();
        let params = serde_json::json!({ "target": id, "follow": false });
        let got = link.call_streaming("session.attach", params, None, |topic, data| {
            if topic == "agent.event" && data["event"]["kind"] == "tool.result" {
                assert!(data.to_string().len() < 20 * 1024, "too much at once");
                results.push(data["event"].clone());
            }
        });
        got.await.unwrap();
        assert_eq!(results.len(), 3);
        // What is small comes as it is.
        assert!(results[0]["payload_json"]["truncated"].is_null());
        let to = device.path().join("output");
        let part = device.path().join("output.part");
        for (result, whole) in results.iter().zip(&whole).skip(1) {
            let (event, payload) = (result["id"].as_str().unwrap(), &result["payload_json"]);
            assert_eq!(payload["truncated"], true);
            assert_eq!(payload["byte_length"], whole.len());
            let head = payload["head"].as_str().unwrap();
            assert!(head.starts_with("0\n1\n") && head.len() <= 16 * 1024);
            let digest = format!("{:x}", Sha256::digest(whole));
            assert_eq!(payload["sha256"], digest);

            link.fetch(&id, event, &to).await.unwrap();
            assert!(fs::read(&to).unwrap() == whole.as_bytes() && !part.exists());
            // It goes on after what an earlier try got, unless that was wrong.
            fs::remove_file(&to).unwrap();
            fs::write(&part, &whole[..whole.len() / 2]).unwrap();
            link.fetch(&id, event, &to).await.unwrap();
            assert!(fs::read(&to).unwrap() == whole.as_bytes());
            fs::remove_file(&to).unwrap();
            fs::write(&part, "7".repeat(whole.len() / 2)).unwrap();
            assert!(link.fetch(&id, event, &to).await.is_err());
            assert!(!to.exists() && !part.exists(), "nothing wrong is kept");
            link = connect(device.path()).await;

            // Who has no access to the Session learns nothing, not even that it is there.
            let mut other = connect(stranger.path()).await;
            let none = device.path().join("none");
            match other.fetch(&id, event, &none).await {
                Err(LinkError::Refused(e)) => assert_eq!(e.code, ErrorCode::ScopeForbidden),
                got => panic!("{got:?}"),
            }
            assert!(!none.exists());
        }

        // Here on the machine all that a fact holds comes at once.
        let home = dir.path().join("space");
        let link = sei_link::local::connect(&home, false, None).await;
        let params = serde_json::json!({ "target": id, "follow": false });
        let mut local = Vec::new();
        let mut link = link.unwrap().unwrap();
        let got = link.call_streaming("session.attach", params, None, |_, data| {
            if data["event"]["kind"] == "tool.result" {
                let blocks = &data["event"]["payload_json"]["content_blocks"];
                local.push(blocks[0]["text"].as_str().unwrap().to_owned());
            }
        });
        got.await.unwrap();
        assert!(local[..2] == whole[..2]);
    });
}

/// A Space as version 0.1.0 left it, with a phone and a machine that works for it.
fn from_before_the_upgrade(dir: &Path) {
    use std::os::unix::fs::DirBuilderExt;
    let mut private = fs::DirBuilder::new();
    private.mode(0o700).create(dir.join("space")).unwrap();
    let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    db.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; PRAGMA application_id=0x53454931;")
        .unwrap();
    let store = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sei-store");
    let steps = fs::read_dir(store.join("migrations")).unwrap();
    let mut steps: Vec<_> = steps.map(|step| step.unwrap().path()).collect();
    // One of them only completes a database that is older still.
    let batch_proof = "0001_upgrade_batch_proof.sql";
    steps.retain(|step| step.extension().is_some_and(|kind| kind == "sql"));
    steps.retain(|step| !step.ends_with(batch_proof));
    steps.sort();
    let new = steps
        .iter()
        .position(|step| step.ends_with("0035_endpoint_id.sql"));
    let new = new.unwrap();
    for step in &steps[..new] {
        db.execute_batch(&fs::read_to_string(step).unwrap())
            .unwrap();
    }
    // These rows are as they became. Nothing may follow from them again.
    let triggers = rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER;
    db.set_db_config(triggers, false).unwrap();
    let rows = fs::read_to_string(store.join("tests/fixtures/made-by-0.1.0.sql")).unwrap();
    let all = format!(
        "PRAGMA foreign_keys=OFF; {rows} PRAGMA user_version={};",
        new + 1
    );
    db.execute_batch(&all).unwrap();
}

/// What such a device kept in the folder `space`.
fn known_before_the_upgrade(space: &Path) {
    fs::create_dir_all(space).unwrap();
    let key = "Z2DnvP2hOhUPFUC2r5ha76nsIPdQd/BVHLEKR5/VqAg=";
    let known = serde_json::json!({ "spaces": [{
        "name": "work", "key": key, "device_key": key, "direct": ["ws://127.0.0.1:1"],
        "space_id": "spc_01MAS9XEE0M9PFYHPGJT4KEX1A", "signing": key, "generation": 1,
    }] });
    let file = space.join("spaces.json");
    fs::write(&file, known.to_string()).unwrap();
    use std::os::unix::fs::PermissionsExt;
    for (path, mode) in [(space, 0o700), (&file, 0o600)] {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// Ends with the test, also when that fails.
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn devices_and_workers_from_before_the_upgrade_go_on_as_themselves_once_paired_again() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    from_before_the_upgrade(dir);
    configure(dir, None);
    let done = |home: &Path, args: &[&str]| {
        let (code, told, said) = run(home, args);
        assert_eq!(code, 0, "{args:?}: {said}");
        told
    };
    // It has a chat that is not to be asked.
    done(dir, &["daemon", "start", "--offline"]);
    let _stop = Resident(dir.to_owned());
    let before = devices(dir);
    let list = done(dir, &["device", "list"]);
    let again = |device: &serde_json::Value| {
        let id = device["id"].as_str().unwrap();
        assert_eq!(device["revoked_at"], serde_json::Value::Null);
        assert!(
            list.contains(&format!("sei device pair --replace {id}")),
            "{list}"
        );
        let made = done(dir, &["device", "pair", "--replace", id, "--json"]);
        let made: serde_json::Value = serde_json::from_str(&made).unwrap();
        made["link"].as_str().unwrap().to_owned()
    };
    let of = |kind: &str| {
        before
            .iter()
            .find(|one| one["device_kind"] == kind)
            .unwrap()
    };

    let phone = tempfile::tempdir().unwrap();
    known_before_the_upgrade(&phone.path().join("space"));
    let (code, _, said) = there(phone.path(), &["agents"]);
    assert!(code != 0 && said.contains("paired once more"), "{said}");
    assert!(done(phone.path(), &["space", "list"]).contains("paired again"));
    // An invitation that does not work costs it nothing.
    let mut wrong = Offer::parse(&again(of("cli"))).unwrap();
    wrong.token = "0".repeat(64);
    let add = ["space", "add", &wrong.link().unwrap(), "--name", "work"];
    assert_eq!(run(phone.path(), &add).0, 3);
    assert!(done(phone.path(), &["space", "list"]).contains("paired again"));
    // The name is not taken by what is of no use any more.
    done(
        phone.path(),
        &["space", "add", &again(of("cli")), "--name", "work"],
    );
    assert_eq!(there(phone.path(), &["agents"]).0, 0);
    assert!(!done(phone.path(), &["space", "list"]).contains("paired again"));

    let hosts = || -> serde_json::Value {
        serde_json::from_str(&done(dir, &["worker", "list", "--json"])).unwrap()
    };
    let build = |hosts: &serde_json::Value| {
        let mut all = hosts["workers"].as_array().unwrap().iter();
        all.find(|one| one["name"] == "build").unwrap().clone()
    };
    let was = build(&hosts());
    let machine = tempfile::tempdir_in("/tmp").unwrap();
    known_before_the_upgrade(&machine.path().join("space/worker"));
    done(machine.path(), &["worker", "join", &again(of("worker"))]);
    let mut runs = command(machine.path(), "hang", &["worker", "run", "--turns", "3"]);
    let mut runs = Running(runs.stderr(Stdio::null()).spawn().unwrap());
    wait_for("the machine to say what it has", || {
        build(&hosts())["facts"]["turns"] == 3
    });
    let is = build(&hosts());
    assert_eq!(
        (&is["host_id"], &is["workspaces"]),
        (&was["host_id"], &was["workspaces"])
    );
    assert_eq!(is["workspaces"], 1);

    let after = devices(dir);
    assert_eq!(after.len(), before.len());
    for (is, was) in after.iter().zip(&before) {
        for same in ["id", "label", "scopes_json", "created_at"] {
            assert_eq!(is[same], was[same]);
        }
        assert_eq!(is["needs_pairing"], false);
    }
    // Once it is let go it does not try to come back.
    done(dir, &["worker", "remove", "build", "--force"]);
    wait_for("it to end", || runs.0.try_wait().unwrap().is_some());
    assert!(!runs.0.wait().unwrap().success());
}
