//! What Tasks left, brought to a branch, through the real CLI, daemon and Git.
use super::tasks::{create, ready, run, tasks};
use super::*;
use serde_json::{Value, json};

fn answer(home: &Path, args: &[&str]) -> Value {
    let out = sei(home, "hang", args);
    assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap_or_default()
}

/// Accept it as its card shows it, with a check that did not pass on it.
pub fn accept(home: &Path, task: &str) {
    let cards = answer(home, &["feed", "list", "--json"]);
    let cards = cards.as_array().or(cards["cards"].as_array()).unwrap();
    let card = cards.iter().find(|card| card["card_id"] == *task).unwrap();
    assert_eq!(card["details"]["unchecked"], true, "{card}");
    let seen = card["version"].as_str().unwrap();
    let (code, _, said) = tasks(home, &["complete", task, "--seen", seen]);
    assert_eq!(code, 0, "{said}");
}

fn sh(dir: &Path, script: &str) -> String {
    let out = Command::new("sh")
        .args(["-ec", script])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{script}: {}", text(&out.stderr));
    text(&out.stdout).trim().to_owned()
}

pub struct Works {
    pub home: PathBuf,
    pub project: String,
    pub check: String,
}

impl Works {
    /// A Task whose one run does `script` in a checkout of its own, or goes on from another Task.
    fn task(&self, title: &str, script: &str, on: Option<&str>) -> String {
        let home = &self.home;
        let objective = format!("fake:web {}", json!([{ "sh": script }]));
        let args = ["--objective", &objective, "--verify", &self.check, title];
        let task = create(home, &self.project, &args);
        let made;
        let place = match on {
            Some(on) => ["--on", on],
            None => {
                made = answer(
                    home,
                    &["workspace", "new", &self.project, "--checkout", "worktree"],
                );
                [
                    "--workspace",
                    made["workspace"]["workspace_id"].as_str().unwrap(),
                ]
            }
        };
        let (code, _, said) = run(home, &task, &place);
        assert_eq!(code, 0, "{title}: {said}");
        task
    }

    pub fn completed(&self, title: &str, script: &str, on: Option<&str>) -> String {
        let task = self.task(title, script, on);
        answer(&self.home, &["tasks", "complete", &task]);
        task
    }

    fn checks(&self) -> usize {
        let log = fs::read_to_string(self.home.join("checks")).unwrap_or_default();
        log.lines().count()
    }

    pub fn cards(&self) -> Vec<Value> {
        let all = answer(&self.home, &["feed", "list", "--json"]);
        let all = all["cards"].as_array().unwrap().clone();
        all.into_iter()
            .filter(|c| c["kind"] == "delivery")
            .collect()
    }

    pub fn lines(&self) -> PathBuf {
        let dir = format!("space/deliveries/{}.git", self.project);
        self.home.join(dir)
    }

    fn line(&self) -> String {
        sh(&self.lines(), "git rev-parse refs/sei/integration/main")
    }
}

pub fn works() -> (tempfile::TempDir, Works, PathBuf, Resident) {
    let (dir, project, _log, up) = ready();
    let home = dir.path().to_owned();
    let demo = home.join("demo");
    sh(
        &demo,
        "git branch -M main; git config user.name N; git config user.email n@e
        echo 1 >low; echo 10 >high; git add .; git commit -qm limits",
    );
    let check = format!(
        "echo ran >>{}; test $(cat low) -le $(cat high)",
        home.join("checks").display()
    );
    let works = Works {
        home,
        project,
        check,
    };
    (dir, works, demo, up)
}

