//! Signs which versions of Sei there are, and which were withdrawn, in a folder that is then served as
//! it is. Each of the three has a key of its own, and needs no other:
//!
//!   sign-updates release  <folder> <release.json> <key> [<public key of whoever withdraws, in hex>]
//!   sign-updates withdraw <folder> <word.json> <key>
//!   sign-updates now      <folder> <key>
//!
//! `now` says that nothing newer was signed, which is believed for three days. A key is Ed25519 in
//! PKCS #8, as `openssl genpkey -algorithm ed25519 -outform DER` writes it. `tuftool` makes the root,
//! `metadata/1.root.json`, which names the keys.
//!
//! release.json: `{ "targets": [{ "file": "sei-0.3.0-linux-x86_64", "about": { "platform":
//! "linux-x86_64", "channel": "stable", "version": "0.3.0", "launch": 1, "database": 64 } }],
//! "tried": [{ "space": "sei-0.3.0-linux-x86_64", "worker": "sei-0.2.9-linux-x86_64", "works": true,
//! "does": ["codex"], "protocol": [1, 1] }] }`. In `tried` is only what was really run together, as
//! files or as their digests. The archive of a harness says `"product": "harness"`.
//! word.json: `{ "build": "<digest>", "is": "withdrawn", "why": "it loses input", "limits": [] }`.
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tough::{
    FilesystemTransport, RepositoryLoader,
    editor::signed::SignedRole,
    key_source::{KeySource, LocalKeySource},
    schema::{Delegations, KeyHolder, Role, Root, Signed, Snapshot, Targets, Timestamp},
};
use url::Url;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

const SPEC: &str = "1.0.0";
const ALARM: &str = "withdrawals";
/// How many days a list is believed that nobody signed again.
const LISTS: i64 = 90;
const NOW: i64 = 3;

#[tokio::main(flavor = "current_thread")]
#[allow(dead_code)] // the tests call `run`
async fn main() -> Res<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    run(&args.iter().map(String::as_str).collect::<Vec<_>>()).await
}

pub async fn run(args: &[&str]) -> Res<()> {
    match args {
        ["release", at, what, key] => release(Path::new(at), Path::new(what), key, None).await,
        ["release", at, what, key, alarm] => {
            release(Path::new(at), Path::new(what), key, Some(alarm)).await
        }
        ["withdraw", at, what, key] => withdraw(Path::new(at), Path::new(what), key).await,
        ["now", at, key] => now(Path::new(at), key).await,
        _ => Err("release, withdraw or now: see the top of this program".into()),
    }
}

fn digest(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

/// As whoever looks reads it, who passes over any other way to write it.
fn hex(build: &str) -> Option<String> {
    let is = build.len() == 64 && build.bytes().all(|b| b.is_ascii_hexdigit());
    is.then(|| build.to_ascii_lowercase())
}

/// In words, for `tough` counts time with another version of the same crate.
fn after<T: std::str::FromStr<Err: std::fmt::Debug>>(days: i64) -> T {
    let at = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24 * days);
    let at = jiff::Timestamp::from_second(at.as_second()).expect("a time of this century");
    at.to_string().parse().expect("a time is a time")
}

/// The latest of what is called so, and the number that comes after it.
fn latest(at: &Path, name: &str) -> Res<(Option<PathBuf>, u64)> {
    let mut last = (None, 0);
    for file in fs::read_dir(at.join("metadata"))? {
        let path = file?.path();
        let is = path.file_name().and_then(|is| is.to_str()).unwrap_or("");
        let number = is.strip_suffix(&format!(".{name}.json"));
        if let Some(number) = number.and_then(|is| is.parse().ok())
            && number > last.1
        {
            last = (Some(path), number);
        }
    }
    Ok((last.0, last.1 + 1))
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Res<T> {
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?)
}

fn root(at: &Path) -> Res<Root> {
    let last = latest(at, "root")?.0.ok_or("there is no root yet")?;
    Ok(read::<Signed<Root>>(&last)?.signed)
}

