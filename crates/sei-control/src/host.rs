//! `sei worker run`: this machine runs Sessions for a Space on another one. It connects there,
//! as a device that may do nothing else, and does what [`Ask`] lists. All it has is in one
//! directory: its key, sandboxes with copies of checkouts, and the Workers that work in them.
//! Models and services are reached through the Space, which keeps every credential.
use crate::update::Side;
use crate::{
    daemon::there::{Here, Met},
    provider::Providers,
    remote::{Ask, Captured, Copied, Held, Make, Said, Shown, blocking, digest},
    worker::{Post, STOP_GRACE, command},
};
use sei_link::{
    local::LinkError,
    peer::Class,
    spaces::{self, Known},
    streams::{self, Opener, Stream},
};
use sei_os::net::{UnixListener, UnixStream};
use sei_types::{error::ErrorCode, store::HostFacts};
use sei_worker::{
    carry::{self, State},
    checkout::git,
    sandbox::{self, Sandbox},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncSeekExt, AsyncWriteExt},
    process::Child,
    sync::watch,
};

/// What it calls the Space it works for.
pub const SPACE: &str = "work";
const PACKS: &str = "packs";
const PROXY: &str = "proxy.sock";
/// In each sandbox's directory, out of its reach.
const CARRIED: &str = "carried.json";
const SET_UP: &str = "set-up";
/// How long one setup command may take.
const SETUP: Duration = crate::workspace::HOOK_TIMEOUT;

/// The key that releases of Sei are signed with. A build without one takes no signature.
const RELEASE_KEY: Option<&str> = option_env!("SEI_RELEASE_KEY");

/// Whether a program is a release of Sei: `signature` is of all its bytes, by the release key.
pub fn check_release(program: &[u8], signature: &str) -> Result<(), String> {
    let key =
        RELEASE_KEY.ok_or("this build of Sei has no release key; name the file's --sha256")?;
    signed(key, program, signature)
}

fn signed(key: &str, program: &[u8], signature: &str) -> Result<(), String> {
    use data_encoding::BASE64;
    let bytes = |text: &str| BASE64.decode(text.trim().as_bytes()).unwrap_or_default();
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, bytes(key))
        .verify(program, &bytes(signature))
        .map_err(|_| "that file is not a release of Sei, or was changed since".into())
}

struct Worker {
    pid: u32,
    /// Its input and output, until they are taken.
    stdio: Mutex<Option<Stdio>>,
    /// Whether the stream to the Space is still its own, which proves the PID.
    open: AtomicBool,
    /// Whether it ended well, once it did.
    ended: watch::Receiver<Option<bool>>,
    /// Whether the Space suspended it.
    held: AtomicBool,
}

type Stdio = (tokio::process::ChildStdout, tokio::process::ChildStdin);

/// The part of the machine that work for the Space may use; all of it by default.
#[derive(Clone, Debug, Default)]
pub struct Share {
    pub cpus: Option<u32>,
    pub ram_bytes: Option<u64>,
    /// NVIDIA cards by number. Without any, a sandbox sees none.
    pub gpus: Vec<u32>,
}

impl Share {
    /// Have the sandboxes of `state` get this, and nothing beyond it.
    fn hold(&self, state: &Path) -> io::Result<()> {
        let mut limits = sandbox::Limits::default();
        if self.cpus.is_some() || self.ram_bytes.is_some() {
            use sha2::Digest;
            let id = sha2::Sha256::digest(state.as_os_str().as_encoded_bytes());
            let id = data_encoding::HEXLOWER.encode(&id[..6]);
            let slice = format!("seiworker{id}.slice");
            sei_worker::process::limit(&slice, self.cpus, self.ram_bytes)?;
            limits.slice = Some(slice);
        }
        for card in &self.gpus {
            let device = PathBuf::from(format!("/dev/nvidia{card}"));
            if !device.exists() {
                return Err(no(format!("this machine has no {}", device.display())));
            }
            limits.devices.push(device);
        }
        if !self.gpus.is_empty() {
            let shared = ["nvidiactl", "nvidia-uvm", "nvidia-uvm-tools"];
            (limits.devices).extend(shared.map(|name| Path::new("/dev").join(name)));
        }
        sandbox::limit(state, &limits)
    }
}

struct Machine {
    state: PathBuf,
    turns: u32,
    share: Share,
    workers: Mutex<HashMap<String, Arc<Worker>>>,
    /// One change to a checkout at a time, and to the history that those of a project share.
    changing: tokio::sync::Mutex<()>,
    hooks: sei_worker::hooks::Running,
    /// The connection there is now.
    space: Mutex<Option<Opener>>,
    here: Here,
    /// Another version is to go on.
    leaves: watch::Sender<bool>,
}

