//! What Sei tells its makers about how a Space is used, and what stops that. Any one thing that forbids it
//! is enough, and each is looked at again before anything is counted or sent. Your own monitoring, in
//! [`observe`], has nothing to do with it.
use super::*;
use crate::telemetry as keys;
use sei_store::sqlite::telemetry::{
    DAY_MS, Happened, KEPT_DAYS, Telemetry as File, TelemetryState, known_harness,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Where Sei's own service takes it. Without one nobody is told, and nothing is counted or sent.
const OFFICIAL: Option<&str> = None;

/// What everybody is told before the first of it.
pub(super) const NOTICE: &str = "\
Sei shares by default how this Space uses its features, which stages work goes through and how runs end. \
That helps to find problems with deliveries and versions. Sei receives it through Cloudflare. PostHog in \
the US links it under a lasting random number, and is set to keep it for 24 months; cleaning up and \
backups can take longer. It has no prompts, code, paths or names of work in it.
`sei telemetry preview` shows it, and `sei telemetry off` turns it off and deletes what waits here. What \
was received already expires by itself. With SEI_TELEMETRY=0 set before the first start there is none.";

/// What an organization decides for every Space of a machine.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    telemetry: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stop {
    Unavailable,
    Organization,
    PolicyUnreadable,
    Offline,
    Environment,
    Off,
    Copy,
    Unreadable,
    Untold,
    Revoked,
}

impl Stop {
    fn says(self) -> (&'static str, &'static str) {
        match self {
            Self::Unavailable => (
                "unavailable",
                "this version of Sei has nowhere to send it, so there is none",
            ),
            Self::Organization => (
                "organization",
                "the policy of this machine's organization forbids it",
            ),
            Self::PolicyUnreadable => (
                "policy_unreadable",
                "the policy of this machine's organization cannot be read, or says more than this version \
                 knows",
            ),
            Self::Offline => ("offline", "this Space is offline"),
            Self::Environment => (
                "environment",
                "DO_NOT_TRACK or SEI_TELEMETRY=0 is set where the daemon or a command since was started; \
                 `sei daemon stop` ends that, if it is set no more",
            ),
            Self::Off => (
                "off",
                "it was turned off for this Space; `sei telemetry on` turns it on",
            ),
            Self::Copy => ("copy", "this is a copy of a Space"),
            Self::Unreadable => (
                "unreadable",
                "what was chosen for this Space cannot be read; choose again with `sei telemetry on` or \
                 `sei telemetry off`",
            ),
            Self::Untold => ("untold", "nobody was told about it yet"),
            Self::Revoked => ("revoked", "the service takes nothing more from this Space"),
        }
    }
}

pub(super) struct Telemetry {
    to: Option<String>,
    policy: PathBuf,
    /// The Space is as old as this if this daemon made it.
    begun_ms: i64,
    /// Whoever started this, or has given it a command since, wants none.
    environment: AtomicBool,
    /// Turned off here, or in a Space whose history came here.
    off: AtomicBool,
    file: Mutex<Result<Option<File>, String>>,
    /// Rises when what is being sent has to stop.
    halt: tokio::sync::watch::Sender<u64>,
    /// How many are being purged. Meanwhile nothing is counted from what is here, and nothing is sent.
    purging: AtomicUsize,
    /// How often that began.
    purges: AtomicUsize,
    /// Why it does not arrive, if it does not.
    failing: Mutex<Option<String>>,
}

fn policy_file() -> PathBuf {
    match cfg!(windows) {
        true => r"C:\ProgramData\Sei\policy.toml".into(),
        false => "/etc/sei/policy.toml".into(),
    }
}

pub(super) fn now_ms() -> i64 {
    let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    i64::try_from(now.as_millis()).unwrap_or(i64::MAX)
}

fn unreadable(e: &impl std::fmt::Display) -> SeiError {
    let why = format!("what was chosen about telemetry was not kept: {e}");
    error(ErrorCode::Internal, &why)
}

