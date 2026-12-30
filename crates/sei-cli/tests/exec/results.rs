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
fn what_came_of_a_message_stands_where_it_was_said_and_a_place_in_a_list_is_the_one_they_saw() {
    let (dir, project, _log, _up) = ready();
    let dir = dir.path();
    let good = |args: &[&str]| -> String {
        let out = sei(dir, "hang", args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    let new = ["bot", "create", "lead", "--specialty", "Leads."];
    let on = ["--projects", &project, "--harness", "codex"];
    good(&[&new[..], &on].concat());
    let bot = |name: &str| -> Value {
        let bot: Value = serde_json::from_str(&good(&["bot", "status", "lead", "--json"])).unwrap();
        bot[name].clone()
    };
    let asks = |title: &str, known: &str| {
        let task = json!({ "project": project, "title": title, "objective": "Do it. fake:edit" });
        let task = task.to_string().replace("fake:", "fake\\u003a");
        let ask = format!("Please, {title}. fake:diary sei_propose_task {task}");
        good(&["bot", "send", "lead", &ask]);
        let all = bot("proposals").as_array().unwrap().clone();
        let mut all = all.iter().map(|id| id.as_str().unwrap().to_owned());
        all.rfind(|id| id != known).unwrap()
    };
    let one = asks("the first", "");
    let two = asks("the second", &one);
    let logs = || good(&["logs", "@lead"]);
    // Each under its own message.
    let shown = logs();
    let at = |what: &str| {
        shown
            .find(what)
            .unwrap_or_else(|| panic!("{what}: {shown}"))
    };
    let suggested = |id: &str| at(&format!("[suggested: {id}"));
    assert!(suggested(&one) < at("Please, the second"), "{shown}");
    assert!(suggested(&two) > at("Please, the second"), "{shown}");

    // They saw the newest first, and one of the two changed before the message came.
    good(&["tasks", "edit", &one, "--title", "the very first"]);
    let list = format!("{two}@1,{one}@1,wrk_01MB3V3NPR228PSTSGNRXY24BC@1");
    good(&[
        "session",
        "send",
        "@lead",
        "Do the second one",
        "--shown",
        &list,
    ]);
    let place = dir.join("space/bots").join(bot("id").as_str().unwrap());
    let start = std::time::Instant::now();
    let read = loop {
        let read = fs::read_to_string(place.join("turns.log.sent")).unwrap();
        if read.contains("Do the second one") {
            break read;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{read}");
        std::thread::sleep(Duration::from_millis(50));
    };
    for part in [
        format!("1. {two}: as they saw it"),
        format!("2. {one}: changed since"),
        "3. wrk_01MB3V3NPR228PSTSGNRXY24BC: not there any more".into(),
    ] {
        assert!(read.contains(&part), "{part}: {read}");
    }
    let out = sei(
        dir,
        "hang",
        &["session", "send", "@lead", "x", "--shown", "no version"],
    );
    assert_eq!(out.status.code(), Some(2));

    // The user ran this one themselves, so its Bot is not told, and Sei says it.
    good(&["tasks", "approve", &two]);
    assert_eq!(run(dir, &two, &[]).0, 0);
    good(&["tasks", "complete", &two]);
    let shown = logs();
    assert!(shown.contains(&format!("[done: {two}")), "{shown}");
    let start = std::time::Instant::now();
    let line = loop {
        let shown = logs();
        if let Some(line) = shown
            .lines()
            .find(|line| line.contains("Done, of what you"))
        {
            break line.to_owned();
        }
        assert!(start.elapsed() < Duration::from_secs(60), "{shown}");
        std::thread::sleep(Duration::from_millis(500));
    };
    assert!(
        line.contains(&two) && !line.contains("the second"),
        "{line}"
    );
    assert!(
        !fs::read_to_string(place.join("turns.log.sent"))
            .unwrap()
            .contains("Done, of what you")
    );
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

#[test]
fn who_waits_for_another_opinion_sleeps_and_goes_on_with_it() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    // What nobody committed yet is what the other one is to look at.
    fs::write(dir.join("demo/lock.rs"), "fn wide_lock_unsaved() {}\n").unwrap();
    // Written like this, the first one does not take it for its own.
    let looks = r#"fake\u003adiary sei_code {\"path\":\"lock.rs\"}"#;
    let asks =
        format!(r#"fake:diary sei_delegate {{"title":"Look at the lock","objective":"{looks}"}}"#);
    let first = create(dir, &project, &["--objective", &asks, "Narrow the lock"]);
    let (code, _, said) = run(dir, &first, &["--no-wait"]);
    assert_eq!(code, 0, "{said}");
    let start = std::time::Instant::now();
    let until = |what: &str, is: &dyn Fn() -> Option<Value>| -> Value {
        loop {
            if let Some(found) = is() {
                return found;
            }
            let (_, all, _) = tasks(dir, &["board", "--json"]);
            assert!(start.elapsed() < Duration::from_secs(90), "{what}: {all}");
            std::thread::sleep(Duration::from_millis(300));
        }
    };
    let find = |is: &dyn Fn(&Value) -> bool| -> Option<Value> {
        let (_, all, _) = tasks(dir, &["board", "--json"]);
        all.as_array()?.iter().find(|one| is(one)).cloned()
    };
    let other = until("asked", &|| find(&|one| one["delegated"].is_object()));
    let other = other["id"].as_str().unwrap().to_owned();
    // Only then does the user decide.
    until("waits", &|| {
        find(&|one| one["id"] == json!(first) && one["held_back"].is_string())
    });
    let out = sei(dir, "hang", &["feed", "list"]);
    let feed = text(&out.stdout);
    let who = format!("the agent at work on {first} asked for this, which waits for it until");
    assert!(feed.contains(&who), "{feed}");
    let (code, _, said) = tasks(dir, &["approve", &other]);
    assert_eq!(code, 0, "{said}");
    let done = until("goes on", &|| {
        find(&|one| one["id"] == json!(first) && one["runs"][0]["outcome"] == "completed")
    });
    assert_eq!(done["runs"].as_array().unwrap().len(), 1, "{done}");
    let sent = fs::read_to_string(log.with_extension("log.sent")).unwrap();
    assert!(
        sent.contains("You ended your turn to wait") && sent.contains("wide_lock_unsaved"),
        "{sent}"
    );
}
