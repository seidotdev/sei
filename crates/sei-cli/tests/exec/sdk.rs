//! The client library against a real daemon, over a network that fails.
use super::*;
use sei_client::{Client, DeviceKind, Error, Kept, Seen};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// What an application has of its own to keep secrets in.
#[derive(Clone, Default)]
struct Vault(Arc<std::sync::Mutex<Option<String>>>);

impl sei_client::Vault for Vault {
    fn load(&self) -> std::io::Result<Option<String>> {
        Ok(self.0.lock().unwrap().clone())
    }

    fn save(&self, text: &str) -> std::io::Result<()> {
        *self.0.lock().unwrap() = Some(text.to_owned());
        Ok(())
    }
}

/// How a way fails.
#[derive(Default)]
struct Trouble {
    /// What comes back is lost, for as long as this is so.
    deaf: AtomicBool,
    /// End what goes over it now.
    cut: tokio::sync::Notify,
}

/// A way to `to` that can fail.
async fn wire(to: String) -> (String, Arc<Trouble>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let trouble = Arc::<Trouble>::default();
    let how = trouble.clone();
    tokio::spawn(async move {
        while let Ok((near, _)) = listener.accept().await {
            let (to, how) = (to.clone(), how.clone());
            tokio::spawn(async move {
                let far = tokio::net::TcpStream::connect(to).await.unwrap();
                let (mut near_read, mut near_write) = near.into_split();
                let (mut far_read, mut far_write) = far.into_split();
                let back = async {
                    let (mut buffer, mut lost) = (vec![0; 64 * 1024], false);
                    while let Ok(n @ 1..) = far_read.read(&mut buffer).await {
                        lost |= how.deaf.load(Ordering::SeqCst);
                        // Once something is missing, the rest is of no use.
                        if lost && !how.deaf.load(Ordering::SeqCst) {
                            return;
                        }
                        if !lost && near_write.write_all(&buffer[..n]).await.is_err() {
                            return;
                        }
                    }
                };
                tokio::select! {
                    () = back => {}
                    _ = tokio::io::copy(&mut near_read, &mut far_write) => {}
                    () = how.cut.notified() => {}
                }
            });
        }
    });
    (format!("http://{at}"), trouble)
}

/// The IDs in the Session's history, in order.
fn history(dir: &Path, session: &str) -> Vec<String> {
    let rows = positions(dir, session).into_iter();
    rows.map(|(_, _, rest)| rest.split_whitespace().nth(1).unwrap().to_owned())
        .collect()
}

