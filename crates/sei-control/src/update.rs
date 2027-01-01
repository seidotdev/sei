//! What the makers of Sei have signed about its versions: which ones there are, which were withdrawn,
//! and what a withdrawn one must not begin any more. And what this Space has chosen to do about it.
//! Nothing in here asks for anything on a network, or runs what it finds.
use bytes::Bytes;
use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, io,
    path::Path,
};
use tough::{RepositoryLoader, Transport};
use url::Url;

const PRODUCT: &str = "sei";
/// What a vendor made, as one archive, of which the makers of Sei signed that it may be used.
const HARNESS: &str = "harness";
const FILE: &str = "updates.json";
/// What was said against versions, once more: it has to count also when the file above cannot be read.
const AGAINST: &str = "withdrawn.json";
/// Whoever may only withdraw, and not release.
const ALARM: &str = "withdrawals";
/// No program is larger. More is not even begun.
const LARGEST: u64 = 1 << 30;
const LONGEST_TEXT: usize = 300;

/// What this program was built for, such as `linux-x86_64`.
pub(crate) fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// `1.2.3`, or `1.2.3-preview.4`, which comes before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Version(u64, u64, u64, u64);

impl Version {
    pub fn read(text: &str) -> Option<Self> {
        let number = |text: &str| {
            let plain = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
            plain.then(|| text.parse().ok()).flatten()
        };
        let (main, preview) = match text.split_once('-') {
            Some((main, rest)) => (main, number(rest.strip_prefix("preview.")?)?),
            None => (text, u64::MAX),
        };
        let mut parts = main.split('.').map(number);
        let is = Self(parts.next()??, parts.next()??, parts.next()??, preview);
        parts.next().is_none().then_some(is)
    }

    pub fn own() -> Self {
        Self::read(env!("CARGO_PKG_VERSION")).unwrap_or(Self(0, 0, 0, 0))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Channel {
    #[default]
    Stable,
    Preview,
}

/// What is signed about one program. Whatever else is said there is for later versions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct About {
    product: String,
    platform: String,
    channel: Channel,
    version: String,
    launch: u32,
    /// The format of the database that it writes.
    database: i64,
    /// To how many Spaces of a hundred it is offered yet.
    #[serde(default = "everybody")]
    rollout: u8,
    /// It mends something that cannot wait for that.
    #[serde(default)]
    urgent: bool,
    /// Nothing before this version is safe any more.
    #[serde(default)]
    least: Option<String>,
    /// What it asks for that the one before did not have, each in words. A person has to agree.
    #[serde(default)]
    needs: Vec<String>,
    /// Which Spaces and Workers were tried together, as [`Pairs`].
    #[serde(default)]
    works_with: Value,
}

/// The same about the archive of a harness.
#[derive(Deserialize)]
struct AboutHarness {
    product: String,
    platform: String,
    channel: Channel,
    version: String,
    harness: String,
    /// Where its vendor has it. Without one it is beside what else is signed.
    #[serde(default)]
    url: Option<Url>,
    /// The program in it.
    program: String,
}

/// One version of a harness that Sei may keep a copy of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Engine {
    pub harness: String,
    /// The digest of the archive.
    pub build: String,
    pub name: String,
    pub size: u64,
    pub version: String,
    pub channel: Channel,
    pub url: Option<Url>,
    pub program: String,
}

/// A copy of it that is here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Copy {
    pub version: String,
    /// The program, from the folder of this copy.
    pub program: String,
    /// Stands for every file in it.
    pub sum: String,
}

/// What is known about the copies of one harness that Sei keeps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Managed {
    /// Else only conversations that began with a copy go on with one.
    pub on: bool,
    /// What a new conversation begins with, and what that was before.
    pub current: Option<String>,
    pub before: Option<String>,
    pub copies: BTreeMap<String, Copy>,
    /// The ones whose conversations `current` was seen to go on with.
    pub follows: BTreeSet<String>,
    /// The ones whose conversations it was seen not to go on with, and why.
    pub stays: BTreeMap<String, String>,
    /// What a conversation needs that is not here any more.
    pub wants: BTreeSet<String>,
    /// What did not do all that it has to, and why.
    pub bad: BTreeMap<String, String>,
    pub failed: Option<Failed>,
    /// Which copy was found changed, in words.
    pub changed: Option<String>,
}

/// How pairs are written down. Of any other format nothing is taken.
const PAIRS: u32 = 1;

