//! The client library against a real daemon, over a network that fails.
use super::*;
use sei_client::{Client, DeviceKind, Error, Seen};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PASS_ON: u8 = 0;
/// Break the connection once the Space answers, so the answer is lost.
const LOSE_ANSWER: u8 = 1;
/// Break the connection now.
const CUT: u8 = 2;

/// A way to `to` that can fail.
async fn wire(to: String) -> (String, Arc<AtomicU8>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let mode = Arc::new(AtomicU8::new(PASS_ON));
    let how = mode.clone();
    tokio::spawn(async move {
        while let Ok((near, _)) = listener.accept().await {
            let (to, how) = (to.clone(), how.clone());
            tokio::spawn(async move {
                let far = tokio::net::TcpStream::connect(to).await.unwrap();
                let (mut near_read, mut near_write) = near.into_split();
                let (mut far_read, mut far_write) = far.into_split();
                let mut buffer = vec![0; 64 * 1024];
                let back = async {
                    loop {
                        let n = tokio::select! {
                            n = far_read.read(&mut buffer) => n.unwrap_or(0),
                            () = tokio::time::sleep(Duration::from_millis(10)) => {
                                if how.load(Ordering::SeqCst) == CUT { return }
                                continue;
                            }
                        };
                        if n == 0 || how.load(Ordering::SeqCst) != PASS_ON {
                            return;
                        }
                        near_write.write_all(&buffer[..n]).await.unwrap();
                    }
                };
                tokio::select! {
                    () = back => {}
                    _ = tokio::io::copy(&mut near_read, &mut far_write) => {}
                }
            });
        }
    });
    (format!("ws://{at}"), mode)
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
    remote::configure(dir.path(), None);
    let log = dir.path().join("turns.log");
    let _daemon = resident(dir.path(), &log);
    let session = busy(dir.path(), &project, "migrate the db", &log);
    let device = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let all = runtime.block_on(async {
        let link = remote::invite(dir.path(), &[]);
        let pair =
            async || sei_client::pair(device.path(), &link, "work", "app", DeviceKind::Ios).await;
        pair().await.unwrap();
        // The name is taken, and nothing was asked.
        assert!(matches!(pair().await, Err(Error::Local { .. })));
        let known = device.path().join("spaces.json");
        let file = || -> Value { serde_json::from_slice(&fs::read(&known).unwrap()).unwrap() };
        let straight = file()["spaces"][0]["direct"][0]
            .as_str()
            .unwrap()
            .to_owned();
        let (way, mode) = wire(straight.replace("ws://", "")).await;
        // The Space says each time where it is, so only the next connection goes this way.
        let detour = || {
            let mut file = file();
            file["spaces"][0]["direct"] = json!([way]);
            fs::write(&known, file.to_string()).unwrap();
        };
        let client = Client::new(device.path(), Some("work"));
        detour();
        let list = client.call("agent.queue_list", json!({ "target": session }), None);
        assert_eq!(list.await.unwrap()["items"], json!([]));
        detour();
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
                // The Space takes the message, and its answer never comes.
                mode.store(LOSE_ANSWER, Ordering::SeqCst);
                let params = json!({ "target": session, "content": "then test it" });
                let sent = client.call("agent.send", params, Some(sei_client::new_key()));
                sent.await.unwrap();
                mode.store(CUT, Ordering::SeqCst);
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

/// `SEI_SWIFT_APP` is `sdk.swift` built with the package for Swift; see `scripts/check-swift.sh`.
#[test]
fn an_application_in_swift_uses_the_package_made_for_it() {
    let Some(app) = std::env::var_os("SEI_SWIFT_APP") else {
        eprintln!("skipped: SEI_SWIFT_APP is not set");
        return;
    };
    let device = tempfile::tempdir().unwrap();
    let mut swift = Command::new(app);
    swift.arg(device.path());
    seen_by(swift);
}
