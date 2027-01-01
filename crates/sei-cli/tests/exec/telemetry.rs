//! What Sei tells its makers, who is told before, and what stops it.
use super::purging::{end, permit};
use super::*;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Write as _,
    net::TcpListener,
    sync::{Arc, Mutex},
};

/// Run with an address to send to, a policy of the machine, and this in the environment.
fn with(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (String, String) {
    let out = command(dir, "edit", args)
        .env("SEI_TEST_TELEMETRY", "http://127.0.0.1:9")
        .env("SEI_TEST_POLICY", dir.join("policy.toml"))
        .env_remove("DO_NOT_TRACK")
        .env_remove("SEI_TELEMETRY")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    (text(&out.stdout), text(&out.stderr))
}

fn status(dir: &Path, env: &[(&str, &str)]) -> Value {
    let (out, _) = with(dir, &["telemetry", "status", "--json"], env);
    serde_json::from_str(&out).unwrap()
}

fn stopped_by(dir: &Path, env: &[(&str, &str)]) -> Vec<String> {
    let is = status(dir, env);
    let why = is["stopped_by"].as_array().unwrap();
    assert_eq!(is["active"], why.is_empty());
    let reason = |one: &Value| one["reason"].as_str().unwrap().to_owned();
    why.iter().map(reason).collect()
}

fn stop(dir: &Path) {
    with(dir, &["daemon", "stop"], &[]);
    wait_for("the daemon to go", || daemon_gone(dir));
}

fn kept(dir: &Path) -> Value {
    let (file, mut json) = (dir.join("space/telemetry.db"), None);
    // A daemon that just began can still be making it.
    wait_for("what was chosen", || {
        json = file.exists().then(|| {
            let db = rusqlite::Connection::open(&file).unwrap();
            db.query_row("SELECT json FROM state", [], |r| r.get::<_, String>(0))
        });
        matches!(json, Some(Ok(_)))
    });
    serde_json::from_str(&json.unwrap().unwrap()).unwrap()
}

/// What was chosen, without how far it was counted.
fn choice(dir: &Path) -> Value {
    let is = kept(dir);
    json!([is["on"], is["space"], is["since_ms"], is["asked"]])
}

const TOLD: &str = "Sei shares by default";

#[test]
fn nobody_is_counted_before_they_were_told_and_only_a_person_is_told() {
    let (dir, _repo, _project) = space();
    let home = dir.path();
    let file = home.join("space/telemetry.db");
    // This version has nowhere to send it, so there is nothing to tell either.
    let out = sei(home, "edit", &["telemetry", "status"]);
    assert!(text(&out.stdout).contains("nowhere to send it"), "{out:?}");
    assert!(!text(&out.stderr).contains(TOLD) && !file.exists());
    let _ = sei(home, "edit", &["daemon", "stop"]);
    wait_for("the daemon to go", || daemon_gone(home));

    // Whoever set this before the first start is not even told.
    for ban in [("DO_NOT_TRACK", "1"), ("SEI_TELEMETRY", "0")] {
        let (_, said) = with(home, &["daemon", "start"], &[ban]);
        assert!(!said.contains(TOLD) && !file.exists(), "{said}");
        assert_eq!(stopped_by(home, &[]), ["environment", "untold"]);
        stop(home);
    }
    // An agent that runs `sei` is told nothing, and that is not taken for having told anybody.
    let (_, said) = with(home, &["agents"], &[("SEI_CLI_RUN", "a-run")]);
    assert!(!said.contains(TOLD) && !file.exists(), "{said}");
    // The next one is a person. What a program reads stays as it was.
    let (out, said) = with(home, &["agents", "--json"], &[]);
    assert!(said.contains(TOLD) && said.contains("sei telemetry off"));
    serde_json::from_str::<Value>(&out).unwrap();
    assert_eq!(stopped_by(home, &[]), [""; 0]);
    assert!(!with(home, &["agents"], &[]).1.contains(TOLD));
    // Looking at it changes nothing.
    let before = choice(home);
    assert_eq!(waits(home), []);
    assert_eq!(choice(home), before);
    stop(home);

    // One that is told at its very first command begins with that.
    let new = tempfile::tempdir().unwrap();
    with(new.path(), &["agents"], &[]);
    assert_eq!(waits(new.path()), [("space_created".to_owned(), json!({}))]);
    stop(new.path());

    // A service that starts by itself has only its log to say it in.
    let (dir, _repo, _project) = space();
    let home = dir.path();
    let _ = sei(home, "edit", &["daemon", "stop"]);
    wait_for("the daemon to go", || daemon_gone(home));
    let log = home.join("service.log");
    let service = |track: &str| {
        command(home, "edit", &["daemon", "run", "--explicit"])
            .env("SEI_TEST_TELEMETRY", "http://127.0.0.1:9")
            .env("SEI_TEST_POLICY", home.join("policy.toml"))
            .env("DO_NOT_TRACK", track)
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap()
    };
    let mut banned = service("1");
    // Whoever asks before it answers starts another one, which could be the next to serve.
    let socket = home.join("space/daemon.sock");
    let answers = || std::os::unix::net::UnixStream::connect(&socket).is_ok();
    wait_for("the service to answer", answers);
    assert_eq!(stopped_by(home, &[]), ["environment", "untold"]);
    assert!(!fs::read_to_string(&log).unwrap().contains(TOLD));
    stop(home);
    banned.wait().unwrap();
    let mut service = service("0");
    wait_for("the service to say it", || {
        fs::read_to_string(&log).is_ok_and(|said| said.contains(TOLD))
    });
    wait_for("the service to answer", answers);
    let (_, said) = with(home, &["agents"], &[]);
    assert!(!said.contains(TOLD), "{said}");
    stop(home);
    service.wait().unwrap();
}

#[test]
fn any_one_ban_stops_it_and_off_stays_off() {
    let (dir, _repo, _project) = space();
    let home = dir.path();
    let _ = sei(home, "edit", &["daemon", "stop"]);
    wait_for("the daemon to go", || daemon_gone(home));
    with(home, &["agents"], &[]);
    let first = kept(home);
    assert_eq!(first["on"], true);
    let chosen = choice(home);

    // A policy counts at once, and one that says more than is known here counts as a ban.
    let policy = home.join("policy.toml");
    for (says, stop) in [
        ("telemetry = false", Some("organization")),
        ("telemetry = ", Some("policy_unreadable")),
        ("telemetry = true\nmodels = []", Some("policy_unreadable")),
        ("telemetry = true", None),
        ("", None),
    ] {
        fs::write(&policy, says).unwrap();
        assert_eq!(stopped_by(home, &[]), Vec::from_iter(stop), "{says}");
    }
    // A command from where it is not wanted stops a service that already runs, for as long as it does.
    with(home, &["daemon", "start"], &[]);
    with(home, &["agents"], &[("DO_NOT_TRACK", "1")]);
    assert_eq!(stopped_by(home, &[]), ["environment"]);
    stop(home);
    assert_eq!(stopped_by(home, &[]), [""; 0]);
    stop(home);
    with(home, &["daemon", "start", "--offline"], &[]);
    assert_eq!(stopped_by(home, &[]), ["offline"]);
    // None of that is a choice for the Space.
    assert_eq!(choice(home), chosen);

    let (_, said) = with(home, &["telemetry", "off"], &[]);
    assert!(said.is_empty(), "{said}");
    assert_eq!(stopped_by(home, &[]), ["offline", "off"]);
    stop(home);
    // Not in a new start, with a policy that allows it, or without the file.
    fs::write(&policy, "telemetry = true").unwrap();
    assert_eq!(stopped_by(home, &[]), ["off"]);
    assert_ne!(kept(home)["space"], first["space"]);
    stop(home);
    fs::remove_file(home.join("space/telemetry.db")).unwrap();
    assert_eq!(stopped_by(home, &[]), ["off"]);
    // One that is damaged proves nothing.
    stop(home);
    let of_space = |sql: &str| {
        let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
        db.execute(sql, []).unwrap()
    };
    of_space("UPDATE space_state SET telemetry_off=0");
    fs::write(home.join("space/telemetry.db"), "no database at all").unwrap();
    assert_eq!(stopped_by(home, &[]), ["unreadable"]);

    with(home, &["telemetry", "on"], &[]);
    assert_eq!(stopped_by(home, &[]), [""; 0]);
    let (again, chosen) = (kept(home), choice(home));
    assert_ne!(again["space"], first["space"]);
    assert!(again["since_ms"].as_i64() > first["since_ms"].as_i64());
    // Asked for once more, it goes on as it was.
    with(home, &["telemetry", "on"], &[]);
    assert_eq!(choice(home), chosen);
    stop(home);
}

/// What waits to be sent, without what is the same in each.
fn waits(dir: &Path) -> Vec<(String, Value)> {
    let (out, _) = with(dir, &["telemetry", "preview", "--json"], &[]);
    let preview: Value = serde_json::from_str(&out).unwrap();
    let all = preview["events"].as_array().unwrap().iter();
    all.map(|one| {
        (
            one["name"].as_str().unwrap().to_owned(),
            one["props"].clone(),
        )
    })
    .collect()
}

/// Send one command with a key of the caller's, as often as it takes.
fn keyed(dir: &Path, method: &str, params: &Value, times: usize) {
    use sei_link::{frame, rpc, uds};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for _ in 0..times {
            let socket = dir.join("space").join(uds::SOCKET);
            let mut stream = sei_os::net::UnixStream::connect(socket).await.unwrap();
            // By hand: a client says that nobody sits here, where a build runs these tests.
            let hello = rpc::hello("test", "0");
            let hello = rpc::request("1".into(), "session.hello", hello, None);
            let key = Some("the-key".to_owned());
            let asks = rpc::request("2".into(), method, params.clone(), key);
            for ask in [hello, asks] {
                frame::write(&mut stream, &ask).await.unwrap();
                let said = frame::read(&mut stream).await.unwrap();
                let said = serde_json::to_value(said).unwrap();
                assert_eq!(said["ok"], true, "{said}");
            }
        }
    });
}

