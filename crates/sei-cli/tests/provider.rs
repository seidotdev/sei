//! Finding, installing and checking vendor CLIs, with a stand-in for `curl` and a private home:
//! nothing here reaches the network or the CLIs installed on this machine.
#![cfg(unix)]
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Machine {
    dir: tempfile::TempDir,
}

fn script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

impl Machine {
    fn new() -> Self {
        let machine = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        // Answers the registry, or prints an installer that puts a CLI in the vendor's usual place.
        script(
            &machine.at("bin/curl"),
            r##"for url; do :; done
echo "$url" >> "$HOME/curl.log"
case "$url" in
*/latest) echo '{"version":"9.9.9"}' ;;
*/registry.json) echo '{"agents":[{"id":"opencode","name":"OpenCode","version":"1.4.0"},{"id":"goose","name":"Goose","version":"1.0.0"}]}' ;;
*claude*) echo 'not found'; exit 0 ;;
*) cat <<'EOF'
#!/bin/sh
env > "$HOME/installer.env"
mkdir -p "$HOME/.local/bin"
printf '#!/bin/sh\necho codex-cli 0.200.0\n' > "$HOME/.local/bin/codex"
chmod +x "$HOME/.local/bin/codex"
EOF
esac"##,
        );
        machine
    }

    fn at(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    fn sei(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_sei"))
            .arg("--home")
            .arg(self.at("space"))
            .args(args)
            .env_clear()
            .env("HOME", self.dir.path())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.at("bin").display()),
            )
            .env("SYNTH_TOKEN", "synthetic")
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        let out = self.sei(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn fetched(&self) -> String {
        fs::read_to_string(self.at("curl.log")).unwrap_or_default()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        self.sei(&["daemon", "stop"]);
    }
}

#[test]
fn harness_installer_verifies_existing_path_and_skips_overwrite_without_deleting_user_bins() {
    let m = Machine::new();
    // The user's own CLI, and one that no longer runs: both stay byte for byte.
    script(&m.at("bin/codex"), "echo codex-cli 0.180.0");
    fs::create_dir_all(m.at(".local/bin")).unwrap();
    std::os::unix::fs::symlink(m.at("gone"), m.at(".local/bin/pi")).unwrap();
    let before = fs::read(m.at("bin/codex")).unwrap();
    let kept = m.json(&["provider", "install", "codex"]);
    assert_eq!(kept["changed"], false);
    assert_eq!(kept["installed_by"], "user");
    assert_eq!(kept["installed_version"], "0.180.0");
    let broken = m.json(&["provider", "install", "pi"]);
    assert_eq!(broken["changed"], false);
    assert!(broken["unusable"].as_str().is_some());
    assert_eq!(fs::read(m.at("bin/codex")).unwrap(), before);
    assert!(fs::symlink_metadata(m.at(".local/bin/pi")).is_ok());
    assert_eq!(m.fetched(), "", "nothing is downloaded for what is here");

    // With none here, the vendor's installer runs once, without this terminal's credentials.
    fs::remove_file(m.at("bin/codex")).unwrap();
    let made = m.json(&["provider", "install", "codex"]);
    assert_eq!(made["changed"], true);
    assert_eq!(made["installed_by"], "sei");
    assert_eq!(made["installed_version"], "0.200.0");
    assert!(made["unusable"].is_null());
    assert_eq!(m.fetched(), "https://chatgpt.com/codex/install.sh\n");
    assert!(
        !fs::read_to_string(m.at("installer.env"))
            .unwrap()
            .contains("SYNTH_TOKEN")
    );
    assert_eq!(m.json(&["provider", "install", "codex"])["changed"], false);

    // A download that is not an installer is never run, and says so by itself.
    let failed = m.sei(&["provider", "install", "claude"]);
    assert_eq!(failed.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&failed.stderr).contains("did not return an installer"));

    // Another CLI the user put first is theirs again, though Sei once installed one.
    script(&m.at("bin/codex"), "echo codex-cli 0.181.0");
    let listed = m.json(&["provider", "list", "--check-updates"]);
    let codex = &listed["providers"][1];
    assert_eq!(codex["installed_by"], "user");
    assert_eq!(codex["installed_version"], "0.181.0");
    assert_eq!(codex["latest_version"], "9.9.9");
}

