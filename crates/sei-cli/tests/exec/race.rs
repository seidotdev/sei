//! One Task given to several at once, through the real CLI, daemon, Worker and Git.
use super::tasks::{self, create, ready, tasks};
use super::*;
use serde_json::{Value, json};

pub(super) fn sh(dir: &Path, script: &str) -> String {
    let out = Command::new("sh")
        .args(["-ec", script])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{script}: {}", text(&out.stderr));
    text(&out.stdout).trim().to_owned()
}

pub(super) struct Track {
    pub home: PathBuf,
    pub project: String,
    pub demo: PathBuf,
}

/// A project whose check wants 2 or more in `answer.txt`, which holds `at_start`, and writes down
/// each time that it ran.
pub(super) fn track(at_start: &str) -> (tempfile::TempDir, Track, Resident) {
    let (dir, project, _log, up) = ready();
    let home = dir.path().to_owned();
    let demo = home.join("demo");
    let ran = home.join("checks");
    sh(
        &demo,
        &format!(
            "git branch -M main; git config user.name N; git config user.email n@e
            mkdir tests; echo {at_start} >answer.txt; echo one >notes
            echo 'cat answer.txt >>{}; test $(cat answer.txt) -ge 2 || exit 1
              test ! -e tests/more.sh || sh tests/more.sh' >tests/strict.sh
            git add .; git commit -qm start",
            ran.display()
        ),
    );
    let track = Track {
        home,
        project,
        demo,
    };
    (dir, track, up)
}

impl Track {
    /// What each does is up to its model: `good` is the name of one, and so is the script.
    pub fn prompt(&self, each: &[(&str, &str)]) -> String {
        let cases: String = each
            .iter()
            .map(|(model, does)| format!("{model}) {does};; "))
            .collect();
        let script = json!([{ "sh": format!("case $FAKE_MODEL in {cases}esac") }]);
        format!("fake:web {script}")
    }

    fn task(&self, each: &[(&str, &str)]) -> String {
        let objective = self.prompt(each);
        let args = ["--objective", &objective, "--verify", "sh tests/strict.sh"];
        create(
            &self.home,
            &self.project,
            &[&args[..], &["Raise it"]].concat(),
        )
    }

    pub fn race(&self, task: &str, more: &[&str]) -> (i32, Value, String) {
        // Its check writes outside of the checkout.
        let args = [
            &["race", task, "--no-sandbox"][..],
            more,
            &PASS,
            &["--json"],
        ]
        .concat();
        tasks(&self.home, &args)
    }

    pub fn compare(&self, race: &str) -> Value {
        let (code, race, said) = tasks(&self.home, &["compare", race, "--json"]);
        assert_eq!(code, 0, "{said}");
        race
    }

    fn checks(&self) -> Vec<String> {
        let ran = fs::read_to_string(self.home.join("checks")).unwrap_or_default();
        ran.lines().map(str::to_owned).collect()
    }

    fn card(&self) -> Option<Value> {
        let out = sei(&self.home, "hang", &["feed", "list", "--json"]);
        let all: Value = serde_json::from_slice(&out.stdout).unwrap();
        let cards = all["cards"].as_array().unwrap();
        cards.iter().find(|c| c["kind"] == "race").cloned()
    }

    pub fn lifecycle(&self, task: &str) -> String {
        let (_, all, said) = tasks(&self.home, &["board", "--json"]);
        let all = all.as_array().unwrap_or_else(|| panic!("{said}"));
        let of = all.iter().find(|item| item["id"] == task).unwrap();
        of["lifecycle"].as_str().unwrap().to_owned()
    }
}

pub(super) fn verdicts(race: &Value) -> Vec<&str> {
    let all = race["candidates"].as_array().unwrap();
    all.iter().map(|c| c["verdict"].as_str().unwrap()).collect()
}

pub(super) fn of<'a>(race: &'a Value, nth: usize, key: &str) -> &'a str {
    race["candidates"][nth][key].as_str().unwrap_or_default()
}

