//! How this Space comes to a newer version of Sei: it looks, says what it found, and keeps a copy that
//! was checked. Then it can have that one take over, which a process of its own sees through.
pub(super) mod engines;
pub(super) mod fleet;
pub mod there;

use super::*;
use crate::interaction::invalid;
use crate::programs;
use crate::update::{
    self, Approved, Files, Limit, Own, Policy, Release, Signed, Stage, State, Step, Unsigned,
    Waits, now_ms,
};
use http_body_util::BodyExt;
use hyper::{Request, header};
use hyper_util::rt::TokioIo;
use sei_proxy::Egress;
use sei_store::sqlite::{DATABASE_VERSION, Problem};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;
use url::Url;

/// Where Sei publishes its versions, and whom it believes about them at first. Without one, this looks
/// nowhere by itself.
const OFFICIAL: Option<(&str, &[u8])> = None;

const NOTICE: &str = "\
Sei looks once a day whether there is a newer version of it, and whether the one that you have was \
withdrawn. For that it gets public files that are the same for everybody. Whoever serves them sees your \
network address, the time and which files, and for a download that tells the version and the kind of \
computer. Nothing else is sent: not which version you have, and nothing about you, this Space or your \
work. The first time is ten minutes from now at the earliest. `sei update set off` ends it, and \
`sei update status` shows what it does.";

/// What is said before the first look.
fn first(policy: Policy) -> String {
    match policy {
        Policy::Auto => format!(
            "{NOTICE} This Space also downloads what it finds, and changes to it by itself once what runs \
             can go on. `sei update set remind` ends that."
        ),
        _ => NOTICE.into(),
    }
}

const DAY: i64 = 24 * 60 * 60 * 1000;
const HOUR: i64 = DAY / 24;
/// Whoever was told can say no before anything is asked for.
const FIRST: i64 = 10 * 60 * 1000;
const EVERY: Duration = Duration::from_secs(60);
/// For how long an approval holds.
const APPROVED: i64 = 10 * 60 * 1000;
/// No file with what is signed is larger.
const LARGEST_FACTS: usize = 10 << 20;
const ANSWER: Duration = Duration::from_secs(30);
/// Beside the program itself, twice, so much stays free.
const SPARE: u64 = 256 << 20;

/// What it gets now, or got last.
#[derive(Clone, serde::Serialize)]
struct Going {
    version: String,
    got: u64,
    size: u64,
    ended: bool,
    why: Option<String>,
}

pub(super) struct Updates {
    home: PathBuf,
    from: Option<(Url, Vec<u8>)>,
    egress: Egress,
    offline: Arc<std::sync::atomic::AtomicBool>,
    /// None: neither version may open the Space, and this only looks for one that mends it. Or this is
    /// a machine that runs Sessions for another one. Then more than one program writes the state.
    store: Option<StorePool>,
    /// This is a copy of a Space.
    copy: bool,
    state: Mutex<Result<State, String>>,
    /// One at a time looks or gets something.
    busy: Arc<tokio::sync::Mutex<()>>,
    going: Mutex<Option<Going>>,
    /// The copies of harnesses that were read and are what was signed, and how their files were then.
    sound: Mutex<HashMap<String, String>>,
    /// Rises when something else was chosen, so that what goes on in the background ends.
    halt: tokio::sync::watch::Sender<u64>,
    /// In a test, how long everything here waits.
    pace: Option<u64>,
    metered: Option<bool>,
}

fn kept_wrong(e: &impl std::fmt::Display) -> SeiError {
    let why = format!("what was chosen about new versions of Sei was not kept: {e}");
    error(ErrorCode::Internal, &why)
}

fn no(why: impl Into<String>) -> SeiError {
    error(ErrorCode::Conflict, &why.into())
}

fn own() -> Own {
    Own {
        version: update::Version::own(),
        launch: programs::LAUNCH,
        database: DATABASE_VERSION,
    }
}

impl Updates {
    pub fn new(
        home: &Path,
        store: Option<&StorePool>,
        ambient: &HashMap<String, String>,
        offline: Arc<std::sync::atomic::AtomicBool>,
        copy: bool,
    ) -> Result<Self, SeiError> {
        let test = |name: &str| (ambient.get(name)).filter(|_| cfg!(debug_assertions));
        let mut from = OFFICIAL.map(|(at, root)| (at.to_owned(), root.to_vec()));
        if let (Some(at), Some(root)) = (test("SEI_TEST_UPDATES"), test("SEI_TEST_UPDATES_ROOT")) {
            from = Some((at.clone(), std::fs::read(root).map_err(|e| kept_wrong(&e))?));
        }
        let from = from.map(|(at, root)| Ok((at.parse()?, root)));
        let egress = Egress::new(test("SEI_TEST_LOOPBACK").is_some(), offline.clone());
        let new = Self {
            home: home.into(),
            from: (from.transpose()).map_err(|e: url::ParseError| kept_wrong(&e))?,
            egress: egress.map_err(|e| kept_wrong(&e))?,
            offline,
            store: store.cloned(),
            copy,
            state: Mutex::new(State::read(home).map_err(|e| e.to_string())),
            busy: Arc::default(),
            going: Mutex::new(None),
            sound: Mutex::default(),
            halt: tokio::sync::watch::channel(0).0,
            pace: test("SEI_TEST_UPDATES_PACE").and_then(|ms| ms.parse().ok()),
            metered: test("SEI_TEST_METERED").map(|is| is == "1"),
        };
        if let Ok(state) = new.state.lock().unwrap().as_mut() {
            // Once it runs, nobody is told that it is there.
            let runs = |state: &State, r: &Release| state.against(r, &own()).is_some();
            if state.found.as_ref().is_some_and(|r| runs(state, r)) {
                state.found = None;
            }
            if state.ready.as_ref().is_some_and(|r| runs(state, r)) {
                (state.ready, state.approved, state.waits) = (None, None, None);
            }
        }
        if let Some(build) = crate::handover::came_back(home)
            && new.state.lock().unwrap().is_ok()
        {
            new.change(|state| crate::handover::never_again(state, build))?;
            programs::discard(home)?;
        }
        // Before the first turn, and the first request towards the outside.
        new.publish()?;
        Ok(new)
    }

    fn state(&self) -> Result<State, SeiError> {
        self.fresh();
        self.state.lock().unwrap().clone().map_err(|e| {
            let why = format!(
                "what was chosen about new versions of Sei cannot be read: {e}. `sei update set` \
                 chooses anew"
            );
            no(why)
        })
    }

