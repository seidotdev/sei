//! Bots, as somebody uses them. What they start runs in a sandbox, so that part is tested there.
use super::*;
use serde_json::{Value, json};

#[test]
fn a_bot_has_no_files_answers_and_only_suggests_where_it_is_bound() {
    let (dir, repo, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    git_repo(&home.join("other"));
    let other = add(home, &home.join("other"));
    let log = home.join("turns.log");
    let _up = resident(home, &log);
    let run = |args: &[&str]| {
        let out = sei(home, "hang", args);
        let code = out.status.code().unwrap();
        (code, text(&out.stdout), text(&out.stderr))
    };
    let good = |args: &[&str]| {
        let (code, said, why) = run(args);
        assert_eq!(code, 0, "{args:?}: {why}");
        said
    };
    let bad = |args: &[&str]| {
        let (code, said, why) = run(args);
        assert_ne!(code, 0, "{args:?}: {said}");
        why
    };

    let new = [
        "bot",
        "create",
        "@reader",
        "--specialty",
        "Explains the demo project.",
    ];
    let why = bad(&[&new[..], &["--harness", "pi"]].concat());
    assert!(why.contains("codex or claude"), "{why}");
    good(&[&new[..], &["--projects", &project, "--harness", "codex"]].concat());
    let why = bad(&[&new[..], &["--harness", "codex"]].concat());
    assert!(
        why.contains("this name already"),
        "there is one of each name: {why}"
    );
    let status = || good(&["bot", "status", "reader"]);
    let view = || -> Value {
        serde_json::from_str(&good(&["bot", "status", "reader", "--json"])).unwrap()
    };
    let id = view()["id"].as_str().unwrap().to_owned();
    let place = home.join("space/bots").join(&id);
    assert!(
        status().contains(&format!("{project}  asks first")),
        "{}",
        status()
    );

    // It gets nothing of the project: no folder, and none of the variables approved there.
    let say = |message: &str| good(&["bot", "send", "reader", message]);
    assert!(say("hello fake:env").contains("done"));
    let given = fs::read_to_string(place.join("env.json")).unwrap();
    assert!(
        given.contains("HOME") && !given.contains("FAKE_CODEX"),
        "{given}"
    );
    assert!(!repo.join("hello.txt").exists());
    let sent = sent(&place.join("turns.log")).join("\n");
    assert!(sent.contains("Your specialty") && sent.contains("Explains the demo project."));

    // A suggestion is kept and shown, and nothing starts.
    let suggest = |project: &str, title: &str| {
        let task = json!({ "project": project, "title": title, "objective": "Say why." });
        say(&format!(
            "In demo, please. fake:diary sei_propose_task {task}"
        ))
    };
    let shown = suggest("demo", "Add a page");
    assert!(
        shown.starts_with("Noted.") && shown.contains("suggested  Add a page"),
        "{shown}"
    );
    assert!(
        shown.contains(&project) && shown.contains("codex"),
        "{shown}"
    );
    let why = bad(&["session", "send", &id, "hi", "--pass-env", "FAKE_CODEX"]);
    assert!(why.contains("a Bot gets no environment"), "{why}");
    let waits = view()["proposals"].clone();
    let task = waits[0].as_str().unwrap().to_owned();
    assert_eq!(waits.as_array().unwrap().len(), 1);
    assert!(status().contains(&task));
    let answer = || fs::read_to_string(place.join("turns.log.diary")).unwrap();
    let shown = suggest(&other, "Look there too");
    assert!(!shown.contains("suggested"), "{shown}");
    assert!(answer().contains("no project of yours"), "{}", answer());
    say("fake:diary sei_board {}");
    assert!(
        answer().contains(&task) && !answer().contains(&other),
        "{}",
        answer()
    );

    // An agent answers for nobody, and gives no Bot more than it has.
    for args in [
        &["bot", "proposals", "approve", "reader", &task][..],
        &[
            "bot",
            "policy",
            "set",
            "reader",
            "--project",
            &project,
            "--allow-dispatch",
        ],
        &["bot", "set", "reader", "--bind", &other],
        &["bot", "resume", "reader"],
    ] {
        let out = command(home, "hang", args)
            .env("CLAUDECODE", "1")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}: {}", text(&out.stdout));
        assert!(
            text(&out.stderr).contains("yourself"),
            "{}",
            text(&out.stderr)
        );
    }
    good(&["bot", "proposals", "withdraw", "reader", &task]);
    assert_eq!(view()["proposals"], json!([]));

    // A value that a project may use is not written down, however the model came by it.
    let hidden = log.display().to_string().replace('/', "\\u002f");
    let task = json!({ "project": "demo", "title": "TITLE", "objective": "Say why." });
    let task = task.to_string().replace("TITLE", &format!("Read {hidden}"));
    let shown = say(&format!("In demo. fake:diary sei_propose_task {task}"));
    assert!(shown.contains("suggested  Read [REDACTED]"), "{shown}");
    let last = view()["proposals"][0].as_str().unwrap().to_owned();
    good(&["bot", "proposals", "withdraw", "reader", &last]);
    bad(&["bot", "proposals", "approve", "reader", &task]);

    // What it may start by itself ends with the model it was given for.
    let policy = [
        "bot",
        "policy",
        "set",
        "reader",
        "--project",
        &project,
        "--allow-dispatch",
    ];
    assert!(good(&policy).contains("starts Tasks by itself on codex"));
    good(&["bot", "set", "reader", "--harness", "claude"]);
    assert!(status().contains("asks first") && status().contains("claude"));
    let shown = suggest("demo", "Add another page");
    assert!(
        shown.starts_with("Noted.") && shown.contains("suggested"),
        "{shown}"
    );

    // It is a conversation, not a Session that runs whatever it is told.
    bad(&["-p", "-r", &id, "fake:edit"]);
    assert!(!good(&["agents"]).contains(&id));

    // A pause ends its turn, and holds until somebody lets it go on.
    let mut client = command(home, "hang", &["bot", "send", "reader", "fake:hang"]);
    let mut client = client
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("its turn", || {
        fs::read_to_string(place.join("turns.log.sent"))
            .unwrap()
            .contains("prompt:fake:hang")
    });
    assert!(good(&["bot", "pause", "reader"]).contains(&format!("stopped {id}")));
    assert!(!client.wait().unwrap().success());
    let why = bad(&["bot", "send", "reader", "hello fake:edit"]);
    assert!(why.contains("paused"), "{why}");
    good(&["bot", "resume", "reader"]);

    // The two that are always there work the same way: one for all projects, one for its own.
    let task = json!({ "project": "other", "title": "From sei", "objective": "Say why." });
    let ask = format!("In other, please. fake:diary sei_propose_task {task}");
    let why = bad(&["bot", "send", "@sei", &ask]);
    assert!(why.contains("sei bot set"), "{why}");
    good(&["bot", "set", "@sei", "--harness", "codex"]);
    let shown = good(&["bot", "send", "@sei", &ask]);
    assert!(
        shown.starts_with("Noted.") && shown.contains("suggested  From sei"),
        "{shown}"
    );
    let all: Value = serde_json::from_str(&good(&["bot", "list", "--json"])).unwrap();
    let of = |project: &str| {
        let its = |bot: &&Value| {
            bot["role"] == "project_coordinator" && bot["projects"] == json!([project])
        };
        all.as_array().unwrap().iter().find(its).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    for its in [of(&project), of(&other)] {
        good(&["bot", "set", &its, "--harness", "codex"]);
    }
    let shown = good(&["bot", "send", &of(&project), &ask]);
    assert!(!shown.contains("suggested"), "{shown}");
    let shown = good(&["bot", "send", &of(&other), &ask]);
    assert!(shown.contains("suggested  From sei"), "{shown}");
    let why = bad(&["bot", "set", &of(&project), "--bind", &other]);
    assert!(why.contains("its own"), "{why}");
}
