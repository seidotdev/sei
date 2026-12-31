//! The vendor CLIs on this machine: what is installed, and changing that only when asked.
use sei_types::{
    error::{ErrorCode, SeiError},
    store::Choice,
};
use sei_worker::harness::{
    UNCONTAINED,
    installer::{self, Harness, NATIVE},
    registry::{self, Engine},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

/// The Space's `config.toml`. The user writes it; Sei only reads it, at start. A key Sei does
/// not know stops the start, so a misspelled restriction is never silently ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Never use the public network: no installs, updates or version checks.
    pub offline: bool,
    /// The IANA zone days are counted in, such as `Europe/Paris`; this machine's by default.
    pub time_zone: Option<String>,
    /// Start a new native session once a turn ends with this many tokens in the model's context,
    /// such as where its price goes up.
    pub context_limit_tokens: Option<u32>,
    /// Archive the history of a Task's Session this long after its last run, 30 days by default.
    pub archive_after_days: Option<std::num::NonZeroU32>,
    /// How long and how often a model may work on one turn before Sei ends it.
    pub turn_limits: sei_worker::harness::TurnLimits,
    /// Send nothing more on a day whose turns cost this much, by what the harnesses estimate.
    /// Turns that a plan pays for do not count, and are not held back.
    pub api_usd_per_day: Option<sei_types::policy::SpendingLimit>,
    /// Where paired devices can connect: at port 7345 of every address of this machine unless one
    /// of them is named here. Nobody else gets in, and nothing is open as long as no device is
    /// paired or invited.
    pub listen: Option<std::net::SocketAddr>,
    /// From an earlier version. It does nothing now, and stops nothing.
    pub host_names: Vec<String>,
    /// The same.
    pub web_origins: Vec<String>,
    /// Where services tell what happened, apart from everything else. It speaks plain HTTP, so
    /// something in front of it has to have the public address and its certificate.
    pub webhooks: Option<std::net::SocketAddr>,
    /// Give that a public address with Tailscale Funnel, on this port of it.
    pub funnel: Option<u16>,
    pub relay: Option<Relay>,
    pub push: Option<Push>,
    /// Credentials that only the daemon ever has. Harnesses ask it to make their requests.
    pub credentials: Vec<sei_proxy::Credential>,
    pub sandbox: Sandboxes,
    pub review: Reviewers,
    pub feed: Feed,
    pub accounts: Accounts,
    pub observe: Observe,
}

/// Your own monitoring. Nothing is sent or shown unless one of these is set, and never what
/// somebody wrote.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Observe {
    /// An OpenTelemetry collector that takes traces over HTTP, such as `127.0.0.1:4318`.
    pub otlp: Option<std::net::SocketAddr>,
    /// Show counters here for Prometheus, at `/metrics`.
    pub metrics: Option<std::net::SocketAddr>,
}

/// Who pays for models.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Accounts {
    /// How many percent of a plan are left for you: nothing that starts by itself uses them.
    pub keep_percent: u8,
}

impl Default for Accounts {
    fn default() -> Self {
        Self { keep_percent: 20 }
    }
}

/// Who looks at work that others did, where a review is asked for.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Reviewers {
    /// These and nobody else, in this order: `codex` or `claude:opus`. What they are shown goes to
    /// their vendor.
    #[serde(deserialize_with = "reviewers")]
    pub by: Vec<Choice>,
    /// Rather have no review than one by a model of the same vendor.
    pub other_vendor_only: bool,
}

/// How much waits for a person before Sei goes easy on them.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Feed {
    /// Once this many minutes of work wait for a person, no Task starts any more that nobody
    /// started by hand.
    pub most_minutes: std::num::NonZeroU32,
    /// Runs of one Bot's Tasks at a time, for those that no person starts. A harness was seen to
    /// take up to 333 MB, so four of them take a tenth of 16 GB.
    pub most_per_bot: std::num::NonZeroU32,
    /// Let this model guess what you would answer, only to compare it: `claude:haiku`.
    #[serde(deserialize_with = "one")]
    pub guess: Option<Choice>,
}

