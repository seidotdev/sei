//! What a plugin has sent to a service outside, against one on this machine.
use super::super::{channels, plugins::Author, proxy::request, tools::Space, *};
use serde_json::{Value, json};
use std::{
    io::Write,
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
};

/// Under which `Space` starts everything.
const KEY: &str = "tracker-0123456789abcdef";

/// Has its one request sent, and tells what it learned.
const PROGRAM: &str = r#"#!/usr/bin/env python3
import json, sys
call = json.loads(sys.stdin.readline())["call"]
given = call["input"]
def done(output):
    print(json.dumps({"done": {"output": output}}))
if "act" in given:
    body = given["what"]["body"]
    done({"ok": True} if body["ref"] != "refs/heads/held" else {"refuse": "it is held"})
elif "why" in given:
    why = given["why"]
    if "began" in why:
        done({"request": {"name": "build", "input": {"branch": "main"}}, "state": 1})
    else:
        done({"done": json.dumps(why["request"]), "state": 2})
else:
    print(json.dumps({"send": {"id": 1, "name": "build", "input": given}}), flush=True)
    done({"told": json.loads(sys.stdin.readline())})
"#;

#[derive(Default)]
struct Builds {
    /// Every request to start one, whole.
    asked: Vec<String>,
    /// The keys of those that it shows.
    known: Vec<String>,
    looked: usize,
    /// How the next one ends, if not with a yes.
    next: &'static str,
}

struct Service {
    port: u16,
    builds: Arc<Mutex<Builds>>,
}

impl Service {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let builds = Arc::new(Mutex::new(Builds::default()));
        let shared = builds.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let builds = shared.clone();
                std::thread::spawn(move || answer(stream, &builds));
            }
        });
        Self { port, builds }
    }

    fn next(&self, how: &'static str) {
        self.builds.lock().unwrap().next = how;
    }

    fn asked(&self) -> usize {
        self.builds.lock().unwrap().asked.len()
    }

    fn looked(&self) -> usize {
        self.builds.lock().unwrap().looked
    }
}

fn answer(mut stream: TcpStream, builds: &Mutex<Builds>) {
    let Some(said) = request(&mut stream) else {
        return;
    };
    let (head, body) = said.split_once("\r\n\r\n").unwrap();
    let mut all = builds.lock().unwrap();
    let mut say = |status: &str, answer: Value| {
        let answer = answer.to_string();
        let length = answer.len();
        let to = "location: /ci/elsewhere\r\n";
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\n{to}content-length: {length}\r\n\r\n{answer}"
        );
    };
    if !head.contains(&format!("Bearer {KEY}")) {
        return say("401 Unauthorized", json!({}));
    }
    if head.starts_with("GET /ci/builds?key=") {
        all.looked += 1;
        let known = all.known.iter();
        let known: Vec<_> = known
            .map(|key| json!({ "key": key, "build": { "id": "found" }, "login": KEY }))
            .collect();
        return say("200 OK", json!({ "builds": known }));
    }
    assert!(head.starts_with("POST /ci/builds "), "{head}");
    all.asked.push(said.clone());
    let how = std::mem::take(&mut all.next);
    let key: Value = serde_json::from_str(body).unwrap();
    if how != "gone" {
        all.known.push(key["key"].as_str().unwrap().to_owned());
    }
    match how {
        "" => say(
            "201 Created",
            json!({ "build": { "id": all.asked.len() }, "login": KEY }),
        ),
        "no" => say("422 Unprocessable Content", json!({ "error": KEY })),
        "moved" => say("307 Temporary Redirect", json!({})),
        "hang" => {
            drop(all);
            std::thread::sleep(Duration::from_secs(60));
        }
        // The connection ends without a word.
        _ => {}
    }
}

/// The daemon ends before its folder goes.
struct Requested {
    _up: Resident,
    s: Space,
    service: Service,
    author: Author,
}

