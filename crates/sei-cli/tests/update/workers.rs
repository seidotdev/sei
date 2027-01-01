//! The machines that run Sessions for the Space, and how each one comes to another version.
use super::*;
use std::process::Child;

struct Machine {
    dir: tempfile::TempDir,
    name: String,
    run: Option<Child>,
}

impl Machine {
    fn joined(here: &Here, name: &str) -> Self {
        // Its sockets are in there, and a path to one must be short on macOS.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let made = here.done(&["worker", "invite", "--name", name, "--json"]);
        let made: Value = serde_json::from_str(&made).unwrap();
        let new = Self {
            dir,
            name: name.into(),
            run: None,
        };
        new.done(here, &["worker", "join", made["link"].as_str().unwrap()]);
        new
    }

    #[track_caller]
    fn done(&self, here: &Here, args: &[&str]) {
        let out = here.on(self.dir.path(), OWN, args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
    }

    fn start(&mut self, here: &Here, crash: &str) {
        let log = fs::File::create(self.dir.path().join("run.log")).unwrap();
        let mut run = here.on(self.dir.path(), OWN, &["worker", "run"]);
        run.env("SEI_TEST_RECOVERER", "1").stderr(log);
        run.env("SEI_TEST_CRASH", crash);
        self.run = Some(run.spawn().unwrap());
    }

    fn stop(&mut self) {
        let Some(mut run) = self.run.take() else {
            return;
        };
        let pid = nix::unistd::Pid::from_raw(run.id().try_into().unwrap());
        let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
        let _ = run.wait();
    }

    fn is(&self, here: &Here) -> Value {
        let all = here.done(&["worker", "list", "--json"]);
        let all: Value = serde_json::from_str(&all).unwrap();
        let mut all = all["workers"].as_array().unwrap().iter();
        // Before it connects for the first time there is none.
        all.find(|is| is["name"] == *self.name)
            .cloned()
            .unwrap_or_default()
    }

    #[track_caller]
    fn until(&self, here: &Here, what: &str, is: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let now = self.is(here);
            if is(&now) {
                return now;
            }
            assert!(
                Instant::now() < deadline,
                "{what}: {now:#}\n{:#}\n{}",
                here.status(),
                fs::read_to_string(here.at("space/daemon.log")).unwrap()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Wait until it works for the Space with this build.
    #[track_caller]
    fn has(&self, here: &Here, bytes: &[u8]) {
        let build = sha(bytes);
        self.until(here, "that build to work there", |is| {
            is["online"] == true && is["facts"]["build"] == *build && is["update"].is_null()
        });
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let log = fs::read_to_string(self.dir.path().join("run.log"));
            eprintln!("on {}: {}", self.name, log.unwrap_or_default());
        }
        self.stop();
    }
}

/// A Space with a port of its own, at which its machines find it again after a change.
fn found_again() -> Here {
    let here = Here::new();
    let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let at = port.local_addr().unwrap();
    use std::os::unix::fs::DirBuilderExt;
    let mut private = fs::DirBuilder::new();
    private.mode(0o700).create(here.at("space")).unwrap();
    fs::write(here.at("space/config.toml"), format!("listen = \"{at}\"\n")).unwrap();
    here
}

fn why(is: &Value) -> &str {
    is["update"]["why"].as_str().unwrap_or_default()
}

/// What the makers tried together, of the release that says it.
fn pair(space: &[u8], worker: &[u8], works: bool) -> Value {
    json!({ "works_with": { "format": 1, "pairs": [{ "space": sha(space), "worker": sha(worker),
        "works": works, "does": [], "protocol": [1, 1] }] } })
}

#[test]
fn a_machine_follows_the_space_only_where_somebody_there_agreed() {
    let here = found_again();
    let own = fs::read(OWN).unwrap();
    here.done(&["daemon", "start"]);
    let (mut a, mut b) = (Machine::joined(&here, "a"), Machine::joined(&here, "b"));
    a.done(&here, &["worker", "allow-updates"]);
    a.start(&here, "");
    b.start(&here, "");
    a.has(&here, &own);
    b.has(&here, &own);

    // Nothing says that either works with the new one: by itself the Space does not leave them behind.
    here.maker
        .says(&[release("9.0.0", &here.new, json!({}))], &[]);
    here.done(&["update", "set", "auto"]);
    let is = here.until("it to wait for them", |is| {
        is["waits"]["why"]
            .as_str()
            .is_some_and(|why| why.contains("a, b"))
    });
    assert!(is["ready"].is_object(), "{is:#}");
    here.refused(&["worker", "update", "b"], "nobody at that machine agreed");
    a.has(&here, &own);

    // A person changes it all the same. Then what may follow does.
    let out = here.run(OWN, &["update", "apply"]);
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{said}");
    for name in ["a will do no work", "b will do no work"] {
        assert!(said.contains(name), "{said}");
    }
    a.has(&here, &here.new);
    let is = b.is(&here);
    assert_eq!(
        (&is["online"], &is["update"]),
        (&json!(false), &Value::Null)
    );
    assert_eq!(is["facts"]["build"], *sha(&own), "{is:#}");
    let refused = is["facts"]["refused"].as_str().unwrap();
    assert!(refused.contains("nothing signed says"), "{refused}");

    // It takes none that is older than what somebody there wants, whatever the Space says.
    b.done(&here, &["worker", "allow-updates", "--least", "10.0.0"]);
    b.stop();
    b.start(&here, "");
    let is = b.until(&here, "it to say no", |is| !why(is).is_empty());
    assert!(why(&is).contains("does not take version 9.0.0"), "{is:#}");
    // That was said to this Space, and to no other that the machine works for later.
    let file = b.dir.path().join("space/worker/updates.json");
    let said = fs::read_to_string(&file).unwrap();
    let mut other: Value = serde_json::from_str(&said).unwrap();
    other["pairing"] = json!("another");
    b.stop();
    fs::write(&file, other.to_string()).unwrap();
    b.start(&here, "");
    b.until(&here, "it to follow nobody", |is| {
        is["online"] == false && is["facts"]["updates"]["allowed"] == false
    });
    b.stop();
    fs::write(&file, said).unwrap();
    b.start(&here, "");
    b.until(&here, "it to follow again", |is| {
        is["facts"]["updates"]["allowed"] == true
    });
    // Nor any after that was taken back.
    b.done(&here, &["worker", "allow-updates", "--off"]);
    b.until(&here, "it to be left alone", |is| {
        is["facts"]["updates"]["allowed"] == false
    });
    here.refused(&["worker", "update", "b"], "nobody at that machine agreed");
    assert_eq!(b.is(&here)["facts"]["build"], *sha(&own));
}

#[test]
fn a_machine_goes_first_if_only_that_leaves_it_at_work() {
    let here = found_again();
    let own = fs::read(OWN).unwrap();
    here.done(&["daemon", "start"]);
    let mut a = Machine::joined(&here, "a");
    a.done(&here, &["worker", "allow-updates"]);
    a.start(&here, "");
    a.has(&here, &own);
    let was = here.running();
    let tried = pair(&own, &here.new, true);
    here.maker.says(&[release("9.0.0", &here.new, tried)], &[]);
    here.done(&["update", "set", "auto"]);
    here.until("the new version to serve", |is| {
        is["program"]["path"]
            .as_str()
            .is_some_and(|at| Path::new(at) != was)
    });
    // It had it before, since nothing else could have been taken from here.
    assert_eq!(a.is(&here)["facts"]["build"], *sha(&here.new));
    a.has(&here, &here.new);
}

#[test]
fn what_fails_on_one_machine_goes_back_there_and_comes_to_no_other_by_itself() {
    let here = found_again();
    let own = fs::read(OWN).unwrap();
    here.done(&["daemon", "start"]);
    let (mut a, mut b) = (Machine::joined(&here, "a"), Machine::joined(&here, "b"));
    for one in [&a, &b] {
        one.done(&here, &["worker", "allow-updates"]);
    }
    a.start(&here, &format!("works {}", sha(&here.new)));
    a.has(&here, &own);
    let both = [pair(&own, &here.new, true), pair(&here.new, &own, true)];
    let all = both.map(|pair| pair["works_with"]["pairs"][0].clone());
    let tried = json!({ "works_with": { "format": 1, "pairs": all } });
    here.maker.says(&[release("9.0.0", &here.new, tried)], &[]);
    here.done(&["update", "set", "auto"]);
    // The old one there works with both, so the Space waits for nobody.
    let is = a.until(&here, "it to give up", |is| {
        is["update"]["stage"] == "failed"
    });
    assert!(why(&is).contains("did not work here"), "{is:#}");
    let is = a.until(&here, "it to go on as before", |is| is["online"] == true);
    assert_eq!(is["facts"]["build"], *sha(&own));
    assert_eq!(is["drained_at"], Value::Null, "{is:#}");
    let feed = here.done(&["feed", "list"]);
    assert!(feed.contains("a did not stay with version 9.0.0"), "{feed}");

    b.start(&here, "");
    b.until(&here, "it to connect", |is| is["online"] == true);
    std::thread::sleep(Duration::from_millis(2000));
    b.has(&here, &own);
    // A person may try it there. That it works there says that it was not the version.
    here.done(&["worker", "update", "b"]);
    b.has(&here, &here.new);
    assert_eq!(
        a.is(&here)["facts"]["build"],
        *sha(&own),
        "that one is done with it"
    );
}

#[test]
fn a_machine_that_changed_and_is_not_heard_of_is_not_known_to_have_failed() {
    let here = found_again();
    let own = fs::read(OWN).unwrap();
    here.done(&["daemon", "start"]);
    let mut a = Machine::joined(&here, "a");
    a.done(&here, &["worker", "allow-updates"]);
    a.start(&here, &format!("alone {}", sha(&here.new)));
    a.has(&here, &own);
    let tried = pair(&own, &here.new, true);
    here.maker.says(&[release("9.0.0", &here.new, tried)], &[]);
    here.done(&["update", "set", "auto"]);
    let is = a.until(&here, "it to be missed", |is| is["update"]["late"] == true);
    assert_eq!(is["update"]["stage"], "changing", "{is:#}");
    let feed = here.done(&["feed", "list"]);
    assert!(feed.contains("has not connected since"), "{feed}");
    // It goes on with the new one, and nobody chose the one before again.
    let program = fs::read_to_string(a.dir.path().join("space/worker/program.json")).unwrap();
    assert!(program.contains(&sha(&here.new)), "{program}");
    // However often it is started without the Space.
    for _ in 0..4 {
        a.stop();
        a.start(&here, &format!("alone {}", sha(&here.new)));
        std::thread::sleep(Duration::from_millis(1000));
    }
    a.stop();
    a.start(&here, "");
    a.has(&here, &here.new);

    // That one is broken, and what starts it is older than what is safe: then nothing goes on.
    a.stop();
    a.done(&here, &["worker", "allow-updates", "--least", "10.0.0"]);
    let all = a.dir.path().join(".local/share/sei/programs");
    fs::remove_file(all.join(sha(&here.new)).join("sei")).unwrap();
    a.start(&here, "");
    let run = a.run.as_mut().unwrap();
    let start = Instant::now();
    while run.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < Duration::from_secs(30), "it goes on");
        std::thread::sleep(Duration::from_millis(50));
    }
    a.run = None;
    let said = fs::read_to_string(a.dir.path().join("run.log")).unwrap();
    assert!(said.contains("does not go on instead"), "{said}");
}
