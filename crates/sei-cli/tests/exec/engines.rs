//! A coding agent that Sei was not made for: a plugin says how it is started, and what it does
//! decides whether it gets work.
use super::super::{plugins::Author, proxy::request, *};
use serde_json::{Value, json};
use std::{
    io::Write,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
};

/// The model that the work is for. It wants run what follows `run:` in the prompt.
struct Model {
    port: u16,
    asked: Arc<Mutex<Vec<String>>>,
}

fn model() -> Model {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let kept = asked.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let Some(request) = request(&mut stream) else {
                continue;
            };
            let (_, body) = request.split_once("\r\n\r\n").unwrap();
            let body: Value = serde_json::from_str(body).unwrap();
            let last = body["messages"].as_array().unwrap().last().unwrap();
            let said = match last["content"].as_str().and_then(|c| c.split_once("run: ")) {
                Some((_, command)) => json!({ "type": "tool_use", "id": "call-1", "name": "sh",
                    "input": { "command": command } }),
                None => json!({ "type": "text", "text": "It is done." }),
            };
            kept.lock().unwrap().push(request.clone());
            let said = json!({ "type": "message", "role": "assistant", "content": [said],
                "usage": { "input_tokens": 1, "output_tokens": 1 } })
            .to_string();
            let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length";
            write!(stream, "{head}: {}\r\n\r\n{said}", said.len()).unwrap();
        }
    });
    Model { port, asked }
}

/// The daemon ends before its folder goes.
struct Engines {
    up: Option<Resident>,
    dir: tempfile::TempDir,
    project: String,
    /// Where its work is done.
    at: (String, PathBuf),
    model: Model,
    _author: Author,
}

const NAME: &str = "plugin/tiny";

impl Engines {
    /// A project that chose the harness of a plugin, whose program is `like` this. It speaks a
    /// protocol of its own when the plugin comes with something that translates that.
    fn new(like: &str, own: bool) -> Self {
        let (dir, _, project) = space();
        let home = dir.path();
        allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
        wait_for("the first daemon to go", || daemon_gone(home));
        let mut e = Self {
            up: None,
            at: Default::default(),
            model: model(),
            _author: Author::new(),
            project,
            dir,
        };
        e.program(like);
        e.start("work");
        let place = e._author.0.path().join("tiny");
        fs::create_dir_all(&place).unwrap();
        if own {
            let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../sei-plugin/examples/tiny");
            for file in ["plugin.json", "translate.py"] {
                fs::copy(example.join(file), place.join(file)).unwrap();
            }
        } else {
            let manifest = json!({ "sei_plugin": "1.0", "id": "example/tiny", "version": "1",
                "source": "https://example.com/t", "about": "A small coding agent", "files": [],
                "harnesses": { "tiny": { "version": 1, "about": "Runs commands", "speaks": "acp",
                    "command": "tiny-engine", "args": ["{model}", "{url}"],
                    "env": { "TINY_KEY": "{key}" }, "models": ["messages"] } } });
            fs::write(place.join("plugin.json"), manifest.to_string()).unwrap();
        }
        let (file, digest) = e.pack("1");
        let install = ["plugin", "install", &file, "--project", &e.project];
        e.done(&[&install[..], &["--approve", &digest]].concat());
        let list = e.done(&["plugin", "list", "--project", &e.project, "--json"]);
        let list: Value = serde_json::from_str(&list).unwrap();
        let id = list["plugins"][0]["id"].as_str().unwrap();
        e.done(&["plugin", "bind", id, NAME]);
        e.at = super::sandbox(e.dir.path(), &e.project);
        e
    }

    /// Its package in this version: the file and the digest.
    fn pack(&self, version: &str) -> (String, String) {
        let at = self._author.0.path();
        let manifest = at.join("tiny/plugin.json");
        let mut said: Value = serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
        said["version"] = json!(version);
        fs::write(manifest, said.to_string()).unwrap();
        let out = format!("t{version}");
        let made = (self._author).sei(&["plugin", "pack", "tiny", "--out", &out]);
        assert!(made.status.success(), "{}", text(&made.stderr));
        let digest = text(&made.stdout);
        let digest = digest.trim().rsplit_once("digest ").unwrap().1.to_owned();
        (at.join(out).display().to_string(), digest)
    }

