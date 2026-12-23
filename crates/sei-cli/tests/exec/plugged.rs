//! Plugins at work, each alone in a room of its own.
use super::super::{plugins::Author, tools::Space, *};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;

/// Tries whatever its input says, and tells what came of each.
const PROGRAM: &str = r#"#!/usr/bin/env python3
import json, os, sys, threading, time
def say(what):
    print(json.dumps(what), flush=True)
def ask(capability, given={}, version=1):
    say({"ask": {"id": 1, "capability": capability, "version": version, "input": given}})
    return json.loads(sys.stdin.readline())
def thread():
    done = []
    one = threading.Thread(target=lambda: done.append("ran"))
    one.start(); one.join()
    return done[0]
call = json.loads(sys.stdin.readline())["call"]
plugin, project = call["plugin"], call.get("project")
tmp = os.environ["TMPDIR"]
said = {"by": "NAME"}
for name, what in call["input"].items():
    try:
        said[name] = eval(what)
        json.dumps(said[name])
    except (OSError, MemoryError) as e:
        said[name] = "no: " + type(e).__name__
    except TypeError:
        said[name] = "got " + str(said[name])
say({"done": {"output": said.get("instead", said)}})
"#;

/// The daemon ends before its folder goes.
struct Plugged {
    _up: Resident,
    s: Space,
    author: Author,
}

impl Plugged {
    fn new() -> Self {
        let (s, _up) = Space::new("");
        fs::write(s.dir.path().join("demo/a.txt"), "of the project").unwrap();
        let author = Author::new();
        Self { _up, s, author }
    }

    /// Install one that offers and needs this, and return its ID.
    fn install(&self, name: &str, offers: &[(&str, &str)], needs: &[&str], files: bool) -> String {
        let place = self.author.0.path().join(name);
        fs::create_dir_all(&place).unwrap();
        // What it is called shows which programs are there.
        let program = self.program(name);
        fs::write(place.join(&program), PROGRAM.replace("NAME", name)).unwrap();
        fs::set_permissions(place.join(&program), PermissionsExt::from_mode(0o755)).unwrap();
        fs::write(place.join("data"), "of the plugin").unwrap();
        let offers: serde_json::Map<_, _> = (offers.iter())
            .map(|(capability, effect)| {
                let offer = json!({ "version": 1, "about": format!("Does {capability}"),
                    "effect": effect,
                    "input": { "type": "object", "properties": { "exactly": { "const": "1" } } },
                    "output": { "type": "object" } });
                (capability.to_string(), offer)
            })
            .collect();
        let needs: serde_json::Map<_, _> =
            needs.iter().map(|n| (n.to_string(), json!(1))).collect();
        let access = if files {
            json!(["project.files"])
        } else {
            json!([])
        };
        let manifest = json!({ "sei_plugin": "1.0", "id": format!("example/{name}"),
            "version": "1", "source": "https://example.com/p", "about": "Tries things",
            "run": { "any": program }, "files": [program, "data"], "access": access,
            "provides": offers, "needs": needs });
        fs::write(place.join("plugin.json"), manifest.to_string()).unwrap();
        let made = self.author.sei(&["plugin", "pack", name]);
        assert!(made.status.success(), "{}", text(&made.stderr));
        let made = text(&made.stdout);
        let (file, digest) = made.trim().split_once("\ndigest ").unwrap();
        let file = self.author.0.path().join(file);
        let install = ["plugin", "install", file.to_str().unwrap(), "--project"];
        let more = [&self.s.project, "--approve", digest];
        self.s.done(&[&install[..], &more].concat());
        let all = self.list()["plugins"].take();
        let mut all = all.as_array().unwrap().iter();
        let one = all.find(|one| one["package"] == format!("example/{name}"));
        one.unwrap()["id"].as_str().unwrap().to_owned()
    }

    fn program(&self, name: &str) -> String {
        let own = self.author.0.path().file_name().unwrap().to_str().unwrap();
        format!("{name}-{}", own.trim_start_matches('.'))
    }

    fn list(&self) -> Value {
        self.s
            .json(&["plugin", "list", "--project", &self.s.project, "--json"])
    }

    fn calls(&self) -> Vec<Value> {
        let all = self
            .s
            .json(&["plugin", "calls", "--project", &self.s.project, "--json"]);
        all["calls"].as_array().unwrap().clone()
    }