impl Telemetry {
    pub fn new(
        home: &Path,
        store: &StorePool,
        copied: &[StorePool],
        ambient: &HashMap<String, String>,
        begun_ms: i64,
    ) -> Self {
        let test = |name: &str| (ambient.get(name)).filter(|_| cfg!(debug_assertions));
        let off = |store: &StorePool| store.telemetry_off().unwrap_or(true);
        let file = File::open(home).map_err(|e| e.to_string());
        let asked = matches!(&file, Ok(Some(file)) if file.state().is_ok_and(|s| s.asked));
        Self {
            to: (test("SEI_TEST_TELEMETRY").cloned()).or_else(|| OFFICIAL.map(Into::into)),
            policy: test("SEI_TEST_POLICY").map_or_else(policy_file, Into::into),
            begun_ms,
            environment: AtomicBool::new(sei_link::local::untracked(|name| {
                ambient.get(name).cloned()
            })),
            // Whoever turned it on here did so after that history had come.
            off: AtomicBool::new(off(store) || !asked && copied.iter().any(off)),
            file: Mutex::new(file),
            halt: tokio::sync::watch::channel(0).0,
            purging: AtomicUsize::new(0),
            purges: AtomicUsize::new(0),
            failing: Mutex::new(None),
        }
    }

    fn stops(&self, shared: &Shared) -> Vec<Stop> {
        let mut stops = Vec::new();
        if self.to.is_none() {
            stops.push(Stop::Unavailable);
        }
        match std::fs::read_to_string(&self.policy) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => stops.push(Stop::PolicyUnreadable),
            Ok(text) => match toml::from_str(&text) {
                Ok(Policy {
                    telemetry: Some(false),
                }) => stops.push(Stop::Organization),
                Ok(_) => {}
                Err(_) => stops.push(Stop::PolicyUnreadable),
            },
        }
        if shared.providers.offline() {
            stops.push(Stop::Offline);
        }
        if self.environment.load(Ordering::Relaxed) {
            stops.push(Stop::Environment);
        }
        if shared.held.is_some() {
            stops.push(Stop::Copy);
        }
        let file = self.file.lock().unwrap();
        let is = match &*file {
            Err(_) => {
                stops.push(Stop::Unreadable);
                return stops;
            }
            Ok(None) => None,
            Ok(Some(file)) => match file.state() {
                Ok(state) => Some(state),
                Err(_) => {
                    stops.push(Stop::Unreadable);
                    return stops;
                }
            },
        };
        if self.off.load(Ordering::Relaxed) || is.as_ref().is_some_and(|is| !is.on) {
            stops.push(Stop::Off);
        } else if is.is_none() {
            stops.push(Stop::Untold);
        } else if is.is_some_and(|is| is.revoked) {
            stops.push(Stop::Revoked);
        }
        stops
    }

    /// A command came from where telemetry is not wanted. It counts for all that this daemon does: what
    /// was asked for there goes on in it.
    pub fn unwanted(&self) {
        self.environment.store(true, Ordering::Relaxed);
        self.halt.send_modify(|halt| *halt += 1);
    }

    /// What has to be said before anything is counted, if that is all that is missing.
    pub fn notice(&self, shared: &Shared) -> Option<&'static str> {
        (self.stops(shared) == [Stop::Untold]).then_some(NOTICE)
    }

    /// Somebody could read the notice.
    pub fn told(&self, shared: &Shared) -> Result<(), SeiError> {
        if self.notice(shared).is_some() {
            let now = now_ms();
            let key = Some(keys::new_key()?);
            let begun = File::begin(&shared.path, key, false, now, env!("CARGO_PKG_VERSION"));
            *self.file.lock().unwrap() = Ok(Some(begun.map_err(|e| unreadable(&e))?));
            // Not one that was there before anybody could have been told.
            let born = shared.store.telemetry_born().ok().flatten();
            if born.is_some_and(|born| born >= self.begun_ms) {
                self.keep("space", "space_created", now + 1, json!({}));
            }
        }
        Ok(())
    }
}

pub(super) fn told(shared: &View) -> Result<Value, SeiError> {
    shared.telemetry.told(shared)?;
    status(shared)
}

pub(super) fn set(shared: &View, params: &Value) -> Result<Value, SeiError> {
    let telemetry = &shared.telemetry;
    let on = params["on"]
        .as_bool()
        .ok_or_else(|| crate::interaction::invalid("on is required"))?;
    // That it is off is kept first, and that it is on last.
    let keep = |off| shared.shared.store.set_telemetry_off(off);
    if !on {
        telemetry.off.store(true, Ordering::Relaxed);
        telemetry.halt.send_modify(|halt| *halt += 1);
        keep(true).map_err(|e| unreadable(&e))?;
    }
    let mut file = telemetry.file.lock().unwrap();
    let already = !telemetry.off.load(Ordering::Relaxed)
        && matches!(&*file, Ok(Some(file)) if file.state().is_ok_and(|s| s.on));
    if !(on && already) {
        // Nothing of before is left: neither what waited nor under which number it went.
        *file = Ok(None);
        let key = on.then(keys::new_key).transpose()?;
        let begun = File::begin(&shared.path, key, on, now_ms(), env!("CARGO_PKG_VERSION"));
        *file = begun.map(Some).map_err(|e| e.to_string());
        if let Err(e) = &*file {
            return Err(unreadable(e));
        }
    }
    drop(file);
    if on {
        keep(false).map_err(|e| unreadable(&e))?;
        telemetry.off.store(false, Ordering::Relaxed);
    }
    status(shared)
}

