//! A Space without the public network, and what a report about it gives away.
use super::channels::{done, parsed, ready, refused, with_keys};
use super::*;
use serde_json::json;
use std::{os::unix::fs::PermissionsExt, sync::atomic::Ordering};

/// Everything Sei itself would contact is one service on this machine, which counts.
#[test]
fn offline_mode_blocks_all_public_egress_from_the_first_moment() {
    let (dir, project, service) = ready();
    let home = dir.path();
    let config = home.join("space/config.toml");
    let before = fs::read_to_string(&config).unwrap();
    let relay = format!(
        "[relay]\nendpoint = \"http://127.0.0.1:{}\"\n",
        service.port
    );
    // The same port each time it opens it.
    let at = std::net::UdpSocket::bind("127.0.0.1:0").and_then(|free| free.local_addr());
    let at = at.unwrap();
    let all = format!("listen = \"{at}\"\nfunnel = 443\n{before}\n{relay}");
    fs::write(&config, all).unwrap();
    let program = home.join("fake-tailscale.py");
    fs::copy(fake_codex().with_file_name("fake-tailscale.py"), &program).unwrap();
    let start = |args: &[&str]| {
        let mut start = with_keys(home, args);
        start.env("FAKE_CODEX", "edit");
        let out = start.env("SEI_TAILSCALE_BIN", &program).output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        Resident(home.to_owned())
    };
    let reached = || service.reached.load(Ordering::SeqCst);
    let silent = || {
        let before = reached();
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(reached(), before);
    };
    let tunnel = home.join("up");
    let channels = || parsed(home, &["channel", "list", "--json"])["channels"].clone();

    // Online, each of them is used.
    let up = start(&["daemon", "start"]);
    for name in ["team", "repo"] {
        let add = ["channel", "add", name, "--project", &project];
        done(home, &[&add[..], &["--allow", "42"]].concat());
    }
    wait_for("the chat", || reached() > 0);
    wait_for("the tunnel", || tunnel.exists());
    let chat = channels()[0]["channel_id"].as_str().unwrap().to_owned();
    done(home, &["channel", "remove", &chat]);
    std::thread::sleep(Duration::from_millis(500));
    let before = reached();
    let (device, _) = remote::paired(home, "laptop", &[]);
    let since = Instant::now();
    wait_for("the relay", || reached() > before);
    let add = ["channel", "add", "team", "--project", &project];
    done(home, &[&add[..], &["--allow", "42"]].concat());

    // A daemon that runs already lets go of all of them.
    let same = start(&["daemon", "start", "--offline"]);
    std::mem::forget(same);
    wait_for("the tunnel to end", || {
        let said = fs::read_to_string(&tunnel).unwrap();
        let mut pids = said.split(' ').filter_map(|pid| pid.parse().ok());
        !pids.any(alive)
    });
    // Whoever is connected gets 2 seconds to leave, and the relay is in use until then.
    std::thread::sleep(Duration::from_secs(5));
    // It tries a relay that does not answer again after at most twice the time so far.
    let before = reached();
    std::thread::sleep(since.elapsed() * 2 + Duration::from_secs(1));
    assert_eq!(reached(), before);
    let listed = channels();
    assert!(
        listed[0]["error"].to_string().contains("offline"),
        "{listed}"
    );
    let other = format!("http://127.0.0.1:{}", service.port);
    let said = refused(home, &["space", "set-relay", &other]);
    assert!(said.contains("offline"), "{said}");
    // The local network is not the public one.
    let (code, _, said) = remote::there(device.path(), &["agents"]);
    assert_eq!(code, 0, "{said}");

    // One that starts offline contacts nobody in between either, and works.
    drop(up);
    fs::remove_file(&tunnel).unwrap();
    let before = reached();
    let up = start(&["daemon", "start", "--offline"]);
    // Told only once it runs, it would be online for a moment.
    let pid = daemon_pid(home).to_string();
    let ps = ["-ww", "-o", "args=", "-p", &pid];
    let ps = Command::new("ps").args(ps).output().unwrap();
    let begun = text(&ps.stdout);
    assert!(begun.contains("--offline"), "{begun}");
    done(home, &["exec", "--project", &project, "write it"]);
    silent();
    done(home, &["daemon", "upgrade", "--wait", "0"]);
    assert_eq!(daemon_status(home)["offline"], true);
    silent();
    assert_eq!(reached(), before);
    assert!(!tunnel.exists());
    drop(up);
}

