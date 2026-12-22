//! Tasks and their runs, through the real CLI, daemon and Worker.
use super::*;
use serde_json::Value;

fn tasks(dir: &Path, args: &[&str]) -> (i32, Value, String) {
    let mut all = vec!["tasks"];
    all.extend(args);
    let out = sei(dir, "hang", &all);
    (
        out.status.code().unwrap(),
        serde_json::from_slice(&out.stdout).unwrap_or_default(),
        text(&out.stderr),
    )
}

fn create(dir: &Path, project: &str, args: &[&str]) -> String {
    let mut all = vec!["create", "--project", project];
    all.extend(args);
    let (code, made, said) = tasks(dir, &all);
    assert_eq!(code, 0, "{said}");
    made["work_item_id"].as_str().unwrap().to_owned()
}

fn run(dir: &Path, task: &str, more: &[&str]) -> (i32, Value, String) {
    let mut all = vec!["run", task];
    all.extend(more);
    all.extend(PASS);
    tasks(dir, &all)
}

/// How the Task's runs ended, newest first, as `sei run list` says.
fn ended(dir: &Path, task: &str) -> Vec<String> {
    let out = sei(dir, "hang", &["run", "list", "--task", task, "--json"]);
    let runs: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    let of = |run: &Value| run["outcome"].as_str().unwrap_or("running").to_owned();
    runs.iter().map(of).collect()
}

fn ready() -> (tempfile::TempDir, String, PathBuf, Resident) {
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
    let (code, _, said) = run(dir, &goal, &[]);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("a Goal groups Tasks"), "{said}");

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
    // A person did not take it over, so they cannot move it.
    let id = used(&one).as_str().unwrap().to_owned();
    let (code, _, said) = session(dir, &["switch", &id, "--harness", "codex"]);
    assert_eq!(code, 3, "{said}");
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
    assert_eq!(ended(dir, &task), ["faulted", "cancelled"]);
    let given = sent(&log).len();
    let (code, _, said) = run(dir, &task, &["--no-wait"]);
    assert_eq!(code, 1);
    assert!(said.contains("--reviewed"), "{said}");
    assert_eq!(sent(&log).len(), given);
}