    fn calling<'a>(&'a self, capability: &'a str, input: &'a str) -> Vec<&'a str> {
        let call = ["plugin", "call", capability, "--project", &self.s.project];
        [&call[..], &["--input", input]].concat()
    }

    fn call(&self, capability: &str, input: Value) -> Value {
        self.s.json(&self.calling(capability, &input.to_string()))
    }

    fn refused(&self, capability: &str, input: Value) -> String {
        self.s
            .refused(&self.calling(capability, &input.to_string()))
    }

    /// Whether its program is there, in the eyes of this machine.
    fn runs(&self, name: &str) -> bool {
        let program = format!("/plugin/{}", self.program(name));
        let all = fs::read_dir("/proc").unwrap().flatten();
        let mut said = all.filter_map(|one| fs::read(one.path().join("cmdline")).ok());
        said.any(|line| text(&line).contains(&program))
    }
}

/// Where a process sees the files that it has open.
const FILES: &str = match cfg!(target_os = "macos") {
    true => "/dev/fd",
    false => "/proc/self/fd",
};

#[test]
fn a_plugin_reaches_its_own_files_and_those_it_was_given_and_nothing_else() {
    let p = Plugged::new();
    let one = p.install("ci", &[("ci.check", "read")], &[], true);
    p.s.done(&["plugin", "bind", &one, "ci.check"]);
    let home = p.s.dir.path().display();
    // There is somebody to reach, on the network of this machine and beside the project.
    let open = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = open.local_addr().unwrap().port();
    let near = std::os::unix::net::UnixListener::bind(p.s.dir.path().join("near")).unwrap();
    let said = p.call(
        "ci.check",
        json!({
            "own": "open(plugin + '/data').read()",
            "project": "open(project + '/a.txt').read()",
            "thread": "thread()",
            "scratch": "(os.path.exists(tmp + '/left'), open(tmp + '/left', 'w').write('x'))",
            "env": "sorted(set(os.environ) - {'PWD', 'LC_CTYPE', 'SHLVL', '_', 'OLDPWD'})",
            "files": format!("sorted(os.listdir('{FILES}'))"),
            "others": "len([n for n in os.listdir('/proc') if n.isdigit()])",
            "to project": "open(project + '/a.txt', 'w')",
            "new in project": "open(project + '/b.txt', 'w')",
            "to itself": "open(plugin + '/data', 'w')",
            "to system": "open('/etc/x', 'w')",
            "space": format!("open('{home}/space/sei.db')"),
            "home": format!("os.listdir('{home}')"),
            "etc": "open('/etc/passwd')",
            "bus": "os.listdir('/run')",
            "network": format!("__import__('socket').create_connection(('127.0.0.1', {port}), 2)"),
            "local": format!("(lambda s: s.socket(s.AF_UNIX).connect('{home}/near'))(__import__('socket'))"),
            "fork": "os.fork()",
            "spawn": "__import__('subprocess').run(['/bin/true'])",
            "posix": "os.posix_spawn('/bin/true', ['true'], {})",
        }),
    );
    drop((open, near));
    assert_eq!(said["own"], "of the plugin");
    assert_eq!(said["project"], "of the project");
    assert_eq!(said["thread"], "ran");
    assert_eq!(said["scratch"], json!([false, 1]));
    // On macOS the `python3` of Apple adds these by itself.
    let apple = [
        "CPATH",
        "LIBRARY_PATH",
        "MANPATH",
        "SDKROOT",
        "__CF_USER_TEXT_ENCODING",
    ];
    let mut env: Vec<String> = serde_json::from_value(said["env"].clone()).unwrap();
    env.retain(|name| cfg!(target_os = "linux") || !apple.contains(&name.as_str()));
    assert_eq!(env, ["HOME", "LANG", "PATH", "TMPDIR"]);
    // The last one is what lists them.
    assert_eq!(said["files"], json!(["0", "1", "2", "3"]));
    match cfg!(target_os = "macos") {
        true => assert_eq!(said["others"], "no: FileNotFoundError"),
        false => assert!(said["others"].as_u64().unwrap() <= 3, "{said}"),
    }
    // Linux refuses it more than it may have. On macOS it is ended for that.
    for (more, why) in [
        ("len(b'x' * (3 << 30))", "more than 1 GB of memory"),
        (
            "[open(f'{tmp}/{n}', 'wb').write(b'x' * (100 << 20)) for n in range(3)]",
            "more than 256 MB",
        ),
    ] {
        let more = json!({ "more": format!("({more}, __import__('time').sleep(3))") });
        match cfg!(target_os = "macos") {
            true => {
                let said = p.refused("ci.check", more);
                assert!(said.contains(why), "{said}");
            }
            false => {
                let said = p.call("ci.check", more);
                assert!(said["more"].as_str().unwrap().starts_with("no: "), "{said}");
            }
        }
    }
    let said = said.as_object().unwrap();
    for (what, came) in said.iter().filter(|(what, _)| {
        ![
            "by", "own", "project", "thread", "scratch", "env", "files", "others",
        ]
        .contains(&what.as_str())
    }) {
        assert!(
            came.as_str().is_some_and(|said| said.starts_with("no: ")),
            "{what}: {came}"
        );
    }
    let next = p.call(
        "ci.check",
        json!({ "left": "os.path.exists(tmp + '/left')" }),
    );
    assert_eq!(next["left"], false, "nothing is left for the next one");
    let shown = fs::read_to_string(p.s.dir.path().join("demo/a.txt")).unwrap();
    assert_eq!(shown, "of the project");

    // Another one was not given the project.
    let bare = p.install("bare", &[("ci.other", "read")], &[], false);
    let input = json!({ "given": "project", "there": format!("os.listdir('{home}/demo')"),
        "place": "os.listdir('/project')" });
    let out = p.s.json(&[
        "plugin",
        "call",
        "ci.other",
        "--plugin",
        &bare,
        "--input",
        &input.to_string(),
    ]);
    let there = match cfg!(target_os = "macos") {
        true => "no: PermissionError",
        false => "no: FileNotFoundError",
    };
    assert_eq!(
        out,
        json!({ "by": "bare", "given": null, "there": there,
            "place": "no: FileNotFoundError" })
    );
}

