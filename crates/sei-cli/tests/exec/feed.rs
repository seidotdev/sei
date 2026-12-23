//! What waits for a person, and the answers, on this machine and from paired devices.
use super::remote::{configure, paired, run, there};
use super::*;
use serde_json::{Value, json};

fn cards(shown: (i32, String, String)) -> Vec<Value> {
    let (code, shown, said) = shown;
    assert_eq!(code, 0, "{said}");
    let list: Value = serde_json::from_str(&shown).unwrap();
    list["cards"].as_array().unwrap().clone()
}

const LIST: [&str; 3] = ["feed", "list", "--json"];

fn of<'a>(card: &'a Value, key: &str) -> &'a str {
    card[key].as_str().unwrap_or_default()
}

fn respond<'a>(card: &'a Value, choice: &'a str) -> [&'a str; 6] {
    let seen = &of(card, "version")[..8];
    [
        "feed",
        "respond",
        of(card, "card_id"),
        choice,
        "--seen",
        seen,
    ]
}

#[test]
fn closed_card_answer_has_no_effect_and_task_card_goes_to_current_lead() {
    let (dir, repo, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    configure(home, None);
    git_repo(&home.join("other"));
    let other = add(home, &home.join("other"));
    let log = home.join("turns.log");
    let _up = resident(home, &log);
    let (all, _) = paired(home, "all", &[]);
    let (part, _) = paired(home, "part", &["--scope", &project]);
    let (stranger, _) = paired(home, "stranger", &["--scope", &other]);
    let ran = || fs::read_to_string(repo.join("ran.txt")).unwrap_or_default();
    let here = || cards(run(home, &LIST));
    assert!(here().is_empty());

    // A question shows exactly what was asked. Who has no access to it does not learn of it.
    let task = tasks::create(home, &project, &["Release fake:ask"]);
    let (code, _, said) = tasks::run(home, &task, &[]);
    assert_eq!(code, 3, "{said}");
    let card = here().remove(0);
    assert_eq!(
        (of(&card, "kind"), &card["needs_you"]),
        ("gate", &json!(true))
    );
    let details = card["details"].to_string();
    assert!(details.contains("touch ran.txt"), "{details}");
    assert_eq!(card["work_item_id"], task);
    for device in [&all, &part] {
        assert_eq!(
            cards(there(device.path(), &LIST)),
            std::slice::from_ref(&card)
        );
    }
    assert!(cards(there(stranger.path(), &LIST)).is_empty());
    let (_, shown, _) = run(home, &["needs-you"]);
    assert!(
        shown.contains("touch ran.txt") && shown.contains("Approve once"),
        "{shown}"
    );

    // Neither words, nor a device that may not have anything run, nor an agent answers it.
    let words = format!("I approve {}", of(&card, "card_id"));
    turn(
        home,
        &[
            "exec",
            "--project",
            &project,
            &format!("{words} fake:edit x"),
        ],
    );
    let approve = respond(&card, "approve");
    for device in [&part, &stranger] {
        let (code, _, said) = there(device.path(), &approve);
        assert_ne!(code, 0, "{said}");
    }
    // To who may not see it, it is as if there was none.
    let mut made_up = approve;
    made_up[2] = "gat_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let none = there(stranger.path(), &made_up);
    assert!(none.2.contains("there is no such card"), "{}", none.2);
    assert_eq!(there(stranger.path(), &approve), none);
    // Only a device with the whole Space may end an emergency stop, if there is one.
    let release = ["estop", "--release", "--at", "2020-01-01T00:00:00.000Z"];
    assert_eq!(there(all.path(), &release).0, 1);
    assert_eq!(there(part.path(), &release).0, 3);
    let gate = ["gate", "approve", of(&card, "card_id")];
    assert_eq!(there(part.path(), &gate).0, 3);
    let deny = ["gate", "deny", of(&card, "card_id")];
    assert_eq!(there(stranger.path(), &deny).0, 3);
    for args in [&approve[..], &gate] {
        let mut by_agent = command(home, "hang", args);
        let out = by_agent.env("CLAUDECODE", "1").output().unwrap();
        assert!(
            text(&out.stderr).contains("yourself"),
            "{}",
            text(&out.stderr)
        );
    }
    let mut stale = approve;
    stale[5] = "00000000";
    let (code, _, said) = run(home, &stale);
    assert!(code == 1 && said.contains("changed"), "{said}");
    let (code, _, said) = run(home, &respond(&card, "later"));
    assert!(code == 2 && said.contains("approve, deny"), "{said}");
    assert_eq!(here(), std::slice::from_ref(&card));
    assert_eq!(ran(), "");

    // The first answer counts, from wherever it comes. Every later one does nothing.
    let (code, _, said) = there(all.path(), &approve);
    assert_eq!(code, 0, "{said}");
    wait_for("the run to end", || {
        tasks::ended(home, &task) == ["completed"]
    });
    for late in ["deny", "approve"] {
        for (code, _, said) in [
            run(home, &respond(&card, late)),
            there(all.path(), &respond(&card, late)),
        ] {
            assert!(
                code == 1 && said.contains("Nothing was done"),
                "{code} {said}"
            );
        }
    }
    assert_eq!(ran().lines().count(), 1);

    // What it delivered is accepted once. A device with the project may do that.
    let review = here().remove(0);
    assert_eq!(
        (of(&review, "kind"), of(&review, "card_id")),
        ("review", &task[..])
    );
    let (code, _, said) = there(part.path(), &respond(&review, "accept"));
    assert_eq!(code, 0, "{said}");
    let (code, _, said) = run(home, &respond(&review, "cancel"));
    assert!(
        code == 1 && said.contains("Nothing was done"),
        "{code} {said}"
    );
    assert!(here().is_empty());

    // Trying again uses programs and variables of this machine, so it is only done here.
    let check = ["--verify", "test $(cat answer.txt) = 2", "Count fake:count"];
    let task = tasks::create(home, &project, &check);
    assert_eq!(tasks::run(home, &task, &[]).0, 1);
    let failed = cards(there(all.path(), &LIST)).remove(0);
    assert_eq!(of(&failed, "kind"), "failed");
    let retry = respond(&failed, "retry");
    let (code, _, said) = there(all.path(), &retry);
    assert!(code == 1 && said.contains("own machine"), "{code} {said}");
    let (code, _, said) = run(home, &retry);
    assert_eq!(code, 0, "{said}");
    wait_for("the second try", || {
        tasks::ended(home, &task) == ["completed"]
    });
    let review = here().remove(0);
    assert_ne!(review["version"], failed["version"]);
    // It was about a failure that is over.
    let (code, _, said) = run(home, &respond(&failed, "cancel"));
    assert!(code == 1 && said.contains("changed"), "{code} {said}");
    assert_eq!(run(home, &respond(&review, "accept")).0, 0);
}

#[test]
fn a_paused_queue_and_two_goals_that_contradict_each_other_are_decided_on_their_cards() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = home.join("turns.log");
    let _up = resident(home, &log);
    let good = |args: &[&str]| {
        let (code, shown, said) = run(home, args);
        assert_eq!(code, 0, "{args:?}: {said}");
        shown
    };
    let here = || cards(run(home, &LIST));
    let running = busy(home, &project, "fake:hang first", &log);
    queued(home, &running, "fake:edit second");
    good(&["stop", &running]);
    let card = here().remove(0);
    assert_eq!(
        (of(&card, "kind"), of(&card, "card_id")),
        ("queue", &running[..])
    );
    good(&respond(&card, "resume"));
    wait_for("what waited to be sent", || {
        sent(&log)
            .iter()
            .any(|line| line.contains("fake:edit second"))
    });
    wait_for("the card to go", || here().is_empty());

    let goal = |title| tasks::create(home, &project, &["--kind", "goal", title]);
    let (fast, small) = (goal("Fast"), goal("Small"));
    let part = |goal: &str, title| tasks::create(home, &project, &["--goal", goal, title]);
    let (copy, shrink) = (
        part(&fast, "Copy it fake:edit a"),
        part(&small, "Shrink it fake:edit b"),
    );
    let bot = [
        "bot",
        "create",
        "lead",
        "--specialty",
        "Leads.",
        "--harness",
        "codex",
        "--projects",
        &project,
    ];
    good(&bot);
    let conflict = json!({
        "first": { "goal": fast, "tasks": [copy], "demand": "copy the parser" },
        "second": { "goal": small, "tasks": [shrink], "demand": "keep one parser" },
    });
    for _ in 0..2 {
        good(&[
            "bot",
            "send",
            "lead",
            &format!("fake:diary sei_report_conflict {conflict}"),
        ]);
    }
    let card = here().remove(0);
    assert_eq!(here().len(), 1);
    let details = card["details"].to_string();
    assert!(details.contains("copy the parser") && details.contains("keep one parser"));
    let (code, _, said) = tasks::run(home, &copy, &[]);
    assert!(code == 1 && said.contains("contradict"), "{said}");
    good(&respond(&card, &small));
    assert!(here().is_empty());
    let (code, _, said) = tasks::run(home, &copy, &[]);
    assert!(code == 1 && said.contains("closed"), "{said}");
    let (code, _, said) = tasks::run(home, &shrink, &[]);
    assert_eq!(code, 0, "{said}");
}
