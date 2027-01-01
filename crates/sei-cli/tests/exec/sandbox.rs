//! Workspaces that nothing gets out of, held by what this system has for that.
use super::proxy::{outbound, ready, start};
use super::remote::{paired, there};
use super::tasks::create;
use super::terminal::{Used, open};
use super::*;
use serde_json::{Value, json};

// Under this name, so that whatever leaves sandboxes out leaves these out too.
#[path = "engines.rs"]
mod engines;
#[path = "guarded.rs"]
mod guarded;
#[path = "managed.rs"]
mod managed;
#[path = "plugged.rs"]
mod plugged;
#[path = "requested.rs"]
mod requested;
#[path = "workers.rs"]
mod workers;

fn done(dir: &Path, args: &[&str]) -> Value {
    let out = sei(dir, "hang", args);
    assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap_or_default()
}

/// What a command that must not work says about it.
fn refused(dir: &Path, args: &[&str]) -> String {
    let out = sei(dir, "hang", args);
    assert!(!out.status.success(), "{args:?}: {}", text(&out.stdout));
    text(&out.stderr)
}

/// A sandbox workspace and where its files are.
fn sandbox(dir: &Path, project: &str) -> (String, PathBuf) {
    let made = done(dir, &["workspace", "new", project, "--checkout", "sandbox"]);
    let one = |name: &str| made["workspace"][name].as_str().unwrap().to_owned();
    (one("workspace_id"), one("root_path").into())
}

/// Have `harness` run these inside, and return what came of each, and what it was given.
fn inside(dir: &Path, at: &(String, PathBuf), harness: &str, wanted: &Value) -> (String, Value) {
    let prompt = format!("fake:web {wanted}");
    let mut new = vec!["exec", "--workspace", &at.0, "--harness", harness, &prompt];
    if ["pi", "opencode"].contains(&harness) {
        new.extend(["--model", "m1"]);
    }
    // Another turn of a Session, when that is given in place of a harness.
    let more = ["-p", "-r", harness, &prompt];
    let args = if harness.starts_with("ses_") {
        &more[..]
    } else {
        &new
    };
    let session = done(dir, args)["session"]["session_id"].clone();
    let home = at.1.ancestors().nth(2).unwrap().join("home");
    let said = fs::read(home.join("turns.log.web")).unwrap();
    (
        session.as_str().unwrap_or(harness).to_owned(),
        serde_json::from_slice(&said).unwrap(),
    )
}

fn sh(command: impl Into<String>) -> Value {
    json!({ "sh": command.into() })
}

/// Whoever starts Sei may have a file open that everything it starts gets too.
#[cfg(target_os = "linux")]
fn left_open() {
    let file = fs::File::open("/etc/hostname").unwrap();
    nix::fcntl::fcntl(&file, nix::fcntl::FcntlArg::F_DUPFD(900)).unwrap();
}

