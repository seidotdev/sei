//! Plugins that are asked before something leaves a project, or told after it did.
use super::super::{channels, deliveries, plugins::Author, push, *};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;

/// Says what a file of the project tells it to. One that only looks checks what it was told.
const PROGRAM: &str = r#"#!/usr/bin/env python3
import json, sys, time
call = json.loads(sys.stdin.readline())["call"]
asked = call["input"]
if call["capability"] == "sei.check":
    print(json.dumps({"done": {"output": {}}}))
    sys.exit()
if call["capability"].endswith(".slow"):
    time.sleep(1000)
if call["capability"].endswith(".log"):
    good = asked["became"] == "done" and asked["what"]["to"]
    print(json.dumps({"done": {"output": {}}} if good else {"failed": {"why": "wrong"}}))
    sys.exit()
try:
    said = open(call["project"] + "/verdict").read()
except FileNotFoundError:
    said = '{"ok": true}'
if said == "hang":
    time.sleep(1000)
print(json.dumps({"done": {"output": json.loads(said.replace("WHAT", asked["id"]))}}))
"#;

struct Guard {
    author: Author,
    home: PathBuf,
    project: String,
    run: fn(&Path, &[&str]) -> (i32, String),
}

impl Guard {
    fn new(home: &Path, project: &str, run: fn(&Path, &[&str]) -> (i32, String)) -> Self {
        Self {
            author: Author::new(),
            home: home.to_owned(),
            project: project.to_owned(),
            run,
        }
    }

    fn done(&self, args: &[&str]) -> String {
        let (code, said) = (self.run)(&self.home, args);
        assert_eq!(code, 0, "{args:?}: {said}");
        said
    }

    fn refused(&self, args: &[&str]) -> String {
        let (code, said) = (self.run)(&self.home, args);
        assert_ne!(code, 0, "{args:?}: {said}");
        said
    }

    /// Install a version with these hooks, and return the ID of the plugin.
    fn install(&self, version: &str, hooks: &[(&str, &str, &str)]) -> String {
        let place = self.author.0.path().join("guard");
        fs::create_dir_all(&place).unwrap();
        fs::write(place.join("run"), PROGRAM).unwrap();
        fs::set_permissions(place.join("run"), PermissionsExt::from_mode(0o755)).unwrap();
        let hooks: serde_json::Map<_, _> = (hooks.iter())
            .map(|(name, does, on)| {
                let hook = json!({ "version": 1, "about": "Looks", "does": does, "on": [on] });
                (name.to_string(), hook)
            })
            .collect();
        let manifest = json!({ "sei_plugin": "1.0", "id": "example/guard", "version": version,
            "source": "https://example.com/g", "about": "Looks at what leaves",
            "run": { "any": "run" }, "files": ["run"], "access": ["project.files"],
            "hooks": hooks });
        fs::write(place.join("plugin.json"), manifest.to_string()).unwrap();
        let key = self.author.0.path().join("key");
        let key = key.to_str().unwrap();
        if version == "1" {
            assert!(self.author.sei(&["plugin", "key", key]).status.success());
        }
        let made = self
            .author
            .sei(&["plugin", "pack", "guard", "--key", key, "--out", "g"]);
        assert!(made.status.success(), "{}", text(&made.stderr));
        let file = self.author.0.path().join("g");
        let file = file.to_str().unwrap();
        let approval = approval(file);
        let approval: Vec<_> = approval.iter().map(String::as_str).collect();
        let install = ["plugin", "install", file, "--project", &self.project];
        self.done(&[&install[..], &approval].concat());
        let list = self.json(&["plugin", "list", "--project", &self.project, "--json"]);
        list["plugins"][0]["id"].as_str().unwrap().to_owned()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.done(args)).unwrap()
    }

    fn hook(&self, plugin: &str, name: &str) -> String {
        let said = self.done(&["plugin", "hook", plugin, name]);
        said.split(' ').next().unwrap().to_owned()
    }

    /// How each call of this hook ended, the first one first.
    fn calls(&self, name: &str) -> Vec<String> {
        let all = self.json(&["plugin", "calls", "--project", &self.project, "--json"]);
        let all = all["calls"].as_array().unwrap().iter().rev();
        all.filter(|call| call["capability"] == name)
            .map(|call| call["outcome"].as_str().unwrap_or_default().to_owned())
            .collect()
    }
}

fn plain(home: &Path, args: &[&str]) -> (i32, String) {
    let out = sei(home, "hang", args);
    let said = text(&out.stdout) + &text(&out.stderr);
    (out.status.code().unwrap(), said)
}