impl Default for Feed {
    fn default() -> Self {
        Self {
            most_minutes: const { std::num::NonZeroU32::new(120).unwrap() },
            most_per_bot: const { std::num::NonZeroU32::new(4).unwrap() },
            guess: None,
        }
    }
}

impl Feed {
    pub fn most(&self) -> sei_types::store::Most {
        sei_types::store::Most {
            minutes: self.most_minutes.get(),
            per_bot: self.most_per_bot.get(),
        }
    }
}

fn one<'a, D: serde::Deserializer<'a>>(from: D) -> Result<Option<Choice>, D::Error> {
    let named = String::deserialize(from)?;
    crate::daemon::reviewer(&named)
        .map(Some)
        .map_err(|e| serde::de::Error::custom(e.message))
}

fn reviewers<'a, D: serde::Deserializer<'a>>(from: D) -> Result<Vec<Choice>, D::Error> {
    let named = Vec::<String>::deserialize(from)?;
    let named = named.iter().map(|named| crate::daemon::reviewer(named));
    let all: Result<_, _> = named.collect();
    all.map_err(|e| serde::de::Error::custom(format!("review: {}", e.message)))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sandboxes {
    /// Folders that all sandboxes can read as well. Commands in their `bin` are found by name.
    pub read: Vec<PathBuf>,
}

/// The relay that the Space waits at instead of the official one. An address of an earlier version,
/// which starts with `wss://`, counts as none.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relay {
    /// Where this daemon connects to, such as `https://relay.internal.example.com:8443`.
    pub endpoint: String,
    /// Where devices connect to, if that is another address.
    pub public_endpoint: Option<String>,
}

/// Who brings notices to phones that are asleep. Nobody does unless one is named: there is no
/// public one that would be used by itself.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Push {
    /// The address of a `sei-push`, such as `https://push.example.com`.
    pub gateway: url::Url,
}

impl Config {
    pub fn read(home: &Path) -> io::Result<Self> {
        let path = home.join("config.toml");
        let text = match fs::read_to_string(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            text => text?,
        };
        let invalid = |what: &str| {
            let message = format!("{}: {what}", path.display());
            io::Error::new(io::ErrorKind::InvalidData, message)
        };
        let mut config: Self = toml::from_str(&text).map_err(|e| invalid(e.message()))?;
        if let Some(zone) = &config.time_zone
            && jiff::tz::TimeZone::get(zone).is_err()
        {
            return Err(invalid(&format!("time_zone: {zone} is not an IANA zone")));
        }
        let public = |at: Option<std::net::SocketAddr>| {
            at.is_some_and(|at| !at.ip().is_unspecified() && !sei_link::peer::private(at.ip()))
        };
        if public(config.listen) {
            return Err(invalid(
                "listen: that address is public; use a private one, and a relay for the rest",
            ));
        }
        if public(config.webhooks) || config.webhooks.is_some_and(|at| at.ip().is_unspecified()) {
            return Err(invalid(
                "webhooks: use a private address, and something in front of it that speaks HTTPS",
            ));
        }
        // Neither is encrypted, and there is no sign-in.
        let unfit = |at: Option<std::net::SocketAddr>| {
            public(at) || at.is_some_and(|at| at.ip().is_unspecified())
        };
        if unfit(config.observe.otlp) || unfit(config.observe.metrics) {
            return Err(invalid(
                "observe: use an address of this machine or of your private network",
            ));
        }
        if let Some(port) = config.funnel {
            if config.webhooks.is_none() {
                return Err(invalid(
                    "funnel: set webhooks as well; nothing else gets a public address",
                ));
            }
            if ![443, 8443, 10000].contains(&port) {
                return Err(invalid(
                    "funnel: Tailscale offers the ports 443, 8443 and 10000",
                ));
            }
        }
        for url in (config.relay.iter())
            .flat_map(|r| std::iter::once(&r.endpoint).chain(&r.public_endpoint))
        {
            let whole = url::Url::parse(url).is_ok_and(|url| {
                matches!(url.scheme(), "https" | "http" | "wss" | "ws") && url.has_host()
            });
            if !whole {
                return Err(invalid(
                    "relay: an endpoint is a whole address, such as https://relay.example.com",
                ));
            }
        }
        if let Some(Push { gateway }) = &config.push {
            // Tests have theirs on this machine. A release has no such door.
            let plain = cfg!(debug_assertions) && gateway.scheme() == "http";
            let bare = gateway.query().is_none() && gateway.fragment().is_none();
            if !(gateway.scheme() == "https" || plain) || !bare || !gateway.username().is_empty() {
                return Err(invalid(
                    "push: gateway is an address that starts with https://",
                ));
            }
        }
        for (i, credential) in config.credentials.iter().enumerate() {
            let named = |why: &str| invalid(&format!("credentials: {}: {why}", credential.name));
            (credential.check(cfg!(debug_assertions))).map_err(named)?;
            let before = &config.credentials[..i];
            if before.iter().any(|c| c.name == credential.name) {
                return Err(named("there are two of that name"));
            }
        }
        for dir in &mut config.sandbox.read {
            let real = sei_worker::sandbox::readable(std::env::home_dir().as_deref(), home, dir);
            *dir = real.map_err(|e| invalid(&format!("sandbox: read: {e}")))?;
        }
        // What a harness puts in front of every conversation would fill less than this.
        if config
            .context_limit_tokens
            .is_some_and(|limit| limit < 50_000)
        {
            return Err(invalid("context_limit_tokens: at least 50000 are needed"));
        }
        Ok(config)
    }
}

