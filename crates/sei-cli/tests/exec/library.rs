//! What a user says to everybody in a project and keeps with it, through the real CLI, daemon and
//! Worker.
use super::purging::permit;
use super::tasks::{create, ready, run};
use super::*;
use serde_json::{Value, json};

#[test]
fn a_task_opens_the_version_it_was_given_and_nothing_is_left_of_what_was_erased() {
    let (dir, project, log, _up) = ready();
    let dir = dir.path();
    let good = |args: &[&str]| -> String {
        let out = sei(dir, "hang", args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    let says = dir.join("house.md");
    fs::write(&says, "Write short names.\n").unwrap();
    let says = says.to_str().unwrap();
    good(&["project", "settings", &project, "--instructions", says]);

    let from = dir.join("from");
    let spec = from.join("api/spec.md");
    fs::create_dir_all(spec.parent().unwrap()).unwrap();
    fs::write(&spec, "PLUMCAKE waits 40 ms\nthen 80 ms\n").unwrap();
    fs::write(from.join(".env"), "KEY=1").unwrap();
    std::os::unix::fs::symlink("/etc/hosts", from.join("hosts")).unwrap();
    let add = ["project", "files", "add", &project, from.to_str().unwrap()];
    let out = sei(dir, "hang", &add);
    let (kept, left) = (text(&out.stdout), text(&out.stderr));
    assert!(
        out.status.success() && kept.lines().count() == 1,
        "{kept}{left}"
    );
    assert!(
        left.contains(".env") && left.contains("it is a link"),
        "{left}"
    );
    let first = kept.split_whitespace().next().unwrap().to_owned();
    fs::write(&spec, "waits 50 ms\n").unwrap();
    let second = good(&add);
    let second = second.split_whitespace().next().unwrap();
    assert_eq!(second, first.replace("@1", "@2"));

    let asks = |given: Value| -> Value {
        let objective = format!("fake:diary sei_library {given}");
        let new = ["--objective", &objective, "--use", &first, "Build it"];
        let task = create(dir, &project, &new);
        let (code, _, said) = run(dir, &task, &[]);
        assert_eq!(code, 0, "{said}");
        let got = fs::read(log.with_extension("log.diary")).unwrap();
        let got: Value = serde_json::from_slice(&got).unwrap();
        let told = got["contentItems"][0]["text"].as_str().unwrap();
        assert_eq!(got["success"], true, "{told}");
        serde_json::from_str(told).unwrap()
    };
    let read = asks(json!({ "open": first, "from": 2 }));
    assert_eq!(read["text"], "then 80 ms\n");
    let sent = fs::read_to_string(log.with_extension("log.sent")).unwrap();
    assert!(
        sent.contains("Write short names.") && sent.contains(&first),
        "{sent}"
    );
    let saved = asks(json!({ "open": first, "save": true }));
    let at = Path::new(saved["saved"].as_str().unwrap());
    assert!(at.ends_with(Path::new(&first).join("spec.md")), "{saved}");
    let start = std::time::Instant::now();
    while at.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "it is still there"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let to = dir.join("to");
    let save = |file: &str| {
        let to = to.to_str().unwrap();
        sei(
            dir,
            "hang",
            &["project", "files", "save", &project, file, "--to", to],
        )
    };
    assert!(save("from/api/spec.md@1").status.success());
    let old = fs::read_to_string(to.join("spec.md")).unwrap();
    assert!(old.starts_with("PLUMCAKE"), "{old}");
    assert!(
        !save("from/api/spec.md").status.success(),
        "it would write over the other"
    );
    assert!(save("from").status.success());
    let new = fs::read_to_string(to.join("from/api/spec.md")).unwrap();
    assert_eq!(new, "waits 50 ms\n");

    let all: Value =
        serde_json::from_str(&good(&["project", "context", &project, "--json"])).unwrap();
    assert_eq!(
        all["instructions"].as_str().map(str::trim),
        Some("Write short names."),
        "{all}"
    );

    // Who works from it waits, and the other version is still there.
    let waits = create(
        dir,
        &project,
        &["--objective", "fake:edit", "--use", &first, "Later"],
    );
    let erase = ["project", "files", "erase", &project, "from/api/spec.md@1"];
    // Sei leaves what is new alone for a while, in case something is about to refer to it.
    for file in purging::holding(&dir.join("space/blobs"), "PLUMCAKE") {
        let file = fs::File::options().write(true).open(file).unwrap();
        let before = std::time::SystemTime::now() - Duration::from_secs(3600);
        file.set_modified(before).unwrap();
    }
    let id = permit(dir, &erase, "allow c.md@1");
    let go = [&erase[..], &["--grant", &id]].concat();
    let (code, shown) = typing(command(dir, "hang", &go), "purge c.md@1\n");
    assert!(code == 0 && shown.contains("is cleared"), "{shown}");
    let left = purging::holding(&dir.join("space"), "PLUMCAKE");
    assert_eq!(left, Vec::<PathBuf>::new());
    let (code, _, said) = run(dir, &waits, &[]);
    assert!(code != 0 && said.contains("file"), "{said}");
    assert!(good(&["project", "files", "list", &project]).contains(second));
}
