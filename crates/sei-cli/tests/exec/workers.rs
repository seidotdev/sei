//! Other machines that run Sessions for a Space. Each is a process with a home of its own here.
use super::super::proxy::{MODEL_KEY, start_with};
use super::super::purging::{end, permit};
use super::managed::{looks_at, maker::*};
use super::*;
use std::process::Child;
use std::sync::{Arc, Mutex, atomic::Ordering};

struct Machine {
    dir: tempfile::TempDir,
    run: Option<Child>,
    space: PathBuf,
}

impl Machine {
    /// One that joined as `name` and runs.
    fn new(space: &Path, name: &str) -> Self {
        let mut machine = Self::joined(space, name);
        machine.start();
        wait_for("it to connect", || worker(space, name)["online"] == true);
        machine
    }

    fn joined(space: &Path, name: &str) -> Self {
        // Its sockets are in there, and a path to one must be short on macOS.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        // The same programs as on the Space's machine, in another place.
        let bin = dir.path().join("vendor/bin");
        fs::create_dir_all(&bin).unwrap();
        for file in fs::read_dir(space.join("vendor/bin")).unwrap().flatten() {
            fs::copy(file.path(), bin.join(file.file_name())).unwrap();
        }
        let made = done(space, &["worker", "invite", "--name", name, "--json"]);
        let link = made["link"].as_str().unwrap();
        done(dir.path(), &["worker", "join", link]);
        let space = space.to_owned();
        Self {
            dir,
            run: None,
            space,
        }
    }

    fn start(&mut self) {
        self.start_with(&[]);
    }

    fn start_with(&mut self, more: &[&str]) {
        let log = fs::File::create(self.dir.path().join("run.log")).unwrap();
        let args = ["worker", "run", "--turns", "2"];
        let run = command(self.dir.path(), "hang", &[&args[..], more].concat())
            .env("SEI_DISK_FLOOR_FILE", self.dir.path().join("floor"))
            .stderr(log)
            .spawn();
        self.run = Some(run.unwrap());
    }

    /// As when the machine drops off the network: nothing says goodbye. What it runs goes on.
    fn lose(&mut self) {
        let mut run = self.run.take().unwrap();
        run.kill().unwrap();
        run.wait().unwrap();
    }

    fn state(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("space/worker")
    }

    /// Where its copy is of the checkout that the Space has at `root`.
    fn copy(&self, space: &Path, root: &Path) -> PathBuf {
        let all = space.canonicalize().unwrap().join("space/sandboxes");
        let rel = root.strip_prefix(all).unwrap();
        self.state().join("sandboxes").join(rel)
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let log = fs::read_to_string(self.dir.path().join("run.log"));
            eprintln!("on the machine: {}", log.unwrap_or_default());
            let list = sei(&self.space, "hang", &["worker", "list"]);
            let log = fs::read_to_string(self.space.join("space/daemon.log"));
            eprintln!(
                "the Space: {}{}",
                text(&list.stdout),
                log.unwrap_or_default()
            );
        }
        if let Some(mut run) = self.run.take() {
            signal(run.id(), nix::sys::signal::Signal::SIGTERM);
            let _ = run.wait();
        }
    }
}

fn worker(space: &Path, name: &str) -> Value {
    let all = done(space, &["worker", "list", "--json"]);
    let mut all = all["workers"].as_array().unwrap().iter();
    all.find(|worker| worker["name"] == name)
        .unwrap_or(&Value::Null)
        .clone()
}

/// A sandbox workspace whose Sessions run on the machine `name`.
fn on(space: &Path, project: &str, name: &str) -> (String, PathBuf) {
    let new = ["workspace", "new", project, "--checkout", "sandbox"];
    let made = done(space, &[&new[..], &["--worker", name]].concat());
    let one = |name: &str| made["workspace"][name].as_str().unwrap().to_owned();
    (one("workspace_id"), one("root_path").into())
}

#[test]
fn a_machine_runs_sessions_with_no_key_no_history_and_no_say_in_the_space() {
    let (dir, project, _log, service, _up) = ready();
    let home = dir.path();
    let build = Machine::new(home, "build");
    let told = worker(home, "build");
    for (name, value) in [("user.name", "t"), ("user.email", "t@t")] {
        let mut git = Command::new("git");
        git.arg("-C")
            .arg(home.join("demo"))
            .args(["config", name, value]);
        assert!(git.status().unwrap().success());
    }
    assert_eq!(told["facts"]["turns"], 2, "{told}");
    assert_eq!(told["here"], false);

    let at = on(home, &project, "build");
    let there_at = (at.0.clone(), build.copy(home, &at.1));
    let space = home.canonicalize().unwrap().join("space");
    let wanted = json!([
        { "at": "llm", "path": "/responses", "model": "m1" },
        sh("pwd; git log --format=%s | grep -x init"),
        sh("echo one >made.txt && git add made.txt && git commit -qm made && echo two >loose.txt"),
        sh(format!("cat {}", space.join("config.toml").display())),
        sh(format!("cat {}", build.state().join("spaces.json").display())),
        sh(format!("ls {} | grep sock", build.state().join("run").display())),
    ]);
    let (session, said) = inside(home, &there_at, "codex", &wanted);
    let status = |n: usize| said["answers"][n]["status"].clone();
    assert_eq!(status(0), 200, "{said}");
    assert!(
        said["answers"][1]["body"]
            .as_str()
            .unwrap()
            .contains(there_at.1.to_str().unwrap()),
        "it ran there: {said}"
    );
    assert_eq!(status(2), 0, "{said}");
    for n in 3..6 {
        assert_ne!(status(n), 0, "{said}");
    }
    assert_eq!(service.requests().len(), 1);

    // What it did is here as well, committed or not.
    let git = |args: &[&str]| {
        let out = Command::new("git").arg("-C").arg(&at.1).args(args).output();
        text(&out.unwrap().stdout).trim().to_owned()
    };
    assert_eq!(git(&["log", "-1", "--format=%s"]), "made");
    assert_eq!(git(&["status", "--short"]), "?? loose.txt");
    // The next turn finds it there, and what changed here in between.
    fs::write(at.1.join("mine.txt"), "from here\n").unwrap();
    let wanted = json!([sh("cat loose.txt mine.txt; rm loose.txt")]);
    let (_, said) = inside(home, &there_at, &session, &wanted);
    assert_eq!(said["answers"][0]["body"], "two\nfrom here\n", "{said}");
    assert!(!at.1.join("loose.txt").exists() && at.1.join("mine.txt").exists());

    // Nothing on the machine is a key of the Space, or its database.
    let model = MODEL_KEY.as_bytes();
    for file in walk(build.dir.path()) {
        assert_ne!(file.extension().and_then(|e| e.to_str()), Some("db"));
        if file.is_file() {
            let bytes = fs::read(&file).unwrap_or_default();
            let found = bytes.windows(model.len()).any(|part| part == model);
            assert!(!found, "{}", file.display());
        }
    }
    // With what it is let in by, it can do nothing but work.
    for args in [
        &["agents"][..],
        &["logs", &session],
        &["device", "list"],
        &["session", "send", &session, "more"],
        &["estop"],
    ] {
        let out = Command::new(SEI)
            .args(["--home", build.state().to_str().unwrap(), "--host", "work"])
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}: {}", text(&out.stdout));
        assert!(!text(&out.stdout).contains(&session), "{args:?}");
    }

    // Removed, it is not let in again, and says so. The Space still listens for another device.
    let _laptop = paired(home, "laptop", &[]);
    done(home, &["worker", "remove", "build"]);
    assert_eq!(worker(home, "build"), Value::Null);
    let mut build = build;
    let mut run = build.run.take().unwrap();
    wait_for("it to give up", || run.try_wait().unwrap().is_some());
    assert!(!run.wait().unwrap().success());
    assert!(
        !there_at.1.exists(),
        "what is here already is not kept there"
    );
    let (_, said) = inside(home, &at, &session, &json!([sh("cat made.txt")]));
    assert_eq!(said["answers"][0]["body"], "one\n", "it goes on here");
}