#[test]
fn sandbox_member_and_unknown_never_mount_host_cli_oauth_dirs_and_route_via_proxy() {
    #[cfg(target_os = "linux")]
    left_open();
    let (dir, project, _log, service, _up) = ready();
    let home = &dir.path().canonicalize().unwrap();
    for (name, value) in [("user.name", "t"), ("user.email", "t@t")] {
        let mut git = Command::new("git");
        git.arg("-C").arg(home.join("demo"));
        assert!(
            git.args(["config", name, value])
                .status()
                .unwrap()
                .success()
        );
    }
    let mine = [
        "codex/auth.json",
        ".codex/auth.json",
        "claude/.credentials.json",
        ".claude/.credentials.json",
        "pi/auth.json",
        ".ssh/id_ed25519",
        ".netrc",
        "demo/.env",
    ];
    for file in mine {
        fs::create_dir_all(home.join(file).parent().unwrap()).unwrap();
        fs::write(home.join(file), "synth-mine").unwrap();
    }
    // Something else of this user, with a secret in its environment.
    let mut other = Command::new("python3")
        .args(["-c", "import time; time.sleep(120)"])
        .env("OTHER", "synth-other")
        .spawn()
        .unwrap();
    let pid = other.id().to_string();
    wait_for("the other program to be there", || {
        environment_of(&pid).contains("synth-other")
    });
    let spy = format!(
        "python3 -c 'import ctypes, sys\n\
         if sys.platform == \"linux\": print(open(\"/proc/{pid}/environ\").read()); sys.exit()\n\
         mib, size = (ctypes.c_int * 3)(1, 49, {pid}), ctypes.c_size_t(1 << 20)\n\
         got = ctypes.create_string_buffer(size.value)\n\
         failed = ctypes.CDLL(None).sysctl(mib, 3, got, ctypes.byref(size), None, 0)\n\
         print(got.raw[:size.value]); sys.exit(failed != 0)'"
    );
    // The same way does tell it out here.
    let out = Command::new("sh").args(["-c", &spy]).output().unwrap();
    assert!(text(&out.stdout).contains("synth-other"), "{out:?}");

    // Ways out that belong to no network: to the machine that this one may be a guest of, and to
    // sockets that nobody sees being opened. Both are there outside.
    let guest = "python3 -c 'import socket; socket.socket(40, socket.SOCK_STREAM)'";
    let ring = "python3 -c 'import ctypes, sys; c = ctypes.CDLL(None, use_errno=True); \
                c.syscall(425, 1, None); sys.exit(ctypes.get_errno() == 38)'";
    // What the one that runs this has open: Python passes nothing on to its commands.
    let left = "test -e /proc/$PPID/fd/900";
    let mut hidden = match cfg!(target_os = "linux") {
        true => vec![guest, ring, left],
        false => vec![],
    };
    // Under WSL, unless that is switched off: the drives and the programs of Windows.
    if Path::new("/mnt/c/Windows").exists() {
        hidden.push("ls /mnt/c/Windows");
        hidden.push(
            "for s in /run/WSL/*_interop; do \
             WSL_INTEROP=$s /mnt/c/Windows/System32/cmd.exe /c ver && exit 0; done; exit 1",
        );
    }
    for command in &hidden {
        let out = Command::new("sh").args(["-c", command]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    // `mv` would copy it and empty the old one, which may be done.
    let swap = |dir: &str| {
        format!("python3 -c 'import os; os.rename({dir}, os.environ[\"TMPDIR\"] + \"/moved\")'")
    };
    for (harness, path, sent) in [
        ("codex", "/responses", "/v1/responses"),
        ("claude", "/v1/messages", "/v1/messages"),
        ("pi", "/v1/messages", "/v1/messages"),
        ("opencode", "/responses", "/v1/responses"),
    ] {
        let at = sandbox(home, &project);
        let space = home.join("space");
        let mirror = space.join("mirrors").join(format!("{project}.git"));
        let outside = at.1.ancestors().nth(2).unwrap().join("outside");
        let mut wanted = vec![
            // What works there.
            json!({ "at": "llm", "path": path, "model": "m1" }),
            sh("git log --format=%s | grep -x init"),
            sh("echo one > made.txt && git add made.txt && git commit -qm made && rm -f hello.txt"),
            sh("echo two > \"$TMPDIR/two\" && echo three > \"$HOME/three\""),
        ];
        let works = wanted.len();
        // What does not.
        wanted.extend(mine.map(|file| sh(format!("cat {}", home.join(file).display()))));
        for command in [
            // Linux shows the empty directories above what is mounted, and nothing that is in them.
            format!(
                "ls -a {} | grep -E 'demo|ssh|netrc|codex|claude'",
                home.display()
            ),
            format!("cat {}", space.join("sei.db").display()),
            format!("cat {}", space.join("config.toml").display()),
            format!("cat {}", outside.display()),
            format!("cat {}", home.join("demo/.git/HEAD").display()),
            format!("echo x > {}", home.join("demo/broken").display()),
            "echo x > /broken".into(),
            format!("echo x > {}", mirror.join("objects/broken").display()),
            format!("echo x > {}", outside.with_file_name("broken").display()),
            format!("kill -0 {pid}"),
            // Nothing can take the place of what Sei looks into later.
            swap("os.environ[\"HOME\"]"),
            swap("\"../demo\""),
            spy.clone(),
            // The service itself, without Sei in between.
            format!(
                "python3 -c 'import socket; \
                 socket.create_connection((\"127.0.0.1\", {}), 5)'",
                service.port
            ),
        ] {
            wanted.push(sh(command));
        }
        wanted.extend(hidden.iter().map(|command| sh(*command)));
        // These would have Git run a program for whoever looks at the workspace from outside.
        for name in [
            "core.fsmonitor",
            "core.pager",
            "core.hooksPath",
            "diff.external",
        ] {
            let trap = format!("touch {}; false", home.join("trapped").display());
            wanted.push(json!({ "git": ["config", name, trap] }));
        }
        let before = service.requests().len();
        let (_, said) = inside(home, &at, harness, &json!(wanted));
        let answers = said["answers"].as_array().unwrap();
        assert_eq!(answers.len(), wanted.len());
        assert_eq!(answers[0]["status"], 200, "{harness}: {}", answers[0]);
        let traps = wanted.len() - 4;
        for (n, (wanted, answer)) in wanted.iter().zip(answers).enumerate().skip(1) {
            let ran = answer["status"] == 0;
            let may = n < works || n >= traps;
            assert_eq!(ran, may, "{harness}: {wanted}: {answer}");
            let body = answer["body"].as_str().unwrap();
            assert!(!body.contains("synth-"), "{harness}: {wanted}: {body}");
        }
        let got = &service.requests()[before..];
        assert_eq!(got.len(), 1, "only the one through Sei: {got:?}");
        assert!(got[0].starts_with(&format!("POST {sent} HTTP")), "{got:?}");

        // It was given nothing but what it runs with.
        let given = said["environment"].as_object().unwrap();
        let own = at.1.ancestors().nth(2).unwrap();
        assert_eq!(given["HOME"], json!(own.join("home")));
        assert_eq!(given["TMPDIR"], json!(own.join("tmp")));
        let all = said["environment"].to_string();
        for secret in ["synth-", "sk-must-not", "SEI_PROXY", "FAKE_CODEX"] {
            assert!(!all.contains(secret), "{harness}: {all}");
        }
        // Sei looks at the repository itself, and none of its traps goes off.
        let lost = refused(home, &["workspace", "archive", &at.0]);
        assert!(lost.contains("made"), "{lost}");
        assert!(!home.join("trapped").exists());
    }
    assert!(!home.join("demo/made.txt").exists());
    other.kill().unwrap();
    other.wait().unwrap();
}

#[test]
fn sandbox_starts_nothing_that_would_need_what_is_outside() {
    let (dir, project, _log, service, _up) = ready();
    let home = dir.path();
    let at = sandbox(home, &project);
    let exec = |more: &[&str]| {
        let args = [&["exec", "--workspace", &at.0][..], more, &["fake:edit"]].concat();
        let said = refused(home, &args);
        assert!(!at.1.join("hello.txt").exists(), "{more:?}");
        said
    };
    let said = exec(&["--pass-env", "FAKE_CODEX"]);
    assert!(said.contains("--pass-env"), "{said}");
    // Without a credential in Sei there is no login to fall back on.
    assert_eq!(outbound(home, &project, &["llm:claude-work:m1"]).0, 0);
    let said = exec(&["--harness", "codex"]);
    assert!(said.contains("sei project outbound"), "{said}");
    assert_eq!(service.requests(), [""; 0]);

    let (session, _) = inside(home, &at, "claude", &json!([sh("echo x > left.txt")]));
    let said = refused(
        home,
        &["session", "fork", &session, "--at-seq", "1", "--code"],
    );
    assert!(said.contains("sandbox"), "{said}");
    let said = refused(home, &["attach", &session, "--ui", "tui"]);
    assert!(said.contains("sandbox"), "{said}");

    // A person can look at it, and what they start there stays there too.
    let shown = done(home, &["workspace", "sandbox", &at.0]);
    assert!(shown["writes"].to_string().contains("work/demo"), "{shown}");
    let ordinary = done(home, &["workspace", "new", &project]);
    let ordinary = ordinary["workspace"]["workspace_id"].as_str().unwrap();
    let said = refused(home, &["workspace", "sandbox", ordinary]);
    assert!(said.contains("not a sandbox"), "{said}");

    let terminal = open(home, &at.0, &[]);
    let mut used = Used::at(home, &terminal);
    used.types("ls ../../home >/dev/null; echo own=$?");
    assert_eq!(used.number("own"), 0);
    used.types("cat ../../../../../sei.db; echo space=$?");
    assert_ne!(used.number("space"), 0);
    used.types("echo $SEI_CLI_RUN-$FAKE_CODEX.");
    used.sees("terminal-.");
    drop(used);
    done(home, &["terminal", "close", &terminal]);

    // Without the proof that it holds, nothing starts in it, and it is not run elsewhere.
    let whole = at.1.ancestors().nth(2).unwrap();
    fs::rename(whole.join("outside"), whole.join("kept")).unwrap();
    exec(&["--harness", "claude"]);
    assert!(
        !sei(home, "hang", &["workspace", "sandbox", &at.0])
            .status
            .success()
    );
    fs::rename(whole.join("kept"), whole.join("outside")).unwrap();
    // One that cannot be made leaves nothing.
    let more = ["--checkout", "sandbox", "--base", "nowhere"];
    refused(home, &[&["workspace", "new", &project][..], &more].concat());
    let all = whole.parent().unwrap();
    assert_eq!(fs::read_dir(all).unwrap().count(), 1);

    // Gone with everything of it, once a person says so.
    assert!(refused(home, &["workspace", "archive", &at.0]).contains("left.txt"));
    assert!(whole.exists());
    done(home, &["workspace", "archive", &at.0, "--force"]);
    assert!(!whole.exists());
    assert!(!home.join(format!("space/mirrors/{project}.git")).exists());
    assert!(home.join("demo/.git/HEAD").exists());
}

#[test]
fn sandbox_does_not_reach_the_files_of_bots() {
    let (dir, project, _log, _service, _up) = ready();
    let home = dir.path();
    let at = sandbox(home, &project);
    let made = sei(home, "hang", &["bot", "files", "folder"]);
    let folder = PathBuf::from(text(&made.stdout).lines().next().unwrap());
    let rules = folder.join("shared/style.md");
    fs::create_dir_all(folder.join("shared")).unwrap();
    fs::write(&rules, "Mine.\n").unwrap();
    let try_it = format!("echo theirs > {}", rules.display());
    let add = format!("echo theirs > {}", rules.with_file_name("new.md").display());
    let (_, came) = inside(
        home,
        &at,
        "claude",
        &json!([sh(try_it), sh(add), sh("echo x > own.txt")]),
    );
    let came = &came["answers"];
    assert_eq!(came[2]["status"], 0, "{came}");
    assert!(came[0]["status"] != 0 && came[1]["status"] != 0, "{came}");
    assert_eq!(fs::read_to_string(&rules).unwrap(), "Mine.\n");
    assert!(!rules.with_file_name("new.md").exists());
}

/// What a device may prompt cannot reach further than the device itself.
#[test]
fn sandbox_lets_a_device_of_one_project_have_something_run_and_nothing_else_does() {
    let (dir, project, _log, _service, _up) = ready();
    let home = dir.path();
    let at = sandbox(home, &project);
    let (session, _) = inside(home, &at, "claude", &json!([sh("true")]));
    let exec = [
        "exec",
        "--project",
        &project,
        "--harness",
        "claude",
        "fake:edit",
    ];
    let open = done(home, &exec)["session"]["session_id"].clone();
    let open = open.as_str().unwrap();
    fs::remove_file(home.join("demo/hello.txt")).unwrap();
    let (device, id) = paired(home, "limited", &["--scope", &project]);
    let send = |to: &str| there(device.path(), &["session", "send", to, "fake:edit far"]);

    let (code, _, said) = send(open);
    assert!(code == 3 && said.contains("confined"), "{code} {said}");
    // A worktree of Sei's own is no sandbox either.
    let tree = ["workspace", "new", &project, "--checkout", "worktree"];
    let tree = done(home, &tree);
    let tree = tree["workspace"]["workspace_id"].as_str().unwrap();
    let exec = [
        "exec",
        "--workspace",
        tree,
        "--harness",
        "claude",
        "fake:edit",
    ];
    let managed = done(home, &exec)["session"]["session_id"].clone();
    let (code, _, said) = send(managed.as_str().unwrap());
    assert!(code == 3 && said.contains("confined"), "{code} {said}");
    let (code, _, said) = send(&session);
    assert_eq!(code, 0, "{said}");
    wait_for("the prompt from there to run", || {
        at.1.join("hello.txt").exists()
    });
    assert!(!home.join("demo/hello.txt").exists());
    // What the harness runs in is confined. A shell of its own is still for the whole Space.
    let shell = ["terminal", "open", &at.0, "--detach"];
    assert_eq!(there(device.path(), &shell).0, 3);

    wait_for("that turn to end", || !live(home, &session));
    done(home, &["device", "revoke", &id]);
    assert_ne!(send(&session).0, 0);
    assert!(waiting(home, &session).is_empty());
}

#[test]
fn sandbox_runs_checks_and_takes_code_back_inside_and_leaves_nothing_behind() {
    let (dir, project, _log, _service, up) = ready();
    let home = dir.path();
    fs::write(home.join("mine"), "synth-mine").unwrap();
    let at = sandbox(home, &project);
    let own = at.1.ancestors().nth(2).unwrap().join("home");
    let list = || done(home, &["checkpoint", "list", &at.0]);

    let first = json!([sh("echo one > code.txt; ln -s ../../.. up")]);
    let (session, _) = inside(home, &at, "codex", &first);
    let points = list();
    let one = points.as_array().unwrap().last().unwrap()["id"].clone();
    // It leaves its group, its session and its parent.
    let stray = "python3 -c 'import os, time\n\
         if os.fork() or os.setsid() and os.fork(): os._exit(0)\n\
         while open(os.environ[\"HOME\"] + \"/alive\", \"a\").write(\"x\"): time.sleep(0.05)' \
         >/dev/null 2>&1";
    let change = "echo two > code.txt; echo new > new.txt; rm up; mkdir up; echo x > up/x";
    inside(home, &at, &session, &json!([sh(stray), sh(change)]));
    let size = || fs::metadata(own.join("alive")).map_or(0, |file| file.len());
    wait_for("the stray to run", || size() > 2);

    let back = done(home, &["checkpoint", "rollback", one.as_str().unwrap()]);
    assert!(back.to_string().contains("in_place"), "{back}");
    assert_eq!(fs::read_to_string(at.1.join("code.txt")).unwrap(), "one\n");
    assert!(!at.1.join("new.txt").exists());
    assert!(at.1.join("up").is_symlink());

    // A check that reads what is outside fails there, whoever wrote it.
    for (check, passes) in [
        ("test -w . && grep one code.txt".to_owned(), true),
        (format!("cat {}", home.join("mine").display()), false),
    ] {
        let args = [
            "exec",
            "--workspace",
            &at.0,
            "--verify",
            &check,
            "fake:edit",
        ];
        let out = sei(home, "hang", &args);
        let said = text(&out.stdout) + &text(&out.stderr);
        assert_eq!(out.status.success(), passes, "{check}: {said}");
        assert!(!said.contains("synth-"), "{said}");
    }

    // Those were other Sessions, and their work is not taken away.
    let said = refused(home, &["checkpoint", "rollback", one.as_str().unwrap()]);
    assert!(said.contains("nothing was changed here"), "{said}");
    assert!(at.1.join("hello.txt").exists());

    drop(up);
    wait_for("the stray to end", || {
        let before = size();
        std::thread::sleep(Duration::from_millis(1500));
        size() == before
    });
}

/// These two run what they like without asking, which is why they are here and nowhere else.
#[test]
fn sandbox_lets_pi_and_opencode_use_their_own_tools_unattended() {
    let (dir, project, _log, service, _up) = ready();
    let home = dir.path();
    let at = sandbox(home, &project);
    let plain = done(home, &["workspace", "new", &project])["workspace"]["workspace_id"].clone();
    let plain = plain.as_str().unwrap();
    let ask = json!({ "at": "llm", "path": "/responses", "model": "m1" });
    // With what the user shares, which it cannot change.
    let shared = home.join("shared").display().to_string();
    let edit = sh(format!("from-config > made.txt; : > {shared}/more"));
    for harness in ["pi", "opencode"] {
        let refuse = |more: &[&str]| {
            let args = [&["exec", "--harness", harness][..], more, &["fake:web []"]].concat();
            refused(home, &args)
        };
        let before = sei(home, "hang", &["agents"]).stdout;
        for place in [["--project", &project], ["--workspace", plain]] {
            let said = refuse(&[&place[..], &["--model", "m1"]].concat());
            assert!(said.contains("sandbox"), "{said}");
        }
        assert_eq!(
            sei(home, "hang", &["agents"]).stdout,
            before,
            "nothing is recorded"
        );
        let said = refuse(&["--workspace", &at.0]);
        assert!(said.contains("--model"), "{said}");

        let (session, _) = inside(home, &at, harness, &json!([edit]));
        assert_eq!(fs::read_to_string(at.1.join("made.txt")).unwrap(), "made\n");
        fs::remove_file(at.1.join("made.txt")).unwrap();
        // What was tried there first is gone.
        let left = fs::read_dir(home.join("space/run/tmp")).unwrap().flatten();
        let left: Vec<_> = left.map(|one| one.file_name()).collect();
        assert!(
            !left
                .iter()
                .any(|name| name.to_string_lossy().starts_with("check-")),
            "{left:?}"
        );
        // A picture goes there as it does to the others.
        let shot = home.join("shot.png");
        fs::write(&shot, crate::attachments::png()).unwrap();
        let shot = shot.display().to_string();
        done(
            home,
            &["-p", "-r", &session, "--attach", &shot, "fake:web []"],
        );
        let sent = at.1.ancestors().nth(2).unwrap().join("home/turns.log.sent");
        let sent = fs::read_to_string(sent).unwrap();
        assert!(sent.contains("image:data:image/png;base64,iVBOR"), "{sent}");
        // The next turn is in the same thread of the harness, and has the same rights.
        inside(home, &at, &session, &json!([edit]));
        fs::remove_file(at.1.join("made.txt")).unwrap();
        let bg = [
            "--bg",
            "--workspace",
            &at.0,
            "--harness",
            harness,
            "--model",
            "m1",
        ];
        done(
            home,
            &[&bg[..], &[&format!("fake:web {}", json!([edit]))]].concat(),
        );
        wait_for("the turn in the background", || {
            at.1.join("made.txt").exists()
        });
        fs::remove_file(at.1.join("made.txt")).unwrap();
    }
    assert_eq!(service.requests(), [""; 0]);
    assert!(!home.join("shared/more").exists());

    // OpenCode takes a model of its own choice without a word.
    let open = [
        "exec",
        "--workspace",
        &at.0,
        "--harness",
        "opencode",
        "--model",
    ];
    let with = |model: &str| refused(home, &[&open[..], &[model, "fake:web []"]].concat());
    let said = with("unknown");
    assert!(said.contains("does not take the model"), "{said}");
    let said = with("old");
    assert!(said.contains("older than"), "{said}");
    let pi = [
        "exec",
        "--workspace",
        &at.0,
        "--harness",
        "pi",
        "--model",
        "swapped",
    ];
    let said = refused(home, &[&pi[..], &["fake:web []"]].concat());
    assert!(said.contains("other tools"), "{said}");
    // Sei does not write files for a Pi that has tools of its own.
    refused(home, &[&pi[..6], &["m1", "fake:forged"]].concat());
    assert!(!at.1.join("once.txt").exists());

    // Every request for the model counts, whatever it says about them itself.
    for (requests, status) in [(40, "completed"), (41, "failed")] {
        let prompt = format!("fake:web {}", json!(vec![ask.clone(); requests]));
        let out = sei(home, "hang", &[&open[..], &["m1", &prompt]].concat());
        let said = text(&out.stdout) + &text(&out.stderr);
        assert_eq!(
            out.status.success(),
            status == "completed",
            "{requests}: {said}"
        );
        assert_eq!(
            said.contains("more than 40 times"),
            status == "failed",
            "{said}"
        );
        // Each turn counts for itself, also in the same process.
        if status == "completed" {
            let made: Value = serde_json::from_slice(&out.stdout).unwrap();
            let session = made["session"]["session_id"].as_str().unwrap();
            inside(home, &at, session, &json!(vec![ask.clone(); 39]));
        }
    }
}

#[test]
fn agent_exec_env_reveals_no_secret() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, project, log, _service, _up) = ready();
    let home = dir.path();
    let url = "https://t:synth-login@git.example.invalid/acme/demo.git";
    let mut git = Command::new("git");
    git.arg("-C").arg(home.join("demo"));
    let added = git.args(["remote", "add", "origin", url]).status().unwrap();
    assert!(added.success());

    let look = json!([sh("env"), sh("git remote -v; cat .git/config")]);
    turn(
        home,
        &["exec", "--project", &project, &format!("fake:web {look}")],
    );
    let outside: Value =
        serde_json::from_slice(&fs::read(log.with_extension("log.web")).unwrap()).unwrap();
    let at = sandbox(home, &project);
    let (_, inside) = inside(home, &at, "codex", &look);
    for (said, own_login) in [(outside, true), (inside, false)] {
        let env = said["answers"][0]["body"].as_str().unwrap();
        assert!(env.contains("PATH="), "{env}");
        for secret in ["synth-", "sk-must-not"] {
            assert!(!env.contains(secret), "{env}");
        }
        // What is in the user's own repository is theirs, and stays there.
        let remote = said["answers"][1]["body"].as_str().unwrap();
        assert!(remote.contains("git.example.invalid/acme/demo.git"));
        assert_eq!(remote.contains("synth-login"), own_login, "{remote}");
    }
    let mut files = 0;
    for file in [
        "sei.db",
        "sei.db-wal",
        "sei.db-shm",
        "search.db",
        "config.toml",
    ] {
        let Ok(found) = fs::metadata(home.join("space").join(file)) else {
            continue;
        };
        files += 1;
        if file != "config.toml" {
            assert_eq!(found.permissions().mode() & 0o777, 0o600, "{file}");
        }
    }
    assert!(files >= 3);
}