#[test]
fn a_hook_that_says_no_or_cannot_be_asked_keeps_work_from_being_delivered() {
    let (_dir, w, demo, _up) = deliveries::works();
    let g = Guard::new(&w.home, &w.project, plain);
    let all = [
        ("release.tests", "veto", "deliver"),
        ("release.freeze", "veto", "deliver"),
        ("release.log", "observe", "deliver"),
        ("release.names", "veto", "push"),
    ];
    let plugin = g.install("1", &all);
    let verdict = |said: &str| fs::write(demo.join("verdict"), said).unwrap();
    let nowhere = || {
        let line = Command::new("git")
            .args(["rev-parse", "-q", "--verify", "refs/sei/integration/main"])
            .current_dir(w.lines())
            .output();
        !line.unwrap().status.success()
    };
    let work = w.completed("Raise low", "echo 8 >low", None);
    let deliver = ["tasks", "deliver", &work, "--json"];

    let agent = command(
        &w.home,
        "hang",
        &["plugin", "hook", &plugin, "release.tests"],
    )
    .env("CLAUDECODE", "1")
    .output()
    .unwrap();
    assert!(!agent.status.success(), "only the user decides this");
    g.hook(&plugin, "release.tests");
    let freeze = g.hook(&plugin, "release.freeze");
    g.hook(&plugin, "release.log");
    g.hook(&plugin, "release.names");

    verdict(r#"{"refuse": "it is Friday"}"#);
    let said = g.refused(&deliver);
    assert!(said.contains("says no: it is Friday"), "{said}");
    let card = w.cards().remove(0);
    let (id, version) = (&card["card_id"], &card["version"]);
    let seen = ["feed", "respond", id.as_str().unwrap(), "seen", "--seen"];
    g.done(&[&seen[..], &[version.as_str().unwrap()]].concat());
    // What cannot be asked, or does not answer clearly or in time, did not agree.
    for unclear in [r#"{"ok": true, "to": "elsewhere"}"#, "not json", "hang"] {
        verdict(unclear);
        let said = g.refused(&deliver);
        assert!(said.contains("cannot be asked"), "{unclear}: {said}");
    }
    fs::remove_file(demo.join("verdict")).unwrap();
    assert!(nowhere() && g.calls("release.log").is_empty());

    // Nothing of that comes back by itself. The user delivers it anew.
    assert_eq!(g.json(&deliver)["state"], "sent");
    assert!(!nowhere());
    wait_for("the log", || g.calls("release.log") == ["done"]);
    assert!(g.calls("release.names").is_empty(), "this is no push");

    // A later version cannot take back what the user decided.
    assert_eq!(g.install("2", &[all[0], all[2], all[3]]), plugin);
    let more = w.completed("Add more", "echo x >more", None);
    let deliver = ["tasks", "deliver", &more, "--json"];
    let said = g.refused(&deliver);
    assert!(
        said.contains("no longer does this") && said.contains(&freeze),
        "{said}"
    );
    g.done(&["plugin", "unhook", &freeze]);
    assert_eq!(g.json(&deliver)["state"], "sent");

    g.done(&["plugin", "remove", &plugin]);
    let last = w.completed("Add another", "echo x >another", None);
    let deliver = ["tasks", "deliver", &last, "--json"];
    assert!(g.refused(&deliver).contains("was removed"));
    let hooks = g.json(&["plugin", "hooks", "--project", &w.project, "--json"]);
    for hook in hooks["hooks"].as_array().unwrap() {
        g.done(&["plugin", "unhook", hook["id"].as_str().unwrap()]);
    }
    assert_eq!(g.json(&deliver)["state"], "sent");
}

#[test]
fn a_hook_sees_the_whole_answer_before_any_part_of_it_goes_out() {
    let (dir, project, service) = channels::ready();
    let home = dir.path();
    channels::done(home, &["daemon", "start"]);
    let _up = Resident(home.to_owned());
    let g = Guard::new(home, &project, |home, args| {
        let out = channels::with_keys(home, args).output().unwrap();
        let said = text(&out.stdout) + &text(&out.stderr);
        (out.status.code().unwrap(), said)
    });
    g.done(&[
        "channel",
        "add",
        "team",
        "--project",
        &project,
        "--allow",
        "1",
    ]);
    let plugin = g.install("1", &[("talk.names", "veto", "reply")]);
    g.hook(&plugin, "talk.names");
    service.says(1, 1, "Who works on this?");
    let threads = || g.json(&["channel", "list", "--json"])["threads"].take();
    wait_for("the thread", || threads()[0]["thread_id"].is_string());
    let thread = threads()[0]["thread_id"].as_str().unwrap().to_owned();
    let long = format!("{} {}", "a".repeat(4096), "b".repeat(100));
    let reply = ["channel", "reply", &thread, &long];

    fs::write(
        home.join("demo/verdict"),
        r#"{"refuse": "it names somebody"}"#,
    )
    .unwrap();
    assert!(g.refused(&reply).contains("it names somebody"));
    assert!(service.sent().is_empty(), "not one part of it");
    fs::remove_file(home.join("demo/verdict")).unwrap();
    g.done(&reply);
    assert_eq!(service.sent().len(), 2, "and what was refused stays so");
    assert_eq!(g.calls("talk.names").len(), 2, "once for each message");
}

#[test]
fn a_hook_that_says_no_keeps_a_push_from_the_host_whatever_was_allowed() {
    let all = push::ready();
    let g = Guard::new(all.home(), &all.project, plain);
    let hooks = [
        ("git.watch", "veto", "push"),
        ("git.slow", "observe", "push"),
    ];
    let plugin = g.install("1", &hooks);
    g.hook(&plugin, "git.watch");
    g.hook(&plugin, "git.slow");
    push::commit(&all.repo, "one");
    let verdict = all.repo.join("verdict");
    fs::write(&verdict, r#"{"refuse": "not on a Friday"}"#).unwrap();
    let (code, said) = all.push("refs/heads/topic");
    assert!(code != 0 && said.contains("not on a Friday"), "{said}");
    assert_eq!((all.host.pushes(), all.effects().len()), (0, 0));
    fs::remove_file(verdict).unwrap();
    let (code, said) = all.push("refs/heads/topic");
    assert_eq!(code, 0, "{said}");
    assert_eq!(all.host.pushes(), 1);
    // The one that only looks takes far too long. That is written down, and that is all.
    assert_eq!(g.calls("git.slow"), [""], "nobody waited for it");
    let end = Instant::now() + Duration::from_secs(90);
    while g.calls("git.slow") == [""] && Instant::now() < end {
        std::thread::sleep(Duration::from_secs(1));
    }
    assert_eq!(g.calls("git.slow"), ["cancelled"]);
}