    /// At least what was said against versions.
    fn known(&self) -> io::Result<State> {
        let state = self.state.lock().unwrap().clone();
        state.or_else(|_| State::known(&self.home))
    }

    /// What another program wrote meanwhile counts.
    fn fresh(&self) {
        if self.store.is_none() {
            *self.state.lock().unwrap() = State::read(&self.home).map_err(|e| e.to_string());
        }
    }

    fn offline(&self) -> bool {
        self.offline.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn change<T>(&self, f: impl FnOnce(&mut State) -> T) -> Result<T, SeiError> {
        let _one = match self.store {
            None => Some(alone_in(&self.home).map_err(|e| kept_wrong(&e))?),
            Some(_) => None,
        };
        self.fresh();
        let mut held = self.state.lock().unwrap();
        let mut new = held.clone().map_err(|e| kept_wrong(&e))?;
        if new.seed.is_empty() {
            let seed = sei_crypto::random::<16>().map_err(|e| kept_wrong(&e))?;
            new.seed = data_encoding::HEXLOWER.encode(&seed);
        }
        let made = f(&mut new);
        new.write(&self.home).map_err(|e| kept_wrong(&e))?;
        *held = Ok(new);
        drop(held);
        self.publish()?;
        Ok(made)
    }

    /// Have the rest of the daemon go by what is known now.
    fn publish(&self) -> Result<(), SeiError> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let state = match &*self.state.lock().unwrap() {
            Ok(state) => state.clone(),
            // What this version must not do stays as it was.
            Err(e) => {
                let why = format!(
                    "What was chosen about new versions of Sei cannot be read: {e}. It looks for none \
                     until `sei update set` chooses anew."
                );
                store.set_notices(vec![Problem::new("update", why)]);
                return Ok(());
            }
        };
        let limits = own_limits(&state);
        let sends = limits.iter().filter_map(|limit| match limit {
            Limit::Send(name) => Some(name.clone()),
            _ => None,
        });
        (store.set_barred(sends.collect())).map_err(|e| kept_wrong(&e))?;
        store.set_notices(cards(&state, self.policy(&state)));
        Ok(())
    }

    fn policy(&self, state: &State) -> Policy {
        state.does(now_ms(), programs::is_kept())
    }

    /// Why this version begins no turn with the harness or plugin `name`, if it must not.
    pub fn barred(&self, name: &str) -> Option<String> {
        let limits = match self.known() {
            Ok(state) => own_limits(&state),
            Err(e) => return Some(e.to_string()),
        };
        limits.contains(&Limit::Run(name.into())).then(|| {
            format!(
                "this version of Sei was withdrawn because of how it runs {name}, so it begins nothing \
                 with it; see `sei update status`"
            )
        })
    }

    /// What stops it from looking by itself.
    fn stops(&self, state: &State) -> Vec<(&'static str, &'static str)> {
        let mut stops = Vec::new();
        if self.from.is_none() {
            stops.push((
                "unavailable",
                "this version of Sei knows no place that says which versions there are; it is updated \
                 the way it was installed",
            ));
        }
        if self.offline() {
            stops.push(("offline", "this Space is offline"));
        }
        if self.copy {
            stops.push(("copy", "this is a copy of a Space"));
        }
        if self.policy(state) == Policy::Off {
            stops.push((
                "off",
                "it was turned off for this Space, so nobody here hears of a withdrawn version either",
            ));
        } else if state.told_ms.is_none() {
            stops.push(("untold", "nobody was told about it yet"));
        }
        stops
    }

    /// What the next person at this machine is told, once.
    pub fn notice(&self) -> Option<String> {
        let state = self.state().ok()?;
        match &self.stops(&state)[..] {
            [("untold", _)] => return Some(first(self.policy(&state))),
            [] => {}
            _ => return None,
        }
        let reminds = matches!(self.policy(&state), Policy::Auto | Policy::Remind);
        let found = state.ready.as_ref().or(state.found.as_ref())?;
        if !reminds || state.reminded.as_ref() == Some(&found.version) {
            return None;
        }
        let version = &found.version;
        if self.policy(&state) == Policy::Auto && agreed(&state, found).is_ok() {
            return Some(format!(
                "Version {version} of Sei is there. This Space changes to it by itself once what runs can \
                 go on with it; `sei update apply` does so now."
            ));
        }
        Some(match programs::is_kept() {
            true => format!("Version {version} of Sei is there. `sei update apply` changes to it."),
            false => format!(
                "Version {version} of Sei is there. {}, or `sei update apply` has Sei keep a copy of its \
                 own for this Space, and changes to that.",
                programs::own_way()
            ),
        })
    }

    pub fn told(&self) -> Result<(), SeiError> {
        if self.notice().is_none() {
            return Ok(());
        }
        self.change(|state| match state.told_ms {
            None => state.told_ms = Some(now_ms()),
            Some(_) => {
                let found = state.ready.as_ref().or(state.found.as_ref());
                state.reminded = found.map(|found| found.version.clone());
            }
        })
    }

    fn paced(&self, usual: i64) -> i64 {
        self.pace.map_or(usual, |ms| usual.min(ms as i64))
    }

    /// How often something is looked through.
    pub(super) fn every(&self) -> Duration {
        self.pace
            .map_or(EVERY, |ms| Duration::from_millis(ms).min(EVERY))
    }

    /// Whether it is time to look by itself.
    fn due(&self, state: &State) -> bool {
        let (now, first) = (now_ms(), self.paced(FIRST));
        // After the clock was set back it is not waited for.
        let since = |at: Option<i64>, long: i64| at.is_none_or(|at| at > now || now - at >= long);
        let wait = if state.why.is_some() { HOUR } else { DAY };
        since(state.told_ms, first) && since(state.tried_ms, self.paced(wait))
    }
}