#[derive(Deserialize)]
struct Pairs {
    format: u32,
    pairs: Vec<Pair>,
}

/// A build that has a Space and one that runs its Sessions on another machine, and what came of
/// trying exactly that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pair {
    pub space: String,
    pub worker: String,
    pub works: bool,
    /// The harnesses that it was tried with.
    #[serde(default)]
    pub does: Vec<String>,
    /// From which to which version of what the two say to each other.
    pub protocol: (u32, u32),
}

/// One of the two.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Side {
    pub version: String,
    #[serde(default)]
    pub build: Option<String>,
    #[serde(default)]
    pub protocol: u32,
}

/// What a Space and a machine that runs Sessions for it say to each other. It counts up when one of
/// before cannot do that with one of after.
pub(crate) const PROTOCOL: u32 = 1;

impl Side {
    pub fn own() -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").into(),
            build: crate::programs::own_build().map(str::to_owned),
            protocol: PROTOCOL,
        }
    }
}

/// Which harnesses a machine may run for the Space.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Does {
    All,
    Only(Vec<String>),
}

fn everybody() -> u8 {
    100
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Release {
    /// The digest of the program, which is what it is called everywhere.
    pub build: String,
    pub name: String,
    pub size: u64,
    pub version: String,
    pub channel: Channel,
    pub launch: u32,
    pub database: i64,
    pub rollout: u8,
    pub urgent: bool,
    pub needs: Vec<String>,
}

/// One thing that a withdrawn build must not begin. There are no others, and no patterns.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Limit {
    /// A turn with this harness or plugin.
    Run(String),
    /// A first request with this ability towards the outside.
    Send(String),
    /// A database in this format, new or changed to it.
    Write(i64),
}

impl Limit {
    fn read(said: &Value) -> Option<Self> {
        let is = serde_json::from_value(said.clone()).ok()?;
        match &is {
            Self::Send(name) if !SENDS.contains(&name.as_str()) => None,
            Self::Run(name) if !plain(name.strip_prefix("plugin/").unwrap_or(name)) => None,
            _ => Some(is),
        }
    }
}

/// Whether each of these limits is one that a Space keeps to. It passes over any other.
#[doc(hidden)]
pub fn keeps_to(limits: &Value) -> bool {
    let all = limits.as_array();
    all.is_some_and(|all| all.iter().all(|limit| Limit::read(limit).is_some()))
}

/// The abilities towards the outside that can be withdrawn, each by itself.
pub(crate) const SENDS: [&str; 5] = ["call", "channel", "deliver", "push", "request"];

/// What was said about a build after it was released.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Word {
    /// Counts up. Only a later one changes what an earlier one said.
    pub number: u64,
    pub withdrawn: bool,
    #[serde(default)]
    pub limits: Vec<Limit>,
    /// It says more than this version understands. That limits nothing, and a person is told.
    #[serde(default)]
    pub unclear: bool,
    #[serde(default)]
    pub why: String,
}

/// The build of each version for each platform.
pub(crate) type Builds = BTreeMap<String, BTreeMap<String, String>>;

/// Why it is not known what is signed now.
#[derive(Debug)]
pub(crate) struct Unsigned {
    pub why: String,
    /// What came was signed by somebody else, or changed since.
    pub false_one: bool,
}

impl From<String> for Unsigned {
    fn from(why: String) -> Self {
        let false_one = false;
        Self { why, false_one }
    }
}

impl From<&str> for Unsigned {
    fn from(why: &str) -> Self {
        why.to_owned().into()
    }
}

#[derive(Debug)]
pub(crate) struct Signed {
    /// For this product and platform.
    pub releases: Vec<Release>,
    pub engines: Vec<Engine>,
    pub words: BTreeMap<String, Word>,
    /// For every platform: what a version is there, and what works together.
    pub builds: Builds,
    pub pairs: BTreeMap<String, Pair>,
    pub least: Option<String>,
    /// From then on, in milliseconds since 1970, it may say something else.
    pub until_ms: i64,
}

fn told(e: &dyn std::error::Error) -> String {
    let mut all = e.to_string();
    let mut next = e.source();
    while let Some(e) = next {
        let why = e.to_string();
        if !all.contains(&why) {
            all.push_str(": ");
            all.push_str(&why);
        }
        next = e.source();
    }
    all
}

