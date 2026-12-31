//! Terminals and files of a paired device over plain HTTP, in small pieces that may come late,
//! twice or never, and an emergency stop beside them.
use super::deck::{device, does, input, runtime};
use super::*;
use http_body_util::BodyExt;
use sei_client::{Bytes, Client, Incoming, http};
use sei_link::local::{self, Connection};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn b64(bytes: &[u8]) -> String {
    data_encoding::BASE64.encode(bytes)
}

/// Something observed, event by event.
struct Seen {
    body: Incoming,
    held: Vec<u8>,
}

impl Seen {
    async fn of(client: &Client, operation: &str, with: Value) -> Result<Self, u16> {
        let request = http::Request::post("/ag-ui")
            .header("content-type", "application/json")
            .body(Bytes::from(input("observe", operation, &with).to_string()));
        let answer = client.http(request.unwrap()).await.unwrap();
        match answer.status().as_u16() {
            200 => Ok(Self {
                body: answer.into_body(),
                held: Vec::new(),
            }),
            refused => Err(refused),
        }
    }

    /// The next event, or `None` once it was cut off or is over.
    async fn next(&mut self) -> Option<Value> {
        loop {
            if let Some(end) = self.held.windows(2).position(|two| two == b"\n\n") {
                let event: Vec<u8> = self.held.drain(..end + 2).collect();
                let Some(event) = event.strip_prefix(b"data: ") else {
                    continue;
                };
                return Some(serde_json::from_slice(event).unwrap());
            }
            let more = tokio::time::timeout(Duration::from_secs(20), self.body.frame());
            let more = more.await.expect("nothing more came")?.ok()?;
            self.held.extend(more.into_data().unwrap());
        }
    }

    /// The generation for what is typed, once it is there.
    async fn generation(&mut self) -> Value {
        loop {
            let event = self.next().await.expect("the start");
            if event["name"] == "dev.sei.surface.attached" {
                return event["value"]["data"]["input"].clone();
            }
        }
    }