#[test]
fn a_client_goes_on_over_a_network_that_fails_and_nothing_happens_twice() {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let runtime = deck::runtime();
    // Everything goes through a relay, and from the device to there over a wire that fails.
    let (_server, relay, far_end, wire) = runtime.block_on(async {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap().to_string();
        let (far_end, trouble) = wire(at.clone()).await;
        let server = quic::relay_at(listener, &far_end).await;
        (server, format!("http://{at}"), far_end, trouble)
    });
    let _far = remote::configure_far(dir.path(), Some(&relay));
    let config = dir.path().join("space/config.toml");
    let mut config = fs::OpenOptions::new().append(true).open(config).unwrap();
    std::io::Write::write_fmt(
        &mut config,
        format_args!("public_endpoint = \"{far_end}\"\n"),
    )
    .unwrap();
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let session = busy(dir.path(), &project, "migrate the db", &log);
    let device = tempfile::tempdir().unwrap();
    let all = runtime.block_on(async {
        let link = remote::invite(dir.path(), &[]);
        let pair =
            async || sei_client::pair(device.path(), &link, "work", "app", DeviceKind::Ios).await;
        pair().await.unwrap();
        // The name is taken, and nothing was asked.
        assert!(matches!(pair().await, Err(Error::Local { .. })));
        let client = Client::new(device.path(), Some("work"));
        let list = client.call("agent.queue_list", json!({ "target": session }), None);
        assert_eq!(list.await.unwrap()["items"], json!([]));
        assert_eq!(remote::devices(dir.path())[0]["way"], "relay");
        let following = client.follow(&session, None);
        let next = async || {
            let next = tokio::time::timeout(Duration::from_secs(30), following.next());
            next.await.expect("it stopped").unwrap()
        };
        let (mut all, mut live, mut cut) = (Vec::new(), String::new(), None);
        while let Some((seen, cursor)) = next().await {
            match seen {
                Seen::Event { event, .. } => all.push(event["id"].as_str().unwrap().to_owned()),
                Seen::Text { text, replace, .. } => {
                    if replace {
                        live.clear();
                    }
                    live.push_str(&text);
                }
                Seen::CaughtUp if cut.is_some() => {
                    let stop = json!({ "session_id": session });
                    client.call("session.stop", stop, None).await.unwrap();
                }
                Seen::Settled { status } => {
                    assert_eq!(status, "idle");
                    assert!(cursor.is_some(), "the next one goes on from the end");
                }
                _ => {}
            }
            if cut.is_none() && live.contains("Applying migration 3") {
                // A short break is not even seen.
                wire.cut.notify_waiters();
                let list = client.call("agent.queue_list", json!({ "target": session }), None);
                assert_eq!(list.await.unwrap()["items"], json!([]));
                // The Space takes the message, and its answer never comes. Nor does it that the Space
                // ends the connection.
                wire.deaf.store(true, Ordering::SeqCst);
                let params = json!({ "target": session, "content": "then test it" });
                let sent = client.call("agent.send", params, Some(sei_client::new_key()));
                let (home, to, wire) = (dir.path().to_owned(), session.clone(), wire.clone());
                let lost = tokio::task::spawn_blocking(move || {
                    wait_for("the message", || waiting(&home, &to).len() == 1);
                    let id = remote::devices(&home)[0]["id"].clone();
                    let access = ["device", "access", id.as_str().unwrap(), "--allow", "all"];
                    assert_eq!(remote::run(&home, &access).0, 0);
                    wire.deaf.store(false, Ordering::SeqCst);
                });
                let (sent, lost) = tokio::join!(sent, lost);
                sent.unwrap();
                lost.unwrap();
                cut = Some((cursor, all.len()));
            }
        }
        let (cursor, shown) = cut.expect("it was never cut");
        // Somebody else goes on from there.
        let later = client.follow(&session, cursor);
        let mut rest = Vec::new();
        while let Some((seen, _)) = later.next().await.unwrap() {
            if let Seen::Event { event, .. } = seen {
                rest.push(event["id"].as_str().unwrap().to_owned());
            }
        }
        assert!(!rest.is_empty() && rest == all[shown..], "{rest:?} {all:?}");
        // An application that keeps its secrets elsewhere has them there, and in no file.
        let vault = Vault::default();
        let kept = Kept::new(vault.clone());
        let link = remote::invite(dir.path(), &[]);
        let again = async || kept.pair(&link, "mine", "app", DeviceKind::Ios).await;
        again().await.unwrap();
        assert!(matches!(again().await, Err(Error::Local { .. })));
        // Another start of it finds the Space again.
        let kept = Kept::new(vault.clone());
        assert_eq!(kept.paired().unwrap(), ["mine"]);
        let list = json!({ "target": session });
        let client = kept.client("mine");
        let list = client.call("agent.queue_list", list, None);
        assert!(list.await.unwrap()["items"].is_array());
        assert!(
            vault
                .0
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .contains("space_id")
        );
        kept.forget("mine").unwrap();
        assert_eq!(kept.paired().unwrap(), [""; 0]);
        // Without a key nobody can know, so it is not asked again. What was refused stays so.
        let refused = client.call("project.add", json!({}), None).await;
        let Err(Error::Refused { code, .. }) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(code, "SCOPE_FORBIDDEN");
        all
    });
    assert_eq!(waiting(dir.path(), &session).len(), 1);
    assert_eq!(all, history(dir.path(), &session));
}

