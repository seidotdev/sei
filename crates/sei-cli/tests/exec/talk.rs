//! What agents tell and ask each other, through the real CLI, daemon and Worker.
use super::{
    tasks::{crash, create, ended, ready, run, tasks},
    *,
};
use serde_json::{Value, json};

#[test]
fn who_asks_another_one_and_waits_goes_on_with_what_that_one_may_tell() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let good = |args: &[&str]| {
        let out = sei(dir, "hang", args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    let goal = create(dir, &project, &["--kind", "goal", "Narrow the lock"]);
    let found = json!({ "title": "The write lock", "summary": "wide_lock holds it for 2 s" });
    let of_goal = |objective: &str, title: &str| {
        let args = ["--goal", &goal, "--objective", objective, title];
        create(dir, &project, &args)
    };
    let other = of_goal(
        &format!("fake:diary sei_share_finding {found}"),
        "Measure it",
    );
    assert_eq!(run(dir, &other, &[]).0, 0);

    // To look first changes nothing.
    let shown = good(&["talk", "allow", "--goal", &goal]);
    assert!(
        shown.contains("Narrow the lock") && shown.contains("Nothing was changed"),
        "{shown}"
    );
    let ask = json!({ "to": other, "text": "Which lock is it?", "ask": true, "wait": true });
    let asks = |title: &str| of_goal(&format!("fake:diary sei_team {ask}"), title);
    let refused = asks("Too early");
    run(dir, &refused, &[]);
    let said = || fs::read_to_string(log.with_extension("log.diary")).unwrap();
    assert!(said().contains("does not let you talk"), "{}", said());

    let allowed = good(&["talk", "allow", "--goal", &goal, "--yes"]);
    let grant = allowed.split_whitespace().next().unwrap();
    let room = dir.join("space/bots/aside");
    fs::create_dir_all(&room).unwrap();
    let answer = json!({ "can": true, "text": "It is wide_lock.", "used": [], "pass_on": null });
    let first = asks("Fix it");
    assert_eq!(run(dir, &first, &["--no-wait"]).0, 0);
    // The daemon dies while one waits and nobody could answer yet. Nothing of that is lost or done twice.
    let db = || rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    let waits = "SELECT count(*) FROM talk_messages WHERE state='open' AND tries=1";
    wait_for("the first try", || {
        let one = db().query_row(waits, [], |r| r.get::<_, i64>(0));
        one.is_ok_and(|one| one == 1)
    });
    crash(dir);
    fs::write(room.join("answers"), answer.to_string()).unwrap();
    let soon = "UPDATE talk_messages SET again_at=NULL WHERE state='open'";
    assert_eq!(db().execute(soon, []).unwrap(), 1);
    let up = command(dir, "hang", &["daemon", "start"])
        .env("FAKE_TURNS_LOG", &log)
        .env("SYNTH_SECRET", SECRET)
        .output()
        .unwrap();
    assert!(up.status.success(), "{}", text(&up.stderr));
    wait_for("the answer to be used", || {
        ended(dir, &first) == ["completed"]
    });
    let sent = fs::read_to_string(log.with_extension("log.sent")).unwrap();
    let on = sent.rsplit("prompt:").next().unwrap();
    assert!(
        on.contains("It is wide_lock.") && on.contains("what you waited for is settled"),
        "{on}"
    );
    // It was made from what the other one found, and from nothing else.
    let asked = fs::read_to_string(room.join("asked")).unwrap();
    assert!(
        asked.contains("holds it for 2 s") && !asked.contains(SECRET),
        "{asked}"
    );
    let all = good(&["talk", "list", "--json"]);
    let all: Value = serde_json::from_str(&all).unwrap();
    assert_eq!(all["messages"][0]["state"], "answered");
    let (_, board, _) = tasks(dir, &["board", "--json"]);
    let first = board
        .as_array()
        .unwrap()
        .iter()
        .find(|one| one["id"] == json!(first));
    assert_eq!(first.unwrap()["runs"].as_array().unwrap().len(), 1);

    // Nobody waits for an answer any more once it may not be given, so what makes it stops.
    fs::write(room.join("holds"), "").unwrap();
    let last = asks("Fix it, too");
    assert_eq!(run(dir, &last, &["--no-wait"]).0, 0);
    let pids = room.join("turns.log.pids");
    wait_for("it to be answered", || pids.exists());
    let pids: Value = serde_json::from_str(&fs::read_to_string(pids).unwrap()).unwrap();
    assert!(alive(pids["codex"].as_i64().unwrap()));
    assert!(good(&["talk", "end", grant]).contains("Nothing was changed"));
    good(&["talk", "end", grant, "--yes"]);
    for one in ["codex", "tool"] {
        wait_for("it to stop", || !alive(pids[one].as_i64().unwrap()));
    }
    assert!(
        !sei(dir, "hang", &["talk", "end", grant, "--yes"])
            .status
            .success()
    );
    run(dir, &asks("Too late"), &[]);
    assert!(said().contains("does not let you talk"), "{}", said());
}

#[test]
fn two_halves_that_each_pass_are_not_the_whole_until_something_tried_them_together() {
    let (dir, _repo, old) = space();
    let home = dir.path();
    allow(home, &old, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    git_repo(&home.join("other"));
    let new = add(home, &home.join("other"));
    allow(home, &new, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let _up = resident(home, &home.join("turns.log"));
    let good = |args: &[&str]| {
        let (code, said, why) = remote::run(home, args);
        assert_eq!(code, 0, "{args:?}: {why}");
        said
    };
    let both = format!("{old},{new}");
    good(&[
        "bot",
        "create",
        "porter",
        "--specialty",
        "Ports.",
        "--harness",
        "codex",
        "--projects",
        &both,
    ]);
    let bot: Value = serde_json::from_str(&good(&["bot", "status", "porter", "--json"])).unwrap();
    let bot = bot["id"].as_str().unwrap();
    let diary = home.join("space/bots").join(bot).join("turns.log.diary");

    let goal = create(home, &old, &["--kind", "goal", "Port it to Rust"]);
    let part = |project: &str, check: &str, title: &str| {
        let args = [
            &["--goal", &goal, "--verify", check, "--no-review"][..],
            &["--objective", "fake:edit", title],
        ]
        .concat();
        create(home, project, &args)
    };
    let of_old = part(&old, "true", "What the old one does");
    let of_new = part(&new, "true", "The new one");
    let leads = |id: &str| {
        let plan = good(&["tasks", "lead", id, "porter"]);
        if let Some(seen) = plan.split("--seen ").nth(1) {
            good(&["tasks", "lead", id, "porter", "--seen", seen.trim()]);
        }
    };
    for id in [&goal, &of_old, &of_new] {
        leads(id);
    }
    let complete = || {
        let (code, _, why) = tasks(home, &["complete", &goal]);
        (code, why)
    };
    let says = |tool: &str, what: Value| {
        good(&[
            "bot",
            "send",
            "porter",
            "--goal",
            &goal,
            &format!("fake:diary {tool} {what}"),
        ]);
        fs::read_to_string(&diary).unwrap()
    };
    let checked = |by: &[&str], missing: &[&str]| {
        let board = says("sei_board", json!({ "task": goal }));
        let board: Value = serde_json::from_str(board.lines().last().unwrap()).unwrap();
        let board = board["contentItems"][0]["text"].as_str().unwrap();
        let board: Value = serde_json::from_str(board).unwrap();
        let of_goal = |one: &&Value| one["id"] == json!(goal);
        let review = board["tasks"].as_array().unwrap().iter().find(of_goal);
        let version = &review.unwrap()["review"]["version"];
        let what = json!({ "work": goal, "version": version, "done": missing.is_empty(), "shown_by": by,
            "missing": missing });
        let said = says("sei_check_whole", what);
        said.lines().last().unwrap().to_owned()
    };
    let finds = |by: &[&str], missing: &[&str]| {
        let last = checked(by, missing);
        assert!(last.contains("Only the user completes a Goal"), "{last}");
    };

    for id in [&of_old, &of_new] {
        assert_eq!(run(home, id, &[]).0, 0);
    }
    let (code, why) = complete();
    assert!(code != 0 && why.contains("did not say yet"), "{why}");
    finds(&[], &["nothing ran both for the same exit code"]);
    let (code, why) = complete();
    assert!(code != 0 && why.contains("same exit code"), "{why}");

    // What tries both finds that they differ. Only that is done again.
    let fits = home.join("fits");
    let check = format!("test -e {}", fits.display());
    let together = part(&new, &check, "Both together");
    leads(&together);
    assert_ne!(run(home, &together, &[]).0, 0);
    let refused = complete();
    assert_ne!(refused.0, 0, "{}", refused.1);
    fs::write(&fits, "").unwrap();
    assert_eq!(run(home, &together, &[]).0, 0);
    let (code, why) = complete();
    assert!(code != 0 && why.contains("did not say yet"), "{why}");
    finds(&[&together], &[]);
    // What it only sees handed in for the Goal shows it too. All else gets the same answer.
    let aside = create(home, &new, &["Something else"]);
    good(&["bot", "set", "porter", "--unbind", &new, "--reads", &new]);
    let no = checked(&["art_nothing@1"], &[]);
    assert!(no.contains("name in `shown_by` only"), "{no}");
    assert_eq!(checked(&[&aside], &[]), no);
    finds(&[&together], &[]);
    let (_, board, _) = tasks(home, &["board", "--json"]);
    let one = |id: &str| {
        let all = board.as_array().unwrap().iter();
        all.clone().find(|one| one["id"] == json!(id)).unwrap()
    };
    assert_eq!(one(&goal)["lifecycle"], "open");
    assert_eq!(one(&of_old)["runs"].as_array().unwrap().len(), 1);
    let (code, why) = complete();
    assert_eq!(code, 0, "{why}");
}
