//! Purging, as the person at this machine does it. Every Space here is made for its test.
use super::*;
use std::os::unix::fs::PermissionsExt;

/// Every file below `dir` that still holds `text`.
pub(super) fn holding(dir: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let kind = fs::symlink_metadata(&path).unwrap().file_type();
        if kind.is_dir() {
            found.extend(holding(&path, text));
        } else if kind.is_file() {
            let bytes = fs::read(&path).unwrap();
            if bytes
                .windows(text.len())
                .any(|part| part == text.as_bytes())
            {
                found.push(path);
            }
        }
    }
    found
}

fn grants(dir: &Path) -> i64 {
    let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
    db.query_row("SELECT count(*) FROM purge_grants", [], |r| r.get(0))
        .unwrap()
}

/// Permit a purge at a terminal and return the permission's ID.
pub(super) fn permit(dir: &Path, args: &[&str], typed: &str) -> String {
    let all = [args, &["--allow"]].concat();
    let (code, shown) = typing(command(dir, "hang", &all), &format!("{typed}\n"));
    assert_eq!(code, 0, "{shown}");
    let id = shown.lines().last().unwrap().trim().to_owned();
    assert!(!id.is_empty() && !id.contains(' '), "{shown}");
    id
}

pub(super) fn end(id: &str) -> &str {
    &id[id.len() - 6..]
}

