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
fn a_check_that_passed_on_another_machine_runs_again_here_and_only_the_user_can_let_it_count() {
    let (_dir, mut w, _demo, up) = works();
    let log = w.home.join("turns.log");
    let _up = configure(&w.home, &log, up, "listen = \"127.0.0.1:0\"\n");
    let marker = w.home.join("only there");
    let (hold, begun) = (w.home.join("hold"), w.home.join("begun"));
    // Once `hold` is there, it says that it began and waits.
    w.check = format!(
        "if test -e '{0}'; then touch '{1}'; while test -e '{0}'; do sleep 0.1; done; fi; test -e '{2}'",
        hold.display(),
        begun.display(),
        marker.display()
    );
    let home = &w.home;
    let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    let done = |title: &str, script: &str, on: Option<&str>, environment: &str| {
        fs::write(&marker, "").unwrap();
        let task = w.completed(title, script, on);
        // As if that had been somewhere else.
        let sql = "UPDATE timeline_events SET payload_json=json_replace(payload_json,'$.content_blocks[0].environment',json(?1),
              '$.observation.content_blocks[0].environment',json(?1))
            WHERE kind='execution.observed' AND agent_id=(SELECT bound_agent_id FROM work_items WHERE id=?2)";
        let guard = "SELECT sql FROM sqlite_master WHERE name='trg_timeline_events_no_update'";
        let guard: String = db.query_row(guard, [], |r| r.get(0)).unwrap();
        db.execute_batch("BEGIN IMMEDIATE; DROP TRIGGER trg_timeline_events_no_update;")
            .unwrap();
        assert!(db.execute(sql, [environment, &task]).unwrap() > 0);
        db.execute_batch(&format!("{guard}; COMMIT;")).unwrap();
        task
    };
    let there = r#"{"system":"Darwin","release":"27.2.0","machine":"arm64","name":"mini"}"#;
    // It passes here as well, or nobody kept where that was.
    let mut last = None::<String>;
    for (title, script, environment) in [
        ("One", "echo 1 >one", there),
        ("Two", "echo 2 >two", "null"),
    ] {
        let task = done(title, script, last.as_deref(), environment);
        let told = answer(home, &["tasks", "deliver", &task, "--json"]);
        assert_eq!(
            (&told["state"], &told["check"]["again"]),
            (&json!("sent"), &json!(true)),
            "{told}"
        );
        let why = told["check"]["why"].as_str().unwrap();
        assert!(why.starts_with("what it passed in"), "{told}");
        last = Some(task);
    }

    let task = done("Three", "echo 3 >three", last.as_deref(), there);
    fs::remove_file(&marker).unwrap();
    let line = w.line();
    let (code, _, said) = tasks(home, &["deliver", &task]);
    assert!(
        code == 1 && said.contains("passed on mini (Darwin 27.2.0, arm64), and here"),
        "{said}"
    );
    assert_eq!(w.line(), line);
    let card = w.cards().remove(0);
    let (id, version) = (
        card["card_id"].as_str().unwrap(),
        card["version"].as_str().unwrap(),
    );
    assert_eq!(card["details"]["passed_in"]["name"], "mini");
    // A phone that may answer cards, and not deliver.
    let (phone, _) = remote::paired(home, "phone", &[]);
    let respond = ["feed", "respond", id, "deliver", "--seen", version];
    let (code, _, said) = remote::there(phone.path(), &respond);
    assert!(code != 0 && said.contains("automation.manage"), "{said}");
    assert_eq!(w.line(), line);
    let (full, _) = remote::paired(home, "full", &["--allow", "all"]);
    let (code, _, said) = remote::there(full.path(), &respond);
    assert_eq!(code, 0, "{said}");
    assert_ne!(w.line(), line);
    assert!(w.cards().is_empty());
    // What work is a part of is only shown to who may see all of it.
    let more = create(home, &w.project, &["Three more"]);
    let look = ["tasks", "promote", &more];
    let (blind, _) = remote::paired(
        home,
        "blind",
        &[
            "--allow",
            "automation.manage,terminal.write,workspace.write",
        ],
    );
    for args in [
        &look[..],
        &[&look[..], &["--seen", "000000000000"]].concat(),
    ] {
        let (code, shown, said) = remote::there(blind.path(), args);
        assert!(code != 0 && said.contains("may not see all"), "{said}");
        assert!(!format!("{shown}{said}").contains("Three"), "{said}");
    }
    let (code, shown, said) = remote::there(full.path(), &look);
    assert!(code == 0 && shown.contains("Three"), "{said}");
    assert!(shown.contains("--host work tasks promote"), "{shown}");

    // When the branch moves meanwhile, the check runs here once more. Whoever puts the card away
    // before that is over ends the delivery, however the check ends.
    let mut last = task;
    for passes in [true, false] {
        let one = done("Late", "echo 4 >late", Some(&last), there);
        let next = done("Next", &format!("echo {passes} >next"), Some(&last), there);
        fs::remove_file(&marker).unwrap();
        assert_eq!(tasks(home, &["deliver", &one]).0, 1);
        let card = w.cards().remove(0);
        let (id, version) = (&card["card_id"], &card["version"]);
        let (id, version) = (id.as_str().unwrap(), version.as_str().unwrap());
        fs::write(&marker, "").unwrap();
        answer(home, &["tasks", "deliver", &next]);
        let line = w.line();
        fs::write(&hold, "").unwrap();
        std::thread::scope(|all| {
            let respond = |choice| ["feed", "respond", id, choice, "--seen", version];
            let late = all.spawn(move || sei(home, "hang", &respond("deliver")));
            wait_for("the check", || begun.exists());
            answer(home, &respond("seen"));
            if !passes {
                fs::remove_file(&marker).unwrap();
            }
            fs::remove_file(&hold).unwrap();
            assert!(!late.join().unwrap().status.success());
        });
        fs::remove_file(&begun).unwrap();
        assert_eq!(w.line(), line);
        assert!(w.cards().is_empty());
        last = next;
    }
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