/// How it ended.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Stopped,
    /// Another version was chosen, which goes on once this is started again.
    Changed,
}

fn no(why: impl Into<String>) -> io::Error {
    io::Error::other(why.into())
}

fn private(dir: &Path) -> io::Result<()> {
    sei_os::fs::home(dir)
}

/// Serve the Space that this machine is paired with, for as long as `stop` does not resolve.
/// `launched`: by [`crate::daemon::there::launch`].
pub async fn run(
    state: &Path,
    turns: Option<u32>,
    share: Share,
    launched: bool,
    stop: impl Future<Output = ()>,
) -> io::Result<End> {
    if cfg!(windows) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows itself cannot work for a Space on another machine yet; pair WSL instead",
        ));
    }
    private(state)?;
    let state = state.canonicalize()?;
    let lock = File::create(state.join("lock"))?;
    lock.try_lock()
        .map_err(|_| no("another `sei worker run` uses this directory"))?;
    let config = crate::Config::read(&state)?;
    sandbox::share(&state, &config.sandbox.read)?;
    share.hold(&state)?;
    for own in [crate::daemon::TMP, Post::DIR] {
        sei_os::fs::below(&state, own)?;
    }
    if Post::at(&state, "0123456789").socket().as_os_str().len() > crate::worker::MAX_SOCKET_PATH {
        return Err(no(
            "the path of that directory is too long; choose a shorter one",
        ));
    }
    // What an earlier one had begun to send or take.
    let _ = fs::remove_dir_all(state.join(PACKS));
    private(&state.join(PACKS))?;
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let cpus = (share.cpus).map_or(cpus, |most| cpus.min(most as usize));
    let machine = Arc::new(Machine {
        turns: turns.unwrap_or(u32::try_from(cpus / 2).unwrap_or(1).max(1)),
        share,
        workers: Mutex::default(),
        changing: Default::default(),
        hooks: Default::default(),
        space: Mutex::default(),
        here: Here::new(&state, launched)?,
        leaves: watch::channel(false).0,
        state,
    });
    let _ = fs::remove_file(machine.state.join(PROXY));
    let requests = UnixListener::bind(machine.state.join(PROXY))?;
    // What a new version has to be able to do before it is one that works here.
    if machine.here.tries()
        && let Some(why) = machine.look().await?.refused
    {
        return Err(no(why));
    }
    let wanted = std::env::var(crate::daemon::CRASH).ok();
    if crate::daemon::meant(wanted.as_deref(), "works") {
        std::process::exit(99);
    }
    machine.here.good()?;
    if crate::daemon::meant(wanted.as_deref(), "alone") {
        stop.await;
        return Ok(End::Stopped);
    }
    let serving = tokio::spawn(forward(machine.clone(), requests));
    let mut leaves = machine.leaves.subscribe();
    let end = tokio::select! {
        () = stop => End::Stopped,
        why = connect(&machine) => return Err(why),
        () = brake(&machine) => End::Stopped,
        _ = leaves.wait_for(|leaves| *leaves) => End::Changed,
    };
    serving.abort();
    machine.hooks.stop_all().await;
    Ok(end)
}

/// Stay connected. Returns why it does not make sense any more.
async fn connect(machine: &Arc<Machine>) -> io::Error {
    let mut wait = Duration::from_millis(250);
    let (mut said, mut turned) = (false, None);
    let decided = |why: LinkError| {
        crate::log!(
            "sei: {why}. This machine asks no relay any more until it gets another grant or starts again. \
             Until then it looks for the Space directly."
        );
    };
    loop {
        match spaces::work(&machine.state, SPACE, &mut turned).await {
            Ok((space, known)) => {
                let known = Arc::new(known);
                let (opener, mut asked) = streams::of(space.clone());
                *machine.space.lock().unwrap() = Some(opener);
                let mut asks = false;
                while let Some(stream) = asked.recv().await {
                    // It is let in: whoever is not is asked nothing.
                    if !std::mem::replace(&mut asks, true) {
                        crate::log!("sei: connected");
                        (wait, said) = (Duration::from_millis(250), false);
                    }
                    tokio::spawn(serve(machine.clone(), known.clone(), stream));
                }
                // Whoever keeps it keeps its endpoint, which goes on asking the relay.
                *machine.space.lock().unwrap() = None;
                let why = match space.closed().await {
                    LinkError::Refused(e) if !over_some_day(e.code) => {
                        return no(e.to_string());
                    }
                    why @ LinkError::TurnedAway(_) => Some(why),
                    why => {
                        if asks {
                            crate::log!("sei: the connection ended: {why}");
                        }
                        // Said while it went on directly. Its endpoint knows that, and ends with it.
                        space.turned_away()
                    }
                };
                if let Some(why) = why {
                    decided(why);
                    turned = Some((*known).clone());
                }
            }
            Err(LinkError::Refused(e)) if !over_some_day(e.code) => {
                return no(e.to_string());
            }
            Err(why @ LinkError::TurnedAway(_)) => decided(why),
            Err(e) if turned.is_none() && !std::mem::replace(&mut said, true) => {
                crate::log!("sei: the Space is out of reach, trying again: {e}");
            }
            Err(_) => {}
        }
        let jitter = sei_crypto::random::<1>().map_or(0, |[byte]| u32::from(byte));
        tokio::time::sleep(wait + wait * jitter / 512).await;
        wait = (wait * 2).min(Duration::from_secs(15));
    }
}

