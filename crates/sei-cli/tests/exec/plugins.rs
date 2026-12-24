//! Plugins that somebody else made, through the real CLI and daemon.
use super::*;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;

/// What an author has, on a machine without a Space.
pub struct Author(pub tempfile::TempDir);

impl Author {
    pub fn new() -> Self {
        let author = Self(tempfile::tempdir().unwrap());
        fs::create_dir(author.0.path().join("ci")).unwrap();
        author.write("1", |_| ());
        author
    }

    /// The next version, whose program would leave a file if anything started it outside a sandbox.
    fn write(&self, version: &str, change: impl FnOnce(&mut Value)) {
        let program = self.0.path().join("ci/run");
        let ran = self.0.path().join("ran");
        let text = format!(
            "#!/bin/sh\necho > {}\nread call\necho '{{\"done\":{{\"output\":0}}}}'\n",
            ran.display()
        );
        fs::write(&program, text).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let mut manifest = json!({
            "sei_plugin": "1.0", "id": "example/ci", "version": version,
            "source": "https://example.com/ci", "about": "Says how checks went",
            "run": { "any": "run" }, "files": ["run"], "access": ["project.files"],
            "provides": { "ci.check": { "version": 1, "about": "How a check went", "effect": "read",
                "input": { "type": "object" }, "output": { "type": "object" } } }
        });
        change(&mut manifest);
        fs::write(self.0.path().join("ci/plugin.json"), manifest.to_string()).unwrap();
    }

    pub fn sei(&self, args: &[&str]) -> Output {
        let mut sei = Command::new(env!("CARGO_BIN_EXE_sei"));
        sei.args(args).current_dir(self.0.path()).env_clear();
        sei.output().unwrap()
    }

    /// Make a package, and return its path and digest.
    fn pack(&self, key: Option<&str>) -> (String, String) {
        let key = key.map_or(vec![], |key| vec!["--key", key]);
        let made = self.sei(&[&["plugin", "pack", "ci"][..], &key].concat());
        assert!(made.status.success(), "{}", text(&made.stderr));
        let said = text(&made.stdout);
        let (file, digest) = said.trim().split_once("\ndigest ").unwrap();
        let file = self.0.path().join(file);
        (file.to_str().unwrap().into(), digest.into())
    }
}

#[test]
fn a_plugin_gets_what_was_approved_of_exactly_its_content_and_nothing_of_it_ran() {
    let author = Author::new();
    let (first, digest) = author.pack(None);
    // Anybody can read it, without a Space.
    let found = author.sei(&["plugin", "inspect", &first, "--json"]);
    let found: Value = serde_json::from_slice(&found.stdout).unwrap();
    assert_eq!(
        found["plugin"]["asks"],
        json!([
            "offer ci.check 1, which changes nothing",
            "read the files of the project"
        ])
    );

    let (dir, _, project) = space();
    let run = |args: &[&str]| sei(dir.path(), "ok", args);
    let done = |args: &[&str]| {
        let out = run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    let install = |file: &str, more: &[&str]| {
        run(&[&["plugin", "install", file, "--project", &project], more].concat())
    };
    let look = |file: &str| -> Value {
        serde_json::from_slice(&install(file, &["--json"]).stdout).unwrap()
    };
    let list = || -> Value {
        serde_json::from_str(&done(&["plugin", "list", "--project", &project, "--json"])).unwrap()
    };
    assert_eq!(look(&first)["installed"], Value::Null);
    assert!(
        !install(&first, &["--approve", &"0".repeat(64)])
            .status
            .success()
    );
    assert!(install(&first, &["--refuse", &digest]).status.success());
    assert_eq!(
        list()["plugins"],
        json!([]),
        "looking and refusing install nothing"
    );
    assert!(install(&first, &["--approve", &digest]).status.success());
    let one = list()["plugins"][0].clone();
    assert_eq!(
        (&one["digest"], &one["broken"]),
        (&json!(digest), &Value::Null)
    );

    // Without a signature the next one is a stranger, and so is one of another key or place.
    assert!(author.sei(&["plugin", "key", "mine"]).status.success());
    assert!(author.sei(&["plugin", "key", "other"]).status.success());
    let mut before = one["id"].clone();
    // Each takes the place of another one, so it is started first, in a sandbox.
    let started = cfg!(target_os = "linux");
    for (version, key, source, goes_on) in [
        ("2", None, "https://example.com/ci", false),
        ("3", Some("mine"), "https://example.com/ci", false),
        ("4", Some("mine"), "https://example.com/ci", true),
        ("5", Some("other"), "https://example.com/ci", false),
        ("6", Some("other"), "https://example.org/ci", false),
    ]
    .into_iter()
    .filter(|_| started)
    {
        author.write(version, |m| m["source"] = json!(source));
        let (file, digest) = author.pack(key);
        let found = look(&file);
        assert_eq!(found["installed"]["continues"], json!(goes_on), "{version}");
        let all = found["plugin"]["asks"].as_array().unwrap().len();
        let adds = found["adds"].as_array().unwrap().len();
        assert_eq!(adds, if goes_on { 0 } else { all }, "{version}");
        if key.is_some() {
            // Anybody can sign what somebody else made.
            let done = install(&file, &["--approve", &digest]);
            let said = text(&done.stderr);
            assert!(!done.status.success() && said.contains("signed with the key"));
        }
        let approval = approval(&file);
        let approval: Vec<_> = approval.iter().map(String::as_str).collect();
        let done = install(&file, &approval);
        assert!(done.status.success(), "{}", text(&done.stderr));
        let now = list()["plugins"].clone();
        assert_eq!(now.as_array().unwrap().len(), 1);
        assert_eq!(now[0]["id"] == before, goes_on, "{version}");
        before = now[0]["id"].clone();
    }
    if started {
        author.write("7", |m| {
            m["source"] = json!("https://example.org/ci");
            m["provides"]["ci.check"]["effect"] = json!("write");
        });
        let (more, _) = author.pack(Some("other"));
        let found = look(&more);
        assert_eq!(
            found["adds"],
            json!(["offer ci.check 1, which can change things"])
        );
        assert_eq!(
            found["drops"],
            json!(["offer ci.check 1, which changes nothing"])
        );
    }

    // All of this is still known after a restart, and what was changed on disk is noticed.
    wait_for("the daemon to go", || daemon_gone(dir.path()));
    let decisions = list()["decisions"].clone();
    let decided: Vec<_> = (decisions.as_array().unwrap().iter())
        .map(|one| one["approved"].as_bool().unwrap())
        .collect();
    let all = [false, true, true, true, true, true, true];
    assert_eq!(decided, all[..if started { 7 } else { 2 }]);
    let kept: Vec<_> = fs::read_dir(dir.path().join("space/plugins"))
        .unwrap()
        .collect();
    assert_eq!(kept.len(), 1, "only what is installed stays on disk");
    let program = kept[0].as_ref().unwrap().path().join("run");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&program, "#!/bin/sh\n").unwrap();
    assert!(
        list()["plugins"][0]["broken"]
            .as_str()
            .unwrap()
            .contains("run was changed")
    );
    done(&["plugin", "remove", before.as_str().unwrap()]);
    assert_eq!(list()["plugins"], json!([]));
    assert!(
        !author.0.path().join("ran").exists(),
        "nothing of it may run here"
    );
}