    /// What the terminal showed until `what` was there. Its pieces are numbered without a gap.
    async fn until(&mut self, last: &mut u64, what: &str) -> String {
        let mut shown = String::new();
        while !shown.contains(what) {
            let event = self.next().await.expect("the terminal goes on");
            let data = &event["value"]["data"];
            if event["name"] == "dev.sei.surface.output" {
                *last += 1;
                assert_eq!(data["seq"], *last);
                let bytes = data["data"].as_str().unwrap_or_default().as_bytes();
                let bytes = data_encoding::BASE64.decode(bytes).unwrap();
                shown.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
        shown
    }
}

fn conflict() -> Result<Value, (u16, String)> {
    Err((409, "CONFLICT".into()))
}

fn forbidden() -> Result<Value, (u16, String)> {
    Err((403, "SCOPE_FORBIDDEN".into()))
}

#[test]
fn keys_arrive_once_and_in_order_and_only_in_the_view_they_were_typed_in() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    remote::configure(home, Some(&page::relay(None, None).0));
    let _up = terminal::start(home);
    let workspace = terminal::workspace(home, &project);
    let id = terminal::open(home, &workspace, &[]);
    let typed = || {
        let root = listed_root(home, &workspace);
        fs::read_to_string(root.join("typed")).unwrap_or_default()
    };
    runtime().block_on(async {
        let (full, _full) = device(&remote::invite(home, &[])).await;
        let (other, _other) = device(&remote::invite(home, &[])).await;
        let (part, _part) = device(&remote::invite(home, &["--scope", &project])).await;
        let what = json!({ "surface_id": id, "cols": 100, "rows": 30 });
        let mut seen = Seen::of(&full, "surface.follow", what.clone())
            .await
            .unwrap();
        let generation = seen.generation().await;
        assert!(generation.is_string());
        let mut shown = 0;
        let keys = |seq: u64, keys: &[u8]| {
            json!({ "surface_id": id, "generation": generation, "seq": seq, "data": b64(keys) })
        };
        let types = async |with: Value| does(&full, "command", "surface.input", with).await;
        let done = |seq: u64| Ok(json!({ "acknowledged": seq }));

        // The second is there first, and each of them twice.
        let (one, two) = (b"printf 1 >> typed\r", b"printf 2 >> typed; echo o$((40+2))\r");
        let later = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            types(keys(1, one)).await
        };
        let both = tokio::join!(types(keys(2, two)), types(keys(2, two)), later);
        assert_eq!(both, (done(2), done(2), done(1)));
        seen.until(&mut shown, "o42").await;
        for (seq, again) in [(1, &one[..]), (2, two)] {
            assert_eq!(types(keys(seq, again)).await, done(2));
        }
        // What is no repetition is not taken for one, and nothing is left out in silence.
        assert_eq!(types(keys(2, b"printf x >> typed\r")).await, conflict());
        let start = Instant::now();
        assert_eq!(types(keys(4, b"printf x >> typed\r")).await, conflict());
        assert!(start.elapsed() > Duration::from_secs(2), "it was waited for");
        let start = Instant::now();
        assert_eq!(types(keys(999, b"printf x >> typed\r")).await, conflict());
        assert!(start.elapsed() < Duration::from_secs(2), "not waited for");
        // Another device that may type has a view of its own, and only that.
        let theirs = keys(3, b"printf x >> typed\r");
        let theirs = does(&other, "command", "surface.input", theirs).await;
        assert_eq!(theirs, conflict());
        // Bytes that are no text arrive as they are.
        let raw = b"stty -echo; head -c 4 | od -An -tx1 | tr -s ' '; echo p$((40+2))\r";
        assert_eq!(types(keys(3, raw)).await, done(3));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(types(keys(4, b"\x01\xff\xc3(\r")).await, done(4));
        let said = seen.until(&mut shown, "p42").await;
        assert!(said.contains("ff c3 28"), "{said}");
        assert_eq!(typed(), "12");
        // No key is kept anywhere.
        let db = fs::read(home.join("space/sei.db")).unwrap();
        let wal = fs::read(home.join("space/sei.db-wal")).unwrap_or_default();
        for kept in [db, wal] {
            assert!(!kept.windows(8).any(|w| w == b"printf 1"));
            let sent = b64(one);
            assert!(!kept.windows(sent.len()).any(|w| w == sent.as_bytes()));
        }

        // Who may only watch gets no generation, and another one's is of no use to them.
        let mut watching = Seen::of(&part, "surface.follow", what.clone())
            .await
            .unwrap();
        assert_eq!(watching.generation().await, Value::Null);
        let theirs = does(&part, "command", "surface.input", keys(5, b"x")).await;
        assert_eq!(theirs, forbidden());

        // The connection is lost. What was still on its way goes nowhere, and whoever comes back
        // sees what the terminal shows now.
        drop(seen);
        let gone = async {
            while types(keys(1, one)).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), gone).await.unwrap();
        assert_eq!(types(keys(5, b"printf x >> typed\r")).await, conflict());
        let mut again = Seen::of(&full, "surface.follow", what).await.unwrap();
        let next = again.generation().await;
        assert!(next.is_string() && next != generation);
        again.until(&mut 0, "p42").await;
        let mut new = keys(1, b"stty echo; printf 3 >> typed; echo q$((40+2))\r");
        new["generation"] = next;
        assert_eq!(types(new).await, done(1));
        watching.until(&mut 0, "q42").await;
        assert_eq!(typed(), "123");

        // It ends as what ran in it did.
        assert_eq!(remote::run(home, &["terminal", "close", &id]).0, 0);
        loop {
            let event = watching.next().await.expect("its end");
            if event["type"] == "RUN_FINISHED" {
                break;
            }
        }
    });
}

fn listed_root(home: &Path, workspace: &str) -> PathBuf {
    let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
    let root: String = db
        .query_row(
            "SELECT c.root_path FROM workspaces w JOIN checkouts c ON c.id=w.checkout_id WHERE w.id=?",
            [workspace],
            |r| r.get(0),
        )
        .unwrap();
    root.into()
}

async fn sends(
    client: &Client,
    method: &str,
    id: &str,
    header: (&str, &str),
    body: &[u8],
) -> (u16, http::HeaderMap, Vec<u8>) {
    let request = http::Request::builder()
        .method(method)
        .uri(format!("/resources/{id}"))
        .header(header.0, header.1)
        .body(Bytes::from(body.to_vec()));
    let (head, body) = client.http(request.unwrap()).await.unwrap().into_parts();
    let body = body.collect().await.expect("all of it").to_bytes().to_vec();
    (head.status.as_u16(), head.headers, body)
}

async fn here(home: &Path) -> Connection {
    let link = local::connect(&home.join("space"), false, None).await;
    link.unwrap().unwrap()
}