/// The same for whoever asks, and it changes nothing.
pub(super) fn status(shared: &View) -> Result<Value, SeiError> {
    let telemetry = &shared.telemetry;
    let stops = telemetry.stops(shared);
    let why: Vec<_> = (stops.iter())
        .map(|stop| {
            let (reason, why) = stop.says();
            json!({ "reason": reason, "why": why })
        })
        .collect();
    let mut is = json!({ "active": stops.is_empty(), "stopped_by": why, "to": telemetry.to,
        "notice": NOTICE });
    if let Ok(Some(file)) = &*telemetry.file.lock().unwrap() {
        let state = file.state().map_err(|e| unreadable(&e))?;
        let on = state.on && !telemetry.off.load(Ordering::Relaxed);
        is["on"] = json!(on);
        // Whoever wants what was sent to be deleted has to be able to say which it is.
        is["number"] = json!(on.then_some(state.space));
        is["since_ms"] = json!(state.since_ms);
        let queued = file.queued(now_ms()).map_err(|e| unreadable(&e))?;
        is["waiting"] = json!(queued.waiting);
        is["later"] = json!(queued.later);
        is["later_until_ms"] = json!(queued.until_ms);
        is["first_expires_ms"] = json!(queued.oldest_ms.map(|at| at + KEPT_DAYS * DAY_MS));
        is["failing"] = json!(*telemetry.failing.lock().unwrap());
    }
    Ok(is)
}

pub(super) fn preview(shared: &View) -> Result<Value, SeiError> {
    let mut is = status(shared)?;
    if let Ok(Some(file)) = &*shared.telemetry.file.lock().unwrap() {
        is["events"] = json!(file.waiting().map_err(|e| unreadable(&e))?);
    } else {
        is["events"] = json!([]);
    }
    Ok(is)
}

/// How often it is looked whether a day is over.
const EVERY: Duration = Duration::from_secs(60);

impl Telemetry {
    /// Whether what happens now is counted. If not, nothing of this day is, also when that changes.
    fn counts(&self, shared: &Shared) -> bool {
        // Work needs what is left of a full disk.
        let counts = self.stops(shared).is_empty() && shared.store.has_disk();
        if !counts && let Ok(Some(file)) = &mut *self.file.lock().unwrap() {
            let (now, day) = (now_ms(), now_ms() / DAY_MS);
            if file
                .state()
                .is_ok_and(|s| s.on && (s.next_day <= day || now - s.looked_ms > 1000))
            {
                let barred = file.change(|state| {
                    state.next_day = state.next_day.max(day + 1);
                    state.looked_ms = now;
                    state.recovered = false;
                });
                logged(barred);
            }
        }
        counts
    }

    fn keep(&self, key: &str, name: &'static str, at_ms: i64, props: Value) {
        if let Ok(Some(file)) = &mut *self.file.lock().unwrap() {
            logged(file.keep(key, Happened { name, at_ms, props }));
        }
    }
}

/// It never stands in the way of what was done.
fn logged<T>(kept: Result<T, impl std::fmt::Display>) -> Option<T> {
    (kept.inspect_err(|e| crate::log!("sei: telemetry was not counted: {e}"))).ok()
}

