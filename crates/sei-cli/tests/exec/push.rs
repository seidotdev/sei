//! Pushes and fetches that a harness makes with the real Git, against Git's own server on this
//! machine. Only the daemon has the login for it.
use super::*;
use serde_json::{Value, json};

const GIT_KEY: &str = "synth-git-key-5e1c90d3";

pub struct GitHost {
    server: std::process::Child,
    files: PathBuf,
}

impl Drop for GitHost {
    fn drop(&mut self) {
        let _ = self.server.kill().and_then(|()| self.server.wait());
    }
}

impl GitHost {
    fn set(&self, name: &str) {
        fs::write(self.files.join(name), "").unwrap();
    }

    fn asked(&self) -> String {
        fs::read_to_string(self.files.join("asked")).unwrap_or_default()
    }

    /// How many pushes arrived here, whatever became of them.
    pub fn pushes(&self) -> usize {
        self.asked()
            .matches("POST /acme/demo.git/git-receive-pack ok")
            .count()
    }

    fn at(&self, name: &str) -> Option<String> {
        let repo = self.files.join("repos/acme/demo.git");
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["rev-parse", "--verify", "-q", name])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| text(&out.stdout).trim().to_owned())
    }
}

pub(super) fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
    text(&out.stdout).trim().to_owned()
}

pub fn commit(repo: &Path, what: &str) -> String {
    git(repo, &["commit", "-q", "--allow-empty", "-m", what]);
    git(repo, &["rev-parse", "HEAD"])
}

pub struct Ready {
    pub host: GitHost,
    up: Option<Resident>,
    pub repo: PathBuf,
    pub project: String,
    log: PathBuf,
    dir: tempfile::TempDir,
}

const TOPIC: &str = "git:forge:push:refs/heads/topic";