/// Whether nobody has to do anything here about a refusal: the Space is offline, or something else has
/// its address for now.
fn over_some_day(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::OfflineModeBlocked | ErrorCode::FingerprintMismatch
    )
}

/// Let nothing here go on while the disk is nearly full, whether the Space is there or not.
async fn brake(machine: &Machine) {
    let floor = std::env::var(crate::daemon::FLOOR).ok();
    let mut low = false;
    loop {
        tokio::time::sleep(crate::daemon::BRAKE).await;
        let was = low;
        let floor = sei_store::sqlite::floor(floor.as_deref());
        let free = sei_store::sqlite::short_of_space(&machine.state, floor, was);
        low = matches!(free, Ok(Some(_)));
        if !low && !was {
            continue;
        }
        if low != was {
            let now = if low { "stands still" } else { "goes on" };
            crate::log!("sei: work {now}, for the room that the disk has");
        }
        let workers: Vec<_> = machine.workers.lock().unwrap().values().cloned().collect();
        for worker in workers {
            let own = worker.open.load(Ordering::Relaxed) && worker.ended.borrow().is_none();
            if own && !worker.held.load(Ordering::Relaxed) {
                let _ = sei_worker::process::suspend(worker.pid, low).await;
            }
        }
    }
}

/// Pass what the Workers ask services on to the Space.
async fn forward(machine: Arc<Machine>, requests: UnixListener) {
    loop {
        let Ok((mut near, _)) = requests.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let opener = machine.space.lock().unwrap().clone();
        tokio::spawn(async move {
            if let Some(opener) = opener
                && let Ok(mut far) = opener
                    .open(&json!({ "op": "proxy" }), Class::Terminal)
                    .await
            {
                let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
            }
        });
    }
}

/// `known` is what was known of the Space when the connection of `stream` began.
async fn serve(machine: Arc<Machine>, known: Arc<Known>, mut stream: Stream) {
    let Ok(Ok(ask)) = tokio::time::timeout(streams::SOON, streams::hear::<Ask>(&mut stream)).await
    else {
        return;
    };
    let mut after = None;
    let said = match machine.answer(ask, &known, &mut stream, &mut after).await {
        Ok(value) => Said::Ok(value),
        Err(e) => Said::Error(e.to_string()),
    };
    let said = serde_json::to_value(said).unwrap_or_default();
    if streams::say(&mut stream, &said).await.is_err() {
        return;
    }
    match after {
        None => {}
        Some(After::Leave) => {
            let _ = stream.shutdown().await;
            // The answer goes first. If it does not get there, the Space asks what is here now.
            tokio::time::sleep(Duration::from_millis(200)).await;
            machine.leaves.send_replace(true);
            return;
        }
        Some(After::Send(mut file)) => drop(tokio::io::copy(&mut file, &mut stream).await),
        Some(After::Pipe(worker, (mut from, mut to))) => {
            let (mut read, mut write) = tokio::io::split(stream);
            // Whichever side ends, the other hears of it: a Worker alone waits for a while.
            tokio::select! {
                _ = async {
                    let _ = tokio::io::copy(&mut from, &mut write).await;
                    let _ = write.shutdown().await;
                } => {}
                _ = tokio::io::copy(&mut read, &mut to) => {}
            }
            worker.open.store(false, Ordering::Relaxed);
            return;
        }
        Some(After::Join(worker, mut near)) => {
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut near).await;
            worker.open.store(false, Ordering::Relaxed);
            return;
        }
    }
    let _ = stream.shutdown().await;
}

/// What follows an answer.
enum After {
    /// End, for another version.
    Leave,
    Send(tokio::fs::File),
    Pipe(Arc<Worker>, Stdio),
    Join(Arc<Worker>, UnixStream),
}

