//! Notices for a phone whose application is asleep: a Space, a real gateway, and Apple and Google
//! as this machine plays them. Everything that the Space says to the gateway is read along.
use super::deck::{device, does, runtime, tap};
use super::tasks::create;
use super::*;
use sei_client::{Client, push};
use serde_json::{Value, json};
use services::Services;
use std::sync::{Arc, Mutex};

#[path = "../../../sei-push/tests/services/mod.rs"]
mod services;

const APPLE: &str = "a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4";
const GOOGLE: &str = "dGhlIHBob25l:APA91b_some-phone";

struct World {
    home: PathBuf,
    project: String,
    /// Where the gateway keeps its registrations.
    kept: PathBuf,
    services: Services,
    heard: Arc<Mutex<Vec<u8>>>,
    config: String,
}

impl World {
    async fn new(home: &Path, project: &str) -> Self {
        allow(home, project, &["FAKE_CODEX", "FAKE_TURNS_LOG"]);
        let kept = home.join("gateway");
        fs::create_dir(&kept).unwrap();
        let services = Services::start(&kept).await;
        let file = kept.join("sei-push.toml");
        fs::write(&file, &services.config).unwrap();
        let config = sei_push::Config::read(&file).unwrap();
        let listener = tokio::net::TcpListener::bind(config.listen).await.unwrap();
        let at = listener.local_addr().unwrap().to_string();
        let gateway = sei_push::Gateway::open(&config, services.tls.clone()).unwrap();
        tokio::spawn(gateway.serve(listener));
        let (tapped, heard) = tap(at).await;
        // A phone finds it again after a restart.
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        let gateway = tapped.replace("ws://", "http://");
        Self {
            home: home.to_owned(),
            project: project.to_owned(),
            kept,
            services,
            heard,
            config: format!("listen = \"127.0.0.1:{port}\"\n[push]\ngateway = \"{gateway}\"\n"),
        }
    }

    fn up(&self, config: &str, more: &[&str]) -> Resident {
        fs::write(self.home.join("space/config.toml"), config).unwrap();
        let mut start = command(&self.home, "hang", &["daemon", "start"]);
        let start = start.args(more).env("SEI_TEST_LOOPBACK", "1");
        let out = start.env("FAKE_TURNS_LOG", self.home.join("turns.log"));
        let out = out.output().unwrap();
        assert!(out.status.success(), "{}", text(&out.stderr));
        Resident(self.home.clone())
    }

    fn sei(&self, args: &[&str]) {
        let (code, _, said) = remote::run(&self.home, args);
        assert_eq!(code, 0, "{args:?}: {said}");
    }

    /// Something that needs a person.
    fn fails(&self, title: &str) {
        let title = format!("{title} fake:edit");
        let made = create(&self.home, &self.project, &["--verify", "exit 7", &title]);
        assert_eq!(tasks::run(&self.home, &made, &[]).0, 1);
    }

    fn heard(&self, word: &str) -> usize {
        let heard = self.heard.lock().unwrap();
        let word = word.as_bytes();
        heard.windows(word.len()).filter(|w| *w == word).count()
    }

    fn at_gateway(&self, token: &str) -> bool {
        let kept = fs::read(self.kept.join("state.db")).unwrap();
        (kept.windows(token.len())).any(|part| part == token.as_bytes())
    }

    /// The notices for `token` so far, as they came.
    fn notices(&self, token: &str) -> Vec<String> {
        let got = self.services.got().into_iter();
        got.filter(|got| got.token == token)
            .filter_map(|got| got.sei()["sealed"].as_str().map(str::to_owned))
            .collect()
    }
}

struct Phone {
    client: Client,
    _dir: tempfile::TempDir,
    id: String,
    token: &'static str,
    provider: &'static str,
    key: push::PushKey,
    registration: String,
    space_key: String,
}

impl Phone {
    async fn new(world: &World, provider: &'static str, more: &[&str]) -> Self {
        let link = remote::invite(&world.home, more);
        let (client, dir) = device(&link).await;
        let known = remote::devices(&world.home);
        Self {
            client,
            _dir: dir,
            id: known.last().unwrap()["id"].as_str().unwrap().to_owned(),
            token: if provider == "apns" { APPLE } else { GOOGLE },
            provider,
            key: push::new_key().unwrap(),
            registration: String::new(),
            space_key: String::new(),
        }
    }

    async fn asks(&self, what: &str, with: Value) -> Result<Value, (u16, String)> {
        does(&self.client, "command", what, with).await
    }

    fn itself(&self) -> Value {
        json!({ "provider": self.provider, "token": self.token, "push_key": self.key.public })
    }

    /// Register, and give back the challenge that came the other way.
    async fn registers(&mut self, world: &World) -> String {
        let said = self.asks("push.register", self.itself()).await.unwrap();
        let named = |name: &str| said[name].as_str().unwrap().to_owned();
        (self.registration, self.space_key) = (named("registration"), named("space_key"));
        let got = world.services.got().into_iter().rev();
        let challenge = got
            .filter(|got| got.token == self.token)
            .find_map(|got| got.sei()["challenge"].as_str().map(str::to_owned))
            .unwrap();
        assert!(!said.to_string().contains(&challenge));
        challenge
    }