/// A project whose repository is at the host too, with leave to fetch and to push `topic`.
pub fn ready() -> Ready {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let (files, repo) = (home.join("host"), home.join("demo"));
    fs::create_dir_all(files.join("repos/acme")).unwrap();
    git_repo(&repo);
    git(&repo, &["checkout", "-q", "-B", "main"]);
    let bare = files.join("repos/acme/demo.git");
    git(
        &files,
        &[
            "clone",
            "-q",
            "--bare",
            repo.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    git(&bare, &["config", "http.receivepack", "true"]);
    let server = Command::new("python3")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/exec/git_host.py"))
        .args([&files.join("repos"), Path::new(GIT_KEY), &files])
        .spawn()
        .unwrap();
    let host = GitHost { server, files };
    wait_for("the Git host", || host.files.join("port").exists());
    let port = fs::read_to_string(host.files.join("port")).unwrap();
    let remote = format!("https://127.0.0.1:{port}/acme/demo.git");
    git(&repo, &["remote", "add", "origin", &remote]);

    let project = add(home, &repo);
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    wait_for("the first daemon to go", || daemon_gone(home));
    let config = format!(
        "[[credentials]]\nname = \"forge\"\nkind = \"git\"\nurl = \"http://127.0.0.1:{port}\"\nauth = \"env://GIT_KEY\"\n"
    );
    fs::write(home.join("space/config.toml"), config).unwrap();
    let log = home.join("turns.log");
    let mut all = Ready {
        host,
        up: None,
        repo,
        project,
        log,
        dir,
    };
    all.up = Some(all.start());
    all.may(&["git:forge:fetch", TOPIC]);
    all
}

impl Ready {
    pub fn home(&self) -> &Path {
        self.dir.path()
    }

    fn start(&self) -> Resident {
        let out = command(self.home(), "hang", &["daemon", "start"])
            .env("FAKE_TURNS_LOG", &self.log)
            .env("GIT_KEY", GIT_KEY)
            .env("SEI_TEST_LOOPBACK", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        Resident(self.home().to_owned())
    }

    fn may(&self, grants: &[&str]) {
        let mut args = vec!["project", "outbound", &self.project];
        args.extend(grants.iter().flat_map(|grant| ["--allow", grant]));
        if grants.is_empty() {
            args.push("--clear");
        }
        let out = sei(self.home(), "hang", &args);
        assert!(out.status.success(), "{}", text(&out.stderr));
    }

    fn prompt(commands: &[&[&str]]) -> String {
        let wanted: Vec<Value> = commands.iter().map(|args| json!({ "git": args })).collect();
        format!("fake:web {}", json!(wanted))
    }

    /// Have the harness run these Git commands in one turn: how each ended, and what it said.
    fn run(&self, commands: &[&[&str]]) -> Vec<(i64, String)> {
        let args = ["exec", "--project", &self.project];
        turn(
            self.home(),
            &[&args[..], &[&Self::prompt(commands)]].concat(),
        );
        self.told()
    }

    fn told(&self) -> Vec<(i64, String)> {
        let told = fs::read(self.log.with_extension("log.web")).unwrap();
        let told: Value = serde_json::from_slice(&told).unwrap();
        assert!(!told.to_string().contains("synth-"), "{told}");
        let answers = told["answers"].as_array().unwrap().iter();
        answers
            .map(|one| {
                let said = one["body"].as_str().unwrap();
                // Git breaks the lines of what a host says.
                let said = said.replace("\nremote: ", " ").replace('\n', " ");
                (one["status"].as_i64().unwrap(), said)
            })
            .collect()
    }

    pub fn push(&self, to: &str) -> (i64, String) {
        self.run(&[&["push", "origin", &format!("HEAD:{to}")]])
            .remove(0)
    }

    fn open(&self) -> Vec<Value> {
        let out = sei(self.home(), "hang", &["outbound", "list"]);
        let shown: Value = serde_json::from_slice(&out.stdout).unwrap();
        shown["outbound"].as_array().unwrap().clone()
    }

    fn settle(&self, id: &str, how: &str) -> (i32, String) {
        let out = sei(self.home(), "hang", &["outbound", "settle", id, how]);
        (
            out.status.code().unwrap(),
            text(&out.stdout) + &text(&out.stderr),
        )
    }

    /// Everything that was ever to be sent: where, and what became of it.
    pub fn effects(&self) -> Vec<(String, String)> {
        let db = rusqlite::Connection::open(self.home().join("space/sei.db")).unwrap();
        let mut query = db
            .prepare("SELECT action,state FROM effect_receipts ORDER BY rowid")
            .unwrap();
        let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        rows.map(Result::unwrap).collect()
    }
}

#[test]
fn git_fetches_and_pushes_its_own_repository_and_only_what_was_allowed() {
    let all = ready();
    let (host, repo) = (&all.host, &all.repo);
    let settings = fs::read(repo.join(".git/config")).unwrap();
    // Large enough that Git sends it in pieces, and asks first whether it may.
    let noise: Vec<u8> = (0..700_000u32)
        .flat_map(|n| n.wrapping_mul(2_654_435_761).to_le_bytes())
        .collect();
    fs::write(repo.join("noise.bin"), noise).unwrap();
    git(repo, &["add", "."]);
    let first = commit(repo, "one");
    let done = all.run(&[
        &["fetch", "origin"],
        &["push", "origin", "HEAD:refs/heads/topic"],
        &["ls-remote", "origin", "refs/heads/topic"],
    ]);
    assert!(done.iter().all(|(code, _)| *code == 0), "{done:?}");
    assert!(done[2].1.contains(&first), "{done:?}");
    assert_eq!(host.at("topic"), Some(first.clone()));
    assert_eq!(all.effects(), [(TOPIC.to_owned(), "sent".to_owned())]);
    assert!(!host.asked().contains("stranger"), "{}", host.asked());
    assert_eq!(fs::read(repo.join(".git/config")).unwrap(), settings);

    let second = commit(repo, "two");
    let tree = git(repo, &["rev-parse", "HEAD^{tree}"]);
    let beside = git(repo, &["commit-tree", &tree, "-m", "beside"]);
    // Locally it can be made to look as if it went on from there.
    git(repo, &["replace", "--graft", &beside, &first]);
    let before = host.asked().lines().count();
    let refused: [(&[&str], &str); 6] = [
        (&["push", "origin", ":refs/heads/topic"], "may not delete"),
        (
            &[
                "push",
                "-f",
                "origin",
                &format!("{beside}:refs/heads/topic"),
            ],
            "would drop commits",
        ),
        (
            &[
                "push",
                "origin",
                "HEAD:refs/heads/topic",
                "HEAD:refs/heads/more",
            ],
            "one branch at a time",
        ),
        (
            &[
                "push",
                &format!(
                    "https://127.0.0.1:{}/acme/other.git",
                    fs::read_to_string(host.files.join("port")).unwrap()
                ),
                "HEAD:refs/heads/topic",
            ],
            "its own repository",
        ),
        (
            &[
                "fetch",
                &format!(
                    "https://127.0.0.1:{}/acme/demo.git/../other.git",
                    fs::read_to_string(host.files.join("port")).unwrap()
                ),
            ],
            "its own repository",
        ),
        (
            &[
                "push",
                "ssh://somebody@127.0.0.1/acme/demo.git",
                "HEAD:refs/heads/topic",
            ],
            "use the https:// address",
        ),
    ];
    let commands: Vec<&[&str]> = refused.iter().map(|(command, _)| *command).collect();
    for ((command, why), (code, said)) in refused.iter().zip(all.run(&commands)) {
        assert_ne!(code, 0, "{command:?}");
        assert!(said.contains(why), "{command:?}: {said}");
    }
    assert_eq!(host.pushes(), 1, "{}", host.asked());
    assert!(
        host.asked()
            .lines()
            .skip(before)
            .all(|line| line.starts_with("GET /acme/demo.git/info/refs"))
    );

    // Nothing is left of a permission that was taken back.
    all.may(&["git:forge:fetch"]);
    let (code, said) = all.push("refs/heads/topic");
    assert!(code != 0 && said.contains("GATE_REQUIRED"), "{said}");
    all.may(&[TOPIC]);
    let done = all.run(&[
        &["fetch", "origin"],
        &["push", "origin", "HEAD:refs/heads/topic"],
    ]);
    assert!(
        done[0].0 != 0 && done[0].1.contains("SCOPE_FORBIDDEN"),
        "{done:?}"
    );
    assert_eq!((done[1].0, host.at("topic")), (0, Some(second)), "{done:?}");
}

#[test]
fn a_push_nobody_allowed_waits_for_a_person_and_an_approval_is_good_for_one() {
    let all = ready();
    let (home, host, repo) = (all.home(), &all.host, &all.repo);
    let main = host.at("main");
    let one = commit(repo, "one");
    // An approval is for the Session that asked.
    let args = ["exec", "--project", &all.project];
    let session = turn(
        home,
        &[&args[..], &[&Ready::prompt(&[&["status"]])]].concat(),
    );
    let push = |to: &str| {
        let prompt = Ready::prompt(&[&["push", "origin", &format!("HEAD:{to}")]]);
        let (code, said, _) = go_on(home, &all.log, &session, &prompt, &[]);
        assert_eq!(code, 0, "{said}");
        all.told().remove(0)
    };
    let gate_of = |said: &str| {
        let at = said
            .find("sei gate approve gat_")
            .unwrap_or_else(|| panic!("{said}"));
        said[at + 17..].split('`').next().unwrap().to_owned()
    };
    let (code, said) = push("refs/heads/main");
    assert!(code != 0 && said.contains("GATE_REQUIRED"), "{said}");
    let gate = gate_of(&said);
    assert_eq!(
        gate_of(&push("refs/heads/main").1),
        gate,
        "it is asked for once"
    );
    assert_eq!((host.pushes(), host.at("main")), (0, main.clone()));
    let shown = sei(home, "hang", &["gate", "list", "--pending", "--json"]);
    let shown = text(&shown.stdout);
    for part in [&one[..], "refs/heads/main", "/acme/demo.git"] {
        assert!(shown.contains(part), "{shown}");
    }

    let out = sei(home, "hang", &["gate", "approve", &gate]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    // It is not for anything else, and not for anybody else.
    let (code, said) = all.push("refs/heads/main");
    assert!(code != 0 && gate_of(&said) != gate, "{said}");
    let (code, said) = push("refs/heads/more");
    assert!(code != 0 && gate_of(&said) != gate, "{said}");
    assert_eq!(push("refs/heads/main").0, 0);
    assert_eq!(host.at("main"), Some(one));
    // Not even for the very same push again, after somebody took it back at the host.
    let bare = host.files.join("repos/acme/demo.git");
    git(&bare, &["update-ref", "refs/heads/main", &main.unwrap()]);
    let (code, said) = push("refs/heads/main");
    assert!(code != 0 && gate_of(&said) != gate, "{said}");

    let two = commit(repo, "two");
    let (code, said) = push("refs/heads/main");
    assert!(code != 0, "{said}");
    let next = gate_of(&said);
    assert_ne!(next, gate);
    let out = sei(home, "hang", &["gate", "deny", &next, "--reason", "no"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let (code, said) = push("refs/heads/main");
    assert!(code != 0 && said.contains("a person refused it"), "{said}");
    assert_ne!(host.at("main"), Some(two));
    assert_eq!(host.pushes(), 1);
}

#[test]
fn a_push_whose_answer_was_lost_is_looked_up_and_never_made_again() {
    let all = ready();
    let (host, repo) = (&all.host, &all.repo);
    let one = commit(repo, "one");
    host.set("lose");
    let (code, said) = all.push("refs/heads/topic");
    assert!(code != 0 && said.contains("the push arrived"), "{said}");
    assert_eq!((host.at("topic"), host.pushes()), (Some(one.clone()), 1));
    assert!(all.open().is_empty());

    // This one never got there, and nobody can tell that from its being on its way.
    let two = commit(repo, "two");
    host.set("drop");
    let (code, said) = all.push("refs/heads/topic");
    assert!(code != 0 && said.contains("not known whether"), "{said}");
    let open = all.open();
    assert_eq!(
        (open.len(), &open[0]["state"]),
        (1, &json!("unknown")),
        "{open:?}"
    );
    let (code, said) = all.push("refs/heads/topic");
    assert!(code != 0 && said.contains("not known yet"), "{said}");
    assert_eq!((host.at("topic"), host.pushes()), (Some(one), 2));
    let id = open[0]["operation_id"].as_str().unwrap();
    let agent = command(all.home(), "hang", &["outbound", "settle", id, "--failed"])
        .env("CLAUDECODE", "1")
        .output()
        .unwrap();
    assert_eq!(agent.status.code(), Some(3));
    let (code, said) = all.settle(id, "--failed");
    assert!(code == 0 && said.contains("failed"), "{said}");
    assert_eq!(all.push("refs/heads/topic").0, 0);
    assert_eq!((host.at("topic"), host.pushes()), (Some(two), 3));

    // What the host can tell counts more than what somebody thinks.
    let three = commit(repo, "three");
    host.set("drop");
    assert_ne!(all.push("refs/heads/topic").0, 0);
    let open = all.open();
    git(
        &host.files.join("repos/acme/demo.git"),
        &[
            "fetch",
            "-q",
            repo.to_str().unwrap(),
            "+HEAD:refs/heads/topic",
        ],
    );
    let (code, said) = all.settle(open[0]["operation_id"].as_str().unwrap(), "--failed");
    assert!(
        code == 0 && said.contains("\"sent\"") && said.contains(&three),
        "{said}"
    );
    assert!(all.open().is_empty());
}

#[test]
fn a_push_under_way_when_the_daemon_dies_is_looked_up_by_the_next_one() {
    let mut all = ready();
    let one = commit(&all.repo, "one");
    all.host.set("hold");
    let args = ["exec", "--project", &all.project, "--no-wait"];
    let prompt = Ready::prompt(&[&["push", "origin", "HEAD:refs/heads/topic"]]);
    let out = sei(all.home(), "hang", &[&args[..], &PASS, &[&prompt]].concat());
    assert!(out.status.success(), "{}", text(&out.stderr));
    wait_for("the push", || all.host.pushes() == 1);
    let codex = codexes(&all.log)[0];
    let ps = Command::new("ps")
        .args(["-o", "ppid=", "-p", &codex.to_string()])
        .output()
        .unwrap();
    kill_daemon(text(&ps.stdout).trim().parse().unwrap());
    std::mem::forget(all.up.take());
    all.host.set("go");
    wait_for("the host to have it", || {
        all.host.at("topic") == Some(one.clone())
    });
    all.up = Some(all.start());
    wait_for("it to be looked up", || {
        all.effects() == [(TOPIC.to_owned(), "sent".to_owned())]
    });
    assert_eq!(all.host.pushes(), 1);
}