#[test]
fn what_a_person_did_is_counted_once_and_says_nothing_of_what_it_was_about() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    remote::configure(home, Some(&page::relay(None, None).0));
    let _ = sei(home, "edit", &["daemon", "stop"]);
    wait_for("the daemon to go", || daemon_gone(home));
    // What was here before anybody was told stays untold.
    with(home, &["daemon", "start"], &[]);
    let _stop = Resident(home.to_owned());
    assert_eq!(waits(home), []);

    let made = |args: &[&str], env: &[(&str, &str)]| -> String {
        let new = [&["tasks", "create", "--project", &project], args].concat();
        let made: Value = serde_json::from_str(&with(home, &new, env).0).unwrap();
        made["work_item_id"].as_str().unwrap().to_owned()
    };
    let other = home.join("plumcake");
    git_repo(&other);
    with(home, &["project", "add", other.to_str().unwrap()], &[]);
    let goal = made(&["--kind", "goal", "Plumcake goal"], &[]);
    let task = made(&["Plumcake task fake:edit"], &[]);
    // An agent or a build does the same.
    for by in ["CLAUDECODE", "CI"] {
        made(&["Plumcake of a program"], &[(by, "1")]);
    }
    let to = ["tasks", "update", &task, "--goal", &goal];
    // To look at it first is nothing that a person did to it.
    let shown = with(home, &to, &[]).0;
    let seen = shown.trim().rsplit(' ').next().unwrap();
    with(home, &[&to[..], &["--seen", seen]].concat(), &[]);
    // A reply that was lost is asked for again.
    let new = json!({ "project_id": project, "kind": "task", "title": "Plumcake again" });
    keyed(home, "work_item.create", &new, 3);
    let run = ["tasks", "run", &task, "--pass-env", "FAKE_CODEX"];
    with(home, &run, &[]);
    // That is wrong, and it is not the product that failed.
    assert!(
        !sei(home, "edit", &["tasks", "run", "wrk_nothing"])
            .status
            .success()
    );
    let (phone, _) = remote::paired(home, "Plumcake phone", &["--allow", "all"]);
    let new = [
        "tasks",
        "create",
        "--project",
        &project,
        "Plumcake from afar",
    ];
    let (code, _, said) = remote::there(phone.path(), &new);
    assert_eq!(code, 0, "{said}");

    let all = waits(home);
    let names: Vec<_> = all.iter().map(|(name, _)| name.as_str()).collect();
    let is = [
        "project_added",
        "goal_created",
        "task_created",
        "work_relationship_changed",
        "task_created",
        "remote_action_completed",
        "task_created",
    ];
    assert_eq!(names, is, "{all:?}");
    // The Goal goes by one name wherever it is meant, and that is not its own.
    let (of_goal, before, joined) = (&all[1].1, &all[2].1, &all[3].1);
    assert_eq!(of_goal["goal"], joined["to"]);
    assert_eq!(
        (&before["task"], before.get("goal")),
        (&joined["task"], None)
    );
    assert_eq!(all[6].1["surface"], "device");
    let text = json!(all).to_string();
    for hidden in ["lumcake", &project, &goal, &task, "wrk_", "phone", "/"] {
        assert!(!text.contains(hidden), "{hidden}: {text}");
    }
    // It looks for what nobody asked for as a command when it starts, and now and then.
    stop(home);
    with(home, &["daemon", "start"], &[]);
    let mut all = all;
    all.push(("device_paired".into(), json!({ "device": "cli" })));
    wait_for("the phone to be counted", || waits(home) == all);
    let kept = with(home, &["telemetry", "preview"], &[]).0;
    assert!(kept.contains("work_relationship_changed"), "{kept}");

    // What is done while it is forbidden is not counted later either, and neither is that day.
    fs::write(home.join("policy.toml"), "telemetry = false").unwrap();
    made(&["Plumcake in secret"], &[]);
    fs::write(home.join("policy.toml"), "").unwrap();
    assert_eq!(waits(home), all);
    made(&["Plumcake in the open"], &[]);
    assert_eq!(waits(home).len(), all.len() + 1);

    // Off leaves nothing of it in the file, and on is a new beginning.
    with(home, &["telemetry", "off"], &[]);
    assert_eq!(waits(home), []);
    let file = fs::read(home.join("space/telemetry.db")).unwrap();
    assert!(!text_in(&file, &goal) && !text_in(&file, "task_created"));
    with(home, &["telemetry", "on"], &[]);
    assert_eq!(waits(home), []);
}