/// A file's identity: a changed CLI is asked for its version again.
type Stamp = (u64, u64, i64, i64);

#[cfg(unix)]
fn stamp(m: &fs::Metadata) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    (m.ino(), m.size(), m.mtime(), m.mtime_nsec())
}

#[cfg(windows)]
fn stamp(m: &fs::Metadata) -> Stamp {
    use std::os::windows::fs::MetadataExt;
    let changed = m.last_write_time() as i64;
    (m.creation_time(), m.file_size(), changed, 0)
}

pub struct Providers {
    home: PathBuf,
    offline: Arc<AtomicBool>,
    versions: Mutex<HashMap<PathBuf, (Stamp, String)>>,
    /// One install or update at a time.
    changing: tokio::sync::Mutex<()>,
}

/// Machine state, kept apart from the user's `config.toml`.
const STATE: &str = "state.json";
/// The public list of ACP engines as last looked up, so it can be read offline.
const REGISTRY: &str = "acp-registry.json";

fn refuse(code: ErrorCode, message: impl Into<String>) -> SeiError {
    SeiError {
        code,
        message: message.into(),
        retryable: false,
        details: None,
    }
}

impl Providers {
    pub fn new(home: PathBuf, offline: Arc<AtomicBool>) -> Self {
        Self {
            home,
            offline,
            versions: Mutex::default(),
            changing: tokio::sync::Mutex::default(),
        }
    }

    pub fn offline(&self) -> bool {
        self.offline.load(Ordering::Relaxed)
    }

    /// Until this daemon stops; nothing puts it back online by itself.
    pub fn go_offline(&self) {
        self.offline.store(true, Ordering::Relaxed);
    }

    fn online(&self) -> Result<(), SeiError> {
        if self.offline() {
            return Err(refuse(
                ErrorCode::OfflineModeBlocked,
                "this Space is offline, so Sei does not download or look up versions",
            ));
        }
        Ok(())
    }

