//! The emergency stop, as somebody uses it.
use super::*;
use nix::sys::signal::Signal;
use serde_json::{Value, json};

fn stopped(pid: i64) -> bool {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output();
    text(&out.unwrap().stdout).trim().starts_with(['T', 't'])
}

#[test]
fn estop_commits_marker_before_ack_blocks_admission_holds_outbound_and_freezes_silent_slots() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = home.join("turns.log");
    let up = resident(home, &log);
    let run = |args: &[&str]| {
        let out = sei(home, "hang", args);
        (
            out.status.code().unwrap(),
            text(&out.stdout),
            text(&out.stderr),
        )
    };
    let view = |args: &[&str]| -> Value { serde_json::from_str(&run(args).1).unwrap() };
    let new = |prompt: &'static str| {
        let args = ["exec", "--project", &project];
        let pass = ["--pass-env", "FAKE_CODEX", "--pass-env", "FAKE_TURNS_LOG"];
        run(&[&args[..], &pass, &[prompt]].concat())
    };

    // One that answers the stop is stopped, and its client is told.
    let (client, answers) = hanging_exec(home, &project, &log);
    let (code, said, why) = run(&["estop"]);
    assert_eq!(code, 0, "{said}{why}");
    assert!(
        said.contains("the Space is stopped since") && said.contains("  stopped  "),
        "{said}"
    );
    assert!(!client.wait_with_output().unwrap().status.success());
    assert!(!alive(answers["tool"].as_i64().unwrap()));

    // Nothing new starts, also after the daemon was killed, and asking again changes nothing.
    let (code, _, why) = new("fake:edit");
    assert!(code != 0 && why.contains("sei estop --status"), "{why}");
    drop(up);
    let up = resident(home, &log);
    let status = view(&["estop", "--status", "--json"]);
    let at = status["stops"][0]["at"].as_str().unwrap().to_owned();
    assert_eq!(view(&["estop", "--json"])["at"], json!(at));
    assert_ne!(new("fake:edit").0, 0);
    assert_eq!(turns(&log), ["hang"]);

    // It ends only for somebody who looked at this one.
    let old = ["estop", "--release", "--at", "2020-01-01T00:00:00.000Z"];
    let (code, _, why) = run(&old);
    assert!(
        code != 0 && why.contains("not the stop that is in force now"),
        "{why}"
    );
    let agent = command(home, "hang", &["estop", "--release", "--at", &at])
        .env("SEI_CLI_RUN", "1")
        .output();
    assert!(!agent.unwrap().status.success());
    assert_eq!(run(&["estop", "--release", "--at", &at]).0, 0);
    assert!(run(&["estop", "--status"]).1.contains("nothing is stopped"));
    assert_eq!(new("fake:edit").0, 0);

    // A Worker that does not answer: what it started stands still, but is not killed.
    fs::remove_file(log.with_extension("log.pids")).unwrap();
    let (client, pids) = hanging_exec(home, &project, &log);
    let of = |name: &str| pids[name].as_i64().unwrap();
    let worker = nix::unistd::Pid::from_raw(of("worker") as i32);
    nix::sys::signal::kill(worker, Signal::SIGSTOP).unwrap();
    let (code, said, why) = run(&["estop"]);
    assert_eq!(code, 1, "{said}{why}");
    assert!(
        said.contains("did not answer, and is suspended"),
        "{said}{why}"
    );
    assert!(stopped(of("tool")) && stopped(of("codex")), "{pids}");
    let status = view(&["estop", "--status", "--json"]);
    assert_eq!(status["stops"][0]["turns"][0]["state"], json!("frozen"));

    // Released, it is ended, and what it did is not guessed.
    let at = status["stops"][0]["at"].as_str().unwrap();
    assert_eq!(run(&["estop", "--release", "--at", at]).0, 0);
    wait_for("it to end", || !alive(of("tool")) && !alive(of("codex")));
    assert!(!client.wait_with_output().unwrap().status.success());
    let lost = |payload: &str| payload.contains("observation_lost") && payload.contains("unknown");
    assert!(stored(home).iter().any(|(_, payload)| lost(payload)));
    assert_eq!(new("fake:edit").0, 0);
    drop(up);
}

