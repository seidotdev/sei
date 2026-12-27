//! An application that knows nothing but `/ag-ui` and how to connect: a paired device, over the
//! network and a relay that reads along.
use super::*;
use sei_client::{Bytes, Client, DeviceKind, Error, Incoming, http};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The next piece of an answer, or `None` at its end.
async fn piece(body: &mut Incoming) -> Option<Result<Bytes, String>> {
    use http_body_util::BodyExt;
    let next = tokio::time::timeout(Duration::from_secs(60), body.frame());
    let next = next.await.expect("nothing more came")?;
    Some((next.map_err(|e| e.to_string())).map(|frame| frame.into_data().unwrap()))
}

pub(super) async fn ask(client: &Client, input: &Value) -> Result<(u16, String), Error> {
    let request = http::Request::post("/ag-ui")
        .header("content-type", "application/json")
        .body(Bytes::from(input.to_string()));
    let (head, mut body) = client.http(request.unwrap()).await?.into_parts();
    let mut said = Vec::new();
    while let Some(more) = piece(&mut body).await {
        said.extend(more.unwrap());
    }
    Ok((head.status.as_u16(), String::from_utf8(said).unwrap()))
}

/// The same, and once more if its connection was just being closed, as documented.
async fn again(client: &Client, input: &Value) -> Result<(u16, String), Error> {
    match ask(client, input).await {
        Err(Error::Unreachable { .. }) => ask(client, input).await,
        answer => answer,
    }
}

pub(super) fn input(kind: &str, operation: &str, with: &Value) -> Value {
    let mut sei =
        json!({ "version": "1.0", "kind": kind, "operation": operation, "arguments": with });
    if kind == "command" {
        sei["operationId"] = json!(sei_client::new_key());
    }
    json!({ "threadId": "system:deck", "runId": "r", "messages": [],
        "forwardedProps": { "sei": sei } })
}

/// The result, or the status and code of the refusal.
pub(super) async fn does(
    client: &Client,
    kind: &str,
    what: &str,
    with: Value,
) -> Result<Value, (u16, String)> {
    result(ask(client, &input(kind, what, &with)).await.unwrap())
}

fn result((status, said): (u16, String)) -> Result<Value, (u16, String)> {
    if status != 200 {
        let why: Value = serde_json::from_str(&said).unwrap();
        return Err((status, why["error"]["code"].as_str().unwrap().to_owned()));
    }
    let last = said.trim().rsplit("data: ").next().unwrap();
    let last: Value = serde_json::from_str(last).unwrap();
    assert_eq!(last["type"], "RUN_FINISHED", "{said}");
    Ok(last["result"].clone())
}

pub(super) async fn device(link: &str) -> (Client, tempfile::TempDir) {
    let device = tempfile::tempdir().unwrap();
    let paired = sei_client::pair(device.path(), link, "work", "deck", DeviceKind::Desktop);
    paired.await.unwrap();
    (Client::new(device.path(), Some("work")), device)
}

