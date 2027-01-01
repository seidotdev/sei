//! Whoever releases Sei, in the tests: it signs what it says, and has a place where that is.
use data_encoding::HEXLOWER;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Seek, SeekFrom, Write},
    net::TcpListener,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

pub fn sha(bytes: &[u8]) -> String {
    HEXLOWER.encode(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

/// As it is signed: the names in order, and nothing between.
pub fn canonical(value: &Value) -> String {
    match value {
        Value::Object(all) => {
            let all: BTreeMap<_, _> = all.iter().collect();
            let all = all.iter().map(|(k, v)| format!("\"{k}\":{}", canonical(v)));
            format!("{{{}}}", all.collect::<Vec<_>>().join(","))
        }
        Value::Array(all) => {
            format!(
                "[{}]",
                all.iter().map(canonical).collect::<Vec<_>>().join(",")
            )
        }
        // Nothing else is escaped, not even what no screen shows.
        Value::String(text) => {
            format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
        }
        other => other.to_string(),
    }
}

/// And how it is kept in a file.
pub struct Key(Ed25519KeyPair, pub Vec<u8>);

impl Key {
    pub fn new() -> Self {
        let made = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let is = Ed25519KeyPair::from_pkcs8(made.as_ref()).unwrap();
        Self(is, made.as_ref().into())
    }

    pub fn public(&self) -> Value {
        let public = HEXLOWER.encode(self.0.public_key().as_ref());
        json!({ "keytype": "ed25519", "scheme": "ed25519", "keyval": { "public": public } })
    }

    pub fn id(&self) -> String {
        sha(canonical(&self.public()).as_bytes())
    }

    pub fn signs(&self, signed: &Value) -> Vec<u8> {
        let sig = HEXLOWER.encode(self.0.sign(canonical(signed).as_bytes()).as_ref());
        let sig = json!([{ "keyid": self.id(), "sig": sig }]);
        json!({ "signed": signed, "signatures": sig })
            .to_string()
            .into()
    }
}

pub fn in_hours(hours: i64) -> String {
    let at = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(hours);
    at.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Whoever releases Sei, and the place where that is.
pub struct Maker {
    pub dir: tempfile::TempDir,
    pub home: Key,
    pub release: Key,
    pub machine: Key,
    pub alarm: Key,
    pub number: std::cell::Cell<u64>,
    pub said: Arc<Mutex<Said>>,
    pub url: String,
}

/// What was asked for, and what the place does with it.
#[derive(Default)]
pub struct Said {
    pub asked: Vec<String>,
    /// After so many bytes of a program it breaks off.
    pub breaks: Option<usize>,
    /// It sends whoever asks to another place.
    pub elsewhere: bool,
    /// It takes its time before it sends a program.
    pub slow: bool,
}

pub struct Target {
    pub name: String,
    pub bytes: Vec<u8>,
    pub custom: Value,
}

pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

pub fn release(version: &str, bytes: &[u8], more: Value) -> Target {
    let mut custom = json!({ "product": "sei", "platform": platform(), "channel": "stable",
        "version": version, "launch": 1, "database": 9999 });
    custom
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    Target {
        name: format!("sei-{version}-{}", platform()),
        bytes: bytes.into(),
        custom,
    }
}

pub fn word(number: u64, build: &str, is: &str, limits: Value) -> Target {
    let custom = json!({ "product": "sei", "platform": platform(), "build": build, "number": number,
        "is": is, "why": "it loses\u{1b}[31m things", "limits": limits });
    Target {
        name: format!("withdrawals/{number}"),
        bytes: b"{}".into(),
        custom,
    }
}

impl Maker {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/sei/", listener.local_addr().unwrap());
        let said = Arc::<Mutex<Said>>::default();
        let (all, at) = (said.clone(), dir.path().to_owned());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (all, at) = (all.clone(), at.clone());
                std::thread::spawn(move || {
                    let _ = answer(stream.unwrap(), &at, &all);
                });
            }
        });
        let new = Self {
            dir,
            home: Key::new(),
            release: Key::new(),
            machine: Key::new(),
            alarm: Key::new(),
            number: 0.into(),
            said,
            url,
        };
        for folder in ["metadata", "targets"] {
            fs::create_dir(new.dir.path().join(folder)).unwrap();
        }
        let role = |key: &Key| json!({ "keyids": [key.id()], "threshold": 1 });
        let keys: BTreeMap<_, _> = [&new.home, &new.release, &new.machine]
            .map(|key| (key.id(), key.public()))
            .into();
        let root = json!({ "_type": "root", "spec_version": "1.0.0", "consistent_snapshot": true,
            "version": 1, "expires": in_hours(999), "keys": keys, "roles": { "root": role(&new.home),
            "targets": role(&new.release), "snapshot": role(&new.machine),
            "timestamp": role(&new.machine) } });
        new.put("metadata/1.root.json", &new.home.signs(&root));
        new
    }

    pub fn put(&self, name: &str, bytes: &[u8]) {
        fs::write(self.dir.path().join(name), bytes).unwrap();
    }

    pub fn targets(&self, all: &[Target]) -> Value {
        let mut is = json!({});
        for target in all {
            let sum = sha(&target.bytes);
            if !target.name.contains('/') {
                self.put(&format!("targets/{sum}.{}", target.name), &target.bytes);
            }
            is[&target.name] = json!({ "length": target.bytes.len(), "hashes": { "sha256": sum },
                "custom": target.custom });
        }
        is
    }

    /// Say all this from now on, and for so many hours.
    pub fn says_for(&self, hours: i64, releases: &[Target], words: &[Target]) {
        let n = self.number.get() + 1;
        self.number.set(n);
        let role = |is: &str, expires: String| json!({ "_type": is, "spec_version": "1.0.0", "version": n, "expires": expires });
        let mut words_ = role("targets", in_hours(99));
        words_["targets"] = self.targets(words);
        self.put(
            &format!("metadata/{n}.withdrawals.json"),
            &self.alarm.signs(&words_),
        );
        let mut top = role("targets", in_hours(99));
        top["targets"] = self.targets(releases);
        top["delegations"] = json!({ "keys": { self.alarm.id(): self.alarm.public() }, "roles": [{
            "name": "withdrawals", "keyids": [self.alarm.id()], "threshold": 1,
            "paths": ["withdrawals/*"], "terminating": true }] });
        self.put(
            &format!("metadata/{n}.targets.json"),
            &self.release.signs(&top),
        );
        let mut snapshot = role("snapshot", in_hours(99));
        snapshot["meta"] =
            json!({ "targets.json": { "version": n }, "withdrawals.json": { "version": n } });
        let snapshot = self.machine.signs(&snapshot);
        self.put(&format!("metadata/{n}.snapshot.json"), &snapshot);
        let mut time = role("timestamp", in_hours(hours));
        time["meta"] = json!({ "snapshot.json": { "version": n, "length": snapshot.len(),
            "hashes": { "sha256": sha(&snapshot) } } });
        self.put("metadata/timestamp.json", &self.machine.signs(&time));
    }

    pub fn says(&self, releases: &[Target], words: &[Target]) {
        self.says_for(9, releases, words);
    }

    pub fn is(&self) -> std::sync::MutexGuard<'_, Said> {
        self.said.lock().unwrap()
    }

    /// How often a program was asked for, whichever.
    pub fn gets(&self) -> usize {
        let is = self.is();
        is.asked
            .iter()
            .filter(|head| head.contains("/targets/"))
            .count()
    }
}

