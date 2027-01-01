//! Tasks and their runs, through the real CLI, daemon and Worker.
use super::*;
use serde_json::{Value, json};

pub(super) fn tasks(dir: &Path, args: &[&str]) -> (i32, Value, String) {
    let mut all = vec!["tasks"];
    all.extend(args);
    let out = sei(dir, "hang", &all);
    (
        out.status.code().unwrap(),
        serde_json::from_slice(&out.stdout).unwrap_or_default(),
        text(&out.stderr),
    )
}

pub(super) fn create(dir: &Path, project: &str, args: &[&str]) -> String {
    let mut all = vec!["create", "--project", project];
    all.extend(args);
    let (code, made, said) = tasks(dir, &all);
    assert_eq!(code, 0, "{said}");
    made["work_item_id"].as_str().unwrap().to_owned()
}

pub(super) fn run(dir: &Path, task: &str, more: &[&str]) -> (i32, Value, String) {
    let mut all = vec!["run", task];
    all.extend(more);
    all.extend(PASS);
    tasks(dir, &all)
}

/// How the Task's runs ended, newest first, as `sei run list` says.
pub(super) fn ended(dir: &Path, task: &str) -> Vec<String> {
    let out = sei(dir, "hang", &["run", "list", "--task", task, "--json"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let runs: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    let of = |run: &Value| run["outcome"].as_str().unwrap_or("running").to_owned();
    runs.iter().map(of).collect()
}

/// The daemon of this Space dies at once.
pub(super) fn crash(dir: &Path) {
    let all = Command::new("ps").args(["-axo", "pid=,command="]).output();
    let all = text(&all.unwrap().stdout);
    let home = dir.join("space").display().to_string();
    let ours = |line: &&str| line.contains(&home) && line.contains("daemon run");
    let line = all.lines().find(ours).unwrap().trim().to_owned();
    let pid = line.split(' ').next().unwrap().parse().unwrap();
    let pid = nix::unistd::Pid::from_raw(pid);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).unwrap();
    wait_for("the daemon to be gone", || daemon_gone(dir));
}

pub(super) fn ready() -> (tempfile::TempDir, String, PathBuf, Resident) {
    ready_with(&[])
}

fn ready_with(settings: &[(&str, &str)]) -> (tempfile::TempDir, String, PathBuf, Resident) {
    let (dir, _, project) = space();
    allow(
        dir.path(),
        &project,
        &["FAKE_CODEX", "FAKE_TURNS_LOG", "SYNTH_SECRET"],
    );
    let log = dir.path().join("turns.log");
    wait_for("the first daemon to go", || daemon_gone(dir.path()));
    let out = command(dir.path(), "hang", &["daemon", "start"])
        .env("FAKE_TURNS_LOG", &log)
        .env("SYNTH_SECRET", SECRET)
        .envs(settings.iter().copied())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let up = Resident(dir.path().to_owned());
    (dir, project, log, up)
}

#[test]
fn every_run_of_a_task_uses_its_session_and_a_fresh_start_tells_the_model_nothing_older() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let goal = create(dir, &project, &["--kind", "goal", "Ship it"]);

    // Its check fails once, is repaired in the same run, and the run is completed.
    let objective = format!("Never print {SECRET}. fake:count");
    let task = create(
        dir,
        &project,
        &[
            "--goal",
            &goal,
            "--objective",
            &objective,
            "--done-when",
            "answer.txt says 2",
            "--verify",
            "test $(cat answer.txt) = 2",
            "--repair-attempts",
            "1",
            "Count",
        ],
    );
    let (code, _, said) = run(dir, &goal, &[]);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("does not run itself"), "{said}");
    let (code, result, said) = run(dir, &task, &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(result["run"]["outcome"], "completed", "{result}");
    assert_eq!(result["verification"]["repairs"], 1);
    let given = sent(&log);
    let first = given.iter().find(|s| s.starts_with("prompt:")).unwrap();
    assert!(
        first.starts_with("prompt:Count  Never print [REDACTED]."),
        "{first}"
    );
    assert!(first.ends_with("It is done when: answer.txt says 2"));
    for file in ["space/sei.db", "space/sei.db-wal"] {
        let bytes = fs::read(dir.join(file)).unwrap_or_default();
        assert!(!text(&bytes).contains(SECRET), "{file}");
    }
    let run_id = result["run"]["run_id"].as_str().unwrap();
    let shown = sei(dir, "hang", &["run", "show", run_id]);
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(shown["definition"]["goal_id"], goal.as_str());
    assert_eq!(shown["attempts"].as_array().unwrap().len(), 1);
    // It is a new run that fails, not the old one that changes.
    let (code, result, _) = run(dir, &task, &[]);
    assert_eq!(
        (code, &result["run"]["outcome"]),
        (1, &Value::from("failed"))
    );
    assert_eq!(ended(dir, &task), ["failed", "completed"]);

    // Another harness, then the first one again without anything older: one Session throughout.
    let task = create(dir, &project, &["Tidy OLDTITLE fake:edit"]);
    let used = |result: &Value| result["session"]["session_id"].clone();
    let (code, one, said) = run(dir, &task, &[]);
    assert_eq!(code, 0, "{said}");
    let before = sent(&log).len();
    let (code, two, said) = run(dir, &task, &CLAUDE);
    assert_eq!(code, 0, "{said}");
    let told = sent(&log)[before..].join("\n");
    assert!(told.matches("OLDTITLE").count() > 1, "{told}");
    // A person does not have to take it over to move it.
    let id = used(&one).as_str().unwrap().to_owned();
    let (code, _, said) = session(dir, &["switch", &id, "--harness", "codex"]);
    assert_eq!(code, 0, "{said}");
    let before = sent(&log).len();
    let mut anew = vec!["--fresh-context", "it went astray"];
    anew.extend(CODEX);
    let (code, three, said) = run(dir, &task, &anew);
    assert_eq!(code, 0, "{said}");
    assert_eq!((used(&one), used(&one)), (used(&two), used(&three)));
    assert_eq!(
        sent(&log)[before..],
        ["start", "prompt:Tidy OLDTITLE fake:edit"]
    );
    assert_eq!(ended(dir, &task), ["completed"; 3]);
    let out = sei(dir, "hang", &["logs", &id]);
    assert!(text(&out.stdout).matches("OLDTITLE").count() >= 3);

    // Split up, it only groups its parts.
    let part = create(dir, &project, &["--parent", &task, "Part fake:edit"]);
    let (code, _, said) = run(dir, &task, &[]);
    assert_eq!(code, 1);
    assert!(said.contains("split up"), "{said}");
    assert_eq!(run(dir, &part, &[]).0, 0);
}