/// The Space goes on with these times: a machine may be away for five times as many seconds.
fn quick(home: &Path, up: Resident, more: &[&str], orphan: u32) -> Resident {
    drop(up);
    start_with(home, &home.join("turns.log"), more, orphan)
}

/// A Task that is run in `workspace` in the background, and the run once there is one.
fn task(home: &Path, project: &str, at: &str, objective: &str, more: &[&str]) -> (Child, String) {
    let new = [
        "tasks",
        "create",
        "--project",
        project,
        "--objective",
        objective,
    ];
    let made = sei(home, "hang", &[&new[..], more, &["Work"]].concat());
    assert!(made.status.success(), "{}", text(&made.stderr));
    let made: Value = serde_json::from_slice(&made.stdout).unwrap();
    let task = made["work_item_id"].as_str().unwrap().to_owned();
    let run = command(home, "hang", &["tasks", "run", &task, "--workspace", at])
        .stdout(std::process::Stdio::piped())
        .spawn();
    (run.unwrap(), task)
}

fn runs(home: &Path, task: &str) -> Vec<Value> {
    let list = done(home, &["run", "list", "--task", task, "--json"]);
    let list = list.as_array().unwrap().iter();
    list.map(|run| done(home, &["run", "show", run["run_id"].as_str().unwrap()]))
        .collect()
}

/// Wait there until `go` is in the checkout, and then do this.
fn waits(more: &str) -> Value {
    let wait = "touch began; until [ -e go ]; do sleep 0.05; done; rm go began";
    json!([sh(format!("{wait}; {more}"))])
}

#[test]
fn a_drained_machine_ends_its_turn_and_the_same_run_goes_on_on_another_one() {
    let (dir, project, _log, _service, up) = ready();
    let home = dir.path();
    let _up = quick(home, up, &[], 60);
    let one = Machine::new(home, "one");
    let at = on(home, &project, "one");
    let two = Machine::new(home, "two");
    let (first, second) = (one.copy(home, &at.1), two.copy(home, &at.1));
    let objective = format!("fake:web {}", waits("echo 1 >answer.txt"));
    let more = [
        "--verify",
        "test $(cat answer.txt) = 2",
        "--repair-attempts",
        "1",
    ];
    let (run, task) = task(home, &project, &at.0, &objective, &more);
    wait_for("it to begin", || first.join("began").exists());
    assert_eq!(worker(home, "one")["running"], 1);

    done(home, &["worker", "drain", "one"]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        first.join("began").exists(),
        "what runs there is left alone"
    );
    fs::write(first.join("go"), "").unwrap();
    // Its check fails, and the repair is given to the other machine, with what there is so far.
    let out = run.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    for copy in [&at.1, &second] {
        let answer = fs::read_to_string(copy.join("answer.txt")).unwrap();
        assert_eq!(answer.trim(), "2");
    }

    let runs = runs(home, &task);
    assert_eq!(runs.len(), 1, "{runs:?}");
    let attempts = runs[0]["attempts"].as_array().unwrap();
    let of = |n: usize, name: &str| attempts[n][name].clone();
    assert_eq!(attempts.len(), 2, "{attempts:?}");
    assert_eq!(
        (of(0, "worker"), of(1, "worker")),
        (json!("one"), json!("two"))
    );
    assert_eq!(of(1, "reason"), "worker_replaced", "{attempts:?}");
    assert_eq!(of(0, "session_id"), of(1, "session_id"));
    // Nobody there needs the first copy any more.
    wait_for("it to be removed", || !first.exists());
}