fn text_in(file: &[u8], what: &str) -> bool {
    file.windows(what.len()).any(|part| part == what.as_bytes())
}

#[test]
fn a_day_is_counted_when_it_is_over_and_only_if_nothing_forbade_it() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    let _ = sei(home, "edit", &["daemon", "stop"]);
    wait_for("the daemon to go", || daemon_gone(home));
    let up = || drop(with(home, &["daemon", "start"], &[]));
    up();
    let run = [
        "exec",
        "--project",
        &project,
        "--pass-env",
        "FAKE_CODEX",
        "Plumcake",
    ];
    with(home, &run, &[]);
    stop(home);
    let state = || kept(home);
    let shift = |days: i64| {
        let mut is = state();
        for (field, by) in [
            ("since_ms", 86_400_000),
            ("looked_ms", 86_400_000),
            ("next_day", 1),
        ] {
            is[field] = json!(is[field].as_i64().unwrap() - days * by);
        }
        is["version"] = json!("0.0.9");
        let db = rusqlite::Connection::open(home.join("space/telemetry.db")).unwrap();
        db.execute("UPDATE state SET json=?", [is.to_string()])
            .unwrap();
        db.execute("UPDATE done SET at_ms=at_ms-86400000*?", [days])
            .unwrap();
        let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
        let sql =
            "UPDATE usage_attempts SET occurred_at=strftime('%Y-%m-%dT%H:%M:%fZ',occurred_at,?)";
        assert_eq!(db.execute(sql, [format!("-{days} days")]).unwrap(), 1);
    };
    // It is the next day, and another version runs.
    shift(1);
    up();
    let daily = || {
        waits(home)
            .into_iter()
            .filter(|(name, _)| name == "space_daily")
            .collect::<Vec<_>>()
    };
    wait_for("the day to be closed", || daily().len() == 1);
    let day = &daily()[0].1;
    assert_eq!(day["sessions"], json!({ "codex": 1 }));
    assert_eq!(day["runs"], json!({}));
    let updates = |all: Vec<(String, Value)>| {
        all.into_iter()
            .filter(|(name, _)| name == "update_completed")
            .count()
    };
    assert_eq!(updates(waits(home)), 1);
    let next = state()["next_day"].clone();
    assert!(next.as_i64() > state()["since_ms"].as_i64().map(|ms| ms / 86_400_000));
    // Once, however often it starts.
    stop(home);
    up();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!((daily().len(), updates(waits(home))), (1, 1));
    // A day on which it was forbidden for a while is left out as a whole.
    fs::write(home.join("policy.toml"), "telemetry = false").unwrap();
    with(
        home,
        &["tasks", "create", "--project", &project, "In secret"],
        &[],
    );
    stop(home);
    fs::write(home.join("policy.toml"), "").unwrap();
    assert_eq!(
        state()["next_day"].as_i64(),
        next.as_i64().map(|day| day + 1)
    );
}