fn alone_in(home: &Path) -> io::Result<std::fs::File> {
    let mut how = std::fs::OpenOptions::new();
    how.write(true).create(true).truncate(false);
    let lock = sei_os::fs::private(&mut how).open(home.join("updates.lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn own_limits(state: &State) -> Vec<Limit> {
    // It reads the whole program the first time, which nearly nobody needs.
    if state.words.is_empty() {
        return Vec::new();
    }
    let limits = programs::own_build().map(|build| state.limits(build));
    limits.unwrap_or_default().to_vec()
}

fn names(limits: &[Limit]) -> String {
    let named = limits.iter().map(|limit| match limit {
        Limit::Run(name) => format!("turns with {name}"),
        Limit::Send(name) => match name.as_str() {
            "call" => "calls that a device makes for an agent".into(),
            "channel" => "messages to channels".into(),
            "deliver" => "changes to a branch".into(),
            "push" => "pushes".into(),
            _ => "requests that a plugin fills in".into(),
        },
        Limit::Write(format) => format!("a database of version {format}"),
    });
    named.collect::<Vec<_>>().join(", ")
}

/// What a person has to know or decide. All else is only in the status.
fn cards(state: &State, policy: Policy) -> Vec<Problem> {
    let mut cards = Vec::new();
    let own = if state.words.is_empty() {
        None
    } else {
        programs::own_build().and_then(|build| state.words.get(build))
    };
    if let Some(word) = own.filter(|word| word.withdrawn) {
        let why = match &*word.why {
            "" => String::new(),
            why => format!(": {why}"),
        };
        let mut text = format!(
            "The version of Sei that this Space uses, {}, was withdrawn{why}.",
            env!("CARGO_PKG_VERSION")
        );
        if !word.limits.is_empty() {
            text += &format!(
                " Until another version runs, it begins none of these: {}. What has begun goes on.",
                names(&word.limits)
            );
        }
        if word.unclear {
            text += " There is more to it that this version does not understand; look at what was \
                     published about it.";
        }
        text += " `sei update status` shows whether there is a better one.";
        cards.push(Problem::new("update_withdrawn", text));
    }
    let dead = state.failed.values().find(|failed| failed.dead);
    if let Some(dead) = dead {
        cards.push(Problem::new(
            "update_failed",
            format!("{}. It is not tried again by itself.", dead.why),
        ));
    }
    let changed: Vec<_> = (state.engines.values())
        .filter_map(|managed| managed.changed.clone())
        .collect();
    if !changed.is_empty() {
        cards.push(Problem::new("harness_changed", changed.join(" ")));
    }
    let machines = state.fleet.values().filter_map(|step| {
        let Step { name, version, .. } = step;
        match (step.stage, &step.why) {
            (Stage::Failed, Some(why)) => Some(format!(
                "{name} did not stay with version {version} of Sei: {why}. It is not asked to by itself \
                 again; `sei worker update` does."
            )),
            (Stage::Changing, _) if step.late => Some(format!(
                "{name} was told to change to version {version} of Sei, and has not connected since. \
                 Whether it has that version now is not known; look at `sei worker run` there."
            )),
            _ => None,
        }
    });
    let machines: Vec<_> = machines.collect();
    if !machines.is_empty() {
        cards.push(Problem::new("worker_update", machines.join(" ")));
    }
    let Some(found) = state.ready.as_ref().or(state.found.as_ref()) else {
        return cards;
    };
    let quiet = match policy {
        Policy::Auto | Policy::Remind => false,
        Policy::Pause | Policy::Pin => !found.urgent,
        Policy::Off => true,
    };
    if quiet {
        return cards;
    }
    let version = &found.version;
    if !found.needs.is_empty() && !state.agreed.contains(&found.build) {
        let needs = found.needs.join("; ");
        cards.push(Problem::new(
            "update_needs",
            format!(
                "Version {version} of Sei asks for more than the one in use: {needs}. To agree to that, \
                 and change to it, run `sei update apply {version} --agree`. Without that everything stays \
                 as it is."
            ),
        ));
    } else if let Some(waits) =
        (state.waits.as_ref()).filter(|w| w.decide && w.build == found.build)
        && policy == Policy::Auto
    {
        let text = format!(
            "Version {version} of Sei is here and does not take over yet: {}",
            waits.why
        );
        cards.push(Problem::new("update_waits", text));
    } else if found.urgent && policy != Policy::Auto {
        cards.push(Problem::new(
            "update_urgent",
            format!(
                "Version {version} of Sei mends something that cannot wait. This Space does not take new \
                 versions by itself; `sei update apply {version}` lets this one through, once."
            ),
        ));
    }
    cards
}

/// One public file. `None`: there is no such one. Nothing about this Space goes with it.
async fn ask(
    updates: &Arc<Updates>,
    url: &Url,
    from: u64,
) -> Result<
    (
        hyper::Response<hyper::body::Incoming>,
        tokio::task::JoinHandle<()>,
    ),
    String,
> {
    if updates.offline() {
        return Err("this Space is offline".into());
    }
    let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
    let mut request = Request::get(&url[url::Position::BeforePath..url::Position::AfterQuery])
        .header(header::HOST, host)
        .header(header::USER_AGENT, "sei");
    if from > 0 {
        request = request.header(header::RANGE, format!("bytes={from}-"));
    }
    let request = (request.body(proxy::whole(Vec::new()))).map_err(|e| e.to_string())?;
    let asked = async {
        let stream = updates.egress.reach(url).await.map_err(relay::unreached)?;
        let made = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await;
        let (mut send, connection) = made.map_err(|e| e.to_string())?;
        let connection = tokio::spawn(async move {
            let _ = connection.await;
        });
        match send.send_request(request).await {
            Ok(answer) => Ok((answer, connection)),
            Err(e) => {
                connection.abort();
                Err(e.to_string())
            }
        }
    };
    let late = |_| "no answer in time".to_owned();
    tokio::time::timeout(ANSWER, asked).await.map_err(late)?
}

/// A small file, whole.
async fn small(updates: &Arc<Updates>, url: &Url) -> Result<Option<bytes::Bytes>, String> {
    let (answer, connection) = ask(updates, url, 0).await?;
    let got = async {
        match answer.status().as_u16() {
            200 => {}
            403 | 404 | 410 => return Ok(None),
            // It says where else to look. Whoever was asked is the only one that this asks.
            other => return Err(format!("it answered {other}")),
        }
        let body = interaction::whole(answer.into_body(), LARGEST_FACTS);
        let body = tokio::time::timeout(ANSWER, body).await;
        let body = body.map_err(|_| "no answer in time")?;
        body.map(Some)
            .ok_or_else(|| "its answer broke off or is too long".into())
    };
    let got = got.await;
    connection.abort();
    got
}

/// What is signed now: at the place that this version knows, or in the folder `from`.
async fn signed(updates: &Arc<Updates>, from: Option<&Path>) -> Result<Signed, Unsigned> {
    let (at, root) = (updates.from.as_ref())
        .ok_or("this version of Sei does not know whom to believe about new versions")?;
    let known = known(&updates.home).map_err(|e| e.to_string())?;
    let asker = updates.clone();
    let network = from.is_none();
    let get = move |url: Url| {
        let updates = asker.clone();
        async move {
            if network {
                return small(&updates, &url).await;
            }
            let at = url.to_file_path().map_err(|()| "no folder")?;
            match tokio::fs::metadata(&at).await {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.to_string()),
                Ok(is) if is.len() > LARGEST_FACTS as u64 => return Err("it is too long".into()),
                Ok(_) => {}
            }
            let all = tokio::fs::read(&at).await.map_err(|e| e.to_string())?;
            Ok(Some(all.into()))
        }
    };
    let at = match from {
        None => at.clone(),
        Some(folder) => folder_url(folder)?,
    };
    update::look(root, Files(get), &at, &known).await
}

fn folder_url(folder: &Path) -> Result<Url, String> {
    let full = sei_os::fs::full(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    Url::from_directory_path(full).map_err(|()| "that is no folder".into())
}

fn known(home: &Path) -> io::Result<PathBuf> {
    let all = home.join("updates");
    sei_os::fs::folder(&all)?;
    let known = all.join("known");
    sei_os::fs::folder(&known)?;
    Ok(known)
}

/// Look, and keep what it says. The caller has `busy`.
async fn look(updates: &Arc<Updates>, from: Option<&Path>) -> Result<Signed, SeiError> {
    updates.state()?;
    let was = updates.halt.borrow().to_owned();
    let said = signed(updates, from).await;
    let own = own();
    updates.change(|state| {
        let now = now_ms();
        if from.is_none() {
            state.tried_ms = Some(now);
            state.why = said.as_ref().err().map(|e| e.why.clone());
        }
        state.false_one |= said.as_ref().is_err_and(|e| e.false_one);
        let Ok(said) = &said else { return };
        if from.is_none() {
            state.looked_ms = Some(now);
        }
        state.hears(said);
        let still = |r: &Release| said.releases.contains(r) && state.against(r, &own).is_none();
        let gone = state.ready.as_ref().is_some_and(|ready| !still(ready));
        state.found = state.best(said, &own, false).cloned();
        if gone {
            state.ready = None;
            state.approved = None;
        }
    })?;
    if updates.state()?.ready.is_none() {
        programs::discard(&updates.home)?;
    }
    let said = said.map_err(|Unsigned { why, .. }| {
        let why = format!(
            "what is known about new versions of Sei is not to be believed or had now: {why}"
        );
        error(ErrorCode::HostUnreachable, &why)
    })?;
    match *updates.halt.borrow() == was {
        true => Ok(said),
        false => Err(no("something else was chosen meanwhile")),
    }
}

/// The one that is asked for by its version, or the best one.
fn wanted<'a>(
    state: &State,
    said: &'a Signed,
    version: Option<&str>,
) -> Result<&'a Release, SeiError> {
    let own = own();
    let Some(version) = version else {
        return state.best(said, &own, true).ok_or_else(|| {
            no("there is no newer version for this Space; `sei update status` shows what it goes by")
        });
    };
    let named = said.releases.iter().find(|r| r.version == version);
    let named = named.ok_or_else(|| {
        no(format!(
            "there is no version {version} of Sei for {}",
            update::platform()
        ))
    })?;
    match state.against(named, &own) {
        None => Ok(named),
        Some(why) => Err(no(format!(
            "this Space does not take version {version}: {why}"
        ))),
    }
}

