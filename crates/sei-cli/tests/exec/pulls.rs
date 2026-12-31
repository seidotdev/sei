//! What becomes of a pull request that a Session opened, through the real CLI, daemon, Worker and
//! Git, with what GitHub would post.
use super::channels::{done, parsed, post, ready};
use super::race::sh;
use super::*;
use serde_json::{Value, json};

const HOOK_KEY: &str = super::channels::HOOK_KEY;

#[test]
fn a_session_goes_on_after_a_clash_and_what_was_merged_is_cleared_up() {
    let (dir, project, _service) = ready();
    let home = dir.path();
    let demo = home.join("demo");
    sh(
        home,
        "git init -q --bare -b main origin.git
        cd demo; git branch -M main; git config user.name N; git config user.email n@e
        echo 1 >page; git add .; git commit -qm page
        git remote add origin ../origin.git; git remote set-url origin \"$(cd ../origin.git; pwd)\"
        git push -q origin main",
    );
    // The project is one of GitHub, whose repository is a folder here.
    let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
    db.busy_timeout(Duration::from_secs(20)).unwrap();
    db.execute(
        "UPDATE projects SET canonical_key='git:github.com/acme/api' WHERE id=?",
        [&project],
    )
    .unwrap();
    done(home, &["daemon", "start"]);
    let _up = Resident(home.to_owned());
    let add = ["channel", "add", "repo", "--project", &project];
    done(home, &[&add[..], &["--allow", "ann"]].concat());
    let list = || parsed(home, &["channel", "list", "--json"]);
    wait_for("the address", || {
        list()["channels"][0]["address"].is_string()
    });
    let address = list()["channels"][0]["address"]
        .as_str()
        .unwrap()
        .to_owned();
    let follow = ["project", "settings", &project, "--follow-pulls", "on"];
    assert_eq!(parsed(home, &follow)["settings"]["follows_pulls"], true);

    let place = ["workspace", "new", &project, "--checkout", "worktree"];
    let place = parsed(home, &place)["workspace"].take();
    let of = |name: &str| place[name].as_str().unwrap().to_owned();
    let (id, folder, branch) = (of("workspace_id"), of("root_path"), of("branch"));
    let folder = Path::new(&folder);
    let script = json!([{ "sh": "echo 2 >page" }]);
    let task = super::tasks::create(
        home,
        &project,
        &[
            "--objective",
            &format!("fake:web {script}"),
            "Turn the page",
        ],
    );
    let run = ["tasks", "run", &task, "--workspace", &id];
    let pass = ["--pass-env", "FAKE_CODEX", "--pass-env", "FAKE_TURNS_LOG"];
    done(home, &[&run[..], &pass].concat());
    let push = "git commit -qam 'Turn the page'; git push -q origin HEAD; git rev-parse HEAD";
    let head = sh(folder, push);

    let mut told = 0;
    let mut tell = |event: &str, more: Value| {
        told += 1;
        let mut body =
            json!({ "sender": { "login": "ann" }, "repository": { "full_name": "acme/api" } });
        let all = body.as_object_mut().unwrap();
        all.extend(more.as_object().unwrap().clone());
        let status = post(
            &address,
            event,
            &format!("d{told}"),
            &body.to_string(),
            HOOK_KEY,
        );
        assert_eq!(status, 202);
    };
    let pull = |action: &str, state: &str| {
        json!({ "action": action, "number": 42, "pull_request": { "number": 42, "title": "Turn the page",
            "state": state, "merged": state == "closed", "html_url": "https://example.test/42",
            "user": { "login": "ann" }, "base": { "ref": "main" },
            "head": { "ref": branch, "sha": head, "repo": { "full_name": "acme/api" } } } })
    };
    let item = || {
        let board = parsed(home, &["tasks", "board", "--json"]);
        let mut all = board.as_array().unwrap().iter();
        all.find(|item| item["id"] == *task).unwrap().clone()
    };
    tell("pull_request", pull("opened", "open"));
    assert_eq!(item()["pulls"][0]["follows"], true);
    let compared = || {
        let pull = item()["pulls"][0].take();
        assert_eq!(pull["not_compared"], Value::Null);
        !pull["clashes"].as_array().unwrap().is_empty()
    };
    assert!(!compared());

    // Somebody else turned it further.
    let after = sh(
        &demo,
        "echo 3 >page; git commit -qam 'Turn it further'; git push -q origin main; git rev-parse HEAD",
    );
    tell("push", json!({ "ref": "refs/heads/main", "after": after }));
    wait_for("the clash", compared);
    let runs = || super::tasks::ended(home, &task);
    wait_for("the Session to go on", || {
        runs() == ["completed", "completed"]
    });
    let sent = fs::read_to_string(home.join("turns.log.sent")).unwrap();
    for part in [
        "your pull request acme/api#42",
        "- page",
        &after,
        "Never rebase",
    ] {
        assert!(sent.contains(part), "{part}: {sent}");
    }
    let sessions = "SELECT count(DISTINCT agent_id) FROM runs WHERE task_id=?";
    let threads: i64 = db.query_row(sessions, [&task], |r| r.get(0)).unwrap();
    assert_eq!(threads, 1);
    let board = done(home, &["tasks", "board"]);
    assert!(board.contains("clashes with main in page"), "{board}");
    assert_eq!(item()["group"]["name"], "needs_you");
    // Nothing of the trial is in the user's repository or in the checkout.
    assert!(!sh(&demo, "git for-each-ref").contains("refs/sei/base"));

    tell("pull_request", pull("closed", "closed"));
    let over = || item()["lifecycle"] == "completed" && !folder.exists();
    wait_for("the end", over);
    assert_eq!(item()["group"]["name"], "settled");
    assert_eq!(runs().len(), 2);
}