#[test]
fn a_paused_project_ends_its_turns_and_an_archived_one_comes_back_paused() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = home.join("turns.log");
    let _up = resident(home, &log);
    let run = |args: &[&str]| {
        let out = sei(home, "hang", args);
        let said = text(&out.stdout) + &text(&out.stderr);
        (out.status.success(), said)
    };
    let of_project = |to: &str| run(&["project", to, &project]);
    let new = || {
        let args = ["exec", "--project", &project];
        let pass = ["--pass-env", "FAKE_CODEX", "--pass-env", "FAKE_TURNS_LOG"];
        run(&[&args[..], &pass, &["fake:edit"]].concat())
    };

    let (client, pids) = hanging_exec(home, &project, &log);
    let (fine, said) = of_project("pause");
    assert!(fine && said.contains("  stopped  "), "{said}");
    assert!(!client.wait_with_output().unwrap().status.success());
    assert!(!alive(pids["tool"].as_i64().unwrap()));
    let (fine, said) = new();
    assert!(!fine && said.contains("sei project resume"), "{said}");
    let (_, said) = run(&["estop", "--status"]);
    assert!(
        said.contains(&format!("project {project} is stopped since")),
        "{said}"
    );
    // An agent does not let it go on.
    let mut agent = command(home, "hang", &["project", "resume", &project]);
    assert!(
        !agent
            .env("SEI_CLI_RUN", "1")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(of_project("resume").0);
    let (fine, said) = new();
    assert!(fine, "{said}");

    let (fine, said) = of_project("archive");
    assert!(fine, "{said}");
    assert!(!of_project("pause").0 && !new().0);
    assert!(of_project("restore").0);
    assert!(!new().0, "it comes back paused");
    assert!(of_project("resume").0 && new().0);
}

#[test]
fn what_a_project_works_on_is_said_once_and_an_effort_is_never_lowered() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = home.join("turns.log");
    let _up = resident(home, &log);
    let run = |args: &[&str]| {
        let mut run = command(home, "edit", args);
        let out = run.env("FAKE_TURNS_LOG", &log).output().unwrap();
        let said = text(&out.stdout) + &text(&out.stderr);
        (out.status.success(), said)
    };
    let set = |args: &[&str]| run(&[&["project", "settings", &project], args].concat());
    let new = |args: &[&str]| {
        let _ = fs::remove_file(log.with_extension("log.sent"));
        let pass = ["--pass-env", "FAKE_CODEX", "--pass-env", "FAKE_TURNS_LOG"];
        let done = run(&[
            &["exec", "--project", &project],
            &pass[..],
            args,
            &["fake:edit"],
        ]
        .concat());
        let sent = fs::read_to_string(log.with_extension("log.sent")).unwrap_or_default();
        (done.0, done.1, sent)
    };
    assert!(
        !set(&["--effort", "high"]).0,
        "an effort is one of a harness"
    );
    let (fine, said) = set(&["--name", "Shop", "--harness", "codex", "--effort", "high"]);
    assert!(
        fine && said.contains("Shop") && said.contains("high"),
        "{said}"
    );
    let (fine, said, sent) = new(&[]);
    assert!(fine && sent.contains("effort:high"), "{said}{sent}");
    // Another model gets nothing of what was chosen for the usual one.
    let (fine, said, sent) = new(&["--model", "gpt-old"]);
    assert!(fine && !sent.contains("effort:"), "{said}{sent}");
    let (fine, said, sent) = new(&["--effort", "xhigh"]);
    assert!(!fine && said.contains("takes only low, high"), "{said}");
    assert!(!sent.contains("prompt:"), "{sent}");
    let (fine, said) = set(&["--any-harness", "--after-limit", "off", "--quiet", "on"]);
    assert!(fine && !said.contains("high"), "{said}");
    assert!(!new(&[]).2.contains("effort:"));
}