/// A name that is one part of a path and one word on a screen.
fn plain(name: &str) -> bool {
    let fits = |b: u8| b.is_ascii_alphanumeric() || b"._-".contains(&b);
    (1..=100).contains(&name.len()) && name.bytes().all(fits) && !name.starts_with('.')
}

/// What somebody else wrote, for one line of a screen.
fn line(text: &str) -> String {
    let text = text.chars().filter(|c| !c.is_control());
    text.take(LONGEST_TEXT).collect()
}

type Custom = std::collections::HashMap<String, Value>;

fn word(custom: &Custom) -> Option<(String, Word)> {
    let is = |name: &str| custom.get(name).and_then(Value::as_str);
    if ![PRODUCT, HARNESS].contains(&is("product")?) {
        return None;
    }
    let build = is("build").filter(|build| digest(build))?;
    let withdrawn = match is("is")? {
        "withdrawn" => true,
        "cleared" => false,
        _ => return None,
    };
    let (limits, unclear) = match custom.get("limits") {
        None => (Vec::new(), false),
        Some(said) => {
            let all = said.as_array().map_or(&[][..], Vec::as_slice);
            let known: Vec<_> = all.iter().filter_map(Limit::read).collect();
            let unclear = !said.is_array() || known.len() < all.len();
            (known, unclear)
        }
    };
    let word = Word {
        number: custom.get("number")?.as_u64()?,
        withdrawn,
        limits: if withdrawn { limits } else { Vec::new() },
        unclear: withdrawn && unclear,
        why: line(is("why").unwrap_or_default()),
    };
    Some((build.into(), word))
}

pub(crate) fn now_ms() -> i64 {
    let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    i64::try_from(now.as_millis()).unwrap_or(i64::MAX)
}

pub(crate) fn digest(name: &str) -> bool {
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    name.len() == 64 && name.bytes().all(hex)
}

/// All that is signed under `at` now, by those whom `root` or its successors name. `known` keeps what
/// was seen last, so that nothing older is believed later.
pub(crate) async fn look(
    root: &[u8],
    transport: impl Transport + 'static,
    at: &Url,
    known: &Path,
) -> Result<Signed, Unsigned> {
    let in_it = |folder: &str| at.join(folder).map_err(|e| Unsigned::from(e.to_string()));
    let loaded = RepositoryLoader::new(&root, in_it("metadata/")?, in_it("targets/")?)
        .transport(transport)
        .datastore(known)
        .load()
        .await;
    let repo = loaded.map_err(|e| Unsigned {
        why: told(&e),
        false_one: matches!(e, tough::error::Error::VerifyMetadata { .. }),
    })?;
    let alarm = repo.delegated_role(ALARM);
    let alarm = alarm.and_then(|role| role.targets.as_ref());
    let alarm = alarm.ok_or("it does not say what was withdrawn")?;
    let top = &repo.targets().signed;
    let until = [
        repo.timestamp().signed.expires,
        repo.snapshot().signed.expires,
        top.expires,
        alarm.signed.expires,
    ];
    let mut signed = Signed {
        releases: Vec::new(),
        engines: Vec::new(),
        words: BTreeMap::new(),
        builds: BTreeMap::new(),
        pairs: BTreeMap::new(),
        least: None,
        until_ms: (until.iter().min()).map_or(0, |at| at.as_millisecond()),
    };
    // The top role only: whoever withdraws may not release.
    for (name, target) in &top.targets {
        let custom = Value::from_iter(target.custom.clone());
        if let Ok(about) = serde_json::from_value::<AboutHarness>(custom.clone())
            && about.product == HARNESS
        {
            let sound = plain(name.raw())
                && target.length <= LARGEST
                && plain(&about.harness)
                && Version::read(&about.version).is_some();
            if sound && about.platform == platform() {
                signed.engines.push(Engine {
                    harness: about.harness,
                    build: HEXLOWER.encode(&target.hashes.sha256),
                    name: name.raw().into(),
                    size: target.length,
                    version: about.version,
                    channel: about.channel,
                    url: about.url,
                    program: about.program,
                });
            }
            continue;
        }
        let Ok(about) = serde_json::from_value::<About>(custom) else {
            continue;
        };
        let sound = plain(name.raw()) && target.length <= LARGEST && plain(&about.platform);
        if about.product != PRODUCT || !sound || Version::read(&about.version).is_none() {
            continue;
        }
        let build = HEXLOWER.encode(&target.hashes.sha256);
        for pair in pairs(about.works_with) {
            // Each release speaks of itself. Only a no counts from whoever says it.
            let of_it = pair.space == build || pair.worker == build;
            let key = key(&pair.space, &pair.worker);
            let refused = signed.pairs.get(&key).is_some_and(|known| !known.works);
            if of_it && !refused {
                signed.pairs.insert(key, pair);
            }
        }
        let known = signed.builds.entry(about.version.clone()).or_default();
        known.insert(about.platform.clone(), build.clone());
        if about.platform != platform() {
            continue;
        }
        let least = about.least.filter(|least| Version::read(least).is_some());
        signed.least = higher(signed.least, least);
        signed.releases.push(Release {
            build,
            name: name.raw().into(),
            size: target.length,
            version: about.version,
            channel: about.channel,
            launch: about.launch,
            database: about.database,
            rollout: about.rollout,
            urgent: about.urgent,
            needs: about.needs.iter().map(|need| line(need)).collect(),
        });
    }
    for target in alarm.signed.targets.values() {
        if let Some((build, word)) = word(&target.custom) {
            hear(&mut signed.words, build, word);
        }
    }
    Ok(signed)
}