    /// Install the program anew, for the user.
    fn program(&self, like: &str) {
        let at = self.dir.path().join(".local/bin/tiny-engine");
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        let text = fs::read_to_string(fake_codex().with_file_name("tiny-engine.py")).unwrap();
        let text = text.replace("LIKE = \"\"", &format!("LIKE = {like:?}"));
        fs::write(&at, text).unwrap();
        fs::set_permissions(&at, PermissionsExt::from_mode(0o755)).unwrap();
    }

    /// Start the daemon, with a login of this name for the model.
    fn start(&mut self, login: &str) {
        self.up = None;
        wait_for("the daemon to go", || daemon_gone(self.dir.path()));
        let config = format!(
            "[[credentials]]\nname = \"{login}\"\nkind = \"llm\"\nharness = \"{NAME}\"\n\
             api = \"messages\"\nurl = \"http://127.0.0.1:{}\"\nauth = \"env://MODEL_KEY\"\n",
            self.model.port
        );
        fs::write(self.dir.path().join("space/config.toml"), config).unwrap();
        self.done(&["daemon", "start"]);
        self.up = Some(Resident(self.dir.path().to_owned()));
        let grant = format!("llm:{login}:m1");
        self.done(&["project", "outbound", &self.project, "--allow", &grant]);
    }

    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let mut run = command(self.dir.path(), "hang", args);
        (run.env("MODEL_KEY", "synth-model-key")).env("SEI_TEST_LOOPBACK", "1");
        let root = self.dir.path().join("root.json");
        if root.exists() {
            // Nobody answers there: it goes by what is here already.
            run.env("SEI_TEST_UPDATES", "http://127.0.0.1:9/")
                .env("SEI_TEST_UPDATES_ROOT", root)
                .env("SEI_TEST_UPDATES_PACE", "100")
                .env("SEI_TEST_METERED", "0");
        }
        let out = run.output().unwrap();
        let code = out.status.code().unwrap();
        (code, text(&out.stdout), text(&out.stderr))
    }

    fn done(&self, args: &[&str]) -> String {
        let (code, out, err) = self.run(args);
        assert_eq!(code, 0, "{args:?}: {out}{err}");
        out
    }

    fn refused(&self, args: &[&str]) -> String {
        let (code, out, err) = self.run(args);
        assert_ne!(code, 0, "{args:?}: {out}");
        out + &err
    }

    fn work<'a>(&'a self, prompt: &'a str) -> Vec<&'a str> {
        let at = ["exec", "--workspace", &self.at.0, "--harness", NAME];
        [&at[..], &["--model", "m1", prompt]].concat()
    }

    fn check(&self) -> Vec<&str> {
        vec!["provider", "check", NAME, "--project", &self.project]
    }

    /// Each of these is found out, and gets no work.
    fn refuses(&self, all: &[(&str, &str)]) {
        for (like, why) in all {
            self.program(like);
            let (_, said, _) = self.run(&self.check());
            assert!(
                said.contains("no   ") && said.contains(why),
                "{like}: {said}"
            );
            let said = self.refused(&self.work("run: true"));
            assert!(
                said.contains("gets no work") && said.contains(why),
                "{like}: {said}"
            );
        }
    }

    fn asked(&self) -> Vec<String> {
        self.model.asked.lock().unwrap().clone()
    }
}