/// Who registered and what arrived at a service that keeps to the contract, and what it is told to do.
#[derive(Default)]
struct Kept {
    /// The Space of each key, its last batch, and whether it takes no more from it.
    keys: HashMap<String, (String, u64, bool)>,
    spaces: HashMap<String, String>,
    /// Which of both was asked for, in this order.
    asked: Vec<String>,
    events: Vec<Value>,
    down: bool,
    /// It answers only when that is over.
    slow: bool,
    /// How far its clock is ahead.
    ahead_ms: i64,
    /// What it says of these events, instead of having taken them.
    says: HashMap<String, &'static str>,
}

struct Service {
    url: String,
    kept: Arc<Mutex<Kept>>,
}

/// The text that `signed` has in it, if it was signed for `purpose`, and by whom.
fn opened(signed: &Value, purpose: &str) -> Option<(String, Value)> {
    let hex = |field: &str| {
        data_encoding::HEXLOWER
            .decode(signed[field].as_str()?.as_bytes())
            .ok()
    };
    let (key, signature) = (hex("key")?, hex("signature")?);
    let body = signed["body"].as_str()?;
    let by = key.try_into().ok()?;
    let right = sei_crypto::verify(&by, purpose, body.as_bytes(), &signature.try_into().ok()?);
    let body = serde_json::from_str(body).ok()?;
    right.then(|| (signed["key"].as_str().unwrap().to_owned(), body))
}