    async fn agrees(&mut self, world: &World) {
        let challenge = self.registers(world).await;
        let given = json!({ "challenge": challenge });
        self.asks("push.confirm", given).await.unwrap();
    }

    fn reads(&self, sealed: &str) -> Value {
        let (private, space) = (&self.key.private, &self.space_key);
        let text = push::open(private, space, &self.registration, sealed).unwrap();
        serde_json::from_str(&text).unwrap()
    }
}

fn refused(status: u16, code: &str) -> Result<Value, (u16, String)> {
    Err((status, code.to_owned()))
}

/// Longer than the daemon takes to look twice.
fn a_while() {
    std::thread::sleep(Duration::from_secs(5));
}

#[test]
fn a_phone_that_agreed_gets_notices_that_only_it_can_read() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    runtime().block_on(async {
        let world = World::new(home, &project).await;
        // Unless somebody names a gateway there is none.
        let listen = world.config.split("[push]").next().unwrap().to_owned();
        let up = world.up(&listen, &[]);
        let mut phone = Phone::new(&world, "apns", &["--label", "Work iPhone"]).await;
        let mut other = Phone::new(&world, "fcm", &["--scope", &project]).await;
        assert_eq!(
            phone.asks("push.register", phone.itself()).await,
            refused(409, "CONFLICT")
        );
        let status = does(&phone.client, "query", "push.status", json!({})).await;
        assert!(status.unwrap()["off"].is_string());
        world.sei(&["mode", "afk"]);
        drop(up);
        let up = world.up(&world.config, &[]);
        world.fails("Too early");
        a_while();
        assert!(
            world.heard.lock().unwrap().is_empty(),
            "nobody asked for it"
        );

        // Nobody at the machine can do it for a phone.
        let here = Client::new(home.join("space"), None);
        assert_eq!(
            does(&here, "command", "push.register", phone.itself()).await,
            refused(403, "SCOPE_FORBIDDEN")
        );
        // A key that something else uses as well, and what is no key.
        let db = rusqlite::Connection::open(home.join("space/sei.db")).unwrap();
        let wire: String = db
            .query_row(
                "SELECT noise_public_key FROM paired_devices WHERE id=?",
                [&phone.id],
                |r| r.get(0),
            )
            .unwrap();
        drop(db);
        for bad in [&*wire, "", "AAAA", &data_encoding::BASE64.encode(&[0; 32])] {
            let mut with = phone.itself();
            with["push_key"] = json!(bad);
            let answer = phone.asks("push.register", with).await;
            assert_eq!(answer, refused(400, "INVALID_PARAMS"), "{bad}");
        }
        assert!(world.heard.lock().unwrap().is_empty());

        // Until the phone gave back what came to it, it gets nothing.
        let challenge = phone.registers(&world).await;
        let wrong = json!({ "challenge": "guess" });
        assert_eq!(
            phone.asks("push.confirm", wrong).await,
            refused(400, "INVALID_PARAMS")
        );
        let given = json!({ "challenge": challenge });
        assert_eq!(
            other.asks("push.confirm", given.clone()).await,
            refused(409, "CONFLICT")
        );
        a_while();
        assert!(world.notices(APPLE).is_empty());
        phone.asks("push.confirm", given.clone()).await.unwrap();
        let again = phone.asks("push.confirm", given).await;
        assert_eq!(again, refused(409, "CONFLICT"));
        wait_for("the first notice", || !world.notices(APPLE).is_empty());

        // It says what the feed says, to this phone alone.
        world.fails("Pay Example Ltd");
        wait_for("the second notice", || world.notices(APPLE).len() == 2);
        let sealed = world.notices(APPLE).pop().unwrap();
        let said = phone.reads(&sealed);
        assert!(said["seq"].as_i64().unwrap() > 1, "{said}");
        assert!(said.to_string().contains("Pay Example Ltd"), "{said}");
        let (theirs, space) = (&other.key.private, &phone.space_key);
        assert!(push::open(theirs, space, &phone.registration, &sealed).is_err());

        // Another one speaks for itself alone.
        let end = json!({ "device_id": phone.id });
        assert_eq!(
            other.asks("push.unregister", end).await,
            refused(403, "SCOPE_FORBIDDEN")
        );
        other.agrees(&world).await;
        let one = does(&other.client, "query", "push.status", json!({}))
            .await
            .unwrap();
        let ids: Vec<_> = (one["registrations"].as_array().unwrap().iter())
            .map(|one| &one["device_id"])
            .collect();
        assert_eq!(ids, [&json!(other.id)]);
        wait_for("what was there before", || world.notices(GOOGLE).len() == 2);
        // Only what the Space wrote down is not told again.
        a_while();

        // After a restart nobody is told the same again, and what is new comes.
        drop(up);
        let before = (world.notices(APPLE).len(), world.notices(GOOGLE).len());
        let _up = world.up(&world.config, &[]);
        a_while();
        assert_eq!(
            (world.notices(APPLE).len(), world.notices(GOOGLE).len()),
            before
        );
        world.fails("After the restart");
        wait_for("one after the restart", || {
            world.notices(APPLE).len() > before.0
        });

        // Whoever carries them learns nothing of the Space, its work or its devices.
        let space_id: String = rusqlite::Connection::open(home.join("space/sei.db"))
            .unwrap()
            .query_row("SELECT space_id FROM space_state", [], |r| r.get(0))
            .unwrap();
        for word in [
            "Pay Example",
            "Too early",
            "Work iPhone",
            "exit 7",
            "work_item",
            "card_id",
            &project,
            &phone.id,
            &other.id,
            &space_id,
            &phone.space_key,
            &phone.key.public,
        ] {
            assert_eq!(world.heard(word), 0, "the gateway read {word}");
            assert!(!world.at_gateway(word), "the gateway kept {word}");
        }
        // Nor does the Space keep what leads to a phone.
        for path in walk(&home.join("space")) {
            let kept = fs::read(&path).unwrap_or_default();
            for token in [APPLE, GOOGLE] {
                let found = (kept.windows(token.len())).any(|part| part == token.as_bytes());
                assert!(!found, "{} has the token", path.display());
            }
        }
    });
}