#[test]
fn a_project_gets_a_capability_from_the_plugin_you_chose_and_from_no_other() {
    let p = Plugged::new();
    let first = p.install("first", &[("ci.check", "read")], &[], false);
    let second = p.install("second", &[("ci.check", "read")], &["ci.report"], false);
    let none = p.refused("ci.check", json!({}));
    assert!(none.contains("from no plugin"), "{none}");
    p.s.done(&["plugin", "bind", &first, "ci.check"]);
    assert_eq!(p.call("ci.check", json!({}))["by"], "first");
    let taken = p.s.refused(&["plugin", "bind", &second, "ci.check"]);
    assert!(taken.contains("from another plugin"), "{taken}");
    assert_eq!(p.call("ci.check", json!({}))["by"], "first");
    p.s.refused(&["plugin", "bind", &first, "ci.check", "--version", "2"]);

    // One plugin gets what it needs through Sei, from the one that you chose.
    let needs = ["ci.check", "issue.write"];
    let report = p.install("report", &[("ci.report", "read")], &needs, false);
    let writer = p.install("writer", &[("issue.write", "write")], &[], false);
    p.s.done(&["plugin", "bind", &report, "ci.report"]);
    p.s.done(&["plugin", "bind", &writer, "issue.write"]);
    let before = p.calls().len();
    let said = p.call(
        "ci.report",
        json!({ "check": "ask('ci.check')", "write": "ask('issue.write')",
            "else": "ask('ci.other')", "wrong": "ask('ci.check', {'exactly': '2'})" }),
    );
    assert_eq!(said["check"]["answer"]["output"], json!({ "by": "first" }));
    for (what, why) in [
        ("write", "may only read"),
        ("else", "does not say that it needs"),
        ("wrong", "does not take this"),
    ] {
        let refused = said[what]["refused"]["why"].as_str().unwrap();
        assert!(refused.contains(why), "{what}: {refused}");
    }
    let calls = p.calls();
    let mut new = calls[..calls.len() - before].iter().rev();
    let top = new.next().unwrap();
    let outcomes: Vec<_> = new
        .map(|one| {
            assert_eq!(one["parent"], top["id"]);
            (one["capability"].clone(), one["outcome"].clone())
        })
        .collect();
    let expected = [
        ("ci.check", "done"),
        ("issue.write", "refused"),
        ("ci.other", "refused"),
        ("ci.check", "refused"),
    ];
    assert_eq!(outcomes, expected.map(|(a, b)| (json!(a), json!(b))));
    // The user may, and an answer that is none counts as a failure.
    assert_eq!(p.call("issue.write", json!({}))["by"], "writer");
    let wrong = p.refused("ci.check", json!({ "instead": "[1]" }));
    assert!(wrong.contains("not what it promises"), "{wrong}");

    // The second one would wait for the report, which waits for the check.
    let circle =
        p.s.refused(&["plugin", "bind", &second, "ci.check", "--instead"]);
    assert!(circle.contains("need itself"), "{circle}");

    // What was chosen went away. Nothing takes its place by itself.
    p.s.done(&["plugin", "remove", &first]);
    let gone = p.refused("ci.check", json!({}));
    assert!(
        gone.contains("example/first") && gone.contains("was removed"),
        "{gone}"
    );
    let bound = p.list()["bindings"].take();
    assert!(bound[0]["broken"].is_string(), "{bound}");
    let said = p.call("ci.report", json!({ "check": "ask('ci.check')" }));
    assert!(said["check"]["refused"]["why"].is_string(), "{said}");

    // Another project has none of this.
    let other = p.s.dir.path().join("other");
    git_repo(&other);
    let other = add(p.s.dir.path(), &other);
    let no =
        p.s.refused(&["plugin", "call", "ci.report", "--project", &other]);
    assert!(no.contains("from no plugin"), "{no}");
}