impl Kept {
    fn answer(&mut self, path: &str, signed: &Value) -> (u16, Value) {
        let no = |status, error: &str| (status, json!({ "error": error }));
        if self.down {
            return no(503, "away");
        }
        self.asked.push(path.into());
        let purpose = match path {
            "/v1/register" => "sei-telemetry-register-v1",
            _ => "sei-telemetry-events-v1",
        };
        let (key, body) = opened(signed, purpose).expect("a right signature");
        let now = i64::try_from(std::time::UNIX_EPOCH.elapsed().unwrap().as_millis()).unwrap();
        let now = now + self.ahead_ms;
        if (body["at_ms"].as_i64().unwrap() - now).abs() > 5 * 60 * 1000 {
            return (400, json!({ "error": "clock", "now_ms": now }));
        }
        if self.keys.get(&key).is_some_and(|(.., revoked)| *revoked) {
            return no(403, "revoked");
        }
        if path == "/v1/register" {
            let space = body["space"].as_str().unwrap().to_owned();
            // Each key names the next, from the one that it was up to the one that asks.
            let mut is = self.spaces.get(&space).cloned();
            for link in body["after"].as_array().unwrap() {
                let (by, says) = opened(link, "sei-telemetry-goes-on-v1").expect("a right link");
                if Some(&by) == is.as_ref() && says["space"] == *space {
                    is = says["to"].as_str().map(Into::into);
                }
            }
            if is.is_some_and(|is| is != key) {
                return no(409, "number");
            }
            if let Some(before) = self.spaces.insert(space.clone(), key.clone())
                && before != key
            {
                self.keys.remove(&before);
            }
            self.keys.entry(key).or_insert((space, 0, false));
            return (200, json!({}));
        }
        let Some((space, last, _)) = self.keys.get_mut(&key) else {
            return no(401, "unknown");
        };
        let batch = body["batch"].as_u64().unwrap();
        if batch <= *last {
            return (409, json!({ "error": "batch", "last": *last }));
        }
        *last = batch;
        let mut results = json!({});
        for event in body["events"].as_array().unwrap() {
            assert_eq!(event["space"], **space);
            let says = self.says.get(event["name"].as_str().unwrap());
            let says = *says.unwrap_or(&"taken");
            results[event["id"].as_str().unwrap()] = json!(says);
            if says == "taken" {
                self.events.push(event.clone());
            }
        }
        (
            200,
            json!({ "results": results, "until_ms": now + 86_400_000 }),
        )
    }
}