/// The ID and the data of each event of a Session that `picked` takes.
async fn events(home: &Path, session: &str, picked: &str) -> Vec<String> {
    let mut found = Vec::new();
    let params = json!({ "target": session, "follow": false });
    let mut link = here(home).await;
    let got = link.call_streaming("session.attach", params, None, |_, data| {
        if data["event"]["kind"] == picked {
            found.push(data["event"]["id"].as_str().unwrap().to_owned());
        }
    });
    got.await.unwrap();
    found
}

#[test]
fn files_go_on_where_they_stopped_and_only_for_whom_they_were_opened() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    remote::configure(home, Some(&page::relay(None, None).0));
    let _up = resident(home, &home.join("turns.log"));
    let shot = home.join("shot.png");
    fs::write(&shot, attachments::png()).unwrap();
    let args = [
        "exec",
        "--project",
        &project,
        "--attach",
        shot.to_str().unwrap(),
        "fake:sizes",
    ];
    let session = turn(home, &args);
    let whole: String = (0..200_000).map(|n| format!("{n}\n")).collect();
    let whole = whole.as_bytes();
    let sum = |of: &[u8]| format!("{:x}", Sha256::digest(of));
    runtime().block_on(async {
        let (mine, _mine) = device(&remote::invite(home, &[])).await;
        let (other, _other) = device(&remote::invite(home, &["--scope", &project])).await;
        let large = events(home, &session, "tool.result").await.pop().unwrap();
        let what = json!({ "session_id": session, "event_id": large });
        let open = does(&mine, "query", "file.open", what).await.unwrap();
        assert_eq!(open["sha256"], sum(whole));
        assert_eq!(open["byte_length"], whole.len());
        let id = open["resource_id"].as_str().unwrap();
        let (status, head, got) = sends(&mine, "GET", id, ("range", "bytes=0-99999"), b"").await;
        assert_eq!(status, 206);
        assert_eq!(head["content-range"], format!("bytes 0-99999/{}", whole.len()));
        // It goes on after what is there.
        let (status, _, rest) = sends(&mine, "GET", id, ("range", "bytes=100000-"), b"").await;
        assert!(status == 206 && [got, rest].concat() == whole);
        let (status, head, got) = sends(&mine, "GET", id, ("accept", "*/*"), b"").await;
        assert!(status == 200 && got == whole);
        assert_eq!(head["etag"], format!("\"{}\"", sum(whole)));
        let behind = format!("bytes={}-", whole.len());
        assert_eq!(sends(&mine, "GET", id, ("range", &behind), b"").await.0, 416);
        // The name alone lets nobody else at it, and it is only good for what it was opened for.
        assert_eq!(sends(&other, "GET", id, ("accept", "*/*"), b"").await.0, 409);
        let piece = ("content-range", "bytes 0-0/1");
        assert_eq!(sends(&mine, "PUT", id, piece, b"x").await.0, 400);

        // The file that went with the message.
        let sent = events(home, &session, "message.user").await.remove(0);
        let what = |n: u64| json!({ "session_id": session, "event_id": sent, "attachment": n });
        let open = does(&mine, "query", "file.open", what(0)).await.unwrap();
        let picture = open["resource_id"].as_str().unwrap();
        let (_, _, got) = sends(&mine, "GET", picture, ("accept", "*/*"), b"").await;
        assert!(got.starts_with(b"\x89PNG") && open["sha256"] == sum(&got));
        let none = does(&mine, "query", "file.open", what(1)).await;
        assert_eq!(none, Err((400, "INVALID_PARAMS".into())));

        // The other way.
        let text = "line\n".repeat(20_000);
        let text = text.as_bytes();
        let new = |digest: String| json!({ "name": "a.txt", "byte_length": text.len(), "sha256": digest });
        let start = async |with| {
            let started = does(&mine, "command", "file.start", with).await.unwrap();
            started["resource_id"].as_str().unwrap().to_owned()
        };
        let put = async |id: &str, from: usize, to: usize| {
            let part = format!("bytes {from}-{}/{}", to - 1, text.len());
            sends(&mine, "PUT", id, ("content-range", &part), &text[from..to]).await.0
        };
        let id = start(new(sum(text))).await;
        let named = json!({ "resource_id": id });
        let half = text.len() / 2;
        assert_eq!(put(&id, 0, half).await, 200);
        assert_eq!(put(&id, 10, half).await, 200, "that is there already");
        assert_eq!(put(&id, half + 1, text.len()).await, 409, "a gap");
        let short = does(&mine, "command", "file.commit", named.clone()).await;
        assert_eq!(short, conflict());
        assert_eq!(does(&other, "query", "file.status", named.clone()).await, conflict());
        let there = does(&mine, "query", "file.status", named.clone()).await.unwrap();
        assert_eq!(there["received"], half);
        assert_eq!(put(&id, half, text.len()).await, 200);
        let kept = does(&mine, "command", "file.commit", named.clone()).await.unwrap();
        assert_eq!((&kept["name"], &kept["bytes"]), (&json!("a.txt"), &json!(text.len())));
        assert!(kept["upload"].is_string());
        assert_eq!(does(&mine, "command", "file.commit", named).await, conflict());
        // Only what was announced is kept.
        let wrong = start(new(sum(b"another"))).await;
        assert_eq!(put(&wrong, 0, text.len()).await, 200);
        let named = json!({ "resource_id": wrong });
        let refused = does(&mine, "command", "file.commit", named).await;
        assert_eq!(refused, Err((400, "INVALID_PARAMS".into())));
        let dropped = start(new(sum(text))).await;
        let named = json!({ "resource_id": dropped });
        does(&mine, "command", "file.cancel", named).await.unwrap();
        assert_eq!(put(&dropped, 0, half).await, 409);

        // A device that is taken off gets nothing more, however it asks.
        for id in remote::devices(home) {
            let id = id["id"].as_str().unwrap();
            assert_eq!(remote::run(home, &["device", "revoke", id]).0, 0);
        }
        let request = http::Request::get(format!("/resources/{id}")).body(Bytes::new());
        if let Ok(answer) = mine.http(request.unwrap()).await {
            assert!(!answer.status().is_success(), "{}", answer.status());
        }
    });
}

