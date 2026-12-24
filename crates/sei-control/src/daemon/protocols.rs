//! The protocols that clients speak. Each version of each is a plugin of its own that comes with
//! this daemon, so one can be chosen, stopped or taken out while the others and all work go on.
use super::*;
use crate::{agui::AgUi, interaction::Interaction};
use rutis::host::{CtxHost, FiberView};
use sei_types::schema::DeviceKind;
use std::{collections::BTreeMap, path::Path, sync::OnceLock};
use tokio::sync::{oneshot, watch};

const FILE: &str = "protocols.json";
/// How long somebody who stops one waits for what still uses it. It is told what is left then.
const LEAVE: Duration = Duration::from_secs(5);

/// One version of a protocol, as it comes with this daemon.
#[derive(Clone, Copy)]
struct Built {
    protocol: &'static str,
    version: &'static str,
    make: fn() -> Result<Arc<dyn Interaction>, String>,
    /// A request that it has to understand before anybody else may send it one.
    sample: &'static str,
}

const SAMPLE: &str =
    r#"{"threadId":"t","runId":"r","messages":[{"id":"m","role":"user","content":"hello"}]}"#;

const BUILT: &[Built] = &[Built {
    protocol: "ag-ui",
    version: ag_ui::PROTOCOL_VERSION,
    make: || Ok(Arc::new(AgUi(ag_ui::PROTOCOL_VERSION))),
    sample: SAMPLE,
}];

/// What takes the place of a protocol in tests.
#[cfg(debug_assertions)]
const TEST: &[Built] = &[
    Built {
        protocol: "ag-ui",
        version: "1.1",
        make: || Ok(Arc::new(AgUi("1.1"))),
        sample: SAMPLE,
    },
    Built {
        protocol: "ag-ui",
        version: "1.2",
        make: || Err("it is made to fail".into()),
        sample: SAMPLE,
    },
    Built {
        protocol: "ag-ui",
        version: "1.3",
        make: || Ok(Arc::new(AgUi("1.3"))),
        // It is made, and then does not understand what it has to.
        sample: "{}",
    },
    Built {
        protocol: "ag-ui",
        version: "2.0",
        make: || Ok(Arc::new(AgUi("2.0"))),
        sample: SAMPLE,
    },
    Built {
        protocol: "plain",
        version: "1.0",
        make: || Ok(Arc::new(super::plain::Plain)),
        sample: r#"{"to":"@sei","id":"m","say":"hello"}"#,
    },
];

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Saved {
    /// What was stopped or taken out, by `name@version`, and does not come back by itself.
    #[serde(default)]
    off: BTreeMap<String, Off>,
    /// The version of a protocol for those who name none.
    #[serde(default)]
    usual: BTreeMap<String, String>,
}

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Off {
    Stopped,
    Withdrawn,
}

/// What an answer that is being told has to know of the protocol that it is told in.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Going {
    Stays,
    /// It takes nothing new.
    Leaves,
    /// Nothing more may go through it.
    Gone,
}

/// How many use a version, and whether they may go on.
#[derive(Clone)]
struct Used {
    busy: Arc<watch::Sender<usize>>,
    going: Arc<watch::Sender<Going>>,
}

struct Ready {
    what: Arc<dyn Interaction>,
    used: Used,
}

enum State {
    /// It was not needed yet.
    Idle,
    Up(Ready, FiberView),
    Failed(String),
    /// With those who used it then, if there were any.
    Off(Off, Option<Used>),
}

#[derive(Default)]
pub(super) struct Protocols {
    root: OnceLock<rutis::Ctx>,
    /// Never held while something is waited for.
    all: Mutex<Vec<(Built, State)>>,
    /// What is chosen for those who name no version.
    usual: Mutex<BTreeMap<String, String>>,
    /// One change after the other.
    changing: tokio::sync::Mutex<()>,
}

/// One request that is read and answered with a version of a protocol, which is not gone before.
pub(super) struct Using {
    pub(super) what: Arc<dyn Interaction>,
    busy: Arc<watch::Sender<usize>>,
    going: watch::Receiver<Going>,
}

