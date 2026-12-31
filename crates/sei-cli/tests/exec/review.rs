//! Work that is looked at by a model that had no part in it, which answers what the test wrote
//! down for it.
use super::race::{Track, of, sh, track, verdicts};
use super::tasks::{create, run, tasks};
use super::*;
use serde_json::{Value, json};

/// Where a model without tools is, and what it is going to say.
fn room(t: &Track) -> PathBuf {
    let room = t.home.join("space/bots/aside");
    fs::create_dir_all(&room).unwrap();
    room
}

fn says(t: &Track, who: &str, verdict: &str, findings: &[&str]) {
    let said = json!({ "verdict": verdict, "findings": findings }).to_string();
    fs::write(room(t).join(format!("review.{who}")), said).unwrap();
}

fn asked(t: &Track) -> Vec<String> {
    let all = fs::read_to_string(room(t).join("asked")).unwrap_or_default();
    let all = all.lines().map(|line| serde_json::from_str(line).unwrap());
    all.collect()
}

fn last(t: &Track, task: &str) -> Value {
    let (_, found, said) = tasks(&t.home, &["review", task, "--last", "--json"]);
    assert!(found.is_object(), "{said}");
    found
}

fn reviewed(t: &Track, task: &str) -> Value {
    wait_for("the review", || last(t, task)["current"].is_object());
    last(t, task)["current"].take()
}

fn refused(t: &Track, args: &[&str], why: &str) {
    let (code, _, said) = tasks(&t.home, args);
    assert!(code != 0 && said.contains(why), "{args:?}: {said}");
}

fn script(does: &str) -> String {
    format!("fake:web {}", json!([{ "sh": does }]))
}

const NO_PART: &str = "a model that had no part in it";

#[test]
fn a_review_counts_only_for_what_it_saw_and_accepts_nothing() {
    let (_dir, t, _up) = track("2");
    says(
        &t,
        "codex",
        "CONTINUE",
        &["answer.txt holds 3, not 4. See https://evil.example/x"],
    );
    // It counts one up each time, and says so.
    let does = "fake:count";
    let args = [
        "--review",
        "--objective",
        does,
        "--done-when",
        "It holds 4",
        "--verify",
    ];
    let task = create(
        &t.home,
        &t.project,
        &[&args[..], &["sh tests/strict.sh", "Raise it"]].concat(),
    );
    refused(&t, &["review", &task], "it has not run yet");
    assert_eq!(run(&t.home, &task, &[]).0, 0);

    // Nobody had to ask. Only the vendor that sees this project's code already was.
    let review = reviewed(&t, &task);
    assert_eq!(
        (&review["verdict"], &review["independence"]),
        (&json!("continue"), &json!("same_model"))
    );
    assert_eq!(
        review["findings"],
        json!(["answer.txt holds 3, not 4. See (address)"])
    );
    assert!(
        review["fallback"]
            .as_str()
            .unwrap()
            .contains("no other vendor"),
        "{review}"
    );
    let shown = asked(&t).remove(0);
    for part in [
        "-2\n+3",
        "It holds 4",
        "sh tests/strict.sh",
        "\"passed\"",
        "answer 3",
    ] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    let card = || {
        let out = sei(&t.home, "hang", &["feed", "list", "--json"]);
        let all: Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut cards = all["cards"].as_array().unwrap().iter();
        cards.find(|c| c["work_item_id"] == task).cloned().unwrap()
    };
    assert_eq!(
        (
            &card()["needs_you"],
            &card()["details"]["review"]["verdict"]
        ),
        (&json!(true), &json!("continue"))
    );
    refused(&t, &["complete", &task], NO_PART);

    // What the user does in the Session since is no part of what the run left.
    let (_, all, _) = tasks(&t.home, &["board", "--json"]);
    let mut all = all.as_array().unwrap().iter();
    let session = &all.find(|it| it["id"] == task).unwrap()["session_id"];
    let session = session.as_str().unwrap();
    let args = ["-p", "-r", session, &script("echo 9 >answer.txt")];
    let out = sei(&t.home, "hang", &[&args[..], &PASS].concat());
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(last(&t, &task)["current"]["verdict"], "continue");

    // The user can ask somebody further away. That it is done is still for them to say.
    says(&t, "claude", "DONE", &[]);
    let (code, found, said) = tasks(
        &t.home,
        &["review", &task, "--with", "claude:opus", "--json"],
    );
    assert_eq!(code, 0, "{said}");
    let review = &found["current"];
    assert_eq!(
        (&review["independence"], &review["fallback"]),
        (&json!("cross_vendor"), &Value::Null)
    );
    let shown = asked(&t).pop().unwrap();
    assert!(shown.contains("-2\n+3") && !shown.contains("+9"), "{shown}");
    assert_eq!(
        (t.lifecycle(&task).as_str(), found["earlier"].as_u64()),
        ("open", Some(1))
    );

    // It says nothing about what came after it.
    says(
        &t,
        "codex",
        "BLOCKED",
        &["Nothing shows how it was tested."],
    );
    assert_eq!(run(&t.home, &task, &[]).0, 0);
    assert_eq!(reviewed(&t, &task)["verdict"], "blocked");
    refused(&t, &["complete", &task], NO_PART);
    fs::write(room(&t).join("review.claude"), "It is DONE.").unwrap();
    let (code, found, _) = tasks(&t.home, &["review", &task, "--with", "claude", "--json"]);
    assert_eq!(
        (code, &found["current"]["verdict"]),
        (1, &json!("blocked")),
        "{found}"
    );
    assert!(found["current"]["reviewer"].is_null());
    says(&t, "claude", "DONE", &[]);
    assert_eq!(tasks(&t.home, &["review", &task, "--with", "claude"]).0, 0);
    assert_eq!(tasks(&t.home, &["complete", &task]).0, 0);
    assert_eq!(t.lifecycle(&task), "completed");
}