/// Close each day that is over, and count what nobody asked for by hand.
fn look(shared: &Shared, first: bool) {
    let telemetry = &shared.telemetry;
    if !telemetry.counts(shared) {
        return;
    }
    // Held throughout, so none that is being purged is found here and kept after it was forgotten.
    let mut file = telemetry.file.lock().unwrap();
    if telemetry.purging.load(Ordering::SeqCst) > 0 {
        return;
    }
    let (now, version) = (now_ms(), env!("CARGO_PKG_VERSION"));
    let today = now / DAY_MS;
    let Ok(Some(file)) = &mut *file else { return };
    let Some(was) = logged(file.state()) else {
        return;
    };
    if first {
        let parts = |v: &str| (v.split('.').map(|n| n.parse().unwrap_or(0))).collect::<Vec<u32>>();
        let name = match parts(&was.version).cmp(&parts(version)) {
            std::cmp::Ordering::Less => Some("update_completed"),
            std::cmp::Ordering::Greater => Some("update_rolled_back"),
            std::cmp::Ordering::Equal => None,
        };
        if let Some(name) = name {
            let props = json!({ "from": was.version });
            let new = Happened {
                name,
                at_ms: now,
                props,
            };
            logged(file.keep(&format!("version:{now}"), new));
        }
        if was.recovered {
            let (name, props) = ("recovery_completed", json!({}));
            let new = Happened {
                name,
                at_ms: now,
                props,
            };
            logged(file.keep(&format!("recovered:{now}"), new));
        }
    }
    let on_day = was.versions.get(&today).map(String::as_str);
    let on_day = match on_day {
        None => version,
        Some(one) if one == version => version,
        Some(_) => "mixed",
    };
    // Again from a little earlier: what was being written then has an older time.
    let since = (was.looked_ms - 10_000).max(was.since_ms);
    for (key, new) in logged(shared.store.telemetry_since(since)).unwrap_or_default() {
        if new.at_ms >= was.since_ms {
            logged(file.keep(&key, new));
        }
    }
    logged(file.change(|state| {
        state.versions.insert(today, on_day.into());
        state.version = version.into();
        state.recovered = false;
        state.looked_ms = now;
    }));
    // More than that is kept nowhere, so there is no use in making it.
    for day in was.next_day.max(today - KEPT_DAYS)..today {
        let (from, to) = ((day * DAY_MS).max(was.since_ms), (day + 1) * DAY_MS);
        let totals =
            (file.used(from, to)).and_then(|used| shared.store.telemetry_day(from, to, used));
        if logged(totals.and_then(|totals| file.close_day(day, totals))).is_none() {
            return;
        }
    }
}

pub(super) async fn run(shared: Arc<Shared>) {
    if shared.telemetry.to.is_none() {
        return;
    }
    let (mut first, mut rests) = (true, Rests::default());
    loop {
        look(&shared, first);
        // A daemon that is there for one command is gone before the answer comes. What it sent would
        // go again with each command after that.
        if std::mem::take(&mut first) {
            tokio::time::sleep(SETTLES).await;
        }
        if rests
            .until
            .is_none_or(|until| until <= tokio::time::Instant::now())
        {
            rests.after(send_all(&shared).await);
            shared
                .telemetry
                .failing
                .lock()
                .unwrap()
                .clone_from(&rests.why);
        }
        tokio::time::sleep(EVERY).await;
    }
}

/// How long a daemon is there before it sends anything.
const SETTLES: Duration = Duration::from_secs(3);

/// For how long nothing is sent after it did not arrive.
#[derive(Default)]
struct Rests {
    times: u32,
    until: Option<tokio::time::Instant>,
    why: Option<String>,
}

const LONGEST: Duration = Duration::from_secs(6 * 60 * 60);

/// Why it did not arrive, and for how long the service wants to be left alone, if it said that.
struct Lost(String, Option<u64>);

impl Rests {
    fn after(&mut self, sent: Result<(), Lost>) {
        let Err(Lost(why, wait)) = sent else {
            *self = Self::default();
            return;
        };
        let wait = wait.map_or_else(|| EVERY * 2u32.pow(self.times.min(10)), Duration::from_secs);
        let wait = wait.min(LONGEST);
        // Not all at once, after it was away for all of them.
        let jitter = sei_crypto::random::<1>().map_or(0, |[byte]| u32::from(byte));
        self.until = Some(tokio::time::Instant::now() + wait + wait * jitter / 512);
        self.times += 1;
        self.why = Some(why);
    }
}

/// So many events in one request, each of which can be 2 kB at most by what the contract allows.
const BATCH: u32 = 50;

/// What the service said, and when this machine's clock is wrong, by how much.
enum Answer {
    Taken(Value),
    Unknown,
    /// Another Space has this number, or the keys before this one do not lead to it.
    NotItsNumber,
    Revoked,
    Lost(Lost),
    Clock(i64),
    Batch(u64),
}

async fn ask(shared: &Shared, path: &str, purpose: &str, key: &str, body: Value) -> Answer {
    let lost = |why: &str| Answer::Lost(Lost(why.into(), None));
    let (Some(to), Some(key)) = (&shared.telemetry.to, keys::signer(key)) else {
        return lost("there is no key to sign it with");
    };
    let signed = keys::sign(&key, purpose, body.to_string());
    let (status, said) = match relay::post(shared, to, path, &signed).await {
        Ok(answer) => answer,
        Err(why) => return Answer::Lost(Lost(why, None)),
    };
    match (status, said["error"].as_str()) {
        (200, None) => Answer::Taken(said),
        (401, Some("unknown")) => Answer::Unknown,
        (403, Some("revoked")) => Answer::Revoked,
        (409, Some("number")) => Answer::NotItsNumber,
        (409, Some("batch")) if said["last"].is_u64() => {
            Answer::Batch(said["last"].as_u64().unwrap_or_default())
        }
        (400, Some("clock")) if said["now_ms"].is_i64() => {
            Answer::Clock(said["now_ms"].as_i64().unwrap_or_default() - now_ms())
        }
        _ => Answer::Lost(Lost(
            format!("the service answered {status}"),
            said["retry_after"].as_u64(),
        )),
    }
}