#[test]
fn a_machine_changes_its_version_once_its_turn_ended_and_gets_work_again() {
    let (dir, project, _log, _service, up) = ready();
    let home = dir.path();
    drop(up);
    let maker = Maker::new();
    // The Space is found again there after it changed as well.
    let port = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let config = home.join("space/config.toml");
    let was = fs::read_to_string(&config).unwrap();
    let rest = was.lines().filter(|line| !line.starts_with("listen"));
    let listen = format!("listen = \"{}\"", port.local_addr().unwrap());
    let all: Vec<_> = [listen.as_str()].into_iter().chain(rest).collect();
    fs::write(&config, all.join("\n")).unwrap();
    drop(port);
    let started = command(home, "hang", &["daemon", "start"])
        .env("SEI_TEST_LOOPBACK", "1")
        .env("MODEL_KEY", MODEL_KEY)
        .envs(looks_at(&maker))
        .output();
    let started = started.unwrap();
    assert!(started.status.success(), "{}", text(&started.stderr));
    let _up = Resident(home.to_owned());

    let mut one = Machine::joined(home, "one");
    done(one.dir.path(), &["worker", "allow-updates"]);
    let log = fs::File::create(one.dir.path().join("run.log")).unwrap();
    let run = command(one.dir.path(), "hang", &["worker", "run", "--turns", "2"])
        .env("SEI_TEST_RECOVERER", "1")
        .env("SEI_TEST_LOOPBACK", "1")
        .envs(looks_at(&maker))
        .stderr(log)
        .spawn();
    one.run = Some(run.unwrap());
    wait_for("it to connect", || worker(home, "one")["online"] == true);
    let at = on(home, &project, "one");
    let there = one.copy(home, &at.1);
    let objective = format!("fake:web {}", waits("echo 1 >answer.txt"));
    let (run, _) = task(home, &project, &at.0, &objective, &[]);
    wait_for("it to begin", || there.join("began").exists());

    let own = fs::read(SEI).unwrap();
    let new = [&own[..], b"another build"].concat();
    let pairs = json!({ "works_with": { "format": 1, "pairs": [{ "space": sha(&own),
        "worker": sha(&new), "works": true, "does": [], "protocol": [1, 1] }] } });
    maker.says(&[release("9.0.0", &new, pairs)], &[]);
    done(home, &["update", "set", "auto"]);
    // It gets no more, and ends what it has.
    wait_for("it to get no more", || {
        !worker(home, "one")["drained_at"].is_null()
    });
    std::thread::sleep(Duration::from_millis(1000));
    let is = worker(home, "one");
    assert_eq!(is["facts"]["build"], *sha(&own), "{is:#}");
    assert!(there.join("began").exists(), "what runs there goes on");
    fs::write(there.join("go"), "").unwrap();
    let out = run.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let start = Instant::now();
    loop {
        let is = worker(home, "one");
        if is["facts"]["build"] == *sha(&new) && is["online"] == true && is["update"].is_null() {
            assert_eq!(is["drained_at"], Value::Null, "{is:#}");
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(90), "{is:#}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_lost_connection_is_waited_for_and_a_lost_machine_is_replaced() {
    let (dir, project, _log, _service, up) = ready();
    let home = dir.path();
    // Away for ten seconds at most.
    let _up = quick(home, up, &[], 2);
    let mut one = Machine::new(home, "one");
    let at = on(home, &project, "one");
    let first = one.copy(home, &at.1);
    let objective = format!("fake:web {}", waits("echo x >>count"));
    let started = |copy: &Path| {
        let log = copy.ancestors().nth(2).unwrap().join("home/turns.log");
        let prompt = |line: &&String| line.starts_with("prompt:");
        sent(&log).iter().filter(prompt).count()
    };

    // The connection breaks and comes back, before the Space can know that it broke: the same turn
    // goes on, and nothing is sent again.
    let (run, _) = task(home, &project, &at.0, &objective, &[]);
    wait_for("it to begin", || first.join("began").exists());
    one.lose();
    fs::write(first.join("go"), "").unwrap();
    wait_for("it to go on alone", || first.join("count").exists());
    assert!(!at.1.join("count").exists());
    one.start();
    let out = run.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(at.1.join("count")).unwrap(), "x\n");
    assert_eq!(started(&first), 1);

    // It does not come back in time: the run goes on elsewhere from what is known here.
    let two = Machine::new(home, "two");
    let second = two.copy(home, &at.1);
    let (run, task) = task(home, &project, &at.0, &objective, &[]);
    wait_for("it to begin", || first.join("began").exists());
    one.lose();
    fs::write(first.join("go"), "").unwrap();
    let out = run.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(second.join("hello.txt").exists() && at.1.join("hello.txt").exists());
    // What the first one did after all is kept, and changes nothing.
    one.start();
    wait_for("that copy to be removed", || !first.exists());
    assert_eq!(fs::read_to_string(at.1.join("count")).unwrap(), "x\n");
    let runs = runs(home, &task);
    let attempts = runs[0]["attempts"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        attempts.last().unwrap()["reason"],
        "worker_replaced",
        "{attempts:?}"
    );
    let git = |args: &[&str]| {
        let out = Command::new("git").arg("-C").arg(&at.1).args(args).output();
        text(&out.unwrap().stdout).trim().to_owned()
    };
    let aside = git(&["for-each-ref", "--format=%(refname)", "refs/sei/aside"]);
    assert_eq!(aside.lines().count(), 1, "{aside}");
    assert_eq!(git(&["show", &format!("{aside}:count")]), "x\nx");
}

/// An address can lead to somebody else for a while, such as in another network.
#[test]
fn a_machine_waits_for_its_space_while_another_one_answers_there() {
    let ((dir, ..), (other, ..)) = (space(), space());
    let (home, other) = (dir.path(), other.path());
    remote::configure(home, None);
    fs::create_dir_all(home.join("vendor/bin")).unwrap();
    fs::copy(
        home.join("space/config.toml"),
        other.join("space/config.toml"),
    )
    .unwrap();
    let up = resident(home, &home.join("turns.log"));
    let mut one = Machine::joined(home, "one");
    one.start();
    let log = one.dir.path().join("run.log");
    let said = |what: &str| fs::read_to_string(&log).unwrap().matches(what).count();
    wait_for("it to connect", || said("sei: connected") == 1);
    drop(up);
    let up = resident(other, &other.join("turns.log"));
    remote::invite(other, &[]);
    wait_for("it to see that", || said("is not the Space") > 0);
    drop(up);
    let _up = resident(home, &home.join("turns.log"));
    wait_for("it to be back", || said("sei: connected") == 2);
}

/// Nobody sits there who could do something about it, so it would go on for ever.
#[test]
fn a_machine_that_a_relay_blocks_asks_no_relay_again_and_still_finds_the_space_directly() {
    let (dir, _project, _log, _service, up) = ready();
    let home = dir.path();
    drop(up);
    // Until then only the relays lead to the Space: somebody else has its port.
    let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let at = taken.local_addr().unwrap();
    let config = home.join("space/config.toml");
    let is = fs::read_to_string(&config).unwrap();
    let with = is.replace("listen = \"127.0.0.1:0\"", &format!("listen = \"{at}\""));
    assert_ne!(is, with);
    fs::write(&config, with).unwrap();

    let runtime = deck::runtime();
    let service = relay::Service::start();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let first = listener.local_addr().unwrap().to_string();
    let (first, wire) = runtime.block_on(sdk::wire(first));
    let (_one, door) = runtime.block_on(relay::official_as(listener, &first));
    let (_two, other, other_door) = runtime.block_on(relay::official(None));
    let start = || {
        let mut start = command(home, "hang", &["daemon", "start"]);
        start.env("SEI_TEST_LOOPBACK", "1");
        let both = format!("{} {first} http://{other}", service.url);
        start.env("SEI_TEST_OFFICIAL", both);
        assert!(start.output().unwrap().status.success());
        Resident(home.to_owned())
    };
    let up = start();
    relay::sign_in(home, &service, 7);
    let one = Machine::new(home, "one");
    let said = |what: &str| {
        let log = fs::read_to_string(one.dir.path().join("run.log"));
        log.unwrap().matches(what).count()
    };
    let connected = || said("sei: connected");
    let turned = || said("asks no relay any more");
    let refused = || door.refused() + other_door.refused();
    // What was on its way when the connection ended still arrives.
    let settled = || {
        std::thread::sleep(Duration::from_secs(1));
        refused()
    };
    assert_eq!((connected(), turned()), (1, 0));

    door.block();
    other_door.block();
    wire.cut.notify_waiters();
    wait_for("it to say so", || turned() == 1);
    assert_eq!(said("blocked"), 1);
    let before = settled();
    // Four times or more it looked for the Space by then.
    std::thread::sleep(Duration::from_secs(8));
    assert_eq!((refused(), turned(), connected()), (before, 1, 1));

    let forge = |change: &dyn Fn(&mut Value)| {
        let known = one.state().join("spaces.json");
        let mut file: Value = serde_json::from_slice(&fs::read(&known).unwrap()).unwrap();
        change(&mut file["spaces"][0]);
        fs::write(&known, file.to_string()).unwrap();
    };
    // The Space has another way in for it, or gave it another grant.
    forge(&|known| known["other_relays"] = json!([]));
    wait_for("it to ask once more", || turned() == 2);
    let before = settled();

    drop(up);
    drop(taken);
    let _up = start();
    forge(&|known| known["addresses"] = json!([at]));
    wait_for("it to be there again", || connected() == 2);
    assert_eq!((refused(), turned()), (before, 2));
}

/// The connection does not end for it, so the machine has to keep it in mind until that one ends.
#[test]
fn a_machine_that_a_relay_refuses_while_it_is_direct_asks_no_relay_afterwards() {
    let (dir, _project, _log, _service, up) = ready();
    let home = dir.path();
    drop(up);
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = format!("listen = \"{}\"", free.local_addr().unwrap());
    drop(free);
    let config = home.join("space/config.toml");
    let is = fs::read_to_string(&config).unwrap();
    fs::write(&config, is.replace("listen = \"127.0.0.1:0\"", &port)).unwrap();

    let runtime = deck::runtime();
    let service = relay::Service::start();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let at = listener.local_addr().unwrap().to_string();
    let (at, wire) = runtime.block_on(sdk::wire(at));
    // The library goes on for a minute with one that is given by its address.
    let at = at.replace("127.0.0.1", "localhost");
    let (_server, door) = runtime.block_on(relay::official_as(listener, &at));
    let start = || {
        let mut start = command(home, "hang", &["daemon", "start"]);
        start.env("SEI_TEST_LOOPBACK", "1");
        start.env("SEI_TEST_OFFICIAL", format!("{} {at}", service.url));
        assert!(start.output().unwrap().status.success());
        Resident(home.to_owned())
    };
    let up = start();
    relay::sign_in(home, &service, 7);
    let one = Machine::new(home, "one");
    let said = |what: &str| {
        let log = fs::read_to_string(one.dir.path().join("run.log"));
        log.unwrap().matches(what).count()
    };
    let counts = || (said("sei: connected"), said("asks no relay any more"));
    // Unlike `blocked`, no later endpoint of this process knows of that by itself.
    door.shut("bad-grant");
    wire.cut.notify_waiters();
    wait_for("the relay to say so", || door.refused() > 0);
    std::thread::sleep(Duration::from_secs(1));
    let before = door.refused();
    assert_eq!(counts(), (1, 0), "it goes on directly");

    drop(up);
    wait_for("it to say so", || counts().1 == 1);
    std::thread::sleep(Duration::from_secs(4));
    let _up = start();
    wait_for("it to be there again", || counts().0 == 2);
    assert_eq!((door.refused(), counts()), (before, (2, 1)));
}

/// As when the Space's laptop goes to another network: its relay is lost for a moment, and it has another
/// public address then. To find that out its port has to be opened anew, which waits for everybody.
#[test]
fn another_public_address_of_the_space_ends_no_turn_and_nobody_has_to_do_anything() {
    let (dir, project, _log, _service, up) = ready();
    let home = dir.path();
    drop(up);
    let runtime = deck::runtime();
    let service = relay::Service::start();
    let (server, at, _door) = runtime.block_on(relay::official(None));
    let (stun, asked, last) = relay::stun();
    let mut start = command(home, "hang", &["daemon", "start"]);
    start.env("SEI_TEST_LOOPBACK", "1");
    start.env("SEI_TEST_OFFICIAL", format!("{} http://{at}", service.url));
    start.env("SEI_TEST_STUN", &stun);
    start.env("FAKE_TURNS_LOG", home.join("turns.log"));
    assert!(start.output().unwrap().status.success());
    let _up = Resident(home.to_owned());
    relay::sign_in(home, &service, 7);
    let one = Machine::new(home, "one");
    let place = on(home, &project, "one");
    let copy = one.copy(home, &place.1);
    let objective = format!("fake:web {}", waits("echo x >>count"));
    let (run, task) = task(home, &project, &place.0, &objective, &[]);
    wait_for("it to begin", || copy.join("began").exists());

    let session = runs(home, &task)[0]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let device = tempfile::tempdir().unwrap();
    let link = remote::invite(home, &[]);
    let kind = sei_client::DeviceKind::Ios;
    (runtime.block_on(sei_client::pair(device.path(), &link, "work", "app", kind))).unwrap();
    let _inside = runtime.enter();
    let following = sei_client::Client::new(device.path(), Some("work")).follow(&session, None);
    // How often it caught up, what it saw, and how that ended.
    let seen = Arc::new(Mutex::new((0, Vec::new(), None)));
    let own = seen.clone();
    let follower = runtime.spawn(async move {
        while let Some((what, _)) = following.next().await.unwrap() {
            let mut own = own.lock().unwrap();
            match what {
                sei_client::Seen::CaughtUp => own.0 += 1,
                sei_client::Seen::Event { event, .. } => {
                    own.1.push(event["id"].as_str().unwrap().to_owned());
                }
                sei_client::Seen::Settled { status } => own.2 = Some(status),
                _ => {}
            }
        }
    });
    let caught_up = || seen.lock().unwrap().0;
    wait_for("the device to look on", || caught_up() == 1);

    let connected = || {
        let log = fs::read_to_string(one.dir.path().join("run.log"));
        log.unwrap().matches("sei: connected").count()
    };
    let before = asked.lock().unwrap().len();
    last.store(9, Ordering::SeqCst);
    runtime.block_on(server.shutdown()).unwrap();
    let _relay = runtime.block_on(relay::official(Some(at)));
    // From a port of its own first, and only then from the one that it opens anew.
    let anew = || {
        let asked = asked.lock().unwrap();
        asked[before..].iter().any(|port| *port != asked[before])
    };
    wait_for("the change to be seen", || {
        asked.lock().unwrap().len() > before
    });
    std::thread::sleep(Duration::from_secs(5));
    assert!(!anew(), "it is opened anew under a machine that works");
    assert_eq!((connected(), caught_up()), (1, 1), "somebody was cut off");
    assert!(copy.join("began").exists(), "the turn waited for all that");

    fs::write(copy.join("go"), "").unwrap();
    let out = run.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(place.1.join("count")).unwrap(), "x\n");
    let runs = runs(home, &task);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["attempts"].as_array().unwrap().len(), 1);
    let turns = copy.ancestors().nth(2).unwrap().join("home/turns.log");
    let prompts = sent(&turns);
    let prompts = prompts.iter().filter(|line| line.starts_with("prompt:"));
    assert_eq!(prompts.count(), 1);
    wait_for("the device to see the end", || follower.is_finished());
    runtime.block_on(follower).unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.1, sdk::history(home, &session));
    assert_eq!(seen.2.as_deref(), Some("idle"));
    drop(one);
    wait_for("the port to be opened anew", anew);
}