/// A name that Sei made, for a file.
fn plain(name: &str) -> io::Result<&str> {
    let good = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric());
    good.then_some(name).ok_or_else(|| no("that is no name"))
}

impl Machine {
    async fn answer(
        self: &Arc<Self>,
        ask: Ask,
        known: &Known,
        stream: &mut Stream,
        after: &mut Option<After>,
    ) -> io::Result<Value> {
        let done = json!({});
        Ok(match ask {
            Ask::Look { space, side } => {
                // It moved, or has another address now.
                spaces::learn(&self.state, known, &space)?;
                let mut facts = self.look().await?;
                facts.updates = self.here.says(known).await;
                match self.here.meets(known, &side).await? {
                    Met::Well => {}
                    Met::Not(why) => facts.refused = facts.refused.or(Some(why)),
                    Met::Back(why) => {
                        facts.refused = Some(why);
                        *after = Some(After::Leave);
                    }
                }
                json!(facts)
            }
            Ask::Prepare { build } => json!(self.here.prepare(known, &build).await),
            Ask::Change { build } => {
                self.here.may_change(known, &build).await?;
                let _one = self.changing.lock().await;
                for id in self.held()?.workers {
                    if !self.stop(&id, Vec::new()).await {
                        return Err(no("a Worker there does not end"));
                    }
                }
                self.here.change(known, &build)?;
                *after = Some(After::Leave);
                done
            }
            Ask::Room => {
                json!({ "free_bytes": self.free()?, "updates": self.here.says(known).await })
            }
            Ask::List => {
                // The Space understood what this said, and goes on with it.
                self.here.confirmed()?;
                json!(self.held()?)
            }
            Ask::Print { program } => {
                let space = self.state.clone();
                json!(
                    blocking(move || crate::daemon::prints(&space, None, program.as_ref())).await?
                )
            }
            Ask::Offer { pack, size } => json!({ "have": self.have(&pack, size)? }),
            Ask::Put { pack, from } => {
                self.take(&pack, from, stream).await?;
                done
            }
            Ask::Pull { pack, from } => {
                let mut file = tokio::fs::File::open(self.pack(&pack)?).await?;
                file.seek(SeekFrom::Start(from)).await?;
                *after = Some(After::Send(file));
                done
            }
            Ask::Drop { pack } => {
                let _ = fs::remove_file(self.pack(&pack)?);
                done
            }
            Ask::Show { rel } => json!(self.show(&rel).await?),
            Ask::Make(make) => {
                self.make(*make).await?;
                done
            }
            Ask::Adopt { rel, state, pack } => {
                let _one = self.changing.lock().await;
                let (sandbox, pack) = (self.whole(&rel)?, self.pack(&pack)?);
                blocking(move || {
                    // Asked again after its answer was lost.
                    if noted(&sandbox).as_ref() == Some(&state)
                        && carry::state(sandbox.repo())? == state
                    {
                        return Ok(());
                    }
                    carry::unpack(sandbox.repo(), File::open(&pack)?)?;
                    carry::adopt(sandbox.repo(), &state)?;
                    note(&sandbox, &state)?;
                    let _ = fs::remove_file(pack);
                    Ok(())
                })
                .await?;
                done
            }
            Ask::Capture { rel, has } => {
                let _one = self.changing.lock().await;
                json!(self.capture(self.whole(&rel)?, has).await?)
            }
            Ask::Agree { rel, state } => {
                note(&self.whole(&rel)?, &state)?;
                done
            }
            Ask::Setup { rel, hooks } => {
                let sandbox = self.whole(&rel)?;
                let ran = (self.hooks)
                    .run_hooks(&rel, &hooks, sandbox.repo(), SETUP)
                    .await?;
                // A command that failed here failed there too, where somebody was told.
                fs::write(sandbox.note(SET_UP), "")?;
                json!({ "ran": ran.len() })
            }
            Ask::Remove { rel } => {
                let _one = self.changing.lock().await;
                self.hooks.stop(&rel, false).await;
                if let Some(sandbox) = self.sandbox(&rel)? {
                    blocking(move || sandbox.remove()).await?;
                }
                done
            }
            Ask::Start {
                id,
                given,
                window_secs,
            } => {
                let worker = self.start(plain(&id)?, given, window_secs)?;
                let stdio = worker.stdio.lock().unwrap().take().expect("just started");
                *after = Some(After::Pipe(worker, stdio));
                done
            }
            Ask::Rejoin { id } => {
                let (worker, near) = self.rejoin(plain(&id)?).await?;
                *after = Some(After::Join(worker, near));
                done
            }
            Ask::Suspend { id, on } => {
                let still = match self.at_work(&id) {
                    Some(worker) => {
                        worker.held.store(on, Ordering::Relaxed);
                        sei_worker::process::suspend(worker.pid, on).await?
                    }
                    None => return Err(no("no such Worker is connected")),
                };
                json!({ "still": still })
            }
            Ask::Kill { id } => {
                if let Some(worker) = self.at_work(&id) {
                    crate::worker::kill(worker.pid)?;
                }
                done
            }
            Ask::Stop { id, groups } => json!({ "gone": self.stop(plain(&id)?, groups).await }),
        })
    }