/// The list to go on with, which nobody signed yet.
fn list(at: &Path, name: &str) -> Res<Targets> {
    let (last, number) = latest(at, name)?;
    let number = number.try_into()?;
    let mut list = match last {
        Some(last) => read::<Signed<Targets>>(&last)?.signed,
        None => Targets::new(SPEC.into(), number, after(LISTS)),
    };
    (list.version, list.expires) = (number, after(LISTS));
    Ok(list)
}

async fn sign<T: Role + Serialize>(
    role: T,
    holder: &KeyHolder,
    key: &str,
    at: &Path,
) -> Res<SignedRole<T>> {
    let keys: [Box<dyn KeySource>; 1] = [Box::new(LocalKeySource { path: key.into() })];
    let signed =
        SignedRole::new(role, holder, &keys, &aws_lc_rs::rand::SystemRandom::new()).await?;
    signed.write(at.join("metadata"), true).await?;
    Ok(signed)
}

fn add(list: &mut Targets, name: &str, bytes: &[u8], about: &Value) -> Res<()> {
    let target = json!({ "length": bytes.len(), "hashes": { "sha256": digest(bytes) },
        "custom": about });
    list.add_target(
        tough::TargetName::new(name)?,
        serde_json::from_value(target)?,
    );
    Ok(())
}

async fn release(at: &Path, what: &Path, key: &str, alarm: Option<&str>) -> Res<()> {
    let said: Value = read(what)?;
    let beside = what.parent().unwrap_or(Path::new(""));
    let mut tried = said["tried"].as_array().cloned().unwrap_or_default();
    for pair in &mut tried {
        for side in ["space", "worker"] {
            let is = pair[side].as_str().ok_or("who was tried with whom?")?;
            pair[side] = match hex(is) {
                Some(build) => build,
                None => digest(&fs::read(beside.join(is))?),
            }
            .into();
        }
        if !pair["works"].is_boolean() || !pair["protocol"].is_array() {
            return Err(format!("what came of it? {pair}").into());
        }
    }
    let mut list = list(at, "targets")?;
    if let Some(alarm) = alarm {
        let public = json!({ "keytype": "ed25519", "scheme": "ed25519",
            "keyval": { "public": alarm } });
        let id = serde_json::from_value::<tough::schema::key::Key>(public.clone())?.key_id()?;
        let id = serde_json::to_value(id)?;
        let id = id.as_str().unwrap_or_default();
        list.delegations = Some(serde_json::from_value(json!({ "keys": { id: public },
            "roles": [{ "name": ALARM, "keyids": [id], "threshold": 1,
                "paths": [format!("{ALARM}/*")], "terminating": true }] }))?);
    }
    let named = list.delegations.iter().flat_map(|is| &is.roles);
    if !named.into_iter().any(|role| role.name == ALARM) {
        return Err("nobody could withdraw it: name the public key for that".into());
    }
    fs::create_dir_all(at.join("targets"))?;
    for target in said["targets"].as_array().into_iter().flatten() {
        let file = target["file"].as_str().ok_or("which file?")?;
        let name = Path::new(file).file_name().and_then(|name| name.to_str());
        let name = name.ok_or("a file has a name")?;
        let bytes = fs::read(beside.join(file)).map_err(|e| format!("{file}: {e}"))?;
        let (build, mut about) = (digest(&bytes), target["about"].clone());
        let needs = match about["product"].as_str() {
            Some("harness") => &["platform", "channel", "version", "harness", "program"][..],
            _ => &["platform", "channel", "version", "launch", "database"],
        };
        // Whoever looks passes over what it does not understand, without a word.
        if let Some(missing) = needs.iter().find(|need| about[**need].is_null()) {
            return Err(format!("{file}: `about` says no `{missing}`").into());
        }
        if about["product"].is_null() {
            about["product"] = "sei".into();
        }
        if !["sei", "harness"]
            .map(Value::from)
            .contains(&about["product"])
        {
            return Err(format!("{file}: what product is that? {}", about["product"]).into());
        }
        if about["product"] == "sei" {
            let of_it: Vec<_> = (tried.iter())
                .filter(|pair| pair["space"] == build || pair["worker"] == build)
                .collect();
            about["works_with"] = json!({ "format": 1, "pairs": of_it });
        }
        add(&mut list, name, &bytes, &about)?;
        if about["url"].is_null() {
            fs::write(at.join(format!("targets/{build}.{name}")), bytes)?;
        }
    }
    sign(list, &KeyHolder::Root(root(at)?), key, at).await?;
    Ok(())
}

