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