/// The turn waits for its machine, which waits for the port, which has to be free for that.
#[test]
fn a_turn_elsewhere_does_not_keep_the_port_that_is_opened_anew() {
    let (dir, project, _log, _service, up) = ready();
    let home = dir.path();
    drop(up);
    let relays = [(); 2].map(|()| page::relay(None, None));
    let config = home.join("space/config.toml");
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let listen = free.local_addr().unwrap().to_string();
    drop(free);
    let is = fs::read_to_string(&config).unwrap();
    let is = is.replace("127.0.0.1:0", &listen);
    let relay = format!("[relay]\nendpoint = \"{}\"\n", relays[0].0);
    fs::write(&config, is + &relay).unwrap();
    let mut start = command(home, "hang", &["daemon", "start"]);
    start.env("SEI_TEST_LOOPBACK", "1");
    assert!(start.output().unwrap().status.success());
    let _up = Resident(home.to_owned());
    let one = Machine::new(home, "one");
    let at = on(home, &project, "one");
    let copy = one.copy(home, &at.1);
    let objective = format!("fake:web {}", waits("echo x >>count"));
    let (run, _) = task(home, &project, &at.0, &objective, &[]);
    wait_for("it to begin", || copy.join("began").exists());

    let connected = || {
        let log = fs::read_to_string(one.dir.path().join("run.log"));
        log.unwrap().matches("sei: connected").count()
    };
    let (code, _, said) = remote::run(home, &["space", "set-relay", &relays[1].0]);
    assert_eq!(code, 0, "{said}");
    wait_for("the machine to be there again", || connected() == 2);
    let log = fs::read_to_string(home.join("space/daemon.log")).unwrap();
    assert!(!log.contains("cannot connect directly"), "{log}");
    fs::write(copy.join("go"), "").unwrap();
    let out = run.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(at.1.join("count")).unwrap(), "x\n");
}

