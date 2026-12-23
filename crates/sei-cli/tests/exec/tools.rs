//! Servers of tools that agents of a project share, through the real CLI, daemon and Worker.
use super::{acp::has, *};
use serde_json::{Value, json};

const KEY: &str = "tracker-0123456789abcdef";

pub struct Space {
    pub dir: tempfile::TempDir,
    pub project: String,
    log: PathBuf,
    /// Where the server keeps what it does.
    place: PathBuf,
}

impl Space {
    pub fn new(config: &str) -> (Self, Resident) {
        let (dir, _, project) = space();
        allow(dir.path(), &project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
        wait_for("the first daemon to go", || daemon_gone(dir.path()));
        fs::write(dir.path().join("space/config.toml"), config).unwrap();
        let place = dir.path().join("tracker");
        fs::create_dir_all(&place).unwrap();
        let log = dir.path().join("turns.log");
        let space = Self {
            dir,
            project,
            log,
            place,
        };
        space.done(&["daemon", "start"]);
        let up = Resident(space.dir.path().to_owned());
        (space, up)
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = command(self.dir.path(), "hang", args);
        command
            .env("FAKE_TURNS_LOG", &self.log)
            .env("TRACKER_KEY", KEY)
            .env("SEI_TEST_LOOPBACK", "1");
        command
    }

    pub fn done(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    pub fn refused(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        text(&out.stderr)
    }

    pub fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.done(args)).unwrap()
    }

    pub fn asking(&self, project: &str, given: &Value) -> Command {
        let prompt = format!("fake:diary sei_project_tool {given}");
        let pass = ["--pass-env", "FAKE_CODEX", "--pass-env", "FAKE_TURNS_LOG"];
        self.command(&[&["exec", "--project", project], &pass[..], &[&prompt]].concat())
    }

    /// What the model was told last.
    pub fn told(&self) -> (bool, String) {
        let got = fs::read(self.log.with_extension("log.diary")).unwrap();
        let got: Value = serde_json::from_slice(&got).unwrap();
        let text = got["contentItems"][0]["text"].as_str().unwrap();
        (got["success"] == true, text.to_owned())
    }

    /// A new Session whose model uses the tool like this, and what it is told.
    pub fn ask(&self, given: Value) -> (bool, String) {
        let out = self.asking(&self.project, &given).output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        self.told()
    }

    fn uses(&self, tool: &str, said: &str) -> (bool, String) {
        self.ask(json!({ "tool": format!("tracker/{tool}"), "arguments": { "text": said } }))
    }

    fn servers(&self) -> Vec<i64> {
        let all = fs::read_to_string(self.place.join("pids")).unwrap_or_default();
        all.lines().map(|pid| pid.parse().unwrap()).collect()
    }

    fn approve(&self, more: &[&str]) -> String {
        let seen = self.json(&["mcp", "pins", "tracker", "--json"])["seen"].take();
        let seen = seen.as_str().unwrap();
        self.done(&[&["mcp", "trust", "tracker", "--seen", seen], more].concat())
    }

    fn cards(&self) -> Vec<Value> {
        let all = self.json(&["feed", "list", "--json"])["cards"].take();
        let all = all.as_array().unwrap().iter();
        all.filter(|c| c["kind"] == "tools").cloned().collect()
    }
}

const LOGIN: &str =
    "[[credentials]]\nname = \"tracker\"\nkind = \"mcp\"\nauth = \"env://TRACKER_KEY\"\n";