/// Send what waits, as long as that is allowed and gets on.
async fn send_all(shared: &Shared) -> Result<(), Lost> {
    let telemetry = &shared.telemetry;
    let mut halt = telemetry.halt.subscribe();
    let (mut skew, mut corrected) = (0, false);
    loop {
        halt.borrow_and_update();
        // Looked at anew each time: it can be forbidden meanwhile.
        if !telemetry.stops(shared).is_empty() {
            return Ok(());
        }
        let Some((state, events)) = telemetry.batch() else {
            return Ok(());
        };
        let at_ms = now_ms() + skew;
        let asked = async {
            if !state.registered {
                let body =
                    json!({ "v": 1, "at_ms": at_ms, "space": state.space, "after": state.after });
                let path = "/v1/register";
                return ask(shared, path, "sei-telemetry-register-v1", &state.key, body).await;
            }
            let body = json!({ "v": 1, "at_ms": at_ms, "batch": state.batch, "events": events });
            ask(
                shared,
                "/v1/events",
                "sei-telemetry-events-v1",
                &state.key,
                body,
            )
            .await
        };
        let answer = tokio::select! {
            answer = asked => answer,
            _ = halt.changed() => continue,
        };
        // Those are told apart once. After that, something else is wrong.
        let once = matches!(
            answer,
            Answer::Unknown | Answer::Clock(_) | Answer::Batch(_)
        );
        if once && std::mem::replace(&mut corrected, true) {
            return Err(Lost(
                "the service does not take what is right by its own word".into(),
                None,
            ));
        }
        if let Answer::Clock(by) = answer {
            skew = by;
            continue;
        }
        telemetry.answered(&shared.path, &state, &events, answer)?;
    }
}

/// As long as this is there, nothing is sent. What is on its way stops.
pub(super) struct Purging<'a>(&'a Telemetry);

impl Telemetry {
    pub fn purging(&self) -> Purging<'_> {
        self.purging.fetch_add(1, Ordering::SeqCst);
        self.purges.fetch_add(1, Ordering::SeqCst);
        self.halt.send_modify(|halt| *halt += 1);
        Purging(self)
    }
}

