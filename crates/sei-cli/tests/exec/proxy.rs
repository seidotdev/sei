//! Requests with credentials that only the daemon has, against a service on this machine that
//! writes down everything it gets.
use super::*;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
};

const MODEL_KEY: &str = "synth-model-key-0d1f55aa";
pub(super) const TICKETS_KEY: &str = "synth-tickets-key-77b2c4";

/// Every request as it came, and how many answers were cut off by the other side.
#[derive(Default)]
struct Seen {
    requests: Vec<String>,
    cut: usize,
    /// What the service says besides.
    page: String,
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

fn answer(mut stream: TcpStream, seen: &Mutex<Seen>) {
    let mut got = Vec::new();
    let mut piece = [0; 4096];
    let request = loop {
        match stream.read(&mut piece) {
            Ok(n) if n > 0 => got.extend_from_slice(&piece[..n]),
            _ => return,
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
            break said;
        }
    };
    seen.lock().unwrap().requests.push(request.clone());
    let head =
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
    let say = |mut stream: &TcpStream, piece: &str| {
        let sent = stream.write_all(format!("{:x}\r\n{piece}\r\n", piece.len()).as_bytes());
        std::thread::sleep(Duration::from_millis(30));
        sent.is_ok()
    };
    if request.contains("/api/moved") {
        let to = "HTTP/1.1 302 Found\r\nlocation: http://169.254.169.254/latest\r\ncontent-length: 0\r\n\r\n";
        stream.write_all(to.as_bytes()).unwrap();
    } else if request.contains("\"slow\"") {
        stream.write_all(head.as_bytes()).unwrap();
        while say(&stream, "tick ") {}
        seen.lock().unwrap().cut += 1;
    } else {
        let key = [MODEL_KEY, TICKETS_KEY]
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

fn start(dir: &Path, log: &Path) -> Resident {
    let out = command(dir, "hang", &["daemon", "start"])
        .env("FAKE_TURNS_LOG", log)
        .env("MODEL_KEY", MODEL_KEY)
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