    /// One whose PID is certain to be its own.
    fn at_work(&self, id: &str) -> Option<Arc<Worker>> {
        let workers = self.workers.lock().unwrap();
        let worker = workers.get(id)?;
        let sure = worker.open.load(Ordering::Relaxed) && worker.ended.borrow().is_none();
        sure.then(|| worker.clone())
    }

    fn free(&self) -> io::Result<u64> {
        #[cfg(unix)]
        return sei_os::fs::free(&self.state);
        #[cfg(windows)]
        return Err(io::ErrorKind::Unsupported.into());
    }

    async fn look(&self) -> io::Result<HostFacts> {
        let mut harnesses = std::collections::BTreeMap::new();
        let providers = Providers::new(self.state.clone(), Arc::default());
        for name in ["codex", "claude", "pi", "opencode"] {
            let told = crate::daemon::program_name(name).and_then(|name| std::env::var(name).ok());
            let found = match name {
                "opencode" => providers.opencode(told.as_ref()),
                _ => providers.ready(name, told.as_ref()).await,
            };
            if let Ok(path) = found
                && !self.here.barred(name)
            {
                harnesses.insert(name.to_owned(), path.to_string_lossy().into_owned());
            }
        }
        let state = self.state.clone();
        let holds = blocking(move || sandbox::works(&state)).await;
        let memory = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let memory = memory
            .split_whitespace()
            .nth(1)
            .and_then(|kib| kib.parse::<u64>().ok());
        let memory = memory.unwrap_or(0) * 1024;
        let cpus =
            std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(1));
        let Side {
            version,
            build,
            protocol,
        } = Side::own();
        Ok(HostFacts {
            version,
            build,
            protocol,
            updates: Default::default(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            cpus: self.share.cpus.map_or(cpus, |most| most.min(cpus)),
            ram_bytes: self.share.ram_bytes.map_or(memory, |most| most.min(memory)),
            free_bytes: self.free()?,
            gpus: u32::try_from(self.share.gpus.len()).unwrap_or(0),
            harnesses,
            turns: self.turns,
            window_secs: 0,
            refused: holds.err().map(|e| e.to_string()),
        })
    }

    fn held(&self) -> io::Result<Held> {
        let list = |dir: PathBuf| fs::read_dir(dir).into_iter().flatten().flatten();
        let mut held = Held::default();
        for file in list(self.state.join(Post::DIR)) {
            let path = file.path();
            if path.extension().is_some_and(|e| e == "sock")
                && let Some(id) = path.file_stem()
            {
                held.workers.push(id.to_string_lossy().into_owned());
            }
        }
        held.workers
            .extend(self.workers.lock().unwrap().keys().cloned());
        held.workers.sort();
        held.workers.dedup();
        let all = self.state.join("sandboxes");
        for one in list(all.clone()).flat_map(|project| list(project.path())) {
            for repo in list(one.path().join("work")) {
                if let Ok(rel) = repo.path().strip_prefix(&all) {
                    held.copies.push(rel.to_string_lossy().into_owned());
                }
            }
        }
        Ok(held)
    }

    fn pack(&self, name: &str) -> io::Result<PathBuf> {
        Ok(self.state.join(PACKS).join(plain(name)?))
    }

    fn have(&self, pack: &str, size: u64) -> io::Result<u64> {
        if self.pack(pack)?.exists() {
            return Ok(size);
        }
        let part = self.pack(pack)?.with_extension("part");
        Ok(fs::metadata(part).map_or(0, |m| m.len()))
    }