#[test]
fn a_change_of_relay_ends_no_turn_and_a_link_brings_back_a_machine_that_was_away() {
    let (dir, project, _log, _service, up) = ready();
    let home = dir.path();
    drop(up);
    let relays = [(); 3].map(|()| page::relay(None, None));
    let config = home.join("space/config.toml");
    // Only the relay leads to the Space.
    let far = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let listen = far.local_addr().unwrap().to_string();
    let mut settings = fs::read_to_string(&config)
        .unwrap()
        .replace("127.0.0.1:0", &listen);
    settings += &format!("[relay]\nendpoint = \"{}\"\n", relays[0].0);
    fs::write(&config, settings).unwrap();
    let mut start = command(home, "hang", &["daemon", "start"]);
    start.env("SEI_OLD_RELAY_SECS", "10");
    start.env("FAKE_TURNS_LOG", home.join("turns.log"));
    assert!(start.output().unwrap().status.success());
    let _up = Resident(home.to_owned());
    let mut one = Machine::new(home, "one");
    let at = on(home, &project, "one");
    let copy = one.copy(home, &at.1);
    let came = |n: usize| {
        let seen = relays[n].1.lock().unwrap();
        let came = seen
            .iter()
            .filter(|one| matches!(one, page::Seen::Came(..)));
        (came.count(), seen.len())
    };
    // From relay `n - 1`. Gives how often anybody had come there.
    let set = |n: usize| {
        let before = came(n - 1).0;
        let (code, _, said) = remote::run(home, &["space", "set-relay", &relays[n].0]);
        assert_eq!(code, 0, "{said}");
        before
    };
    // The Space came there once more, and everybody left.
    let left = |n: usize, before: usize| {
        let (came, seen) = came(n);
        came > before && came * 2 == seen
    };

    let objective = format!("fake:web {}", waits("echo x >>count"));
    let (run, _) = task(home, &project, &at.0, &objective, &[]);
    wait_for("it to begin", || copy.join("began").exists());
    let before = set(1);
    let known = one.state().join("spaces.json");
    wait_for("the machine to hear of it", || {
        fs::read_to_string(&known).unwrap().contains(&relays[1].0)
    });
    wait_for("the first relay to be left", || left(0, before));
    fs::write(copy.join("go"), "").unwrap();
    let out = run.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(fs::read_to_string(at.1.join("count")).unwrap(), "x\n");

    one.lose();
    let before = set(2);
    wait_for("the second relay to be left", || left(1, before));
    one.start();
    let log = one.dir.path().join("run.log");
    let said = |what: &str| fs::read_to_string(&log).unwrap().contains(what);
    wait_for("it to look there", || said("out of reach"));
    let (_, link, _) = remote::run(home, &["space", "link"]);
    let (code, _, why) = remote::run(one.dir.path(), &["worker", "join", &link]);
    assert_eq!(code, 0, "{why}");
    wait_for("it to be back", || said("sei: connected"));
}

