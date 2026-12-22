//! What stops the next turn: a used-up budget, a day's limit, and a model that keeps taking too long.
use super::{
    tasks::{create, ended, ready, run, tasks},
    *,
};

#[test]
fn a_used_up_budget_starts_no_run_until_it_is_raised() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let used = r#"fake:used [{"total": [900, 0, 100], "last": [900, 0, 100]}]"#;
    let limits = ["--budget-tokens", "1000", "--budget-usd", "2.50"];
    let task = create(
        dir,
        &project,
        &[&["--objective", used][..], &limits, &["Tidy"]].concat(),
    );
    // The turn that uses it up is not cut off.
    let (code, _, said) = run(dir, &task, &[]);
    assert_eq!(code, 0, "{said}");
    let started = turns(&log).len();
    let (code, _, said) = run(dir, &task, &[]);
    assert_eq!(code, 6, "{said}");
    assert!(said.contains("1000 of 1000 tokens"), "{said}");
    assert_eq!((ended(dir, &task).len(), turns(&log).len()), (1, started));

    let board = text(&sei(dir, "hang", &["tasks", "board"]).stdout);
    assert!(board.contains("used 1000 of 1000 tokens"), "{board}");
    // Codex does not say what it costs, which must not read as nothing.
    assert!(
        board.contains("used at least about $0.00 of $2.50"),
        "{board}"
    );

    let (code, _, said) = tasks(dir, &["update", &task, "--budget-tokens", "1500"]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(run(dir, &task, &[]).0, 0);
    assert_eq!(run(dir, &task, &[]).0, 6);
    let (code, _, said) = tasks(dir, &["update", &task, "--no-budget"]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(run(dir, &task, &[]).0, 0);
    let (code, _, said) = tasks(dir, &["update", &task, "--budget-usd", "-1"]);
    assert_eq!(code, 2, "{said}");
}

#[test]
fn a_days_limit_holds_back_only_what_no_plan_pays_for() {
    let (dir, project, log, up) = ready();
    let dir = dir.path();
    let _up = configure(dir, &log, up, "api_usd_per_day = 0\n");
    let exec = |prompt: &str| {
        let args = [&["exec", "--project", &project][..], &PASS, &[prompt]].concat();
        let out = sei(dir, "hang", &args);
        let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        (out.status.code().unwrap(), result, text(&out.stderr))
    };
    assert_eq!(exec("fake:edit").0, 0, "a plan pays for this one");
    let started = turns(&log).len();
    fs::write(log.with_extension("log.provider"), "gateway").unwrap();
    let (code, refused, said) = exec("fake:edit two");
    assert_eq!(code, 6, "{said}");
    assert!(said.contains("today's limit"), "{said}");
    let task = create(dir, &project, &["Tidy fake:edit"]);
    let (code, _, said) = run(dir, &task, &[]);
    assert_eq!(code, 6, "{said}");
    assert_eq!(ended(dir, &task), ["failed"]);
    assert_eq!(turns(&log).len(), started, "nothing was sent");
    // Both go on once something else pays. No thread was started, so there is none to resume.
    fs::remove_file(log.with_extension("log.provider")).unwrap();
    let id = refused["session"]["session_id"].as_str().unwrap();
    let resume = [&["resume", id, "--rebuild"][..], &PASS, &["fake:edit"]].concat();
    let out = sei(dir, "hang", &resume);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let (code, _, said) = run(dir, &task, &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(turns(&log).len(), started + 2);
}

#[test]
fn after_two_slow_answers_only_somebody_at_a_terminal_goes_on() {
    let (dir, project, log, up) = ready();
    let dir = dir.path();
    let _up = configure(dir, &log, up, "[turn_limits]\nanswer_seconds = 1\n");
    let go = |args: &[&str], prompt: &str| {
        let args = [args, &PASS, &[prompt]].concat();
        let out = sei(dir, "hang", &args);
        let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        (out.status.code().unwrap(), result, text(&out.stderr))
    };
    let (code, one, said) = go(&["exec", "--project", &project], "fake:backoff");
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("more than 1 seconds to answer"), "{said}");
    let id = one["session"]["session_id"].as_str().unwrap();
    let resume = ["resume", id];
    let (code, _, said) = go(&resume, "fake:backoff");
    assert_eq!(code, 6, "{said}");
    let started = turns(&log).len();
    let (code, _, said) = go(&resume, "fake:edit");
    assert_eq!(code, 6, "{said}");
    assert!(said.contains("2 times in a row"), "{said}");
    // Nor does an input that was queued.
    let item = queued(dir, id, "fake:edit");
    wait_for("the queued input to be refused", || {
        let (_, entry, _) = session(dir, &["queue", "list", id, "--json"]);
        !entry.contains("\"pending\"") && !entry.contains("\"dispatched\"")
    });
    assert_eq!(turns(&log).len(), started, "nothing was sent for {item}");

    // Somebody who lets the queue go on has seen it as well.
    let args = ["session", "queue", "resume", id];
    let (code, _, said) = session(dir, &args[1..]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(go(&resume, "fake:edit").0, 6, "a script resumed that queue");
    let (code, shown) = at_terminal(command(dir, "hang", &args));
    assert_eq!(code, 0, "{shown}");
    let (code, _, said) = go(&resume, "fake:edit");
    assert_eq!(code, 0, "{said}");

    // A turn that goes well starts the count again.
    assert_eq!(go(&resume, "fake:backoff").0, 1);
    assert_eq!(go(&resume, "fake:edit").0, 0);
    assert_eq!(go(&resume, "fake:backoff").0, 1);
    assert_eq!(go(&resume, "fake:backoff").0, 6);
    let args = [&resume[..], &PASS, &["fake:edit"]].concat();
    let (code, shown) = at_terminal(command(dir, "hang", &args));
    assert_eq!(code, 0, "{shown}");
    let (code, _, said) = go(&resume, "fake:edit");
    assert_eq!(code, 0, "{said}");

    let task = create(dir, &project, &["Slow fake:backoff"]);
    assert_eq!(run(dir, &task, &[]).0, 1);
    assert_eq!(run(dir, &task, &[]).0, 6);
    let started = turns(&log).len();
    assert_eq!(run(dir, &task, &[]).0, 6);
    assert_eq!(turns(&log).len(), started, "nothing was sent");
    assert_eq!(run(dir, &task, &["--reviewed"]).0, 1, "it was sent again");
    assert_eq!(turns(&log).len(), started + 1);
}