impl Requested {
    fn new() -> Self {
        let service = Service::start();
        let port = service.port;
        let config = format!(
            r#"webhooks = "127.0.0.1:0"
[[credentials]]
name = "ci"
kind = "service"
url = "http://127.0.0.1:{port}/ci"
auth = "env://TRACKER_KEY"
[[credentials]]
name = "docs"
kind = "service"
url = "http://127.0.0.1:{port}/c"
auth = "env://TRACKER_KEY"
[[credentials]]
name = "repo"
kind = "github"
url = "http://127.0.0.1:{port}/hub"
auth = "env://TRACKER_KEY"
"#
        );
        let (s, _up) = Space::new(&config);
        fs::write(s.dir.path().join("demo/a.txt"), "of the project").unwrap();
        Self {
            _up,
            s,
            service,
            author: Author::new(),
        }
    }

    fn install(&self) -> String {
        let place = self.author.0.path().join("ci");
        fs::create_dir_all(&place).unwrap();
        fs::write(place.join("run"), PROGRAM).unwrap();
        fs::set_permissions(place.join("run"), PermissionsExt::from_mode(0o755)).unwrap();
        let offer = |effect: &str| {
            json!({ "version": 1, "about": "Builds", "effect": effect,
                "input": { "type": "object" }, "output": { "type": "object" } })
        };
        let at = format!("http://127.0.0.1:{}/ci/builds", self.service.port);
        let branch = json!({ "type": "object", "additionalProperties": false, "required": ["branch"],
            "properties": { "branch": { "type": "string" } } });
        let manifest = json!({ "sei_plugin": "1.0", "id": "example/ci", "version": "1",
            "source": "https://example.com/c", "about": "Starts builds",
            "run": { "any": "run" }, "files": ["run"],
            "provides": { "ci.build": offer("write"), "ci.show": offer("read") },
            "workflows": { "ci.again": { "version": 1, "about": "Builds what was pushed" } },
            "hooks": { "ci.held": { "version": 1, "about": "Holds some", "does": "veto", "on": ["request"] } },
            "requests": { "build": { "version": 1, "about": "Starts a build", "method": "POST",
                "url": at, "headers": { "x-target": "StartBuild" }, "input": branch,
                "body": { "ref": "refs/heads/{branch}", "key": "{operation}" },
                "answer": { "id": "build.id" },
                "look": { "url": format!("{at}?key={{operation}}"), "list": "builds", "key": "key" } } } });
        fs::write(place.join("plugin.json"), manifest.to_string()).unwrap();
        let made = self.author.sei(&["plugin", "pack", "ci"]);
        assert!(made.status.success(), "{}", text(&made.stderr));
        let made = text(&made.stdout);
        let (file, digest) = made.trim().split_once("\ndigest ").unwrap();
        let file = self.author.0.path().join(file);
        let install = ["plugin", "install", file.to_str().unwrap(), "--project"];
        let more = [&self.s.project, "--approve", digest];
        self.s.done(&[&install[..], &more].concat());
        let list = ["plugin", "list", "--project", &self.s.project, "--json"];
        let plugin = self.s.json(&list)["plugins"][0]["id"].take();
        let plugin = plugin.as_str().unwrap().to_owned();
        for capability in ["ci.build", "ci.show"] {
            self.s.done(&["plugin", "bind", &plugin, capability]);
        }
        plugin
    }

    fn allow(&self, plugin: &str, more: &[&str]) -> String {
        let allow = ["plugin", "allow", plugin, "build", "--credential", "ci"];
        let said = self.s.done(&[&allow[..], more].concat());
        said.split_whitespace().next().unwrap().to_owned()
    }

    fn call(&self, capability: &str, branch: &str) -> Command {
        let input = json!({ "branch": branch }).to_string();
        let call = ["plugin", "call", capability, "--project", &self.s.project];
        self.s.command(&[&call[..], &["--input", &input]].concat())
    }

    /// What the plugin was told of the request that it wanted.
    fn build(&self, branch: &str) -> Value {
        let out = self.call("ci.build", branch).output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        said["told"].clone()
    }

    fn sent(&self) -> Vec<Value> {
        let all = ["plugin", "requests", "--project", &self.s.project, "--json"];
        self.s.json(&all)["sent"].as_array().unwrap().clone()
    }