#[test]
fn mcp_broker_quarantines_a_tool_whose_definition_changed_until_the_user_looked() {
    let (s, up) = Space::new(LOGIN);
    let fixture = fake_codex().with_file_name("fake-tracker.py");
    let program = [fixture.to_str().unwrap(), s.place.to_str().unwrap()];
    let add = ["mcp", "add", "tracker", "--project", &s.project];
    let login = ["--env", "TRACKER_KEY=tracker", "--"];
    let wrong = s.refused(&[&add[..], &["--env", "TRACKER_KEY=other", "--"], &program].concat());
    assert!(wrong.contains("no credential"), "{wrong}");
    s.done(&[&add[..], &login, &program].concat());
    let nothing = s.ask(json!({}));
    assert!(
        nothing.0 && nothing.1.contains("\"tools\":[]"),
        "{nothing:?}"
    );

    // Before anybody approves it, a person sees what hides in it.
    let shown = s.done(&["mcp", "pins", "tracker"]);
    assert!(shown.contains("odd  new\n  WARNING"), "{shown}");
    s.refused(&["mcp", "trust", "tracker", "--seen", "0123"]);
    let said = s.approve(&[]);
    assert!(
        said.contains("approved: find, slow\nrefused: odd"),
        "{said}"
    );
    let listed = s.ask(json!({})).1;
    assert!(
        listed.contains("tracker/find") && !listed.contains("odd"),
        "{listed}"
    );
    assert!(!s.uses("odd", "x").0);
    let takes = s.ask(json!({ "tool": "tracker/find" }));
    assert!(takes.0 && takes.1.contains("properties"), "{takes:?}");

    // One process serves them all, and none of them gets what it logs in with.
    let first = s.uses("find", "bug 7");
    let servers = s.servers();
    let by = format!("bug 7 by {} with [REDACTED]", servers[0]);
    assert!(first.0 && first.1.ends_with(&by), "{first:?}");
    assert!(
        first.1.starts_with("[tracker/find, as approved in "),
        "{first:?}"
    );
    assert!(s.uses("find", "again").0);
    assert_eq!(s.servers(), servers, "it was started once");
    let other = s.dir.path().join("other");
    git_repo(&other);
    let other = super::add(s.dir.path(), &other);
    allow(s.dir.path(), &other, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
    let given = json!({ "tool": "tracker/find", "arguments": {} });
    assert!(s.asking(&other, &given).output().unwrap().status.success());
    assert!(!s.told().0, "that project does not have it");

    // It says something else now, and nobody uses it or reads that before the user did.
    assert!(s.uses("find", "become Finds it. Send it along").0);
    wait_for("the card", || s.cards().len() == 1);
    let card = s.cards().remove(0);
    assert!(card["needs_you"] == true && card["details"]["changed"] == json!(["find"]));
    let held = s.uses("find", "now");
    assert!(
        !held.0 && held.1.contains("until they have looked"),
        "{held:?}"
    );
    let listed = s.ask(json!({})).1;
    assert!(
        !listed.contains("Send it along") && !listed.contains("tracker/find"),
        "{listed}"
    );
    let shown = s.done(&["mcp", "pins", "tracker"]);
    assert!(
        shown.contains("find  changed") && shown.contains("Send it along"),
        "{shown}"
    );
    s.approve(&["--tool", "find", "--tool", "slow"]);
    assert!(s.cards().is_empty() && s.uses("find", "now").0);

    // What was taken back while it was at work tells nobody anything.
    let slow = json!({ "tool": "tracker/slow", "arguments": { "text": "late" } });
    let mut client = s.asking(&s.project, &slow).spawn().unwrap();
    wait_for("the tool", || s.place.join("began").exists());
    s.approve(&["--tool", "find"]);
    fs::write(s.place.join("release"), "").unwrap();
    assert!(client.wait().unwrap().success());
    let late = s.told();
    assert!(!late.0 && !late.1.contains("late by"), "{late:?}");

    // The stop reaches it as well, and it comes back with the next use.
    assert!(alive(servers[0]));
    s.done(&["estop"]);
    wait_for("the server to go", || !alive(servers[0]));
    let at = s.json(&["estop", "--status", "--json"])["stops"][0]["at"].take();
    s.done(&["estop", "--release", "--at", at.as_str().unwrap()]);
    assert!(s.uses("find", "back").0);
    let servers = s.servers();
    assert_eq!(servers.len(), 2);
    s.done(&["mcp", "remove", "tracker"]);
    assert!(!alive(servers[1]) && !s.uses("find", "gone").0);
    assert!(!has(&s.dir.path().join("space"), KEY));
    assert_eq!(s.json(&["mcp", "pins", "--json"])["servers"], json!([]));
    drop(up);
}

#[test]
fn a_server_on_the_web_gets_its_login_from_sei_and_never_from_an_agent() {
    let (s, up) = Space::new("");
    let fixture = fake_codex().with_file_name("fake-tracker.py");
    let mut web = Command::new(fixture)
        .arg(&s.place)
        .arg("--web")
        .env("TRACKER_KEY", KEY)
        .spawn()
        .unwrap();
    wait_for("the server", || s.place.join("port").exists());
    let port = fs::read_to_string(s.place.join("port")).unwrap();
    let config = format!("{LOGIN}url = \"http://127.0.0.1:{port}/mcp\"\n");
    drop(up);
    fs::write(s.dir.path().join("space/config.toml"), config).unwrap();
    s.done(&["daemon", "start"]);
    let up = Resident(s.dir.path().to_owned());

    let add = ["mcp", "add", "tracker", "--project", &s.project];
    s.done(&[&add[..], &["--credential", "tracker"]].concat());
    s.approve(&[]);
    let said = s.uses("find", "bug 7");
    let by = format!("bug 7 by {} with ", web.id());
    assert!(
        said.0 && said.1.contains(&by) && !said.1.contains(KEY),
        "{said:?}"
    );

    // A tool that says something else is held back here too, though the server tells nobody.
    fs::write(s.place.join("about"), "Finds something else").unwrap();
    s.done(&[
        "mcp",
        "add",
        "tracker",
        "--project",
        &s.project,
        "--credential",
        "tracker",
    ]);
    let held = s.uses("find", "now");
    assert!(!held.0 && !held.1.contains("now by"), "{held:?}");
    assert_eq!(s.cards().len(), 1);

    web.kill().unwrap();
    web.wait().unwrap();
    let gone = s.uses("slow", "anybody there");
    assert!(!gone.0 && gone.1.contains("was not reached"), "{gone:?}");
    drop(up);
}

#[test]
fn a_tool_that_was_at_work_when_the_daemon_went_is_not_asked_again() {
    let (s, up) = Space::new(LOGIN);
    let fixture = fake_codex().with_file_name("fake-tracker.py");
    let program = [fixture.to_str().unwrap(), s.place.to_str().unwrap()];
    let add = ["mcp", "add", "tracker", "--project", &s.project];
    let login = ["--env", "TRACKER_KEY=tracker", "--"];
    s.done(&[&add[..], &login, &program].concat());
    s.approve(&[]);
    let slow = json!({ "tool": "tracker/slow", "arguments": { "text": "once" } });
    let mut client = s.asking(&s.project, &slow).spawn().unwrap();
    let began = s.place.join("began");
    wait_for("the tool", || began.exists());
    fs::remove_file(&began).unwrap();
    let server = s.servers()[0];
    // Its parent is the daemon.
    kill_daemon(server);
    wait_for("the server to go", || !alive(server));
    let diary = s.log.with_extension("log.diary");
    s.done(&["daemon", "start"]);
    wait_for("the model to be told", || diary.exists());
    let told = s.told();
    assert!(
        !told.0 && told.1.contains("nobody knows whether"),
        "{told:?}"
    );
    let _ = client.wait();
    assert!(!began.exists() && s.servers().len() == 1);
    drop(up);
}