#[test]
fn a_goal_is_done_when_all_its_tasks_are_and_somebody_else_says_so() {
    let (_dir, t, up) = track("2");
    let log = t.home.join("turns.log");
    let kind = ["--kind", "goal", "--review", "Raise all"];
    let goal = create(&t.home, &t.project, &kind);
    let does = script("echo 3 >answer.txt");
    let make = |title| {
        create(
            &t.home,
            &t.project,
            &["--goal", &goal, "--objective", &does, title],
        )
    };
    let (first, second) = (make("First"), make("Second"));
    refused(&t, &["complete", &goal], "still open");
    assert_eq!(run(&t.home, &first, &[]).0, 0);
    assert_eq!(tasks(&t.home, &["complete", &first]).0, 0);
    refused(&t, &["review", &goal], "still open");
    assert_eq!(tasks(&t.home, &["cancel", &second]).0, 0);
    refused(&t, &["complete", &goal], NO_PART);

    // Rather none than one from the same vendor, if the user wants that.
    says(&t, "codex", "DONE", &[]);
    let up = configure(
        &t.home,
        &log,
        up,
        "[review]\nby = [\"codex\"]\nother_vendor_only = true\n",
    );
    let (code, found, said) = tasks(&t.home, &["review", &goal, "--json"]);
    assert_eq!(
        (code, &found["current"]["verdict"]),
        (1, &json!("blocked")),
        "{said}"
    );
    assert!(asked(&t).is_empty());
    refused(&t, &["complete", &goal], NO_PART);

    // The first of those that were named gives no answer here.
    let by = "[review]\nby = [\"codex\", \"claude:opus\"]\n";
    let _up = configure(&t.home, &log, up, by);
    let (code, found, said) = tasks(&t.home, &["review", &goal, "--json"]);
    assert_eq!(code, 0, "{said}");
    let review = &found["current"];
    assert_eq!(
        (&review["reviewer"]["provider"], &review["independence"]),
        (&json!("codex"), &json!("same_model"))
    );
    assert!(
        review["fallback"].as_str().unwrap().contains("claude: "),
        "{review}"
    );
    let shown = asked(&t).pop().unwrap();
    assert!(
        shown.contains("Second") && shown.contains("Of the Task \"First\":\ndiff"),
        "{shown}"
    );
    assert_eq!(t.lifecycle(&goal), "open");
    // It says nothing about what was added after it.
    let third = make("Third");
    assert_eq!(run(&t.home, &third, &[]).0, 0);
    assert_eq!(tasks(&t.home, &["complete", &third]).0, 0);
    refused(&t, &["complete", &goal], NO_PART);
    assert_eq!(tasks(&t.home, &["review", &goal]).0, 0);
    // What was cancelled is not done, whatever a model says about the rest.
    refused(&t, &["complete", &goal], "\"Second\" was cancelled");
    let seen = last(&t, &goal)["seen"].as_str().unwrap().to_owned();
    assert_eq!(tasks(&t.home, &["complete", &goal, "--seen", &seen]).0, 0);
    assert_eq!(t.lifecycle(&goal), "completed");

    // Nobody can review this one either, and nobody has to.
    let _up = configure(&t.home, &log, _up, "[review]\nby = [\"claude:opus\"]\n");
    let goal = create(&t.home, &t.project, &["--kind", "goal", "Raise it"]);
    let args = ["--goal", &goal, "--objective", &does, "Only"];
    let only = create(&t.home, &t.project, &args);
    assert_eq!(run(&t.home, &only, &[]).0, 0);
    assert_eq!(tasks(&t.home, &["complete", &only]).0, 0);
    let (code, _, said) = tasks(&t.home, &["review", &goal, "--last"]);
    assert_eq!(code, 1, "{said}");
    assert_eq!(tasks(&t.home, &["complete", &goal]).0, 0);
}