fn agreed(state: &State, release: &Release) -> Result<(), SeiError> {
    if release.needs.is_empty() || state.agreed.contains(&release.build) {
        return Ok(());
    }
    Err(error(
        ErrorCode::GateRequired,
        &format!(
            "version {} asks for more than the one in use: {}. To agree to that, add `--agree`",
            release.version,
            release.needs.join("; ")
        ),
    ))
}

/// Where the bytes are.
enum Source {
    At(Url),
    File(PathBuf),
}

/// Get what was signed as `build`, and return the file with it. The caller has `busy`.
async fn fetch(
    updates: &Arc<Updates>,
    what: &str,
    build: &str,
    size: u64,
    from: Source,
) -> Result<PathBuf, String> {
    let going = |got: u64| {
        *updates.going.lock().unwrap() = Some(Going {
            version: what.into(),
            got,
            size,
            ended: false,
            why: None,
        });
    };
    going(0);
    known(&updates.home).map_err(|e| e.to_string())?;
    let part = (updates.home.join("updates")).join(format!("{build}.part"));
    let (mut sum, mut got) = begun(&part, size).await.map_err(|e| e.to_string())?;
    room(&updates.home, size - got)?;
    if got < size {
        match from {
            Source::File(file) => {
                let from = tokio::fs::File::open(&file).await;
                let mut from = from.map_err(|e| format!("{}: {e}", file.display()))?;
                (sum, got) = (Sha256::new(), 0);
                let mut to = Part::new(&part, false).await?;
                let mut some = vec![0; 1 << 20];
                loop {
                    let n = tokio::io::AsyncReadExt::read(&mut from, &mut some).await;
                    match n.map_err(|e| e.to_string())? {
                        0 => break,
                        n => to.add(&some[..n], &mut sum, &mut got, size).await?,
                    }
                    going(got);
                }
                to.close().await?;
            }
            Source::At(url) => {
                let (answer, connection) = ask(updates, &url, got).await?;
                let taken = async {
                    let on = match answer.status().as_u16() {
                        206 => true,
                        200 => {
                            (sum, got) = (Sha256::new(), 0);
                            false
                        }
                        other => return Err(format!("it answered {other}")),
                    };
                    let mut to = Part::new(&part, on).await?;
                    let mut body = answer.into_body();
                    loop {
                        let next = tokio::time::timeout(ANSWER, body.frame()).await;
                        let next = next.map_err(|_| "nothing more came")?;
                        let Some(frame) = next else { break };
                        let frame = frame.map_err(|e| e.to_string())?;
                        if let Ok(data) = frame.into_data() {
                            to.add(&data, &mut sum, &mut got, size).await?;
                            going(got);
                        }
                    }
                    to.close().await
                };
                let taken = taken.await;
                connection.abort();
                taken?;
            }
        }
    }
    if got < size {
        return Err("it broke off; the next time it goes on from there".into());
    }
    if data_encoding::HEXLOWER.encode(&sum.finalize()) != build {
        let _ = tokio::fs::remove_file(&part).await;
        return Err("what came is not what was signed, so it was thrown away".into());
    }
    Ok(part)
}