#[test]
fn a_session_moves_with_its_files_and_the_space_can_leave_all_sessions_to_others() {
    let (dir, project, _log, _service, up) = ready();
    let home = dir.path();
    let _up = quick(home, up, &["--no-worker"], 60);
    // It has no machine for them, but its Bots still answer.
    let own = done(home, &["workspace", "new", &project]);
    let own = own["workspace"]["workspace_id"].as_str().unwrap();
    let exec = |at: &str| {
        let script = format!("fake:web {}", json!([sh("echo one >one.txt; pwd")]));
        let mut args = vec!["exec", "--workspace", at, "--harness", "codex"];
        if at == own {
            args.extend(["--pass-env", "FAKE_TURNS_LOG"]);
        }
        args.push(&script);
        sei(home, "hang", &args)
    };
    assert!(!exec(own).status.success());
    assert!(!home.join("demo/one.txt").exists());
    let new = [
        "bot",
        "create",
        "helper",
        "--specialty",
        "Helps.",
        "--harness",
        "codex",
    ];
    done(home, &new);
    let said = sei(home, "hang", &["bot", "send", "helper", "hello fake:env"]);
    assert!(said.status.success(), "{}", text(&said.stderr));

    // Work of a sandbox goes to the machine there is, without being told to.
    let one = Machine::new(home, "one");
    let at = sandbox(home, &project);
    let out = exec(&at.0);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(one.copy(home, &at.1).join("one.txt").exists() && at.1.join("one.txt").exists());

    // A folder of the user's stays where it is. The Session gets a copy of what is in it.
    done(home, &["worker", "drain", "local", "--undo"]);
    let out = exec(own);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let session: Value = serde_json::from_slice(&out.stdout).unwrap();
    let session = session["session"]["session_id"].as_str().unwrap();
    fs::write(home.join("demo/loose.txt"), "mine\n").unwrap();
    let out = sei(
        home,
        "hang",
        &["session", "move", session, "--worker", "one"],
    );
    assert!(out.status.success(), "{}", text(&out.stderr));
    let moved = text(&out.stdout);
    let (moved, root) = moved.trim().split_once("  ").unwrap();
    assert_ne!(moved, own);
    let root = PathBuf::from(root);
    let ask = |script: &str| {
        let script = format!("fake:web {}", json!([sh(script)]));
        done(home, &["-p", "-r", session, &script]);
    };
    ask("cat loose.txt one.txt >both.txt; rm loose.txt");
    let copy = one.copy(home, &root);
    assert_eq!(
        fs::read_to_string(copy.join("both.txt")).unwrap(),
        "mine\none\n"
    );
    assert!(home.join("demo/loose.txt").exists() && !home.join("demo/both.txt").exists());

    // And back, with what is only there.
    fs::write(copy.join("late.txt"), "late\n").unwrap();
    done(home, &["session", "move", session, "--worker", "local"]);
    ask("cat late.txt >>both.txt");
    let both = fs::read_to_string(root.join("both.txt")).unwrap();
    assert_eq!(both, "mine\none\nlate\n");

    // One that has no room gets nothing, and the Session stays where it was.
    let packs = one.state().join("packs");
    let mode = std::os::unix::fs::PermissionsExt::from_mode;
    fs::set_permissions(&packs, mode(0o500)).unwrap();
    let said = refused(home, &["session", "move", session, "--worker", "one"]);
    assert!(said.contains("nothing was moved"), "{said}");
    fs::set_permissions(&packs, mode(0o700)).unwrap();
    ask("echo here >stayed.txt");
    assert!(root.join("stayed.txt").exists());
    // Nor does one that cannot be reached, and what may only be there is not left behind unsaid.
    done(home, &["session", "move", session, "--worker", "one"]);
    let mut one = one;
    one.lose();
    wait_for("that to be seen", || worker(home, "one")["online"] == false);
    let said = refused(home, &["session", "move", session, "--worker", "one"]);
    assert!(said.contains("not connected"), "{said}");
    let said = refused(home, &["session", "move", session, "--worker", "local"]);
    assert!(said.contains("files that are not here yet"), "{said}");
    done(home, &["worker", "remove", "one", "--force"]);
    done(home, &["session", "move", session, "--worker", "local"]);
    ask("echo still >here.txt");
    assert!(root.join("here.txt").exists());
}