#[test]
fn a_stop_for_another_turn_stops_nothing() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let task = create(dir, &project, &["Long fake:hang"]);
    let (code, result, said) = run(dir, &task, &["--no-wait"]);
    assert_eq!(code, 0, "{said}");
    let id = result["session"]["session_id"].as_str().unwrap();
    let turn = result["session"]["physical_session_id"].as_str().unwrap();
    wait_for("the run to be at work", || !turns(&log).is_empty());
    let other = "psn_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let out = sei(dir, "hang", &["stop", id, "--turn", other]);
    assert!(!out.status.success());
    let said = text(&out.stderr);
    assert!(said.contains("nothing was stopped"), "{said}");
    assert_eq!(ended(dir, &task), ["running"]);
    let out = sei(dir, "hang", &["stop", id, "--turn", turn]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    wait_for("the run to end", || ended(dir, &task) == ["cancelled"]);
}

#[test]
fn a_task_has_one_run_at_a_time_and_one_nobody_saw_end_is_looked_at_first() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let task = create(dir, &project, &["Long fake:hang"]);
    let (code, result, said) = run(dir, &task, &["--no-wait"]);
    assert_eq!(code, 0, "{said}");
    let id = result["session"]["session_id"].as_str().unwrap();
    wait_for("the run to be at work", || !turns(&log).is_empty());
    let (code, _, said) = run(dir, &task, &[]);
    assert_eq!(code, 1);
    assert!(said.contains("under way"), "{said}");
    let (code, said, given) = go_on(dir, &log, id, "and this", &[]);
    assert_eq!((code, given.len()), (1, 0), "{said}");
    assert_eq!(ended(dir, &task), ["running"]);
    assert!(sei(dir, "hang", &["stop", id]).status.success());
    wait_for("the run to end", || ended(dir, &task) == ["cancelled"]);

    // The daemon and the Worker die during the next one.
    let file = log.with_extension("log.pids");
    fs::remove_file(&file).unwrap();
    assert_eq!(run(dir, &task, &["--no-wait"]).0, 0);
    let read = || serde_json::from_slice::<Value>(&fs::read(&file).unwrap_or_default());
    wait_for("the next run to be at work", || read().is_ok());
    let pids = read().unwrap();
    let worker = pids["worker"].as_i64().unwrap();
    let daemon = daemon_of(worker);
    for pid in [daemon, nix::unistd::Pid::from_raw(worker as i32)] {
        nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).unwrap();
    }
    wait_for("the daemon to be gone", || daemon_gone(dir));
    // The next one takes devices as well.
    super::remote::configure(dir, None);
    assert_eq!(ended(dir, &task), ["faulted", "cancelled"]);
    let given = sent(&log).len();
    let (code, _, said) = run(dir, &task, &["--no-wait"]);
    assert_eq!(code, 1);
    assert!(said.contains("--reviewed"), "{said}");
    assert_eq!(sent(&log).len(), given);

    // A paired device is told that too, not only that it cannot try again from there.
    let (device, _) = super::remote::paired(dir, "phone", &[]);
    let (code, shown, said) = super::remote::there(device.path(), &["feed", "list", "--json"]);
    assert_eq!(code, 0, "{said}");
    let list: Value = serde_json::from_str(&shown).unwrap();
    let retry = &list["cards"][0]["options"][0];
    assert_eq!(retry["id"], "retry", "{shown}");
    let why = retry["refused"].as_str().unwrap();
    assert!(why.contains("--reviewed"), "{why}");
}