/// Everything that goes over a connection to `to`, in both directions and as it is.
pub(super) async fn tap(to: String) -> (String, Arc<Mutex<Vec<u8>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = listener.local_addr().unwrap();
    let heard = Arc::new(Mutex::new(Vec::new()));
    let tapped = heard.clone();
    tokio::spawn(async move {
        while let Ok((near, _)) = listener.accept().await {
            let far = tokio::net::TcpStream::connect(&to).await.unwrap();
            let (near, far) = (near.into_split(), far.into_split());
            for (mut from, mut into) in [(near.0, far.1), (far.0, near.1)] {
                let tapped = tapped.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0; 64 << 10];
                    while let Ok(n @ 1..) = from.read(&mut buffer).await {
                        tapped.lock().unwrap().extend(&buffer[..n]);
                        if into.write_all(&buffer[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    (format!("http://{at}"), heard)
}

pub(super) fn runtime() -> tokio::runtime::Runtime {
    let mut made = tokio::runtime::Builder::new_multi_thread();
    made.worker_threads(2).enable_all().build().unwrap()
}

#[test]
fn a_deck_works_through_a_relay_that_learns_nothing_and_never_in_the_open() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    let runtime = runtime();
    let (_server, relay, heard) = runtime.block_on(async {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (relay, heard) = tap(listener.local_addr().unwrap().to_string()).await;
        (page::relay_at(listener, &relay).await, relay, heard)
    });
    // Nobody can connect directly, as on another network, so the relay is what is left.
    let far = remote::configure_far(home, Some(&relay));
    let _up = resident(home, &home.join("turns.log"));
    agui::bot(home, "reader", &project);
    runtime.block_on(async {
        let link = remote::invite(home, &[]);
        let (_, dir) = device(&link).await;
        let way = || remote::devices(home)[0]["way"].clone();
        let mut told = String::new();
        for (n, word) in ["marker-first", "marker-second"].iter().enumerate() {
            // A client that only just started, each time.
            let client = Client::new(dir.path(), Some("work"));
            client.call("bot.list", json!({}), None).await.unwrap();
            let message = json!([{ "id": format!("m{n}"), "role": "user", "content": word }]);
            let input = json!({ "threadId": "@reader", "runId": "r", "messages": message });
            let (status, said) = ask(&client, &input).await.unwrap();
            assert_eq!(status, 200, "{said}");
            assert!(said.contains("RUN_FINISHED"), "{said}");
            told.push_str(&said);
            // All that is asked goes over one connection.
            let connections = || {
                let heard = heard.lock().unwrap();
                heard.windows(10).filter(|w| *w == b"GET /relay").count()
            };
            let before = connections();
            for _ in 0..5 {
                does(&client, "query", "bot.list", json!({})).await.unwrap();
            }
            assert!(before > 0 && connections() == before);
            assert_eq!(way(), "relay");
        }
        let at_relay = heard.lock().unwrap().clone();
        assert!(at_relay.len() > told.len(), "it went another way");
        for word in [
            "marker-first",
            "RUN_FINISHED",
            "TEXT_MESSAGE",
            "/ag-ui",
            "@reader",
        ] {
            let found = at_relay.windows(word.len()).any(|w| w == word.as_bytes());
            assert!(!found, "the relay read {word}");
        }
        // Without the verified connection, nothing answers on the network.
        let open = tokio::net::TcpStream::connect(far.local_addr().unwrap()).await;
        assert_eq!(
            open.unwrap_err().kind(),
            std::io::ErrorKind::ConnectionRefused
        );
        // Back on one network with it, the client goes there directly.
        drop(far);
        let client = Client::new(dir.path(), Some("work"));
        let start = Instant::now();
        loop {
            let _ = client.call("bot.list", json!({}), None).await;
            if way() == "lan" {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(30));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // It can name what it means, as on the command line.
        let named = |name: &str| does(&client, "query", "panel.list", json!({ "target": name }));
        assert!(named("@reader").await.is_ok());
        assert_eq!(named("@nobody").await.unwrap_err().0, 403);
    });
}

#[test]
fn each_right_is_given_and_taken_by_itself_on_every_way_in() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    remote::configure(home, None);
    let _up = agui::tested(home);
    let other = home.join("other");
    git_repo(&other);
    let private = add(home, &other);
    let later = home.join("later");
    git_repo(&later);
    let can = async |client: &Client| -> Vec<String> {
        let request = http::Request::get("/ag-ui/capabilities").body(Bytes::new());
        let mut body = client.http(request.unwrap()).await.unwrap().into_body();
        let mut said = Vec::new();
        while let Some(more) = piece(&mut body).await {
            said.extend(more.unwrap());
        }
        let said: Value = serde_json::from_slice(&said).unwrap();
        let sei = &said["custom"]["sei"];
        let known = remote::devices(home);
        assert!(known.iter().any(|one| one["id"] == sei["device"]), "{sei}");
        ["query", "command", "observe"]
            .iter()
            .flat_map(|kind| sei[kind].as_array().unwrap())
            .map(|one| one.as_str().unwrap().to_owned())
            .collect()
    };
    let forbidden = || Err((403, "SCOPE_FORBIDDEN".to_owned()));
    let invalid = || Err((400, "INVALID_PARAMS".to_owned()));
    let named = |list: &Value| -> Vec<String> {
        let all = list["projects"].as_array().or(list.as_array()).unwrap();
        (all.iter())
            .map(|one| one["project_id"].as_str().unwrap().to_owned())
            .collect()
    };
    runtime().block_on(async {
        // For one project: it does not even learn that there are others.
        let (part, _part) = device(&remote::invite(home, &["--scope", &project])).await;
        let seen = does(&part, "query", "project.list", json!({}))
            .await
            .unwrap();
        assert_eq!(named(&seen), [project.as_str()]);
        assert!(!seen.to_string().contains("other"), "{seen}");
        let old = part.call("project.list", json!({}), None).await.unwrap();
        assert_eq!(named(&old), [project.as_str()], "the older way in");
        for what in ["work_item.board", "device.list", "usage.get"] {
            assert_eq!(does(&part, "query", what, json!({})).await, forbidden());
        }
        let words = json!({ "query": "something" });
        let all = does(&part, "query", "diary.search", words.clone()).await;
        assert_eq!(all, forbidden());

        agui::bot(home, "hidden", &private);
        let refused = async |name: &str| {
            let look = input("query", "panel.list", &json!({ "target": name }));
            ask(&part, &look).await.unwrap()
        };
        let (status, said) = refused("@hidden").await;
        assert_eq!((status, said), refused("@nobody").await);
        assert_eq!(status, 403);

        // Only what was named.
        let allow = "workspace.read,gate.approve";
        let (few, _few) = device(&remote::invite(home, &["--allow", allow])).await;
        let list = can(&few).await;
        for (what, may) in [
            ("gate.resolve", true),
            ("project.list", true),
            ("surface.open", false),
            ("surface.list", false),
            ("agent.send", false),
            ("device.list", false),
            ("device.pair_create", false),
            ("project.register", false),
        ] {
            assert_eq!(list.iter().any(|one| one == what), may, "{what}");
        }
        assert_eq!(
            named(
                &does(&few, "query", "project.list", json!({}))
                    .await
                    .unwrap()
            )
            .len(),
            2
        );
        let id = |label: usize| {
            let all = remote::devices(home);
            all[label]["id"].as_str().unwrap().to_owned()
        };
        let fewer = id(1);
        let here = json!({ "path": later.to_str().unwrap() });
        for (what, with) in [
            ("project.register", here.clone()),
            ("device.pair_create", json!({})),
            ("device.revoke", json!({ "device_id": fewer })),
            (
                "surface.open",
                json!({ "workspace_id": "wks_01ARZ3NDEKTSV4RRFFQ69G5FAV" }),
            ),
        ] {
            let answer = does(&few, "command", what, with.clone()).await;
            assert_eq!(answer, forbidden(), "{what}");
            let old = few.call(what, with, Some(sei_client::new_key())).await;
            let refused =
                matches!(&old, Err(Error::Refused { code, .. }) if code == "SCOPE_FORBIDDEN");
            assert!(refused, "{what}: {old:?}");
        }

        // What it watches ends once its access changes, and it comes back with the new one.
        let watch = async |client: &Client| {
            let request = http::Request::post("/ag-ui")
                .header("content-type", "application/json")
                .body(Bytes::from(
                    input("observe", "feed.watch", &json!({})).to_string(),
                ));
            let mut body = client.http(request.unwrap()).await.unwrap().into_body();
            let first = piece(&mut body).await.unwrap().unwrap();
            assert!(first.starts_with(b"data: {\"type\":\"RUN_STARTED\""));
            body
        };
        let mut watched = watch(&few).await;
        let to = [
            "device",
            "access",
            &fewer,
            "--allow",
            "workspace.read,workspace.manage,workspace.write",
        ];
        assert_eq!(remote::run(home, &to).0, 0);
        let mut rest = Vec::new();
        let end = loop {
            match piece(&mut watched).await {
                Some(Ok(more)) => rest.extend(more),
                end => break end,
            }
        };
        assert!(matches!(end, Some(Err(_))), "it looked like a proper end");
        assert!(!String::from_utf8(rest).unwrap().contains("RUN_"));
        let register = input("command", "project.register", &here);
        result(again(&few, &register).await.unwrap()).unwrap();
        let seen = does(&few, "query", "project.list", json!({}))
            .await
            .unwrap();
        assert_eq!(named(&seen).len(), 3);
        let answer = does(&few, "command", "gate.resolve", json!({})).await;
        assert_eq!(answer, forbidden(), "what it had before is gone");

        // One with everything lets others in, with no more than it has, and without this machine.
        let (full, _full) = device(&remote::invite(home, &["--allow", "all"])).await;

        // Two devices may choose the same ID: the stop of the second is not that of the first.
        let stop = input("command", "estop.trigger", &json!({}));
        for client in [&full, &few] {
            let (status, said) = ask(client, &stop).await.unwrap();
            assert_eq!(status, 200, "{said}");
            let stops = does(&full, "query", "estop.status", json!({})).await;
            let stops = stops.unwrap();
            let at = stops["stops"][0]["at"].as_str().expect("it is in force");
            let release = json!({ "at": at });
            does(&full, "command", "estop.release", release)
                .await
                .unwrap();
        }
        let purge = json!({ "allow": ["history.purge"] });
        assert_eq!(
            does(&full, "command", "device.pair_create", purge).await,
            forbidden()
        );
        // Whoever misspells an argument, or leaves one out, neither gives nor loses a right.
        let own = id(2);
        for (what, with) in [
            ("device.pair_create", json!({ "alow": ["workspace.read"] })),
            ("device.set_access", json!({ "device_id": own })),
            (
                "device.set_access",
                json!({ "device_id": own, "allow": ["workspace.read"], "scopes": [] }),
            ),
            (
                "bot.create",
                json!({ "slug": "b", "specialty": "Helps.", "project_ids": [] }),
            ),
            ("bot.create", json!({ "slug": "b" })),
            ("surface.open", json!({})),
        ] {
            let answer = does(&full, "command", what, with).await;
            assert_eq!(answer, invalid(), "{what}");
        }
        assert!(can(&full).await.iter().any(|one| one == "work_item.create"));
        let with = json!({ "allow": ["workspace.read", "terminal.read"], "label": "second" });
        let made = does(&full, "command", "device.pair_create", with)
            .await
            .unwrap();
        let (second, _second) = device(made["link"].as_str().unwrap()).await;
        assert_eq!(
            does(&second, "query", "project.list", json!({}))
                .await
                .map(|l| named(&l).len()),
            Ok(3)
        );
        for (what, with) in [("diary.search", words), ("usage.get", json!({}))] {
            let found = does(&full, "query", what, with).await;
            assert!(found.is_ok(), "{what}: {found:?}");
        }
        let board = does(&full, "query", "work_item.board", json!({})).await;
        assert!(board.is_ok(), "{board:?}");
        let withdraw = ["daemon", "protocols", "withdraw"];
        for version in ["ag-ui@2.0", "ag-ui@1.1"] {
            remote::run(home, &[&withdraw[..], &[version]].concat());
        }
        let mut watched = watch(&second).await;
        // Nothing else speaks what they speak, so it is not simply stopped.
        let (code, _, said) = remote::run(home, &["daemon", "protocols", "stop", "ag-ui@1.0"]);
        assert!(code == 1 && said.contains("withdraw"), "{said}");
        // Asked at the same time, so that more than one connection waits to be used again.
        let look = async || does(&full, "query", "project.list", json!({})).await;
        let (one, two) = tokio::join!(look(), look());
        assert!(one.is_ok() && two.is_ok(), "{one:?} {two:?}");
        // It goes, and takes along whom it let in.
        assert_eq!(remote::run(home, &["device", "revoke", &id(2)]).0, 0);
        while let Some(Ok(_)) = piece(&mut watched).await {}
        for client in [&full, &second] {
            let remove = json!({ "project_id": private });
            let remove = input("command", "project.remove", &remove);
            let late = again(client, &remove).await;
            // What still got in over it hears the same as an answer.
            let refused = match &late {
                Err(Error::Refused { code, .. }) => code == "DEVICE_REVOKED",
                Ok((status, said)) => *status == 401 && said.contains("DEVICE_REVOKED"),
                _ => false,
            };
            assert!(refused, "{late:?}");
        }
        let list = remote::devices(home);
        assert!(list[3]["revoked_at"].is_string() && list[1]["revoked_at"].is_null());
        // To take it out needs no other way in, and says whom that leaves without one.
        let (code, said, _) = remote::run(home, &[&withdraw[..], &["ag-ui@1.0"]].concat());
        let left = list[1]["label"].as_str().unwrap();
        assert!(
            code == 0 && said.contains("no way left") && said.contains(left),
            "{said}"
        );
    });
}