#[test]
fn one_event_goes_only_when_somebody_permits_exactly_it_and_then_confirms() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.join("turns.log");
    let _daemon = resident(dir, &log);
    let exec = ["exec", "--project", &project, "--harness", "claude"];
    let id = turn(dir, &[&exec[..], &["PLUMCAKE fake:edit one"]].concat());
    assert_eq!(go_on(dir, &log, &id, "fake:edit two", &[]).0, 0);
    let (event, other): (String, String) = {
        let db = rusqlite::Connection::open(dir.join("space/sei.db")).unwrap();
        let nth = "SELECT id FROM timeline_events WHERE agent_id='agt_'||substr(?,5) AND kind='message.user' ORDER BY seq LIMIT 1 OFFSET ?";
        let get = |n: i64| {
            db.query_row(nth, rusqlite::params![id, n], |r| r.get(0))
                .unwrap()
        };
        (get(0), get(1))
    };
    assert!(
        positions(dir, &id)
            .iter()
            .any(|(_, _, line)| line.contains(&event))
    );
    // What the harness itself keeps, and the record of another conversation.
    let native: String = rusqlite::Connection::open(dir.join("space/sei.db"))
        .unwrap()
        .query_row(
            "SELECT native_session_id FROM physical_sessions WHERE agent_id='agt_'||substr(?,5)",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    let theirs = dir.join("claude/projects/demo");
    fs::create_dir_all(&theirs).unwrap();
    let record = theirs.join(format!("{native}.jsonl"));
    fs::write(&record, "PLUMCAKE").unwrap();
    let unrelated = theirs.join("0a0a0a0a-0000-4000-8000-000000000001.jsonl");
    fs::write(&unrelated, "something else").unwrap();
    assert!(!holding(&dir.join("space"), "PLUMCAKE").is_empty());

    // Looking needs nobody, changes nothing, and says what a purge does not reach.
    let look = ["diary", "erase-event", &event];
    let out = sei(dir, "hang", &look);
    let said = text(&out.stderr);
    assert!(out.status.success(), "{said}");
    for part in [
        "PLUMCAKE",
        id.as_str(),
        record.to_str().unwrap(),
        "Backups and exports that you made",
        "A disk that is put back to an earlier state as a whole",
        "can be guessed from its digest",
        "cannot be undone",
        "Nothing was purged",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }

    // Neither step is for a pipe, an agent, or somebody who types something else.
    let with = |more: &[&str]| command(dir, "hang", &[&look[..], more].concat());
    let word = format!("allow {}\n", end(&event));
    let piped = with(&["--allow"]).output().unwrap();
    assert_eq!(piped.status.code(), Some(3), "{}", text(&piped.stderr));
    for agent in ["SEI_CLI_RUN", "CLAUDECODE", "CODEX_THREAD_ID"] {
        let mut asked = with(&["--allow"]);
        asked.env(agent, "1");
        assert_eq!(typing(asked, &word).0, 3, "{agent}");
    }
    assert_eq!(typing(with(&["--allow"]), "yes\n").0, 1);
    assert_eq!(grants(dir), 0);

    // The permission is for this event only, and permits: it purges nothing.
    let grant = permit(
        dir,
        &[&look[..], &["--vendor-transcripts"]].concat(),
        word.trim(),
    );
    assert_eq!(grants(dir), 1);
    assert!(record.exists() && !holding(&dir.join("space"), "PLUMCAKE").is_empty());
    let run = ["--grant", &grant];
    assert_eq!(with(&run).output().unwrap().status.code(), Some(3));
    assert_eq!(typing(with(&run), &word).0, 1, "that word only permits");
    let another = ["diary", "erase-event", &other, "--grant", &grant];
    let confirm = format!("purge {}\n", end(&other));
    let (code, shown) = typing(command(dir, "hang", &another), &confirm);
    assert!(code != 0 && !shown.contains("Purged"), "{shown}");
    assert!(!holding(&dir.join("space"), "PLUMCAKE").is_empty());

    let confirm = format!("purge {}\n", end(&event));
    let (code, shown) = typing(with(&run), &confirm);
    assert_eq!(code, 0, "{shown}");
    assert!(shown.contains("Purged."), "{shown}");
    assert!(!record.exists() && unrelated.exists());
    assert_eq!(holding(&dir.join("space"), "PLUMCAKE"), [] as [PathBuf; 0]);

    // Asked again, as after a lost answer, it tells how that ended and asks for nothing.
    let (code, shown) = typing(with(&run), "");
    assert!(code == 0 && shown.contains("was used"), "{shown}");
    assert!(!shown.contains("PLUMCAKE"), "{shown}");

    // The Session goes on in a thread that never knew it.
    let (code, said, given) = go_on(dir, &log, &id, "fake:edit three", &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(given[0], "start");
    let given = given.join("\n");
    assert!(
        given.contains("fake:edit two") && !given.contains("PLUMCAKE"),
        "{given}"
    );
    let agents = sei(dir, "hang", &["agents", "--json"]);
    assert!(!text(&agents.stdout).contains("PLUMCAKE"));

    // Without being asked for, the harness's own record stays.
    fs::write(&record, "kept").unwrap();
    let look = ["diary", "erase-event", &other];
    let grant = permit(dir, &look, &format!("allow {}", end(&other)));
    let run = [&look[..], &["--grant", &grant]].concat();
    let typed = format!("purge {}\n", end(&other));
    let (code, shown) = typing(command(dir, "hang", &run), &typed);
    assert!(code == 0 && shown.contains("Purged."), "{shown}");
    assert!(record.exists());
}

#[test]
fn a_whole_session_goes_but_for_what_a_fork_reads_unless_that_is_permitted_too() {
    let (dir, repo, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.join("turns.log");
    let _daemon = resident(dir, &log);
    let snapshots = || {
        let args = ["for-each-ref", "--format=%(refname)", "refs/sei"];
        let out = Command::new("git").arg("-C").arg(&repo).args(args).output();
        text(&out.unwrap().stdout).lines().count()
    };
    let id = turn(
        dir,
        &["exec", "--project", &project, "PLUMCAKE fake:edit one"],
    );
    let first = snapshots();
    assert_eq!(go_on(dir, &log, &id, "QUINCEJAM fake:edit two", &[]).0, 0);
    let cut = before(dir, &id, "QUINCEJAM");
    let (code, fork, said) = session(dir, &["fork", &id, "--at-seq", &cut]);
    assert_eq!(code, 0, "{said}");
    let fork = fork.trim().to_owned();
    let args = ["session", "purge", &id];
    let space = dir.join("space");

    // It is at work, so nothing is taken from under it.
    let grant = permit(dir, &args, &format!("allow {}", end(&id)));
    let hanging = [&["--bg", "--resume", &id][..], &PASS, &["fake:hang"]].concat();
    let out = sei(dir, "hang", &hanging);
    if out.status.success() {
        wait_for("the turn", || live(dir, &id));
        let run = [&args[..], &["--grant", &grant]].concat();
        let (code, shown) = typing(command(dir, "hang", &run), &format!("purge {}\n", end(&id)));
        assert!(code != 0 && !shown.contains("Purged"), "{shown}");
        assert!(sei(dir, "hang", &["stop", &id]).status.success());
        wait_for("the stop", || !live(dir, &id));
    } else {
        panic!("{}", text(&out.stderr));
    }

    // That permission was for what it had then. A new one names the fork that keeps its part.
    let run = [&args[..], &["--grant", &grant]].concat();
    let (code, shown) = typing(command(dir, "hang", &run), &format!("purge {}\n", end(&id)));
    assert!(code != 0 && !shown.contains("Purged"), "{shown}");
    let said = text(&sei(dir, "hang", &args).stderr);
    assert!(said.contains("--shared") && said.contains(&fork), "{said}");
    assert!(said.contains("snapshots of the code"), "{said}");
    assert!(snapshots() > first && first > 0);
    let grant = permit(dir, &args, &format!("allow {}", end(&id)));
    let run = [&args[..], &["--grant", &grant]].concat();
    let (code, shown) = typing(command(dir, "hang", &run), &format!("purge {}\n", end(&id)));
    assert!(code == 0 && shown.contains("Purged."), "{shown}");
    assert_eq!(holding(&space, "QUINCEJAM"), [] as [PathBuf; 0]);
    assert_eq!(snapshots(), first, "those of the part that the fork reads");
    let kept = |id: &str| text(&sei(dir, "hang", &["logs", id]).stdout);
    assert!(kept(&fork).contains("PLUMCAKE"), "{}", kept(&fork));

    // The only automatic backup is one from after it. In a folder of its own it can be read.
    let auto: Vec<_> = (fs::read_dir(space.join("backups/auto")).unwrap())
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(auto.len(), 1);
    let looking = tempfile::tempdir().unwrap();
    let opened = looking.path().join("space");
    fs::create_dir(&opened).unwrap();
    fs::set_permissions(&opened, fs::Permissions::from_mode(0o700)).unwrap();
    fs::copy(&auto[0], opened.join("sei.db")).unwrap();
    let args = [Path::new("-R"), &space.join("purge"), &opened];
    assert!(Command::new("cp").args(args).status().unwrap().success());
    let there = |args: &[&str]| sei(looking.path(), "hang", args);
    let shown = text(&there(&["logs", &fork]).stdout);
    assert!(
        shown.contains("PLUMCAKE") && !shown.contains("QUINCEJAM"),
        "{shown}"
    );
    let refused = there(&["session", "send", &fork, "more"]);
    assert_eq!(refused.status.code(), Some(5), "{}", text(&refused.stderr));
    assert!(there(&["daemon", "stop"]).status.success());

    // Asked for, that part goes too, and the fork goes on without it.
    let args = ["session", "purge", &id, "--shared"];
    let grant = permit(dir, &args, &format!("allow {}", end(&id)));
    let run = [&args[..], &["--grant", &grant]].concat();
    let (code, shown) = typing(command(dir, "hang", &run), &format!("purge {}\n", end(&id)));
    assert!(code == 0 && shown.contains("Purged."), "{shown}");
    assert_eq!(holding(&space, "PLUMCAKE"), [] as [PathBuf; 0]);
    assert_eq!(snapshots(), 0);
    let (code, said, given) = go_on(dir, &log, &fork, "fake:edit four", &[]);
    assert_eq!(code, 0, "{said}");
    assert!(!given.join("\n").contains("PLUMCAKE"), "{given:?}");
}

#[test]
fn who_is_still_reading_the_history_gets_no_more_of_it_after_the_purge() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    allow(dir, &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let log = dir.join("turns.log");
    fs::write(log.with_extension("log.go"), "").unwrap();
    let _daemon = resident(dir, &log);
    let id = turn(dir, &["exec", "--project", &project, "fake:flood"]);
    let args = ["session", "purge", &id];
    let grant = permit(dir, &args, &format!("allow {}", end(&id)));
    let run = [&args[..], &["--grant", &grant]].concat();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut seen = 0;
    let result = runtime.block_on(async {
        let link = sei_link::local::connect(&dir.join("space"), false, None).await;
        let mut link = link.unwrap().unwrap();
        let params = serde_json::json!({ "target": id, "follow": true });
        link.call_streaming("session.attach", params, None, |topic, _| {
            if topic == "agent.event" {
                seen += 1;
            }
            // It stops reading with most of the history still to come.
            if seen == 1 && topic == "agent.event" {
                let typed = format!("purge {}\n", end(&id));
                let (code, shown) = typing(command(dir, "hang", &run), &typed);
                assert_eq!(code, 0, "{shown}");
            }
        })
        .await
    });
    let refused = result.expect_err("a view that changed");
    assert!(
        format!("{refused:?}").contains("ResyncRequired"),
        "{refused:?}"
    );
    assert!(seen < 1404, "{seen}");
}

#[test]
fn a_client_that_claims_a_terminal_still_needs_the_permission() {
    let (dir, _repo, project) = space();
    let dir = dir.path();
    let _daemon = resident(dir, &dir.join("turns.log"));
    let out = sei(
        dir,
        "edit",
        &[
            "exec",
            "--project",
            &project,
            "--pass-env",
            "FAKE_CODEX",
            "PLUMCAKE fake:edit",
        ],
    );
    let made: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = made["session"]["session_id"].as_str().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let ask = |more: serde_json::Value| {
        let mut params = serde_json::json!({ "target": id });
        let more = more.as_object().unwrap().clone();
        params.as_object_mut().unwrap().extend(more);
        runtime.block_on(async {
            let link = sei_link::local::connect(&dir.join("space"), false, None).await;
            let mut link = link.unwrap().unwrap();
            link.call_streaming("agent.purge", params, None, |_, _| {})
                .await
        })
    };
    let review = ask(serde_json::json!({ "step": "review" })).unwrap();
    let seen = &review["scope_sha256"];
    for params in [
        serde_json::json!({ "step": "run", "interactive": true, "scope_sha256": seen }),
        serde_json::json!({ "step": "run", "interactive": true, "scope_sha256": seen, "grant": "made-up" }),
        serde_json::json!({ "step": "allow", "scope_sha256": seen }),
        serde_json::json!({ "step": "allow", "interactive": true, "scope_sha256": "0" }),
        serde_json::json!({ "interactive": true }),
    ] {
        assert!(ask(params.clone()).is_err(), "{params}");
    }
    assert_eq!(grants(dir), 0);
    assert!(!holding(&dir.join("space"), "PLUMCAKE").is_empty());
}