    async fn take(&self, pack: &str, from: u64, stream: &mut Stream) -> io::Result<()> {
        let whole = self.pack(pack)?;
        let part = whole.with_extension("part");
        if whole.exists() {
            // Its end was not heard of, or another checkout has the same.
            tokio::io::copy(stream, &mut tokio::io::sink()).await?;
            return Ok(());
        }
        let mut options = tokio::fs::OpenOptions::new();
        let mut file = options
            .create(true)
            .truncate(false)
            .write(true)
            .open(&part)
            .await?;
        // An earlier connection may still be writing to it: whatever is wrong shows in the end.
        file.set_len(from).await?;
        file.seek(SeekFrom::Start(from)).await?;
        tokio::io::copy(stream, &mut file).await?;
        file.flush().await?;
        let mut file = file.into_std().await;
        let name = pack.to_owned();
        blocking(move || {
            // It was open for writing only.
            drop(std::mem::replace(&mut file, File::open(&part)?));
            match digest(&mut file)?.0 == name {
                true => fs::rename(part, whole),
                false => {
                    fs::remove_file(part)?;
                    Err(io::ErrorKind::UnexpectedEof.into())
                }
            }
        })
        .await
    }

    /// Where the copy that `rel` names is or would be.
    fn place(&self, rel: &str) -> io::Result<PathBuf> {
        let at = self.state.join("sandboxes").join(rel);
        let normal = |part| matches!(part, std::path::Component::Normal(_));
        if !Path::new(rel).components().all(normal) {
            return Err(no("that is no place for a checkout"));
        }
        match sei_types::sandbox::place(&at) {
            Some(place) if place.repo == at => Ok(at),
            _ => Err(no("that is no place for a checkout")),
        }
    }

    fn sandbox(&self, rel: &str) -> io::Result<Option<Sandbox>> {
        let at = self.place(rel)?;
        match at.exists() {
            true => Sandbox::of(&at),
            false => Ok(None),
        }
    }

    fn whole(&self, rel: &str) -> io::Result<Sandbox> {
        let found = self.sandbox(rel)?.filter(Sandbox::complete);
        found.ok_or_else(|| no("it has no copy of that checkout"))
    }

    async fn show(&self, rel: &str) -> io::Result<Shown> {
        let _one = self.changing.lock().await;
        let found = self.sandbox(rel)?.filter(Sandbox::complete);
        let project = rel.split('/').next().unwrap_or_default();
        let source = self.state.join("mirrors").join(format!("{project}.git"));
        blocking(move || {
            let copy = match found {
                None => None,
                Some(sandbox) => Some(Copied {
                    root: sandbox.repo().to_string_lossy().into_owned(),
                    now: carry::state(sandbox.repo())?,
                    carried: noted(&sandbox),
                    tips: carry::tips(sandbox.repo())?,
                    set_up: sandbox.note(SET_UP).exists(),
                }),
            };
            let source = match source.join("HEAD").exists() {
                true => carry::tips(&source)?,
                false => Vec::new(),
            };
            Ok(Shown { copy, source })
        })
        .await
    }

    async fn make(&self, make: Make) -> io::Result<()> {
        let _one = self.changing.lock().await;
        let at = self.place(&make.rel)?;
        if self.sandbox(&make.rel)?.is_some_and(|s| s.complete()) {
            return Ok(());
        }
        let pack = self.pack(&make.pack)?;
        let project = make.rel.split('/').next().unwrap_or_default();
        let source = self.state.join("mirrors").join(format!("{project}.git"));
        if !make
            .origin
            .values()
            .chain([&make.commit])
            .all(|id| carry::is_id(id))
        {
            return Err(no("that is no commit"));
        }
        blocking(move || {
            if !source.join("HEAD").exists() {
                fs::create_dir_all(&source)?;
                git(&source, &["init", "-q", "--bare", "--template="])?;
                git(&source, &["config", "gc.auto", "0"])?;
            }
            carry::unpack(&source, File::open(&pack)?)?;
            let refs: Vec<_> = (make.origin.iter())
                .map(|(name, id)| (format!("refs/remotes/origin/{name}"), Some(id.as_str())))
                .collect();
            carry::name(&source, &refs)?;
            for (name, value) in [
                ("remote.origin.url", &make.url),
                ("user.name", &make.name),
                ("user.email", &make.email),
            ] {
                if let Some(value) = value {
                    git(&source, &["config", name, value])?;
                }
            }
            sandbox::create(&source, &at, &make.branch, &make.commit)?;
            let _ = fs::remove_file(pack);
            Ok(())
        })
        .await
    }

    async fn capture(&self, sandbox: Sandbox, has: Vec<String>) -> io::Result<Captured> {
        let packs = self.state.join(PACKS);
        blocking(move || {
            let state = carry::state(sandbox.repo())?;
            let file = tempfile::NamedTempFile::new_in(&packs)?;
            carry::pack_state(sandbox.repo(), &state, &has, file.reopen()?)?;
            let (pack, size) = digest(&mut file.reopen()?)?;
            file.persist(packs.join(&pack))?;
            Ok(Captured { state, pack, size })
        })
        .await
    }