#[test]
fn nothing_that_lasts_keeps_a_device_from_stopping_everything() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    remote::configure(home, Some(&page::relay(None, None).0));
    let log = home.join("turns.log");
    let _up = resident(home, &log);
    let done = turn(home, &["exec", "--project", &project, "fake:sizes"]);
    let workspace = terminal::workspace(home, &project);
    let id = terminal::open(home, &workspace, &[]);
    let (mut client, pids) = hanging_exec(home, &project, &log);
    runtime().block_on(async {
        let (mine, _mine) = device(&remote::invite(home, &[])).await;
        let with = json!({ "surface_id": id });
        let mut flood = Seen::of(&mine, "surface.follow", with).await.unwrap();
        let generation = flood.generation().await;
        let with = json!({ "surface_id": id, "generation": generation, "seq": 1,
            "data": b64(b"while :; do echo flood-flood-flood; done\r") });
        does(&mine, "command", "surface.input", with).await.unwrap();
        // Nobody reads any of these.
        let began = Instant::now();
        let large = events(home, &done, "tool.result").await.pop().unwrap();
        let what = json!({ "session_id": done, "event_id": large });
        let mut unread = Vec::new();
        for _ in 0..3 {
            let open = does(&mine, "query", "file.open", what.clone())
                .await
                .unwrap();
            let path = format!("/resources/{}", open["resource_id"].as_str().unwrap());
            let request = http::Request::get(path).body(Bytes::new());
            unread.push(mine.http(request.unwrap()).await.unwrap());
        }
        // One device gets eight of these, and a file that fits on the way is over already.
        let mut watching = Vec::new();
        let refused = loop {
            match Seen::of(&mine, "feed.watch", json!({})).await {
                Ok(seen) => watching.push(seen),
                Err(refused) => break refused,
            }
        };
        assert_eq!(refused, 429);
        // A connection that nobody reads for five seconds is closed, which makes room.
        let most = if began.elapsed().as_secs() < 5 { 7 } else { 8 };
        assert!((4..=most).contains(&watching.len()), "{}", watching.len());
        // It still commands.
        let start = Instant::now();
        let stop = does(&mine, "command", "estop.trigger", json!({ "wait": false })).await;
        let took = start.elapsed();
        assert!(took < Duration::from_secs(2), "{took:?}");
        let stop = stop.unwrap();
        assert_eq!(stop["stop"]["scope"], "space");
        let state = &stop["stop"]["turns"][0]["state"];
        assert_eq!(state, "unconfirmed", "it did not wait for that");
        let state = async || {
            let status = does(&mine, "query", "estop.status", json!({}))
                .await
                .unwrap();
            status["stops"][0]["turns"][0]["state"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        while ["stopping", "unconfirmed"].contains(&state().await.as_str()) {
            assert!(start.elapsed() < Duration::from_secs(15));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(pids["tool"].as_i64().unwrap()));
        // One that ends makes room for another.
        drop(watching.pop());
        let again = async {
            while Seen::of(&mine, "feed.watch", json!({})).await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), again)
            .await
            .unwrap();
    });
    let _ = client.wait();
}