/// Whether `more` fits there.
fn room(at: &Path, more: u64) -> Result<(), String> {
    match sei_os::fs::free(at) {
        Ok(free) if free < more + SPARE => Err("the disk is too full for it".to_owned()),
        _ => Ok(()),
    }
}

/// Get a copy of `release` and keep it, checked. The caller has `busy`.
async fn get(updates: &Arc<Updates>, release: &Release, from: Option<&Path>) -> Result<(), String> {
    let copies = programs::kept().map_err(|e| e.to_string())?;
    let there = copies.ancestors().find(|at| at.exists());
    room(there.unwrap_or(&copies), release.size)?;
    let name = format!("targets/{}.{}", release.build, release.name);
    let from = match from {
        Some(folder) => Source::File(folder.join(name)),
        None => {
            let (at, _) = updates.from.as_ref().ok_or("there is nowhere to get it")?;
            Source::At(at.join(&name).map_err(|e| e.to_string())?)
        }
    };
    let part = fetch(
        updates,
        &release.version,
        &release.build,
        release.size,
        from,
    )
    .await?;
    let (home, build) = (updates.home.clone(), release.build.clone());
    let (version, launch, from) = (release.version.clone(), release.launch, part.clone());
    let kept = tokio::task::spawn_blocking(move || {
        programs::prepare(&home, &from, &build, &version, launch)
    });
    let kept = kept.await.map_err(|e| e.to_string())?;
    let _ = tokio::fs::remove_file(&part).await;
    kept.map_err(|e| e.message)
}

/// What came of it before.
async fn begun(part: &Path, size: u64) -> io::Result<(Sha256, u64)> {
    let (at, all) = (part.to_owned(), part.with_file_name(""));
    let read = tokio::task::spawn_blocking(move || {
        // Of any other one nothing is needed any more.
        for one in std::fs::read_dir(&all)?.flatten() {
            let other = one.path();
            if other.extension().is_some_and(|e| e == "part") && other != at {
                let _ = std::fs::remove_file(other);
            }
        }
        let mut sum = Sha256::new();
        let mut file = match std::fs::File::open(&at) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((sum, 0)),
            file => file?,
        };
        let got = io::copy(&mut file, &mut sum)?;
        if got > size {
            std::fs::remove_file(&at)?;
            return Ok((Sha256::new(), 0));
        }
        Ok((sum, got))
    });
    read.await.map_err(io::Error::other)?
}

struct Part(tokio::fs::File);

impl Part {
    async fn new(at: &Path, on: bool) -> Result<Self, String> {
        let mut how = std::fs::OpenOptions::new();
        how.create(true).write(true).append(on).truncate(!on);
        let file = sei_os::fs::private(&mut how).open(at);
        Ok(Self(tokio::fs::File::from_std(
            file.map_err(|e| e.to_string())?,
        )))
    }

    async fn add(
        &mut self,
        data: &[u8],
        sum: &mut Sha256,
        got: &mut u64,
        most: u64,
    ) -> Result<(), String> {
        *got += data.len() as u64;
        if *got > most {
            let _ = self.0.set_len(0).await;
            return Err("it is longer than what was signed".into());
        }
        sum.update(data);
        self.0.write_all(data).await.map_err(|e| e.to_string())
    }

    async fn close(mut self) -> Result<(), String> {
        self.0.flush().await.map_err(|e| e.to_string())
    }
}

/// Get it, and write down what became of that. The caller has `busy`.
async fn bring(
    updates: &Arc<Updates>,
    release: &Release,
    from: Option<&Path>,
) -> Result<(), String> {
    let mut halt = updates.halt.subscribe();
    let got = tokio::select! {
        got = get(updates, release, from) => got,
        _ = halt.changed() => Err(HALTED.into()),
    };
    let kept = updates.change(|state| match &got {
        Ok(()) => {
            state.failed.clear();
            state.ready = Some(release.clone());
            state.approved = None;
        }
        Err(why) if why == HALTED => {}
        Err(why) => {
            state.failed.retain(|build, _| *build == release.build);
            let failed = state.failed.entry(release.build.clone()).or_default();
            failed.times += 1;
            failed.last_ms = now_ms();
            failed.why.clone_from(why);
        }
    });
    let got = got.and(kept.map_err(|e| e.message));
    if let Some(going) = &mut *updates.going.lock().unwrap() {
        going.ended = true;
        going.why = got.as_ref().err().cloned();
    }
    got
}

const HALTED: &str = "something else was chosen meanwhile";

/// Whether what goes over the network now may cost something. If nobody can tell, it does not.
async fn metered(updates: &Arc<Updates>) -> bool {
    if let Some(is) = updates.metered {
        return is;
    }
    // This sends nothing. It is the network of a phone that is made by an iPhone.
    let way = tokio::net::UdpSocket::bind("0.0.0.0:0").await;
    if let Ok(socket) = way
        && socket.connect("192.0.2.1:9").await.is_ok()
        && let Ok(std::net::SocketAddr::V4(own)) = socket.local_addr()
        && own.ip().octets()[..3] == [172, 20, 10]
    {
        return true;
    }
    let (program, args): (_, &[&str]) = match std::env::consts::OS {
        "linux" => (
            "busctl",
            &[
                "get-property",
                "org.freedesktop.NetworkManager",
                "/org/freedesktop/NetworkManager",
                "org.freedesktop.NetworkManager",
                "Metered",
            ],
        ),
        "windows" => (
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[void][Windows.Networking.Connectivity.NetworkInformation,Windows,ContentType=WindowsRuntime]; \
                 [Windows.Networking.Connectivity.NetworkInformation]::GetInternetConnectionProfile().GetConnectionCost().NetworkCostType",
            ],
        ),
        _ => return false,
    };
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let said = tokio::time::timeout(Duration::from_secs(20), command.output()).await;
    let said = said.ok().and_then(Result::ok).map(|said| said.stdout);
    let said = String::from_utf8_lossy(&said.unwrap_or_default())
        .trim()
        .to_owned();
    // Yes, and most likely yes. The other two are no and most likely no.
    ["u 1", "u 3", "Fixed", "Variable"].contains(&&*said)
}

