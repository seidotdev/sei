//! Requests with credentials that only the daemon has, against a service on this machine that
//! writes down everything it gets.
use super::*;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
};

pub(super) const MODEL_KEY: &str = "synth-model-key-0d1f55aa";
pub(super) const SECOND_KEY: &str = "synth-second-key-93ce01";
pub(super) const TICKETS_KEY: &str = "synth-tickets-key-77b2c4";

/// Every request as it came, and how many answers were cut off by the other side.
#[derive(Default)]
struct Seen {
    requests: Vec<String>,
    cut: usize,
    /// What the service says besides.
    page: String,
    /// The answer to every request with this key.
    refuses: Option<(&'static str, String)>,
}

pub(super) struct Service {
    pub(super) port: u16,
    seen: Arc<Mutex<Seen>>,
}

impl Service {
    pub(super) fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().requests.clone()
    }

    pub(super) fn now_says(&self, page: &str) {
        self.seen.lock().unwrap().page = page.into();
    }
}

/// A model called `slow` never comes to an end, and `/api/moved` is somewhere else. Every other
/// answer repeats the credential, in two pieces.
fn service() -> Service {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let kept = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let seen = kept.clone();
            std::thread::spawn(move || answer(stream, &seen));
        }
    });
    Service { port, seen }
}

/// A whole request, unless the other side leaves first.
pub(super) fn request(stream: &mut TcpStream) -> Option<String> {
    let mut got = Vec::new();
    let mut piece = [0; 4096];
    loop {
        match stream.read(&mut piece) {
            Ok(n) if n > 0 => got.extend_from_slice(&piece[..n]),
            _ => return None,
        }
        let said = text(&got);
        let Some((head, body)) = said.split_once("\r\n\r\n") else {
            continue;
        };
        let length = (head.lines())
            .find_map(|line| {
                line.to_lowercase()
                    .strip_prefix("content-length: ")?
                    .parse()
                    .ok()
            })
            .unwrap_or(0);
        if body.len() >= length {
            return Some(said);
        }
    }
}