#[test]
fn a_stop_is_not_confirmed_by_a_machine_that_is_away_and_reaches_it_when_it_is_back() {
    let (dir, project, _log, _service, up) = ready();
    let home = dir.path();
    let _up = quick(home, up, &[], 2);
    let mut one = Machine::new(home, "one");
    let at = on(home, &project, "one");
    let copy = one.copy(home, &at.1);
    let objective = format!("fake:web {}", waits("true"));
    let (mut run, _) = task(home, &project, &at.0, &objective, &[]);
    wait_for("it to begin", || copy.join("began").exists());
    one.lose();
    wait_for("that to be seen", || worker(home, "one")["online"] == false);
    let stop = sei(home, "hang", &["estop"]);
    assert_eq!(stop.status.code(), Some(1), "{}", text(&stop.stdout));
    let turn = || {
        let status = done(home, &["estop", "--status", "--json"]);
        status["stops"][0]["turns"][0]["state"].clone()
    };
    assert_eq!(turn(), "unconfirmed");
    // Time proves nothing.
    std::thread::sleep(Duration::from_secs(12));
    assert_eq!(turn(), "unconfirmed");
    one.start();
    wait_for("it to be stopped there", || turn() != "unconfirmed");
    let homes = copy.ancestors().nth(2).unwrap().join("home");
    let pids = || {
        let out = Command::new("pgrep")
            .arg("-f")
            .arg(&homes)
            .output()
            .unwrap();
        text(&out.stdout)
    };
    wait_for("nothing to run there", || pids().is_empty());
    assert!(!run.wait().unwrap().success());
}

/// It does what a machine does as far as the first question.
#[test]
fn what_a_harness_does_here_says_nothing_about_the_same_one_on_another_machine() {
    let (dir, project, _log, _service, _up) = ready();
    let home = dir.path();
    let build = Machine::new(home, "build");
    let like = build.dir.path().join("vendor/bin/trial.like");
    fs::write(&like, "forgets").unwrap();
    let (at, _) = on(home, &project, "build");
    let work = |at| {
        let on = ["exec", "--workspace", at, "--harness", "codex"];
        [&on[..], &["--model", "m1", "fake:edit"]].concat()
    };
    let new = ["workspace", "new", &project, "--checkout", "sandbox"];
    let made = done(home, &new);
    let here = made["workspace"]["workspace_id"].as_str().unwrap();
    done(home, &work(here));
    let said = refused(home, &work(&at));
    for why in [
        "codex gets no work",
        "in a sandbox on build",
        "without what was said before",
    ] {
        assert!(said.contains(why), "{said}");
    }
    // The same version from another build is another one, there as here.
    fs::remove_file(&like).unwrap();
    done(home, &work(&at));
}

#[test]
fn a_machine_with_another_version_gets_no_work() {
    let (dir, project, _log, _service, _up) = ready();
    let home = dir.path();
    let old = Machine::joined(home, "old");
    let state = old.state();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let asked = runtime.block_on(async {
        use sei_link::{peer::Class, spaces, streams};
        let (opener, mut asked) = streams::of(spaces::work(&state, "work", &mut None).await.unwrap().0);
        let mut stream = asked.recv().await.unwrap();
        let look: Value = streams::hear(&mut stream).await.unwrap();
        assert_eq!(look["op"], "look");
        let facts = json!({ "version": "0.0.1", "os": "linux", "arch": "x86_64", "cpus": 1,
            "ram_bytes": 1, "free_bytes": 1u64 << 40, "harnesses": { "codex": "/bin/true" }, "turns": 9,
            "window_secs": 0, "refused": null });
        streams::say(&mut stream, &json!({ "ok": facts }))
            .await
            .unwrap();
        drop(stream);
        // Nor may it ask for anything but the way to a service.
        let list = json!({ "op": "agent.list" });
        let mut other = opener.open(&list, Class::Control).await.unwrap();
        let said = streams::hear::<Value>(&mut other).await;
        assert!(said.is_err(), "{said:?}");
        let list = tokio::task::spawn_blocking({
            let home = home.to_owned();
            // What it said has no answer, so nothing else tells when the service noted it.
            move || {
                let mut old = Value::Null;
                wait_for("it to be noted", || {
                    old = worker(&home, "old");
                    !old.is_null()
                });
                old
            }
        });
        list.await.unwrap()
    });
    assert_eq!(asked["online"], false, "{asked}");
    let why = asked["facts"]["refused"].as_str().unwrap();
    assert!(why.contains("0.0.1"), "{why}");
    let new = ["workspace", "new", &project, "--checkout", "sandbox"];
    let made = done(home, &[&new[..], &["--worker", "old"]].concat());
    let at = made["workspace"]["workspace_id"].as_str().unwrap();
    let said = refused(
        home,
        &["exec", "--workspace", at, "--harness", "codex", "fake:edit"],
    );
    assert!(said.contains("not connected"), "{said}");
}

#[test]
fn what_is_purged_goes_from_other_machines_too_or_once_they_are_back() {
    let (dir, project, _log, _service, up) = ready();
    let home = dir.path();
    let _up = quick(home, up, &[], 2);
    let mut one = Machine::new(home, "one");
    let begin = |word: &str| {
        let at = on(home, &project, "one");
        let there = (at.0.clone(), one.copy(home, &at.1));
        let script = json!([sh(format!("echo {word} >left.txt"))]);
        let (session, _) = inside(home, &there, "codex", &script);
        assert!(holds(&one.state(), word));
        (session, there.1)
    };
    let purge = |session: &str, more: &[&str]| {
        let args = ["session", "purge", session];
        let allow = format!("allow {}", end(session));
        let grant = permit(home, &[&args[..], more].concat(), &allow);
        let run = [&args[..], &["--grant", &grant]].concat();
        let word = format!("purge {}\n", end(session));
        let (code, shown) = typing(command(home, "hang", &run), &word);
        assert!(code == 0 && shown.contains("on one:"), "{shown}");
        shown
    };
    let (kept, kept_at) = begin("QUINCE");
    let (first, first_at) = begin("PLUMCAKE");
    let (second, second_at) = begin("MEDLAR");
    let shown = purge(&kept, &[]);
    assert!(shown.contains("may have it") && kept_at.exists(), "{shown}");
    let shown = purge(&first, &["--vendor-transcripts"]);
    assert!(shown.contains("was removed"), "{shown}");
    assert!(!first_at.exists() && !holds(&one.state(), "PLUMCAKE"));

    one.lose();
    wait_for("that to be seen", || worker(home, "one")["online"] == false);
    let shown = purge(&second, &["--vendor-transcripts"]);
    assert!(shown.contains("once it is connected"), "{shown}");
    assert!(second_at.exists());
    one.start();
    wait_for("it to go", || !second_at.exists());
    assert!(!holds(&one.state(), "MEDLAR") && kept_at.exists());
}

