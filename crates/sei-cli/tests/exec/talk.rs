//! What agents tell and ask each other, through the real CLI, daemon and Worker.
use super::{
    tasks::{create, ended, ready, run, tasks},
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
    fs::write(room.join("answers"), answer.to_string()).unwrap();
    let first = asks("Fix it");
    assert_eq!(run(dir, &first, &["--no-wait"]).0, 0);
    wait_for("the answer to be used", || {
        ended(dir, &first) == ["completed"]
    });
    let sent = fs::read_to_string(log.with_extension("log.sent")).unwrap();
    let on = sent.rsplit("prompt:").next().unwrap();
    assert!(
        on.contains("It is wide_lock.") && on.contains("what you waited for is settled"),
        "{on}"
    );
    // It was made from what the other one found and did, and from nothing else.
    let asked = fs::read_to_string(room.join("asked")).unwrap();
    assert!(
        asked.contains("holds it for 2 s") && asked.contains("<record>") && !asked.contains(SECRET),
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

    assert!(good(&["talk", "end", grant]).contains("Nothing was changed"));
    good(&["talk", "end", grant, "--yes"]);
    assert!(
        !sei(dir, "hang", &["talk", "end", grant, "--yes"])
            .status
            .success()
    );
    run(dir, &asks("Too late"), &[]);
    assert!(said().contains("does not let you talk"), "{}", said());
}