/// What it does by itself, without anybody who waits for it.
pub(super) async fn run(shared: Arc<Shared>) {
    let updates = &shared.updates;
    if updates.from.is_none() {
        return;
    }
    loop {
        tokio::time::sleep(updates.every()).await;
        let Ok(state) = updates.state() else { continue };
        // A pause that is over changes what a person is told.
        let over = |s: &State| s.until_ms.is_some_and(|until| until <= now_ms());
        if over(&state) {
            let back = updates.policy(&state);
            let chosen = updates.change(|state| {
                (state.policy, state.before, state.until_ms) = (Some(back), None, None);
            });
            kept(chosen);
        }
        kept(fleet::drive(&shared).await);
        if !updates.stops(&state).is_empty() {
            continue;
        }
        if updates.due(&state)
            && let Ok(_busy) = updates.busy.try_lock()
        {
            match look(updates, None).await {
                Ok(_) => kept(by_itself(updates).await),
                Err(e) => crate::log!(
                    "sei: did not learn about new versions of Sei: {}",
                    e.message
                ),
            }
        }
        kept(engines::drive(&shared).await);
        kept(change_over(&shared).await);
    }
}

fn kept<T>(done: Result<T, SeiError>) {
    if let Err(e) = done {
        crate::log!("sei: {}", e.message);
    }
}

async fn by_itself(updates: &Arc<Updates>) -> Result<(), SeiError> {
    let state = updates.state()?;
    let Some(found) = state.found.clone() else {
        return Ok(());
    };
    let there = is_here(updates, &state, &found.build);
    // So often in a row, each time after a longer wait, and then no more until somebody asks for it.
    let failed = state.failed.get(&found.build);
    let rests = failed.is_some_and(|failed| {
        let wait = updates.paced(HOUR << failed.times.min(update::TRIES));
        failed.times >= update::TRIES || now_ms() - failed.last_ms < wait
    });
    let may = updates.policy(&state) == Policy::Auto && agreed(&state, &found).is_ok();
    if there || rests || !may || metered(updates).await {
        return Ok(());
    }
    // It is in the status why it did not come.
    let _ = bring(updates, &found, None).await;
    Ok(())
}

/// Another try, each time after a longer wait, but at least once a day.
fn rests(updates: &Arc<Updates>, waits: &Waits) -> bool {
    let wait = updates.paced((HOUR << waits.times.min(5)).min(DAY));
    let since = now_ms() - waits.last_ms;
    (0..wait).contains(&since)
}

/// Have the version that is here and waits take the Space over, if nobody has to decide that. A process
/// of its own sees it through, with this version: this daemon ends in the middle of it.
async fn change_over(shared: &Arc<Shared>) -> Result<(), SeiError> {
    let updates = &shared.updates;
    let state = &updates.state()?;
    let Some(ready) = state.ready.clone() else {
        return Ok(());
    };
    let waits = (state.waits.as_ref()).is_some_and(|w| w.build == ready.build && rests(updates, w));
    let gave_up = (state.failed.get(&ready.build)).is_some_and(|f| f.times >= update::TRIES);
    let serves = shared.life.lock().unwrap().phase == Phase::Serving;
    let may = updates.policy(state) == Policy::Auto && agreed(state, &ready).is_ok();
    if waits || gave_up || !serves || !may {
        return Ok(());
    }
    let order = fleet::order(shared, &ready).await?;
    if matches!(order, fleet::Order::Machines) {
        return Ok(());
    }
    let Ok(_busy) = updates.busy.try_lock() else {
        return Ok(());
    };
    let open = |e: SeiError| (e, false);
    let gone = async {
        if let fleet::Order::Stuck(names) = order {
            return Err((
                no(format!(
                    "{} would do no work for it until it has that version too, and cannot have it before. \
                     `sei update apply` changes to it all the same",
                    names.join(", ")
                )),
                true,
            ));
        }
        let own = std::env::current_exe().map_err(|e| open(kept_wrong(&e)))?;
        if !programs::own_build().is_some_and(|build| programs::is_build(&own, build)) {
            let why = "the file of the version in use was replaced or removed, so nothing could go back \
                       to it. That ends when this daemon is started again";
            return Err(open(no(why)));
        }
        let lacks = harnesses::untried(shared, &ready.version, &next(updates).map_err(open)?.1)
            .await
            .map_err(open)?;
        if !lacks.is_empty() {
            return Err((no(lacks.join(" ")), true));
        }
        // What was signed when it came may not hold any more.
        let said = look(updates, None).await.map_err(open)?;
        let state = updates.state().map_err(open)?;
        if state
            .ready
            .as_ref()
            .is_none_or(|now| now.build != ready.build)
            || updates.policy(&state) != Policy::Auto
        {
            return Ok(());
        }
        let now = now_ms();
        updates
            .change(|state| {
                state.approved = Some(Approved {
                    build: ready.build.clone(),
                    until_ms: said.until_ms.min(now + APPROVED),
                });
            })
            .map_err(open)?;
        renew(shared, &ready).await.map_err(|why| (no(why), false))
    };
    let Err((e, decide)) = gone.await else {
        return Ok(());
    };
    updates.change(|state| {
        state.approved = None;
        let before = state
            .waits
            .take()
            .filter(|waits| waits.build == ready.build);
        state.waits = Some(Waits {
            build: ready.build,
            times: before.map_or(0, |waits| waits.times + 1),
            last_ms: now_ms(),
            why: e.message,
            decide,
        });
    })
}

/// The version that waits, and where it is. It is still what was signed.
pub(super) fn next(updates: &Arc<Updates>) -> Result<(String, PathBuf), SeiError> {
    let none = || no("no new version is here and waits; `sei update get` brings one");
    let ready = updates.state()?.ready.ok_or_else(none)?;
    programs::waits(&updates.home, &ready.build)?;
    let at = programs::at(&ready.build).map_err(|e| kept_wrong(&e))?;
    Ok((ready.version, at))
}

/// Whether `build` is here, checked, and waits.
fn is_here(updates: &Arc<Updates>, state: &State, build: &str) -> bool {
    state
        .ready
        .as_ref()
        .is_some_and(|ready| ready.build == build)
        && next(updates).is_ok()
}