fn holds(dir: &Path, word: &str) -> bool {
    let has = |bytes: Vec<u8>| text(&bytes).contains(word);
    (walk(dir).iter()).any(|file| file.is_file() && fs::read(file).is_ok_and(has))
}

/// Ends what was started there, whatever happens.
struct Far(tempfile::TempDir);

impl Drop for Far {
    fn drop(&mut self) {
        let program = self.0.path().join(".sei-worker/sei");
        let _ = Command::new("pkill").arg("-f").arg(program).status();
    }
}

#[test]
fn a_machine_is_set_up_over_ssh_and_needs_no_ssh_afterwards() {
    let (dir, _project, _log, _service, _up) = ready();
    let home = dir.path();
    let far = Far(tempfile::tempdir_in("/tmp").unwrap());
    let there = far.0.path();
    let bin = home.join("bin");
    fs::create_dir(&bin).unwrap();
    // It does over there what it is told to, and what it was told is kept.
    let ssh = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >>{0}/told\nfor last; do :; done\nHOME={0} exec sh -c \"$last\"\n",
        there.display()
    );
    fs::write(bin.join("ssh"), ssh).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(bin.join("ssh"), mode).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let set_up = |more: &[&str]| {
        let args = [&["worker", "bootstrap"][..], more].concat();
        let out = command(home, "hang", &args).env("PATH", &path).output();
        let out = out.unwrap();
        (out.status.success(), text(&out.stdout), text(&out.stderr))
    };
    let told = || fs::read_to_string(there.join("told")).unwrap_or_default();
    // An option of ssh is no machine.
    assert!(!set_up(&["--", "-oProxyCommand=true"]).0);
    assert_eq!(told(), "");
    // Nor is any file a release.
    let other = home.join("other");
    fs::write(&other, "#!/bin/sh\n").unwrap();
    let other = other.to_str().unwrap();
    for more in [&[][..], &["--sha256", &"0".repeat(64)]] {
        let args = [&["ssh://me@far", "--binary", other][..], more].concat();
        let (done, _, why) = set_up(&args);
        assert!(!done && why.to_lowercase().contains("sha"), "{why}");
        assert!(!there.join(".sei-worker").exists());
    }

    let (done, said, why) = set_up(&["ssh://me@far", "--name", "far"]);
    assert!(done, "{said}{why}");
    assert!(said.contains("far  connected"), "{said}");
    assert_eq!(worker(home, "far")["online"], true);
    for line in told().lines().filter(|line| line.contains("BatchMode")) {
        for option in [
            "BatchMode=yes",
            "ForwardAgent=no",
            "ClearAllForwardings=yes",
        ] {
            assert!(line.contains(option), "{line}");
        }
    }
    assert!(told().contains("worker join - "), "{}", told());
    let running = Command::new("pgrep")
        .arg("-f")
        .arg(bin.join("ssh"))
        .output();
    assert_eq!(text(&running.unwrap().stdout), "");
}

// Its limits are those of Linux, which is what such a machine runs.
#[cfg(target_os = "linux")]
#[test]
fn a_machine_gives_its_work_no_more_than_it_was_told_to() {
    let (dir, project, _log, _service, _up) = ready();
    let home = dir.path();
    let mut build = Machine::joined(home, "build");
    let refused = sei(build.dir.path(), "hang", &["worker", "run", "--gpus", "97"]);
    let why = text(&refused.stderr);
    assert!(
        !refused.status.success() && why.contains("no /dev/nvidia97"),
        "{why}"
    );
    build.start_with(&["--max-cpus", "1", "--max-ram", "2"]);
    wait_for("it to connect", || worker(home, "build")["online"] == true);
    let facts = worker(home, "build")["facts"].take();
    assert_eq!(facts["cpus"], 1, "{facts}");
    assert_eq!(facts["ram_bytes"], 2_u64 << 30, "{facts}");
    let at = on(home, &project, "build");
    let at = (at.0.clone(), build.copy(home, &at.1));
    let seen = std::thread::scope(|scope| {
        let work = scope.spawn(|| inside(home, &at, "codex", &json!([sh("sleep 2.917")])));
        let mut seen = false;
        while !work.is_finished() {
            let ps = Command::new("ps")
                .args(["-axo", "cgroup:200,args"])
                .output();
            let ps = text(&ps.unwrap().stdout);
            seen |=
                (ps.lines()).any(|line| line.contains("seiworker") && line.contains("sleep 2.917"));
        }
        work.join().unwrap();
        seen
    });
    assert!(seen, "it ran outside of the slice with the limits");

    // What runs there stands still while that machine has less room than it needs.
    let script = "until [ -e go ]; do date +%N >t; mv t tick; sleep 0.05; done; rm go tick";
    let objective = format!("fake:web {}", json!([sh(script)]));
    let (mut run, _) = task(home, &project, &at.0, &objective, &[]);
    let tick = at.1.join("tick");
    let still = || {
        let before = fs::read(&tick).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        fs::read(&tick).unwrap() == before
    };
    wait_for("it to begin", || tick.exists());
    assert!(!still());
    let needs = |mb: &str| fs::write(build.dir.path().join("floor"), mb).unwrap();
    needs("999999999");
    wait_for("it to stand still", still);
    needs("1");
    wait_for("it to go on", || !still());
    fs::write(at.1.join("go"), "").unwrap();
    assert!(run.wait().unwrap().success());
}