impl Drop for Purging<'_> {
    fn drop(&mut self) {
        self.0.purging.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Before a Session is erased here: send nothing about it any more.
pub(super) fn forget(shared: &Shared, session: AgentId) -> Result<(), SeiError> {
    if let Ok(Some(file)) = &mut *shared.telemetry.file.lock().unwrap() {
        let work = shared.store.telemetry_work(&session.to_string())?;
        file.forget(&work)?;
    }
    Ok(())
}

impl Telemetry {
    /// What to send now, and who as. Nothing, if nothing waits.
    fn batch(&self) -> Option<(TelemetryState, Vec<Value>)> {
        let mut file = self.file.lock().unwrap();
        if self.purging.load(Ordering::SeqCst) > 0 {
            return None;
        }
        let Ok(Some(file)) = &mut *file else {
            return None;
        };
        let events = logged(file.next(now_ms(), BATCH)).filter(|events| !events.is_empty())?;
        // Counted before it goes, so the same number never goes twice.
        let state = logged(file.change(|state| state.batch += u64::from(state.registered)))?;
        Some((state, events))
    }

    fn answered(
        &self,
        home: &Path,
        asked: &TelemetryState,
        events: &[Value],
        answer: Answer,
    ) -> Result<(), Lost> {
        let mut all = self.file.lock().unwrap();
        let Ok(Some(file)) = &mut *all else {
            return Ok(());
        };
        // It was turned off meanwhile, and maybe on again. This is about what is no more.
        let is_asked = match logged(file.state()) {
            Some(is) if is.key == asked.key => is.asked,
            _ => return Ok(()),
        };
        let kept = match answer {
            Answer::Lost(lost) => return Err(lost),
            Answer::Clock(_) => return Ok(()),
            Answer::Taken(_) if !asked.registered => file.change(|state| {
                state.registered = true;
                state.batch = 0;
                state.after.clear();
            }),
            Answer::Taken(answer) => {
                let said = |event: &Value| {
                    answer["results"][event["id"].as_str().unwrap_or_default()].as_str()
                };
                let these = |is: &[&str]| -> Vec<&str> {
                    let those = events
                        .iter()
                        .filter(|event| said(event).is_some_and(|s| is.contains(&s)));
                    those.filter_map(|event| event["id"].as_str()).collect()
                };
                let (over, later) = (these(&["taken", "refused"]), these(&["later"]));
                // Not for longer than a period that somebody pays for, whatever it says.
                let until = answer["until_ms"]
                    .as_i64()
                    .unwrap_or_default()
                    .clamp(now_ms(), now_ms() + 35 * DAY_MS);
                if let Err(e) = file.answered(&over, &later, until) {
                    return Err(Lost(e.to_string(), None));
                }
                return match (over.len() + later.len(), answer["retry_after"].as_u64()) {
                    (0, wait) => Err(Lost("the service took none of it".into(), wait)),
                    (_, None) => Ok(()),
                    (_, wait) => Err(Lost("the service did not take all of it".into(), wait)),
                };
            }
            Answer::Unknown => file.change(|state| state.registered = false),
            Answer::Batch(last) => file.change(|state| state.batch = last),
            Answer::Revoked => file.change(|state| state.revoked = true),
            // A new beginning, without anything of before.
            Answer::NotItsNumber => {
                let version = env!("CARGO_PKG_VERSION");
                let begun = keys::new_key().map_err(|e| e.message).and_then(|key| {
                    File::begin(home, Some(key), is_asked, now_ms(), version)
                        .map_err(|e| e.to_string())
                });
                *all = begun.map(Some);
                return Ok(());
            }
        };
        kept.map(drop).map_err(|e| Lost(e.to_string(), None))
    }
}

/// What kind of thing a command does, for those that a person means something by.
fn action(method: &str) -> Option<&'static str> {
    Some(match method {
        "agent.send" | "agent.steer" | "channel.reply" => "message",
        "feed.respond" | "gate.resolve" | "result.judge" | "work_item.allow"
        | "work_item.approve" | "work_item.cancel" | "work_item.complete" => "decision",
        "session.exec"
        | "session.resume"
        | "session.stop"
        | "agent.fork"
        | "agent.rewind"
        | "agent.switch_provider" => "session",
        "session.continue"
        | "race.pick"
        | "race.start"
        | "review.start"
        | "run.retry"
        | "work_item.copy"
        | "work_item.create"
        | "work_item.deliver"
        | "work_item.edit"
        | "work_item.follow_pull"
        | "work_item.lead"
        | "work_item.promote"
        | "work_item.run_again"
        | "work_item.schedule"
        | "work_item.update" => "work",
        "bot.change" | "bot.create" | "channel.connect" | "plugin.decide" | "project.outbound"
        | "project.register" | "project.settings" | "provider.check" | "provider.install"
        | "talk.allow" | "tool.allow" | "plugin.allow" => "setup",
        _ => return None,
    })
}

fn class(code: ErrorCode) -> Option<&'static str> {
    use ErrorCode::*;
    Some(match code {
        // The command was wrong, or came from who may not send it. Nothing failed.
        InvalidParams | Unauthorized | DeviceRevoked | ScopeForbidden => return None,
        Internal => "internal",
        Conflict | ConflictIdempotency | CardClosed | SwitchInProgress | DirtyWorktree
        | QueuePaused => "conflict",
        GateRequired | SsrfBlocked | FingerprintMismatch => "refused",
        HostUnreachable => "unreachable",
        SchemaReadOnly | StorageOutcomeUnknown | MigrationFailed => "storage",
        BudgetExceeded | RunawayCircuitOpen | RateLimited => "budget",
        ProviderPreflightFailed => "provider",
        OfflineModeBlocked => "offline",
        DaemonDraining | DaemonShuttingDown | SlowConsumer | ResyncRequired => "busy",
        Unknown => "other",
    })
}

/// What a command is about to change, as far as that cannot be told any more after it.
pub(super) async fn before(shared: &Shared, method: &str, params: &Value) -> Value {
    if shared.telemetry.to.is_none() {
        return Value::Null;
    }
    let about = |id: &Value| {
        let about = id.as_str().map(|id| shared.store.telemetry_about(id));
        about.and_then(Result::ok).flatten()
    };
    match method {
        "work_item.update" | "work_item.approve" | "work_item.cancel" => {
            about(&params["work_item_id"]).map_or(
                Value::Null,
                |about| json!({ "goal": about.goal, "draft": about.draft }),
            )
        }
        "feed.respond" => {
            use sei_types::store::FeedStore;
            let cards = shared.store.cards(None).await.unwrap_or_default();
            let card = (cards.into_iter()).find(|card| params["card_id"] == json!(card.card_id));
            card.map_or(
                Value::Null,
                |card| json!({ "card": card.kind, "task": card.work_item_id }),
            )
        }
        _ => Value::Null,
    }
}