#[test]
fn a_plugin_ends_when_nobody_waits_any_more_and_is_never_asked_twice() {
    let p = Plugged::new();
    let one = p.install("slow", &[("ci.slow", "write")], &["ci.slower"], false);
    let two = p.install("slower", &[("ci.slower", "write")], &[], false);
    p.s.done(&["plugin", "bind", &one, "ci.slow"]);
    p.s.done(&["plugin", "bind", &two, "ci.slower"]);
    let input = json!({ "wait": "ask('ci.slower', {'wait': 'time.sleep(100)'})" }).to_string();
    let begin = || {
        let client = p.s.command(&p.calling("ci.slow", &input)).spawn().unwrap();
        wait_for("both programs", || p.runs("slow") && p.runs("slower"));
        client
    };
    let ended = |outcome: &str, why: &str| {
        wait_for("both to go", || !p.runs("slow") && !p.runs("slower"));
        wait_for("both to be noted", || {
            p.calls()[..2].iter().all(|one| one["outcome"] == outcome)
        });
        let calls = p.calls();
        assert!(calls[1]["why"].as_str().unwrap().contains(why), "{calls:?}");
        calls.len()
    };

    let mut client = begin();
    client.kill().unwrap();
    client.wait().unwrap();
    assert_eq!(ended("cancelled", "nobody waits"), 2);

    let mut client = begin();
    p.s.done(&["estop"]);
    assert!(!client.wait().unwrap().success());
    ended("cancelled", "stopped");
    assert!(p.refused("ci.slow", json!({})).contains("emergency stop"));
    let at = p.s.json(&["estop", "--status", "--json"])["stops"][0]["at"].take();
    p.s.done(&["estop", "--release", "--at", at.as_str().unwrap()]);
    assert_eq!(p.call("ci.slow", json!({}))["by"], "slow");

    // One that is taken away ends, and the one that waits for it goes on without it.
    let client = begin();
    p.s.done(&["plugin", "remove", &two]);
    assert!(!p.runs("slower"), "it was seen gone before this said so");
    assert!(client.wait_with_output().unwrap().status.success());

    // Nobody knows how far it came, and it is not begun again.
    let two = p.install("slower", &[("ci.slower", "write")], &[], false);
    p.s.done(&["plugin", "bind", &two, "ci.slower", "--instead"]);
    let before = p.calls().len();
    let mut client = begin();
    signal(
        daemon_pid(p.s.dir.path()),
        nix::sys::signal::Signal::SIGKILL,
    );
    assert!(!client.wait().unwrap().success());
    wait_for("both to go", || !p.runs("slow") && !p.runs("slower"));
    p.s.done(&["daemon", "start"]);
    assert_eq!(ended("unknown", "went down"), before + 2);
    assert_eq!(p.call("ci.slow", json!({}))["by"], "slow");
}

