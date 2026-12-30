//! What a plugin has sent to a service outside, against one on this machine.
use super::super::{channels, plugins::Author, proxy::request, remote, tools::Space, *};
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
WAITS = False
def done(output):
    print(json.dumps({"done": {"output": output}}))
if "act" in given:
    body = given["what"]["body"]
    done({"ok": True} if body["ref"] != "refs/heads/held" else {"refuse": "it is held"})
elif "why" in given:
    why = given["why"]
    if "began" in why:
        sha = why["began"]["body"]["after"]
        done({"request": {"name": "build", "input": {"branch": "main"}}, "state": sha})
    elif WAITS and "request" in why:
        done({"wait": {"on": ["check_run"], "match": {"check_run.head_sha": given["state"]}, "hours": 1}, "state": given["state"]})
    elif WAITS:
        done({"done": "ended by VERSION", "state": None})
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
    /// How often somebody asked for a token, and how the next one is answered.
    logins: usize,
    login: &'static str,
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
    let (method, path) = head.split_once(' ').unwrap();
    let mut all = builds.lock().unwrap();
    if path.starts_with("/login") {
        all.logins += 1;
        let how = std::mem::take(&mut all.login);
        let token = format!("synth-access-{}", all.logins);
        drop(all);
        return login(stream, head, body, how, &token);
    }
    let mut say = |status: &str, answer: Value| {
        let answer = answer.to_string();
        let length = answer.len();
        let to = "location: /ci/elsewhere\r\n";
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\n{to}content-length: {length}\r\n\r\n{answer}"
        );
    };
    let good = match path.split('/').nth(1) {
        Some("ci") => head.contains(&format!("Bearer {KEY}")),
        Some("cloud") => head.contains(&format!("Bearer synth-access-{}\r\n", all.logins)),
        _ => signed(head, body),
    };
    if !good {
        return say("401 Unauthorized", json!({}));
    }
    if method == "GET" {
        assert!(path.contains("/builds?key="), "{head}");
        all.looked += 1;
        let known = all.known.iter();
        let known: Vec<_> = known
            .map(|key| json!({ "key": key, "build": { "id": "found" }, "login": KEY }))
            .collect();
        return say("200 OK", json!({ "builds": known }));
    }
    assert!(method == "POST" && path.contains("/builds "), "{head}");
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
        "expired" => {
            all.logins += 1;
            say("401 Unauthorized", json!({}));
        }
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

/// Gives a token for the key, to the client that it belongs to.
fn login(mut stream: TcpStream, head: &str, body: &str, how: &str, token: &str) {
    use data_encoding::BASE64;
    let client = BASE64.encode(format!("sei:{KEY}").as_bytes());
    assert!(head.contains(&format!("Basic {client}")), "{head}");
    let form = format!("grant_type=refresh_token&refresh_token={KEY}&scope=builds%3Awrite");
    assert_eq!(body, form);
    if how == "slow" {
        std::thread::sleep(Duration::from_secs(2));
    }
    let scope = match how {
        "wide" => "builds:write admin",
        _ => "builds:write",
    };
    let lasts = if how == "short" { 30 } else { 3600 };
    let (status, answer) = match how {
        "no" => (
            "400 Bad Request",
            json!({ "error": "invalid_grant", "error_description": KEY }),
        ),
        "moved" => ("302 Found", json!({})),
        _ => (
            "200 OK",
            json!({ "access_token": token, "token_type": "Bearer",
            "expires_in": lasts, "scope": scope, "refresh_token": "another-one" }),
        ),
    };
    let answer = answer.to_string();
    let length = answer.len();
    let to = "location: /ci/elsewhere\r\n";
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\n{to}content-length: {length}\r\n\r\n{answer}"
    );
}