/// Returns only if this daemon goes on, and says why.
async fn renew(shared: &Shared, ready: &Release) -> Result<(), String> {
    let text = |e: io::Error| e.to_string();
    let program = programs::at(&ready.build).map_err(text)?;
    // Not a pipe: this daemon, which would read it, ends first.
    let said = shared.path.join("updates/renewed");
    let mut how = std::fs::OpenOptions::new();
    how.create(true).write(true).truncate(true);
    let log = sei_os::fs::private(&mut how).open(&said).map_err(text)?;
    let mut command = tokio::process::Command::new(std::env::current_exe().map_err(text)?);
    command
        .arg("--home")
        .arg(&shared.path)
        .args(["daemon", "renew"])
        .arg(program)
        .env_clear()
        .envs(sei_worker::process::harness_env())
        .current_dir("/")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(log);
    #[cfg(unix)]
    command.process_group(0);
    // No window, and not ended by what is typed into one.
    #[cfg(windows)]
    command.creation_flags(0x0800_0200);
    let mut child = command.spawn().map_err(text)?;
    let ambient = serde_json::to_vec(&shared.ambient).map_err(|e| e.to_string())?;
    let mut to = child.stdin.take().expect("piped");
    to.write_all(&ambient).await.map_err(text)?;
    drop(to);
    let ended = child.wait().await.map_err(text)?;
    let why = std::fs::read_to_string(&said).unwrap_or_default();
    let why = why.trim().trim_start_matches("error: ");
    Err(match why {
        "" => format!("the change to it ended with {ended}"),
        why => why.chars().take(2000).collect(),
    })
}

/// Neither the version that left nor the one after it may open the Space at `home`: find a signed one
/// that can, by itself only if that is what this Space does, and have it be the next to start. `asked`:
/// what a person wants, as in `prepare`. The caller keeps everybody else from starting something.
pub async fn mend(
    home: &Path,
    ambient: &HashMap<String, String>,
    asked: Option<&Value>,
) -> Result<String, SeiError> {
    let config = crate::provider::Config::read(home).map_err(|e| no(e.to_string()))?;
    let offline = Arc::new(std::sync::atomic::AtomicBool::new(config.offline));
    let updates = &Arc::new(Updates::new(home, None, ambient, offline, false)?);
    let from = asked.map(folder).transpose()?.flatten();
    let state = updates.state()?;
    if asked.is_none() {
        if updates.policy(&state) != Policy::Auto {
            return Err(no(
                "this Space does not take a new version by itself; `sei update apply` gets one that mends it",
            ));
        }
        if let Some((_, why)) = updates.stops(&state).first() {
            return Err(no(*why));
        }
    }
    may_ask(updates, from.as_deref())?;
    let mut said = look(updates, from.as_deref()).await?;
    let format = sei_store::sqlite::StorePool::chosen(home)?.map_or(0, |(format, _)| format);
    said.releases.retain(|r| r.database >= format);
    let state = updates.state()?;
    let dead = |r: &Release| (state.failed.get(&r.build)).is_some_and(|f| f.times >= update::TRIES);
    let version = asked.and_then(|asked| asked["version"].as_str());
    if version.is_none() {
        said.releases.retain(|r| !dead(r));
    }
    let release = match asked {
        Some(_) => wanted(&state, &said, version)?.clone(),
        None => (state.best(&said, &own(), false).cloned())
            .ok_or_else(|| no("there is no version yet that could mend it"))?,
    };
    agree_to(
        updates,
        &release,
        asked.is_some_and(|asked| asked["agree"] == true),
    )?;
    if !is_here(updates, &state, &release.build) {
        bring(updates, &release, from.as_deref())
            .await
            .map_err(no)?;
        if said.until_ms <= now_ms() {
            return Err(no(
                "what was signed ran out while it came; the next try looks again",
            ));
        }
    }
    crate::handover::again(home, &release.build)?;
    Ok(release.version)
}

/// How often to look for what mends a Space.
pub fn mend_every(ambient: &HashMap<String, String>) -> std::time::Duration {
    let pace = ambient
        .get("SEI_TEST_UPDATES_PACE")
        .filter(|_| cfg!(debug_assertions));
    let pace = pace.and_then(|ms| ms.parse().ok());
    std::time::Duration::from_millis(pace.unwrap_or(HOUR as u64))
}

fn folder(params: &Value) -> Result<Option<PathBuf>, SeiError> {
    match params["from"].as_str() {
        None => Ok(None),
        Some(from) if Path::new(from).is_absolute() => Ok(Some(from.into())),
        Some(_) => Err(invalid("from has to be the full path of a folder")),
    }
}

fn may_ask(updates: &Arc<Updates>, from: Option<&Path>) -> Result<(), SeiError> {
    match from.is_none() && updates.offline() {
        true => Err(error(
            ErrorCode::OfflineModeBlocked,
            "this Space is offline, so it looks nowhere; `--from` takes a folder that was brought here",
        )),
        false => Ok(()),
    }
}

const BUSY: &str = "it gets a version already; `sei update status` shows how far it is";

/// To look takes a moment, and whoever asks waits for that. To get a version takes long.
async fn alone(updates: &Arc<Updates>) -> Result<tokio::sync::OwnedMutexGuard<()>, SeiError> {
    let alone = tokio::time::timeout(Duration::from_secs(10), updates.busy.clone().lock_owned());
    alone.await.map_err(|_| no(BUSY))
}

pub(super) async fn check(shared: &View) -> Result<Value, SeiError> {
    may_ask(&shared.updates, None)?;
    let updates = &shared.updates;
    let _busy = alone(updates).await?;
    look(updates, None).await?;
    status(shared)
}

/// Begin to get a version. It goes on after the answer.
pub(super) async fn prepare(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let from = folder(params)?;
    may_ask(&shared.updates, from.as_deref())?;
    let version = params["version"].as_str().map(str::to_owned);
    let agree = params["agree"] == true;
    let updates = &shared.updates;
    let busy = alone(updates).await?;
    *updates.going.lock().unwrap() = Some(Going {
        version: version.clone().unwrap_or_default(),
        got: 0,
        size: 0,
        ended: false,
        why: None,
    });
    let shared = shared.shared.clone();
    shared.update(|life| life.clients += 1);
    // As long as this goes on the daemon stays, although nobody is connected.
    let stays = Departure(shared.clone());
    tokio::spawn(async move {
        let (_busy, _stays) = (busy, stays);
        let updates = &shared.updates;
        let done = async {
            let from = from.as_deref();
            let said = look(updates, from).await?;
            let state = updates.state()?;
            let release = wanted(&state, &said, version.as_deref())?.clone();
            agree_to(updates, &release, agree)?;
            if is_here(updates, &state, &release.build) {
                return Ok(());
            }
            bring(updates, &release, from).await.map_err(no)
        };
        let done = done.await;
        if let Some(going) = &mut *updates.going.lock().unwrap() {
            going.ended = true;
            going.why = done.err().map(|e| e.message);
        }
    });
    Ok(json!({}))
}

