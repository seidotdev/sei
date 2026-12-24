//! An application that somebody else made, from the public documents and packages alone. It does
//! everything that a person does with a Space, on a network where only a relay leads there.
use super::*;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// `SEI_OUTSIDE` is a folder with that application, `main.mjs`, and what it needs; see
/// `scripts/check-example.sh`. It is told what a person would know, and its last line is a JSON object
/// with what it counted.
#[test]
fn an_application_that_others_made_does_all_that_a_person_does_with_a_space() {
    let Some(app) = std::env::var_os("SEI_OUTSIDE").map(PathBuf::from) else {
        eprintln!("skipped: SEI_OUTSIDE is not set");
        return;
    };
    let (dir, _repo, _project) = space();
    let home = dir.path();
    let agent = Arc::<Mutex<elsewhere::Agent>>::default();
    let port = elsewhere::serve(&agent);
    let config = format!(
        "listen = \"127.0.0.1:0\"\n[relay]\nendpoint = \"{}\"\n[[credentials]]\nname = \"scout\"\n\
         kind = \"ag-ui\"\nurl = \"http://127.0.0.1:{port}/talk\"\nauth = \"env://AGENT_KEY\"\n",
        remote::relay()
    );
    fs::write(home.join("space/config.toml"), config).unwrap();
    let mut start = command(home, "hang", &["daemon", "start"]);
    start
        .env("AGENT_KEY", elsewhere::KEY)
        .env("SEI_TEST_LOOPBACK", "1")
        .env("FAKE_TURNS_LOG", home.join("turns.log"));
    let out = start.output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let _up = Resident(home.to_owned());
    let folder = home.join("garden");
    git_repo(&folder);

    let knows = json!({
        "invitation": remote::invite(home, &["--relay", "--allow", "all"]),
        "folder": folder,
    });
    let told = home.join("knows.json");
    fs::write(&told, knows.to_string()).unwrap();
    let out = Command::new("timeout")
        .args(["300", "node"])
        .arg(app.join("main.mjs"))
        .arg(&told)
        .output()
        .unwrap();
    let (said, why) = (text(&out.stdout), text(&out.stderr));
    println!("{said}\n--- stderr\n{why}");
    assert!(out.status.success(), "{}", out.status);
    let counted: Value = serde_json::from_str(said.trim().lines().last().unwrap()).unwrap();
    println!("{counted}");
    let steps = counted["steps"].as_object().unwrap();
    assert!(steps.len() == 13, "{} steps", steps.len());
    for (step, went) in steps {
        assert_eq!(went, true, "{step}");
    }

    // What it says it did, as the Space and the folder have it.
    let ran = fs::read_to_string(folder.join("ran.txt")).unwrap_or_default();
    assert_eq!(ran.lines().count(), 1, "approved once, done once");
    let typed = walk(home).into_iter().find(|f| f.ends_with("typed.txt"));
    assert_eq!(fs::read_to_string(typed.unwrap()).unwrap(), "123");
    let mut left = remote::devices(home);
    left.retain(|one| one["revoked_at"].is_null());
    let labels: Vec<_> = left.iter().map(|one| one["label"].clone()).collect();
    assert_eq!(labels, [json!("desk")], "the phone was revoked");
    assert_eq!(left[0]["last_transport"], "e2ee_relay");
}