#[test]
fn a_project_with_a_goal_starts_with_suggestions_and_one_without_asks_nobody() {
    let (dir, _repo, _) = space();
    let home = dir.path();
    let log = home.join("turns.log");
    let _up = resident(home, &log);
    let run = |args: &[&str]| {
        let out = sei(home, "hang", args);
        let said = text(&out.stdout) + &text(&out.stderr);
        (out.status.success(), said)
    };
    let json = |args: &[&str]| -> Value {
        let out = sei(home, "hang", args);
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {args:?}"))
    };
    let place = |name: &str| {
        git_repo(&home.join(name));
        home.join(name).to_str().unwrap().to_owned()
    };
    let shop = place("shop");
    let suggest = |title: &str| {
        let task =
            json!({ "project": "shop", "title": title, "objective": "Look.", "way": "reads" });
        format!("fake:diary sei_propose_task {task}")
    };
    let goal = suggest("Who calls the old interface");
    let begin = ["project", "add", &shop, "--goal", &goal];
    let (fine, said) = run(&begin);
    assert!(!fine && said.contains("nothing was added"), "{said}");
    assert!(!run(&["project", "list"]).1.contains("shop"));

    let (fine, said) = run(&[&begin[..], &["--harness", "codex"]].concat());
    assert!(
        fine && said.contains("Who calls the old interface"),
        "{said}"
    );
    let tasks = || {
        let board = json(&["tasks", "board", "--json"]);
        board
            .as_array()
            .unwrap_or_else(|| panic!("{board}"))
            .clone()
    };
    let first = tasks();
    assert_eq!(first.len(), 1, "{first:?}");
    // The same folder again starts nothing.
    let (fine, said) = run(&[&begin[..], &["--harness", "codex"]].concat());
    assert!(!fine && said.contains("prj_"), "{said}");
    assert_eq!(tasks().len(), 1);

    // Several are approved at once, each as it was read.
    let more = suggest("Move the web page");
    let (fine, said) = run(&["bot", "send", "shop", &more]);
    assert!(fine, "{said}");
    let cards = json(&["feed", "list", "--json"]);
    let cards = cards["cards"]
        .as_array()
        .unwrap_or_else(|| panic!("{cards}"));
    let read: Vec<String> = (cards.iter())
        .filter(|card| card["kind"] == "proposal")
        .map(|card| {
            format!(
                "{}@{}",
                card["work_item_id"].as_str().unwrap(),
                card["version"].as_str().unwrap()
            )
        })
        .collect();
    let [one, two] = &read[..] else {
        panic!("{cards:?}")
    };
    let bare = |read: &str| read.split('@').next().unwrap().to_owned();
    let (fine, said) = run(&["tasks", "approve", &bare(one), &bare(two)]);
    assert!(!fine && said.contains("need the version"), "{said}");
    let edit = ["tasks", "edit", &bare(one), "--title", "Something else"];
    assert!(run(&edit).0);
    let (fine, said) = run(&["tasks", "approve", one, two]);
    assert!(!fine && said.contains("1 of 2 still wait"), "{said}");
    let waits: Vec<_> = (tasks().iter())
        .filter(|task| task["plan_status"] == "draft")
        .map(|task| task["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(waits, [bare(one)]);

    // Without a goal its coordinator is not asked anything.
    let (fine, said) = run(&["project", "add", &place("quiet")]);
    assert!(fine, "{said}");
    assert!(
        run(&["bot", "send", "quiet", "hello"])
            .1
            .contains("choose what this Bot runs on")
    );
}

#[test]
fn what_was_asked_without_a_project_becomes_one_where_it_is() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    let _up = resident(home, &home.join("turns.log"));
    let run = |args: &[&str]| {
        let out = sei(home, "echo", args);
        let said = text(&out.stdout) + &text(&out.stderr);
        (out.status.success(), said)
    };
    let sessions = || -> Vec<Value> {
        let out = sei(home, "echo", &["agents", "--json"]);
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let (projects, bots) = (run(&["project", "list"]).1, run(&["bot", "list"]).1);
    let (fine, said) = run(&["exec", "fake:edit"]);
    assert!(fine, "{said}");
    let all = sessions();
    assert_eq!(all.len(), 1, "{all:?}");
    let id = all[0]["session_id"].as_str().unwrap();
    // What keeps it is shown nowhere.
    assert_eq!(run(&["project", "list"]).1, projects);
    assert_eq!(run(&["bot", "list"]).1, bots);
    let folder = fs::read_dir(home.join("space/loose"));
    let folder = folder.unwrap().next().unwrap().unwrap().path();
    let made = |folder: &Path| -> Vec<_> {
        let all = fs::read_dir(folder).unwrap();
        all.map(|one| one.unwrap().file_name()).collect()
    };
    let before = made(&folder);
    assert!(!before.is_empty(), "the turn wrote nowhere else");

    let mut agent = command(home, "echo", &["project", "adopt", id, "--new", "Found"]);
    let agent = agent.env("SEI_CLI_RUN", "1").output().unwrap();
    assert!(!agent.status.success());
    let (fine, said) = run(&["project", "adopt", id, "--new", "Found"]);
    assert!(fine, "{said}");
    assert!(run(&["project", "list"]).1.contains("Found"));
    let all = sessions();
    assert_eq!((all.len(), all[0]["session_id"].as_str()), (1, Some(id)));
    assert_eq!(made(&folder), before);
    let (fine, said) = run(&["resume", id, "fake:edit"]);
    assert!(fine, "{said}");
    let (fine, said) = run(&["project", "adopt", id, "--into", &project]);
    assert!(!fine && said.contains("stays there"), "{said}");
}

#[test]
fn what_agents_run_stands_still_while_the_disk_is_nearly_full() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = home.join("turns.log");
    let _up = resident(home, &log);
    let (mut client, pids) = hanging_exec(home, &project, &log);
    let still = || ["tool", "codex"].map(|name| stopped(pids[name].as_i64().unwrap()));
    let floor = home.join("floor");
    let needs = |mb: &str| fs::write(&floor, mb).unwrap();
    let next = || {
        let mut next = command(home, "hang", &["daemon", "upgrade", "--wait", "0"]);
        next.env("FAKE_TURNS_LOG", &log)
            .env("SEI_DISK_FLOOR_FILE", &floor);
        let out = next.output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
    };
    let storage = || text(&sei(home, "hang", &["daemon", "status"]).stdout);
    needs("1");
    next();
    needs("999999999");
    wait_for("the work to stand still", || still() == [true, true]);
    assert!(storage().contains("stand still"), "{}", storage());
    needs("1");
    wait_for("the work to go on", || still() == [false, false]);
    assert!(!storage().contains("stand still"), "{}", storage());
    // It can be stopped while it stands still, too.
    needs("999999999");
    next();
    wait_for("the work to stand still again", || still() == [true, true]);
    client.kill().unwrap();
    client.wait().unwrap();
    let tool = pids["tool"].as_i64().unwrap();
    wait_for("the turn to end", || !alive(tool));
}

/// A check that hangs while there is a `hold`, and then says which process it is.
fn holding(home: &Path, of: &str, check: &str) -> String {
    let (hold, pid) = (home.join("hold"), home.join("pid"));
    let (hold, pid) = (hold.display(), pid.display());
    format!(
        "test \"$SEI_CLI_RUN\" != {of} || test ! -e {hold} || {{ echo $$ >{pid}.new; mv {pid}.new {pid}; exec sleep 300; }}; {check}"
    )
}

fn held(home: &Path) -> i64 {
    let pid = home.join("pid");
    wait_for("the check to hang", || pid.exists());
    let of = fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
    fs::remove_file(pid).unwrap();
    of
}

fn stop_and_release(home: &Path, meanwhile: impl FnOnce()) {
    let run = |args: &[&str]| {
        let out = sei(home, "hang", args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    run(&["estop"]);
    meanwhile();
    fs::remove_file(home.join("hold")).unwrap();
    let status: Value = serde_json::from_str(&run(&["estop", "--status", "--json"])).unwrap();
    let at = status["stops"][0]["at"].as_str().unwrap();
    run(&["estop", "--release", "--at", at]);
}

#[test]
fn a_stop_ends_the_check_of_a_delivery_and_nothing_is_delivered() {
    let (_dir, mut w, _demo, _up) = super::deliveries::works();
    let home = w.home.clone();
    w.check = holding(&home, "delivery", &w.check);
    let one = w.completed("One", "echo 1 >one", None);
    let two = w.completed("Two", "echo 2 >two", None);
    assert_eq!(super::tasks::tasks(&home, &["deliver", &one]).0, 0);
    fs::write(home.join("hold"), "").unwrap();
    let asked = command(&home, "hang", &["tasks", "deliver", &two])
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = held(&home);
    stop_and_release(&home, || {
        let out = asked.wait_with_output().unwrap();
        let said = text(&out.stderr);
        assert!(
            !out.status.success() && said.contains("emergency stop"),
            "{said}"
        );
        assert!(!alive(pid));
        assert!(w.cards().is_empty(), "it is no fault of the work");
    });
    assert_eq!(super::tasks::tasks(&home, &["deliver", &two]).0, 0);
}

#[test]
fn a_stop_ends_the_check_of_a_race_which_goes_on_once_it_is_released() {
    let (_dir, t, _up) = super::race::track("2");
    fs::write(t.home.join("hold"), "").unwrap();
    let objective = t.prompt(&[
        ("good", "echo 3 >answer.txt"),
        ("bad", "echo 0 >answer.txt"),
    ]);
    let check = holding(&t.home, "race", "sh tests/strict.sh");
    let args = ["--objective", &objective, "--verify", &check, "Raise it"];
    let task = super::tasks::create(&t.home, &t.project, &args);
    let (code, _, said) = t.race(&task, &["--with", "codex:good,codex:bad", "--no-wait"]);
    assert_eq!(code, 0, "{said}");
    let pid = held(&t.home);
    stop_and_release(&t.home, || {
        wait_for("the check to end", || !alive(pid));
        std::thread::sleep(Duration::from_secs(1));
        assert!(!t.home.join("pid").exists(), "another one was started");
        let race = t.compare(&task);
        assert!(super::race::verdicts(&race).contains(&"checking"), "{race}");
    });
    wait_for("the race to be judged", || {
        super::race::verdicts(&t.compare(&task)) == ["passed", "failed"]
    });
}