fn key(space: &str, worker: &str) -> String {
    format!("{space}:{worker}")
}

fn pairs(said: Value) -> Vec<Pair> {
    let known = serde_json::from_value::<Pairs>(said).ok();
    let known = known.filter(|said| said.format == PAIRS);
    let mut pairs = known.map_or_else(Vec::new, |said| said.pairs);
    pairs.retain(|pair| digest(&pair.space) && digest(&pair.worker));
    pairs
}

pub(crate) fn higher(one: Option<String>, other: Option<String>) -> Option<String> {
    let of = |text: &Option<String>| text.as_deref().and_then(Version::read);
    if of(&other) > of(&one) { other } else { one }
}

fn hear(words: &mut BTreeMap<String, Word>, build: String, word: Word) {
    match words.get(&build) {
        Some(last) if last.number >= word.number => {}
        _ => {
            words.insert(build, word);
        }
    }
}

/// What a Space does by itself about new versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Policy {
    /// Look, download, and take it when nothing speaks against it.
    Auto,
    /// Look, and say so.
    Remind,
    /// Look. After [`State::until_ms`] it is what it was before.
    Pause,
    /// Look, and stay with this version for as long as nobody says otherwise.
    Pin,
    /// Not even look.
    Off,
}

/// A build that a person let through once, whatever the policy says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Approved {
    pub build: String,
    pub until_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Failed {
    pub times: u32,
    pub last_ms: i64,
    pub why: String,
    /// It was here and did not start.
    #[serde(default)]
    pub dead: bool,
}

/// Why the version that is here did not take the Space over yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Waits {
    pub build: String,
    pub times: u32,
    pub last_ms: i64,
    pub why: String,
    /// Waiting alone does not end it.
    pub decide: bool,
}

/// A candidate that fails so often is left alone until a person asks for it.
pub(crate) const TRIES: u32 = 5;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct State {
    /// None: what is usual for whoever installed this program.
    pub policy: Option<Policy>,
    /// What it goes back to after a pause.
    pub before: Option<Policy>,
    pub until_ms: Option<i64>,
    pub channel: Channel,
    /// Decides when this Space is offered a version that not everybody gets at once. It is told to
    /// nobody.
    pub seed: String,
    /// When somebody could first read that this looks for new versions.
    pub told_ms: Option<i64>,
    pub tried_ms: Option<i64>,
    pub looked_ms: Option<i64>,
    /// Why the last look failed.
    pub why: Option<String>,
    /// What was found last for this Space, of what it does not have yet.
    pub found: Option<Release>,
    /// Which one is here and waits, checked.
    pub ready: Option<Release>,
    pub approved: Option<Approved>,
    /// The builds that somebody agreed to give more than the one before had.
    pub agreed: BTreeSet<String>,
    /// Which version somebody was told of.
    pub reminded: Option<String>,
    pub failed: BTreeMap<String, Failed>,
    /// Why the one that is here did not take over yet.
    pub waits: Option<Waits>,
    pub words: BTreeMap<String, Word>,
    pub least: Option<String>,
    pub builds: Builds,
    pub pairs: BTreeMap<String, Pair>,
    /// What came last was not signed by whom it should be. Then that two have the same version is not
    /// enough.
    pub false_one: bool,
    /// On a machine that runs Sessions for a Space: with which pairing somebody there agreed that it
    /// takes the versions which that Space names.
    pub pairing: Option<String>,
    /// How far each machine is that runs Sessions for this Space.
    pub fleet: BTreeMap<String, Step>,
    /// The copies of harnesses that Sei keeps, and all that are signed.
    pub engines: BTreeMap<String, Managed>,
    pub offers: Vec<Engine>,
    /// Until when those are believed.
    pub offers_until_ms: i64,
}