    fn card(&self) -> Option<Value> {
        let all = self.s.json(&["feed", "list", "--json"])["cards"].take();
        let mut all = all.as_array().unwrap().iter();
        all.find(|card| card["kind"] == "request").cloned()
    }

    fn die(&self) {
        let home = self.s.dir.path();
        signal(daemon_pid(home), nix::sys::signal::Signal::SIGKILL);
        wait_for("the daemon to go", || daemon_gone(home));
        self.s.done(&["daemon", "start"]);
    }
}

#[test]
fn a_plugin_has_only_what_the_user_allowed_sent_and_never_sees_with_what() {
    let r = Requested::new();
    let plugin = r.install();
    let refused = |branch: &str| {
        let before = r.service.asked();
        let told = r.build(branch);
        assert_eq!(r.service.asked(), before, "nothing went out: {told}");
        told["refused"]["why"].as_str().unwrap().to_owned()
    };
    assert!(refused("main").contains("did not allow"));
    let allow = ["plugin", "allow", &plugin, "build", "--credential"];
    for wrong in ["docs", "repo", "other"] {
        r.s.refused(&[&allow[..], &[wrong]].concat());
    }
    let agent =
        r.s.command(&[&allow[..], &["ci"]].concat())
            .env("CLAUDECODE", "1")
            .output()
            .unwrap();
    assert!(!agent.status.success(), "only the user decides this");
    let allowed = r.allow(&plugin, &["--match", "branch=main"]);
    assert!(refused("release").contains("only for"));

    let told = r.build("main")["answer"]["output"].take();
    assert_eq!(told["state"], "done", "{told}");
    assert_eq!(told["answer"], json!({ "id": 1 }), "only what it named");
    let asked = r.service.builds.lock().unwrap().asked[0].clone();
    let operation = told["operation"].as_str().unwrap();
    assert!(asked.contains("x-target: StartBuild") && asked.contains("refs/heads/main"));
    assert!(asked.contains(operation), "{asked}");
    // Whoever only reads for somebody cannot change anything through it.
    let read = r.call("ci.show", "main").output().unwrap();
    assert!(text(&read.stdout).contains("only asked to read"));
    assert_eq!(r.service.asked(), 1);

    // It said no, and the plugin may try something else.
    r.service.next("no");
    let told = r.build("main");
    assert_eq!(told["answer"]["output"]["state"], "failed", "{told}");
    r.s.done(&["daemon", "stop"]);
    wait_for("it to go", || daemon_gone(r.s.dir.path()));
    r.s.done(&["daemon", "start", "--offline"]);
    assert!(refused("main").contains("offline"));
    r.s.done(&["daemon", "stop"]);
    wait_for("it to go", || daemon_gone(r.s.dir.path()));
    r.s.done(&["daemon", "start"]);
    r.s.done(&["plugin", "disallow", &allowed]);
    assert!(refused("main").contains("did not allow"));

    // The service repeats the key each time. Nothing of that is kept, or told to anybody.
    let found = Command::new("grep")
        .args(["-rlaF", KEY])
        .arg(r.s.dir.path())
        .output()
        .unwrap();
    assert_eq!(text(&found.stdout), "");
}