fn agree_to(updates: &Arc<Updates>, release: &Release, agree: bool) -> Result<(), SeiError> {
    if agree && !release.needs.is_empty() {
        let build = release.build.clone();
        updates.change(|state| state.agreed.insert(build))?;
    }
    agreed(&updates.state()?, release)
}

/// Let the copy that waits take this Space over, for a short time and once. What is signed is looked at
/// again for that.
pub(super) async fn approve(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let from = folder(params)?;
    may_ask(&shared.updates, from.as_deref())?;
    let updates = &shared.updates;
    let _busy = alone(updates).await?;
    let said = look(updates, from.as_deref()).await?;
    let state = updates.state()?;
    let ready = (state.ready.clone())
        .ok_or_else(|| no("no new version is here and waits; `sei update get` brings one"))?;
    if params["version"]
        .as_str()
        .is_some_and(|v| v != ready.version)
    {
        return Err(no(format!(
            "version {} waits here, and not that one",
            ready.version
        )));
    }
    wanted(&state, &said, Some(&ready.version))?;
    agree_to(updates, &ready, params["agree"] == true)?;
    let (_, at) = next(updates)?;
    let now = now_ms();
    let does = updates.policy(&state);
    updates.change(|state| {
        // With a copy of its own it would else do from now on what is usual for that.
        state.policy.get_or_insert(does);
        state.approved = Some(Approved {
            build: ready.build.clone(),
            until_ms: said.until_ms.min(now + APPROVED),
        });
    })?;
    let without = match fleet::order(shared, &ready).await? {
        fleet::Order::Stuck(names) => names,
        _ => Vec::new(),
    };
    Ok(json!({ "version": ready.version, "program": at, "workers_without": without }))
}

pub(super) fn set(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let updates = &shared.updates;
    let read = |name: &str| (!params[name].is_null()).then(|| params[name].clone());
    let policy: Option<Policy> = (read("policy").map(serde_json::from_value).transpose())
        .map_err(|_| invalid("policy has to be auto, remind, pause, pin or off"))?;
    let channel = (read("channel").map(serde_json::from_value).transpose())
        .map_err(|_| invalid("channel has to be stable or preview"))?;
    let days = params["days"].as_i64();
    if policy == Some(Policy::Pause) && !days.is_some_and(|days| (1..=365).contains(&days)) {
        return Err(invalid("a pause takes from 1 to 365 days"));
    }
    if policy.is_none() && channel.is_none() {
        return Err(invalid("policy or channel is required"));
    }
    {
        // Whoever chooses also mends what cannot be read, but not what was said against versions.
        let mut state = updates.state.lock().unwrap();
        if state.is_err() {
            *state = Ok(State::known(&updates.home).map_err(|e| no(e.to_string()))?);
        }
    }
    updates.halt.send_modify(|halt| *halt += 1);
    let own = own();
    let gone = updates.change(|state| {
        let now = updates.policy(state);
        if let Some(policy) = policy {
            state.before = (policy == Policy::Pause).then_some(match now {
                Policy::Pause => state.before.unwrap_or(Policy::Remind),
                now => now,
            });
            state.until_ms = days
                .filter(|_| policy == Policy::Pause)
                .map(|days| now_ms() + days * DAY);
            state.policy = Some(policy);
        }
        if let Some(channel) = channel {
            state.channel = channel;
        }
        // Whoever turns it on knows about it.
        if matches!(policy, Some(Policy::Auto | Policy::Remind)) {
            state.told_ms.get_or_insert(now_ms());
        }
        state.approved = None;
        let not =
            |r: &Option<Release>| r.as_ref().is_some_and(|r| state.against(r, &own).is_some());
        let (found, ready) = (not(&state.found), not(&state.ready));
        if found {
            state.found = None;
        }
        if ready {
            state.ready = None;
        }
        // The other channel is looked at soon.
        state.tried_ms = state.tried_ms.filter(|_| channel.is_none());
        ready
    })?;
    if gone {
        programs::discard(&updates.home)?;
    }
    status(shared)
}

pub(super) fn told(shared: &View) -> Result<Value, SeiError> {
    shared.updates.told()?;
    status(shared)
}

pub(super) fn status(shared: &View) -> Result<Value, SeiError> {
    let updates = &shared.updates;
    let state = updates.state()?;
    let policy = updates.policy(&state);
    let stops = updates.stops(&state);
    let why: Vec<_> = (stops.iter())
        .map(|(reason, why)| json!({ "reason": reason, "why": why }))
        .collect();
    let release = |r: &Release| {
        json!({ "version": r.version, "channel": r.channel, "urgent": r.urgent, "size": r.size,
            "needs": r.needs, "agreed": agreed(&state, r).is_ok() })
    };
    let failed = (state.found.as_ref())
        .and_then(|found| state.failed.get(&found.build))
        .map(|failed| json!({ "times": failed.times, "why": failed.why, "gave_up": failed.times >= update::TRIES }));
    let own = match state.words.is_empty() {
        true => None,
        false => programs::own_build().and_then(|build| state.words.get(build)),
    };
    let withdrawn = own.filter(|word| word.withdrawn).map(|word| {
        json!({ "why": word.why, "begins_none_of": names(&word.limits), "limits": word.limits,
            "unclear": word.unclear })
    });
    Ok(json!({
        "program": programs::about(),
        "own_way": programs::own_way(),
        "keeps_itself": programs::is_kept(),
        "from": updates.from.as_ref().map(|(at, _)| at),
        "looks": stops.is_empty(),
        "stopped_by": why,
        "policy": policy,
        "until_ms": state.until_ms.filter(|_| policy == Policy::Pause),
        "channel": state.channel,
        "looked_ms": state.looked_ms,
        "tried_ms": state.tried_ms,
        "why": state.why,
        "found": state.found.as_ref().map(release),
        "ready": state.ready.as_ref().map(release),
        "least": state.least,
        "failed": failed,
        "waits": state.waits.as_ref().filter(|w| state.ready.as_ref().is_some_and(|r| r.build == w.build))
            .map(|w| json!({ "times": w.times + 1, "why": w.why })),
        "withdrawn": withdrawn,
        "going": *updates.going.lock().unwrap(),
        "notice": first(updates.policy(&state)),
    }))
}