fn answer(mut stream: TcpStream, seen: &Mutex<Seen>) {
    let Some(request) = request(&mut stream) else {
        return;
    };
    seen.lock().unwrap().requests.push(request.clone());
    let head =
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
    let say = |mut stream: &TcpStream, piece: &str| {
        let sent = stream.write_all(format!("{:x}\r\n{piece}\r\n", piece.len()).as_bytes());
        std::thread::sleep(Duration::from_millis(30));
        sent.is_ok()
    };
    let refused = (seen.lock().unwrap().refuses.clone()).filter(|(key, _)| request.contains(key));
    if let Some((_, answer)) = refused {
        stream.write_all(answer.as_bytes()).unwrap();
    } else if request.contains("/api/moved") {
        let to = "HTTP/1.1 302 Found\r\nlocation: http://169.254.169.254/latest\r\ncontent-length: 0\r\n\r\n";
        stream.write_all(to.as_bytes()).unwrap();
    } else if request.contains("\"slow\"") {
        stream.write_all(head.as_bytes()).unwrap();
        while say(&stream, "tick ") {}
        seen.lock().unwrap().cut += 1;
    } else {
        let key = [MODEL_KEY, SECOND_KEY, TICKETS_KEY]
            .into_iter()
            .find(|key| request.contains(key))
            .unwrap_or("nothing");
        let (one, two) = key.split_at(key.len() / 2);
        stream.write_all(head.as_bytes()).unwrap();
        let page = format!(" to me{}", seen.lock().unwrap().page);
        for piece in ["you sent ", one, two, &page] {
            say(&stream, piece);
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    }
}

pub(super) fn start(dir: &Path, log: &Path) -> Resident {
    start_with(dir, log, &[], 60)
}

/// The same with these options, and Workers that wait `orphan` seconds for a lost connection.
pub(super) fn start_with(dir: &Path, log: &Path, more: &[&str], orphan: u32) -> Resident {
    let out = command(dir, "hang", &[&["daemon", "start"], more].concat())
        .env("SEI_ORPHAN_SECS", orphan.to_string())
        .env("FAKE_TURNS_LOG", log)
        .env("MODEL_KEY", MODEL_KEY)
        .env("SECOND_KEY", SECOND_KEY)
        .env("TICKETS_KEY", TICKETS_KEY)
        .env("SEI_TEST_LOOPBACK", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    Resident(dir.to_owned())
}

/// A project whose Owner has allowed one model for each harness, and one page of a service.
pub(super) fn ready() -> (tempfile::TempDir, String, PathBuf, Service, Resident) {
    let (dir, _, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    wait_for("the first daemon to go", || daemon_gone(home));
    let bin = home.join("vendor/bin");
    fs::create_dir_all(&bin).unwrap();
    for name in [
        "fake-codex.py",
        "fake-claude.py",
        "fake-pi.py",
        "fake-acp.py",
        "fake_trial.py",
        "fake_web.py",
    ] {
        fs::copy(fake_codex().with_file_name(name), bin.join(name)).unwrap();
    }
    // What a user has for all their projects, such as a compiler.
    let tool = home.join("shared/bin/from-config");
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    fs::write(&tool, "#!/bin/sh\necho made\n").unwrap();
    fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let shared = home.join("shared").display().to_string();
    let service = service();
    let at = format!("http://127.0.0.1:{}", service.port);
    let config = format!(
        r#"
listen = "127.0.0.1:0"
[sandbox]
read = ["{shared}"]
[[credentials]]
name = "work"
kind = "llm"
harness = "codex"
url = "{at}/v1"
auth = "env://MODEL_KEY"
[[credentials]]
name = "elsewhere"
kind = "llm"
harness = "codex"
url = "{at}/other"
auth = "env://SECOND_KEY"
[[credentials]]
name = "second"
kind = "llm"
harness = "codex"
url = "{at}/v1"
auth = "env://SECOND_KEY"
[[credentials]]
name = "spare"
kind = "llm"
harness = "codex"
url = "{at}/v1"
auth = "env://SECOND_KEY"
fallback = true
[[credentials]]
name = "claude-work"
kind = "llm"
harness = "claude"
header = "x-api-key"
url = "{at}"
auth = "env://MODEL_KEY"
[[credentials]]
name = "pi-work"
kind = "llm"
harness = "pi"
api = "messages"
url = "{at}"
auth = "env://MODEL_KEY"
[[credentials]]
name = "open-work"
kind = "llm"
harness = "opencode"
api = "responses"
url = "{at}/v1"
auth = "env://MODEL_KEY"
[[credentials]]
name = "tickets"
kind = "service"
url = "{at}/api"
auth = "env://TICKETS_KEY"
"#
    );
    fs::write(home.join("space/config.toml"), config).unwrap();
    let log = home.join("turns.log");
    let up = start(home, &log);
    let (code, _, said) = outbound(home, &project, &ALLOWED);
    assert_eq!(code, 0, "{said}");
    (dir, project, log, service, up)
}

const ALLOWED: [&str; 8] = [
    "llm:work:m1",
    "llm:work:slow",
    "llm:claude-work:m1",
    "llm:pi-work:m1",
    "llm:open-work:m1",
    "llm:open-work:unknown",
    "svc:tickets:/open?page=1",
    "svc:tickets:/moved",
];

pub(super) fn outbound(dir: &Path, project: &str, allow: &[&str]) -> (i32, String, String) {
    let mut args = vec!["project", "outbound", project];
    args.extend(allow.iter().flat_map(|grant| ["--allow", grant]));
    if allow.is_empty() {
        args.push("--clear");
    }
    let out = sei(dir, "hang", &args);
    (
        out.status.code().unwrap(),
        text(&out.stdout),
        text(&out.stderr),
    )
}

fn web(wanted: &Value) -> String {
    format!("fake:web {wanted}")
}

/// Have a harness make these requests in one turn, and return what came of them.
fn ask(dir: &Path, project: &str, log: &Path, harness: &str, wanted: &Value) -> Value {
    let args = ["exec", "--project", project, "--harness", harness];
    turn(dir, &[&args[..], &[&web(wanted)]].concat());
    told(log)
}

fn told(log: &Path) -> Value {
    serde_json::from_slice(&fs::read(log.with_extension("log.web")).unwrap()).unwrap()
}

/// Ask from outside a turn, with more than fits on the way. It is the proxy that has to close the
/// connection: a client that uses one again may also repeat a push by itself.
fn borrowed(answer: &Value, permission: &str) -> String {
    let url = answer["url"].as_str().unwrap();
    let (host, path) = (url.strip_prefix("http://").unwrap())
        .split_once('/')
        .unwrap();
    let body = format!(r#"{{"model":"m1","input":"{}"}}"#, "x".repeat(8 << 20));
    let mut stream = TcpStream::connect(host).unwrap();
    (stream.set_read_timeout(Some(Duration::from_secs(10)))).unwrap();
    write!(
        stream,
        "POST /{path} HTTP/1.1\r\nhost: {host}\r\nauthorization: Bearer {}\r\n\
         content-length: {}\r\n\r\n",
        permission,
        body.len()
    )
    .unwrap();
    if answer["permission"] != permission {
        // A stranger is refused before the rest is sent. That must still be taken, or the
        // refusal would be lost.
        stream.peek(&mut [0]).unwrap();
        std::thread::sleep(Duration::from_millis(300));
    }
    stream.write_all(body.as_bytes()).unwrap();
    let mut said = String::new();
    stream.read_to_string(&mut said).unwrap();
    said
}

#[test]
fn proxy_injects_auth_ref_and_redacts_secrets_from_sandbox_env_and_logs() {
    let (dir, project, log, service, up) = ready();
    let home = dir.path();
    let model = |path: &str| json!({ "at": "llm", "path": path, "model": "m1" });
    let tickets = json!({ "at": "tickets", "path": "/open?page=1" });
    let mut permissions = Vec::new();
    for (harness, path, sent) in [
        ("codex", "/responses", "/v1/responses"),
        ("claude", "/v1/messages", "/v1/messages"),
    ] {
        let said = ask(
            home,
            &project,
            &log,
            harness,
            &json!([model(path), tickets]),
        );
        for answer in said["answers"].as_array().unwrap() {
            assert_eq!(answer["status"], 200, "{harness}: {answer}");
            let body = answer["body"].as_str().unwrap();
            assert!(body.contains("you sent ****"), "{harness}: {body}");
            assert!(!body.contains("synth-"), "{harness}: {body}");
            permissions.push(answer["permission"].as_str().unwrap().to_owned());
        }
        let got = service.requests();
        let [.., asked, read] = &got[..] else {
            panic!("{got:?}")
        };
        assert!(asked.starts_with(&format!("POST {sent} HTTP")), "{asked}");
        let key = match harness {
            "codex" => format!("authorization: Bearer {MODEL_KEY}\r\n"),
            _ => format!("x-api-key: {MODEL_KEY}\r\n"),
        };
        assert!(asked.contains(&key), "{asked}");
        assert!(read.starts_with("GET /api/open?page=1 HTTP"), "{read}");
        assert!(read.contains(&format!("Bearer {TICKETS_KEY}")), "{read}");
        assert!(!asked.contains("sei_") && !read.contains("sei_"));

        // Neither the harness nor its Worker was given one.
        let worker = environment_of(&said["worker"].to_string());
        assert!(worker.contains("SEI_PROXY"), "the right process: {worker}");
        for environment in [said["environment"].to_string(), worker] {
            assert!(!environment.contains("synth-"), "{environment}");
        }
        assert!(said["environment"].get("SEI_PROXY").is_none());
    }

    // Even an approved variable stays here once it is such a credential.
    allow(
        home,
        &project,
        &["FAKE_CODEX", "FAKE_TURNS_LOG", "MODEL_KEY"],
    );
    let args = ["exec", "--project", &project, "--pass-env", "MODEL_KEY"];
    let out = sei(home, "hang", &[&args[..], &PASS, &["fake:env"]].concat());
    let said = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{said}");
    assert!(said.contains("sei project outbound"), "{said}");
    // A prompt that holds one does not take it into history.
    turn(
        home,
        &[
            "exec",
            "--project",
            &project,
            &format!("fake:edit with {MODEL_KEY}"),
        ],
    );
    let sent = fs::read_to_string(log.with_extension("log.sent")).unwrap();
    assert!(!sent.contains(MODEL_KEY), "{sent}");

    drop(up);
    let files = walk(&home.join("space"));
    assert!(files.iter().any(|file| file.ends_with("sei.db")));
    for file in files {
        let bytes = fs::read(&file).unwrap_or_default();
        let has = |what: &str| {
            bytes
                .windows(what.len())
                .any(|part| part == what.as_bytes())
        };
        for secret in [MODEL_KEY, TICKETS_KEY]
            .into_iter()
            .chain(permissions.iter().map(|p| &p[..]))
        {
            assert!(!has(secret), "{} holds {secret}", file.display());
        }
    }
}

#[test]
fn proxy_enforces_named_outbound_grants_and_sends_nothing_on_a_miss() {
    let (dir, project, log, service, _up) = ready();
    // What a project may use, no Bot may, also if it is the only project.
    let new = [
        "bot",
        "create",
        "reader",
        "--specialty",
        "Reads.",
        "--harness",
        "codex",
        "--projects",
    ];
    for args in [
        &[&new[..], &[&project]].concat()[..],
        &["bot", "send", "reader", "hello fake:env"],
    ] {
        let out = sei(dir.path(), "hang", args);
        assert!(out.status.success(), "{}", text(&out.stderr));
    }
    let bots = fs::read_dir(dir.path().join("space/bots")).unwrap();
    let given: Vec<_> = (bots.flatten())
        .filter_map(|bot| fs::read_to_string(bot.path().join("env.json")).ok())
        .collect();
    assert!(
        given.len() == 1 && !given[0].contains("SEI_LLM_TOKEN"),
        "{given:?}"
    );
    let home = dir.path();
    let model = |more: Value| {
        let mut one = json!({ "at": "llm", "path": "/responses", "model": "m1" });
        one.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        one
    };
    let tickets = |more: Value| {
        let mut one = json!({ "at": "tickets", "path": "/open?page=1" });
        one.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        one
    };
    let wrong = json!([
        model(json!({ "model": "m2" })),
        model(json!({ "body": r#"{"model":"m1","model":"m2"}"# })),
        model(json!({ "body": "{}" })),
        model(json!({ "path": "/files" })),
        model(json!({ "path": "/../v1/files" })),
        model(json!({ "method": "DELETE" })),
        model(json!({ "with": "tickets" })),
        tickets(json!({ "with": "llm" })),
        tickets(json!({ "path": "/open" })),
        tickets(json!({ "path": "/open?page=1&page=2" })),
        tickets(json!({ "path": "/closed/../open?page=1" })),
        tickets(json!({ "path": "/open%3Fpage=1" })),
        tickets(json!({ "method": "POST" })),
        tickets(json!({ "body": "{}", "method": "GET" })),
    ]);
    let said = ask(home, &project, &log, "codex", &wrong);
    for (wanted, answer) in wrong
        .as_array()
        .unwrap()
        .iter()
        .zip(said["answers"].as_array().unwrap())
    {
        assert_eq!(answer["status"], 403, "{wanted}: {answer}");
        let body = answer["body"].as_str().unwrap();
        assert!(body.contains("SCOPE_FORBIDDEN"), "{wanted}: {body}");
    }
    assert_eq!(service.requests(), [""; 0], "nothing was sent");

    // Sent on to a place inside, the credential does not go along, and neither does the answer.
    let moved = json!([tickets(json!({ "path": "/moved" }))]);
    let said = ask(home, &project, &log, "codex", &moved);
    let answer = &said["answers"][0];
    assert_eq!(answer["status"], 403, "{answer}");
    assert!(
        answer["body"].as_str().unwrap().contains("SSRF_BLOCKED"),
        "{answer}"
    );
    assert_eq!(service.requests().len(), 1);

    // What an Owner may write down, and who counts as one.
    for bad in [
        "llm:work:*",
        "llm:work:",
        "llm:work:m1 m2",
        "llm:other:m1",
        "svc:work:/x",
        "svc:tickets:open",
        "svc:tickets:/a/../b",
        "merge",
    ] {
        let (code, _, said) = outbound(home, &project, &[bad]);
        assert_eq!(code, 2, "{bad}: {said}");
    }
    for list in ["outbound", "env"] {
        let args = ["project", list, &project, "--allow", "llm:work:m2"];
        let out = command(home, "hang", &args)
            .env("CLAUDECODE", "1")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    }
    let shown = sei(home, "hang", &["project", "outbound", &project]);
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    let mut allowed = ALLOWED;
    allowed.sort();
    assert_eq!(shown["outbound"], json!(allowed));
}

#[test]
fn proxy_aborts_inflight_stream_on_revoke_and_a_permission_ends_with_its_turn() {
    let (dir, project, log, service, _up) = ready();
    let home = dir.path();
    let wanted = json!([
        { "at": "llm", "path": "/responses", "model": "slow" },
        { "at": "llm", "path": "/responses", "model": "m1" },
        { "at": "llm", "path": "/responses", "model": "m1", "wait": "again" },
    ]);
    let args = ["exec", "--project", &project, "--harness", "codex"];
    let mut child = command(home, "hang", &[&args[..], &PASS, &[&web(&wanted)]].concat())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let part = log.with_extension("log.part");
    wait_for("some of the answer", || {
        fs::read(&part).is_ok_and(|got| got.starts_with(b"tick tick "))
    });
    assert_eq!(outbound(home, &project, &[]).0, 0);
    let withdrawn = Instant::now();
    wait_for("the service to be left alone", || {
        service.seen.lock().unwrap().cut == 1
    });
    assert!(withdrawn.elapsed() < Duration::from_secs(5));
    assert_eq!(outbound(home, &project, &["llm:work:m1"]).0, 0);
    fs::write(log.with_extension("log.again"), "").unwrap();
    assert!(child.wait().unwrap().success());
    let answers = told(&log)["answers"].clone();
    assert_eq!(
        (&answers[0]["status"], &answers[0]["whole"]),
        (&json!(200), &json!(false))
    );
    assert_eq!(answers[1]["status"], 403, "{answers}");
    assert_eq!(answers[2]["status"], 200, "allowed again: {answers}");
    assert_eq!(service.requests().len(), 2);

    // The harness still has its permission, but nobody asked it for anything now.
    for permission in [answers[2]["permission"].as_str().unwrap(), "sei_made-up"] {
        let said = borrowed(&answers[2], permission);
        assert!(said.starts_with("HTTP/1.1 403"), "{said}");
    }
    assert_eq!(service.requests().len(), 2);
}

#[test]
fn a_change_of_version_that_nobody_asked_for_waits_for_what_is_on_its_way_out() {
    let (dir, project, log, service, _up) = ready();
    let home = dir.path();
    let idle = turn(home, &["exec", "--project", &project, "fake:edit"]);
    let wanted = json!([
        { "at": "llm", "path": "/responses", "model": "slow" },
        { "at": "llm", "path": "/responses", "model": "m1", "wait": "again" },
    ]);
    let args = [
        "exec",
        "--project",
        &project,
        "--harness",
        "codex",
        "--no-wait",
    ];
    let out = sei(home, "hang", &[&args[..], &PASS, &[&web(&wanted)]].concat());
    assert!(out.status.success(), "{}", text(&out.stderr));
    let part = log.with_extension("log.part");
    wait_for("some of the answer", || {
        fs::read(&part).is_ok_and(|got| got.starts_with(b"tick tick "))
    });
    let change = |wait: &str| {
        let args = ["daemon", "upgrade", "--by-itself", "--wait", wait];
        let mut change = command(home, "hang", &args);
        (change.env("FAKE_TURNS_LOG", &log)).env("SEI_TEST_LOOPBACK", "1");
        for (name, key) in [("MODEL_KEY", MODEL_KEY), ("SECOND_KEY", SECOND_KEY)] {
            change.env(name, key);
        }
        change.stderr(Stdio::piped()).stdout(Stdio::null());
        change.spawn().unwrap()
    };
    let was = daemon_status(home);
    let before = turns(&log).len();
    let changing = change("4");
    wait_for("the change to begin", || {
        daemon_status(home)["draining"] == true
    });
    // Nothing new begins, whichever way it comes, and what can wait does.
    let race =
        json!({ "work_item_id": "tsk_01ARZ3NDEKTSV4RRFFQ69G5FAV", "with": ["codex", "codex"] });
    let said = agui::operate(home, "command", "race.start", "race-1", race);
    assert!(
        text(&said.body).contains("no new turn starts"),
        "{}",
        text(&said.body)
    );
    let item = queued(home, &idle, "fake:edit later");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(daemon_status(home)["draining"], true);
    assert_eq!(turns(&log).len(), before, "it waits");
    let ended = changing.wait_with_output().unwrap();
    let said = text(&ended.stderr);
    assert!(
        !ended.status.success() && said.contains("could not go on with"),
        "{said}"
    );
    let now = daemon_status(home);
    assert_eq!(now["launch_generation"], was["launch_generation"]);
    assert_eq!(
        service.seen.lock().unwrap().cut,
        0,
        "it went on all the while"
    );
    assert!(!home.join("space/handover.json").exists());
    let waits = ["queue", "list", &idle, "--item", &item, "--wait"];
    assert_eq!(session(home, &waits).0, 0);
    assert_eq!(turns(&log).len(), before + 1, "once");

    // The turn itself does not keep it: that goes on with the next version.
    assert_eq!(outbound(home, &project, &[]).0, 0);
    wait_for("the answer to end", || {
        service.seen.lock().unwrap().cut == 1
    });
    let ended = change("0").wait_with_output().unwrap();
    assert!(ended.status.success(), "{}", text(&ended.stderr));
    assert_ne!(
        daemon_status(home)["launch_generation"],
        was["launch_generation"]
    );
    assert_eq!(outbound(home, &project, &["llm:work:m1"]).0, 0);
    fs::write(log.with_extension("log.again"), "").unwrap();
    wait_for("the second answer", || {
        log.with_extension("log.web").exists()
    });
    assert_eq!(told(&log)["answers"][1]["status"], 200);
    assert_eq!(turns(&log).len(), before + 1, "nothing ran again");
}

#[test]
fn a_turn_keeps_its_permission_when_its_daemon_dies() {
    let (dir, project, log, service, up) = ready();
    let home = dir.path();
    let wanted = json!([
        { "at": "llm", "path": "/responses", "model": "m1" },
        { "at": "llm", "path": "/responses", "model": "m1", "wait": "again" },
    ]);
    let args = ["exec", "--project", &project, "--no-wait"];
    let out = sei(home, "hang", &[&args[..], &PASS, &[&web(&wanted)]].concat());
    assert!(out.status.success(), "{}", text(&out.stderr));
    wait_for("the first request", || !service.requests().is_empty());
    let codex = codexes(&log)[0];
    let ps = Command::new("ps")
        .args(["-o", "ppid=", "-p", &codex.to_string()])
        .output()
        .unwrap();
    kill_daemon(text(&ps.stdout).trim().parse().unwrap());
    std::mem::forget(up);
    let _up = start(home, &log);
    fs::write(log.with_extension("log.again"), "").unwrap();
    wait_for("the second answer", || {
        log.with_extension("log.web").exists()
    });
    let answers = told(&log)["answers"].clone();
    assert_eq!(answers[1]["status"], 200, "{answers}");
    assert_eq!(service.requests().len(), 2);
}

#[test]
fn account_rotation_switches_on_429_and_respects_reset_at_cooldown() {
    let (dir, project, log, service, _up) = ready();
    let home = dir.path();
    let allow = |grants: &[&str]| assert_eq!(outbound(home, &project, grants).0, 0);
    allow(&[
        "llm:work:m1",
        "llm:work:m2",
        "llm:elsewhere:m1",
        "llm:second:m1",
    ]);
    let refuse = |status: &str, more: &str, body: &str| {
        let answer = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{more}content-length: {}\r\n\r\n{body}",
            body.len()
        );
        service.seen.lock().unwrap().refuses = Some((MODEL_KEY, answer));
    };
    // Which keys were sent, and what the harness saw of it.
    let asks = |model: &str| {
        let before = service.requests().len();
        let wanted = json!([{ "at": "llm", "path": "/responses", "model": model }]);
        let said = ask(home, &project, &log, "codex", &wanted);
        let keys: Vec<_> = (service.requests()[before..].iter())
            .map(|request| request.contains(SECOND_KEY))
            .collect();
        (keys, said["answers"][0]["status"].as_i64().unwrap())
    };
    let (first, second) = (false, true);
    assert_eq!(asks("m1"), (vec![first], 200));

    // One that is over soon is worth the wait: another account would have to read it all again.
    refuse("429 Too Many Requests", "retry-after: 5\r\n", "{}");
    assert_eq!(asks("m1"), (vec![first], 429));

    // One that is not goes to the next account at once, and so does all that follows. A gateway
    // may tell of it in its own words.
    let body = r#"{"error":{"message":"429 {\"error\":{\"code\":\"insufficient_quota\"}}"}}"#;
    refuse("500 Internal Server Error", "", body);
    // Only for a model that the project may use there.
    assert_eq!(asks("m2"), (vec![first], 500));
    let reopen = || {
        let out = sei(home, "hang", &["account", "reopen", "codex", "work"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(text(&out.stdout).contains("goes on"));
    };
    reopen();
    assert_eq!(asks("m1"), (vec![first, second], 200));
    assert_eq!(asks("m1"), (vec![second], 200));
    let out = sei(home, "hang", &["account", "list"]);
    let told = text(&out.stdout);
    assert!(
        told.contains("codex  work") && told.contains("used up"),
        "{told}"
    );
    assert!(!told.contains("synth-"), "{told}");
    let out = sei(home, "hang", &["feed", "list"]);
    assert!(
        text(&out.stdout).contains("work is used up"),
        "{}",
        text(&out.stdout)
    );

    // A turn that went over stays there, because the other one would have to read it all again.
    reopen();
    let before = service.requests().len();
    let one = json!({ "at": "llm", "path": "/responses", "model": "m1" });
    let mut later = one.clone();
    later["wait"] = json!("again");
    let args = ["exec", "--project", &project, "--no-wait"];
    let wanted = web(&json!([one, later]));
    let out = sei(home, "hang", &[&args[..], &PASS, &[&wanted]].concat());
    assert!(out.status.success(), "{}", text(&out.stderr));
    wait_for("the turn to go over", || {
        service.requests().len() == before + 2
    });
    service.seen.lock().unwrap().refuses = None;
    reopen();
    fs::write(log.with_extension("log.again"), "").unwrap();
    wait_for("the second answer", || {
        service.requests().len() == before + 3
    });
    assert!(service.requests()[before + 2].contains(SECOND_KEY));
    // Nothing went to another address, though the project may use the account there.
    assert!(!service.requests().iter().any(|r| r.contains("/other")));

    // The next turn goes back once that one works again.
    assert_eq!(asks("m1"), (vec![first], 200));
    // Nothing was written down of either key.
    let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
    let kept: String = db
        .query_row("SELECT limits_json FROM space_state", [], |r| r.get(0))
        .unwrap();
    assert!(!kept.contains("synth-"), "{kept}");
}

#[test]
fn a_run_goes_on_with_a_credential_that_stands_in_for_the_login_and_only_until_that_works() {
    let (dir, project, _, service, _up) = ready();
    let home = dir.path();
    assert_eq!(outbound(home, &project, &["llm:spare:m1"]).0, 0);
    let paid = || -> Vec<Option<String>> {
        let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
        let mut query = db
            .prepare("SELECT lane FROM physical_sessions ORDER BY rowid")
            .unwrap();
        let rows = query.query_map([], |r| r.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    };
    let task = tasks::limited(home, &project, 3600);
    let (code, result, said) = tasks::run(home, &task, &[]);
    assert_eq!(code, 0, "{said} {result}");
    // The login was at its limit, so the credential paid for the rest.
    assert_eq!(paid(), [None, Some("spare".into())]);
    assert!(service.requests().is_empty());
    let out = sei(home, "hang", &["account", "list"]);
    let told = text(&out.stdout);
    let (login, spare) = told.split_once("codex  spare").unwrap();
    assert!(
        login.contains("at its limit until") && login.contains("5 hours: 100% used"),
        "{told}"
    );
    assert!(spare.contains("only while the login is"), "{told}");
    let out = sei(home, "hang", &["account", "reopen", "codex"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    turn(home, &["exec", "--project", &project, "fake:edit it"]);
    assert_eq!(paid().last(), Some(&None));
}