pub fn answer(mut to: std::net::TcpStream, at: &Path, all: &Mutex<Said>) -> std::io::Result<()> {
    let (mut head, mut some) = (Vec::new(), [0; 1024]);
    while !head.ends_with(b"\r\n\r\n") {
        match to.read(&mut some)? {
            0 => return Ok(()),
            n => head.extend_from_slice(&some[..n]),
        }
    }
    let head = String::from_utf8(head).unwrap();
    let (elsewhere, breaks, slow) = {
        let mut is = all.lock().unwrap();
        is.asked.push(head.clone());
        (is.elsewhere, is.breaks, is.slow)
    };
    if elsewhere {
        return to
            .write_all(b"HTTP/1.1 302 Found\r\nlocation: /sei/other\r\ncontent-length: 0\r\n\r\n");
    }
    let path = head.split(' ').nth(1).unwrap();
    let file = path.strip_prefix("/sei/").map(|path| at.join(path));
    let Some(mut file) = file.and_then(|file| fs::File::open(file).ok()) else {
        return to.write_all(b"HTTP/1.1 404 No\r\ncontent-length: 0\r\n\r\n");
    };
    let size = file.metadata()?.len();
    let range = head.split("range: bytes=").nth(1);
    let from: u64 = range.map_or(0, |range| range.split('-').next().unwrap().parse().unwrap());
    file.seek(SeekFrom::Start(from))?;
    if slow && path.contains("/targets/") {
        std::thread::sleep(Duration::from_secs(2));
    }
    let status = if range.is_some() {
        "206 Part"
    } else {
        "200 OK"
    };
    write!(
        to,
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\n\r\n",
        size - from
    )?;
    let most = breaks.filter(|_| path.contains("/targets/"));
    std::io::copy(&mut file.take(most.map_or(u64::MAX, |n| n as u64)), &mut to)?;
    Ok(())
}
