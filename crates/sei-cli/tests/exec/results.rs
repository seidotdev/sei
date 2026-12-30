//! What one Task finds out and another one looks for, through the real CLI, daemon and Worker.
use super::tasks::{create, ready, run, tasks};
use super::*;
use serde_json::{Value, json};

#[test]
fn a_finding_reaches_another_task_until_the_user_rejects_it() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let answer = |args: &[&str]| -> Value {
        let out = sei(dir, "hang", args);
        assert!(out.status.success(), "{}", text(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap_or_default()
    };
    // The model asks for this, and gets that back.
    let asks = |title: &str, tool: &str, given: Value| -> Value {
        let objective = format!("fake:diary {tool} {given}");
        let task = create(dir, &project, &["--objective", &objective, title]);
        let (code, _, said) = run(dir, &task, &["--pass-env", "SYNTH_SECRET"]);
        assert_eq!(code, 0, "{said}");
        let got = fs::read(log.with_extension("log.diary")).unwrap();
        let got: Value = serde_json::from_slice(&got).unwrap();
        let told = got["contentItems"][0]["text"].as_str().unwrap();
        assert_eq!(got["success"], true, "{told}");
        serde_json::from_str(told).unwrap()
    };
    let set = [
        "project", "results", &project, "--share", "on", "--read", "on",
    ];
    let is = answer(&set);
    assert!(is["share"] == true && is["read"] == true, "{is}");

    // The model knows the secret from its environment; Sei never saw it in the objective.
    let found =
        json!({ "title": "The write lock", "summary": "SQLite held it; key $SYNTH_SECRET" });
    let kept = asks("first", "sei_share_finding", found);
    assert_eq!(kept["shared"], true, "{kept}");
    let look = || {
        asks(
            "second",
            "sei_find_results",
            json!({ "query": "write lock" }),
        )
    };
    let page = look();
    let one = &page["results"][0];
    assert_eq!(
        (&one["result"], &one["checked"]),
        (&kept["result"], &json!(false))
    );
    assert_eq!(one["summary"], "SQLite held it; key [REDACTED]");
    let all = answer(&["results", "list", &project, "--json"]);
    assert!(
        all[0]["shared"] == true && all[0]["title"] == "The write lock",
        "{all}"
    );

    let result = kept["result"].as_str().unwrap();
    answer(&["results", "verify", result]);
    assert_eq!(look()["results"][0]["checked"], true);
    answer(&["results", "reject", result]);
    let page = look();
    assert!(
        page["results"] == json!([]) && page["has_more"] == false,
        "{page}"
    );
}

#[test]
fn work_is_based_on_the_version_that_was_named_until_a_doubt_about_it_is_settled() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let good = |args: &[&str]| -> String {
        let out = sei(dir, "hang", args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    good(&[
        "project", "results", &project, "--share", "on", "--read", "on",
    ]);
    good(&[
        "bot",
        "create",
        "lead",
        "--specialty",
        "Leads.",
        "--projects",
        &project,
        "--harness",
        "codex",
    ]);
    let bot = good(&["bot", "status", "lead", "--json"]);
    let bot: Value = serde_json::from_str(&bot).unwrap();
    let place = dir.join("space/bots").join(bot["id"].as_str().unwrap());
    let answer = |log: &Path| -> Value {
        let got = fs::read(log.with_extension("log.diary")).unwrap();
        let got: Value = serde_json::from_slice(&got).unwrap();
        let told = got["contentItems"][0]["text"].as_str().unwrap().to_owned();
        assert_eq!(got["success"], true, "{told}");
        serde_json::from_str(&told).unwrap()
    };
    let found = json!({ "title": "Retries", "summary": "Wait 40 ms and 80 ms." });
    let objective = format!("fake:diary sei_share_finding {found}");
    let task = create(dir, &project, &["--objective", &objective, "finds"]);
    assert_eq!(run(dir, &task, &[]).0, 0);
    let result = answer(&log)["result"].as_str().unwrap().to_owned();

    let new = json!({ "project": project, "title": "Build it", "objective": "Build the retry. fake:edit",
        "uses": [result] });
    // The fake does what the last one of these says, so this one is hidden from it for now.
    let new = new.to_string().replace("fake:", "fake\\u003a");
    good(&[
        "bot",
        "send",
        "lead",
        &format!("Please. fake:diary sei_propose_task {new}"),
    ]);
    let its = place.join("turns.log");
    let built = answer(&its)["work_item_id"].as_str().unwrap().to_owned();
    let feed = || good(&["feed", "list"]);
    assert!(
        feed().contains(&format!("works from {result}: Retries")),
        "{}",
        feed()
    );
    good(&["tasks", "approve", &built]);
    assert_eq!(run(dir, &built, &[]).0, 0);
    let sent = || fs::read_to_string(log.with_extension("log.sent")).unwrap();
    assert!(
        sent().contains("Work from exactly these results"),
        "{}",
        sent()
    );
    assert!(sent().contains("> Wait 40 ms"), "{}", sent());

    let doubt = json!({ "result": result, "why": "The server counts in seconds." });
    good(&[
        "bot",
        "send",
        "lead",
        &format!("Look again. fake:diary sei_doubt_result {doubt}"),
    ]);
    assert_eq!(answer(&its)["state"], "doubted");
    let shown = feed();
    for part in [
        "may be wrong",
        "counts in seconds",
        "> Wait 40 ms",
        "Build it",
    ] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    let cards: Value = serde_json::from_str(&good(&["feed", "list", "--json"])).unwrap();
    let mut cards = cards["cards"].as_array().unwrap().iter();
    let card = cards.find(|card| card["kind"] == "doubt").unwrap();
    let seen = &card["version"].as_str().unwrap()[..8];
    good(&["feed", "respond", &result, "wrong", "--seen", seen]);
    let (code, _, said) = run(dir, &built, &[]);
    assert!(code != 0 && said.contains("rejected a result"), "{said}");
    good(&["tasks", "update", &built, "--not-use", &result]);
}

#[test]
fn work_that_only_reads_sees_the_code_of_one_commit_and_can_do_nothing_else() {
    let (dir, project, _log, _up) = ready();
    let dir = dir.path();
    let repo = dir.join("demo");
    fs::write(repo.join("lock.rs"), "// first\nfn wide_lock() {}\n").unwrap();
    for args in [
        &["add", "."][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "lock",
        ],
    ] {
        let mut git = Command::new("git");
        assert!(
            git.arg("-C")
                .arg(&repo)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    // Not in any commit, so nobody is told of it.
    fs::write(repo.join("lock.rs"), "fn wide_lock_unsaved() {}\n").unwrap();
    let looks = |title: &str, given: Value| -> Value {
        let objective = format!("fake:diary sei_code {given}");
        let new = [
            "--objective",
            &objective,
            "--way",
            "reads",
            "--with",
            "codex:one",
            title,
        ];
        let task = create(dir, &project, &new);
        for (more, why) in [
            (&["--harness", "claude"][..], "somebody else was named"),
            (&["--pass-env", "SYNTH_SECRET"], "gets no variables"),
        ] {
            let args = [&["run", &task][..], more].concat();
            let (code, _, said) = tasks(dir, &args);
            assert!(code != 0 && said.contains(why), "{more:?}: {said}");
        }
        let (code, _, said) = tasks(dir, &["run", &task]);
        assert_eq!(code, 0, "{said}");
        // Nothing changed, so there is nothing to accept or to hand over.
        let (_, all, _) = tasks(dir, &["board", "--json"]);
        let mut all = all.as_array().unwrap().iter();
        let done = all.find(|one| one["id"] == json!(task)).unwrap();
        assert!(
            done["lifecycle"] == "completed" && done["way"] == "reads",
            "{done}"
        );
        let place = dir.join("space/reading").join(&task);
        serde_json::from_slice(&fs::read(place.join("turns.log.diary")).unwrap()).unwrap()
    };
    let told = |got: Value| -> Value {
        assert_eq!(got["success"], true, "{got}");
        serde_json::from_str(got["contentItems"][0]["text"].as_str().unwrap()).unwrap()
    };
    let file = told(looks("shows", json!({ "path": "lock.rs", "from": 2 })));
    assert_eq!(file["text"], "fn wide_lock() {}\n");
    let found = told(looks("finds", json!({ "find": "wide_[a-z]+" })));
    assert_eq!(found["found"], "lock.rs:2:fn wide_lock() {}\n");
    assert_eq!(found["commit"], file["commit"]);
    let top = told(looks("lists", json!({})));
    assert_eq!(top["has"], "file lock.rs\n");
    // Not what is outside the repository either, nor an option in place of a pattern.
    let out = looks("leaves", json!({ "path": "../space/config.toml" }));
    assert_eq!(out["success"], false, "{out}");
    let option = told(looks(
        "options",
        json!({ "find": "--open-files-in-pager=touch x" }),
    ));
    assert_eq!(option["found"], "");
}