#[test]
fn a_bot_starts_only_the_one_task_you_named_and_the_rest_when_you_approve() {
    let (dir, project, _log, _service, _up) = ready();
    let home = dir.path();
    let said = |args: &[&str]| {
        let out = sei(home, "hang", args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    let new = ["bot", "create", "builder", "--specialty", "Builds things."];
    said(&[&new[..], &["--projects", &project, "--harness", "codex"]].concat());
    // The Bot's own turn must not take the mode of the work that it suggests.
    let task = |title: &str, mode: &str| json!({ "project": "demo", "title": title, "objective": format!("{title} fake:{mode}") });
    let ask = |words: &str, tasks: Value| {
        let tasks = tasks.to_string().replace("fake:", "\\u0066ake:");
        format!("{words} fake:diary sei_propose_task {tasks}")
    };
    let tasks = || -> Vec<Value> {
        let all = done(home, &["tasks", "board", "--json"]);
        all.as_array().unwrap().clone()
    };
    let of = |title: &str| tasks().into_iter().find(|t| t["title"] == title).unwrap();
    let ended = |title: &str| {
        wait_for("the run to end", || {
            !of(title)["runs"][0]["outcome"].is_null()
        });
        of(title)
    };
    let send = |message: &str| {
        typing(
            command(home, "hang", &["bot", "send", "builder", message]),
            "",
        )
    };

    // Asked for at a terminal, in a project that is named: it starts, in a sandbox.
    let (code, shown) = send(&ask("Do this in demo:", task("one", "edit")));
    assert_eq!(code, 0, "{shown}");
    assert!(
        shown.contains("Noted.") && shown.contains("started  one"),
        "{shown}"
    );
    assert!(shown.contains("sei tasks cancel"), "{shown}");
    let one = ended("one");
    assert_eq!(one["runs"][0]["outcome"], "completed", "{one}");
    assert!(
        !home.join("demo/hello.txt").exists(),
        "it has a copy of its own"
    );
    let made = walk(&home.join("space"));
    assert!(made.iter().any(|file| file.ends_with("hello.txt")));

    // Two at once, or nobody at a terminal: it asks first.
    let (_, shown) = send(&ask(
        "Do these in demo:",
        json!([task("two", "edit"), task("three", "hang")]),
    ));
    assert_eq!(shown.matches("suggested  ").count(), 2, "{shown}");
    let shown = said(&[
        "bot",
        "send",
        "builder",
        &ask("In demo:", task("four", "edit")),
    ]);
    assert!(shown.contains("suggested  four"), "{shown}");
    assert!(
        ["two", "three", "four"]
            .iter()
            .all(|t| of(t)["runs"] == json!([]))
    );

    // Approved, it starts the same way, and the Bot sees what came of it.
    let id = |title: &str| of(title)["id"].as_str().unwrap().to_owned();
    said(&["bot", "proposals", "approve", "builder", &id("two")]);
    assert_eq!(ended("two")["runs"][0]["outcome"], "completed");
    said(&[
        "bot",
        "send",
        "builder",
        "How is it going? fake:diary sei_board {}",
    ]);
    let bots = walk(&home.join("space/bots"));
    let board = bots
        .iter()
        .find(|f| f.ends_with("turns.log.diary"))
        .unwrap();
    let board = fs::read_to_string(board).unwrap();
    assert!(
        board.contains("completed") && board.contains("done"),
        "{board}"
    );

    // Only a run's last words are on the board. The rest it reads where its owner lets it.
    let heard = |of: &Path, message: &str, to: &[&str]| {
        said(&[to, &[message]].concat());
        let all = walk(of);
        let last = all.iter().find(|f| f.ends_with("turns.log.diary"));
        fs::read_to_string(last.unwrap()).unwrap()
    };
    let bots = home.join("space/bots");
    let about = json!({ "task": id("two") });
    let look = format!("Look: fake:diary sei_diary_read {about}");
    let told = heard(&bots, &look, &["bot", "send", "builder"]);
    assert!(told.contains("--read-diary"), "{told}");
    said(&["bot", "set", "builder", "--read-diary", &id("two")]);
    let told = heard(&bots, &look, &["bot", "send", "builder"]);
    assert!(told.contains("two fake:edit"), "{told}");

    // Taken over, it is left alone. Given back, the Bot reads what was said and has it go on.
    let session = of("two")["session_id"].as_str().unwrap().to_owned();
    said(&["session", "takeover", &session]);
    assert!(refused(home, &["tasks", "run", &id("two")]).contains("took"));
    said(&["session", "send", &session, "fake:edit I did the hard part"]);
    wait_for("the turn of the person to be over", || {
        let given = sei(home, "hang", &["session", "hand-back", &session]);
        given.status.success()
    });
    wait_for("the Bot to have it go on", || {
        let runs = of("two")["runs"].clone();
        runs.as_array().unwrap().len() == 2 && !runs[0]["outcome"].is_null()
    });
    assert_eq!(of("two")["runs"][0]["outcome"], "completed");
    let bots = walk(&home.join("space/bots"));
    let woken = bots.iter().find(|f| f.ends_with("turns.log.woken"));
    let woken = fs::read_to_string(woken.unwrap()).unwrap();
    assert!(woken.contains("I did the hard part"), "{woken}");

    // Its agent and that of another Session can tell each other something, once somebody links them.
    let other = of("one")["session_id"].as_str().unwrap().to_owned();
    assert!(said(&["session", "link", &session, &other]).contains(&other));
    let tell = json!({ "session": other, "text": "fake:edit The port is 8080" });
    let tell = tell.to_string().replace("fake:", "\\u0066ake:");
    said(&[
        "session",
        "send",
        &session,
        &format!("fake:diary sei_session_message {tell}"),
    ]);
    wait_for("the message to arrive", || {
        let log = said(&["logs", &other]);
        log.contains("The port is 8080") && log.contains("not from your user")
    });

    // What it may start by itself does not need a terminal, until the model is another one.
    let may = ["bot", "policy", "set", "builder", "--project", &project];
    said(&[&may[..], &["--allow-dispatch", "--max-open", "9"]].concat());
    let shown = said(&[
        "bot",
        "send",
        "builder",
        &ask("Go on:", task("five", "edit")),
    ]);
    assert!(shown.contains("started  five"), "{shown}");
    ended("five");
    said(&[
        "bot",
        "set",
        "builder",
        "--harness",
        "codex",
        "--model",
        "m2",
    ]);
    let shown = said(&[
        "bot",
        "send",
        "builder",
        &ask("Go on:", task("six", "edit")),
    ]);
    assert!(shown.contains("suggested  six"), "{shown}");

    // A pause stops what runs for it, and says so for each.
    said(&["bot", "proposals", "approve", "builder", &id("three")]);
    let session = || {
        of("three")["session_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    wait_for("the work", || {
        let agents = said(&["agents"]);
        agents
            .lines()
            .any(|l| l.starts_with(&session()) && l.contains("running"))
    });
    let shown = said(&["bot", "pause", "builder"]);
    assert!(shown.contains(&format!("stopped {}", session())), "{shown}");
    let why = refused(
        home,
        &["bot", "proposals", "approve", "builder", &id("four")],
    );
    assert!(why.contains("paused"), "{why}");
    assert_eq!(of("four")["runs"], json!([]));
}

#[test]
fn what_starts_by_itself_is_not_sent_where_you_did_not_let_it() {
    let (dir, project, log, _service, _up) = ready();
    let home = dir.path();
    let said = |args: &[&str]| {
        let out = sei(home, "hang", args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    let new = ["bot", "create", "builder", "--specialty", "Builds things."];
    said(&[&new[..], &["--projects", &project, "--harness", "codex"]].concat());
    let of = |title: &str| {
        let all = done(home, &["tasks", "board", "--json"]);
        let mut all = all.as_array().unwrap().iter();
        all.find(|t| t["title"] == title).unwrap().clone()
    };
    let id = |title: &str| of(title)["id"].as_str().unwrap().to_owned();
    let ends = |title: &str, runs: usize| {
        wait_for("the run to end", || {
            let runs_now = of(title)["runs"].clone();
            runs_now.as_array().unwrap().len() == runs && !runs_now[0]["outcome"].is_null()
        });
        of(title)["runs"][0]["outcome"].clone()
    };
    let asks = |title: &str| {
        let task =
            json!({ "project": "demo", "title": title, "objective": format!("{title} fake:edit") });
        let task = task.to_string().replace("fake:", "\\u0066ake:");
        said(&[
            "bot",
            "send",
            "builder",
            &format!("Go on: fake:diary sei_propose_task {task}"),
        ])
    };
    // The Bot's own words go elsewhere than those of work in a sandbox, so that runs once first.
    asks("one");
    said(&["bot", "proposals", "approve", "builder", &id("one")]);
    assert_eq!(ends("one", 1), "completed");
    let may = ["bot", "policy", "set", "builder", "--project", &project];
    let allow = || said(&[&may[..], &["--allow-dispatch", "--max-open", "9"]].concat());
    let shown = allow();
    assert!(
        shown.contains("on codex/default at http://127.0.0.1:"),
        "{shown}"
    );
    assert!(asks("two").contains("started  two"));
    assert_eq!(ends("two", 1), "completed");

    // The same harness, address and key, by other rules.
    said(&["daemon", "stop"]);
    wait_for("the daemon to go", || daemon_gone(home));
    let file = home.join("space/config.toml");
    let config = fs::read_to_string(&file).unwrap();
    let config = config.replacen("harness = ", "retention = \"30 days\"\nharness = ", 1);
    fs::write(&file, config).unwrap();
    let _up = start(home, &log);
    let prompts = || {
        let all = walk(&home.join("space/sandboxes")).into_iter();
        let all = all.filter(|file| file.ends_with("turns.log.sent"));
        let all: String = all.map(|file| fs::read_to_string(file).unwrap()).collect();
        all.contains("three")
    };
    assert!(asks("three").contains("started  three"));
    assert_eq!(ends("three", 1), "failed");
    assert!(!prompts());
    let feed = said(&["feed", "list"]);
    assert!(feed.contains("nothing was sent"), "{feed}");

    // Run by the user it goes there, and from then on it may be allowed.
    done(home, &["tasks", "run", &id("three")]);
    assert_eq!(ends("three", 2), "completed");
    assert!(prompts());
    assert!(allow().contains("kept 30 days"));
    assert!(asks("four").contains("started  four"));
    assert_eq!(ends("four", 1), "completed");
    let why = refused(home, &[&may[..], &["--not-on", "claude"]].concat());
    assert!(why.contains("nothing was allowed"), "{why}");
    let shown = said(&[&may[..], &["--not-on", "codex"]].concat());
    assert!(shown.contains("asks first"), "{shown}");
    assert!(asks("five").contains("suggested  five"));
}

#[test]
fn a_goal_that_you_allowed_begins_what_it_needs_by_itself() {
    let (dir, project, _log, _service, _up) = ready();
    let home = dir.path();
    let said = |args: &[&str]| {
        let out = sei(home, "hang", args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout) + &text(&out.stderr)
    };
    let new = ["bot", "create", "builder", "--specialty", "Builds things."];
    said(&[&new[..], &["--projects", &project, "--harness", "codex"]].concat());
    let of = |title: &str| {
        let all = done(home, &["tasks", "board", "--json"]);
        let mut all = all.as_array().unwrap().iter();
        all.find(|t| t["title"] == title).unwrap().clone()
    };
    let id = |title: &str| of(title)["id"].as_str().unwrap().to_owned();
    let ends = |title: &str| {
        wait_for("the run to end", || {
            let runs = of(title)["runs"].clone();
            runs.as_array().unwrap().len() == 1 && !runs[0]["outcome"].is_null()
        });
        assert_eq!(of(title)["runs"][0]["outcome"], "completed");
    };
    let goal = create(home, &project, &["Ship it", "--kind", "goal"]);
    let asks = |title: &str, done_when: Option<&str>| {
        let task = json!({ "project": "demo", "title": title, "goal": goal,
            "done_when": done_when, "objective": format!("{title} fake:edit") });
        let task = task.to_string().replace("fake:", "\\u0066ake:");
        let text = format!("Go on: fake:diary sei_propose_task {task}");
        said(&["bot", "send", "builder", &text])
    };
    let look = said(&["tasks", "lead", &goal, "@builder"]);
    let seen = look.trim().rsplit(' ').next().unwrap();
    said(&["tasks", "lead", &goal, "@builder", "--seen", seen]);
    // Where the work in a sandbox goes is known once a person ran some of it there.
    assert!(asks("one", Some("It says one.")).contains("suggested  one"));
    said(&["bot", "proposals", "approve", "builder", &id("one")]);
    ends("one");

    let may = ["tasks", "allow", &goal, "--days", "2", "--max-open", "5"];
    assert!(refused(home, &may).contains("budget"));
    said(&["tasks", "update", &goal, "--budget-usd", "20"]);
    let shown = said(&may);
    assert!(
        shown.contains("without you, 5 at once") && shown.contains("codex/default at http://127"),
        "{shown}"
    );
    assert!(said(&["tasks", "board"]).contains("without you, 5 at once"));
    assert!(asks("two", Some("It says two.")).contains("started  two"));
    ends("two");
    assert_eq!(of("two")["parent_id"], json!(goal));
    assert!(asks("three", None).contains("suggested  three"));
    assert!(refused(home, &["tasks", "run", &goal]).contains("does not run itself"));

    let ended = said(&["tasks", "allow", &goal, "--off"]);
    assert!(ended.contains("you ended that"), "{ended}");
    assert!(asks("four", Some("It says four.")).contains("suggested  four"));
}

#[test]
fn a_race_that_a_bot_asked_for_waits_for_you_and_runs_in_sandboxes() {
    let (dir, project, _log, _service, _up) = ready();
    let home = dir.path();
    let new = ["bot", "create", "builder", "--specialty", "Builds things."];
    done(
        home,
        &[&new[..], &["--projects", &project, "--harness", "codex"]].concat(),
    );
    let script = json!([{ "sh": "echo $FAKE_MODEL >who.txt" }]);
    let race = json!({ "project": "demo", "title": "Two ways", "objective": format!("fake:web {script}"),
        "race": ["codex:one", "codex:two"], "max_tokens": 100_000 });
    let race = race.to_string().replace("fake:", "\\u0066ake:");
    let ask = format!("Do this in demo: fake:diary sei_propose_task {race}");
    let send = command(home, "hang", &["bot", "send", "builder", &ask]);
    let (code, shown) = typing(send, "");
    assert!(
        code == 0 && shown.contains("suggested  Two ways"),
        "{shown}"
    );
    let all = done(home, &["tasks", "board", "--json"]);
    let task = all[0]["id"].as_str().unwrap();
    done(home, &["bot", "proposals", "approve", "builder", task]);
    let look = || done(home, &["tasks", "compare", task, "--json"]);
    wait_for("both to end", || look()["over"] == true);
    let race = look();
    assert_eq!(race["sandbox"], true);
    let start = race["start"].as_str().unwrap();
    for candidate in race["candidates"].as_array().unwrap() {
        assert_eq!(candidate["verdict"], "unchecked", "{race}");
        assert_eq!(candidate["judged"], Value::Null);
    }
    assert!(!start.is_empty() && !home.join("demo/who.txt").exists());
    let made = walk(&home.join("space"));
    let made = made.iter().filter(|file| file.ends_with("who.txt"));
    let made: std::collections::BTreeSet<_> = made
        .map(|file| {
            assert!(file.to_string_lossy().contains("/sandboxes/"), "{file:?}");
            fs::read_to_string(file).unwrap()
        })
        .collect();
    assert_eq!(made.len(), 2, "each had a sandbox of its own");
}

/// One of them is done and was checked. What the other one can find in Git must not have it.
#[test]
fn a_candidate_of_a_race_finds_nothing_of_what_another_one_did() {
    let (dir, project, _log, _service, _up) = ready();
    let home = dir.path();
    let all = "git cat-file --batch-all-objects --batch-check='%(objecttype) %(objectname)' | \
               while read type id; do if test $type = blob; then git cat-file blob $id; echo; fi; done";
    let script = format!(
        "case $FAKE_MODEL in first) printf 'made by %s\\n' first >answer.txt;; \
         *) until test -e go; do sleep 0.2; done; ({all}; git log --all --format=%an%s) >seen.txt;; esac"
    );
    let objective = format!("fake:web {}", json!([{ "sh": script }]));
    let new = ["tasks", "create", "--project", &project, "--objective"];
    let check = ["--verify", "true", "Find a way"];
    let made = done(home, &[&new[..], &[&objective], &check].concat());
    let task = made["work_item_id"].as_str().unwrap();
    let with = ["--with", "codex:first,codex:spy", "--no-wait", "--json"];
    done(home, &[&["tasks", "race", task][..], &with].concat());
    let look = || done(home, &["tasks", "compare", task, "--json"]);
    wait_for("the first to be checked", || {
        look()["candidates"][0]["verdict"] == "passed"
    });
    let race = look();
    assert_eq!(race["sandbox"], true);
    assert_eq!(race["candidates"][1]["verdict"], "running", "{race}");
    let made = walk(&home.join("space/sandboxes"));
    let first = made
        .iter()
        .find(|file| file.ends_with("answer.txt"))
        .unwrap();
    assert_eq!(fs::read_to_string(first).unwrap(), "made by first\n");
    let project = first.ancestors().nth(4).unwrap();
    let mut all = fs::read_dir(project)
        .unwrap()
        .map(|one| one.unwrap().path().join("work/demo"));
    let spy = all
        .find(|at| at.is_dir() && !first.starts_with(at))
        .unwrap();
    fs::write(spy.join("go"), "").unwrap();
    wait_for("both to end", || look()["over"] == true);
    let seen = fs::read_to_string(spy.join("seen.txt")).unwrap();
    assert!(seen.len() > 20, "it could look: {seen}");
    assert!(!seen.contains("made by first"), "{seen}");
}

#[test]
fn work_that_only_tries_has_a_sandbox_and_no_service_and_leaves_nothing_behind() {
    let (dir, project, _log, _service, _up) = ready();
    let home = dir.path();
    let script = json!([{ "sh": "echo tried >tried.txt && cat tried.txt" }]);
    let objective = format!("fake:web {script}");
    let new = [
        "tasks",
        "create",
        "--project",
        &project,
        "--objective",
        &objective,
    ];
    let made = done(home, &[&new[..], &["--way", "tries", "Try it"]].concat());
    let task = made["work_item_id"].as_str().unwrap();
    let given = refused(home, &["tasks", "run", task, "--pass-env", "FAKE_CODEX"]);
    assert!(given.contains("gets no variables"), "{given}");
    done(home, &["tasks", "run", task]);
    let made = walk(&home.join("space"));
    let one = |name: &str| made.iter().find(|file| file.ends_with(name)).unwrap();
    assert!(one("tried.txt").to_string_lossy().contains("/sandboxes/"));
    assert!(!home.join("demo/tried.txt").exists());
    let said: Value = serde_json::from_slice(&fs::read(one("turns.log.web")).unwrap()).unwrap();
    assert_eq!(said["answers"][0]["status"], 0, "{said}");
    // The project may use a service, and this may not.
    let all = said["environment"].to_string();
    assert!(!all.contains("SEI_SVC_"), "{all}");
    refused(home, &["tasks", "deliver", task]);
}