#[test]
fn a_failed_run_is_tried_again_in_place_and_a_new_run_is_another_one() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let check = ["--verify", "test $(cat answer.txt) = 3", "Count fake:count"];
    let task = create(dir, &project, &check);
    let retry = |run_id: &str| {
        let mut all = vec!["run", "retry", run_id];
        all.extend(PASS);
        let out = sei(dir, "hang", &all);
        let result: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        (out.status.code().unwrap(), result, text(&out.stderr))
    };
    let (code, first, said) = run(dir, &task, &[]);
    assert_eq!(code, 1, "{said}");
    let id = first["run"]["run_id"].as_str().unwrap();
    // What it is about changes meanwhile. That is for its next run.
    let edit = ["tasks", "edit", &task, "--title", "Count fake:count anew"];
    let out = sei(dir, "hang", &edit);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let (code, again, said) = retry(id);
    assert_eq!(code, 1, "{said}");
    assert_eq!(again["run"]["run_id"], id, "{again}");
    assert_eq!(
        again["session"]["session_id"],
        first["session"]["session_id"]
    );
    let (code, again, said) = retry(id);
    assert_eq!(code, 0, "{said}");
    assert_eq!(again["run"]["outcome"], "completed", "{again}");
    let tried = shown(dir, &task);
    assert_eq!(tried["run_id"], id);
    let tries: Vec<_> = (tried["attempts"].as_array().unwrap().iter())
        .map(|a| {
            (
                a["attempt_no"].as_i64().unwrap(),
                a["reason"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(tries, [(1, "first"), (2, "retry"), (3, "retry")]);
    let anew = || -> Vec<bool> {
        let prompts = sent(&log).into_iter().filter(|s| s.starts_with("prompt:"));
        prompts.map(|s| s.contains("anew")).collect()
    };
    assert_eq!(anew(), [false; 3]);

    let (code, _, said) = retry(id);
    assert_eq!(code, 1);
    assert!(said.contains("run the Task again"), "{said}");
    let (code, later, _) = run(dir, &task, &[]);
    assert_eq!(code, 1);
    assert_ne!(later["run"]["run_id"], id);
    assert_eq!(anew(), [false, false, false, true]);
    assert_eq!(ended(dir, &task), ["failed", "completed"]);
    let (code, _, said) = retry(id);
    assert_eq!(code, 1);
    assert!(said.contains("a later run"), "{said}");
    let (code, _, said) = retry("run_nothing");
    assert_eq!(code, 2, "{said}");

    let out = sei(
        dir,
        "hang",
        &["tasks", "copy", &task, "--title", "Once more"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let out = sei(dir, "hang", &["tasks", "board", "--json"]);
    let all: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    let copy = all
        .iter()
        .find(|item| item["title"] == "Once more")
        .unwrap();
    assert_eq!(copy["copied_from"], task.as_str());
    assert_eq!(copy["verify"]["command"], check[1]);
    assert!(copy["runs"].as_array().unwrap().is_empty());

    let token = format!("Use ghp_{}", "a1B2".repeat(9));
    let edit = ["tasks", "edit", &task, "--objective", &token];
    let said = text(&sei(dir, "hang", &edit).stderr);
    assert!(said.contains("a secret was left out"), "{said}");
    let out = sei(dir, "hang", &["tasks", "board", "--json"]);
    assert!(!text(&out.stdout).contains("ghp_"));
}

/// `sei gate`, by somebody who comes back later. It starts the daemon if none is left.
fn gate(dir: &Path, log: &Path, args: &[&str]) -> (i32, Value, String) {
    let mut all = vec!["gate"];
    all.extend(args);
    let out = command(dir, "hang", &all)
        .env("FAKE_TURNS_LOG", log)
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        serde_json::from_slice(&out.stdout).unwrap_or_default(),
        text(&out.stderr),
    )
}

/// Run a Task whose turn stops to ask, and return the Task and the gate.
fn stopped(dir: &Path, log: &Path, project: &str, more: &[&str]) -> (String, String) {
    let task = create(dir, project, &["Release fake:ask"]);
    let gate = stops(dir, log, &task, more);
    (task, gate)
}

fn stops(dir: &Path, log: &Path, task: &str, more: &[&str]) -> String {
    wait_for("the last daemon to go", || daemon_gone(dir));
    let mut all = vec!["tasks", "run", task];
    all.extend(PASS);
    all.extend(more);
    let out = command(dir, "hang", &all)
        .env("FAKE_TURNS_LOG", log)
        .output()
        .unwrap();
    let said = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{said}");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["run"]["outcome"], Value::Null);
    assert!(result["outcome"].get("approvable").is_none(), "{result}");
    let gate = result["run"]["gate_id"].as_str().unwrap().to_owned();
    assert!(said.contains(&format!("sei gate approve {gate}")), "{said}");
    // Nothing runs while it waits, however long that is.
    assert!(daemon_gone(dir));
    gate
}

#[test]
fn a_run_waits_for_an_approval_without_a_daemon_and_then_does_exactly_that_once() {
    let (dir, repo, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.join("turns.log");
    let ran = || fs::read_to_string(repo.join("ran.txt")).unwrap_or_default();
    for (times, more) in [(1, &CODEX), (2, &CLAUDE)] {
        let (task, id) = stopped(dir, &log, &project, more);
        let (_, open, _) = gate(dir, &log, &["list", "--pending", "--json"]);
        assert_eq!(open.as_array().unwrap().len(), 1, "{open}");
        let (code, shown, _) = gate(dir, &log, &["inspect", &id]);
        assert_eq!((code, &shown["status"]), (0, &"pending".into()));
        assert!(shown["requests"][0].to_string().contains("touch ran.txt"));
        // Any client can draw it. What is approved is the gate, never something in what is drawn.
        let up = resident(dir, &log);
        for (catalog, part) in [
            (
                "https://sei.dev/a2ui/catalogs/v1/catalog.json",
                "ApprovalSummary",
            ),
            (
                "https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json",
                "Column",
            ),
        ] {
            let drawn = agui::panel(dir, catalog, serde_json::json!({ "gate_id": id }));
            let what = drawn["content"]["a2ui_operations"].to_string();
            assert!(
                what.contains(part) && what.contains("touch ran.txt"),
                "{what}"
            );
            assert!(!what.contains("\"action\""), "{what}");
            assert_eq!(
                drawn["content"]["sei"]["source"],
                serde_json::json!({ "kind": "sei" })
            );
        }
        drop(up);
        let (code, _, said) = run(dir, &task, &[]);
        assert_eq!(code, 1);
        assert!(said.contains("sei gate list"), "{said}");
        assert_eq!(ran().lines().count(), times - 1);

        let before = sent(&log).len();
        let approve = ["approve", &id, "--note", "mind the step"];
        let (code, done, said) = gate(dir, &log, &approve);
        assert_eq!((code, &done["status"]), (0, &"approved".into()), "{said}");
        wait_for("the run to be completed", || {
            ended(dir, &task) == ["completed"]
        });
        assert_eq!(ran().lines().count(), times);
        let given = sent(&log)[before..].join("\n");
        assert_eq!(given.matches("prompt:The user has approved").count(), 1);
        assert!(given.contains("mind the step"), "{given}");
        assert_eq!(shown_steps(dir, &task), 1);
        let (code, _, said) = gate(dir, &log, &["deny", &id]);
        assert_eq!(code, 1);
        assert!(said.contains("closed already"), "{said}");
        // Not while the folder is deleted, or it stays.
        wait_for("the daemon to go", || daemon_gone(dir));
    }
}

#[test]
fn a_run_that_asks_the_user_something_waits_for_an_answer_in_words() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.join("turns.log");
    let task = create(dir, &project, &["Set it up fake:question"]);
    let mut all = vec!["tasks", "run", &task];
    all.extend(PASS);
    all.extend(CLAUDE);
    let mut run = command(dir, "hang", &all);
    let out = run.env("FAKE_TURNS_LOG", &log).output().unwrap();
    let said = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{said}");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = result["run"]["gate_id"].as_str().unwrap().to_owned();
    assert!(
        said.contains(&format!("sei gate approve {id} --note")),
        "{said}"
    );
    let (_, shown, _) = gate(dir, &log, &["inspect", &id]);
    let asked = &shown["requests"][0];
    assert_eq!(asked["what"], "answer: Which database? (Postgres | SQLite)");
    assert_eq!(
        asked["params"]["questions"][0]["options"][1]["description"],
        "A file"
    );

    // A yes says nothing, and leaves it open.
    let (code, _, said) = gate(dir, &log, &["approve", &id]);
    assert!(code != 0 && said.contains("answer in words"), "{said}");
    let before = sent(&log).len();
    let answer = ["approve", &id, "--note", "SQLite, it is small"];
    let (code, done, said) = gate(dir, &log, &answer);
    assert_eq!((code, &done["status"]), (0, &"approved".into()), "{said}");
    wait_for("the run to be completed", || {
        ended(dir, &task) == ["completed"]
    });
    let given = sent(&log)[before..].join("\n");
    assert!(
        given.contains("Which database?") && given.contains("SQLite, it is small"),
        "{given}"
    );
    wait_for("the daemon to go", || daemon_gone(dir));

    // Without a run to hold, the next prompt is the answer.
    let mut all = vec!["exec", "--project", &project];
    all.extend(PASS);
    all.extend(CLAUDE);
    all.push("Set it up fake:question");
    let mut run = command(dir, "hang", &all);
    let out = run.env("FAKE_TURNS_LOG", &log).output().unwrap();
    let said = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{said}");
    assert!(
        said.contains("Which database?") && said.contains("next prompt"),
        "{said}"
    );
    wait_for("the daemon to go", || daemon_gone(dir));
}

fn shown_steps(dir: &Path, task: &str) -> usize {
    shown(dir, task)["steps"].as_array().unwrap().len()
}

#[test]
fn an_approval_is_for_nothing_else_and_a_refusal_ends_the_run_as_a_ci_job_does() {
    let (dir, repo, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.join("turns.log");
    let (task, first) = stopped(dir, &log, &project, &[]);
    // It says it wants one thing, and then does another.
    fs::write(log.with_extension("log.ask"), "touch other.txt").unwrap();
    assert_eq!(gate(dir, &log, &["approve", &first]).0, 0);
    let open = || gate(dir, &log, &["list", "--pending", "--json"]).1;
    wait_for("it to ask again", || {
        open()[0]["requests"].to_string().contains("other.txt")
    });
    assert!(!repo.join("ran.txt").exists());
    let second = open()[0]["gate_id"].as_str().unwrap().to_owned();
    assert_ne!(second, first);
    let (code, done, said) = gate(dir, &log, &["deny", &second, "--reason", "no"]);
    assert_eq!((code, &done["status"]), (0, &"denied".into()), "{said}");
    assert_eq!(ended(dir, &task), ["failed"]);
    assert_eq!(open(), Value::Array(Vec::new()));

    // Nor for the repair of what it allowed.
    fs::write(log.with_extension("log.ask"), "touch ran.txt").unwrap();
    fs::write(log.with_extension("log.repair"), "ask").unwrap();
    let check = [
        "--verify",
        "false",
        "--repair-attempts",
        "1",
        "Release fake:ask",
    ];
    let task = create(dir, &project, &check);
    let first = stops(dir, &log, &task, &[]);
    assert_eq!(gate(dir, &log, &["approve", &first]).0, 0);
    wait_for("the repair to ask", || open()[0]["gate_id"].is_string());
    let ran = fs::read_to_string(repo.join("ran.txt")).unwrap();
    assert_eq!(ran.lines().count(), 1);
    let second = open()[0]["gate_id"].as_str().unwrap().to_owned();
    assert_eq!(gate(dir, &log, &["deny", &second]).0, 0);
    assert_eq!(ended(dir, &task), ["failed"]);

    let task = create(dir, &project, &["Release fake:ask"]);
    wait_for("the last daemon to go", || daemon_gone(dir));
    let mut all = vec!["tasks", "run", &task];
    all.extend(PASS);
    let out = command(dir, "hang", &all)
        .env("FAKE_TURNS_LOG", &log)
        .env("CI", "true")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(!text(&out.stderr).contains("sei gate"));
    assert_eq!(ended(dir, &task), ["cancelled"]);
    assert_eq!(open(), Value::Array(Vec::new()));
}

/// A Task whose first turn stops at a limit of the account that is over in so many seconds.
pub(super) fn limited(dir: &Path, project: &str, seconds: u32) -> String {
    let limit = serde_json::json!({ "message": "You've hit your usage limit.",
        "codexErrorInfo": "usageLimitExceeded", "resetsIn": seconds });
    let objective = format!("fake:error {limit}");
    let check = ["--verify", "test -f hello.txt", "Limited"];
    create(
        dir,
        project,
        &[&["--objective", objective.as_str()], &check[..]].concat(),
    )
}

fn shown(dir: &Path, task: &str) -> Value {
    let out = sei(dir, "hang", &["run", "list", "--task", task, "--json"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let runs: Value = serde_json::from_slice(&out.stdout).unwrap();
    runs[0].clone()
}

#[test]
fn a_run_rests_until_its_limit_is_over_and_goes_on_after_a_crash_or_until_it_is_stopped() {
    let (dir, project, log, up) = ready();
    let dir = dir.path();
    let task = limited(dir, &project, 3600);
    let (code, result, said) = run(dir, &task, &[]);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("rests until"), "{said}");
    assert!(result["run"]["wakes_at"].is_string(), "{result}");
    let id = result["session"]["session_id"].as_str().unwrap();
    let resting = shown(dir, &task);
    assert_eq!(resting["steps"][0]["phase"], "sleeping", "{resting}");
    let out = sei(dir, "hang", &["run", "list"]);
    assert!(text(&out.stdout).contains("  resting  "));
    // The check judges what is finished, not where the limit stopped it.
    assert!(run(dir, &task, &[]).2.contains("under way"));

    // The daemon dies just when the time had come, before the turn was opened.
    crash(dir);
    let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    let woken = "UPDATE run_steps SET phase='pending',next_wake_at=NULL WHERE phase='sleeping'";
    assert_eq!(db.execute(woken, []).unwrap(), 1);
    drop(db);
    let before = sent(&log).len();
    let out = command(dir, "hang", &["daemon", "start"])
        .env("FAKE_TURNS_LOG", &log)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    wait_for("the run to be completed", || {
        ended(dir, &task) == ["completed"]
    });
    let told = &sent(&log)[before..];
    assert_eq!(told[0], "resume:t1");
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[1].starts_with("prompt:The usage limit"), "{told:?}");
    let done = shown(dir, &task);
    assert_eq!(done["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(done["steps"].as_array().unwrap().len(), 1, "{done}");

    // One that rests can be stopped, and then its Session takes prompts again.
    let task = limited(dir, &project, 3600);
    let (_, result, _) = run(dir, &task, &[]);
    let other = result["session"]["session_id"].as_str().unwrap();
    assert_ne!(other, id);
    assert!(sei(dir, "hang", &["stop", other]).status.success());
    assert_eq!(ended(dir, &task), ["cancelled"]);
    assert_eq!(run(dir, &task, &["--no-wait"]).0, 0);
    drop(up);
}

#[test]
fn a_resting_run_keeps_its_daemon_until_it_is_over_but_not_in_a_ci_job() {
    let (dir, _, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.join("turns.log");
    let task = limited(dir, &project, 4);
    wait_for("the first daemon to go", || daemon_gone(dir));
    let start = |ci: Option<&str>, task: &str| {
        let mut all = vec!["tasks", "run", task];
        all.extend(PASS);
        let mut run = command(dir, "hang", &all);
        run.env("FAKE_TURNS_LOG", &log);
        if let Some(ci) = ci {
            run.env("CI", ci);
        }
        run.output().unwrap()
    };
    let out = start(None, &task);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("rests until"));
    // Nobody is connected and nothing runs, and still it goes on in time. Then it is over.
    assert!(!daemon_gone(dir));
    wait_for("the run to be over and the daemon with it", || {
        daemon_gone(dir)
    });
    assert_eq!(ended(dir, &task), ["completed"]);

    let task = limited(dir, &project, 3600);
    wait_for("the last daemon to go", || daemon_gone(dir));
    let out = start(Some("true"), &task);
    assert_eq!(out.status.code(), Some(1));
    assert!(!text(&out.stderr).contains("rests until"));
    assert!(daemon_gone(dir));
    assert_eq!(ended(dir, &task), ["cancelled"]);
}

#[test]
fn a_run_waits_for_a_task_it_was_given_since_and_goes_on_once_that_is_accepted() {
    let (dir, _, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.join("turns.log");
    let say = |args: &[&str]| {
        let mut all = vec!["tasks"];
        all.extend(args);
        let mut run = command(dir, "hang", &all);
        run.env("FAKE_TURNS_LOG", &log).output().unwrap()
    };
    let before = create(dir, &project, &["Before"]);
    let task = limited(dir, &project, 4);
    wait_for("the first daemon to go", || daemon_gone(dir));
    let mut start = vec!["run", &task];
    start.extend(PASS);
    let out = say(&start);
    assert!(text(&out.stderr).contains("rests until"));
    let out = say(&["update", &task, "--depends-on", &before]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    // Its time comes, and nothing happens. No daemon stays up for that.
    wait_for("the daemon to go", || daemon_gone(dir));
    assert_eq!(ended(dir, &task), ["running"]);
    let out = say(&["board"]);
    assert!(text(&out.stdout).contains("a Task it depends on is not completed"));
    let given = sent(&log).len();
    assert!(say(&["complete", &before]).status.success());
    wait_for("the run to be completed", || {
        ended(dir, &task) == ["completed"]
    });
    assert_eq!(sent(&log).len(), given + 2);

    // A Goal with one place, and what the user is told about it.
    let goal = create(dir, &project, &["--kind", "goal", "Ship"]);
    assert!(say(&["update", &goal, "--max-open", "1"]).status.success());
    let first = create(dir, &project, &["--goal", &goal, "--draft", "First"]);
    let more = ["--goal", &goal, "--draft", "--depends-on", &first, "Second"];
    let second = create(dir, &project, &more);
    let out = say(&["approve", &second]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out.stderr).contains("approve and finish that first"));
    let held = create(dir, &project, &["--goal", &goal, "Open"]);
    let out = say(&["update", &held, "--depends-on", &first]);
    assert!(out.status.success());
    let told = format!("{held} waits for the draft {first}, and Goal {goal} has no place left");
    assert!(text(&out.stderr).contains(&told), "{}", text(&out.stderr));
    let out = say(&["goals"]);
    assert!(text(&out.stdout).contains("1/1 open  2/5 drafts  Ship"));
    assert!(text(&out.stdout).contains(&told));
    let out = say(&["update", &goal, "--max-open", "2"]);
    assert!(text(&out.stderr).is_empty(), "{}", text(&out.stderr));
    for id in [&first, &held] {
        let approved = say(&["approve", id]).status.success();
        assert_eq!(approved, id == &first);
        assert!(say(&["complete", id]).status.success());
    }
    assert!(say(&["cancel", &second]).status.success());
    let out = say(&["board"]);
    assert!(text(&out.stdout).contains("task  rejected"));
}

#[test]
fn a_task_is_cancelled_with_its_parts_whether_they_run_rest_or_never_started() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let whole = create(dir, &project, &["Whole"]);
    let works = create(dir, &project, &["--parent", &whole, "Works fake:hang"]);
    let never = create(dir, &project, &["--parent", &whole, "Never"]);
    let limit =
        r#"fake:error {"message":"no","codexErrorInfo":"usageLimitExceeded","resetsIn":3600}"#;
    let rests = ["--parent", &whole, "--objective", limit, "Rests"];
    let rests = create(dir, &project, &rests);
    assert_eq!(run(dir, &rests, &[]).0, 1);
    assert_eq!(ended(dir, &rests), ["running"]);
    let _ = fs::remove_file(log.with_extension("log.pids"));
    let (code, result, said) = run(dir, &works, &["--no-wait"]);
    assert_eq!(code, 0, "{said}");
    let id = result["session"]["session_id"].as_str().unwrap();
    wait_for("the part to be at work", || {
        log.with_extension("log.pids").exists()
    });
    let after = ["session", "send", id, "and then this"];
    assert!(sei(dir, "hang", &after).status.success());
    let (code, done, said) = tasks(dir, &["cancel", &whole]);
    assert_eq!(code, 0, "{said}");
    assert!(done["unconfirmed"].is_null(), "{done}");
    // When it says so, it is so.
    assert_eq!(ended(dir, &works), ["cancelled"]);
    assert_eq!(ended(dir, &rests), ["cancelled"]);
    let out = sei(dir, "hang", &["tasks", "board", "--json"]);
    let items: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    let state = |id: &str| items.iter().find(|i| i["id"] == id).unwrap()["lifecycle"].clone();
    for id in [&whole, &works, &rests, &never] {
        assert_eq!(state(id), "archived");
    }
    // What waited in its Session is not sent.
    assert!(!sent(&log).iter().any(|told| told.contains("and then this")));
    let out = sei(dir, "hang", &["session", "queue", "list", id]);
    assert!(
        text(&out.stdout).contains("paused"),
        "{}",
        text(&out.stdout)
    );
}

#[test]
fn a_finished_task_is_archived_reads_the_same_and_only_a_new_run_opens_it_again() {
    let (dir, project, log, _up) =
        ready_with(&[("SEI_IDLE_UNLOAD_SECS", "1"), ("SEI_ARCHIVE_SECS", "2")]);
    let dir = dir.path();
    let task = create(dir, &project, &["Tidy OLDTITLE fake:edit"]);
    let (code, one, said) = run(dir, &task, &[]);
    assert_eq!(code, 0, "{said}");
    let id = one["session"]["session_id"].as_str().unwrap().to_owned();
    let read = || text(&sei(dir, "hang", &["logs", &id, "--positions"]).stdout);
    let before = read();
    assert!(before.contains("OLDTITLE"), "{before}");
    let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    // Its Bot keeps the note that it was sent out.
    let its = format!(
        "SELECT count(*) FROM timeline_events WHERE agent_id='agt_{}'",
        &id[4..]
    );
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let count = |sql: &str| -> i64 { db.query_row(sql, [], |r| r.get(0)).unwrap() };
    let archives = "SELECT count(*) FROM session_seals";
    wait_for("the history to be archived", || count(archives) == 1);
    assert_eq!(count(&its), 0);
    assert_eq!(read(), before);
    wait_for("the index to follow", || {
        let out = sei(dir, "hang", &["diary", "search", "OLDTITLE"]);
        let found = text(&out.stdout);
        found.lines().count() == 1 && found.contains(&id)
    });
    // Each way to go on in the old thread says what does work instead.
    let resume = ["resume", &id, "go on"];
    for args in [&["session", "send", &id, "go on"][..], &resume[..]] {
        let out = sei(dir, "hang", args);
        let said = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{said}");
        assert!(said.contains("run its Task again or fork"), "{said}");
        assert!(!said.contains("--rebuild"), "{said}");
    }
    // A question about it is answered from the archive, and it stays as it is.
    let beside = ["session", "send", &id, "Why so?", "--btw"];
    let out = sei(dir, "hang", &beside);
    assert_eq!(
        text(&out.stdout),
        "Between us: Why so?\n",
        "{}",
        text(&out.stderr)
    );
    let asked = sent(&dir.join("space/bots/aside/turns.log")).join("\n");
    assert!(asked.contains("User: Tidy OLDTITLE"), "{asked}");
    assert!(asked.contains("say that it is not recorded"), "{asked}");
    assert_eq!(count(&its), 0);
    assert_eq!(
        count("SELECT count(*) FROM agents WHERE status='archived'"),
        1
    );
    let started = sent(&log).len();
    let (code, two, said) = run(dir, &task, &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(two["session"]["session_id"], id.as_str());
    let told = sent(&log)[started..].join("\n");
    assert!(told.contains("was archived"), "{told}");
    let after = read();
    assert!(after.starts_with(&before) && after.len() > before.len());
    wait_for("the rest to be archived", || count(archives) == 2);
    assert_eq!(read(), after);
}

#[test]
fn a_task_taken_over_waits_for_its_hand_back_and_other_tasks_do_not() {
    let (dir, project, log, up) = ready();
    let home = dir.path();
    let task = create(home, &project, &["Mine fake:edit"]);
    let (code, _, said) = run(home, &task, &[]);
    assert_eq!(code, 0, "{said}");
    let session = shown(home, &task)["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let on = |what: &str, target: &str| super::session(home, &[what, target]);
    let held = || on("status", &session).1.contains("you took its Task over");
    let (code, _, said) = on("hand-back", &session);
    assert!(code == 1 && said.contains("nobody has taken"), "{said}");
    assert!(!held(), "to look at it is not to take it over");

    // An agent cannot say that a person did.
    let out = command(home, "hang", &["session", "takeover", &session])
        .env("CLAUDECODE", "1")
        .output()
        .unwrap();
    assert!(!out.status.success() && !held());

    let (code, shown, said) = on("takeover", &session);
    assert!(code == 0 && shown.contains(&task), "{shown}{said}");
    assert!(held());
    let (code, _, said) = run(home, &task, &[]);
    assert!(code == 1 && said.contains("took"), "{said}");
    let other = create(home, &project, &["Another fake:edit"]);
    assert_eq!(run(home, &other, &[]).0, 0);
    // It is still theirs after the daemon went, and they go on in its Session.
    drop(up);
    let _up = resident(home, &log);
    assert!(held());
    queued(home, &session, "fake:edit by hand");
    wait_for("the turn", || {
        sent(&log).iter().any(|line| line.contains("by hand")) && !live(home, &session)
    });

    for _ in 0..2 {
        // The second one finds nothing to give back.
        on("hand-back", &task);
    }
    assert!(!held());
    let (code, _, said) = run(home, &task, &[]);
    assert_eq!(code, 0, "{said}");
}

#[test]
fn a_task_runs_by_itself_at_its_time_once_and_not_for_a_time_long_past() {
    let (dir, project, log, up) = ready();
    let home = dir.path();
    let task = create(home, &project, &["--no-review", "Nightly fake:edit"]);
    let schedule = |args: &[&str]| tasks(home, &[&["schedule", &task], args].concat());

    // An agent cannot give itself work for later.
    let out = command(home, "hang", &["tasks", "schedule", &task, "--every", "1h"])
        .env("CLAUDECODE", "1")
        .output()
        .unwrap();
    assert!(text(&out.stderr).contains("run the command yourself"));
    for (args, says) in [
        (&["--every", "5s"][..], "one minute"),
        (&["--every", "soon"], "`30m`"),
        (&["--at", "tonight"], "2026-12-24T21:00"),
        (
            &["--cron", "0 9 * * *", "--timezone", "Mars/Base"],
            "time zone",
        ),
        (
            &["--every", "1h", "--pass-env", "NOT_ALLOWED"],
            "NOT_ALLOWED",
        ),
    ] {
        let (code, _, said) = schedule(args);
        assert!(code != 0 && said.contains(says), "{args:?}: {said}");
    }
    let (code, made, said) = schedule(&[&["--every", "1h"][..], &PASS].concat());
    assert_eq!(code, 0, "{said}");
    assert!(made["schedule"]["next_run_at"].is_string(), "{made}");
    assert!(ended(home, &task).is_empty());

    // Sei was not there at its time, which is so many minutes ago.
    let slept = |minutes: i64| {
        assert!(sei(home, "hang", &["daemon", "stop"]).status.success());
        wait_for("the daemon to be gone", || daemon_gone(home));
        let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
        let changed = db.execute(
            "UPDATE work_items SET next_run_at=strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||?1||' minutes'),
               trigger_config_json=json_set(trigger_config_json,'$.from',strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||(?1+60)||' minutes'))
             WHERE next_run_at IS NOT NULL",
            [minutes],
        );
        assert_eq!(changed.unwrap(), 1);
        drop(db);
        let out = command(home, "hang", &["daemon", "start"])
            .env("FAKE_TURNS_LOG", &log)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
    };
    let board = || text(&sei(home, "hang", &["tasks", "board"]).stdout);
    slept(1);
    wait_for("its run to be over", || ended(home, &task) == ["completed"]);
    let run = shown(home, &task);
    assert!(run["scheduled_at"].is_string(), "{run}");
    assert!(board().contains("runs next at"), "{}", board());

    // The next one goes on in the same Session.
    slept(2);
    wait_for("the second run", || ended(home, &task) == ["completed"; 2]);
    assert_eq!(shown(home, &task)["session_id"], run["session_id"]);
    let turns = sent(&log).len();

    slept(40);
    let passed = "1 of its times passed without a run";
    wait_for("the note", || board().contains(passed));
    assert_eq!((ended(home, &task).len(), sent(&log).len()), (2, turns));

    // It is refused at its time like a run that somebody asks for, and that is noted as well.
    let session = run["session_id"].as_str().unwrap();
    let out = sei(home, "hang", &["session", "takeover", session]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    slept(1);
    wait_for("the refusal", || board().contains("2 of its times passed"));
    assert_eq!((ended(home, &task).len(), sent(&log).len()), (2, turns));

    assert_eq!(schedule(&["--off"]).0, 0);
    assert!(!board().contains("runs next at"));
    drop(up);
}

#[test]
fn another_bot_leads_a_task_while_it_runs_once_you_saw_what_goes_over() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let good = |args: &[&str]| {
        let out = sei(dir, "hang", args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    let task = create(dir, &project, &["Release it fake:hang"]);
    let new = ["bot", "create", "@release", "--specialty", "Releases."];
    good(&[&new[..], &["--harness", "codex"]].concat());
    let lead = ["tasks", "lead", &task, "@release"];
    let refused = |args: &[&str]| {
        let out = sei(dir, "hang", args);
        assert!(!out.status.success(), "{args:?}");
        text(&out.stderr)
    };
    assert!(
        refused(&lead).contains("--bind"),
        "it is not for this project"
    );
    good(&["bot", "set", "@release", "--bind", &project]);

    let (code, result, said) = run(dir, &task, &["--no-wait"]);
    assert_eq!(code, 0, "{said}");
    let session = result["session"]["session_id"].as_str().unwrap();
    wait_for("the run to be at work", || !turns(&log).is_empty());
    let shown = good(&lead);
    assert!(
        shown.contains("Release it") && shown.contains("running") && shown.contains("codex"),
        "{shown}"
    );
    let seen = shown.trim().rsplit(' ').next().unwrap();
    let go = [&lead[..], &["--seen", seen]].concat();
    let agent = command(dir, "hang", &go).env("CLAUDECODE", "1").output();
    assert!(!agent.unwrap().status.success(), "only the user decides");
    good(&go);
    good(&go);
    assert!(good(&lead).contains("already"));

    // The run is the same one, and ends as it would have.
    assert_eq!(ended(dir, &task), ["running"]);
    good(&["stop", session]);
    wait_for("the run to end", || ended(dir, &task) == ["cancelled"]);
    let of = |args: &[&str]| -> Value { serde_json::from_str(&good(args)).unwrap() };
    let board = of(&["tasks", "board", "--json"]);
    let bots = of(&["bot", "list", "--json"]);
    let mut bots = bots.as_array().unwrap().iter();
    let release = bots.find(|bot| bot["slug"] == "release").unwrap();
    assert_eq!(board[0]["bot_id"], release["id"]);
}

#[test]
fn a_goal_goes_over_with_the_parts_you_name_and_lets_go_of_what_never_ends() {
    let (dir, project, _log, _up) = ready();
    let dir = dir.path();
    let good = |args: &[&str]| {
        let out = sei(dir, "hang", args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    for bot in ["@release", "@tester"] {
        let new = ["bot", "create", bot, "--specialty", "Releases."];
        good(&[&new[..], &["--harness", "codex", "--projects", &project]].concat());
    }
    let on_board = |id: &str| {
        let board: Value = serde_json::from_str(&good(&["tasks", "board", "--json"])).unwrap();
        let mut all = board.as_array().unwrap().iter();
        all.find(|one| one["id"] == id).unwrap().clone()
    };
    let lead = |id: &str| on_board(id)["bot_id"].clone();
    let hand = |id: &str, bot: &str, also: &[&str]| {
        let look = [&["tasks", "lead", id, bot], also].concat();
        let shown = good(&look);
        let seen = shown.trim().rsplit(' ').next().unwrap().to_owned();
        good(&[&look[..], &["--seen", &seen]].concat());
        shown
    };
    let goal = create(dir, &project, &["Ship it", "--kind", "goal"]);
    let part = create(dir, &project, &["Test it", "--goal", &goal]);
    hand(&part, "@tester", &[]);
    let tester = lead(&part);

    // It says what stays behind, and the code of the one is not that of the other.
    let shown = hand(&goal, "@release", &[]);
    assert!(shown.contains("--also") && shown.contains(&part), "{shown}");
    let release = lead(&goal);
    assert_ne!(release, tester);
    assert_eq!(lead(&part), tester);
    hand(&goal, "@tester", &[]);
    hand(&goal, "@release", &["--also", &part]);
    assert_eq!(lead(&part), release);

    // A Goal without an end leaves the one that ends, and then that one can be over.
    let args = ["Watch it", "--kind", "goal", "--ongoing", "--goal", &goal];
    let watch = create(dir, &project, &args);
    good(&["tasks", "cancel", &part]);
    let out = sei(dir, "hang", &["tasks", "complete", &goal]);
    assert!(
        text(&out.stderr).contains("--no-goal"),
        "{}",
        text(&out.stderr)
    );
    // You see first what that would bring. Nobody agrees to it for you, nor to something else.
    let agree = |args: &[&str]| {
        let shown = good(args);
        let seen = shown.trim().rsplit(' ').next().unwrap().to_owned();
        let go = [args, &["--seen", &seen]].concat();
        assert!(shown.trim().ends_with(&go.join(" ")), "{shown}");
        let agent = command(dir, "hang", &go).env("CLAUDECODE", "1").output();
        assert!(!agent.unwrap().status.success(), "only the user decides");
        (
            shown,
            go.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
        )
    };
    let (shown, go) = agree(&["tasks", "update", &watch, "--no-goal"]);
    let from = format!("part of: {goal} -> nothing");
    assert!(
        shown.contains(&from) && shown.contains("Watch it"),
        "{shown}"
    );
    assert_eq!(on_board(&watch)["goal_id"], goal.as_str());
    good(&["tasks", "edit", &watch, "--objective", "Something else"]);
    let go: Vec<&str> = go.iter().map(String::as_str).collect();
    let out = sei(dir, "hang", &go);
    let told = text(&out.stderr);
    assert!(
        !out.status.success() && told.contains("has changed since"),
        "{told}"
    );
    let (_, go) = agree(&["tasks", "update", &watch, "--no-goal"]);
    good(&go.iter().map(String::as_str).collect::<Vec<_>>());
    let watch = on_board(&watch);
    assert_eq!(
        (&watch["goal_id"], &watch["bot_id"]),
        (&Value::Null, &release)
    );
    let small = create(dir, &project, &["Small it"]);
    let (shown, go) = agree(&["tasks", "promote", &small]);
    assert!(shown.contains("it is a: task -> goal"), "{shown}");
    assert_eq!(on_board(&small)["kind"], "task");
    good(&go.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(on_board(&small)["kind"], "goal");
    let free = create(dir, &project, &["Free"]);
    let above = [
        "tasks",
        "create",
        "--project",
        &project,
        "--kind",
        "goal",
        "--from-task",
        &free,
        "Above",
    ];
    let agent = command(dir, "hang", &above).env("CLAUDECODE", "1").output();
    assert!(!agent.unwrap().status.success(), "only the user decides");
    good(&above);

    let status = || good(&["bot", "status", "release"]);
    good(&[
        "bot", "set", "@release", "--unbind", &project, "--reads", &project,
    ]);
    assert!(
        status().contains("may read what was handed in"),
        "{}",
        status()
    );
    good(&["bot", "set", "@release", "--no-reads", &project]);
    assert!(!status().contains("may read what was handed in"));
}

#[test]
fn you_move_the_work_of_a_bot_to_another_harness_at_once_and_back_and_it_stays_in_charge() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let good = |args: &[&str]| {
        let out = sei(dir, "hang", args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    let new = ["bot", "create", "@release", "--specialty", "Releases."];
    good(&[&new[..], &["--harness", "codex", "--projects", &project]].concat());
    let task = create(dir, &project, &["Release it fake:hang"]);
    let lead = ["tasks", "lead", &task, "@release"];
    let shown = good(&lead);
    let seen = shown.trim().rsplit(' ').next().unwrap();
    good(&[&lead[..], &["--seen", seen]].concat());
    let of = || {
        let (_, all, _) = tasks(dir, &["board", "--json"]);
        all[0].clone()
    };
    let bot = of()["bot_id"].clone();
    assert!(bot.is_string());

    let (code, result, said) = run(dir, &task, &["--no-wait"]);
    assert_eq!(code, 0, "{said}");
    let id = result["session"]["session_id"].as_str().unwrap().to_owned();
    let starts = |n: usize| {
        let mut all = sent(&log);
        all.retain(|line| ["start", "resume"].iter().any(|how| line.starts_with(how)));
        assert!(all.len() <= n, "{all:?}");
        all.len() == n
    };
    wait_for("the run to be at work", || starts(1));
    let switch = |harness: &str| {
        let args = ["switch", &id, "--harness", harness, "--now"];
        session(dir, &args)
    };
    let refused = switch("none");
    assert_ne!(refused.0, 0);
    assert_eq!(ended(dir, &task), ["running"]);

    // There is another run of the same Task in the same Session, and nobody took anything over.
    for (n, harness) in [(2, "claude"), (3, "codex")] {
        let (code, out, said) = switch(harness);
        assert_eq!(code, 0, "{said}");
        assert!(
            out.contains("was stopped") && out.contains("goes on there"),
            "{out}"
        );
        wait_for("it to go on", || starts(n));
        assert_eq!(ended(dir, &task)[..2], ["running", "cancelled"]);
        let now = of();
        assert_eq!((&now["session_id"], &now["bot_id"]), (&json!(id), &bot));
    }
    let shown = good(&["stop", &id]);
    let all = ended(dir, &task);
    assert_eq!(all, ["cancelled"; 3], "{shown}");
    // It went back to the thread that it had there.
    let mut threads = sent(&log);
    threads.retain(|line| ["start", "resume"].iter().any(|how| line.starts_with(how)));
    assert_eq!(threads.len(), 3, "{threads:?}");
    assert!(threads[2].starts_with("resume"), "{threads:?}");
}
