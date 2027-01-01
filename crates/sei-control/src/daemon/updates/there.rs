//! A machine that runs Sessions for a Space on another one, and which version of Sei it has. The Space
//! names one. Whether that comes is decided here: somebody at this machine has to have agreed, it has to
//! be signed, and something has to start this again if it does not work. No program and no command comes
//! from the Space.
use super::*;
use crate::programs::Chosen;
use crate::remote::Bringing;
use crate::update::{Channel, Side, Version, higher};
use sei_link::identity::{read_private, write_private};
use sei_link::spaces::{self, Known};
use sei_types::store::HostUpdates;
use serde::{Deserialize, Serialize};
use std::ffi::OsString;

const FILE: &str = "change.json";
/// So often the new version is started before it counts as one that does not work.
const STARTS: u32 = 3;
/// What a version ends with when another one was chosen.
pub const CHANGED: u8 = 75;
/// So long after a look that said no, nobody looks again.
const AGAIN: i64 = 10 * 60 * 1000;

/// What the version that left wrote down. It is there until the Space goes on with the new one.
#[derive(Debug, Serialize, Deserialize)]
struct Change {
    old: Chosen,
    old_build: String,
    old_protocol: u32,
    build: String,
    version: String,
    starts: u32,
    /// The new one can do here what does not need the Space. From then on that it is alone says
    /// nothing against it.
    good: bool,
}

fn changing(home: &Path) -> Option<Change> {
    match read_private(&home.join(FILE)) {
        Ok(change) => Some(change),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => {
            crate::log!("sei: which version was here before cannot be told: {e}");
            None
        }
    }
}

fn keep(home: &Path, change: &Change) -> io::Result<()> {
    write_private(&home.join(FILE), change, true)
}