#[test]
fn a_phone_gets_nothing_more_once_it_may_not_or_wants_not_also_what_waits() {
    let (dir, _repo, project) = space();
    let home = dir.path();
    runtime().block_on(async {
        let world = World::new(home, &project).await;
        let up = world.up(&world.config, &[]);
        world.sei(&["mode", "afk"]);
        let mut phone = Phone::new(&world, "apns", &[]).await;
        let mut other =
            Phone::new(&world, "fcm", &["--allow", "workspace.read,gate.approve"]).await;
        phone.agrees(&world).await;
        other.agrees(&world).await;

        // With another key it is another registration, and the gateway forgets the one before.
        let first = phone.registration.clone();
        phone.key = push::new_key().unwrap();
        phone.agrees(&world).await;
        assert_ne!(phone.registration, first);
        wait_for("the end of the first", || world.heard("/v1/revoke") == 1);
        // Google cannot take it now, so it comes later, and Apple's is not held up.
        world.services.fails(GOOGLE, (503, "UNAVAILABLE"));
        world.fails("For the new key");
        wait_for("a notice for both", || {
            !world.notices(APPLE).is_empty() && !world.notices(GOOGLE).is_empty()
        });
        world.services.seen.lock().unwrap().fails.clear();
        wait_for("another try", || world.notices(GOOGLE).len() == 2);
        phone.reads(&world.notices(APPLE)[0]);

        // One without the right to see the work is told of none.
        let access = ["device", "access", &other.id, "--allow", "terminal.read"];
        world.sei(&access);
        let before = world.notices(GOOGLE).len();
        // What waits because Apple does not answer goes nowhere once the phone is shut out.
        world.services.fails(APPLE, (503, "ServiceUnavailable"));
        let tried = world.notices(APPLE).len();
        world.fails("While Apple is away");
        wait_for("a try", || world.notices(APPLE).len() > tried);
        let tried = world.notices(APPLE).len();
        world.sei(&["device", "revoke", &phone.id]);
        world.services.seen.lock().unwrap().fails.clear();
        wait_for("the gateway to forget it", || !world.at_gateway(APPLE));
        assert_eq!(world.heard("/v1/revoke"), 2);
        a_while();
        assert_eq!(world.notices(APPLE).len(), tried);
        assert_eq!(world.notices(GOOGLE).len(), before);

        // Offline not even the end of one gets out, but nothing else does either.
        world.sei(&["device", "access", &other.id, "--allow", "workspace.read"]);
        wait_for("what it missed", || world.notices(GOOGLE).len() > before);
        drop(up);
        let quiet = world.heard.lock().unwrap().len();
        let up = world.up(&world.config, &["--offline"]);
        world.fails("Offline");
        assert_eq!(
            other.asks("push.register", other.itself()).await,
            refused(403, "OFFLINE_MODE_BLOCKED")
        );
        world.sei(&["device", "mute", &other.id]);
        a_while();
        assert_eq!(world.heard.lock().unwrap().len(), quiet);
        assert!(world.at_gateway(GOOGLE));
        drop(up);
        let up = world.up(&world.config, &[]);
        wait_for("the gateway to hear of it", || !world.at_gateway(GOOGLE));
        let told = world.notices(GOOGLE).len();
        world.fails("Muted");
        a_while();
        assert_eq!(world.notices(GOOGLE).len(), told);

        // Another gateway knows none of those that the last one had, so nothing goes there.
        other.agrees(&world).await;
        drop(up);
        let quiet = world.heard.lock().unwrap().len();
        let elsewhere = world.config.replace("http://127.0.0.1", "http://localhost");
        let _up = world.up(&elsewhere, &[]);
        world.fails("Elsewhere");
        a_while();
        assert_eq!(world.heard.lock().unwrap().len(), quiet);
        let left = does(&other.client, "query", "push.status", json!({})).await;
        assert_eq!(left.unwrap()["registrations"], json!([]));
    });
}