#[test]
fn verified_deliverable_is_rechecked_once_before_landing_and_stale_evidence_blocks_it() {
    let (_dir, w, demo, _up) = works();
    let home = &w.home;
    let state = || {
        sh(
            &demo,
            "git show-ref --heads main; git status --porcelain; git ls-files -s; cat low high",
        )
    };
    let before = state();
    let low = w.task("Raise low", "echo 8 >low", None);
    let (code, _, said) = tasks(home, &["deliver", &low]);
    assert!(code == 1 && said.contains("not completed"), "{said}");
    answer(home, &["tasks", "complete", &low]);
    let high = w.completed("Lower high", "echo 5 >high", None);
    assert_eq!(w.checks(), 2);

    // It will be there exactly as it was checked.
    let done = answer(home, &["tasks", "deliver", &low, "--json"]);
    assert_eq!(
        (&done["state"], &done["line"]),
        (&json!("sent"), &json!("main"))
    );
    assert_eq!(done["files"][0]["path"], "low", "{done}");
    assert_eq!(w.checks(), 2);
    let first = w.line();
    assert_eq!(done["commit"], first.as_str());

    // Both are good, and both together are not.
    let (code, _, said) = tasks(home, &["deliver", &high]);
    assert!(code == 1 && said.contains("the check exited 1"), "{said}");
    assert_eq!((w.checks(), w.line()), (3, first.clone()));
    let cards = w.cards();
    assert_eq!(cards.len(), 1);
    assert!(cards[0]["title"].as_str().unwrap().contains("Lower high"));
    let (id, version) = (
        cards[0]["card_id"].as_str().unwrap(),
        cards[0]["version"].as_str().unwrap(),
    );
    answer(home, &["feed", "respond", id, "seen", "--seen", version]);
    assert!(w.cards().is_empty());
    let clash = w.completed("Raise it too", "echo 7 >low", None);
    let (code, _, said) = tasks(home, &["deliver", &clash]);
    assert!(
        code == 1 && said.contains("same places") && said.contains("low"),
        "{said}"
    );
    assert_eq!(w.checks(), 4, "only its own run was checked");

    // Another one goes together with it.
    let more = w.completed("Add more", "echo x >more", None);
    let done = answer(home, &["tasks", "deliver", &more, "--json"]);
    assert_eq!(done["state"], "sent", "{done}");
    assert_eq!(w.checks(), 6);
    assert_eq!(
        sh(&w.lines(), &format!("git rev-parse {}^1", w.line())),
        first
    );
    let again = answer(home, &["tasks", "deliver", &more, "--json"]);
    assert_eq!(again["state"], "there");

    // Nothing of the user's moved, and nothing that was only there for a check is left.
    assert_eq!(state(), before);
    let left = sh(
        &demo,
        "git for-each-ref refs/sei/checks 'refs/heads/sei/check-*'; git worktree list | grep check- || :",
    );
    assert_eq!(left, "");

    // The user brings their branch there, if they saw what they get.
    let there = answer(home, &["project", "apply", &w.project, "--json"]);
    assert_eq!(there["files"].as_array().unwrap().len(), 2, "{there}");
    let apply = |commit: &str| {
        sei(
            home,
            "hang",
            &["project", "apply", &w.project, "--commit", commit],
        )
    };
    let old = apply(&first);
    assert!(
        !old.status.success() && text(&old.stderr).contains("since"),
        "{}",
        text(&old.stderr)
    );
    assert_eq!(state(), before);
    let commit = there["commit"].as_str().unwrap();
    sh(&demo, "git switch -q -c aside");
    let args = ["project", "apply", &w.project, "--line", "main", "--commit"];
    let off = sei(home, "hang", &[&args[..], &[commit]].concat());
    assert!(!off.status.success());
    let said = text(&off.stderr);
    assert!(said.contains("not on main"), "{said}");
    sh(&demo, "git switch -q main; git branch -d aside");
    assert_eq!(state(), before);
    assert!(apply(commit).status.success());
    assert_eq!(
        sh(
            &demo,
            "git rev-parse main; git status --porcelain; cat low high more"
        ),
        format!("{commit}\n8\n10\nx")
    );
}