/// Whether AWS would take this request, by its documentation.
fn signed(head: &str, body: &str) -> bool {
    use data_encoding::HEXLOWER;
    use ring::{digest, hmac};
    let mut lines = head.lines();
    let mut first = lines.next().unwrap().split(' ');
    let (method, at) = (first.next().unwrap(), first.next().unwrap());
    let (path, query) = at.split_once('?').unwrap_or((at, ""));
    let header = |name: &str| {
        let mut all = lines.clone().filter_map(|line| line.split_once(": "));
        all.find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
            .unwrap_or_default()
    };
    let said = header("authorization")
        .strip_prefix("AWS4-HMAC-SHA256 ")
        .unwrap_or_default();
    let of = |name: &str| {
        said.split(", ")
            .find_map(|part| part.strip_prefix(name))
            .unwrap_or_default()
    };
    let scope = of("Credential=AKIDEXAMPLE/");
    let names = of("SignedHeaders=");
    for needed in ["host", "x-amz-date"]
        .into_iter()
        .chain((method == "POST").then_some("x-target"))
    {
        assert!(names.split(';').any(|name| name == needed), "{names}");
    }
    let hash = |of: &str| HEXLOWER.encode(digest::digest(&digest::SHA256, of.as_bytes()).as_ref());
    let headers: String = names
        .split(';')
        .map(|name| format!("{name}:{}\n", header(name)))
        .collect();
    let request = format!(
        "{method}\n{path}\n{query}\n{headers}\n{names}\n{}",
        hash(body)
    );
    let text = format!(
        "AWS4-HMAC-SHA256\n{}\n{scope}\n{}",
        header("x-amz-date"),
        hash(&request)
    );
    let sign = |key: &[u8], of: &str| {
        hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), of.as_bytes())
            .as_ref()
            .to_vec()
    };
    let key = scope
        .split('/')
        .fold(format!("AWS4{KEY}").into_bytes(), |key, part| {
            sign(&key, part)
        });
    assert!(
        scope.ends_with("/eu-west-1/codebuild/aws4_request"),
        "{said}"
    );
    of("Signature=") == HEXLOWER.encode(&sign(&key, &text))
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
listen = "127.0.0.1:0"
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
[[credentials]]
name = "cloud"
kind = "service"
url = "http://127.0.0.1:{port}/cloud"
auth = "env://TRACKER_KEY"
app = "env://TRACKER_KEY"
[credentials.oauth]
url = "http://127.0.0.1:{port}/login"
client = "sei"
grant = "refresh_token"
scope = "builds:write"
[[credentials]]
name = "aws"
kind = "service"
url = "http://127.0.0.1:{port}/aws"
auth = "env://TRACKER_KEY"
[credentials.aws]
key = "AKIDEXAMPLE"
region = "eu-west-1"
service = "codebuild"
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

    /// One whose request goes to where this credential is for.
    fn install_for(&self, credential: &str) -> String {
        let made = self.package(credential, "1", None, |_, _| ());
        self.approve(&made)
    }

    /// The file and the digest of a version that is different in this from the first.
    fn package(
        &self,
        credential: &str,
        version: &str,
        key: Option<&str>,
        change: impl FnOnce(&mut Value, &mut String),
    ) -> (String, String) {
        let place = self.author.0.path().join("ci");
        fs::create_dir_all(&place).unwrap();
        let offer = |effect: &str| {
            json!({ "version": 1, "about": "Builds", "effect": effect,
                "input": { "type": "object" }, "output": { "type": "object" } })
        };
        let at = format!("http://127.0.0.1:{}/{credential}/builds", self.service.port);
        let branch = json!({ "type": "object", "additionalProperties": false, "required": ["branch"],
            "properties": { "branch": { "type": "string" } } });
        let mut manifest = json!({ "sei_plugin": "1.0", "id": "example/ci", "version": version,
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
        let mut program = PROGRAM.replace("VERSION", version);
        change(&mut manifest, &mut program);
        fs::write(place.join("run"), program).unwrap();
        fs::set_permissions(place.join("run"), PermissionsExt::from_mode(0o755)).unwrap();
        fs::write(place.join("plugin.json"), manifest.to_string()).unwrap();
        let key = key.map(|key| ["--key", key]);
        let pack = ["plugin", "pack", "ci"];
        let made = [&pack[..], key.as_ref().map_or(&[], |key| &key[..])].concat();
        let made = self.author.sei(&made);
        assert!(made.status.success(), "{}", text(&made.stderr));
        let made = text(&made.stdout);
        let (file, digest) = made.trim().split_once("\ndigest ").unwrap();
        let file = self.author.0.path().join(file);
        (file.to_str().unwrap().to_owned(), digest.to_owned())
    }

    fn install(&self, file: &str, more: &[&str]) -> Output {
        let install = ["plugin", "install", file, "--project", &self.s.project];
        // An agent can do what needs nobody.
        let mut command = self.s.command(&[&install[..], more].concat());
        if more == ["--update"] {
            command.env("CLAUDECODE", "1");
        }
        command.output().unwrap()
    }

    fn approve(&self, (file, _): &(String, String)) -> String {
        let approval = approval(file);
        let approval: Vec<_> = approval.iter().map(String::as_str).collect();
        let done = self.install(file, &approval);
        assert!(done.status.success(), "{}", text(&done.stderr));
        let list = ["plugin", "list", "--project", &self.s.project, "--json"];
        let plugin = self.s.json(&list)["plugins"][0]["id"].take();
        let plugin = plugin.as_str().unwrap().to_owned();
        for capability in ["ci.build", "ci.show"] {
            let bind = ["plugin", "bind", &plugin, capability, "--instead"];
            self.s.done(&bind);
        }
        plugin
    }

    fn allow(&self, plugin: &str, more: &[&str]) -> String {
        self.allow_with(plugin, "ci", more)
    }

    fn allow_with(&self, plugin: &str, credential: &str, more: &[&str]) -> String {
        let allow = [
            "plugin",
            "allow",
            plugin,
            "build",
            "--credential",
            credential,
        ];
        let said = self.s.done(&[&allow[..], more].concat());
        said.split_whitespace().next().unwrap().to_owned()
    }

    /// Have its workflow begin with each push, and return where those are told.
    fn listens(&self, plugin: &str) -> String {
        let add = ["channel", "add", "repo", "--project", &self.s.project];
        self.s.done(&[&add[..], &["--allow", "ann"]].concat());
        let channel = || self.s.json(&["channel", "list", "--json"])["channels"][0].take();
        wait_for("the address", || channel()["address"].is_string());
        let id = channel()["channel_id"].as_str().unwrap().to_owned();
        let on = ["plugin", "on", plugin, "ci.again", "--channel", &id];
        self.s.done(&[&on[..], &["--event", "push"]].concat());
        channel()["address"].as_str().unwrap().to_owned()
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

    /// Whether one of these is anywhere in the folder of the Space.
    fn keeps(&self, texts: &[&str]) -> String {
        let mut look = Command::new("grep");
        look.arg("-rlaF");
        for one in texts {
            look.args(["-e", one]);
        }
        text(&look.arg(self.s.dir.path()).output().unwrap().stdout)
    }

    fn die(&self) {
        self.die_with(&[]);
    }

    fn die_with(&self, set: &[&str]) {
        let home = self.s.dir.path();
        signal(daemon_pid(home), nix::sys::signal::Signal::SIGKILL);
        wait_for("the daemon to go", || daemon_gone(home));
        let mut start = self.s.command(&["daemon", "start"]);
        let out = start.envs(set.iter().map(|name| (name, "1"))).output();
        assert!(out.unwrap().status.success());
    }
}

#[test]
fn a_plugin_has_only_what_the_user_allowed_sent_and_never_sees_with_what() {
    let r = Requested::new();
    let plugin = r.install_for("ci");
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
    assert_eq!(r.keeps(&[KEY]), "");
}

/// The device is known from its connection alone, so only this way shows that it is written down.
#[test]
fn what_a_device_let_a_plugin_send_ends_when_that_device_is_revoked() {
    let r = Requested::new();
    let plugin = r.install_for("ci");
    let home = r.s.dir.path();
    let (phone, id) = remote::paired(home, "phone", &["--allow", "all"]);
    let allow = ["plugin", "allow", &plugin, "build", "--credential", "ci"];
    let (code, _, why) = remote::there(phone.path(), &allow);
    assert_eq!(code, 0, "{why}");
    assert_eq!(r.build("main")["answer"]["output"]["state"], "done");
    r.s.done(&["device", "revoke", &id]);
    let told = r.build("main");
    let why = told["refused"]["why"].as_str().unwrap();
    assert!(why.contains("did not allow"), "{told}");
    assert_eq!(r.service.asked(), 1);
    // What the user allows at the machine does not depend on it.
    r.allow(&plugin, &[]);
    assert_eq!(r.build("main")["answer"]["output"]["state"], "done");
}

#[test]
fn a_request_without_an_answer_is_looked_for_and_never_sent_again() {
    let r = Requested::new();
    let plugin = r.install_for("ci");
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
    let plugin = r.install_for("ci");
    r.allow(&plugin, &[]);
    let address = r.listens(&plugin);
    let event = json!({ "ref": "refs/heads/main", "after": "c1", "before": "c0", "sender": { "login": "ann" },
        "repository": { "full_name": "acme/api" } });
    let flow = || {
        let all = ["plugin", "flows", "--project", &r.s.project, "--json"];
        r.s.json(&all)["flows"][0].take()
    };
    // The daemon dies after the step, before anybody knows how the request ended.
    r.service.next("hang");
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

#[test]
fn a_token_comes_only_from_the_login_service_and_only_as_wide_as_it_was_written_down() {
    let r = Requested::new();
    let plugin = r.install_for("cloud");
    let allowed = r.allow_with(&plugin, "cloud", &[]);
    let login = |how: &'static str| r.service.builds.lock().unwrap().login = how;
    let logins = || r.service.builds.lock().unwrap().logins;
    // The secret of the client is not for anybody else.
    let allow = [
        "plugin",
        "allow",
        &plugin,
        "build",
        "--credential",
        "cloud/app",
    ];
    r.s.refused(&allow);

    for (how, why) in [
        ("no", "400 invalid_grant"),
        ("wide", "more than the scope"),
        ("moved", "elsewhere"),
    ] {
        login(how);
        let told = r.build("a");
        let said = told["refused"]["why"].as_str().unwrap();
        assert!(said.contains(why) && !said.contains(KEY), "{said}");
    }
    // Whatever is taken back while the token is on its way counts.
    login("slow");
    let before = logins();
    let client = r
        .call("ci.build", "a")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_for("the login", || logins() > before);
    r.s.done(&["plugin", "disallow", &allowed]);
    let told = text(&client.wait_with_output().unwrap().stdout);
    assert!(told.contains("nothing allows it any more"), "{told}");
    assert_eq!(r.service.asked(), 0, "nothing went out so far");

    r.allow_with(&plugin, "cloud", &[]);
    let before = logins();
    let state = || r.build("a")["answer"]["output"]["state"].take();
    assert_eq!((state(), state()), (json!("done"), json!("done")));
    assert_eq!(
        logins(),
        before,
        "the same token, for as long as it is good"
    );
    // The service no longer takes it. A new one is for the next request, not for this one again.
    r.service.next("expired");
    assert_eq!((state(), r.service.asked()), (json!("failed"), 3));
    login("short");
    let before = logins();
    assert_eq!((state(), state()), (json!("done"), json!("done")));
    assert_eq!((logins(), r.service.asked()), (before + 2, 5));
    assert_eq!(r.keeps(&[KEY, "synth-access", "another-one"]), "");
}

#[test]
fn a_request_to_aws_is_signed_as_it_leaves_and_the_key_stays_here() {
    let r = Requested::new();
    let plugin = r.install_for("aws");
    r.allow_with(&plugin, "aws", &[]);
    let told = r.build("a b/ü")["answer"]["output"].take();
    assert_eq!(told["state"], "done", "{told}");
    // Looking for one is signed as well.
    r.service.next("lost");
    assert_eq!(r.build("b")["answer"]["output"]["state"], "unknown");
    wait_for("it to be found", || r.sent()[0]["state"] == "sent");
    assert_eq!(r.service.asked(), 2);
    // Nothing else can have anything signed, or gets the key.
    let agents = [
        "project",
        "outbound",
        &r.s.project,
        "--allow",
        "svc:aws:/builds",
    ];
    assert!(r.s.refused(&agents).contains("only signs"));
    let asked = r.service.builds.lock().unwrap().asked.join("\n");
    assert!(!asked.contains(KEY));
    let signature = asked.split("Signature=").nth(1).unwrap();
    assert_eq!(r.keeps(&[KEY, &signature[..64]]), "");
}

#[test]
fn work_that_waits_goes_on_in_another_version_and_what_it_sent_is_not_sent_again() {
    let r = Requested::new();
    assert!(r.author.sei(&["plugin", "key", "mine"]).status.success());
    let pack = |version: &str, reads: u32, dies: bool| {
        r.package("ci", version, Some("mine"), |manifest, program| {
            manifest["workflows"]["ci.again"]["version"] = json!(reads);
            manifest["workflows"]["ci.again"]["once_for"] = json!("after");
            *program = match dies {
                true => "#!/bin/sh\necho out of luck >&2\nexit 3\n".into(),
                false => program.replace("WAITS = False", "WAITS = True"),
            };
        })
    };
    let plugin = r.approve(&pack("1", 1, false));
    r.allow(&plugin, &[]);
    let address = r.listens(&plugin);
    let told = std::cell::Cell::new(0);
    let tell = |kind: &str, mut event: Value| {
        told.set(told.get() + 1);
        event["sender"] = json!({ "login": "ann" });
        event["repository"] = json!({ "full_name": "acme/api" });
        let got = channels::post(
            &address,
            kind,
            &told.get().to_string(),
            &event.to_string(),
            KEY,
        );
        assert_eq!(got, 202);
    };
    let push = |sha: &str| {
        let event = json!({ "ref": "refs/heads/main", "after": sha, "before": "c0" });
        tell("push", event);
    };
    let checked = |sha: &str| {
        let run = json!({ "id": told.get(), "name": "build", "head_sha": sha,
            "check_suite": { "head_branch": "main" } });
        tell(
            "check_run",
            json!({ "action": "completed", "check_run": run }),
        );
    };
    let flows = || {
        let all = ["plugin", "flows", "--project", &r.s.project, "--json"];
        r.s.json(&all)["flows"].as_array().unwrap().clone()
    };
    // The last one first.
    let waits = |nth: usize| {
        let all = flows();
        all.len() > nth && all[nth]["waits_for"]["on"].is_array()
    };
    let update = |of: &(String, String)| {
        let out = r.install(&of.0, &["--update"]);
        match out.status.success() {
            true => Ok(()),
            false => Err(text(&out.stderr)),
        }
    };
    let version = || {
        let list = ["plugin", "list", "--project", &r.s.project, "--json"];
        r.s.json(&list)["plugins"][0]["version"].take()
    };
    push("c1");
    wait_for("it to wait", || waits(0));
    assert_eq!(r.service.asked(), 1);

    let three = pack("3", 1, false);
    assert!(update(&three).unwrap_err().contains("did not say"));
    r.s.done(&["plugin", "trust", &plugin]);
    let said = update(&pack("2", 1, true)).unwrap_err();
    assert!(
        said.contains("the one from before stays") && said.contains("out of luck"),
        "{said}"
    );
    assert_eq!(version(), "1");
    update(&three).unwrap();
    assert_eq!(version(), "3");
    checked("c1");
    wait_for("the first to end", || flows()[0]["phase"] == "done");
    assert_eq!(flows()[0]["note"], "ended by 3");
    assert_eq!((r.service.asked(), flows().len()), (1, 1));

    // The next one cannot read what this one kept.
    push("c2");
    wait_for("it to wait", || waits(0));
    push("c3");
    wait_for("it to wait", || waits(0) && waits(1));
    let four = pack("4", 2, false);
    assert!(
        update(&four)
            .unwrap_err()
            .contains("wants more than before")
    );
    assert_eq!(r.approve(&four), plugin);
    checked("c2");
    wait_for("the second to end", || flows()[1]["phase"] == "done");
    assert_eq!(flows()[1]["note"], "ended by 3");
    r.s.done(&["plugin", "refuse", &three.1, "--project", &r.s.project]);
    checked("c3");
    push("c4");
    assert_eq!(flows()[0]["phase"], "paused");
    assert_eq!(
        (r.service.asked(), flows().len()),
        (3, 3),
        "nothing began anew"
    );
}

#[test]
fn work_paused_for_one_reason_is_one_card_and_a_bot_tries_it_again_once() {
    let r = Requested::new();
    assert!(r.author.sei(&["plugin", "key", "mine"]).status.success());
    let pack = |version: &str, output: &str| {
        r.package("ci", version, Some("mine"), |manifest, program| {
            manifest["workflows"]["ci.again"]["once_for"] = json!("after");
            *program =
                format!("#!/bin/sh\nread -r call\necho '{{\"done\":{{\"output\":{output}}}}}'\n");
        })
    };
    // It wants a Task to go on that there is not, so each step is refused.
    let plugin = r.approve(&pack("1", r#"{"again":{"say":"Go on"},"state":1}"#));
    let address = r.listens(&plugin);
    for sha in ["c1", "c2", "c3"] {
        let event = json!({ "ref": "refs/heads/main", "after": sha, "before": "c0",
            "sender": { "login": "ann" }, "repository": { "full_name": "acme/api" } });
        assert_eq!(
            channels::post(&address, "push", sha, &event.to_string(), KEY),
            202
        );
    }
    let flows = || {
        let all = ["plugin", "flows", "--project", &r.s.project, "--json"];
        r.s.json(&all)["flows"].as_array().unwrap().clone()
    };
    let all_are = |phase: &str| flows().len() == 3 && flows().iter().all(|f| f["phase"] == phase);
    wait_for("them to pause", || all_are("paused"));
    let paused = || {
        let all = r.s.json(&["feed", "list", "--json"])["cards"].take();
        let mut all = all.as_array().unwrap().clone();
        all.retain(|card| card["kind"] == "workflow");
        all
    };
    let cards = paused();
    assert!(cards.len() == 3 && cards.iter().all(|card| card["same_cause"] == 3));
    let shown = r.s.done(&["feed", "list"]);
    assert_eq!(shown.matches("no Task yet").count(), 1, "{shown}");
    assert!(shown.contains("3 pieces of work were paused"), "{shown}");

    // To start Tasks is another permission. Each is shown, and taken back by its ID.
    let bot = [
        "bot",
        "create",
        "@keeper",
        "--specialty",
        "CI",
        "--harness",
        "codex",
    ];
    r.s.done(&[&bot[..], &["--projects", &r.s.project]].concat());
    let policy = |more: &[&str]| {
        let set = ["bot", "policy", "set", "keeper", "--project", &r.s.project];
        r.s.done(&[&set[..], more].concat())
    };
    let view = || r.s.json(&["bot", "status", "keeper", "--json"]);
    let id = view()["id"].as_str().unwrap().to_owned();
    let log =
        r.s.dir
            .path()
            .join("space/bots")
            .join(&id)
            .join("turns.log.diary");
    let ask = |tool: &str, given: &Value| -> Value {
        let say = format!("fake:diary {tool} {given}");
        r.s.done(&["bot", "send", "keeper", &say]);
        let got: Value = serde_json::from_slice(&fs::read(&log).unwrap()).unwrap();
        serde_json::from_str(got["contentItems"][0]["text"].as_str().unwrap()).unwrap()
    };
    // It says something once, or nobody knows where that goes.
    r.s.done(&["bot", "send", "keeper", "hello fake:edit"]);
    policy(&["--allow-dispatch"]);
    let one = json!({ "flow": cards[0]["card_id"] });
    let said = ask("sei_retry_workflow", &one);
    assert_eq!(
        (&said["state"], &said["grant_id"]),
        (&json!("refused"), &Value::Null)
    );
    assert_eq!(ask("sei_board", &json!({}))["paused_workflows"], json!([]));
    let said = policy(&["--allow-plugin-retry"]);
    let grant = view()["plugin_retry"][0]["id"].as_str().unwrap().to_owned();
    assert!(
        said.contains("starts Tasks by itself") && said.contains(&grant),
        "{said}"
    );

    // Why it paused may repeat what somebody wrote outside, so a Bot is not told.
    let board = ask("sei_board", &json!({}))["paused_workflows"].take();
    assert_eq!(board.as_array().unwrap().len(), 3);
    assert!(!board.to_string().contains("no Task yet"), "{board}");
    assert_eq!(
        (&board[0]["plugin"], &board[0]["workflow"]),
        (&json!(plugin), &json!("ci.again"))
    );
    let tries = || {
        let calls = ["plugin", "calls", "--project", &r.s.project, "--json"];
        r.s.done(&calls).matches("ci.again").count()
    };
    let before = tries();
    let said = ask("sei_retry_workflow", &one);
    assert_eq!(
        (&said["state"], &said["grant_id"]),
        (&json!("accepted"), &json!(grant))
    );
    wait_for("the one try", || tries() > before);
    wait_for("it to pause again", || all_are("paused"));
    assert_eq!(tries(), before + 1);
    assert_eq!(ask("sei_retry_workflow", &one)["state"], "refused");
    // Which Bot, by which permission, for what and with what answer: all in its history.
    let kept: Vec<String> = facts(r.s.dir.path(), &id)
        .into_iter()
        .filter(|(kind, _)| kind == "tool.result")
        .map(|(_, fact)| fact["content_blocks"][0]["text"].to_string())
        .filter(|said| said.contains(one["flow"].as_str().unwrap()) && said.contains("state"))
        .collect();
    let with = |of: &str| kept.iter().filter(|said| said.contains(of)).count();
    assert_eq!(
        (with("accepted"), with("refused"), with(&grant)),
        (1, 2, 2),
        "{kept:?}"
    );
    let said = policy(&["--propose-first"]);
    assert_eq!(said.matches("withdrawn: ").count(), 2, "{said}");
    assert!(
        said.contains(&grant) && said.contains("asks first"),
        "{said}"
    );

    // The command that the list prints is the one answer to all of them.
    assert_eq!(
        r.approve(&pack("2", r#"{"done":"All good","state":null}"#)),
        plugin
    );
    let shown = r.s.done(&["feed", "list"]);
    let (_, all) = shown.split_once("try 3 again: sei ").expect(&shown);
    let all: Vec<_> = all.lines().next().unwrap().split(' ').collect();
    assert_eq!(r.s.done(&all).matches("done: retry").count(), 3);
    wait_for("them to end", || all_are("done"));
    assert!(paused().is_empty());
    r.s.refused(&all);
}

/// Counts how often it was called.
const COUNTS: &str = r#"#!/usr/bin/env python3
import json, sys
call = json.loads(sys.stdin.readline())["call"]
def say(what):
    print(json.dumps(what), flush=True)
    return json.loads(sys.stdin.readline())
def keep(revision, value):
    return say({"keep": {"id": 2, "key": "count", "revision": revision, "value": value}})
if call["capability"] in ("ci.build", "ci.show"):
    was = say({"keep": {"id": 1, "key": "count"}})["answer"]["output"]
    told = keep(was["revision"], (was["value"] or 0) + 1)
    late = keep(was["revision"], "late")
    print(json.dumps({"done": {"output": {"was": was["value"], "told": [told, late]}}}))
else:
    print(json.dumps({"done": {"output": {}}}))
"#;

#[test]
fn a_plugin_goes_on_with_what_it_kept_and_after_a_removal_only_if_the_user_wants_that() {
    let r = Requested::new();
    assert!(r.author.sei(&["plugin", "key", "mine"]).status.success());
    let pack = |version: &str| {
        r.package("ci", version, Some("mine"), |manifest, program| {
            manifest["keeps"] = json!({ "version": 1, "about": "How often it was called" });
            *program = COUNTS.into();
        })
    };
    let count = |capability: &str| {
        let out = r.call(capability, "main").output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let one = r.approve(&pack("1"));
    let first = count("ci.build");
    assert_eq!(first["was"], Value::Null);
    assert_eq!(
        first["told"][0]["answer"]["output"],
        json!({ "revision": 1 })
    );
    let late = first["told"][1]["refused"]["why"].as_str().unwrap();
    assert!(late.contains("read it again"), "{late}");
    r.die();
    assert_eq!(count("ci.build")["was"], 1);
    let looks = count("ci.show");
    assert_eq!(looks["was"], 2);
    let why = looks["told"][0]["refused"]["why"].as_str().unwrap();
    assert!(why.contains("only asked to read"), "{why}");

    assert_eq!(r.approve(&pack("2")), one);
    assert_eq!(count("ci.build")["was"], 2);
    r.s.done(&["plugin", "remove", &one]);
    let three = pack("3");
    let approval = approval(&three.0);
    let approval: Vec<_> = approval.iter().map(String::as_str).collect();
    let done = r.install(&three.0, &approval);
    let hint = format!("--from {one}");
    assert!(text(&done.stdout).contains(&hint), "{}", text(&done.stdout));
    let two = r.approve(&three);
    assert_ne!(two, one);
    assert_eq!(count("ci.show")["was"], Value::Null);
    let restore = ["plugin", "restore", &two, "--from", &one];
    let agent = r.s.command(&restore).env("CLAUDECODE", "1").output();
    assert!(!agent.unwrap().status.success(), "only the user decides");
    r.s.done(&restore);
    assert_eq!(count("ci.build")["was"], 3);
    r.s.done(&["plugin", "clear", &two]);
    assert_eq!(count("ci.build")["was"], Value::Null);
    let kept = ["plugin", "kept", "--project", &r.s.project, "--json"];
    let kept = r.s.json(&kept)["kept"].take();
    assert_eq!(
        (kept[0]["plugin"].as_str(), &kept[1]),
        (Some(&*two), &Value::Null)
    );
}

/// Shows how many builds there were, and has buttons for one more and for a look.
const BOARD: &str = r#"#!/usr/bin/env python3
import json, sys
call = json.loads(sys.stdin.readline())["call"]
def say(what):
    print(json.dumps(what), flush=True)
    return json.loads(sys.stdin.readline())
was = say({"keep": {"id": 1, "key": "count"}})["answer"]["output"]
count, output = was["value"] or 0, {}
if call["capability"] == "ci.board":
    button = {"kind": "button", "label": "Build", "does": "ci.build", "input": {"size": "l"}, "with": ["branch"]}
    look = {"kind": "button", "label": "Look", "does": "ci.show"}
    field = {"kind": "field", "name": "branch", "label": "Branch", "takes": "text", "value": "main"}
    body = [{"kind": "facts", "facts": [["Builds", str(count)]]},
            {"kind": "group", "title": "Again", "body": [field, button, look]}]
    if count == 3:
        body.append({"kind": "chart", "button_id": "mine"})
    output = {"summary": f"{count} builds", "body": body}
elif call["capability"] == "ci.build":
    say({"keep": {"id": 2, "key": "count", "revision": was["revision"], "value": count + 1}})
    output = {"built": call["input"]}
elif call["capability"] == "ci.plain":
    output = {"summary": "plain", "body": [{"kind": "text", "text": "Nothing to fill in"},
        {"kind": "button", "label": "Look", "does": "ci.show"}]}
print(json.dumps({"done": {"output": output}}))
"#;

#[test]
fn a_button_does_once_what_was_seen_and_only_where_it_was_seen() {
    let r = Requested::new();
    let plugin = r.approve(&r.package("ci", "1", None, |manifest, program| {
        manifest["keeps"] = json!({ "version": 1, "about": "How many builds there were" });
        manifest["panels"] = json!({ "ci.board": { "version": 1, "about": "The builds" } });
        *program = BOARD.into();
    }));
    let home = r.s.dir.path();
    let (phone, _) = remote::paired(home, "phone", &[]);
    let (part, _) = remote::paired(home, "part", &["--scope", &r.s.project]);
    let panels = r.s.json(&["plugin", "panel", "--json"])["panels"].take();
    assert_eq!(
        (&panels[0]["panel"], &panels[0]["about"], &panels[1]),
        (&json!("ci.board"), &json!("The builds"), &Value::Null)
    );
    let open = ["plugin", "panel", &plugin, "ci.board", "--json"];
    let buttons = |panel: Value| {
        let of = &panel["body"][1]["body"];
        assert_eq!(
            (&of[1]["changes"], &of[2]["changes"]),
            (&json!(true), &json!(false))
        );
        [1, 2].map(|n| of[n]["button_id"].as_str().unwrap().to_owned())
    };
    let at_phone = |args: &[&str]| remote::there(phone.path(), args);
    let opened_there = || buttons(serde_json::from_str(&at_phone(&open).1).unwrap());
    let press = |button: &str| r.s.refused(&["plugin", "press", button]);

    let [build, look] = buttons(r.s.json(&open));
    let [strange, _] = opened_there();
    assert!(press(&strange).contains("not yours"));
    let (code, _, said) = at_phone(&["plugin", "press", &build]);
    assert!(code != 0 && said.contains("not yours"), "{said}");
    let (code, _, said) = remote::there(part.path(), &open);
    assert!(code != 0, "{said}");
    let mut agent = r.s.command(&["plugin", "press", &build]);
    let agent = agent.env("CLAUDECODE", "1").output().unwrap();
    assert!(!agent.status.success(), "only a person presses a button");

    r.s.done(&["plugin", "press", &look]);
    assert!(
        press(&look).contains("already"),
        "nothing changed, but it is used up"
    );
    // Whatever is pressed uses up all that was shown before it, wherever that was.
    assert!(press(&build).contains("since"));
    let [there, _] = opened_there();
    let [build, _] = buttons(r.s.json(&open));
    let press_with = |fields: &'static str| ["plugin", "press", &build, "--fields", fields];
    let refused = r.s.refused(&press_with(r#"{"size": "xl"}"#));
    assert!(refused.contains("takes no"), "{refused}");
    let done = r.s.json(&press_with(r#"{"branch": "dev"}"#));
    assert_eq!(done["built"], json!({ "size": "l", "branch": "dev" }));
    // A press asks once more how it is, also when nobody opened the panel since.
    let [old, _] = buttons(r.s.json(&open));
    let call = ["plugin", "call", "ci.build", "--project", &r.s.project];
    r.s.done(&[&call[..], &["--input", r#"{"size": "s"}"#]].concat());
    assert!(press(&old).contains("has changed"));
    // The phone still shows the panel from before that build.
    let (code, _, said) = at_phone(&["plugin", "press", &there]);
    assert!(code != 0 && said.contains("since"), "{said}");
    let [there, _] = opened_there();
    let (code, done, said) = at_phone(&["plugin", "press", &there]);
    assert!(code == 0 && done.contains("main"), "{said}");

    let shown = r.s.done(&open[..4]);
    assert!(
        shown.contains("3 builds") && shown.contains("upgrade") && !shown.contains("btn_"),
        "{shown}"
    );
    let shown = r.s.json(&open);
    assert_eq!(
        shown["body"][2]["button_id"], "mine",
        "it is no number of Sei"
    );
    assert!(
        !r.s.command(&["plugin", "press", "mine"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn any_client_draws_a_panel_and_another_way_to_describe_it_changes_nothing_else() {
    let r = Requested::new();
    let plugin = r.approve(&r.package("ci", "1", None, |manifest, program| {
        manifest["keeps"] = json!({ "version": 1, "about": "How many builds there were" });
        manifest["panels"] = json!({ "ci.board": { "version": 1, "about": "The builds" },
            "ci.plain": { "version": 1, "about": "Nothing much" } });
        *program = BOARD.into();
    }));
    let home = r.s.dir.path();
    r.die_with(&["SEI_TEST_PROTOCOLS"]);
    let basic = "https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json";
    let draws = json!({ "1.0": { "supportedCatalogIds": [basic] } });
    let lines = json!({ "2.0": true });
    let ask = |version: &str, sei: Value| {
        let input = json!({ "threadId": "system:panels", "runId": "r", "protocolVersion": version,
            "messages": [], "forwardedProps": { "sei": sei } });
        agui::run(home, &input)
    };
    let panel = json!({ "plugin_id": plugin, "panel": "ci.board" });
    let open = |version: &str, can: &Value, what: &Value| {
        let mut sei = json!({ "version": "1.0", "kind": "query", "operation": "panel.open",
            "arguments": what });
        if !can.is_null() {
            sei["a2ui"] = json!({ "a2uiRendererCapabilities": can });
        }
        let events = ask(version, sei).events();
        assert_eq!(events[2]["type"], "RUN_FINISHED", "{events:?}");
        assert_eq!(events[1]["type"], "ACTIVITY_SNAPSHOT");
        events[1].clone()
    };
    let act = |version: &str, shown: &Value, message: Value| {
        let of = &shown["content"]["sei"];
        let sei = json!({ "version": "1.0", "a2ui": { "instanceId": of["instanceId"],
            "revision": of["revision"], "message": message } });
        ask(version, sei)
    };
    let refused = |reply: agui::Reply, why: &str| {
        let said = text(&reply.body);
        assert!(reply.status == 409 && said.contains(why), "{said}");
    };
    // The button that says this, as a client reports that it was pressed.
    let pressed = |shown: &Value, with: Value| {
        let parts = &shown["content"]["a2ui_operations"][0]["createSurface"];
        let mut parts_of = parts["components"].as_array().unwrap().iter();
        let button = parts_of.find(|part| part["component"] == "Button").unwrap();
        let mut context = button["action"]["event"]["context"].clone();
        for (key, value) in with.as_object().unwrap() {
            context[key] = value.clone();
        }
        json!({ "version": "1.0", "action": { "name": button["action"]["event"]["name"],
            "surfaceId": parts["surfaceId"], "sourceComponentId": button["id"],
            "timestamp": "2026-12-23T12:00:00Z", "context": context } })
    };

    let first = open("1.0", &draws, &panel);
    let of = first["content"]["sei"].clone();
    assert_eq!(
        (&of["interface"], &of["source"]["package"], &of["summary"]),
        (&json!("a2ui@1.0"), &json!("example/ci"), &json!("0 builds"))
    );
    assert_eq!(first["activityType"], "a2ui-surface");
    let model = &first["content"]["a2ui_operations"][0]["createSurface"];
    assert_eq!(model["dataModel"]["fields"]["branch"], "main");
    assert_eq!(model["sendDataModel"], false);
    // Whoever cannot draw it gets what can be said of it.
    let told = open("1.0", &Value::Null, &panel);
    assert_eq!(told["activityType"], "sei-summary");
    assert_eq!(told["content"]["sei"]["summary"], "0 builds");
    assert_eq!(told["content"]["a2ui_operations"], Value::Null);

    // The same version is chosen by its number while another one is the usual one.
    let done = |args: &[&str]| r.s.done(&[&["daemon", "protocols"], args].concat());
    done(&["use", "a2ui@2.0"]);
    let press = pressed(&first, json!({ "field.branch": "dev" }));
    let answer = act("1.0", &first, press.clone()).events();
    assert_eq!(
        answer[1]["result"]["output"]["built"],
        json!({ "size": "l", "branch": "dev" })
    );
    refused(act("1.0", &first, press), "has changed");
    let second = open("1.1", &lines, &panel);
    assert_eq!(
        second["activityType"], "sei-summary",
        "it stays what it began as"
    );
    let both = json!({ "1.0": draws["1.0"], "2.0": true });
    let same = open("1.1", &both, &panel);
    assert_eq!(same["content"]["sei"]["interface"], "a2ui@1.0");
    let second = open("1.0", &draws, &panel);
    assert_eq!(second["content"]["sei"]["interface"], "a2ui@1.0");
    assert_eq!(second["content"]["sei"]["instanceId"], of["instanceId"]);
    assert_eq!(second["content"]["sei"]["summary"], "1 builds");

    // It is described in another way only if nothing of it is lost, and is another one then.
    let change = |shown: &Value| {
        let of = &shown["content"]["sei"];
        let with =
            json!({ "panel_id": of["instanceId"], "revision": of["revision"], "to": "a2ui@2.0" });
        let key = of["instanceId"].as_str().unwrap();
        agui::operate(home, "command", "panel.move", key, with)
    };
    refused(change(&second), "not all that is in this panel");
    let plain = json!({ "plugin_id": plugin, "panel": "ci.plain" });
    done(&["use", "a2ui@1.0"]);
    let before = open("1.0", &draws, &plain);
    assert_eq!(before["content"]["sei"]["interface"], "a2ui@1.0");
    // A button does it only from the panel that it is in.
    let foreign = pressed(&before, json!({}))["action"]["context"]["button"].clone();
    let foreign = pressed(&second, json!({ "button": foreign }));
    refused(act("1.0", &second, foreign), "too old");
    let moved = change(&before).events();
    assert_eq!(moved[1]["type"], "RUN_FINISHED", "{moved:?}");
    done(&["use", "a2ui@2.0"]);
    let after = open("1.1", &lines, &plain);
    assert_eq!(after["content"]["sei"]["interface"], "a2ui@2.0");
    assert_eq!(
        after["content"]["sei"]["instanceId"],
        before["content"]["sei"]["instanceId"]
    );
    assert_ne!(
        after["content"]["sei"]["revision"],
        before["content"]["sei"]["revision"]
    );

    // A function that nobody has is answered in the panel, and nothing is carried out.
    let call = json!({ "version": "1.0", "callAgentFunction": { "surfaceId": of["instanceId"],
        "functionCallId": "f1", "callFunction": { "@call": "sum", "args": {} } } });
    let answer = act("1.0", &second, call).events();
    assert_eq!(answer[1]["type"], "ACTIVITY_DELTA", "{answer:?}");
    let answer = answer[1].to_string();
    assert!(answer.contains("UNKNOWN_FUNCTION"), "{answer}");
    let mut other = pressed(&second, json!({}));
    other["action"]["name"] = json!("sei.approve");
    let reply = act("1.0", &second, other);
    assert_eq!(reply.status, 400, "{}", text(&reply.body));

    // Of another version of the plugin it is another panel, which begins with the usual way.
    let again = r.package("ci", "2", None, |manifest, program| {
        manifest["keeps"] = json!({ "version": 1, "about": "How many builds there were" });
        manifest["panels"] = json!({ "ci.board": { "version": 1, "about": "The builds" } });
        *program = BOARD.into();
    });
    let panel = json!({ "plugin_id": r.approve(&again), "panel": "ci.board" });
    let none = open("1.0", &lines, &panel);
    assert_eq!(
        none["activityType"], "sei-summary",
        "this protocol has no place for it"
    );
    let third = open("1.1", &lines, &panel);
    assert_eq!(third["content"]["sei"]["interface"], "a2ui@2.0");
    let old = json!({ "panel_id": of["instanceId"] });
    let old = open("1.0", &draws, &old);
    assert_eq!(old["activityType"], "sei-summary");
    assert_eq!(old["content"]["sei"]["summary"], "1 builds");
    refused(act("1.0", &second, pressed(&second, json!({}))), "is over");
    let button = &third["content"]["a2ui_operations"][0]["press"][0];
    let press = json!({ "pressed": button });
    refused(act("1.0", &third, press.clone()), "cannot carry");
    let answer = act("1.1", &third, press.clone()).events();
    assert_eq!(answer[1]["type"], "RUN_FINISHED", "{answer:?}");
    refused(act("1.1", &third, press), "changed");

    // What nothing can carry is not taken, and without any way there is still what can be said.
    let said = r.s.refused(&["daemon", "protocols", "use", "a2ui@3.0"]);
    assert!(said.contains("can carry it"), "{said}");
    done(&["withdraw", "a2ui@2.0"]);
    let third = open("1.1", &lines, &panel);
    assert_eq!(third["activityType"], "sei-summary");
    // What the version before had noted is not its own unless the user hands it over.
    assert_eq!(third["content"]["sei"]["summary"], "1 builds");
    done(&["withdraw", "a2ui@1.0"]);
    let (phone, _) = remote::paired(home, "phone", &[]);
    let (code, bots, said) = remote::there(phone.path(), &["bot", "list", "--json"]);
    assert!(code == 0 && !bots.is_empty(), "{said}");
}