#[test]
fn harness_installer_and_version_check_fail_closed_in_offline_mode() {
    let m = Machine::new();
    script(&m.at("bin/codex"), "echo codex-cli 0.180.0");
    let blocked = |args: &[&str]| {
        let out = m.sei(args);
        assert!(!out.status.success(), "{args:?}");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(said.contains("offline"), "{args:?}: {said}");
    };
    let all = || {
        blocked(&["provider", "install", "pi"]);
        blocked(&["provider", "update", "codex"]);
        blocked(&["provider", "list", "--check-updates"]);
        // What is here can still be seen.
        let listed = m.json(&["provider", "list"]);
        assert_eq!(listed["offline"], true);
        assert_eq!(listed["providers"][1]["installed_version"], "0.180.0");
        assert_eq!(m.fetched(), "");
    };
    assert!(m.sei(&["daemon", "start", "--offline"]).status.success());
    all();
    assert!(m.sei(&["daemon", "stop"]).status.success());
    // The configured restriction also holds for a daemon a command starts by itself.
    let config = m.at("space/config.toml");
    fs::write(&config, "offline = true\n").unwrap();
    all();
    assert_eq!(fs::read_to_string(&config).unwrap(), "offline = true\n");
    // A misspelled restriction is not quietly dropped, and no sandbox is shown a login.
    fs::create_dir(m.at(".ssh")).unwrap();
    for (wrong, why) in [
        ("ofline = true\n", "ofline"),
        ("[sandbox]\nread = [\"~/.ssh\"]\n", "can hold a login"),
    ] {
        fs::write(&config, wrong).unwrap();
        let out = m.sei(&["provider", "list"]);
        assert!(!out.status.success());
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(said.contains(why), "{said}");
    }
}

#[test]
fn a_missing_or_unsuitable_cli_is_refused_before_a_session_changes() {
    let m = Machine::new();
    let repo = m.at("repo");
    fs::create_dir(&repo).unwrap();
    let project = m.json(&["project", "add", repo.to_str().unwrap()]);
    let project = project["project_id"].as_str().unwrap();
    let refused = |why: &str| {
        let out = m.sei(&["exec", "--project", project, "go"]);
        assert_eq!(out.status.code(), Some(1));
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(said.contains(why), "{said}");
    };
    refused("sei provider install codex");
    script(&m.at("bin/codex"), "echo codex-cli 0.100.0");
    refused("0.100.0 is older than");
    // Neither a workspace nor a Session was made for a request that could not run.
    let db = rusqlite::Connection::open(m.at("space/sei.db")).unwrap();
    let rows: i64 = db
        .query_row(
            "SELECT (SELECT count(*) FROM workspaces)+(SELECT count(*) FROM agents WHERE kind='session')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
}

#[test]
fn an_acp_engine_is_listed_from_the_kept_registry_but_never_started() {
    let m = Machine::new();
    script(&m.at("bin/opencode"), "touch \"$HOME/ran\"");
    let listed = m.json(&["provider", "list"]);
    assert!(listed["acp_engines"].is_null());
    let engine = &listed["providers"][3];
    assert_eq!(engine["name"], "opencode");
    assert_eq!(engine["runs_only_in"], "sandbox");
    assert_eq!(m.fetched(), "", "nothing is looked up unasked");
    m.json(&["provider", "list", "--check-updates"]);
    assert!(m.sei(&["daemon", "stop"]).status.success());
    assert!(m.sei(&["daemon", "start", "--offline"]).status.success());
    let looked_up = m.fetched();
    let known = &m.json(&["provider", "list"])["acp_engines"];
    assert_eq!(known["engines"].as_array().unwrap().len(), 1);
    assert_eq!(known["engines"][0]["name"], "goose");
    assert!(known["unusable"].as_str().unwrap().contains("sandbox"));
    assert_eq!(m.fetched(), looked_up);

    let repo = m.at("repo");
    fs::create_dir(&repo).unwrap();
    let project = m.json(&["project", "add", repo.to_str().unwrap()]);
    let project = project["project_id"].as_str().unwrap();
    let exec = |harness| {
        let args = ["exec", "--project", project, "--harness", harness, "go"];
        let out = m.sei(&args);
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.code(), said)
    };
    let (code, said) = exec("opencode");
    assert_eq!(code, Some(3), "{said}");
    assert!(
        said.contains("OpenCode") && said.contains("sandbox"),
        "{said}"
    );
    let (code, said) = exec("goose");
    assert_eq!(code, Some(3), "{said}");
    assert!(said.contains("Goose"), "{said}");
    assert_eq!(exec("acp").0, Some(2));
    assert!(!m.sei(&["provider", "install", "opencode"]).status.success());
    assert!(!m.at("ran").exists());
}