impl Using {
    /// Until nothing more may be told. What is only watched can be watched again elsewhere, so
    /// that ends as soon as its protocol is to go.
    pub(super) async fn cut(&self, watched: bool) {
        let over = |going: &Going| *going == Going::Gone || (watched && *going != Going::Stays);
        let mut going = self.going.clone();
        if going.wait_for(over).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Drop for Using {
    fn drop(&mut self) {
        self.busy.send_modify(|n| *n -= 1);
    }
}

struct Instance {
    built: Built,
    ready: Mutex<Option<oneshot::Sender<Ready>>>,
}

impl rutis::Plugin for Instance {
    type Deps = ();

    async fn apply(&self, ctx: &rutis::Ctx, (): ()) -> rutis::Result {
        let built = self.built;
        let what = tokio::task::spawn_blocking(move || {
            let what = (built.make)()?;
            what.read(built.sample.as_bytes()).map_err(|e| e.message)?;
            Ok::<_, String>(what)
        });
        let busy = Arc::new(watch::channel(0).0);
        let ready = Ready {
            what: what.await?.map_err(io::Error::other)?,
            used: Used {
                busy: busy.clone(),
                going: Arc::new(watch::channel(Going::Stays).0),
            },
        };
        ctx.effect(|| async move {
            let _ = busy.subscribe().wait_for(|n| *n == 0).await;
            Ok(())
        })?;
        if let Some(told) = self.ready.lock().unwrap().take() {
            let _ = told.send(ready);
        }
        Ok(())
    }
}

fn load(space: &Path) -> io::Result<Saved> {
    match std::fs::read(space.join(FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(e) => Err(e),
    }
}

fn change(space: &Path, change: impl FnOnce(&mut Saved)) -> Result<(), SeiError> {
    let mut saved = load(space).map_err(internal)?;
    change(&mut saved);
    crate::trust::save(space, FILE, &saved).map_err(internal)
}

impl Protocols {
    /// Know what there is, and get it ready. What was taken out stays out.
    pub(super) async fn start(&self, space: &Path, _tests: bool) -> io::Result<()> {
        let saved = load(space)?;
        *self.usual.lock().unwrap() = saved.usual;
        #[cfg_attr(not(debug_assertions), allow(unused_mut))]
        let mut built = BUILT.to_vec();
        #[cfg(debug_assertions)]
        if _tests {
            built.extend(TEST);
        }
        *self.all.lock().unwrap() = (built.iter())
            .map(|one| match saved.off.get(&one.name()) {
                Some(off) => (*one, State::Off(*off, None)),
                None => (*one, State::Idle),
            })
            .collect();
        for one in built {
            if !saved.off.contains_key(&one.name())
                && let Err(why) = self.mount(one).await
            {
                eprintln!("sei: {} is not available: {why}", one.name());
            }
        }
        Ok(())
    }

    async fn mount(&self, built: Built) -> Result<(), String> {
        let root =
            (self.root).get_or_init(|| rutis::Ctx::root_with(tokio::runtime::Handle::current()));
        let (told, ready) = oneshot::channel();
        let fiber = root.plugin(Instance {
            built,
            ready: Mutex::new(Some(told)),
        });
        let made = match (&fiber).await {
            Ok(_) => ready.await.map_err(|_| "it did not get ready".to_owned()),
            Err(e) => Err(e.to_string()),
        };
        let (state, done) = match made {
            Ok(ready) => (State::Up(ready, fiber), Ok(())),
            Err(why) => {
                let _ = fiber.dispose().await;
                (State::Failed(why.clone()), Err(why))
            }
        };
        self.set(built, state);
        done
    }

    fn set(&self, built: Built, state: State) {
        let mut all = self.all.lock().unwrap();
        let one = all.iter_mut().find(|(one, _)| one.name() == built.name());
        one.expect("one that comes with this daemon").1 = state;
    }

    /// Whether this is the name of a protocol at all, whatever became of it.
    pub(super) fn known(&self, protocol: &str) -> bool {
        let all = self.all.lock().unwrap();
        all.iter().any(|(one, _)| one.protocol == protocol)
    }

    /// What reads the next request in this protocol: the version that the client names if it is
    /// there, or one that understands it.
    pub(super) fn pick(&self, protocol: &str, asked: Option<&str>) -> Result<Using, SeiError> {
        let usual = self.usual.lock().unwrap().get(protocol).cloned();
        let all = self.all.lock().unwrap();
        let up: Vec<_> = (all.iter())
            .filter_map(|(one, state)| match state {
                State::Up(ready, _) if one.protocol == protocol => Some((one, ready)),
                _ => None,
            })
            .collect();
        if up.is_empty() {
            return Err(error(
                ErrorCode::HostUnreachable,
                "no version of this protocol is available in this Space now",
            ));
        }
        let of = |version: &str| up.iter().find(|(one, _)| one.version == version);
        let usual = usual.as_deref().and_then(of).unwrap_or(&up[0]);
        let picked = match asked {
            None => usual,
            Some(asked) => (of(asked))
                .or_else(|| {
                    std::iter::once(usual)
                        .chain(&up)
                        .find(|(one, _)| major(one.version) == major(asked))
                })
                .ok_or_else(|| {
                    let spoken: Vec<_> = up.iter().map(|(one, _)| one.version).collect();
                    let message = format!("this Space speaks {protocol} {}", spoken.join(", "));
                    error(ErrorCode::InvalidParams, &message)
                })?,
        };
        let ready = picked.1;
        ready.used.busy.send_modify(|n| *n += 1);
        Ok(Using {
            what: ready.what.clone(),
            busy: ready.used.busy.clone(),
            going: ready.used.going.subscribe(),
        })
    }

    /// What a client can speak here now.
    pub(super) fn spoken(&self) -> Vec<Value> {
        let usual = self.usual.lock().unwrap().clone();
        let all = self.all.lock().unwrap();
        let mut seen = std::collections::HashSet::new();
        let up = (all.iter()).filter(|(_, state)| matches!(state, State::Up(..)));
        let up: Vec<_> = up.map(|(one, _)| one).collect();
        (up.iter())
            .map(|one| {
                let chosen = usual.get(one.protocol).filter(|chosen| {
                    (up.iter()).any(|o| o.protocol == one.protocol && o.version == **chosen)
                });
                let default = match chosen {
                    Some(chosen) => chosen == one.version,
                    None => seen.insert(one.protocol),
                };
                json!({ "protocol": one.protocol, "version": one.version, "default": default,
                    "path": format!("/{}", one.protocol) })
            })
            .collect()
    }
}

impl Built {
    fn name(&self) -> String {
        format!("{}@{}", self.protocol, self.version)
    }
}

fn major(version: &str) -> &str {
    version.split('.').next().unwrap_or(version)
}

pub(super) fn list(shared: &Shared) -> Value {
    let spoken = shared.protocols.spoken();
    let all = shared.protocols.all.lock().unwrap();
    let each = all.iter().map(|(one, state)| {
        let usual = (spoken.iter()).any(|up| {
            up["protocol"] == one.protocol && up["version"] == one.version && up["default"] == true
        });
        let used = |used: &Used| *used.busy.borrow();
        let (state, why, used) = match state {
            State::Idle => ("starting", None, 0),
            State::Up(ready, _) => ("available", None, used(&ready.used)),
            State::Failed(why) => ("failed", Some(why), 0),
            State::Off(Off::Stopped, ready) => ("stopped", None, ready.as_ref().map_or(0, used)),
            State::Off(Off::Withdrawn, ready) => {
                ("withdrawn", None, ready.as_ref().map_or(0, used))
            }
        };
        json!({ "protocol": one.protocol, "version": one.version, "state": state, "why": why,
            "default": usual, "in_use": used })
    });
    json!({ "protocols": each.collect::<Vec<_>>() })
}

/// The one that `params` names.
fn named(shared: &Shared, params: &Value) -> Result<Built, SeiError> {
    let all = shared.protocols.all.lock().unwrap();
    let name = (params["protocol"].as_str()).zip(params["version"].as_str());
    let found = name.and_then(|(protocol, version)| {
        all.iter()
            .find(|(one, _)| one.protocol == protocol && one.version == version)
    });
    let found = found.map(|(one, _)| *one);
    found.ok_or_else(|| {
        let there: Vec<_> = all.iter().map(|(one, _)| one.name()).collect();
        let message = format!("name one that comes with this Sei: {}", there.join(", "));
        error(ErrorCode::InvalidParams, &message)
    })
}

/// The one for clients that name no version, from the next request on. If it does not get ready,
/// everything stays as it was.
pub(super) async fn choose(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let built = named(shared, params)?;
    let _changing = shared.protocols.changing.lock().await;
    let up = {
        let all = shared.protocols.all.lock().unwrap();
        let state = all.iter().find(|(one, _)| one.name() == built.name());
        match state.map(|(_, state)| state) {
            Some(State::Up(..)) => true,
            Some(State::Off(..)) => {
                return Err(error(
                    ErrorCode::Conflict,
                    "it is stopped or withdrawn; restore it first",
                ));
            }
            _ => false,
        }
    };
    if !up {
        (shared.protocols.mount(built).await).map_err(|why| failed(&why))?;
    }
    change(&shared.path, |saved| {
        let version = built.version.to_owned();
        saved.usual.insert(built.protocol.to_owned(), version);
    })?;
    let mut usual = shared.protocols.usual.lock().unwrap();
    usual.insert(built.protocol.to_owned(), built.version.to_owned());
    drop(usual);
    Ok(list(shared))
}

fn failed(why: &str) -> SeiError {
    let message = format!("it did not get ready, so nothing was changed: {why}");
    error(ErrorCode::Conflict, &message)
}

/// The paired devices that a person uses.
async fn remotes(shared: &Shared) -> Result<Vec<String>, SeiError> {
    use sei_store::DeviceStore;
    let devices = shared.store.devices().await?;
    Ok((devices.into_iter())
        .filter(|one| one.revoked_at.is_none() && one.device_kind != DeviceKind::Worker)
        .map(|one| one.label)
        .collect())
}

/// Give nothing new to this one, and have it gone once nothing uses it any more. Not as long as a
/// paired device could reach the Space only through it.
pub(super) async fn stop(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let built = named(shared, params)?;
    let _changing = shared.protocols.changing.lock().await;
    let remotes = remotes(shared).await?;
    let other = {
        let all = shared.protocols.all.lock().unwrap();
        let same = |one: &Built| {
            one.protocol == built.protocol
                && one.version != built.version
                && major(one.version) == major(built.version)
        };
        all.iter().find_map(|(one, state)| match state {
            State::Up(ready, _) if same(one) => Some((one.sample, ready.what.clone())),
            _ => None,
        })
    };
    // That it is there does not say that it works.
    let works = match other {
        Some((sample, what)) => {
            let read = move || what.read(sample.as_bytes()).is_ok();
            tokio::task::spawn_blocking(read).await.unwrap_or(false)
        }
        None => false,
    };
    if !remotes.is_empty() && !works {
        let message = format!(
            "nothing else that is available speaks what these devices speak, so they could not \
             even stop anything here any more: {}. `withdraw` does it all the same",
            remotes.join(", ")
        );
        return Err(error(ErrorCode::Conflict, &message));
    }
    out(shared, built, Off::Stopped).await
}

/// Take this one out at once, whoever uses it. Only this machine's own commands need none.
pub(super) async fn withdraw(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let built = named(shared, params)?;
    let _changing = shared.protocols.changing.lock().await;
    let mut done = out(shared, built, Off::Withdrawn).await?;
    let spoken = shared.protocols.spoken();
    let same = |up: &Value| {
        up["protocol"] == built.protocol
            && up["version"].as_str().map(major) == Some(major(built.version))
    };
    if !spoken.iter().any(same) {
        done["cut_off"] = json!(remotes(shared).await?);
    }
    Ok(done)
}

async fn out(shared: &Shared, built: Built, off: Off) -> Result<Value, SeiError> {
    let (used, fiber) = {
        let mut all = shared.protocols.all.lock().unwrap();
        let one = all.iter_mut().find(|(one, _)| one.name() == built.name());
        let state = &mut one.expect("it was named").1;
        match std::mem::replace(state, State::Off(off, None)) {
            State::Up(ready, fiber) => {
                *state = State::Off(off, Some(ready.used.clone()));
                (Some(ready.used), Some(fiber))
            }
            // What was stopped can still be taken out.
            State::Off(_, used) => {
                *state = State::Off(off, used.clone());
                (used, None)
            }
            _ => (None, None),
        }
    };
    if let Some(used) = &used {
        used.going.send_replace(match off {
            Off::Stopped => Going::Leaves,
            Off::Withdrawn => Going::Gone,
        });
    }
    if let Some(fiber) = fiber {
        tokio::spawn(async move {
            let _ = fiber.dispose().await;
        });
    }
    // It is out already if this fails, and the next daemon has to be told again.
    change(&shared.path, |saved| {
        saved.off.insert(built.name(), off);
    })?;
    let mut left = 0;
    if let Some(used) = used {
        let mut busy = used.busy.subscribe();
        let _ = tokio::time::timeout(LEAVE, busy.wait_for(|n| *n == 0)).await;
        left = *used.busy.borrow();
    }
    let mut done = list(shared);
    done["in_use"] = json!(left);
    Ok(done)
}

/// Have one back that was stopped, withdrawn or failed.
pub(super) async fn restore(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let built = named(shared, params)?;
    let _changing = shared.protocols.changing.lock().await;
    let up = {
        let all = shared.protocols.all.lock().unwrap();
        (all.iter())
            .any(|(one, state)| one.name() == built.name() && matches!(state, State::Up(..)))
    };
    if !up {
        shared
            .protocols
            .mount(built)
            .await
            .map_err(|why| failed(&why))?;
    }
    change(&shared.path, |saved| {
        saved.off.remove(&built.name());
    })?;
    Ok(list(shared))
}