#[test]
fn a_device_sees_the_files_of_a_workspace_and_not_what_git_ignores_or_its_secrets() {
    let (dir, repo, project) = space();
    let home = dir.path();
    remote::configure(home, Some(&page::relay(None, None).0));
    allow(home, &project, &["FAKE_CODEX", "PREVIEW_KEY"]);
    let secret = "sk-a-secret-of-this-project";
    fs::create_dir(repo.join("src")).unwrap();
    fs::write(
        repo.join("src/main.rs"),
        format!("let key = \"{secret}\";\n"),
    )
    .unwrap();
    fs::write(repo.join("blob"), [&[0xff, 0], secret.as_bytes()].concat()).unwrap();
    fs::write(repo.join(".gitignore"), ".env\n").unwrap();
    fs::write(repo.join(".env"), "TOKEN=x\n").unwrap();
    std::os::unix::fs::symlink("/etc", repo.join("out")).unwrap();
    let out = command(home, "hang", &["daemon", "start"])
        .env("PREVIEW_KEY", secret)
        .output()
        .unwrap();
    assert!(out.status.success());
    let _up = Resident(home.to_owned());
    let workspace = terminal::workspace(home, &project);
    let (_, other) = another(home);
    runtime().block_on(async {
        let (mine, _mine) = device(&remote::invite(home, &["--scope", &project])).await;
        let (stranger, _theirs) = device(&remote::invite(home, &["--scope", &other])).await;
        let at = |path: &str| json!({ "workspace_id": workspace, "path": path });
        let list = async |path| does(&mine, "query", "workspace.list_files", at(path)).await;
        let open = async |path| does(&mine, "query", "workspace.open_file", at(path)).await;
        let there = list(".").await.unwrap();
        let there = there["entries"].as_array().unwrap().iter();
        let there: Vec<_> = there
            .map(|e| (e["name"].as_str(), e["kind"].as_str()))
            .collect();
        let is = |name, kind| there.contains(&(Some(name), Some(kind)));
        assert!(is("src", "folder") && is("out", "link") && is(".gitignore", "file"));
        assert!(
            !there
                .iter()
                .any(|(name, _)| [Some(".env"), Some(".git")].contains(name))
        );
        let inside = list("src").await.unwrap();
        assert_eq!(inside["entries"][0]["name"], "main.rs");

        let file = open("src/main.rs").await.unwrap();
        let id = file["resource_id"].as_str().unwrap();
        let (status, _, got) = sends(&mine, "GET", id, ("accept", "*/*"), b"").await;
        let got = String::from_utf8(got).unwrap();
        assert!(
            status == 200 && got.starts_with("let key = ") && !got.contains(secret),
            "{got}"
        );
        assert_eq!(
            sends(&stranger, "GET", id, ("accept", "*/*"), b"").await.0,
            409
        );
        // It is another file now, so no half of the old one is joined to a half of this one.
        fs::write(repo.join("src/main.rs"), "changed\n").unwrap();
        assert_eq!(sends(&mine, "GET", id, ("accept", "*/*"), b"").await.0, 409);

        let no = Err((400, "INVALID_PARAMS".to_owned()));
        for path in [
            ".env",
            "blob",
            "../turns.log",
            "/etc/passwd",
            "out/passwd",
            ".git/config",
            "src",
        ] {
            assert_eq!(open(path).await, no, "{path}");
        }
        for path in ["out", "..", ".git", "nothing"] {
            assert_eq!(list(path).await, no, "{path}");
        }
        for asked in ["workspace.list_files", "workspace.open_file"] {
            let got = does(&stranger, "query", asked, at("src")).await;
            assert_eq!(got, forbidden(), "{asked}");
        }
    });
}