#[test]
fn a_request_without_an_answer_is_looked_for_and_never_sent_again() {
    let r = Requested::new();
    let plugin = r.install();
    r.allow(&plugin, &[]);
    r.s.done(&["plugin", "hook", &plugin, "ci.held"]);
    let held = r.build("held");
    let why = held["refused"]["why"].as_str().unwrap();
    assert!(why.contains("it is held"), "{why}");
    assert_eq!(r.service.asked(), 0);
    let state = || r.sent()[0]["state"].as_str().unwrap().to_owned();

    // The service has it, and shows it.
    r.service.next("lost");
    assert_eq!(r.build("a")["answer"]["output"]["state"], "unknown");
    wait_for("it to be found", || state() == "sent");
    assert_eq!(r.sent()[0]["external_ref"], "found");
    assert_eq!((r.service.asked(), r.card()), (1, None));

    // The daemon dies while the service is at work on it.
    r.service.next("hang");
    let mut client = r.call("ci.build", "b").spawn().unwrap();
    wait_for("it to be asked", || r.service.asked() == 2);
    r.die();
    let _ = client.wait();
    wait_for("it to be found", || state() == "sent");
    assert_eq!(r.service.asked(), 2);

    // It leads elsewhere, or is not there. Then only a person can say what became of it.
    for (n, how) in ["moved", "gone"].into_iter().enumerate() {
        r.service.next(how);
        if how == "moved" {
            // It knows nothing of this one either.
            r.service.builds.lock().unwrap().known.clear();
        }
        let told = r.build("c")["answer"]["output"].take();
        assert_eq!(told["state"], "unknown", "{told}");
        if how == "moved" {
            r.service.builds.lock().unwrap().known.clear();
        }
        let looked = r.service.looked();
        r.die();
        wait_for("it to be looked for", || r.service.looked() > looked);
        assert_eq!((r.service.asked(), state()), (3 + n, "unknown".into()));
        let again = r.build("c");
        let why = again["refused"]["why"].as_str().unwrap();
        assert!(why.contains(told["operation"].as_str().unwrap()), "{why}");
        let card = r.card().unwrap();
        let of = |key: &str| card[key].as_str().unwrap();
        let choice = ["arrived", "not_arrived"][n];
        let seen = ["feed", "respond", of("card_id"), choice, "--seen"];
        r.s.done(&[&seen[..], &[of("version")]].concat());
        assert_eq!((state(), r.card()), (["sent", "failed"][n].into(), None));
    }
    assert_eq!(r.build("d")["answer"]["output"]["state"], "done");
    assert_eq!(r.service.asked(), 5);
}

#[test]
fn a_step_of_a_workflow_has_a_request_sent_and_goes_on_with_what_became_of_it() {
    let r = Requested::new();
    let plugin = r.install();
    r.allow(&plugin, &[]);
    let add = ["channel", "add", "repo", "--project", &r.s.project];
    r.s.done(&[&add[..], &["--allow", "ann"]].concat());
    let channel = || r.s.json(&["channel", "list", "--json"])["channels"][0].take();
    wait_for("the address", || channel()["address"].is_string());
    let id = channel()["channel_id"].as_str().unwrap().to_owned();
    let on = ["plugin", "on", &plugin, "ci.again", "--channel", &id];
    r.s.done(&[&on[..], &["--event", "push"]].concat());
    let event = json!({ "ref": "refs/heads/main", "after": "c1", "before": "c0", "sender": { "login": "ann" },
        "repository": { "full_name": "acme/api" } });
    let flow = || {
        let all = ["plugin", "flows", "--project", &r.s.project, "--json"];
        r.s.json(&all)["flows"][0].take()
    };
    // The daemon dies after the step, before anybody knows how the request ended.
    r.service.next("hang");
    let address = channel()["address"].as_str().unwrap().to_owned();
    let told = channels::post(&address, "push", "1", &event.to_string(), KEY);
    assert_eq!(told, 202);
    wait_for("it to be asked", || r.service.asked() == 1);
    assert_eq!(flow()["phase"], "waiting");
    r.service.builds.lock().unwrap().known.clear();
    r.die();
    wait_for("the card", || r.card().is_some());
    assert_eq!(flow()["phase"], "waiting", "nobody knows yet");
    let card = r.card().unwrap();
    let of = |key: &str| card[key].as_str().unwrap();
    // It turns up in the end, and that counts more than what the user believes.
    let key = of("card_id").to_owned();
    r.service.builds.lock().unwrap().known.push(key.clone());
    let seen = ["feed", "respond", &key, "not_arrived", "--seen"];
    r.s.done(&[&seen[..], &[of("version")]].concat());
    wait_for("it to go on", || flow()["phase"] == "done");
    let note = flow()["note"].as_str().unwrap().to_owned();
    assert!(
        note.contains("\"done\"") && note.contains("found"),
        "{note}"
    );
    assert_eq!(r.service.asked(), 1);
}