#[test]
fn one_application_uses_five_spaces_at_once_and_a_relay_that_dies_ends_none_of_it() {
    let runtime = deck::runtime();
    let (server, relay, _) = runtime.block_on(quic::relay());
    let spaces: Vec<_> = std::iter::repeat_with(space).take(5).collect();
    let homes: Vec<_> = spaces.iter().map(|(dir, ..)| dir.path()).collect();
    let _daemons: Vec<_> = (homes.iter())
        .map(|home| {
            remote::configure(home, Some(&relay));
            resident(home, &home.join("turns.log"))
        })
        .collect();
    let device = tempfile::tempdir().unwrap();
    runtime.block_on(async {
        let mut clients = Vec::new();
        for (n, home) in homes.iter().enumerate() {
            let (link, name) = (remote::invite(home, &[]), format!("space-{n}"));
            let pair = sei_client::pair(device.path(), &link, &name, "app", DeviceKind::Ios);
            pair.await.unwrap();
            clients.push(Client::new(device.path(), Some(&name)));
        }
        let all_answer = async || {
            let asked = clients.iter().map(async |client| {
                let list = client.call("bot.list", json!({}), None).await;
                list.unwrap()
            });
            futures_util::future::join_all(asked).await
        };
        all_answer().await;
        let known: Vec<_> = homes.iter().map(|home| remote::devices(home)).collect();
        let keys: std::collections::BTreeSet<_> = known
            .iter()
            .map(|all| all[0]["endpoint_id"].as_str())
            .collect();
        assert_eq!(keys.len(), 5, "they could tell that it is one device");
        assert!(known.iter().all(|all| all[0]["way"] == "lan"), "{known:?}");
        server.shutdown().await.unwrap();
        all_answer().await;
        // Its connection ends. An application that only sends HTTP hears of the new relay as well.
        let (_other, other, _) = quic::relay().await;
        let set = ["space", "set-relay", &other];
        assert_eq!(remote::run(homes[0], &set).0, 0);
        wait_for("it to end", || {
            remote::devices(homes[0])[0]["way"].is_null()
        });
        deck::does(&clients[0], "query", "bot.list", json!({}))
            .await
            .unwrap();
        let known = fs::read_to_string(device.path().join("spaces.json")).unwrap();
        assert!(known.contains(&other), "{known}");
        all_answer().await;
    });
}