/// How far one machine is on its way to another version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Step {
    /// What the machine is called.
    pub name: String,
    pub build: String,
    pub version: String,
    pub stage: Stage,
    pub since_ms: i64,
    #[serde(default)]
    pub why: Option<String>,
    /// It gets no turns for this, and not because a person said so.
    #[serde(default)]
    pub drained: bool,
    /// A person wants it, whatever the policy says.
    #[serde(default)]
    pub asked: bool,
    /// It was told to change long ago, and did not connect since.
    #[serde(default)]
    pub late: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    Wanted,
    Prepared,
    /// Work that only this machine can do is in the way.
    Waits,
    /// It was told to. Until it connects again nobody knows what came of that.
    Changing,
    /// It did not come, or went back.
    Failed,
}

impl State {
    pub fn read(home: &Path) -> io::Result<Self> {
        match sei_link::identity::read_private(&home.join(FILE)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::said(home),
            read => read,
        }
    }

    /// What was said against versions, whatever became of the rest.
    pub fn known(home: &Path) -> io::Result<Self> {
        Self::read(home).or_else(|_| Self::said(home))
    }

    fn said(home: &Path) -> io::Result<Self> {
        let at = home.join(AGAINST);
        match sei_link::identity::read_private(&at) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            read => read.map_err(|e| {
                io::Error::other(format!(
                    "what was withdrawn of Sei cannot be read from {}: {e}. To go on without that, \
                     remove the file",
                    at.display()
                ))
            }),
        }
    }

    pub fn write(&self, home: &Path) -> io::Result<()> {
        let mut pairs = self.pairs.clone();
        pairs.retain(|_, pair| !pair.works);
        // First, so that whatever the other one goes by is in here too. Also when there is nothing any
        // more, or what was taken back would hold again.
        let said = Self {
            words: self.words.clone(),
            least: self.least.clone(),
            false_one: self.false_one,
            pairs,
            ..Self::default()
        };
        sei_link::identity::write_private(&home.join(AGAINST), &said, true)?;
        sei_link::identity::write_private(&home.join(FILE), self, true)
    }

    /// Why a version must not come back by itself, if it must not.
    pub fn unsafe_now(&self, build: Option<&str>, version: &str) -> Option<&'static str> {
        let least = self.least.as_deref().and_then(Version::read);
        if build.is_some_and(|build| self.withdrawn(build)) {
            return Some("it was withdrawn");
        }
        (Version::read(version) < least).then_some("it is older than what is safe")
    }

    /// Whether that copy of a harness may be had or begun with now.
    pub fn offered(&self, build: &str) -> bool {
        now_ms() < self.offers_until_ms
            && !self.withdrawn(build)
            && self.offers.iter().any(|engine| engine.build == build)
    }

    /// Take in what is signed now. What was said about a build before stays until that is changed.
    pub fn hears(&mut self, signed: &Signed) {
        for (build, word) in &signed.words {
            hear(&mut self.words, build.clone(), word.clone());
        }
        self.least = higher(self.least.take(), signed.least.clone());
        self.builds.clone_from(&signed.builds);
        // A no stays, also when the release that said it is not published any more.
        self.pairs.retain(|_, pair| !pair.works);
        for (key, pair) in &signed.pairs {
            self.pairs.entry(key.clone()).or_insert(pair.clone());
        }
        self.false_one = false;
        let fits = |e: &&Engine| {
            (e.channel == Channel::Stable || self.channel == Channel::Preview)
                && !self.withdrawn(&e.build)
        };
        self.offers = signed.engines.iter().filter(fits).cloned().collect();
        self.offers_until_ms = signed.until_ms;
    }

    /// The version that was signed for `side`, or else what it says of itself.
    pub fn named<'a>(&'a self, side: &'a Side) -> &'a str {
        let build = side.build.as_ref();
        let is =
            |of: &&BTreeMap<String, String>| build.is_some_and(|b| of.values().any(|v| v == b));
        let known = self.builds.iter().find(|(_, of)| is(of));
        known.map_or(&side.version, |(version, _)| version)
    }

    /// Whether `worker` may run Sessions for `space`, and which. Else why not.
    pub fn works(&self, space: &Side, worker: &Side) -> Result<Does, String> {
        let tried = (space.build.as_ref().zip(worker.build.as_ref()))
            .and_then(|(space, worker)| self.pairs.get(&key(space, worker)));
        let (here, there) = (self.named(space), self.named(worker));
        if let Some(pair) = tried {
            // Without one it is not known, as of a version that does not run yet.
            let speaks = |side: &Side| {
                side.protocol == 0 || (pair.protocol.0..=pair.protocol.1).contains(&side.protocol)
            };
            return match pair.works && speaks(space) && speaks(worker) {
                true => Ok(Does::Only(pair.does.clone())),
                false => Err(format!(
                    "it has Sei {there}, which does not work with the {here} of this Space"
                )),
            };
        }
        let same =
            [space.protocol, worker.protocol].contains(&0) || worker.protocol == space.protocol;
        if here != there || !same {
            return Err(format!(
                "it has Sei {there}, and this Space has {here}, and nothing signed says that those work \
                 together; install the same there"
            ));
        }
        match self.false_one {
            true => Err(
                "what came last about the versions of Sei was not signed by its makers, so it is not \
                 certain that this machine has the right one; `sei update check` looks again"
                    .into(),
            ),
            false => Ok(Does::All),
        }
    }

    /// What it does now. `kept`: Sei keeps the program itself, so that nobody else renews it.
    pub fn does(&self, now_ms: i64, kept: bool) -> Policy {
        let usual = if kept { Policy::Auto } else { Policy::Remind };
        match self.policy.unwrap_or(usual) {
            Policy::Pause if self.until_ms.is_none_or(|until| until <= now_ms) => {
                self.before.unwrap_or(usual)
            }
            policy => policy,
        }
    }

    /// Why `build` may not take the Space over now, although it is here.
    pub fn unapproved(&self, build: &str, now_ms: i64) -> Option<&'static str> {
        let approved = (self.approved.as_ref()).filter(|approved| approved.build == build);
        match approved {
            _ if self.withdrawn(build) => Some("it was withdrawn"),
            None => Some("nobody approved it"),
            Some(approved) if approved.until_ms <= now_ms => {
                Some("it was approved too long ago, so it has to be looked at again")
            }
            Some(_) => None,
        }
    }

    /// What `build` must not begin any more.
    pub fn limits(&self, build: &str) -> &[Limit] {
        self.words.get(build).map_or(&[], |word| &word.limits)
    }

    pub fn withdrawn(&self, build: &str) -> bool {
        self.words.get(build).is_some_and(|word| word.withdrawn)
    }

    /// The part of a hundred that this Space is in, for this build, each time that it is asked.
    pub fn turn(&self, build: &str) -> u8 {
        let sum = Sha256::digest(format!("{}:{build}", self.seed));
        let part = u64::from_be_bytes(*sum.first_chunk().expect("32 bytes"));
        (part % 100) as u8
    }

    /// Why this Space must not have `release` now, if it must not.
    pub fn against(&self, release: &Release, own: &Own) -> Option<&'static str> {
        let version = Version::read(&release.version);
        let least = self.least.as_deref().and_then(Version::read);
        if self.withdrawn(&release.build) {
            return Some("it was withdrawn");
        }
        // Whatever it calls itself: it would be brought again and again.
        let same = crate::programs::own_build().is_some_and(|build| build == release.build);
        if same || version <= Some(own.version) {
            return Some("it is not newer than the one in use");
        }
        if version < least {
            return Some("it is older than what is safe");
        }
        if release.channel == Channel::Preview && self.channel == Channel::Stable {
            return Some("it is a preview");
        }
        if release.launch != own.launch {
            return Some("this version cannot start it; install it by hand");
        }
        if release.database < own.database {
            return Some("it cannot open the database of this Space");
        }
        let limits = self.limits(&release.build);
        if limits.contains(&Limit::Write(release.database)) {
            return Some("it must not write its database");
        }
        None
    }

    /// The newest one that this Space may have. `asked`: a person wants it now, so that it does not
    /// wait for its turn.
    pub fn best<'a>(&self, signed: &'a Signed, own: &Own, asked: bool) -> Option<&'a Release> {
        let turn = |r: &Release| asked || r.urgent || self.turn(&r.build) < r.rollout;
        let fits = |r: &&Release| self.against(r, own).is_none() && turn(r);
        let all = signed.releases.iter().filter(fits);
        all.max_by_key(|r| Version::read(&r.version))
    }
}