#[test]
fn an_agent_uses_what_the_user_chose_and_its_plugin_ends_with_it() {
    let p = Plugged::new();
    let one = p.install("ci", &[("ci.check", "write")], &[], false);
    let ask = |input: Value| {
        p.s.ask(json!({ "tool": "plugin/ci.check", "arguments": input }))
    };
    assert!(!ask(json!({})).0, "nobody chose it yet");
    p.s.done(&["plugin", "bind", &one, "ci.check"]);
    let listed = p.s.ask(json!({})).1;
    assert!(
        listed.contains("plugin/ci.check") && listed.contains("Does ci.check"),
        "{listed}"
    );
    let said = ask(json!({ "found": "'2 of 7 failed'" }));
    assert!(said.0 && said.1.contains("2 of 7 failed"), "{said:?}");
    assert!(p.calls()[0]["session"].is_string(), "it is told who asked");
    assert!(!ask(json!({ "exactly": "2" })).0);

    let slow = json!({ "tool": "plugin/ci.check", "arguments": { "wait": "time.sleep(100)" } });
    let mut client = p.s.asking(&p.s.project, &slow).spawn().unwrap();
    wait_for("the program", || p.runs("ci"));
    let session = p.calls()[0]["session"].as_str().unwrap().to_owned();
    p.s.done(&["stop", &session]);
    wait_for("it to go", || !p.runs("ci"));
    wait_for("it to be noted", || p.calls()[0]["outcome"] == "cancelled");
    let _ = client.wait();
    assert!(ask(json!({ "after": "1" })).0, "others go on");
}

/// Says what comes next in the work on one commit, and nothing about where that is kept.
const TRIAGE: &str = r#"#!/usr/bin/env python3
import json, sys
call = json.loads(sys.stdin.readline())["call"]
why, state = call["input"]["why"], call["input"]["state"] or {"seen": []}
state["seen"].append(why if isinstance(why, str) else next(iter(why)))
def say(**what):
    print(json.dumps({"done": {"output": dict(what, state=state)}}))
if "began" in why:
    state["sha"] = why["began"]["body"]["check_run"]["head_sha"]
    say(wait={"on": ["check_run.completed"], "match": {"check_run.head_sha": state["sha"], "check_run.name": "slow"}, "hours": 24})
elif "event" in why:
    say(task={"title": "Fix it fake:edit", "objective": "CI failed for " + state["sha"], "harness": "codex"})
elif "refused" in why:
    state["no"] = why["refused"]
    say(again={"say": "Try it here then."})
elif "no" not in state:
    say(again={"say": "Look again", "harness": "pi"})
else:
    say(done=", ".join(state["seen"]) + ": " + state["no"])
"#;