/// Somebody sent a command, and this came of it. Those of agents and programs count in the totals only.
pub(super) fn saw(
    shared: &Shared,
    caller: Caller,
    (method, params, key): (&str, &Value, Option<&str>),
    result: Result<&Value, &SeiError>,
    before: &Value,
) {
    let telemetry = &shared.telemetry;
    let Some(action) = action(method) else { return };
    // Before it is asked whether it counts: turned off and on after that, it is of before.
    let (now, purges) = (now_ms(), telemetry.purges.load(Ordering::SeqCst));
    if telemetry.to.is_none() || !telemetry.counts(shared) {
        return;
    }
    let (surface, from) = match caller {
        Caller::Local(_) => ("local", String::new()),
        Caller::Device(device) => ("device", device.to_string()),
    };
    // Sent again with its key, it is the same command.
    let once = match key {
        Some(key) => format!("{from}:{key}"),
        None => ulid::Ulid::generate().to_string(),
    };
    let result = match result {
        Ok(result) => result,
        Err(e) => {
            if let Some(error) = class(e.code) {
                let props = json!({ "surface": surface, "action": action, "error": error });
                telemetry.keep(&format!("failed:{once}"), "operation_failed", now, props);
            }
            return;
        }
    };
    if surface == "device" {
        let (key, props) = (format!("remote:{once}"), json!({ "action": action }));
        telemetry.keep(&key, "remote_action_completed", now, props);
    }
    let since = match &*telemetry.file.lock().unwrap() {
        Ok(Some(file)) => file.state().map_or(i64::MAX, |state| state.since_ms),
        _ => return,
    };
    let about = |id: &Value| {
        let id = id.as_str()?;
        let about = shared.store.telemetry_about(id).ok().flatten()?;
        Some((id.to_owned(), about))
    };
    let work = |id: &Value| {
        let (id, about) = about(id)?;
        Some(match about.kind.as_deref() {
            Some("goal") => json!({ "goal": id }),
            _ => json!({ "task": id, "goal": about.goal }),
        })
    };
    let keep = |key: String, name, props: Option<Value>| {
        let Some(mut props) = props else { return };
        props["surface"] = json!(surface);
        if let Ok(Some(file)) = &mut *telemetry.file.lock().unwrap() {
            // What this is about can have been purged since it was looked up.
            if telemetry.purges.load(Ordering::SeqCst) != purges {
                return;
            }
            logged(file.keep(
                &key,
                Happened {
                    name,
                    at_ms: now,
                    props,
                },
            ));
        }
    };
    // Something new, under its own ID. What was there before is not new because somebody names it again.
    let new = |name: &'static str, id: &Value, props: Option<Value>| {
        if let Some((id, about)) = about(id)
            && about.created_ms >= since
        {
            keep(format!("new:{id}"), name, props);
        }
    };
    let task = &params["work_item_id"];
    let made = &result["work_item_id"];
    let once = |name: &str| format!("{name}:{once}");
    let answered = |to: &Value, what: &str, choice: &str| {
        let suggested = what == "proposal";
        match choice {
            "approve" if suggested => keep(once("answer"), "suggestion_accepted", work(to)),
            _ if suggested => keep(once("answer"), "suggestion_rejected", work(to)),
            "accept" => keep(once("answer"), "task_accepted", work(to)),
            _ => {
                let about = match what {
                    "gate" | "stopped" | "missed" | "failed" | "delivery" | "rules" => what,
                    "doubt" => "result",
                    "pull" => "pull_request",
                    "request" | "tools" => "tool",
                    _ => "other",
                };
                let answer = match choice {
                    "approve" | "again" | "arrived" | "both" | "deliver" | "done" | "holds"
                    | "keep" | "resume" | "retry" | "run" | "take" | "tidy" | "trust" => "yes",
                    "cancel" | "decline" | "deny" | "end" | "leave" | "not_arrived"
                    | "not_done" | "off" | "reject" | "stop" | "wrong" => "no",
                    _ => "other",
                };
                let props = json!({ "about": about, "answer": answer });
                keep(once("answer"), "gate_answered", Some(props));
            }
        }
    };
    let standing = |about: &str| {
        let props = json!({ "about": about });
        keep(once("standing"), "standing_answer_changed", Some(props));
    };
    match method {
        "project.register" => new("project_added", &result["project_id"], Some(json!({}))),
        "provider.check" | "provider.install" => {
            let name = params["harness"].as_str().or(params["name"].as_str());
            let name = known_harness(name);
            let props = json!({ "harness": name });
            keep(format!("harness:{name}"), "harness_configured", Some(props));
        }
        "plugin.decide" if params["approve"] == true => {
            keep(once("plugin"), "plugin_enabled", Some(json!({})));
        }
        "bot.create" => new("bot_created", &result["bot_id"], Some(json!({}))),
        "work_item.create" | "work_item.copy" | "session.continue" => {
            let props = work(made);
            let goal = props.as_ref().is_some_and(|props| props["task"].is_null());
            new(
                if goal { "goal_created" } else { "task_created" },
                made,
                props,
            );
        }
        "session.exec" => {
            // Counted by its Agent, as everything else about it is.
            let session = result["session"]["session_id"].as_str();
            let session = session.and_then(|id| id.parse::<SessionId>().ok());
            let session = &json!(session.map(SessionId::agent));
            let harness = about(session).and_then(|(_, about)| about.harness);
            let props = json!({ "session": session, "harness": harness });
            new("session_started", session, Some(props));
        }
        // Without it, somebody only looked at what that would change.
        "work_item.lead" if !params["seen"].is_null() => {
            keep(once("lead"), "task_reassigned", work(task));
        }
        "work_item.update" => {
            let changed = |list: &str| params[list].as_array().is_some_and(|all| !all.is_empty());
            let to = &params["goal_id"];
            if !to.is_null() && *to != before["goal"] {
                let props = about(task).map(|(task, _)| {
                    json!({ "relation": "goal", "task": task, "from": before["goal"], "to": to })
                });
                keep(once("goal"), "work_relationship_changed", props);
            }
            if changed("depends_on") || changed("not_depends_on") {
                let props =
                    about(task).map(|(task, _)| json!({ "relation": "dependency", "task": task }));
                keep(once("needs"), "work_relationship_changed", props);
            }
        }
        "work_item.schedule" if params["off"] != true => {
            let starts = if params["on"].is_null() {
                "time"
            } else {
                "event"
            };
            let props = work(task).map(|mut props| {
                props["starts"] = json!(starts);
                props
            });
            keep(once("patrol"), "patrol_enabled", props);
        }
        "work_item.follow_pull" if params["on"] == true => {
            let props = work(task).map(|mut props| {
                props["about"] = json!("pull_request");
                props
            });
            keep(once("follow"), "follow_up_requested", props);
        }
        "work_item.approve" if before["draft"] == true => answered(task, "proposal", "approve"),
        "work_item.cancel" if before["draft"] == true => answered(task, "proposal", "reject"),
        "work_item.complete" => answered(task, "review", "accept"),
        "work_item.allow" => standing("start_work"),
        "project.outbound" if params.get("allow").is_some() => standing("push"),
        "tool.allow" => standing("tools"),
        "plugin.allow" => standing("requests"),
        "gate.resolve" => {
            answered(
                &Value::Null,
                "gate",
                params["answer"].as_str().unwrap_or_default(),
            );
        }
        "feed.respond" => {
            let choice = params["choice"].as_str().unwrap_or_default();
            answered(
                &before["task"],
                before["card"].as_str().unwrap_or("other"),
                choice,
            );
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn nothing_is_taken_to_be_sent_while_something_is_purged() {
        let dir = tempfile::tempdir().unwrap();
        let store = StorePool::open(&dir.path().join("space")).unwrap();
        store.init_space().await.unwrap();
        let mut file = File::begin(dir.path(), Some("key".into()), false, 0, "0.2.0").unwrap();
        let (name, at_ms, props) = ("task_created", now_ms(), json!({ "task": "one" }));
        let new = Happened { name, at_ms, props };
        assert!(file.keep("one", new).unwrap());
        drop(file);
        let telemetry = Telemetry::new(dir.path(), &store, &[], &HashMap::new(), 0);
        let mut halt = telemetry.halt.subscribe();
        let (one, other) = (telemetry.purging(), telemetry.purging());
        assert!(halt.has_changed().unwrap(), "what is on its way stops");
        halt.borrow_and_update();
        drop(one);
        assert!(telemetry.batch().is_none(), "the other is not over");
        drop(other);
        assert_eq!(telemetry.batch().unwrap().1.len(), 1);
    }
}