#[test]
fn a_harness_of_a_plugin_gets_work_once_it_was_seen_to_do_all_that_it_must() {
    let mut e = Engines::new("", false);
    let before = e.done(&["agents"]);
    let said = e.refused(&e.work("run: echo one > made"));
    assert!(said.contains("was not tried out"), "{said}");
    assert_eq!(e.done(&["agents"]), before, "nothing is recorded");

    let said = e.done(&e.check());
    assert_eq!(said.matches("yes  ").count(), 6, "{said}");
    assert!(e.asked().is_empty(), "it costs nothing");
    // Nothing of the trial is left.
    let left = fs::read_dir(e.dir.path().join("space/sandboxes")).unwrap();
    assert_eq!(left.count(), 1);

    let said = e.done(&e.work("run: echo one > made"));
    let said: Value = serde_json::from_str(&said).unwrap();
    let session = said["session"]["session_id"].as_str().unwrap().to_owned();
    let made = |name: &str| fs::read_to_string(e.at.1.join(name)).unwrap_or_default();
    assert_eq!(made("made"), "one\n");
    // Its program is in `~/.local/bin`. What others keep near that is not shown to it.
    let keys = e.dir.path().join(".local/share/other/auth.json");
    fs::create_dir_all(keys.parent().unwrap()).unwrap();
    fs::write(&keys, "synth-login").unwrap();
    e.done(&e.work(&format!("run: cat {} > seen", keys.display())));
    assert_eq!(made("seen"), "");
    let plain = ["exec", "--project", &e.project, "--harness", NAME];
    let said = e.refused(&[&plain[..], &["--model", "m1", "run: true"]].concat());
    assert!(
        said.contains("only in a workspace that is a sandbox"),
        "{said}"
    );

    // The same program once more is another program, also for one that still runs.
    e.program("newer");
    let more = |what: &'static str| ["-p", "-r", &session, what].map(str::to_owned);
    let next = more("run: echo $TINY_LIKE > second");
    let next: Vec<_> = next.iter().map(String::as_str).collect();
    let said = e.refused(&next);
    assert!(said.contains("the way it is now"), "{said}");
    assert_eq!(made("second"), "");
    e.done(&e.check());
    e.done(&next);
    assert_eq!(made("second"), "newer\n");
    let last = e.asked().pop().unwrap();
    assert!(last.contains("echo one > made"), "it knows what was said");

    // So is one that is paid for in another way.
    e.start("other");
    let said = e.refused(&next);
    assert!(said.contains("the way it is now"), "{said}");
    e.done(&e.check());
    e.done(&next);

    // What works right now ends with its plugin, and with it what it had started.
    let beat = e.at.1.join("beat");
    let busy = e.work("run: while :; do date +%s%N > beat; sleep 0.1; done");
    let ends = |with: &[&str]| {
        let _ = fs::remove_file(&beat);
        let mut busy = (command(e.dir.path(), "hang", &busy).env("MODEL_KEY", "synth-model-key"))
            .env("SEI_TEST_LOOPBACK", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        wait_for("its work", || beat.exists());
        e.done(with);
        let last = fs::read_to_string(&beat).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(fs::read_to_string(&beat).unwrap(), last);
        assert!(!busy.wait().unwrap().success());
    };
    let id = || {
        let list = e.done(&["plugin", "list", "--project", &e.project, "--json"]);
        let list: Value = serde_json::from_str(&list).unwrap();
        list["plugins"][0]["id"].as_str().unwrap().to_owned()
    };
    // Nobody signed either, so the next one of that name may be from anybody.
    let (file, digest) = e.pack("2");
    let install = ["plugin", "install", &file, "--project", &e.project];
    let old = id();
    ends(&[&install[..], &["--approve", &digest]].concat());
    assert_ne!(id(), old);
    e.done(&["plugin", "bind", &id(), NAME, "--instead"]);
    e.done(&e.check());
    ends(&["plugin", "remove", &id()]);
    e.refused(&next);
}

/// Nobody has a plugin run behind the user's back, also not for a version that is about to come.
#[test]
fn a_new_version_waits_until_the_user_has_tried_the_harness_of_a_plugin_with_it() {
    let mut e = Engines::new("", false);
    let home = e.dir.path().to_owned();
    e.done(&e.check());
    let mut next = fs::read(SEI).unwrap();
    next.extend(b"another build");
    let sum = ring::digest::digest(&ring::digest::SHA256, &next);
    let build = data_encoding::HEXLOWER.encode(sum.as_ref());
    let at = home.join(".local/share/sei/programs").join(&build);
    fs::create_dir_all(at.join("chosen")).unwrap();
    for private in [at.parent().unwrap(), &at] {
        fs::set_permissions(private, PermissionsExt::from_mode(0o700)).unwrap();
    }
    fs::write(at.join("sei"), &next).unwrap();
    fs::set_permissions(at.join("sei"), PermissionsExt::from_mode(0o755)).unwrap();
    let refused = [&e.check()[..], &["--next"]].concat();
    assert!(e.refused(&refused).contains("no new version is here"));

    e.up = None;
    wait_for("the daemon to go", || daemon_gone(&home));
    fs::write(home.join("root.json"), "{}").unwrap();
    let state = home.join("space/updates.json");
    let said = json!({ "policy": "auto", "told_ms": 1, "ready": { "build": build, "name": "sei",
        "size": next.len(), "version": "9.0.0", "channel": "stable", "launch": 1, "database": 9999,
        "rollout": 100, "urgent": false, "needs": [] } });
    fs::write(&state, said.to_string()).unwrap();
    fs::set_permissions(&state, PermissionsExt::from_mode(0o600)).unwrap();
    let uses = home.join("space/program.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&uses).unwrap()).unwrap();
    record["ready"] = json!({ "kept": build, "version": "9.0.0", "launch": 1 });
    fs::write(&uses, record.to_string()).unwrap();
    e.start("work");
    let waits = || {
        let state: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap_or_default();
        state["waits"].clone()
    };
    wait_for("it to say what is missing", || waits()["decide"] == true);
    let why = waits()["why"].as_str().unwrap().to_owned();
    assert!(why.contains(NAME) && why.contains("--next"), "{why}");
    assert!(e.done(&["update", "status"]).contains("--next"));

    // That tries it with the one to come, and changes nothing for the one that works now.
    let said = e.done(&[&e.check()[..], &["--next"]].concat());
    assert_eq!(said.matches("yes  ").count(), 6, "{said}");
    assert!(e.asked().is_empty(), "it costs nothing");
    let (_, status, _) = e.run(&["daemon", "status"]);
    assert!(!status.contains(&build), "{status}");
    e.done(&e.work("run: echo one > made"));
    let reads = format!("run: ls {} > there", at.display());
    e.done(&e.work(&reads));
    assert_eq!(fs::read_to_string(e.at.1.join("there")).unwrap(), "");
    wait_for("nothing of that to be missing", || {
        waits()["decide"] == false
    });
}

#[test]
fn a_harness_that_breaks_a_promise_gets_no_work_and_the_user_reads_why() {
    let e = Engines::new("idle", false);
    e.refuses(&[
        ("idle", "had not done it"),
        ("wilful", "was told no, and did it all the same"),
        ("forgets", "without what was said before"),
        ("stubborn", "what it had started went on"),
        ("proud", "although the model never answered"),
    ]);
    assert!(e.asked().is_empty());

    // One that Sei was made for is held to the same. The stand-in asks no model.
    let said = e.refused(&["provider", "check", "claude"]);
    assert!(said.contains("no   "), "{said}");
    let at = ["exec", "--workspace", &e.at.0, "--harness", "claude", "x"];
    let said = e.refused(&at);
    assert!(said.contains("claude gets no work"), "{said}");
}

/// The example that comes with the kit for plugins, as somebody else would pack and publish it.
#[test]
fn a_harness_with_a_protocol_of_its_own_is_held_to_the_same_through_what_translates_it() {
    let mut e = Engines::new("", true);
    let said = e.done(&e.check());
    assert_eq!(said.matches("yes  ").count(), 6, "{said}");
    let said = e.done(&e.work("run: echo one > made"));
    let said: Value = serde_json::from_str(&said).unwrap();
    assert_eq!(said["outcome"]["message"], "It is done.");
    let session = said["session"]["session_id"].as_str().unwrap().to_owned();
    // Another process of it goes on with the same conversation.
    e.start("work");
    e.done(&["-p", "-r", &session, "run: echo two >> made"]);
    let made = fs::read_to_string(e.at.1.join("made")).unwrap();
    assert_eq!(made, "one\ntwo\n");
    assert!(e.asked().pop().unwrap().contains("echo one > made"));

    e.refuses(&[
        ("wilful", "was told no, and did it all the same"),
        ("stubborn", "what it had started went on"),
        ("once", "goes on with a conversation"),
    ]);

    // Nor does it run with a translator that nobody approved.
    e.program("");
    let plugins = fs::read_dir(e.dir.path().join("space/plugins")).unwrap();
    let file = plugins
        .flatten()
        .next()
        .unwrap()
        .path()
        .join("translate.py");
    fs::set_permissions(&file, PermissionsExt::from_mode(0o700)).unwrap();
    let text = fs::read_to_string(&file).unwrap();
    fs::write(&file, text + "\n").unwrap();
    let said = e.refused(&e.check());
    assert!(said.contains("changed after you approved it"), "{said}");
}
