//! The client library against a real daemon, over a network that fails.
use super::*;
use sei_client::{Client, DeviceKind, Error, Kept, Revoked, Seen};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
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
pub(super) struct Trouble {
    /// What comes back is lost, for as long as this is so.
    pub(super) deaf: AtomicBool,
    /// So many came until now, and only the later ones have that trouble.
    pub(super) came: AtomicUsize,
    pub(super) spared: AtomicUsize,
    /// End what goes over it now.
    pub(super) cut: tokio::sync::Notify,
}

/// A way to `to` that can fail.
pub(super) async fn wire(to: String) -> (String, Arc<Trouble>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let trouble = Arc::<Trouble>::default();
    let how = trouble.clone();
    tokio::spawn(async move {
        while let Ok((near, _)) = listener.accept().await {
            let (to, how) = (to.clone(), how.clone());
            let number = how.came.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let is_deaf = || {
                    let later = number >= how.spared.load(Ordering::SeqCst);
                    later && how.deaf.load(Ordering::SeqCst)
                };
                let far = tokio::net::TcpStream::connect(to).await.unwrap();
                let (mut near_read, mut near_write) = near.into_split();
                let (mut far_read, mut far_write) = far.into_split();
                let back = async {
                    let (mut buffer, mut lost) = (vec![0; 64 * 1024], false);
                    while let Ok(n @ 1..) = far_read.read(&mut buffer).await {
                        lost |= is_deaf();
                        // Once something is missing, the rest is of no use.
                        if lost && !is_deaf() {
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
pub fn history(dir: &Path, session: &str) -> Vec<String> {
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
        let server = page::relay_at(listener, &far_end).await;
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
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = format!("http://{}", listener.local_addr().unwrap());
    let server = runtime.block_on(page::relay_at(listener, &relay));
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
        let (other, _) = page::relay(None, None);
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

/// As Windows and the Linux on it: the same project, the same device, one application.
#[test]
fn what_is_meant_for_one_of_two_spaces_never_gets_to_the_other() {
    let spaces = [space(), space(), space()];
    let homes = [0, 1, 2].map(|n: usize| spaces[n].0.path());
    let logs = homes.map(|home| home.join("turns.log"));
    let start = |n: usize| {
        let origin = ["remote", "add", "origin", "https://example.com/demo.git"];
        push::git(&spaces[n].1, &origin);
        allow(homes[n], &spaces[n].2, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
        resident(homes[n], &logs[n])
    };
    remote::configure(homes[0], None);
    remote::configure(homes[1], None);
    let _windows = start(0);
    let linux_daemon = start(1);
    let sessions = [0, 1].map(|n| busy(homes[n], &spaces[n].2, "fake:hold it", &logs[n]));
    let device = tempfile::tempdir().unwrap();
    let kept = device.path().join("space");
    let bots = |name: &str| remote::run(device.path(), &["--host", name, "bot", "list"]).0;
    let runtime = deck::runtime();
    runtime.block_on(async {
        for (home, name) in homes.iter().zip(["windows", "linux"]) {
            let link = remote::invite(home, &[]);
            let pair = sei_client::pair(&kept, &link, name, "app", DeviceKind::Desktop);
            pair.await.unwrap();
        }
        let known = sei_client::spaces(&kept).unwrap();
        assert_eq!([&*known[0].name, &*known[1].name], ["windows", "linux"]);
        assert!(known[0].space_id.is_some() && known[1].space_id.is_some());
        assert_ne!(known[0].space_id, known[1].space_id);
        let clients = ["windows", "linux"].map(|name| Client::new(&kept, Some(name)));
        let [windows, linux] = &clients;
        // Each is followed all the time, from where it was after every pause.
        let over = [0, 1].map(|_| Arc::new(AtomicBool::new(false)));
        let [in_windows, in_linux] = [0, 1].map(|n: usize| {
            let (client, session) = (clients[n].clone(), sessions[n].clone());
            let over = over[n].clone();
            tokio::spawn(async move {
                let (mut all, mut last) = (Vec::new(), None);
                loop {
                    let done = over.load(Ordering::SeqCst);
                    let following = client.follow(&session, last.clone());
                    while let Some((seen, cursor)) = following.next().await.unwrap() {
                        last = cursor;
                        if let Seen::Event { event, .. } = seen {
                            all.push(event["id"].as_str().unwrap().to_owned());
                        }
                    }
                    if done {
                        return all;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        });

        // One of them stops, and comes back while something is sent there. The other hears nothing.
        drop(linux_daemon);
        let say = |client: &Client, n: usize, text: &str| {
            let params = json!({ "target": sessions[n], "content": text });
            let client = client.clone();
            async move { (client.call("agent.send", params, Some(sei_client::new_key()))).await }
        };
        say(windows, 0, "for windows").await.unwrap();
        let sent = tokio::spawn(say(linux, 1, "fake:hold for linux"));
        let linux_daemon = resident(homes[1], &logs[1]);
        // It was told that the Space left, so it does not go on waiting for that one.
        let soon = tokio::time::timeout(Duration::from_secs(10), sent);
        soon.await.expect("it still waits").unwrap().unwrap();
        say(windows, 0, "for windows too").await.unwrap();
        assert_eq!(remote::run(homes[1], &["daemon", "upgrade"]).0, 0);
        let list = linux.call("bot.list", json!({}), None);
        list.await.unwrap();
        assert_eq!(waiting(homes[0], &sessions[0]).len(), 2);
        let asked = |n: usize| {
            let all = positions(homes[n], &sessions[n]).into_iter();
            all.filter(|(_, _, line)| line.contains("for linux"))
                .count()
        };
        assert_eq!([asked(0), asked(1)], [0, 1]);

        // The Session of the other one has another ID, and stopping one leaves the other at work.
        let stop = |n: usize| json!({ "session_id": sessions[n] });
        assert!(windows.call("session.stop", stop(1), None).await.is_err());
        linux.call("session.stop", stop(1), None).await.unwrap();
        over[1].store(true, Ordering::SeqCst);
        let all = in_linux.await.unwrap();
        assert_eq!(all, history(homes[1], &sessions[1]));
        assert_eq!(turns(&logs[0]).len(), 1, "it is still at work");
        assert_eq!(waiting(homes[0], &sessions[0]).len(), 2);
        windows.call("session.stop", stop(0), None).await.unwrap();
        over[0].store(true, Ordering::SeqCst);
        let all = in_windows.await.unwrap();
        assert_eq!(all, history(homes[0], &sessions[0]));

        // An address says nothing about who answers there.
        let swap = || {
            let file = kept.join("spaces.json");
            let mut known: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            let [one, two] = [0, 1].map(|n| known["spaces"][n]["addresses"].take());
            known["spaces"][0]["addresses"] = two;
            known["spaces"][1]["addresses"] = one;
            fs::write(&file, known.to_string()).unwrap();
        };
        swap();
        assert_ne!(bots("windows"), 0);
        assert_ne!(bots("linux"), 0);
        swap();
        assert_eq!(bots("linux"), 0);

        // The Linux was installed anew: another Space is at the same address.
        drop(linux_daemon);
        let config = "space/config.toml";
        fs::copy(homes[1].join(config), homes[2].join(config)).unwrap();
        let _anew = start(2);
        assert_ne!(bots("linux"), 0);
        assert_eq!(bots("windows"), 0);
        // It gets the name. What was open for the one before does not go to it.
        sei_client::forget(&kept, "linux").unwrap();
        let link = remote::invite(homes[2], &[]);
        let pair = sei_client::pair(&kept, &link, "linux", "app", DeviceKind::Desktop);
        pair.await.unwrap();
        let conflict = |e: Error| matches!(e, Error::Refused { code, .. } if code == "CONFLICT");
        assert!(conflict(say(linux, 1, "late").await.unwrap_err()));
        assert!(conflict(
            linux.follow(&sessions[1], None).next().await.unwrap_err()
        ));
        let input = json!({});
        assert!(conflict(deck::ask(linux, &input).await.unwrap_err()));
        let known = sei_client::spaces(&kept).unwrap();
        let anew = Client::new(&kept, Some("linux"));
        assert!(anew.call("bot.list", json!({}), None).await.is_ok());
        assert_eq!(known.len(), 2);
        assert!(windows.call("bot.list", json!({}), None).await.is_ok());
    });
}

/// Nothing of the first Space ended meanwhile, so what was open to it still is.
#[test]
fn a_client_goes_on_with_the_space_it_began_with_or_with_none() {
    let spaces = [space(), space()];
    let homes = [spaces[0].0.path(), spaces[1].0.path()];
    let up = homes.map(|home| {
        remote::configure(home, None);
        resident(home, &home.join("turns.log"))
    });
    let device = tempfile::tempdir().unwrap();
    let kept = device.path().join("space");
    // What was the folder of one Space is that of the other one now.
    let here = device.path().join("here");
    let lead_to = |home: &Path| {
        let _ = fs::remove_file(&here);
        std::os::unix::fs::symlink(home.join("space"), &here).unwrap();
    };
    lead_to(homes[0]);
    deck::runtime().block_on(async {
        let pair = async |home: &Path| {
            let link = remote::invite(home, &[]);
            let pair = sei_client::pair(&kept, &link, "work", "app", DeviceKind::Desktop);
            pair.await.unwrap();
        };
        pair(homes[0]).await;
        let clients = [
            Client::new(&kept, Some("work")),
            Client::new(&here, None),
            // This one keeps nothing open.
            Client::new(&here, None),
        ];
        let bots = async |client: &Client| client.call("bot.list", json!({}), None).await;
        let input = json!({});
        for client in &clients[..2] {
            bots(client).await.unwrap();
            let _ = deck::ask(client, &input).await.unwrap();
        }
        let last = &clients[2];
        let nothing = last.follow("ses_x", None).next().await.unwrap_err();
        assert!(!matches!(nothing, Error::Unreachable { .. }), "{nothing:?}");

        sei_client::forget(&kept, "work").unwrap();
        pair(homes[1]).await;
        lead_to(homes[1]);
        let conflict = |e: Error| match e {
            Error::Refused { code, .. } => assert_eq!(code, "CONFLICT"),
            e => panic!("{e:?}"),
        };
        let named = &clients[0];
        conflict(bots(named).await.unwrap_err());
        conflict(deck::ask(named, &input).await.unwrap_err());
        let id = "dev_01J00000000000000000000000";
        conflict(named.revoke(id, "phone").await.unwrap_err());
        // A local client must not leave a request in the replacement's folder, even with an
        // open connection to the original Space.
        conflict(clients[1].revoke(id, "phone").await.unwrap_err());
        assert_eq!(sei_client::revoking(&homes[1].join("space")).unwrap(), []);
        assert_eq!(sei_client::revoking(&kept).unwrap(), []);
        // It asks over what it has open, which leads to the one it began with.
        bots(&clients[1]).await.unwrap();
        conflict(bots(last).await.unwrap_err());
        conflict(deck::ask(last, &input).await.unwrap_err());
        for client in &clients {
            conflict(client.follow("ses_x", None).next().await.unwrap_err());
        }
        // Whoever begins now is with the new one.
        bots(&Client::new(&kept, Some("work"))).await.unwrap();
        bots(&Client::new(&here, None)).await.unwrap();
    });
    drop(up);
}

/// A phone was lost that two Spaces know, and one of them is off.
#[test]
fn a_device_is_revoked_only_where_the_space_says_so() {
    let spaces = [space(), space()];
    let homes = [spaces[0].0.path(), spaces[1].0.path()];
    let start = |home: &Path| resident(home, &home.join("turns.log"));
    homes.iter().for_each(|home| remote::configure(home, None));
    let _on = start(homes[0]);
    let off = start(homes[1]);
    let [desk, phone, other] = [0; 3].map(|_| tempfile::tempdir().unwrap());
    let runtime = deck::runtime();
    runtime.block_on(async {
        let ids = |home: &Path| -> Vec<String> {
            let all = remote::devices(home).into_iter();
            all.filter(|device| device["label"] == "phone")
                .map(|device| device["id"].as_str().unwrap().to_owned())
                .collect()
        };
        for (home, name) in homes.iter().zip(["on", "off"]) {
            let join = async |dir: &Path, label: &str, allow: &[&str]| {
                let link = remote::invite(home, allow);
                let pair = sei_client::pair(dir, &link, name, label, DeviceKind::Ios);
                pair.await.unwrap();
            };
            join(desk.path(), "desk", &["--allow", "all"]).await;
            join(phone.path(), "phone", &[]).await;
        }
        let (on, off_id) = (ids(homes[0])[0].clone(), ids(homes[1])[0].clone());
        // Another one of the same name, that may only read.
        let link = remote::invite(homes[0], &["--allow", "workspace.read"]);
        let pair = sei_client::pair(other.path(), &link, "on", "phone", DeviceKind::Ios);
        pair.await.unwrap();
        let works = async |dir: &Path, name: &str| {
            let client = Client::new(dir, Some(name));
            client.call("bot.list", json!({}), None).await.is_ok()
        };
        let revoke = async |dir: &Path, name: &str, id: &str| {
            let client = Client::new(dir, Some(name));
            client.revoke(id, "phone").await.unwrap()
        };
        let left = |dir: &Path| sei_client::revoking(dir).unwrap();

        // Who may not do that is told so, and nothing changes.
        let said = revoke(other.path(), "on", &on).await;
        assert!(matches!(said, Revoked::Refused { .. }), "{said:?}");
        assert!(left(other.path())[0].refused.is_some());
        assert!(works(phone.path(), "on").await);
        let client = Client::new(other.path(), Some("on"));
        client.give_up(&on).unwrap();
        assert_eq!(left(other.path()), []);

        let seen = |home: &Path, id: &str| {
            let all = remote::devices(home).into_iter();
            let device = all.into_iter().find(|device| device["id"] == id).unwrap();
            (
                device["last_seen_at"].clone(),
                !device["revoked_at"].is_null(),
            )
        };
        let (before, _) = seen(homes[1], &off_id);
        drop(off);
        let said = revoke(desk.path(), "off", &off_id).await;
        assert!(matches!(said, Revoked::Unknown { .. }), "{said:?}");
        assert_eq!(revoke(desk.path(), "on", &on).await, Revoked::Yes);
        assert!(!works(phone.path(), "on").await);
        assert!(works(other.path(), "on").await);
        // The application starts again, and knows which one is still to be done.
        let still = left(desk.path());
        assert_eq!((&*still[0].space, &*still[0].device_id), ("off", &*off_id));
        assert_eq!((&*still[0].label, &still[0].refused), ("phone", &None));
        assert_eq!(still.len(), 1);

        // Whoever starts that Space can have it done before the phone gets in, which tries all the time.
        let tries = {
            let dir = phone.path().to_owned();
            tokio::spawn(async move {
                let client = Client::new(dir, Some("off"));
                while !matches!(
                    client.call("bot.list", json!({}), None).await,
                    Err(Error::Refused { code, .. }) if code == "DEVICE_REVOKED"
                ) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
        };
        let stop = Resident(homes[1].to_owned());
        // Nobody asks for it once this runs.
        let args = ["daemon", "run", "--revoke", &off_id];
        let mut up = command(homes[1], "hang", &args).spawn().unwrap();
        let shut_out = tokio::time::timeout(Duration::from_secs(60), tries).await;
        shut_out.expect("it is let in").unwrap();
        let (last, revoked) = seen(homes[1], &off_id);
        assert!(revoked && last == before, "it got in: {last} {before}");
        // It runs already.
        let args = ["daemon", "start", "--revoke", &off_id];
        let (code, _, why) = remote::run(homes[1], &args);
        assert_eq!(code, 0, "{why}");
        // To ask again is safe, and now that Space says so.
        assert_eq!(revoke(desk.path(), "off", &off_id).await, Revoked::Yes);
        assert_eq!(left(desk.path()), []);
        // One that is not there does not keep the next one in.
        let link = remote::invite(homes[1], &[]);
        let pair = sei_client::pair(other.path(), &link, "off", "third", DeviceKind::Ios);
        pair.await.unwrap();
        assert!(works(other.path(), "off").await);
        let all = remote::devices(homes[1]);
        let third = all
            .iter()
            .find(|device| device["label"] == "third")
            .unwrap();
        let third = third["id"].as_str().unwrap();
        let unknown = "dev_01J00000000000000000000000";
        let args = ["daemon", "start", "--revoke", unknown, "--revoke", third];
        let (code, said, why) = remote::run(homes[1], &args);
        assert!(code != 0 && why.contains(unknown), "{why}");
        assert!(said.contains(third), "{said}");
        assert!(!works(other.path(), "off").await);
        drop(stop);
        up.wait().unwrap();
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
        &[
            "--verify",
            "sh tests/strict.sh",
            "--no-wait",
            "--no-sandbox",
        ],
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