/// The program that asks.
pub(crate) struct Own {
    pub version: Version,
    pub launch: u32,
    pub database: i64,
}

/// A transport of files that are asked for with `get`, which says `None` when there is no such one.
#[derive(Clone)]
pub(crate) struct Files<F>(pub F);

impl<F> fmt::Debug for Files<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Files")
    }
}

#[async_trait::async_trait]
impl<F, R> Transport for Files<F>
where
    F: Fn(Url) -> R + Clone + Send + Sync,
    R: Future<Output = Result<Option<Bytes>, String>> + Send,
{
    async fn fetch(&self, url: Url) -> Result<tough::TransportStream, tough::TransportError> {
        use tough::{TransportError, TransportErrorKind::*};
        match (self.0)(url.clone()).await {
            Ok(Some(all)) => Ok(Box::pin(futures_util::stream::iter([Ok(all)]))),
            Ok(None) => Err(TransportError::new(FileNotFound, url)),
            Err(why) => Err(TransportError::new_with_cause(Other, url, why)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(version: &str, build: char, protocol: u32) -> Side {
        let build = Some(build.to_string().repeat(64));
        let version = version.into();
        Side {
            version,
            build,
            protocol,
        }
    }

    fn said(pairs: Value) -> Signed {
        Signed {
            releases: Vec::new(),
            words: BTreeMap::new(),
            builds: BTreeMap::new(),
            pairs: (super::pairs(pairs).into_iter())
                .map(|pair| (key(&pair.space, &pair.worker), pair))
                .collect(),
            least: None,
            engines: Vec::new(),
            until_ms: 0,
        }
    }

    #[test]
    fn a_machine_works_for_a_space_of_another_version_only_as_it_was_tried() {
        let [space, same, newer] = [
            side("1.0.0", 'a', 1),
            side("1.0.0", 'b', 1),
            side("1.1.0", 'c', 1),
        ];
        let tried = |format: u32, worker: &Side, works: bool| {
            said(
                serde_json::json!({ "format": format, "pairs": [{ "space": space.build,
                "worker": worker.build, "works": works, "does": ["codex"], "protocol": [1, 2] }] }),
            )
        };
        let mut state = State::default();
        assert_eq!(state.works(&space, &same), Ok(Does::All));
        assert!(state.works(&space, &side("1.0.0", 'b', 2)).is_err());
        assert!(state.works(&space, &newer).is_err());

        // Of a format that is not known nothing holds.
        state.hears(&tried(2, &newer, true));
        assert!(state.works(&space, &newer).is_err());
        state.hears(&tried(1, &newer, true));
        assert_eq!(
            state.works(&space, &newer),
            Ok(Does::Only(vec!["codex".into()]))
        );
        assert!(state.works(&space, &side("1.1.0", 'c', 3)).is_err());
        // Not the other way round.
        assert!(state.works(&newer, &space).is_err());
        // It holds only for as long as it is said.
        state.hears(&said(Value::Null));
        assert!(state.works(&space, &newer).is_err());

        // A no holds also between two of the same version, and after nobody says it any more.
        state.hears(&tried(1, &same, false));
        state.hears(&said(Value::Null));
        state.hears(&tried(1, &same, true));
        assert!(state.works(&space, &same).is_err());

        // What was not signed by the right ones leaves no room for what is only likely.
        let alike = side("1.0.0", 'd', 1);
        state.false_one = true;
        assert!(state.works(&space, &alike).is_err());
        let home = tempfile::tempdir().unwrap();
        state.write(home.path()).unwrap();
        state.hears(&said(Value::Null));
        assert_eq!(state.works(&space, &alike), Ok(Does::All));
        // Nor does it come back when the rest is lost.
        state.write(home.path()).unwrap();
        std::fs::write(home.path().join(FILE), "{").unwrap();
        let known = State::known(home.path()).unwrap();
        assert_eq!(known.works(&space, &alike), Ok(Does::All));
        assert!(known.works(&space, &same).is_err());
    }
}
