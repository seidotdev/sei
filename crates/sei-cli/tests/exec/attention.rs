//! What interrupts a person, what waits for them, and what goes on while they are away.
use super::remote::{configure, paired, run, there};
use super::tasks::{create, ended};
use super::*;
use serde_json::{Value, json};
use std::io::BufRead;

fn good(home: &Path, args: &[&str]) -> Value {
    let (code, out, said) = run(home, args);
    assert_eq!(code, 0, "{args:?}: {said}");
    serde_json::from_str(&out).unwrap_or_default()
}

fn feed(home: &Path) -> Value {
    good(home, &["feed", "list", "--limit", "2", "--json"])
}

fn at(card: &Value) -> String {
    let text = |key: &str| card[key].as_str().unwrap();
    format!("{}@{}", text("card_id"), &text("version")[..8])
}

/// Everything that `sei feed watch` says, until it is dropped.
struct Watch(std::process::Child, std::sync::mpsc::Receiver<Value>);

impl Watch {
    fn new(mut command: Command) -> Self {
        let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
        let out = std::io::BufReader::new(child.stdout.take().unwrap());
        let (send, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                let _ = send.send(serde_json::from_str(&line).unwrap());
            }
        });
        Self(child, said)
    }

    fn next(&self) -> Value {
        self.1.recv_timeout(Duration::from_secs(30)).unwrap()
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn many_alike_are_one_thing_to_look_at_and_each_is_answered_by_itself() {
    let (dir, _, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    configure(home, None);
    let config = home.join("space/config.toml");
    let listen = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{listen}[feed]\nmost_minutes = 10\n")).unwrap();
    let log = home.join("turns.log");
    let _up = resident(home, &log);
    let (phone, _) = paired(home, "phone", &[]);
    let here = Watch::new(command(home, "hang", &["feed", "watch", "--json"]));
    let away = ["--host", "work", "feed", "watch", "--json"];
    let away = Watch::new(command(phone.path(), "hang", &away));

    let fails = |title: &str| {
        let made = create(home, &project, &["--verify", "exit 7", title]);
        assert_eq!(tasks::run(home, &made, &[]).0, 1);
        made
    };
    // The first two are told of one by one, here and not on the phone.
    for n in 0..2 {
        let id = fails(&format!("Fail {n} fake:edit"));
        assert_eq!(here.next()["card_id"], json!(id));
    }
    fails("Fail 2 fake:edit");
    fails("Fail 3 fake:edit");
    let done = create(home, &project, &["Review me fake:edit"]);
    assert_eq!(tasks::run(home, &done, &[]).0, 0);
    // Of two things to look at, one is four cards.
    let all = feed(home);
    let cards = all["cards"].as_array().unwrap();
    assert_eq!(
        (cards.len(), &all["folded"], &all["minutes"]),
        (5, &json!(0), &json!(30))
    );
    let same: Vec<_> = cards
        .iter()
        .filter(|card| card["same_cause"] == 4)
        .collect();
    assert_eq!(same.len(), 4);
    let (_, shown, _) = run(home, &["feed", "list"]);
    assert_eq!(shown.matches("Try the same again").count(), 1, "{shown}");
    assert!(
        shown.contains("5 wait for you, about 30 minutes"),
        "{shown}"
    );

    // The answer is for the cards that it names, each as it was looked at.
    let (one, seen) = at(same[0])
        .split_once('@')
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
        .unwrap();
    let stale = format!("{}@00000000", same[1]["card_id"].as_str().unwrap());
    let also = [stale, at(same[2])].join(",");
    let args = [
        "feed", "respond", &one, "cancel", "--seen", &seen, "--also", &also,
    ];
    let (code, out, said) = run(home, &args);
    assert_eq!((code, out.lines().count()), (1, 2), "{out} {said}");
    assert!(said.contains("changed since you looked"), "{said}");
    let left = feed(home);
    let left: Vec<_> = left["cards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|card| &card["card_id"])
        .collect();
    assert!(
        left.len() == 3
            && left.contains(&&same[1]["card_id"])
            && left.contains(&&same[3]["card_id"]),
        "{left:?}"
    );

    // Twenty minutes of work wait, so what starts at a set time waits as well. What a person
    // starts does not.
    let later = create(home, &project, &["--no-review", "Later fake:edit"]);
    let soon = "SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now','+2 seconds')";
    let soon = rusqlite::Connection::open_in_memory()
        .unwrap()
        .query_row(soon, [], |r| r.get::<_, String>(0));
    let set = ["tasks", "schedule", &later, "--at", &soon.unwrap()];
    good(home, &[&set[..], &PASS].concat());
    let board = || run(home, &["tasks", "board"]).1;
    wait_for("it to wait", || board().contains("waits for room since"));
    assert!(ended(home, &later).is_empty());
    let by_hand = create(home, &project, &["--no-review", "By hand fake:edit"]);
    assert_eq!(tasks::run(home, &by_hand, &[]).0, 0);
    // Once they are answered, it goes on by itself.
    for card in feed(home)["cards"].as_array().unwrap() {
        let (id, seen) = at(card)
            .split_once('@')
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .unwrap();
        run(home, &["feed", "respond", &id, "cancel", "--seen", &seen]);
    }
    wait_for("its run", || ended(home, &later) == ["completed"]);

    // An emergency stop interrupts everybody, at once and wherever they are.
    good(home, &["estop"]);
    assert_eq!(away.next()["kind"], "stopped");
    let mut last = here.next();
    while last["kind"] != "stopped" {
        last = here.next();
    }
}

#[test]
fn being_away_and_a_guess_decide_nothing() {
    let (dir, repo, project) = space();
    let home = dir.path();
    allow(home, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    configure(home, None);
    let config = home.join("space/config.toml");
    let listen = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{listen}[feed]\nguess = \"codex\"\n")).unwrap();
    let room = home.join("space/bots/aside");
    fs::create_dir_all(&room).unwrap();
    fs::write(
        room.join("guess"),
        json!({ "answer": "approve", "confidence": 0.9 }).to_string(),
    )
    .unwrap();
    let up = resident(home, &home.join("turns.log"));
    let (phone, _) = paired(home, "phone", &[]);

    // Neither an agent nor a wrong limit changes it.
    let mut by_agent = command(home, "hang", &["mode", "afk"]);
    let out = by_agent.env("CLAUDECODE", "1").output().unwrap();
    assert!(
        text(&out.stderr).contains("yourself"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(run(home, &["mode", "quiet", "--max-workers", "2"]).0, 2);
    let away = good(
        home,
        &[
            "mode",
            "afk",
            "--budget-usd",
            "5",
            "--max-workers",
            "2",
            "--json",
        ],
    );
    assert_eq!(
        (&away["mode"], &away["budget_microusd"], &away["brief"]),
        (&json!("afk"), &json!(5_000_000), &Value::Null)
    );
    assert_eq!(
        there(phone.path(), &["mode", "--json"])
            .1
            .parse::<Value>()
            .unwrap()["mode"],
        "afk"
    );

    let task = create(home, &project, &["Release fake:ask"]);
    assert_eq!(tasks::run(home, &task, &[]).0, 3);
    // The model saw the question, and all of it is as open as before. Nobody is told what it said.
    let asked = room.join("asked");
    wait_for("the guess", || {
        fs::read_to_string(&asked).is_ok_and(|text| text.contains("touch ran.txt"))
    });
    let gate = || {
        let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
        let of = "SELECT status||coalesce(payload_json->>'$.guess.approve','') FROM gates";
        db.query_row(of, [], |r| r.get::<_, String>(0)).unwrap()
    };
    wait_for("it to be kept", || gate() == "pending1");
    let card = feed(home)["cards"][0].clone();
    assert!(!card.to_string().contains("guess"), "{card}");
    assert!(!repo.join("ran.txt").exists());
    // Whatever else goes on, the model is asked once, by the next daemon too.
    drop(up);
    wait_for("the daemon to go", || daemon_gone(home));
    let _up = resident(home, &home.join("turns.log"));
    let other = create(home, &project, &["Tidy up fake:ask"]);
    assert_eq!(tasks::run(home, &other, &[]).0, 3);
    let lines = || fs::read_to_string(&asked).unwrap().lines().count();
    wait_for("the guess at the other one", || lines() > 1);
    let seen = &card["version"].as_str().unwrap()[..8];
    good(
        home,
        &[
            "feed",
            "respond",
            card["card_id"].as_str().unwrap(),
            "deny",
            "--seen",
            seen,
        ],
    );
    let found = good(home, &["feed", "guesses", "--json"]);
    assert_eq!(
        (&found["would_have_approved"], &found["same"]),
        (&json!(1), &json!(0))
    );
    assert_eq!(lines(), 2);

    let (code, shown, said) = run(home, &["mode", "active"]);
    assert!(
        code == 0 && shown.contains("2 waiting for you") && shown.contains("Release"),
        "{shown} {said}"
    );
    assert!(good(home, &["mode", "--json"])["brief"].is_null());
}