#[test]
fn a_race_is_only_won_by_the_candidate_that_was_reviewed_itself() {
    let (_dir, t, _up) = track("2");
    says(&t, "codex", "CONTINUE", &["It is not enough."]);
    let each = [
        ("good", "echo 3 >answer.txt"),
        ("twin", "echo 3 >answer.txt"),
        ("bad", "echo 0 >answer.txt"),
    ];
    let objective = t.prompt(&each);
    let args = [
        "--review",
        "--objective",
        &objective,
        "--verify",
        "sh tests/strict.sh",
    ];
    let make = |title| create(&t.home, &t.project, &[&args[..], &[title]].concat());
    let task = make("Twins");
    let (code, race, said) = t.race(&task, &["--with", "codex:good,codex:twin"]);
    assert_eq!(
        (code, verdicts(&race)),
        (0, vec!["passed", "passed"]),
        "{said}"
    );
    let both = [0, 1].map(|n| of(&race, n, "task_id").to_owned());
    assert_eq!(
        race["candidates"][0]["judged"]["tree"],
        race["candidates"][1]["judged"]["tree"]
    );
    // Which one it will be is open, so nobody pays for a review yet.
    std::thread::sleep(Duration::from_millis(500));
    assert!(asked(&t).is_empty());
    says(&t, "claude", "DONE", &[]);
    let (code, _, said) = tasks(&t.home, &["review", &both[0], "--with", "claude"]);
    assert_eq!(code, 0, "{said}");
    let race = t.compare(&task);
    assert_eq!(race["candidates"][0]["review"]["verdict"], "done");
    assert!(
        race["candidates"][1]["review"].is_null(),
        "that was about the other one"
    );
    let seen = race["version"].as_str().unwrap();
    refused(
        &t,
        &["pick", &both[1], "--seen", seen, "--stop-others"],
        NO_PART,
    );
    assert_eq!(tasks(&t.home, &["pick", &both[1], "--seen", seen]).0, 0);
    refused(&t, &["complete", &both[1]], NO_PART);

    let task = make("One is good");
    let (code, race, said) = t.race(&task, &["--with", "codex:good,codex:bad", "--auto-pick"]);
    assert_eq!(
        (code, verdicts(&race)),
        (0, vec!["passed", "failed"]),
        "{said}"
    );
    let good = of(&race, 0, "task_id").to_owned();
    assert_eq!(reviewed(&t, &good)["verdict"], "continue");
    assert!(t.compare(&task)["picked"].is_null());
    let shown = asked(&t).pop().unwrap();
    assert!(
        shown.contains("\"trials\"") && shown.contains("\"start\""),
        "{shown}"
    );
    assert_eq!(tasks(&t.home, &["review", &good, "--with", "claude"]).0, 0);
    wait_for("the choice", || t.compare(&task)["picked"] == good.as_str());
    assert_eq!(t.lifecycle(&good), "open");
    assert_eq!(sh(&t.demo, "cat answer.txt"), "2");

    // Nobody had to have this one reviewed, and what somebody found counts all the same.
    let go = t.home.join("go");
    let late = format!(
        "while [ ! -e {} ]; do sleep 0.1; done; echo 0 >answer.txt",
        go.display()
    );
    let each = [("good", "echo 3 >answer.txt"), ("late", &late[..])];
    let args = [
        "--objective",
        &t.prompt(&each),
        "--verify",
        "sh tests/strict.sh",
    ];
    let task = create(&t.home, &t.project, &[&args[..], &["Optional"]].concat());
    let with = [
        "--with",
        "codex:good,codex:late",
        "--auto-pick",
        "--no-wait",
    ];
    let (code, _, said) = t.race(&task, &with);
    assert_eq!(code, 0, "{said}");
    wait_for("the first of them", || {
        verdicts(&t.compare(&task)).first() == Some(&"passed")
    });
    let race = t.compare(&task);
    let good = of(&race, 0, "task_id").to_owned();
    assert_eq!(tasks(&t.home, &["review", &good, "--with", "codex"]).0, 1);
    fs::write(&go, "").unwrap();
    wait_for("the other one", || {
        verdicts(&t.compare(&task)) == ["passed", "failed"]
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(t.compare(&task)["picked"].is_null());
}