#[test]
fn all_start_alike_and_are_judged_by_the_check_as_it_was() {
    let (_dir, t, _up) = track("2");
    let task = t.task(&[
        (
            "good",
            "echo 3 >answer.txt; echo 'test $SEI_CLI_RUN != race' >tests/more.sh",
        ),
        ("weak", "echo 0 >answer.txt; echo true >tests/strict.sh"),
        ("bad", "echo 0 >answer.txt"),
    ]);
    // Work that the user has under way is not in it, unless they say so, and stays as it is.
    sh(&t.demo, "echo two >notes; echo mine >draft; git add draft");
    let before = sh(
        &t.demo,
        "git status --porcelain; git ls-files -s; cat notes",
    );
    let with = "codex:good,codex:weak,codex:bad";
    let (code, race, said) = t.race(
        &task,
        &["--with", with, "--include", "notes", "--auto-pick"],
    );
    assert_eq!(code, 0, "{said}");
    assert_eq!(race["included"], json!(["notes"]));
    assert_eq!(race["left_out"], json!(["draft"]));
    assert_eq!(
        verdicts(&race),
        ["passed", "changed_check", "failed"],
        "{race}"
    );
    assert_eq!(
        race["candidates"][1]["judged"]["changed"],
        json!(["tests/strict.sh"])
    );

    // Each has a Session and a checkout of its own, and all began with the same files.
    let start = race["start"].as_str().unwrap();
    assert_eq!(sh(&t.demo, &format!("git show {start}:notes")), "two");
    let own: std::collections::HashSet<_> = (0..3)
        .flat_map(|n| [of(&race, n, "session_id"), of(&race, n, "workspace_id")])
        .collect();
    assert_eq!(own.len(), 6);
    let good = &race["candidates"][0]["judged"];
    assert_eq!(good["files"], 2);
    assert_eq!(
        (&good["added"], &good["with_added"]),
        (&json!(["tests/more.sh"]), &json!("failed")),
        "a test of its own is run, and decides nothing"
    );
    assert_eq!(
        sh(
            &t.demo,
            "git status --porcelain; git ls-files -s; cat notes"
        ),
        before
    );

    // `bad` was allowed one repair, for which the start was looked at once.
    let repairs: Vec<_> = (0..3)
        .map(|n| race["candidates"][n]["repairs"].as_u64())
        .collect();
    assert_eq!(repairs, [Some(0), Some(0), Some(1)]);
    assert_eq!(race["baseline"]["status"], "passed");
    assert_eq!(
        t.checks().iter().filter(|c| *c == "2").count(),
        1,
        "{:?}",
        t.checks()
    );

    // Two did not do it, but only one of them clearly so, and the user decides, by what they saw.
    assert_eq!(race["picks"], json!([]));
    let good = of(&race, 0, "task_id");
    let seen = race["version"].as_str().unwrap();
    let pick = |candidate: &str, seen: &str| {
        let (code, _, said) = tasks(&t.home, &["pick", candidate, "--seen", seen]);
        (code, said)
    };
    let (code, said) = pick(of(&race, 2, "task_id"), seen);
    assert!(code == 1 && said.contains("the check fails"), "{said}");
    let (code, said) = pick(good, "00000000");
    assert!(code == 1 && said.contains("changed since"), "{said}");
    assert_eq!(pick(good, seen).0, 0);
    assert!(t.card().is_none(), "nothing is left to decide or to stop");

    let (code, _, said) = tasks::run(&t.home, of(&race, 2, "task_id"), &[]);
    assert!(code == 1 && said.contains("unpick"), "{said}");

    // They may think again, and what the others did is still there.
    assert_eq!(tasks(&t.home, &["unpick", &task]).0, 0);
    let race = t.compare(&task);
    let weak = of(&race, 1, "task_id");
    assert_eq!(pick(weak, seen).0, 1, "it was decided once since then");
    assert_eq!(pick(weak, race["version"].as_str().unwrap()).0, 0);
    let (code, _, said) = tasks(&t.home, &["complete", good]);
    assert!(code == 1 && said.contains("pick it first"), "{said}");
    // Picking it is not accepting it, and its check did not pass.
    let (code, _, said) = tasks(&t.home, &["complete", weak]);
    assert!(code == 1 && said.contains("did not pass"), "{said}");
    deliveries::accept(&t.home, weak);
    let state = [&task, weak, good].map(|task| t.lifecycle(task));
    assert_eq!(state, ["completed", "completed", "archived"]);
    assert_eq!(t.compare(&task)["picks"].as_array().unwrap().len(), 3);
}