fn service() -> Service {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let kept = Arc::<Mutex<Kept>>::default();
    let all = kept.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, all) = (stream.unwrap(), all.clone());
            std::thread::spawn(move || {
                let Some(request) = super::proxy::request(&mut stream) else {
                    return;
                };
                let (head, body) = request.split_once("\r\n\r\n").unwrap();
                let path = head.split(' ').nth(1).unwrap();
                let body = serde_json::from_str(body).unwrap();
                let (status, says) = all.lock().unwrap().answer(path, &body);
                while all.lock().unwrap().slow {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let says = says.to_string();
                let length = says.len();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} So\r\ncontent-type: application/json\r\ncontent-length: {length}\r\n\r\n{says}"
                );
            });
        }
    });
    Service { url, kept }
}

impl Service {
    fn is(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.kept.lock().unwrap()
    }

    /// It looks for what waits when it starts, and not again for a minute.
    fn start(&self, dir: &Path) {
        let env = [
            ("SEI_TEST_TELEMETRY", &*self.url),
            ("SEI_TEST_LOOPBACK", "1"),
        ];
        with(dir, &["daemon", "start"], &env);
    }

    fn again(&self, dir: &Path) {
        stop(dir);
        self.start(dir);
    }

    /// How many keys and Spaces it knows.
    fn known(&self) -> (usize, usize) {
        let is = self.is();
        (is.keys.len(), is.spaces.len())
    }

    fn names(&self) -> Vec<String> {
        let is = self.is();
        let names = is.events.iter().map(|one| one["name"].as_str().unwrap());
        names.map(Into::into).collect()
    }
}

/// All that waits, as it is.
fn preview(dir: &Path) -> Vec<Value> {
    let (out, _) = with(dir, &["telemetry", "preview", "--json"], &[]);
    let preview: Value = serde_json::from_str(&out).unwrap();
    preview["events"].as_array().unwrap().clone()
}

fn makes(dir: &Path, project: &str, title: &str) {
    with(dir, &["tasks", "create", "--project", project, title], &[]);
}