    fn state(&self) -> Map<String, Value> {
        fs::read(self.home.join(STATE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Remember that Sei had the vendor's installer put this CLI here. Best effort: losing it
    /// only makes the CLI count as the user's own.
    fn record(&self, name: &str, path: &Path) {
        let mut state = self.state();
        let installs = state.entry("installs").or_insert_with(|| json!({}));
        installs[name] = json!({ "path": path });
        let _ = self.replace(STATE, &Value::Object(state));
    }

    fn replace(&self, name: &str, value: &Value) -> io::Result<()> {
        let staged = self.home.join(format!("{name}.{}", std::process::id()));
        fs::write(&staged, value.to_string())?;
        fs::rename(&staged, self.home.join(name))
    }

    /// The ACP engines known here; none until the user first asks for updates.
    fn engines(&self) -> Vec<Engine> {
        let file = fs::read(self.home.join(REGISTRY)).ok();
        file.and_then(|file| serde_json::from_slice(&file).ok())
            .unwrap_or_default()
    }

    /// Why `name` gets no work although it is a known engine.
    pub fn uncontained(&self, name: &str) -> Option<String> {
        let mut engines = self.engines().into_iter();
        let engine = engines.find(|engine| engine.name == name)?;
        Some(format!("{}: {UNCONTAINED}", engine.title))
    }

    fn view(&self, harness: &Harness, found: Option<installer::Found>) -> Value {
        let Some(found) = found else {
            return json!({ "name": harness.name, "installed": false,
                "installer": harness.installer });
        };
        let by_sei = self
            .state()
            .get("installs")
            .and_then(|i| i[harness.name]["path"].as_str().map(PathBuf::from))
            == Some(found.path.clone());
        let mut view = json!({ "name": harness.name, "installed": true,
            "installed_by": if by_sei { "sei" } else { "user" } });
        if let (Value::Object(view), Ok(Value::Object(found))) =
            (&mut view, serde_json::to_value(found))
        {
            view.extend(found);
        }
        view
    }

    /// Every native harness. `latest` also asks the vendors' registry for the newest versions.
    pub async fn list(&self, latest: bool) -> Result<Value, SeiError> {
        if latest {
            self.online()?;
        }
        let mut views = Vec::new();
        for harness in &NATIVE {
            let mut view = self.view(harness, harness.find().await);
            if latest {
                match harness.latest().await {
                    Ok(version) => view["latest_version"] = json!(version),
                    Err(e) => view["latest_version_error"] = json!(e.message),
                }
            }
            views.push(view);
        }
        if let Some(path) = installer::opencode() {
            views.push(
                json!({ "name": "opencode", "installed": true, "installed_by": "user",
                "path": path, "installed_version": null, "signed_in": null, "unusable": null,
                "runs_only_in": "sandbox" }),
            );
        }
        let mut listed = json!({ "offline": self.offline(), "providers": views });
        if latest {
            let looked_up = registry::fetch().await.and_then(|engines| {
                self.replace(REGISTRY, &json!(engines))
                    .map_err(|e| refuse(ErrorCode::Internal, e.to_string()))
            });
            if let Err(e) = looked_up {
                listed["acp_engines_error"] = json!(e.message);
            }
        }
        let mut engines = self.engines();
        engines.retain(|engine| engine.name != "opencode");
        if !engines.is_empty() {
            listed["acp_engines"] = json!({ "unusable": UNCONTAINED, "engines": engines });
        }
        Ok(listed)
    }

    /// Install through the vendor's own installer. One that is already here is reported as it
    /// is, offline too, and never touched.
    pub async fn install(&self, name: &str) -> Result<Value, SeiError> {
        let harness = installer::named(name)?;
        let _one = self.changing.lock().await;
        if let Some(found) = harness.find().await {
            let mut view = self.view(harness, Some(found));
            view["changed"] = json!(false);
            return Ok(view);
        }
        self.online()?;
        let scratch = sei_os::fs::below(&self.home, crate::daemon::TMP)
            .map_err(|e| refuse(ErrorCode::Internal, e.to_string()))?
            .join(ulid::Ulid::generate().to_string());
        let made = fs::create_dir(&scratch);
        let installed = match made {
            Ok(()) => harness.install(&scratch).await,
            Err(e) => Err(refuse(ErrorCode::Internal, e.to_string())),
        };
        let _ = fs::remove_dir_all(&scratch);
        let found = installed?;
        self.record(harness.name, &found.path);
        let mut view = self.view(harness, Some(found));
        view["changed"] = json!(true);
        Ok(view)
    }

    pub async fn update(&self, name: &str) -> Result<Value, SeiError> {
        let harness = installer::named(name)?;
        self.online()?;
        let _one = self.changing.lock().await;
        let before = harness.find().await.and_then(|f| f.installed_version);
        let found = harness.update().await?;
        let mut view = self.view(harness, Some(found));
        view["changed"] = json!(view["installed_version"] != json!(before));
        view["previous_version"] = json!(before);
        Ok(view)
    }

    /// The OpenCode to start in a sandbox, which is where its version is checked.
    pub fn opencode(&self, told: Option<&String>) -> Result<PathBuf, SeiError> {
        (told.map(PathBuf::from).or_else(installer::opencode)).ok_or_else(|| {
            refuse(
                ErrorCode::ProviderPreflightFailed,
                "opencode is not installed; Sei does not install it",
            )
        })
    }

    /// The CLI to run `name`'s work with, or why there is none. Asked before a request changes
    /// anything, so a missing or unsuitable CLI leaves Sessions and their bindings as they were.
    pub async fn ready(&self, name: &str, told: Option<&String>) -> Result<PathBuf, SeiError> {
        Ok(self.checked(name, told).await?.0)
    }

    /// [`Self::ready`], with the version the CLI reports.
    pub async fn checked(
        &self,
        name: &str,
        told: Option<&String>,
    ) -> Result<(PathBuf, String), SeiError> {
        let harness = installer::named(name)?;
        let unready = |why: String| refuse(ErrorCode::ProviderPreflightFailed, why);
        if let Some(why) = harness.barred() {
            return Err(unready(why));
        }
        let path = match told {
            Some(path) => path.into(),
            None => harness.path().ok_or_else(|| {
                unready(format!(
                    "{name} is not installed; add it with `sei provider install {name}`"
                ))
            })?,
        };
        installer::check_program(&path).map_err(|why| unready(why.into()))?;
        let stamp = fs::metadata(&path)
            .map(|m| stamp(&m))
            .map_err(|e| unready(format!("{}: {e}", path.display())))?;
        let known = self.versions.lock().unwrap().get(&path).cloned();
        let version = match known {
            Some((at, version)) if at == stamp => version,
            _ => {
                let version = installer::version(&path)
                    .await
                    .map_err(|why| unready(format!("{}: {why}", path.display())))?;
                self.versions
                    .lock()
                    .unwrap()
                    .insert(path.clone(), (stamp, version.clone()));
                version
            }
        };
        match harness.refuses(&version) {
            Some(why) => Err(unready(why)),
            None => Ok((path, version)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_without_encryption_or_a_sign_in_gets_a_public_address() {
        let dir = tempfile::tempdir().unwrap();
        let read = |text: &str| {
            fs::write(dir.path().join("config.toml"), text).unwrap();
            Config::read(dir.path()).map(drop)
        };
        for key in ["listen", "webhooks", "observe.otlp", "observe.metrics"] {
            for (at, fits) in [
                ("127.0.0.1:4318", true),
                ("192.168.1.2:4318", true),
                ("100.64.0.9:4318", true),
                ("[::1]:4318", true),
                ("8.8.8.8:4318", false),
                ("[2001:4860:4860::8888]:4318", false),
                // Devices sign in, so only they may come in by any address.
                ("0.0.0.0:4318", key == "listen"),
            ] {
                let read = read(&format!("{key} = \"{at}\"\n"));
                assert_eq!(read.is_ok(), fits, "{key} {at}: {read:?}");
            }
        }
    }

    /// A Space that ran before an upgrade also runs after it.
    #[test]
    fn relay_settings_of_an_earlier_version_stop_nothing_and_a_wrong_one_does() {
        let dir = tempfile::tempdir().unwrap();
        for (text, fits) in [
            ("host_names = [\"mac\"]\nweb_origins = [\"*\"]\n", true),
            ("[relay]\nendpoint = \"wss://relay.example\"\n", true),
            ("[relay]\nendpoint = \"https://relay.example\"\n", true),
            ("[relay]\nendpoint = \"relay.example\"\n", false),
            ("[relay]\nendpoint = \"https://\"\n", false),
        ] {
            fs::write(dir.path().join("config.toml"), text).unwrap();
            assert_eq!(Config::read(dir.path()).is_ok(), fits, "{text}");
        }
    }
}