#[test]
fn a_ci_failure_becomes_one_piece_of_work_that_goes_on_after_everything_was_down() {
    use super::super::channels::{HOOK_KEY, done, hooked, parsed, post};
    let (dir, project, _models, address, up) = hooked();
    let home = dir.path();
    let author = Author::new();
    let place = author.0.path().join("triage");
    fs::create_dir(&place).unwrap();
    fs::write(place.join("run"), TRIAGE).unwrap();
    fs::set_permissions(place.join("run"), PermissionsExt::from_mode(0o755)).unwrap();
    let manifest = json!({ "sei_plugin": "1.0", "id": "example/triage", "version": "1",
        "source": "https://example.com/t", "about": "Looks after failed checks",
        "run": { "any": "run" }, "files": ["run"],
        "workflows": { "ci.triage": { "version": 1, "about": "Fixes what failed",
            "once_for": "check_run.head_sha" } } });
    fs::write(place.join("plugin.json"), manifest.to_string()).unwrap();
    let made = text(&author.sei(&["plugin", "pack", "triage"]).stdout);
    let (file, digest) = made.trim().split_once("\ndigest ").unwrap();
    let file = author.0.path().join(file);
    let file = file.to_str().unwrap();
    done(
        home,
        &[
            "plugin",
            "install",
            file,
            "--project",
            &project,
            "--approve",
            digest,
        ],
    );
    let list = parsed(home, &["plugin", "list", "--project", &project, "--json"]);
    let plugin = list["plugins"][0]["id"].as_str().unwrap();
    let channel = parsed(home, &["channel", "list", "--json"])["channels"][0]["channel_id"].take();
    let on = [
        "plugin",
        "on",
        plugin,
        "ci.triage",
        "--channel",
        channel.as_str().unwrap(),
    ];
    let when = [
        "--event",
        "check_run.completed",
        "--match",
        "check_run.conclusion=failure",
        "--start",
    ];
    done(home, &[&on[..], &when].concat());

    let event = |name: &str, sha: &str, id: u32| {
        json!({ "action": "completed", "sender": { "login": "ann" },
            "repository": { "full_name": "acme/api" },
            "check_run": { "id": id, "name": name, "head_sha": sha, "conclusion": "failure",
                "check_suite": { "head_branch": "main" }, "pull_requests": [] } })
        .to_string()
    };
    let tell = |delivery: &str, body: &str| post(&address, "check_run", delivery, body, HOOK_KEY);
    let flows = || {
        let all = parsed(home, &["plugin", "flows", "--project", &project, "--json"]);
        all["flows"].as_array().unwrap().clone()
    };
    for delivery in ["a", "b", "a"] {
        assert_eq!(tell(delivery, &event("quick", "c1", 1)), 202);
    }
    assert_eq!(tell("c", &event("other", "c1", 2)), 202);
    wait_for("it to wait", || {
        flows().iter().any(|flow| flow["phase"] == "waiting")
    });
    assert_eq!(flows().len(), 1);
    let pids = fs::read_dir("/proc").unwrap().flatten();
    let mut said = pids.filter_map(|one| fs::read(one.path().join("cmdline")).ok());
    assert!(
        !said.any(|line| text(&line).contains(place.to_str().unwrap())),
        "nothing runs for it"
    );

    // Nobody is there any more, and the same address is served again.
    signal(daemon_pid(home), nix::sys::signal::Signal::SIGKILL);
    wait_for("the daemon to go", || daemon_gone(home));
    done(home, &["daemon", "start"]);
    let address = || parsed(home, &["channel", "list", "--json"])["channels"][0]["address"].take();
    wait_for("the address", || address().is_string());
    let address = address();
    let tell = |delivery: &str, body: &str| {
        post(
            address.as_str().unwrap(),
            "check_run",
            delivery,
            body,
            HOOK_KEY,
        )
    };
    assert_eq!(tell("d", &event("slow", "c2", 3)), 202);
    assert_eq!(tell("e", &event("slow", "c1", 4)), 202);
    assert_eq!(tell("e", &event("slow", "c1", 4)), 202);
    let mine = || {
        let mut all = flows().into_iter();
        all.find(|flow| flow["task_id"].is_string())
            .unwrap_or_default()
    };
    let start = Instant::now();
    while mine()["phase"] != "done" {
        let board = || done(home, &["tasks", "board", "--json"]);
        let long = start.elapsed() > Duration::from_secs(60);
        assert!(!long, "{:#?}\n{}", flows(), board());
        std::thread::sleep(Duration::from_millis(50));
    }
    let note = mine()["note"].as_str().unwrap().to_owned();
    assert!(note.starts_with("began, event, refused, task: "), "{note}");
    assert!(note.contains("pi"), "it is told what is missing: {note}");
    let board = parsed(home, &["tasks", "board", "--json"]);
    let board = board.as_array().unwrap();
    assert_eq!(board.len(), 1, "one Task: {board:#?}");
    let task = &board[0];
    let runs = task["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2, "{task:#}");
    assert!(
        runs.iter().all(|run| run["definition"]["missed"].is_null()),
        "nothing was late: {task:#}"
    );
    let session = task["session_id"].as_str().unwrap();
    let shown = parsed(home, &["agents", "--json"]);
    let mut all = shown["sessions"]
        .as_array()
        .or(shown.as_array())
        .unwrap()
        .iter();
    let session = all.find(|one| one["session_id"] == session).unwrap();
    assert_eq!(
        session["next"]["provider"], "codex",
        "it stayed where it was"
    );
    drop(up);
}