#[test]
fn what_waits_is_sent_as_it_was_and_what_is_off_is_never_sent() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    let _ = sei(home, "edit", &["daemon", "stop"]);
    wait_for("the daemon to go", || daemon_gone(home));
    let service = service();
    service.is().down = true;
    service.start(home);
    let _stop = Resident(home.to_owned());
    makes(home, &project, "Plumcake");
    let other = home.join("other");
    git_repo(&other);
    with(home, &["project", "add", other.to_str().unwrap()], &[]);
    let first = preview(home);
    assert_eq!(first.len(), 2);
    // A Session that is erased takes along what waits about it, and nothing else.
    let run = [
        "exec",
        "--project",
        &project,
        "--pass-env",
        "FAKE_CODEX",
        "Plumcake",
    ];
    let session: Value = serde_json::from_str(&with(home, &run, &[]).0).unwrap();
    let session = session["session"]["session_id"].as_str().unwrap();
    assert_eq!(preview(home)[2]["name"], "session_started");
    let args = ["session", "purge", session];
    let grant = permit(home, &args, &format!("allow {}", end(session)));
    let run = [&args[..], &["--grant", &grant]].concat();
    let word = format!("purge {}\n", end(session));
    let (code, shown) = typing(command(home, "edit", &run), &word);
    assert!(code == 0, "{shown}");
    assert_eq!(preview(home), first);

    // It is away when it is asked, and all of it is still here after that.
    service.again(home);
    wait_for("it to be missed", || {
        status(home, &[])["failing"].is_string()
    });
    assert_eq!(preview(home), first);

    // One it wants later, and that is in the way of no other.
    service.is().down = false;
    service.is().says.insert("project_added".into(), "later");
    service.again(home);
    wait_for("it to arrive", || service.names() == ["task_created"]);
    wait_for("it to be over here", || preview(home).len() == 1);
    assert_eq!(service.is().events[0], first[0]);
    let is = status(home, &[]);
    assert_eq!(is["number"], first[0]["space"]);
    assert_eq!((&is["waiting"], &is["later"]), (&json!(1), &json!(1)));
    assert_eq!(is["failing"], Value::Null);
    service.is().says.clear();
    service.again(home);
    makes(home, &project, "Plumcake");
    service.again(home);
    wait_for("the next to arrive", || service.names().len() == 2);
    assert_eq!(service.is().asked[..2], ["/v1/register", "/v1/events"]);
    assert_eq!(preview(home), first[1..]);

    // It has forgotten the key, or counted further, or the clock here is wrong.
    let forgets = |is: &mut Kept| {
        is.keys.clear();
        is.spaces.clear();
    };
    let counts = |is: &mut Kept| is.keys.values_mut().for_each(|key| key.1 += 50);
    let ahead = |is: &mut Kept| is.ahead_ms = 86_400_000;
    let cases: [&dyn Fn(&mut Kept); 3] = [&forgets, &counts, &ahead];
    for (at, case) in cases.into_iter().enumerate() {
        makes(home, &project, "Plumcake");
        case(&mut service.is());
        service.again(home);
        wait_for("it to come to terms", || service.names().len() == 3 + at);
        wait_for("it to be over here", || preview(home).len() == 1);
    }
    service.is().ahead_ms = 0;
    // One that it never takes is gone, too.
    service.is().says.insert("task_created".into(), "refused");
    makes(home, &project, "Plumcake");
    service.again(home);
    wait_for("it to be refused", || preview(home).len() == 1);
    service.is().says.clear();

    // It is off at once, also while an answer is awaited, and nothing of it comes back.
    let before = kept(home)["space"].clone();
    makes(home, &project, "Plumcake");
    service.is().slow = true;
    let asked = service.is().asked.len();
    service.again(home);
    wait_for("it to be asked", || service.is().asked.len() > asked);
    with(home, &["telemetry", "off"], &[]);
    let asked = service.is().asked.clone();
    with(home, &["telemetry", "on"], &[]);
    makes(home, &project, "Plumcake");
    service.is().slow = false;
    let waits = preview(home);
    assert_eq!(waits.len(), 1);
    assert_ne!(waits[0]["space"], before);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(preview(home), waits);
    // Turning it off is told to nobody.
    assert_eq!(service.is().asked, asked);
    service.again(home);
    wait_for("the new one to arrive", || {
        service.is().events.last() == waits.first()
    });
    assert_eq!(service.is().spaces.len(), 2);

    // One that it takes nothing from stays so. It does not go on under another name.
    let is = kept(home)["space"].clone();
    service.is().keys.values_mut().for_each(|key| key.2 = true);
    makes(home, &project, "Plumcake");
    service.again(home);
    wait_for("it to be told so", || stopped_by(home, &[]) == ["revoked"]);
    let asked = service.is().asked.len();
    service.again(home);
    assert_eq!(stopped_by(home, &[]), ["revoked"]);
    assert_eq!(
        (service.is().asked.len(), &kept(home)["space"]),
        (asked, &is)
    );
}