/// A second project, which has nothing to do with the first.
fn another(home: &Path) -> (PathBuf, String) {
    let repo = home.join("another");
    git_repo(&repo);
    let id = add(home, &repo);
    (repo, id)
}

#[test]
fn a_device_opens_the_page_of_an_approved_service_and_of_nothing_else() {
    let (dir, repo, project) = space();
    let home = dir.path();
    remote::configure(home, Some(&page::relay(None, None).0));
    let free = || {
        let there = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        there.local_addr().unwrap().port()
    };
    let (port, hidden) = (free(), free());
    let serves = |port| format!("exec python3 -m http.server {port} --bind 127.0.0.1");
    let services = json!({ "services": [
        { "name": "web", "cmd": serves(port), "previewUrl": format!("http://localhost:{port}/") },
        { "name": "quiet", "cmd": serves(hidden) },
        // It is over at once, and somebody else has the port that it names.
        { "name": "over", "cmd": "true", "previewUrl": format!("http://localhost:{hidden}/") },
    ] });
    fs::write(repo.join("sei.json"), services.to_string()).unwrap();
    fs::write(repo.join("page"), "x".repeat(300_000)).unwrap();
    let _up = resident(home, &home.join("turns.log"));
    let first = terminal::workspace(home, &project);
    let mut approve = command(home, "hang", &["workspace", "approve-hooks", &first])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    std::io::Write::write_all(approve.stdin.as_mut().unwrap(), b"y\n").unwrap();
    assert!(approve.wait().unwrap().success());
    let workspace = terminal::workspace(home, &project);
    for port in [port, hidden] {
        wait_for("the service", || {
            std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
        });
    }
    runtime().block_on(async {
        let (mine, _mine) = device(&remote::invite(home, &[])).await;
        let read = ["--scope", &project, "--allow", "workspace.read"];
        let (less, _less) = device(&remote::invite(home, &read)).await;
        let of = |workspace: &str| json!({ "workspace_id": workspace });
        let told = does(&mine, "query", "workspace.previews", of(&workspace))
            .await
            .unwrap();
        assert_eq!(told["previews"].as_array().unwrap().len(), 1);
        assert_eq!(told["previews"][0]["port"], port);
        // Nothing was started in this one.
        let told = does(&mine, "query", "workspace.previews", of(&first))
            .await
            .unwrap();
        assert_eq!(told["previews"], json!([]));

        let refused = async |client: &Client, workspace: &str, port| match client
            .preview(workspace, port)
            .await
        {
            Err(sei_client::Error::Refused { code, .. }) => code,
            Err(e) => panic!("{e}"),
            Ok(_) => "none".into(),
        };
        assert_eq!(refused(&mine, &workspace, hidden).await, "INVALID_PARAMS");
        assert_eq!(refused(&mine, &first, port).await, "INVALID_PARAMS");
        assert_eq!(refused(&less, &workspace, port).await, "SCOPE_FORBIDDEN");

        let page = mine.preview(&workspace, port).await.unwrap();
        let at = page.port();
        let get = async move || {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut browser = tokio::net::TcpStream::connect(("127.0.0.1", at))
                .await
                .ok()?;
            let ask = b"GET /page HTTP/1.0\r\n\r\n";
            browser.write_all(ask).await.ok()?;
            let mut all = Vec::new();
            let read = browser.read_to_end(&mut all);
            tokio::time::timeout(Duration::from_secs(20), read)
                .await
                .ok()?
                .ok()?;
            Some(all)
        };
        let (one, two) = tokio::join!(get(), get());
        for got in [one, two] {
            let got = got.unwrap();
            assert!(
                got.starts_with(b"HTTP/1.0 200") && got.len() > 300_000,
                "{}",
                got.len()
            );
        }

        // An open connection does not outlive the right to have it.
        use tokio::io::AsyncReadExt;
        let mut open = tokio::net::TcpStream::connect(("127.0.0.1", at))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        for id in remote::devices(home) {
            let id = id["id"].as_str().unwrap();
            // The device stays connected: a revoked one would lose everything anyway.
            let less = ["device", "access", id, "--allow", "workspace.read"];
            assert_eq!(remote::run(home, &less).0, 0);
        }
        let over = tokio::time::timeout(Duration::from_secs(10), open.read_u8()).await;
        assert!(over.expect("it was cut").is_err());
        drop(page);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", at))
                .await
                .is_err()
        );
    });
}
