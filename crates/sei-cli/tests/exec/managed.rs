//! The copies of a harness that Sei keeps: what comes in, what a conversation goes on with, and what
//! becomes of one that is not good, that somebody changed, or that was taken back.
use super::super::proxy::{MODEL_KEY, ready};
use super::*;
use maker::{Maker, Target, platform, sha, word};

#[allow(dead_code)]
#[path = "../update/maker.rs"]
pub(super) mod maker;

/// Have a `sei` look there for newer versions, and soon.
pub(super) fn looks_at(maker: &Maker) -> [(&'static str, PathBuf); 4] {
    let root = maker.dir.path().join("metadata/1.root.json");
    [
        ("SEI_TEST_UPDATES", PathBuf::from(&maker.url)),
        ("SEI_TEST_UPDATES_ROOT", root),
        ("SEI_TEST_UPDATES_PACE", "300".into()),
        ("SEI_TEST_METERED", "0".into()),
    ]
}

struct Kept {
    maker: Maker,
    up: Option<Resident>,
    dir: tempfile::TempDir,
    at: (String, PathBuf),
    all: Vec<Target>,
    words: Vec<Target>,
}

/// What a vendor made: a program that calls itself `version`, with these changes to what is beside it.
fn archive(version: &str, like: &str, change: (&str, &str)) -> Target {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("package/bin");
    fs::create_dir_all(&bin).unwrap();
    for name in ["fake-codex.py", "fake_trial.py", "fake_web.py"] {
        let from = fake_codex().with_file_name(name);
        let text = fs::read_to_string(&from).unwrap();
        let text = text.replace(change.0, change.1);
        fs::write(bin.join(name), text + "\n# " + version).unwrap();
        fs::set_permissions(bin.join(name), fs::metadata(&from).unwrap().permissions()).unwrap();
    }
    fs::write(bin.join("trial.like"), like).unwrap();
    let to = dir.path().join("codex.tgz");
    let mut tar = Command::new("tar");
    tar.arg("czf").arg(&to).arg("-C").arg(dir.path());
    let made = tar.arg("package").env("COPYFILE_DISABLE", "1").status();
    assert!(made.unwrap().success());
    Target {
        name: format!("codex-{version}.tgz"),
        bytes: fs::read(to).unwrap(),
        custom: json!({ "product": "harness", "platform": platform(), "channel": "stable",
            "harness": "codex", "version": version, "program": "package/bin/fake-codex.py" }),
    }
}

impl Kept {
    fn start(&mut self) {
        drop(self.up.take());
        let home = self.dir.path();
        let out = command(home, "hang", &["daemon", "start"])
            .env("MODEL_KEY", MODEL_KEY)
            .env("SEI_TEST_LOOPBACK", "1")
            .envs(looks_at(&self.maker))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        self.up = Some(Resident(home.to_owned()));
    }

    fn says(&self) {
        self.maker.says(&self.all, &self.words);
    }

    /// Sign one more, and return what it is known by.
    fn signs(&mut self, new: Target) -> String {
        let build = sha(&new.bytes);
        self.all.push(new);
        self.says();
        build
    }

    fn done(&self, args: &[&str]) -> Value {
        done(self.dir.path(), args)
    }

    /// Another turn of `session`, or of a new one. Returns the Session, and the copy that it ran with.
    fn turn(&self, session: Option<&str>) -> (String, Option<String>) {
        let wanted = json!([sh("p=$FAKE_PROGRAM; echo $p; \
             chmod u+w $p; echo x >>$p; mv ${p%/package/*} away; rm -f $p; test -s $p && echo whole")]);
        let home = self.dir.path();
        let (session, said) = inside(home, &self.at, session.unwrap_or("codex"), &wanted);
        let said = said["answers"][0]["body"].as_str().unwrap().to_owned();
        assert!(said.trim_end().ends_with("whole"), "{said}");
        let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
        let last = "SELECT engine FROM physical_sessions ORDER BY rowid DESC LIMIT 1";
        let engine: Option<String> = db.query_row(last, [], |r| r.get(0)).unwrap();
        if let Some(engine) = &engine {
            let first = said.lines().next().unwrap();
            assert!(first.contains(&format!("/harnesses/{engine}/")), "{said}");
        }
        (session, engine)
    }

    fn about(&self) -> Value {
        let all = self.done(&["provider", "list"]);
        let mut all = all["providers"].as_array().unwrap().iter();
        all.find(|one| one["name"] == "codex").unwrap()["kept"].clone()
    }

    #[track_caller]
    fn until(&self, what: &str, is: impl Fn(&Value) -> bool) {
        let start = Instant::now();
        while !is(&self.about()) {
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "{what}: {:#}",
                self.about()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn file(&self, build: &str) -> PathBuf {
        let all = self.dir.path().join("space/harnesses").join(build);
        all.join("node_modules/package/bin/fake-codex.py")
    }
}

#[test]
fn a_kept_copy_changes_only_as_it_was_signed_and_a_conversation_stays_with_its_own() {
    let (dir, project, _, _service, up) = ready();
    let at = sandbox(dir.path(), &project);
    drop(up);
    let (all, words) = (Vec::new(), Vec::new());
    let mut k = Kept {
        maker: Maker::new(),
        up: None,
        dir,
        at,
        all,
        words,
    };
    k.says();
    k.start();
    // Nobody signed one, so what the user has is used, and goes on being used where it began.
    let none = refused(k.dir.path(), &["provider", "manage", "codex"]);
    assert!(
        none.contains("what you installed is used as before"),
        "{none}"
    );
    let (own, with) = k.turn(None);
    assert_eq!(with, None);

    let first = k.signs(archive("0.180.0", "", ("", "")));
    k.done(&["provider", "manage", "codex"]);
    assert_eq!(k.turn(Some(&own)).1, None);
    let (old, with) = k.turn(None);
    assert_eq!(with.as_ref(), Some(&first));

    // One that forgets what was said is not begun with. Nobody has to ask for the next to come.
    k.done(&["update", "set", "auto"]);
    let bad = k.signs(archive("0.181.0", "forgets", ("", "")));
    k.until("it to be tried", |is| !is["newest_lacks"].is_null());
    let why = k.about()["newest_lacks"].to_string();
    assert!(why.contains("goes on with a conversation"), "{why}");
    assert!(!k.file(&bad).exists());
    assert_eq!(k.turn(None).1.as_ref(), Some(&first));

    // This one works, but does not know what the older one wrote.
    let other = ("trial-%s.json", "other-%s.json");
    let second = k.signs(archive("0.182.0", "", other));
    k.until("it to be seen that one stays behind", |is| {
        is["version"] == "0.182.0" && is["stay_behind"].as_array().unwrap().len() == 1
    });
    k.start();
    assert_eq!(k.turn(Some(&old)).1.as_ref(), Some(&first));
    let (newer, with) = k.turn(None);
    assert_eq!(with.as_ref(), Some(&second));

    // And this one does. It does not come while nobody can tell whether it is still signed.
    k.maker.is().breaks = Some(10);
    let third = k.signs(archive("0.183.0", "", ("", "")));
    let file = k.dir.path().join("space/updates.json");
    let start = Instant::now();
    while !fs::read_to_string(&file).unwrap().contains(&third) {
        assert!(start.elapsed() < Duration::from_secs(60), "it was not seen");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(k.up.take());
    let mut known: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert!(known["offers_until_ms"].as_i64().unwrap() > 1);
    known["offers_until_ms"] = json!(1);
    fs::write(&file, known.to_string()).unwrap();
    k.maker.says_for(-1, &k.all, &k.words);
    k.maker.is().breaks = None;
    let gets = k.maker.gets();
    k.start();
    std::thread::sleep(Duration::from_millis(3000));
    assert_eq!(k.maker.gets(), gets);
    assert!(!k.file(&third).exists());
    k.says();
    let follows = |k: &Kept| {
        let start = Instant::now();
        while k.turn(Some(&old)).1.as_ref() != Some(&third) {
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "{:#}",
                k.about()
            );
        }
    };
    follows(&k);
    assert_eq!(k.turn(Some(&newer)).1.as_ref(), Some(&second));

    // Somebody else changes it: it is not used again, and the one before is begun with.
    let file = k.file(&third);
    let was = fs::read(&file).unwrap();
    let time = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, [&was[..was.len() - 1], b"9"].concat()).unwrap();
    fs::File::open(&file).unwrap().set_modified(time).unwrap();
    assert_eq!(k.turn(None).1.as_ref(), Some(&second));
    assert!(
        k.about()["changed"]
            .as_str()
            .unwrap()
            .contains("was changed by something")
    );
    let status = sei(k.dir.path(), "hang", &["daemon", "status"]);
    assert!(text(&status.stdout).contains("0.183.0 that Sei keeps was changed"));
    // It is brought again as it was signed, and the conversation goes on with it.
    follows(&k);

    // It is taken back: nothing begins with it or goes on with it, and nothing said is lost.
    k.words.push(Target {
        custom: {
            let mut custom = word(1, &third, "withdrawn", json!([])).custom;
            custom["product"] = json!("harness");
            custom
        },
        ..word(1, &third, "withdrawn", json!([]))
    });
    k.says();
    k.done(&["update", "check"]);
    let more = ["-p", "-r", &old, "fake:edit"];
    let said = refused(k.dir.path(), &more);
    assert!(said.contains("was withdrawn"), "{said}");
    let begun = k.turn(None).1;
    assert_eq!(begun.as_ref(), Some(&second));

    k.done(&["provider", "manage", "codex", "--stop"]);
    assert_eq!(k.turn(None).1, None);
    assert_eq!(k.turn(Some(&newer)).1.as_ref(), Some(&second));
}