fn over(home: &Path) -> io::Result<()> {
    match std::fs::remove_file(home.join(FILE)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn text(e: SeiError) -> io::Error {
    io::Error::other(e.message)
}

/// Have the one of before go on, and the new one not come again.
fn go_back(home: &Path, change: &Change, why: &str) -> io::Result<()> {
    let _one = alone_in(home)?;
    let mut state = State::read(home)?;
    if (state.unsafe_now(Some(&change.old_build), &change.old.version)).is_some() {
        return Err(io::Error::other(format!(
            "{why}. The version before it is not safe any more either, so somebody has to install \
             another one here"
        )));
    }
    crate::handover::never_again(&mut state, (change.version.clone(), change.build.clone()));
    if let Some(failed) = state.failed.get_mut(&change.build) {
        failed.why = why.into();
    }
    state.write(home)?;
    programs::restore(home, &change.old).map_err(text)?;
    over(home)?;
    crate::log!("sei: {why}. Version {} goes on.", change.old.version);
    Ok(())
}

/// Whether this version may run Sessions for the Space.
pub(crate) enum Met {
    Well,
    Not(String),
    /// It may not, and the one before could. That one is chosen again.
    Back(String),
}

pub(crate) struct Here {
    updates: Arc<Updates>,
    launched: bool,
    /// The build that did not come last, why, and when.
    last: Arc<Mutex<Option<(String, String, i64)>>>,
}

fn updates(home: &Path) -> io::Result<Updates> {
    let offline = crate::Config::read(home)?.offline;
    let offline = Arc::new(std::sync::atomic::AtomicBool::new(offline));
    let ambient = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
    Updates::new(home, None, &ambient.collect(), offline, false).map_err(text)
}

impl Here {
    pub fn new(home: &Path, launched: bool) -> io::Result<Self> {
        Ok(Self {
            updates: Arc::new(updates(home)?),
            launched,
            last: Arc::default(),
        })
    }

    /// Whether this is a new version of which nobody knows yet that it works here.
    pub fn tries(&self) -> bool {
        let own = programs::own_build();
        changing(&self.updates.home).is_some_and(|change| own == Some(&change.build))
    }

    pub fn good(&self) -> io::Result<()> {
        match changing(&self.updates.home) {
            Some(change) if !change.good => {
                let good = true;
                keep(&self.updates.home, &Change { good, ..change })
            }
            _ => Ok(()),
        }
    }

    /// The Space goes on with this version.
    pub fn confirmed(&self) -> io::Result<()> {
        over(&self.updates.home)
    }

    pub fn barred(&self, harness: &str) -> bool {
        self.updates.barred(harness).is_some()
    }

    /// Whether somebody here agreed with the Space that `known` leads to, and has not taken that back.
    fn agreed(&self, state: &State, known: &Known) -> bool {
        let pairing = known.pairing_id().ok();
        pairing.is_some() && state.pairing == pairing
    }

    /// Why nothing comes here from the Space, whichever it names.
    async fn stops(&self, known: &Known) -> Result<(), String> {
        let state = self.updates.state().map_err(|e| e.message)?;
        if !self.agreed(&state, known) {
            return Err(
                "nobody at that machine agreed that it takes the versions of this Space; `sei worker \
                 allow-updates` there does"
                    .into(),
            );
        }
        if !self.launched {
            return Err("`sei worker run` has to be started there again first".into());
        }
        if self.updates.offline() {
            return Err("that machine is offline for everything but its Space".into());
        }
        recovers().await.map_err(str::to_owned)
    }

    pub async fn says(&self, known: &Known) -> HostUpdates {
        let state = self.updates.state().unwrap_or_default();
        let dead = state.failed.values().find(|failed| failed.dead);
        HostUpdates {
            allowed: self.agreed(&state, known),
            why: self.stops(known).await.err(),
            went_back: dead.map(|failed| failed.why.clone()),
        }
    }

    fn rests(&self, since: Option<i64>) -> bool {
        since.is_some_and(|at| (0..self.updates.paced(AGAIN)).contains(&(now_ms() - at)))
    }

    /// Whether this version may work for a Space that has `side`. What is signed about that is asked for
    /// if it is not known, and only where somebody agreed.
    pub async fn meets(&self, known: &Known, side: &Side) -> io::Result<Met> {
        let own = Side::own();
        let mut state = self.updates.state().map_err(text)?;
        let mut works = state.works(side, &own);
        if works.is_err()
            && self.agreed(&state, known)
            && !self.updates.offline()
            && !self.rests(state.tried_ms)
            && let Ok(_busy) = self.updates.busy.try_lock()
        {
            let _ = tokio::time::timeout(ANSWER, look(&self.updates, None)).await;
            state = self.updates.state().map_err(text)?;
            works = state.works(side, &own);
        }
        let Err(why) = works else {
            return Ok(Met::Well);
        };
        let home = &self.updates.home;
        if let Some(change) =
            changing(home).filter(|change| own.build.as_ref() == Some(&change.build))
        {
            let old = Side {
                version: change.old.version.clone(),
                build: Some(change.old_build.clone()),
                protocol: change.old_protocol,
            };
            if state.works(side, &old).is_ok() && go_back(home, &change, &why).is_ok() {
                return Ok(Met::Back(why));
            }
        }
        Ok(Met::Not(why))
    }

    /// Begin to bring `build`, or say how far that is.
    pub async fn prepare(&self, known: &Known, build: &str) -> Bringing {
        if let Err(why) = self.stops(known).await {
            return Bringing::Not(why);
        }
        let state = match self.updates.state() {
            Ok(state) => state,
            Err(e) => return Bringing::Not(e.message),
        };
        if let Some(failed) = state.failed.get(build).filter(|failed| failed.dead) {
            return Bringing::Not(failed.why.clone());
        }
        let Ok(busy) = self.updates.busy.clone().try_lock_owned() else {
            return Bringing::Going;
        };
        if (state.ready.as_ref()).is_some_and(|ready| ready.build == build)
            && next(&self.updates).is_ok()
        {
            return Bringing::There;
        }
        if let Some((of, why, at)) = &*self.last.lock().unwrap()
            && of == build
            && self.rests(Some(*at))
        {
            return Bringing::Not(why.clone());
        }
        let (updates, last, build) = (self.updates.clone(), self.last.clone(), build.to_owned());
        tokio::spawn(async move {
            let _busy = busy;
            let done = fetch(&updates, &build).await;
            *last.lock().unwrap() = done.err().map(|why| (build, why, now_ms()));
        });
        Bringing::Going
    }

    /// Whether `build` may take over here now. What was signed when it came may not hold any more.
    pub async fn may_change(&self, known: &Known, build: &str) -> io::Result<()> {
        self.stops(known).await.map_err(io::Error::other)?;
        let _busy = (self.updates.busy.try_lock()).map_err(|_| io::Error::other(BUSY))?;
        let said = tokio::time::timeout(ANSWER, look(&self.updates, None)).await;
        let said = said.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?;
        signed_as(&said.map_err(text)?, &self.updates, build).map_err(io::Error::other)?;
        self.here(known, build).map(drop)
    }

    /// The version in use and its build, if `build` can take over from it.
    fn here(&self, known: &Known, build: &str) -> io::Result<(Chosen, String)> {
        let state = self.updates.state().map_err(text)?;
        if !self.agreed(&state, known) {
            return Err(io::Error::other(
                "somebody at that machine took back that it changes",
            ));
        }
        if !(state.ready.as_ref()).is_some_and(|ready| ready.build == build) {
            return Err(io::Error::other("that version is not there"));
        }
        next(&self.updates).map_err(text)?;
        let (old, old_build) = programs::now(&self.updates.home).map_err(text)?;
        match programs::own_build() == Some(&old_build) {
            true => Ok((old, old_build)),
            false => Err(io::Error::other(
                "the file of the version in use there was replaced or removed, so nothing could go \
                 back to it. That ends when `sei worker run` is started again",
            )),
        }
    }

    /// Have `build` be the one that is started next. No Worker is left.
    pub fn change(&self, known: &Known, build: &str) -> io::Result<()> {
        let (old, old_build) = self.here(known, build)?;
        let home = &self.updates.home;
        let ready = self.updates.state().map_err(text)?.ready;
        let ready = ready.ok_or_else(|| io::Error::other("that version is not there"))?;
        keep(
            home,
            &Change {
                old,
                old_build,
                old_protocol: update::PROTOCOL,
                build: ready.build,
                version: ready.version,
                starts: 0,
                good: false,
            },
        )?;
        programs::take_ready(home, build).map_err(text)?;
        let taken = self.updates.change(|state| {
            (state.ready, state.approved, state.waits) = (None, None, None);
        });
        taken.map_err(text)
    }
}

/// The release that `build` is, if this machine takes it.
fn signed_as(said: &Signed, updates: &Arc<Updates>, build: &str) -> Result<Release, String> {
    let release = said.releases.iter().find(|release| release.build == build);
    let release = release.ok_or("that is no signed version of Sei for this kind of machine")?;
    let state = updates.state().map_err(|e| e.message)?;
    let version = &release.version;
    if let Some(why) = state.against(release, &own()) {
        return Err(format!(
            "that machine does not take version {version}: {why}"
        ));
    }
    if agreed(&state, release).is_err() {
        return Err(format!(
            "version {version} asks for more than the one in use: {}. `sei worker allow-updates --agree \
             {version}` there agrees to that",
            release.needs.join("; ")
        ));
    }
    Ok(release.clone())
}

async fn fetch(updates: &Arc<Updates>, build: &str) -> Result<(), String> {
    let said = look(updates, None).await.map_err(|e| e.message)?;
    if let Some(release) = said.releases.iter().find(|release| release.build == build) {
        // So that somebody here can agree to what it asks for.
        let named = updates.change(|state| state.found = Some(release.clone()));
        named.map_err(|e| e.message)?;
    }
    let release = signed_as(&said, updates, build)?;
    if metered(updates).await {
        return Err("the network of that machine may cost something".into());
    }
    bring(updates, &release, None).await
}

/// Whether whatever started the launcher of this starts it again, also after the machine started anew.
async fn recovers() -> Result<(), &'static str> {
    const NONE: &str = "nothing would start it there again if a new version did not work. Have the \
                        machine's service manager run `sei worker run`, with `Restart=on-failure`, and \
                        enable that service";
    if cfg!(debug_assertions) && std::env::var("SEI_TEST_RECOVERER").is_ok_and(|is| is == "1") {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        let groups = std::fs::read_to_string("/proc/self/cgroup").map_err(|_| NONE)?;
        let own = groups.lines().find_map(|line| line.strip_prefix("0::"));
        let own = own.ok_or(NONE)?;
        let unit = own.rsplit('/').find(|part| part.ends_with(".service"));
        let unit = unit.ok_or(NONE)?;
        let mut ask = tokio::process::Command::new("systemctl");
        ask.args(own.contains("/user@").then_some("--user"))
            .args(["show", "-p", "MainPID,Restart,UnitFileState", "--", unit])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let said = tokio::time::timeout(Duration::from_secs(10), ask.output()).await;
        let said = said.ok().and_then(Result::ok).ok_or(NONE)?.stdout;
        let said = String::from_utf8_lossy(&said);
        let is = |name: &str, one_of: &[&str]| {
            let value = said.lines().find_map(|line| line.strip_prefix(name));
            value.is_some_and(|value| one_of.contains(&value))
        };
        let launcher = std::os::unix::process::parent_id().to_string();
        // Some other service may only have led to this.
        if is("MainPID=", &[&launcher])
            && is("Restart=", &["always", "on-failure"])
            && is("UnitFileState=", &["enabled"])
        {
            return Ok(());
        }
    }
    Err(NONE)
}

/// What somebody at this machine says about the versions of its Space.
pub enum Allow {
    Not,
    Yes {
        preview: bool,
        least: Option<String>,
        /// The version of which it is fine that it asks for more.
        agree: Option<String>,
    },
}

pub fn allow(home: &Path, what: Allow) -> io::Result<()> {
    let wrong = |why: String| io::Error::new(io::ErrorKind::InvalidInput, why);
    let known = (spaces::list(home)?.into_iter()).find(|known| known.name == crate::host::SPACE);
    let known = known.ok_or_else(|| wrong("this machine has joined no Space yet".into()))?;
    let updates = updates(home)?;
    let Allow::Yes {
        preview,
        least,
        agree,
    } = what
    else {
        updates
            .change(|state| {
                (state.policy, state.pairing) = (Some(Policy::Off), None);
                (state.ready, state.approved) = (None, None);
                state.agreed.clear();
            })
            .map_err(text)?;
        return programs::discard(home).map_err(text);
    };
    if let Some(least) = least
        .as_ref()
        .filter(|least| Version::read(least).is_none())
    {
        return Err(wrong(format!("{least} is no version of Sei")));
    }
    let state = updates.state().map_err(text)?;
    let agree = agree.map(|version| {
        let found = state
            .found
            .as_ref()
            .filter(|found| found.version == version);
        found.map(|found| found.build.clone()).ok_or_else(|| {
            wrong(format!(
                "the Space did not name version {version} here, so there is nothing to agree to"
            ))
        })
    });
    let agree = agree.transpose()?;
    let pairing = known.pairing_id()?;
    programs::no_older(home).map_err(text)?;
    updates
        .change(|state| {
            state.policy = Some(Policy::Auto);
            state.pairing = Some(pairing);
            state.channel = match preview {
                true => Channel::Preview,
                false => Channel::Stable,
            };
            state.least = higher(state.least.take(), least);
            state.agreed.extend(agree);
        })
        .map_err(text)
}

/// Whether [`launch`] is what runs a Worker here.
pub fn launches(home: &Path) -> bool {
    !matches!(programs::id(home), Ok(None))
}

/// Run the version that was chosen for this machine, with the arguments of this one, and see each change
/// to another through. Returns what this is to end with.
pub async fn launch(home: &Path, stop: impl Future<Output = ()>) -> io::Result<u8> {
    let lock = std::fs::File::create(home.join("launcher.lock"))?;
    lock.try_lock()
        .map_err(|_| io::Error::other("another `sei worker run` uses this directory"))?;
    // A person installed a newer one.
    programs::no_older(home).map_err(text)?;
    let mut stop = std::pin::pin!(stop);
    loop {
        if let Some(mut change) = changing(home).filter(|change| !change.good) {
            if change.starts >= STARTS {
                let why = format!("version {} of Sei did not work here", change.version);
                go_back(home, &change, &why)?;
                continue;
            }
            change.starts += 1;
            keep(home, &change)?;
        }
        let program = match programs::start(home) {
            Ok(program) => program,
            Err(e) => {
                let trying = changing(home).filter(|change| !change.good);
                if let Some(change) = trying {
                    go_back(home, &change, &e.message)?;
                    continue;
                }
                let state = State::known(home)?;
                let own = env!("CARGO_PKG_VERSION");
                if let Some(why) = state.unsafe_now(programs::own_build(), own) {
                    return Err(io::Error::other(format!(
                        "{}. This one, version {own}, does not go on instead: {why}. Somebody has to \
                         install another one here",
                        e.message
                    )));
                }
                crate::log!("sei: {}. This one goes on.", e.message);
                programs::choose(home).map_err(text)?;
                None
            }
        };
        let program = program.map_or_else(std::env::current_exe, Ok)?;
        let args = std::env::args_os()
            .skip(1)
            .chain([OsString::from("--launched")]);
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        // Not left in there: to wait for it closes that, and then it ends.
        let alive = child.stdin.take();
        let ended = tokio::select! {
            ended = child.wait() => ended?,
            () = &mut stop => {
                // It ends with this.
                drop(alive);
                if tokio::time::timeout(Duration::from_secs(10), child.wait()).await.is_err() {
                    child.kill().await?;
                }
                return Ok(0);
            }
        };
        let code = ended.code();
        if code == Some(CHANGED.into()) {
            continue;
        }
        let fell = code.is_none_or(|code| code == 101);
        match changing(home) {
            Some(change) if code != Some(0) && (fell || !change.good) => {
                let good = false;
                keep(home, &Change { good, ..change })?;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            _ => return Ok(code.and_then(|code| u8::try_from(code).ok()).unwrap_or(1)),
        }
    }
}