#[test]
fn a_space_that_moves_or_is_recovered_goes_on_and_a_copy_does_not() {
    use super::transfer::{done, receive, secret};
    const PASS: &str = "correct horse battery";
    let (dir, _repo, project) = space();
    let from = dir.path();
    let _ = sei(from, "edit", &["daemon", "stop"]);
    wait_for("the daemon to go", || daemon_gone(from));
    let service = service();
    service.start(from);
    makes(from, &project, "Plumcake");
    service.again(from);
    wait_for("it to arrive", || service.names().len() == 1);
    let space = kept(from)["space"].clone();
    let key = |dir: &Path| kept(dir)["key"].as_str().unwrap().to_owned();
    makes(from, &project, "Plumcake that waits");
    stop(from);

    // A copy is told of anew. What waits, and the keys, stay behind.
    let send = |from: &Path, how: &str| {
        let (to, request) = receive();
        let file = from.join(format!("{how}.package"));
        let file = file.to_str().unwrap();
        done(secret(
            from,
            &["space", "export", file, how, &request],
            PASS,
        ));
        let receipt = done(secret(to.path(), &["space", "import", file], PASS));
        assert!(!to.path().join("space/telemetry-next.json").exists());
        (to, receipt)
    };
    let (copy, _) = send(from, "--clone-to");
    assert!(!copy.path().join("space/telemetry.db").exists());

    let old = key(from);
    let (to, receipt) = send(from, "--move-to");
    let to = to.path();
    done(super::remote::run(from, &["space", "complete", &receipt]));
    assert!(!from.join("space/telemetry.db").exists());
    assert_eq!(kept(to)["space"], space);
    assert_ne!(key(to), old);
    assert_eq!(preview(to), [] as [Value; 0]);
    let _to = Resident(to.to_owned());
    stop(to);
    service.start(to);
    makes(to, &project, "Plumcake");
    service.again(to);
    wait_for("it to go on", || service.names().len() == 2);
    // The same work and Space, and only the new key is good for it.
    assert_eq!(service.is().events[1]["space"], space);
    assert_eq!(service.known(), (1, 1));

    let recovery = done(super::remote::run(to, &["space", "recovery-code"]));
    makes(to, &project, "Plumcake");
    stop(to);
    let before = key(to);
    done(secret(
        to,
        &["space", "recover", "--old-host-is-off"],
        &recovery,
    ));
    assert_ne!(key(to), before);
    service.start(to);
    wait_for("it to go on", || service.names().len() == 4);
    assert_eq!(service.names()[3], "recovery_completed");
    assert_eq!(service.known(), (1, 1));

    // Whoever recovers a Space lets it go on.
    let (is, _) = with(to, &["estop", "--status", "--json"], &[]);
    let is: Value = serde_json::from_str(&is).unwrap();
    let at = is["stops"][0]["at"].as_str().unwrap();
    with(to, &["estop", "--release", "--at", at], &[]);
    // Without the proof it begins anew, by itself.
    makes(to, &project, "Plumcake");
    stop(to);
    let of = |sql: &str, with: &str| {
        let db = rusqlite::Connection::open(to.join("space/telemetry.db")).unwrap();
        db.execute(sql, [with]).unwrap()
    };
    let mut is = kept(to);
    let other = sei_crypto::Signer::generate().unwrap();
    is["key"] = json!(data_encoding::HEXLOWER.encode(&*other.private()));
    is["registered"] = json!(false);
    of("UPDATE state SET json=?", &is.to_string());
    service.start(to);
    wait_for("another number", || kept(to)["space"] != space);
    makes(to, &project, "Plumcake");
    service.again(to);
    wait_for("the new one to arrive", || service.names().len() == 5);
    assert_ne!(service.is().events[4]["space"], space);
}