#[test]
fn something_new_goes_on_in_the_session_of_what_is_done_or_in_a_new_one_with_what_it_left() {
    let (_dir, w, _demo, _up) = works();
    let home = &w.home;
    let goal = create(home, &w.project, &["--kind", "goal", "Ship it"]);
    let args = ["--goal", &goal, "FIRSTWORK fake:count once"];
    let first = create(home, &w.project, &args);
    let made = answer(
        home,
        &["workspace", "new", &w.project, "--checkout", "worktree"],
    );
    let place = made["workspace"]["workspace_id"].as_str().unwrap();
    let (code, one, said) = run(home, &first, &["--workspace", place]);
    assert_eq!(code, 0, "{said}");
    let id = one["session"]["session_id"].as_str().unwrap().to_owned();
    answer(home, &["tasks", "complete", &first]);
    let runs = || answer(home, &["run", "list", "--task", &first, "--json"]);
    let accepted = runs();

    // It takes no more input, and says what does work.
    let (code, _, said) = session(home, &["send", &id, "and the tests"]);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("sei session continue"), "{said}");
    let (code, _, said) = session(home, &["continue", &id, "--dry-run"]);
    assert_eq!(code, 0, "{said}");
    let same = format!("in the same Session, {id}");
    assert!(said.contains(&same), "{said}");
    let go_on = |from: &str| {
        let what = "Go on\nfake:count once more";
        let (code, _, said) = session(home, &["continue", from, what]);
        assert_eq!(code, 0, "{said}");
        let new = said.lines().find_map(|line| line.strip_prefix("as "));
        (new.unwrap_or_else(|| panic!("{said}")).to_owned(), said)
    };
    let (second, said) = go_on(&id);
    assert!(said.contains(&same) && said.contains(&goal), "{said}");
    assert_eq!(runs(), accepted);
    let left = |of: &str| {
        let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        let place = "SELECT o.root_path FROM work_items w JOIN agents a ON a.id=w.bound_agent_id
            JOIN workspaces k ON k.id=a.workspace_id JOIN checkouts o ON o.id=k.checkout_id WHERE w.id=?";
        let place: String = db.query_row(place, [of], |r| r.get(0)).unwrap();
        let count = fs::read_to_string(Path::new(&place).join("answer.txt")).unwrap();
        (PathBuf::from(place), count.trim().to_owned())
    };
    let (folder, count) = left(&second);
    assert_eq!(count, "2");
    let logs = || text(&sei(home, "hang", &["logs", &id]).stderr);
    let next = format!("goes on with {second}  Go on]");
    assert!(logs().contains(&next), "{}", logs());
    let origin = sei(home, "hang", &["tasks", "origin", &first]);
    let origin = text(&origin.stdout);
    assert!(origin.contains(&format!("led to    {second}")), "{origin}");

    // Its folder is gone. What it left was kept, and the next one begins with that.
    answer(home, &["tasks", "complete", &second]);
    fs::remove_dir_all(&folder).unwrap();
    let (third, said) = go_on(&second);
    assert!(said.contains("its files are gone"), "{said}");
    assert!(said.contains("which were not delivered yet"), "{said}");
    let (new, count) = left(&third);
    assert_eq!(count, "3");
    assert_ne!(new, folder);
    assert!(
        logs().contains(&format!("goes on with {third}  Go on in ses_")),
        "{}",
        logs()
    );
}