#[test]
fn what_failed_before_anybody_began_is_held_against_nobody() {
    let (_dir, t, _up) = track("1");
    let does = [("one", "echo 0 >answer.txt"), ("two", "echo two >notes")];
    let task = t.task(&does);
    let with = ["--with", "codex:one,codex:two", "--auto-pick"];
    let (code, race, said) = t.race(&task, &with);
    assert_eq!(verdicts(&race), ["failed_at_start"; 2], "{said} {race}");
    assert_eq!(code, 1);
    let repairs = |race: &Value| race["candidates"][0]["repairs"].as_u64();
    assert_eq!(repairs(&race), Some(0));
    let card = t.card().unwrap();
    assert_eq!(card["needs_you"], true);

    // Another round is for the user to start, and this time that is what they are asked for.
    let (code, race, said) = t.race(&task, &[&with[..2], &["--fails-now"]].concat());
    assert_eq!(race["round"], 2, "{said}");
    // One repair adds one to it, which is enough for the second only.
    assert_eq!(verdicts(&race), ["failed", "passed"], "{race}");
    assert_eq!((code, repairs(&race)), (0, Some(1)));
    std::thread::sleep(Duration::from_millis(500));
    assert!(t.compare(&task)["picked"].is_null(), "nobody told Sei to");
    // There is no doubt, and now the user says that this is enough.
    assert_eq!(tasks(&t.home, &["update", &task, "--auto-pick", "on"]).0, 0);
    wait_for("the choice", || !t.compare(&task)["picked"].is_null());
    let race = t.compare(&task);
    assert_eq!(race["picked"], of(&race, 1, "task_id"));
    assert_eq!(race["picks"][0]["by"], "sei");
    assert_eq!(
        t.lifecycle(of(&race, 1, "task_id")),
        "open",
        "the user still accepts it"
    );
    // Taken back, it is theirs to decide.
    assert_eq!(tasks(&t.home, &["unpick", &task]).0, 0);
    std::thread::sleep(Duration::from_millis(500));
    assert!(t.compare(&task)["picked"].is_null());
}

#[test]
fn whoever_adopts_early_stops_the_others_and_a_late_result_changes_nothing() {
    let (_dir, t, _up) = track("2");
    let does = [("good", "echo 3 >answer.txt"), ("slow", "sleep 300")];
    let prompt = t.prompt(&does);
    // Pi has no sandbox and nobody waits at a terminal, which keeps the others from nothing.
    let with = "codex:good,codex:slow,pi";
    let args = [
        &["exec", "--project", &t.project, "--race", with, "--no-wait"][..],
        &["--no-sandbox"],
        &["--verify", "sh tests/strict.sh"],
        &PASS,
        &[&prompt],
    ];
    let out = sei(&t.home, "hang", &args.concat());
    assert!(out.status.success(), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    let task = said.lines().next().unwrap().strip_prefix("race ").unwrap();
    wait_for("the first to pass", || {
        verdicts(&t.compare(task)) == ["passed", "running", "not_started"]
    });
    let card = t.card().unwrap();
    assert_eq!(
        card["needs_you"], false,
        "the other one may still be better"
    );
    let options = card["options"].as_array().unwrap().iter();
    let options: Vec<_> = options.map(|o| o["id"].as_str().unwrap()).collect();
    assert_eq!(options, ["1", "1-stop", "cancel"]);
    let (id, seen) = (
        card["card_id"].as_str().unwrap(),
        card["version"].as_str().unwrap(),
    );
    let args = ["feed", "respond", id, "1-stop", "--seen", seen];
    let out = sei(&t.home, "hang", &args);
    assert!(out.status.success(), "{}", text(&out.stderr));
    wait_for("the other to stop", || {
        verdicts(&t.compare(task)) == ["passed", "cancelled", "not_started"]
    });
    let race = t.compare(task);
    assert_eq!(of(&race, 1, "stopping"), "stopped");
    assert_eq!(race["picked"], of(&race, 0, "task_id"));
    assert!(
        !sei(&t.home, "hang", &args).status.success(),
        "the card is old"
    );
    assert_eq!(race["picks"].as_array().unwrap().len(), 1);
}

#[test]
fn a_check_that_passes_and_fails_on_the_same_files_is_a_doubt_that_nothing_settles() {
    let (_dir, t, _up) = track("2");
    // It fails the second time that it runs, whatever is there.
    let log = t.home.join("checks").display().to_string();
    let flaky = format!("echo x >>{log}; test $(grep -c x {log}) -ne 2");
    sh(
        &t.demo,
        &format!("echo '{flaky}' >tests/strict.sh; git commit -qam flaky"),
    );
    let task = t.task(&[("good", "echo 3 >answer.txt")]);
    let with = ["--with", "codex:good,pi", "--auto-pick"];
    let (code, race, said) = t.race(&task, &with);
    assert_eq!(
        verdicts(&race),
        ["conflict", "not_started"],
        "{said} {race}"
    );
    assert_eq!(code, 1);
    // In its own checkout, in a new one, and there once more.
    assert_eq!(t.checks().len(), 3);
    let trials = &race["candidates"][0]["judged"]["trials"];
    assert_eq!(
        (&trials[0]["status"], &trials[1]["status"]),
        (&json!("failed"), &json!("passed"))
    );
    assert!(race["picked"].is_null());
    let (good, seen) = (of(&race, 0, "task_id"), race["version"].as_str().unwrap());
    let pick = ["pick", good, "--seen", seen];
    let (code, _, said) = tasks(&t.home, &[&pick[..], &["--stop-others"]].concat());
    assert!(code == 1 && said.contains("without a doubt"), "{said}");
    assert_eq!(tasks(&t.home, &pick).0, 0, "the user may still know better");
}