    fn start(&self, id: &str, given: Option<Value>, window: u64) -> io::Result<Arc<Worker>> {
        let mut values = Vec::new();
        if let Some(mut given) = given {
            // The Space's own address means nothing here.
            given["socket"] = json!(self.state.join(PROXY));
            values.push((sei_worker::proxy::VARIABLE.into(), given.to_string().into()));
        }
        let tmp = sei_os::fs::below(&self.state, crate::daemon::TMP)?.join(id);
        sei_os::fs::below(&self.state, Post::DIR)?;
        let post = Post::at(&self.state, id);
        let window = Duration::from_secs(window);
        let mut child = command(&post, &tmp, values, window, None)?.spawn()?;
        let gone = || no("the Worker exited at start");
        let pid = child.id().ok_or_else(gone)?;
        let stdio = child.stdout.take().zip(child.stdin.take());
        let (tell, ended) = watch::channel(None);
        let worker = Arc::new(Worker {
            pid,
            stdio: Mutex::new(stdio),
            open: AtomicBool::new(true),
            ended,
            held: AtomicBool::new(false),
        });
        (self.workers.lock().unwrap()).insert(id.to_owned(), worker.clone());
        tokio::spawn(clean_up(child, post, tmp, tell));
        Ok(worker)
    }

    /// Connect to a Worker whose stream ended, also one that an earlier process started here.
    async fn rejoin(&self, id: &str) -> io::Result<(Arc<Worker>, UnixStream)> {
        let post = Post::at(&self.state, id);
        let near = UnixStream::connect(post.socket())
            .await
            .map_err(|_| no("that Worker is gone"))?;
        let pid = (sei_os::net::process_of(&near)?)
            .ok_or_else(|| no("nobody knows which process that is"))?;
        // One that was suspended says nothing.
        sei_worker::process::suspend(pid, false).await?;
        let known = self.workers.lock().unwrap().get(id).cloned();
        let worker = match known.filter(|worker| worker.pid == pid) {
            Some(worker) => worker,
            None => {
                let (tell, ended) = watch::channel(None);
                let tmp = self.state.join(crate::daemon::TMP).join(id);
                tokio::spawn(async move {
                    while sei_worker::process::is_there(pid) {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    post.remove();
                    let _ = sei_worker::process::clear(&tmp).await;
                    // How it ended is not known.
                    tell.send_replace(Some(false));
                });
                let worker = Arc::new(Worker {
                    pid,
                    stdio: Mutex::default(),
                    open: AtomicBool::new(true),
                    ended,
                    held: AtomicBool::new(false),
                });
                (self.workers.lock().unwrap()).insert(id.to_owned(), worker.clone());
                worker
            }
        };
        worker.open.store(true, Ordering::Relaxed);
        Ok((worker, near))
    }

    /// Have it end, unless it does so by itself soon, and look whether all of it is gone.
    async fn stop(&self, id: &str, groups: Vec<u32>) -> bool {
        let known = self.workers.lock().unwrap().get(id).cloned();
        let worker = match known {
            Some(worker) => worker,
            None => match self.rejoin(id).await {
                Ok((worker, mut near)) => {
                    let _ = crate::worker::leave(&mut near).await;
                    worker
                }
                Err(_) => {
                    Post::at(&self.state, id).remove();
                    return true;
                }
            },
        };
        if !worker.open.load(Ordering::Relaxed)
            && let Ok(mut near) = UnixStream::connect(Post::at(&self.state, id).socket()).await
        {
            let _ = sei_worker::process::suspend(worker.pid, false).await;
            let _ = crate::worker::leave(&mut near).await;
        }
        let mut ended = worker.ended.clone();
        let mut end = async |limit| {
            let ended = tokio::time::timeout(limit, ended.wait_for(Option::is_some)).await;
            ended
                .ok()
                .map(|ended| ended.map_or(Some(false), |how| *how))
        };
        let mut how = end(STOP_GRACE).await;
        if how.is_none() {
            // It has not ended, so the PID is still its own.
            let _ = crate::worker::kill(worker.pid);
            how = end(STOP_GRACE).await;
        }
        let mut gone = how.is_some();
        if how != Some(Some(true)) {
            for group in groups {
                gone &= sei_worker::process::gone_within(group, STOP_GRACE).await;
            }
        }
        if gone {
            self.workers.lock().unwrap().remove(id);
        }
        gone
    }
}

/// Wait for a Worker's end, and remove what it leaves.
async fn clean_up(mut child: Child, post: Post, tmp: PathBuf, tell: watch::Sender<Option<bool>>) {
    let well = child.wait().await.is_ok_and(|status| status.success());
    post.remove();
    let _ = sei_worker::process::clear(&tmp).await;
    tell.send_replace(Some(well));
}

fn noted(sandbox: &Sandbox) -> Option<State> {
    serde_json::from_slice(&fs::read(sandbox.note(CARRIED)).ok()?).ok()
}

fn note(sandbox: &Sandbox, state: &State) -> io::Result<()> {
    let staged = sandbox.note("carried.new");
    fs::write(&staged, serde_json::to_vec(state)?)?;
    fs::rename(staged, sandbox.note(CARRIED))
}

#[cfg(test)]
#[test]
fn only_exactly_what_was_released_is_installed() {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let base64 = |bytes: &[u8]| data_encoding::BASE64.encode(bytes);
    let pair = |seed| Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
    let (ours, theirs) = (pair(1), pair(2));
    let key = base64(ours.public_key().as_ref());
    let by = |pair: &Ed25519KeyPair| base64(pair.sign(b"program").as_ref()) + "\n";
    assert_eq!(signed(&key, b"program", &by(&ours)), Ok(()));
    for (program, signature) in [
        (&b"program"[..], by(&theirs)),
        (b"another", by(&ours)),
        (b"program", String::new()),
    ] {
        signed(&key, program, &signature).unwrap_err();
    }
}

#[cfg(test)]
#[tokio::test]
async fn a_file_goes_on_from_where_it_was_and_counts_only_when_it_is_right() {
    use crate::remote::answer;
    use tokio::io::AsyncReadExt;
    let dir = tempfile::tempdir().unwrap();
    private(&dir.path().join(PACKS)).unwrap();
    let machine = Arc::new(Machine {
        turns: 1,
        share: Share::default(),
        workers: Mutex::default(),
        changing: Default::default(),
        hooks: Default::default(),
        space: Mutex::default(),
        here: Here::new(dir.path(), false).unwrap(),
        leaves: watch::channel(false).0,
        state: dir.path().to_owned(),
    });
    let known: Known = serde_json::from_value(json!({ "name": "", "device_key": "" })).unwrap();
    let known = Arc::new(known);
    let open = async |ask: &Ask| {
        let (mut near, far) = tokio::io::duplex(64 * 1024);
        tokio::spawn(serve(machine.clone(), known.clone(), Box::new(far)));
        streams::say(&mut near, &json!(ask)).await.unwrap();
        Box::new(near) as Stream
    };
    let said = async |ask: &Ask| {
        let mut stream = open(ask).await;
        answer(&mut stream).await.map(|said| (said, stream))
    };
    let bytes: Vec<u8> = (0..300_000_u32).map(|n| (n % 251) as u8).collect();
    let at = dir.path().join("whole");
    fs::write(&at, &bytes).unwrap();
    let (pack, size) = digest(&mut File::open(&at).unwrap()).unwrap();
    let offer = Ask::Offer {
        pack: pack.clone(),
        size,
    };
    let have = async || said(&offer).await.unwrap().0["have"].clone();
    let put = async |from: u64, bytes: &[u8]| {
        let put = Ask::Put {
            pack: pack.clone(),
            from,
        };
        let mut stream = open(&put).await;
        stream.write_all(bytes).await.unwrap();
        stream.shutdown().await.unwrap();
        answer(&mut stream).await.is_ok()
    };
    assert_eq!(have().await, 0);
    // The connection ended after a third of it.
    let part = dir.path().join(PACKS).join(&pack).with_extension("part");
    fs::write(&part, &bytes[..100_000]).unwrap();
    assert_eq!(have().await, 100_000);
    assert!(put(100_000, &bytes[100_000..]).await);
    assert_eq!(have().await, size);

    let pull = Ask::Pull {
        pack: pack.clone(),
        from: 200_000,
    };
    let (_, mut rest) = said(&pull).await.unwrap();
    let mut got = Vec::new();
    rest.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, bytes[200_000..]);

    // Another file under that name is not taken, and nothing of it is left to go on from.
    said(&Ask::Drop { pack: pack.clone() }).await.unwrap();
    assert!(!put(0, b"something else").await);
    assert_eq!(have().await, 0);
    // Nor is there a way out of its own directory.
    let id = "prj_00000000000000000000000000/0123456789abcdef/work/demo";
    for rel in [
        "..",
        "../sandboxes",
        &format!("../x/sandboxes/{id}"),
        &format!("{id}/.git"),
    ] {
        let show = Ask::Show { rel: rel.into() };
        let said = said(&show).await;
        assert!(
            said.is_err_and(|e| e.to_string().contains("no place")),
            "{rel}"
        );
    }
    assert!(said(&Ask::Show { rel: id.into() }).await.is_ok());
}