/// Another repository of the user's, with one commit on `main`.
fn repository(home: &Path, name: &str) -> PathBuf {
    let at = home.join(name);
    fs::create_dir(&at).unwrap();
    sh(
        &at,
        "git init -qb main; git config user.name N; git config user.email n@e
        echo 1 >page; git add .; git commit -qm page",
    );
    at
}

#[test]
fn a_task_works_in_the_repositories_that_it_names_and_each_is_delivered_by_itself() {
    let (_dir, w, demo, _up) = works();
    let home = &w.home;
    let web = repository(home, "web");
    let set = |args: &[&str]| {
        let all = [&["project", "settings", &w.project], args].concat();
        let out = sei(home, "hang", &all);
        (out.status.success(), text(&out.stderr))
    };
    let (fine, said) = set(&["--add-repo", home.join("space").to_str().unwrap()]);
    assert!(!fine && said.contains("Git repository"), "{said}");
    let (fine, said) = set(&["--add-repo", web.to_str().unwrap()]);
    assert!(fine, "{said}");
    let new = |repos: &[&str], script: &str, check: &str, title: &str| {
        let objective = format!("fake:web {}", json!([{ "sh": script }]));
        let mut args = vec!["--objective", &objective, "--verify", check];
        for repo in repos {
            args.extend(["--repo", repo]);
        }
        args.push(title);
        create(home, &w.project, &args)
    };
    let project = &w.project;
    let args = ["create", "--project", project, "--repo", "docs", "No"];
    let (code, _, said) = tasks(home, &args);
    assert!(code != 0 && said.contains("it has demo, web"), "{said}");

    let both = new(
        &["demo", "web"],
        "echo 2 >demo/demo/low; echo 2 >web/web/page",
        "test $(cat demo/demo/low) = $(cat web/web/page)",
        "Both",
    );
    let (code, _, said) = run(home, &both, &[]);
    assert_eq!(code, 0, "{said}");
    answer(home, &["tasks", "complete", &both]);
    let clean = "git status --porcelain; git log --oneline | wc -l; git branch --show-current";
    let before = [sh(&demo, clean), sh(&web, clean)];
    let (code, _, said) = tasks(home, &["deliver", &both]);
    assert!(code != 0 && said.contains("demo, web"), "{said}");
    for (name, line, file) in [("web", "web:main", "page"), ("demo", "main", "low")] {
        let args = ["tasks", "deliver", &both, "--repo", name, "--json"];
        let done = answer(home, &args);
        let went = (&done["state"], &done["line"], &done["files"][0]["path"]);
        assert_eq!(went, (&json!("sent"), &json!(line), &json!(file)), "{done}");
    }
    assert_eq!([sh(&demo, clean), sh(&web, clean)], before);

    // One that is only about the other works there, and does not know of the project's own folder.
    let one = new(
        &["web"],
        "echo 3 >page; test ! -e low",
        "test $(cat page) = 3",
        "Only the page",
    );
    let (code, _, said) = run(home, &one, &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(sh(&web, "cat page"), "1");
    answer(home, &["tasks", "complete", &one]);
    let (code, _, said) = tasks(home, &["deliver", &one]);
    assert!(code == 1 && said.contains("same places"), "{said}");

    let apply = ["project", "apply", project, "--repo", "web", "--json"];
    let there = answer(home, &apply);
    let commit = there["commit"].as_str().unwrap();
    answer(home, &[&apply[..], &["--commit", commit]].concat());
    assert_eq!(sh(&web, "cat page"), "2");
    assert_eq!(sh(&demo, "cat low"), "1");

    // What several share in the check cannot be checked for one of them.
    let more = new(
        &["demo", "web"],
        "echo 4 >demo/demo/more; echo 4 >web/web/more",
        "test $(cat demo/demo/more) = $(cat web/web/more)",
        "More of both",
    );
    let (code, _, said) = run(home, &more, &[]);
    assert_eq!(code, 0, "{said}");
    answer(home, &["tasks", "complete", &more]);
    let (code, _, said) = tasks(home, &["deliver", &more, "--repo", "demo"]);
    assert!(code == 1 && said.contains("other repositories"), "{said}");

    let (fine, said) = set(&["--drop-repo", "web"]);
    assert!(fine, "{said}");
    let args = ["create", "--project", project, "--repo", "web", "No"];
    assert_ne!(tasks(home, &args).0, 0);
}

#[test]
fn a_task_under_way_gets_another_repository_and_asks_for_one_that_is_not_the_projects() {
    let (_dir, w, demo, _up) = works();
    let home = &w.home;
    let (web, docs) = (repository(home, "web"), repository(home, "docs"));
    let add = ["project", "settings", &w.project, "--add-repo"];
    answer(home, &[&add[..], &[web.to_str().unwrap()]].concat());
    let asks = |what: Value, title: &str| {
        let objective = format!("fake:diary sei_add_repository {what}");
        create(home, &w.project, &["--objective", &objective, title])
    };
    let place = answer(
        home,
        &["workspace", "new", &w.project, "--checkout", "worktree"],
    );
    let place = place["workspace"]["workspace_id"].as_str().unwrap();

    let known = asks(json!({ "repository": "web" }), "The page too");
    let (code, _, said) = run(home, &known, &["--workspace", place]);
    assert_eq!(code, 0, "{said}");
    answer(home, &["tasks", "complete", &known]);
    let done = answer(
        home,
        &["tasks", "deliver", &known, "--repo", "web", "--json"],
    );
    assert_eq!(done["files"][0]["path"], "added.txt", "{done}");
    assert!(!web.join("added.txt").exists());

    // In the user's own folder nothing is put beside it.
    let here = asks(json!({ "repository": "web" }), "Here");
    let (code, _, said) = run(home, &here, &[]);
    assert_eq!(code, 0, "{said}");
    let told = fs::read_to_string(home.join("turns.log.diary")).unwrap();
    assert!(told.contains("a copy that Sei made"), "{told}");

    // Any other is the user's to add, and the run rests until they said so.
    let place = answer(
        home,
        &["workspace", "new", &w.project, "--checkout", "worktree"],
    );
    let place = place["workspace"]["workspace_id"].as_str().unwrap();
    let what = json!({ "repository": docs, "why": "They name the old limit" });
    fs::write(
        home.join("turns.log.again"),
        format!("sei_add_repository {what}"),
    )
    .unwrap();
    let outside = asks(what, "The docs too");
    let (code, _, said) = run(home, &outside, &["--workspace", place, "--no-wait"]);
    assert_eq!(code, 0, "{said}");
    let start = std::time::Instant::now();
    let card = loop {
        let cards = answer(home, &["feed", "list", "--json"]);
        let cards = cards.as_array().or(cards["cards"].as_array()).unwrap();
        let mut cards = cards.iter();
        if let Some(card) = cards.find(|card| card.to_string().contains("old limit")) {
            break card.clone();
        }
        assert!(start.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(200));
    };
    let known = || {
        let out = sei(home, "hang", &["project", "settings", &w.project]);
        text(&out.stdout)
    };
    assert!(!known().contains("docs"));
    let (id, version) = (&card["card_id"], &card["version"]);
    let (id, version) = (id.as_str().unwrap(), version.as_str().unwrap());
    answer(home, &["feed", "respond", id, "approve", "--seen", version]);
    loop {
        let (_, all, _) = tasks(home, &["board", "--json"]);
        let mut all = all.as_array().unwrap().iter();
        let now = all.find(|one| one["id"] == *outside).unwrap();
        if now["runs"][0]["outcome"] == "completed" {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(90), "{now}");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(known().contains("docs"));
    answer(home, &["tasks", "complete", &outside]);
    let args = ["tasks", "deliver", &outside, "--repo", "docs", "--json"];
    let done = answer(home, &args);
    assert_eq!(done["files"][0]["path"], "added.txt", "{done}");
    let left = "git status --porcelain; git log --oneline | wc -l";
    assert_eq!(sh(&docs, left), "1");
    assert_eq!(sh(&demo, "ls"), "high\nlow");
}