#[test]
fn a_check_that_was_changed_after_the_run_decides_whether_the_same_files_are_delivered() {
    let (_dir, w, _demo, _up) = works();
    let home = &w.home;
    let deliver = |title: &str, script: &str, check: &str| {
        let task = w.task(title, script, None);
        let check = format!("echo ran >>{}; {check}", home.join("checks").display());
        answer(home, &["tasks", "edit", &task, "--verify", &check]);
        accept(home, &task);
        let ran = w.checks();
        let (code, out, said) = tasks(home, &["deliver", &task, "--json"]);
        assert_eq!(w.checks(), ran + 1, "{title}: {out}{said}");
        (code, out, said)
    };
    let (code, _, said) = deliver("Bad", "echo 8 >low", "test $(cat low) = 7");
    assert!(
        code == 1 && said.contains("another check since it ran"),
        "{said}"
    );
    let (code, out, said) = deliver("Good", "echo 7 >low", "test $(cat low) = 7");
    assert!(code == 0 && out["check"]["again"] == true, "{out}{said}");
}

#[test]
fn work_that_was_begun_early_waits_for_what_it_is_built_on() {
    let (_dir, w, demo, _up) = works();
    let home = &w.home;
    let api = w.completed("The API", "echo api >api", None);
    let client = w.completed("The client", "cat api >client", Some(&api));
    let (code, _, said) = tasks(home, &["deliver", &client]);
    assert!(code == 1 && said.contains(&api), "{said}");
    assert!(w.cards().is_empty(), "nothing was tried");
    for task in [&api, &client] {
        let done = answer(home, &["tasks", "deliver", task, "--json"]);
        assert_eq!(done["state"], "sent", "{done}");
    }
    assert_eq!(
        sh(&w.lines(), &format!("git show {}:client", w.line())),
        "api"
    );
    assert!(!demo.join("api").exists());
}

#[test]
fn a_delivery_that_nobody_saw_the_end_of_is_looked_up_and_never_done_again() {
    let (_dir, w, _demo, _up) = works();
    let home = &w.home;
    let one = w.completed("One", "echo 1 >one", None);
    answer(home, &["tasks", "deliver", &one]);
    let first = w.line();
    let two = w.completed("Two", "echo 2 >two", None);
    answer(home, &["tasks", "deliver", &two]);
    let second = w.line();
    // As a daemon leaves it that dies between the two.
    let dies = |line: &str| {
        assert!(sei(home, "hang", &["daemon", "stop"]).status.success());
        wait_for("the daemon to go", || daemon_gone(home));
        rusqlite::Connection::open(home.join("space/sei.db"))
            .unwrap()
            .execute(
                "UPDATE effect_receipts SET state='sending' WHERE work_item_id=?",
                [&two],
            )
            .unwrap();
        sh(
            &w.lines(),
            &format!("git update-ref refs/sei/integration/main {line}"),
        );
    };
    let is = || {
        let all = answer(home, &["tasks", "board", "--json"]);
        let all = all.as_array().unwrap().iter();
        let mut of = all.filter(|task| task["id"] == two.as_str());
        of.next().unwrap()["deliveries"][0]["state"].clone()
    };
    dies(&second);
    assert_eq!(is(), "sent");
    dies(&first);
    assert_eq!(is(), "failed");
    assert_eq!((w.cards().len(), w.line()), (1, first.clone()));

    // Somebody else wrote there: nothing goes on until a person has looked.
    let other = sh(
        &w.lines(),
        &format!(
            "git -c user.name=n -c user.email=n@e commit-tree {first}^{{tree}} -m x -p {first}"
        ),
    );
    dies(&other);
    assert_eq!(is(), "unknown");
    let (code, _, said) = tasks(home, &["deliver", &two]);
    assert!(code == 1 && said.contains("not over yet"), "{said}");
    assert_eq!(w.line(), other);
    let card = w.cards().remove(0);
    let (id, version) = (
        card["card_id"].as_str().unwrap(),
        card["version"].as_str().unwrap(),
    );
    answer(home, &["feed", "respond", id, "seen", "--seen", version]);
    let done = answer(home, &["tasks", "deliver", &two, "--json"]);
    assert_eq!(done["state"], "sent", "{done}");
}