async fn withdraw(at: &Path, what: &Path, key: &str) -> Res<()> {
    let mut word: Value = read(what)?;
    let build = word["build"].as_str().and_then(hex);
    if build.is_none() || ![json!("withdrawn"), json!("cleared")].contains(&word["is"]) {
        return Err("which build, and is it withdrawn or cleared?".into());
    }
    let limits = word.get("limits");
    if limits.is_some_and(|limits| !sei_control::keeps_to(limits)) {
        return Err("no Space keeps to one of these limits".into());
    }
    word["build"] = build.into();
    let mut list = list(at, ALARM)?;
    let numbers = list
        .targets
        .values()
        .filter_map(|word| word.custom.get("number")?.as_u64());
    let number = numbers.max().unwrap_or(0) + 1;
    word["number"] = number.into();
    if word["product"].is_null() {
        word["product"] = "sei".into();
    }
    if !["sei", "harness"]
        .map(Value::from)
        .contains(&word["product"])
    {
        return Err("it is of the product `sei` or `harness`".into());
    }
    add(&mut list, &format!("{ALARM}/{number}"), b"{}", &word)?;
    let holder = KeyHolder::Delegations(may_withdraw(at)?);
    let named = tough::schema::DelegatedTargets {
        name: ALARM.into(),
        targets: list,
    };
    sign(named, &holder, key, at).await?;
    Ok(())
}

fn may_withdraw(at: &Path) -> Res<Delegations> {
    let last = latest(at, "targets")?.0.ok_or("nothing was released yet")?;
    let list = read::<Signed<Targets>>(&last)?.signed;
    Ok(list.delegations.ok_or("nobody may withdraw anything")?)
}

async fn now(at: &Path, key: &str) -> Res<()> {
    let holder = KeyHolder::Root(root(at)?);
    let next = |name: &str| latest(at, name).map(|(_, number)| number);
    let mut snapshot = Snapshot::new(SPEC.into(), next("snapshot")?.try_into()?, after(NOW));
    for name in ["targets", ALARM] {
        let is = json!({ "version": next(name)? - 1 });
        let is = serde_json::from_value(is).map_err(|_| format!("sign {name} first"))?;
        snapshot.meta.insert(format!("{name}.json"), is);
    }
    let number = snapshot.version;
    let snapshot = sign(snapshot, &holder, key, at).await?;
    let mut time = Timestamp::new(SPEC.into(), number, after(NOW));
    let is = json!({ "version": number, "length": snapshot.length(),
        "hashes": { "sha256": data_encoding::HEXLOWER.encode(snapshot.sha256()) } });
    time.meta
        .insert("snapshot.json".into(), serde_json::from_value(is)?);
    sign(time, &holder, key, at).await?;
    // Whether anybody would believe it.
    let folder = |name: &str| {
        Url::from_directory_path(at.canonicalize()?.join(name))
            .map_err(|()| std::io::Error::other("a folder that no address names"))
    };
    let first = fs::read(at.join("metadata/1.root.json"))?;
    RepositoryLoader::new(&first, folder("metadata")?, folder("targets")?)
        .transport(FilesystemTransport)
        .load()
        .await
        .map_err(|e| format!("do not serve this: {e}"))?;
    Ok(())
}