#[test]
fn doctor_bundle_contains_zero_secrets_or_code() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let out = sei(home, "edit", &["doctor"]);
    assert!(text(&out.stdout).contains("database: none yet"), "{out:?}");
    assert!(!home.join("space/sei.db").exists());
    // A folder that others can look into is refused, and every command says what to do.
    let shared = home.join("space");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
    for args in [&["doctor"][..], &["agents"]] {
        let out = sei(home, "edit", args);
        let said = text(&out.stdout) + &text(&out.stderr);
        assert!(!out.status.success() && said.contains("0700"), "{said}");
    }
    fs::remove_dir_all(&shared).unwrap();

    let repo = home.join("marker-folder");
    git_repo(&repo);
    fs::write(repo.join("marker-file.rs"), "let marker_code = 1;").unwrap();
    let project = add(home, &repo);
    allow(home, &project, &["FAKE_CODEX", "MARKER_VARIABLE"]);
    wait_for("the first daemon to go", || daemon_gone(home));
    let codex = home.join("bin/codex");
    fs::create_dir(home.join("bin")).unwrap();
    fs::write(&codex, "#!/bin/sh\necho codex-cli 0.200.0 in marker-path\n").unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
    let config = "[[credentials]]\nname = \"marker-credential\"\nkind = \"service\"\n\
        url = \"https://marker-host.test\"\nauth = \"env://MARKER_KEY\"\n";
    fs::write(home.join("space/config.toml"), config).unwrap();
    let run = |args: &[&str]| {
        let mut run = command(home, "edit", args);
        run.env("MARKER_KEY", "synth-marker-secret");
        run.env("MARKER_VARIABLE", "marker-value");
        run.env(
            "PATH",
            format!("{}:/usr/bin:/bin", home.join("bin").display()),
        );
        run.current_dir(home).output().unwrap()
    };
    let up = run(&["daemon", "start"]);
    assert!(up.status.success(), "{}", text(&up.stderr));
    let up = Resident(home.to_owned());
    for args in [
        &["exec", "--project", &project, "marker-prompt"][..],
        &["tasks", "create", "--project", &project, "marker-title"],
        &["bot", "create", "marker-bot", "--specialty", "marker-text"],
    ] {
        let out = run(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
    }

    let file = home.join("report.json");
    let share = ["doctor", "--bundle", file.to_str().unwrap()];
    let out = run(&share);
    assert!(
        out.status.success(),
        "{}{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    let told = fs::read_to_string(&file).unwrap();
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let own = home.file_name().unwrap().to_str().unwrap();
    let user = std::env::var("USER").unwrap_or("frank".into());
    for private in ["marker", own, &format!("/{user}"), &project, "http"] {
        assert!(
            !told.to_lowercase().contains(&private.to_lowercase()),
            "{private}: {told}"
        );
    }
    let report: serde_json::Value = serde_json::from_str(&told).unwrap();
    assert_eq!(report["service"]["running"], true);
    assert_eq!(report["settings"]["credentials"], 1);
    assert_eq!(report["database"]["counts"]["work_items.kind=task"], 1);
    assert!(report["database"]["purge_needs_bytes"].as_u64() > Some(128 << 20));
    let codex = json!({ "name": "codex", "version": "0.200.0", "usable": true, "signed_in": true });
    assert_eq!(report["harnesses"], json!([codex]));
    // What is there already stays.
    assert!(!run(&share).status.success());
    assert_eq!(fs::read_to_string(&file).unwrap(), told);
    drop(up);

    // One from a later version is told apart, and nothing is started to find that out.
    let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
    db.pragma_update(None, "user_version", 99).unwrap();
    drop(db);
    let out = run(&["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["database"]["format"], 99);
    assert_eq!(report["database"]["usable"], false);
    assert_eq!(report["service"]["running"], false);
    assert!(daemon_gone(home));
}