#[test]
fn a_device_compares_a_race_and_decides_until_it_is_revoked() {
    let (dir, t, up) = race::track("2");
    let log = t.home.join("turns.log");
    let _up = configure(&t.home, &log, up, "listen = \"127.0.0.1:0\"\n");
    let does = [
        ("good", "echo 3 >answer.txt"),
        ("bad", "echo 0 >answer.txt"),
    ];
    let prompt = t.prompt(&does);
    let args = [
        &[
            "exec",
            "--project",
            &t.project,
            "--race",
            "codex:good,codex:bad",
        ][..],
        &["--verify", "sh tests/strict.sh", "--no-wait"],
        &PASS,
        &[&prompt],
    ];
    let out = sei(&t.home, "hang", &args.concat());
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    let task = said.lines().next().unwrap().strip_prefix("race ").unwrap();
    wait_for("both to be judged", || {
        race::verdicts(&t.compare(task)) == ["passed", "failed"]
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let paired = async |more: &[&str]| {
        let link = remote::invite(dir.path(), more);
        let device = tempfile::tempdir().unwrap();
        let app = sei_client::pair(device.path(), &link, "work", "app", DeviceKind::Ios);
        app.await.unwrap();
        (Client::new(device.path(), Some("work")), device)
    };
    let code = |refused: Result<Value, Error>| match refused {
        Err(Error::Refused { code, .. }) => code,
        other => panic!("{other:?}"),
    };
    runtime.block_on(async {
        let (part, _part) = paired(&["--scope", &t.project]).await;
        let (whole, _whole) = paired(&[]).await;
        let about = json!({ "work_item_id": task });
        let seen = whole.call("race.get", about.clone(), None).await.unwrap();
        assert_eq!(seen, t.compare(task), "the same as on the machine itself");
        let board = whole
            .call("work_item.board", json!({}), None)
            .await
            .unwrap();
        assert!(board.to_string().contains(task), "{board}");
        for (method, params) in [
            ("work_item.goals", json!({})),
            ("gate.list", json!({})),
            ("result.list", json!({ "project_id": t.project })),
            ("review.get", about.clone()),
        ] {
            whole.call(method, params.clone(), None).await.unwrap();
            assert_eq!(
                code(part.call(method, params, None).await),
                "SCOPE_FORBIDDEN"
            );
        }
        let winner = race::of(&seen, 0, "workspace_id");
        let at = json!({ "workspace_id": winner });
        let made = whole.call("checkpoint.list", at, None).await.unwrap();
        let ids = made.as_array().unwrap().iter();
        let ids: Vec<_> = ids.map(|one| one["id"].clone()).collect();
        let between = json!({ "from": ids[0], "to": ids[ids.len() - 1] });
        let diff = whole.call("checkpoint.diff", between, None).await.unwrap();
        assert!(diff.to_string().contains("answer.txt"), "{diff}");
        assert_eq!(
            code(part.call("race.get", about.clone(), None).await),
            "SCOPE_FORBIDDEN"
        );

        let cards = whole.call("feed.list", json!({}), None).await.unwrap();
        let mut cards = cards["cards"].as_array().unwrap().iter();
        let card = cards.find(|card| card["kind"] == "race").unwrap();
        let answer =
            json!({ "card_id": card["card_id"], "version": card["version"], "choice": "1" });
        // It cannot start one, nor choose past the card.
        for method in ["race.start", "race.pick", "work_item.create"] {
            let asked = whole.call(method, about.clone(), Some(sei_client::new_key()));
            assert_eq!(code(asked.await), "SCOPE_FORBIDDEN", "{method}");
        }
        let key = sei_client::new_key();
        for _ in 0..2 {
            let given = whole.call("feed.respond", answer.clone(), Some(key.clone()));
            given.await.unwrap();
        }
        let race = whole.call("race.get", about.clone(), None).await.unwrap();
        assert_eq!(race["picked"], race["candidates"][0]["task_id"]);
        assert_eq!(race["picks"].as_array().unwrap().len(), 1, "{race}");

        // Without any device it would not even listen.
        let all = remote::devices(&t.home);
        let mut wholes = all
            .iter()
            .filter(|one| !one.to_string().contains(&t.project));
        let whole_id = wholes.next().unwrap()["id"].as_str().unwrap();
        assert!(wholes.next().is_none(), "{all:?}");
        assert_eq!(remote::run(&t.home, &["device", "revoke", whole_id]).0, 0);
        for (method, params) in [("race.get", about), ("feed.respond", answer)] {
            let asked = whole.call(method, params, Some(sei_client::new_key()));
            assert_eq!(code(asked.await), "DEVICE_REVOKED", "{method}");
        }
    });
    assert_eq!(t.compare(task)["picks"].as_array().unwrap().len(), 1);
}

/// What an application that is not in Rust saw of a Session it stopped. `command` gets the
/// invitation and the Session.
fn seen_by(mut command: Command) {
    let (dir, _repo, project) = space();
    allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    remote::configure(dir.path(), None);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let session = busy(dir.path(), &project, "migrate the db", &log);
    let link = remote::invite(dir.path(), &[]);
    // Only the applications that keep their secrets themselves use the second one.
    command.env("SECOND_LINK", remote::invite(dir.path(), &[]));
    let out = command.args([&link, &session]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    let all: Vec<String> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(waiting(dir.path(), &session).len(), 1);
    assert_eq!(all, history(dir.path(), &session));
}

/// `SEI_WEB_SDK` is a folder where the npm package is installed; see `scripts/check-web.sh`.
#[test]
fn a_web_page_does_the_same_with_the_package_made_for_it() {
    let Some(app) = std::env::var_os("SEI_WEB_SDK").map(PathBuf::from) else {
        eprintln!("skipped: SEI_WEB_SDK is not set");
        return;
    };
    let script = app.join("sdk.mjs");
    fs::write(&script, include_str!("sdk.mjs")).unwrap();
    let mut node = Command::new("node");
    node.arg(&script);
    seen_by(node);
}

/// A notice for a phone, which the applications below have to open.
const PUSH_EXAMPLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../conformance/push-1.0/example.txt"
);

/// `SEI_SWIFT_APP` is `sdk.swift` built with the package for Swift; see `scripts/check-swift.sh`.
#[test]
fn an_application_in_swift_uses_the_package_made_for_it() {
    let Some(app) = std::env::var_os("SEI_SWIFT_APP") else {
        eprintln!("skipped: SEI_SWIFT_APP is not set");
        return;
    };
    let device = tempfile::tempdir().unwrap();
    let mut swift = Command::new(app);
    swift.arg(device.path()).env("PUSH_EXAMPLE", PUSH_EXAMPLE);
    seen_by(swift);
}

/// `SEI_KOTLIN_APP` starts `sdk.kt` built with the package for Kotlin; see
/// `scripts/check-kotlin.sh`.
#[test]
fn an_application_in_kotlin_uses_the_package_made_for_it() {
    let Some(app) = std::env::var_os("SEI_KOTLIN_APP") else {
        eprintln!("skipped: SEI_KOTLIN_APP is not set");
        return;
    };
    let device = tempfile::tempdir().unwrap();
    let mut kotlin = Command::new(app);
    kotlin.arg(device.path()).env("PUSH_EXAMPLE", PUSH_EXAMPLE);
    seen_by(kotlin);
}
