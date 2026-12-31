//! Plugins: what each would get, which of them the user approved for which project, and each use
//! of one. A plugin never meets another one, nor this daemon: all that it asks for comes here,
//! and is held against what the user approved and against what whoever began it may do.
use super::*;
use crate::interaction::invalid;
use crate::plugin::{self, Package};
use rutis::host::{CtxHost, DisposeWaitError, FiberView};
use sei_plugin::{
    Effect, Manifest, schema,
    wire::{Call, FromPlugin, LINE, ToPlugin},
};
use sei_store::{NoteStore, PluginStore, ProjectStore, StopStore};
use sei_types::{
    id::{PluginId, ProjectId},
    store::{Plugin, PluginCall, PluginContent, PluginOutcome, StopScope},
};
use sei_worker::{
    plugin::{Room, over, start},
    process::{self, Guard},
};
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::OnceLock,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{oneshot, watch},
    time::{Instant, timeout},
};

/// How long one call may take, with all that it asks of others.
pub(super) const CALL: Duration = Duration::from_secs(300);
/// How long a program has to leave by itself once it answered, and to be gone when it is ended.
const LEAVE: Duration = Duration::from_millis(500);
const GONE: Duration = Duration::from_secs(5);
/// How long one that is asked before something is done may take. Somebody waits for that.
pub(super) const VETO: Duration = Duration::from_secs(60);
/// How long a version has to show that it can run, before it takes the place of another one.
const TRIAL: Duration = Duration::from_secs(10);
/// How long one stays ready that nobody uses. Its files are checked again after that.
const IDLE: Duration = Duration::from_secs(600);
/// How many plugins may wait for one another.
const DEEPEST: usize = 8;

/// The package that is asked about, the project it is for, and what that has of the same name.
async fn looked(
    shared: &Shared,
    params: &Value,
) -> Result<
    (
        PathBuf,
        sei_types::id::ProjectId,
        PluginContent,
        Vec<String>,
        Option<Plugin>,
    ),
    SeiError,
> {
    let path = PathBuf::from(params["path"].as_str().unwrap_or_default());
    if !path.is_absolute() {
        return Err(invalid("give the whole path of the package"));
    }
    let project = super::project_id(params)?;
    let from = path.clone();
    let package = blocking(move || plugin::open(&from)).await?;
    let unknown = package.manifest.unknown.keys().cloned().collect();
    let content = content(package);
    let there = (shared.store.plugins(Some(project)).await?.into_iter())
        .find(|there| there.content.package == content.package);
    Ok((path, project, content, unknown, there))
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> Result<T, SeiError> {
    let done = tokio::task::spawn_blocking(f).await;
    let done = done.map_err(|e| error(ErrorCode::Internal, &e.to_string()))?;
    done.map_err(|e| invalid(e.to_string()))
}

fn content(package: Package) -> PluginContent {
    PluginContent {
        asks: package.manifest.asks(),
        package: package.manifest.id.clone(),
        source: package.manifest.source.clone(),
        version: package.manifest.version.clone(),
        publisher: package.publisher,
        digest: package.digest,
        manifest: json!(package.manifest),
    }
}

/// What a package is and would get, next to what the project has now.
pub(super) async fn look(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let (_, _, new, unknown, there) = looked(shared, params).await?;
    let system = sei_plugin::manifest::system();
    let here = ["any", &system]
        .iter()
        .any(|one| new.manifest["run"].get(one).is_some());
    let continues = there
        .as_ref()
        .is_some_and(|there| new.continues(&there.content));
    let had = (there.as_ref().filter(|_| continues)).map(|there| there.content.asks.clone());
    let had = had.unwrap_or_default();
    Ok(json!({
        "plugin": new,
        "unknown": unknown,
        "here": here,
        "adds": new.asks.difference(&had).collect::<Vec<_>>(),
        "drops": had.difference(&new.asks).collect::<Vec<_>>(),
        "installed": there.map(|there| json!({
            "version": there.content.version, "digest": there.content.digest,
            "source": there.content.source, "publisher": there.content.publisher,
            "continues": continues })),
    }))
}

/// The user approves or refuses exactly what was looked at.
pub(super) async fn decide(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let (path, project, new, _, there) = looked(shared, params).await?;
    if params["digest"].as_str() != Some(&new.digest) {
        return Err(error(
            ErrorCode::Conflict,
            "this is not the package that you looked at; look at it again",
        ));
    }
    if params["approve"] != true {
        let _one = shared.plugins.changing.lock().await;
        let there = installed(shared, project).await?;
        shared.store.refuse_plugin(project, &new).await?;
        let left = drop_version(shared, &there, &new.digest).await?;
        return Ok(json!({ "refused": new.digest, "not_seen_gone": left }));
    }
    // The digest is of what is in it. Who made it is not in there, and is approved as well.
    if params["publisher"].as_str() != new.publisher.as_deref() {
        return Err(error(
            ErrorCode::Conflict,
            &match &new.publisher {
                Some(key) => format!(
                    "this package is signed with the key {key}, and that is not what you approved; \
                     look at it again"
                ),
                None => "this package is not signed by whom you approved; look at it again".into(),
            },
        ));
    }
    place(shared, path, project, &new, there, false).await
}

/// Put a later version in place that nobody looked at, if the user allowed that before.
pub(super) async fn update(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let (path, project, new, _, there) = looked(shared, params).await?;
    place(shared, path, project, &new, there, true).await
}

async fn place(
    shared: &Shared,
    path: PathBuf,
    project: ProjectId,
    new: &PluginContent,
    there: Option<Plugin>,
    by_itself: bool,
) -> Result<Value, SeiError> {
    let _one = shared.plugins.changing.lock().await;
    if by_itself {
        // Nothing of it runs before that is clear, not even alone.
        shared.store.may_update_plugin(project, new).await?;
    }
    let (space, digest) = (shared.path.clone(), new.digest.clone());
    blocking(move || plugin::unpack(&path, &digest, &space)).await?;
    let before = there.as_ref().map(|there| there.id);
    let done = async {
        // Whatever cannot even start does not take the place of what works.
        if there.is_some_and(|there| there.content.digest != new.digest) {
            tries(shared, new).await?;
        }
        let _asked = shared.plugins.asked.write().await;
        match by_itself {
            true => shared.store.update_plugin(project, new).await,
            false => shared.store.install_plugin(project, new).await,
        }
    };
    let done: Result<Plugin, SeiError> = done.await;
    // One of the same name from somebody else takes nothing over, so what the other did ends.
    let ended = match (&done, before) {
        (Ok(now), Some(before)) if now.id != before => {
            end_engines(shared, |(id, _)| *id == before).await
        }
        _ => Ok(()),
    };
    tidy(shared).await?;
    // Its work was waiting for this, or goes on with it.
    shared.alarm.notify_one();
    let mut done = json!(done?);
    // It is in place all the same.
    done["not_seen_gone"] = json!(ended.err());
    Ok(done)
}

/// The user never wants a version of before again.
pub(super) async fn refuse(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let digest = params["digest"].as_str().unwrap_or_default();
    let _one = shared.plugins.changing.lock().await;
    let project = super::project_id(params)?;
    let there = installed(shared, project).await?;
    shared.store.refuse_version(project, digest).await?;
    let left = drop_version(shared, &there, digest).await?;
    Ok(json!({ "refused": digest, "not_seen_gone": left }))
}

pub(super) async fn follow(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let on = params["on"] == true;
    shared.store.follow_plugin(plugin_of(params)?, on).await?;
    Ok(json!({}))
}

/// What plugins keep in a project, also those that were removed.
pub(super) async fn kept(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    Ok(json!({ "kept": shared.store.plugin_notes(super::project_id(params)?).await? }))
}

/// Give one plugin what the same one kept before it was removed.
pub(super) async fn restore(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let from = plugin_of(&json!({ "plugin_id": params["from"] }))?;
    (shared.store.restore_plugin_notes(plugin_of(params)?, from)).await?;
    Ok(json!({}))
}

pub(super) async fn clear(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    shared.store.clear_plugin_notes(plugin_of(params)?).await?;
    Ok(json!({}))
}

/// End what this version does right now, and delete it if nothing needs it. Returns why something
/// of it was not seen gone.
async fn drop_version(
    shared: &Shared,
    of: &[PluginId],
    digest: &str,
) -> Result<Option<String>, SeiError> {
    let mut ended = end_engines(shared, |(id, is)| of.contains(id) && is == digest).await;
    let mut up = shared.plugins.up.lock().await;
    let all: Vec<_> = up.keys().filter(|(_, of)| of == digest).cloned().collect();
    for id in all {
        match end(&up[&id].fiber).await {
            Ok(()) => drop(up.remove(&id)),
            gone => ended = ended.and(gone),
        }
    }
    drop(up);
    tidy(shared).await?;
    Ok(ended.err())
}

/// Those that the project has right now.
async fn installed(shared: &Shared, project: ProjectId) -> Result<Vec<PluginId>, SeiError> {
    let there = shared.store.plugins(Some(project)).await?;
    Ok(there.into_iter().map(|plugin| plugin.id).collect())
}

/// Whether exactly this is still installed.
pub(super) async fn stands(
    shared: &Shared,
    (id, digest): &(PluginId, String),
) -> Result<bool, SeiError> {
    let there = shared.store.plugins(None).await?;
    Ok((there.iter()).any(|plugin| plugin.id == *id && plugin.content.digest == *digest))
}

/// End the harnesses that come from such a plugin, also those that work right now. None of them
/// can begin anew once the store has no such plugin any more.
async fn end_engines(
    shared: &Shared,
    which: impl Fn(&(PluginId, String)) -> bool,
) -> Result<(), String> {
    let busy: Vec<_> = (shared.live.lock().unwrap().values())
        .filter(|turn| turn.engine.lock().unwrap().as_ref().is_some_and(&which))
        .cloned()
        .collect();
    for turn in &busy {
        turn.stop();
    }
    let all = async {
        for turn in &busy {
            let mut done = turn.done.subscribe();
            let _ = done.wait_for(Option::is_some).await;
        }
    };
    let gone = timeout(crate::cancel::LIMIT, all).await;
    super::release(shared, |loaded| {
        loaded.runtime.engine.as_ref().is_some_and(&which)
    })
    .await;
    gone.map_err(|_| {
        "a harness of this plugin was told to stop and still works; `sei estop` holds it".into()
    })
}

/// Delete what nothing needs any more.
async fn tidy(shared: &Shared) -> Result<(), SeiError> {
    let used = shared.store.plugin_versions().await?;
    let space = shared.path.clone();
    blocking(move || {
        plugin::tidy(&space, &used);
        Ok(())
    })
    .await
}

pub(super) async fn list(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let project = match &params["project_id"] {
        Value::Null => None,
        id => Some(
            (id.as_str().and_then(|id| id.parse().ok()))
                .ok_or_else(|| invalid("a full project ID is required"))?,
        ),
    };
    let mut plugins = Vec::new();
    for one in shared.store.plugins(project).await? {
        let (space, digest) = (shared.path.clone(), one.content.digest.clone());
        let intact = blocking(move || plugin::intact(&space, &digest).map(drop)).await;
        let mut one = json!(one);
        one["broken"] = json!(intact.err().map(|e| e.message));
        plugins.push(one);
    }
    let decisions = match project {
        Some(project) => shared.store.plugin_decisions(project).await?,
        None => Vec::new(),
    };
    let bindings = shared.store.plugin_bindings(project).await?;
    Ok(json!({ "plugins": plugins, "bindings": bindings, "decisions": decisions }))
}

pub(super) async fn remove(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let plugin = plugin_of(params)?;
    let _one = shared.plugins.changing.lock().await;
    let ended = {
        let _asked = shared.plugins.asked.write().await;
        shared.store.remove_plugin(plugin).await?;
        // From here on it can begin nothing. What it does now ends with it.
        end_all(&mut *shared.plugins.up.lock().await, plugin, None).await
    };
    let ended = ended.and(end_engines(shared, |(id, _)| *id == plugin).await);
    tidy(shared).await?;
    Ok(json!({ "not_seen_gone": ended.err() }))
}

#[derive(Default)]
pub(super) struct Plugins {
    /// Who may say no does not change between the last answer and what is done then.
    pub(super) asked: tokio::sync::RwLock<()>,
    /// Files and what the store says of them change together.
    changing: tokio::sync::Mutex<()>,
    /// What each installed plugin is as long as it is in use.
    root: OnceLock<rutis::Ctx>,
    up: tokio::sync::Mutex<HashMap<(PluginId, String), Up>>,
}

/// One approved version of a plugin, found intact. Its calls end before it does.
struct Up {
    generation: i64,
    ready: Ready,
    fiber: FiberView,
    used: Instant,
}

#[derive(Clone)]
struct Ready {
    ctx: rutis::Ctx,
    /// How many of its programs were not seen gone.
    busy: Arc<watch::Sender<usize>>,
}

struct Instance {
    space: PathBuf,
    digest: String,
    ready: Mutex<Option<oneshot::Sender<Ready>>>,
}

impl rutis::Plugin for Instance {
    type Deps = ();

    async fn apply(&self, ctx: &rutis::Ctx, (): ()) -> rutis::Result {
        let (space, digest) = (self.space.clone(), self.digest.clone());
        let intact = tokio::task::spawn_blocking(move || plugin::intact(&space, &digest));
        intact.await??;
        let busy = Arc::new(watch::channel(0).0);
        let ready = Ready {
            ctx: ctx.clone(),
            busy: busy.clone(),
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

/// A program that was started, until it was seen gone.
struct Busy(Arc<watch::Sender<usize>>);

impl Busy {
    fn new(busy: &Arc<watch::Sender<usize>>) -> Self {
        busy.send_modify(|n| *n += 1);
        Self(busy.clone())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

async fn end(fiber: &FiberView) -> Result<(), String> {
    match fiber.dispose_with_timeout(GONE + LEAVE).await {
        Err(DisposeWaitError::TimedOut { .. }) => Err(
            "a program of this plugin was told to end and was not seen gone, so nothing of the \
             plugin starts until it is"
                .into(),
        ),
        _ => Ok(()),
    }
}

/// End what is up of this plugin, but not what is of `but`.
async fn end_all(
    up: &mut HashMap<(PluginId, String), Up>,
    plugin: PluginId,
    but: Option<i64>,
) -> Result<(), String> {
    let old = |(id, _): &(PluginId, String), one: &Up| *id == plugin && Some(one.generation) != but;
    for (_, one) in up.iter().filter(|(id, one)| old(id, one)) {
        end(&one.fiber).await?;
    }
    up.retain(|id, one| !old(id, one));
    Ok(())
}

/// Make the plugin ready as it is approved now.
async fn ready(shared: &Shared, plugin: &Plugin) -> Result<Ready, String> {
    let mut up = shared.plugins.up.lock().await;
    end_all(&mut up, plugin.id, Some(plugin.generation)).await?;
    let id = (plugin.id, plugin.content.digest.clone());
    if let Some(there) = up.get_mut(&id) {
        there.used = Instant::now();
        return Ok(there.ready.clone());
    }
    let root = shared
        .plugins
        .root
        .get_or_init(|| rutis::Ctx::root_with(tokio::runtime::Handle::current()));
    let (told, ready) = oneshot::channel();
    let fiber = root.plugin(Instance {
        space: shared.path.clone(),
        digest: plugin.content.digest.clone(),
        ready: Mutex::new(Some(told)),
    });
    if let Err(e) = (&fiber).await {
        let _ = end(&fiber).await;
        return Err(format!("it cannot be used: {e}; install it again"));
    }
    let ready = ready.await.map_err(|_| "it did not get ready".to_owned())?;
    let one = Up {
        generation: plugin.generation,
        ready: ready.clone(),
        fiber,
        used: Instant::now(),
    };
    up.insert(id, one);
    Ok(ready)
}

/// End those that nobody used for a while.
pub(super) async fn rest(shared: &Shared) {
    let mut up = shared.plugins.up.lock().await;
    let still = |one: &Up| *one.ready.busy.borrow() == 0 && one.used.elapsed() > IDLE;
    for (_, one) in up.extract_if(|_, one| still(one)) {
        let _ = end(&one.fiber).await;
    }
}

/// End all of them with what they do. One that was not seen gone stays known, so it does not start
/// again beside itself.
pub(super) async fn stop_all(shared: &Shared) {
    let mut up = shared.plugins.up.lock().await;
    let mut ends = tokio::task::JoinSet::new();
    for (id, one) in up.iter() {
        let (id, fiber) = (id.clone(), one.fiber.clone());
        ends.spawn(async move { (id, end(&fiber).await) });
    }
    while let Some(ended) = ends.join_next().await {
        match ended {
            Ok((id, Ok(()))) => drop(up.remove(&id)),
            Ok((id, Err(why))) => crate::log!("sei: {}: {why}", id.0),
            Err(e) => crate::log!("sei: {e}"),
        }
    }
}

/// What somebody wants of a plugin, and who.
#[derive(Clone)]
pub(super) struct Asked {
    pub(super) project: ProjectId,
    /// Whose agent began it. The user did if there is none.
    pub(super) session: Option<AgentId>,
    /// The most that whoever asks may have done.
    pub(super) may: Effect,
    /// The plugins that wait for this, the first one first.
    pub(super) chain: Vec<PluginId>,
    pub(super) parent: Option<i64>,
    pub(super) capability: String,
    pub(super) version: u32,
    pub(super) input: Value,
    pub(super) limit: Duration,
    /// This plugin, whatever the project gets it from.
    pub(super) only: Option<PluginId>,
    /// This version of it, and not the one that is installed.
    pub(super) digest: Option<String>,
}

impl Asked {
    fn noted(&self, plugin: Option<&Plugin>) -> PluginCall {
        PluginCall {
            project: self.project,
            parent: self.parent,
            plugin: plugin.map(|plugin| (plugin.id, plugin.generation)),
            capability: self.capability.clone(),
            version: self.version,
            session: self.session.map(Into::into),
        }
    }
}

/// Ask, and end everything that comes of it when nobody waits for the answer any more.
pub(super) async fn ask(shared: &Arc<Shared>, asked: Asked) -> Result<Value, String> {
    let (waits, left) = oneshot::channel::<()>();
    let shared = shared.clone();
    // Apart, so that how it ended is written down whoever leaves.
    let work = tokio::spawn(async move { one(&shared, asked, left).await });
    let done = work.await.map_err(|e| e.to_string());
    drop(waits);
    done?
}

type Answer<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

fn one(shared: &Arc<Shared>, asked: Asked, left: oneshot::Receiver<()>) -> Answer<'_> {
    Box::pin(async move {
        let said = |e: SeiError| e.message;
        let refuse = async |plugin: Option<&Plugin>, why: String| {
            let noted = asked.noted(plugin);
            (shared.store.refuse_plugin_call(&noted, &why).await).map_err(said)?;
            Err(why)
        };
        let (plugin, manifest) = match find(shared, &asked).await {
            Ok(found) => found,
            Err((plugin, why)) => return refuse(plugin.as_deref(), why).await,
        };
        let ready = match ready(shared, &plugin).await {
            Ok(ready) => ready,
            Err(why) => return refuse(Some(&plugin), why).await,
        };
        // A stop that came before this ended nothing yet. One that comes later finds it.
        if let Err(why) = not_stopped(shared, &asked).await {
            return refuse(Some(&plugin), why).await;
        }
        let noted = asked.noted(Some(&plugin));
        let id = (shared.store.begin_plugin_call(&noted).await).map_err(said)?;
        let stop = async {
            tokio::select! {
                () = ready.ctx.cancelled() => "this plugin was stopped or changed",
                _ = left => "nobody waits for this any more",
                () = tokio::time::sleep(asked.limit) => "it took too long",
            }
        };
        let (outcome, note, done) = run(shared, &ready, &manifest, &plugin, &asked, id, stop).await;
        (shared
            .store
            .end_plugin_call(id, outcome, note.as_deref())
            .await)
            .map_err(said)?;
        done
    })
}

async fn not_stopped(shared: &Shared, asked: &Asked) -> Result<(), String> {
    let said = |e: SeiError| e.message;
    let stops = shared.store.stops().await.map_err(said)?;
    let whole = stops.iter().any(|stop| stop.scope == StopScope::Space);
    let own = match asked.session {
        Some(session) => shared.store.stopped(session).await.map_err(said)?,
        None => false,
    };
    match whole || own {
        true => Err("an emergency stop holds, so no plugin does anything".into()),
        false => Ok(()),
    }
}

/// The plugin that this goes to, if whoever asks may have it.
async fn find(
    shared: &Shared,
    asked: &Asked,
) -> Result<(Plugin, Arc<Manifest>), (Option<Box<Plugin>>, String)> {
    let none = |why: String| (None, why);
    not_stopped(shared, asked).await.map_err(none)?;
    let (name, version) = (&asked.capability, asked.version);
    let bound = shared.store.plugin_bindings(Some(asked.project)).await;
    let bound = (bound.map_err(|e| none(e.message))?.into_iter())
        .find(|b| b.capability == *name && b.version == version);
    let id = match (asked.only, bound) {
        (Some(id), _) => id,
        (None, Some(bound)) => match bound.broken {
            None => bound.plugin,
            Some(why) => return Err(none(why)),
        },
        (None, None) => {
            let why = format!(
                "the project gets {name} {version} from no plugin; choose one with `sei plugin bind`"
            );
            return Err(none(why));
        }
    };
    let there = shared.store.plugins(Some(asked.project)).await;
    let mut plugin = (there.map_err(|e| none(e.message))?.into_iter())
        .find(|plugin| plugin.id == id)
        .ok_or_else(|| none("there is no such plugin in this project".into()))?;
    if let Some(digest) = &asked.digest {
        let still = shared.store.approved_version(asked.project, digest).await;
        if still.map_err(|e| none(e.message))? != Some(true) {
            return Err(none("you refused the version that carries this on".into()));
        }
        let (space, digest) = (shared.path.clone(), digest.clone());
        let old = blocking(move || {
            let manifest = plugin::intact(&space, &digest)?;
            std::io::Result::Ok((digest, json!(manifest)))
        });
        (plugin.content.digest, plugin.content.manifest) =
            old.await.map_err(|e| none(e.message))?;
    }
    let no = |why: String| (Some(Box::new(plugin.clone())), why);
    let manifest: Manifest =
        serde_json::from_value(plugin.content.manifest.clone()).map_err(|e| no(e.to_string()))?;
    let capability = (manifest.does(name))
        .filter(|capability| capability.version == version)
        .ok_or_else(|| no(format!("this plugin does not offer {name} {version}")))?;
    if asked.chain.contains(&plugin.id) {
        return Err(no(
            "this plugin waits for this very answer, so it would wait for itself".into(),
        ));
    }
    if asked.chain.len() >= DEEPEST {
        return Err(no("too many plugins wait for one another".into()));
    }
    if capability.effect > asked.may {
        let why = format!("{name} can change things, and what asks for it may only read");
        return Err(no(why));
    }
    schema::fits(&capability.input, &asked.input)
        .map_err(|e| no(format!("{name} does not take this: {e}")))?;
    Ok((plugin, Arc::new(manifest)))
}

type Ended = (PluginOutcome, Option<String>, Result<Value, String>);

/// A program in a room of its own. It begins once it gets an empty line.
struct Launched {
    child: tokio::process::Child,
    guard: Guard,
    /// Where it sees its own files, and those of the project.
    place: PathBuf,
    project: Option<PathBuf>,
    own: tempfile::TempDir,
}

fn launch(
    shared: &Shared,
    digest: &str,
    program: &str,
    project: Option<&std::path::Path>,
) -> std::io::Result<Launched> {
    let own = tempfile::tempdir()?;
    let placed = start(&Room {
        space: &shared.path,
        plugin: &plugin::place(&shared.path, digest),
        program,
        project,
        own: own.path(),
    })?;
    let (child, guard) = process::start(placed.command)?;
    Ok(Launched {
        guard,
        child,
        place: placed.plugin,
        project: placed.project,
        own,
    })
}

/// Start a version that is to take the place of another one, alone and with nothing to do. Any
/// answer shows that it can run here.
async fn tries(shared: &Shared, new: &PluginContent) -> Result<(), SeiError> {
    let no = |why: &str| {
        let version = &new.version;
        invalid(format!(
            "{version} is not put in place, and the one from before stays: {why}"
        ))
    };
    let manifest: Manifest =
        serde_json::from_value(new.manifest.clone()).map_err(|e| no(&e.to_string()))?;
    if manifest.provides.is_empty() && manifest.workflows.is_empty() && manifest.hooks.is_empty() {
        return Ok(());
    }
    let stops = shared.store.stops().await?;
    if stops.iter().any(|stop| stop.scope == StopScope::Space) {
        return Err(no("an emergency stop holds"));
    }
    let system = sei_plugin::manifest::system();
    let program = manifest.program(&system);
    let program = program.ok_or_else(|| no("it has no program for this machine"))?;
    let started = launch(shared, &new.digest, program, None);
    let mut it = started.map_err(|e| no(&format!("it could not be started: {e}")))?;
    let errors = it.child.stderr.take();
    let errors = errors.map(|from| tokio::spawn(last_words(from)));
    let call = ToPlugin::Call(Call {
        capability: sei_plugin::wire::CHECK.into(),
        version: 1,
        input: json!({}),
        plugin: it.place.to_string_lossy().into_owned(),
        project: None,
    });
    let pid = it.child.id().unwrap_or_default();
    let answered = async {
        let (to, from) = (it.child.stdin.as_mut()?, it.child.stdout.as_mut()?);
        let _ = to
            .write_all(format!("\n{}\n", json!(call)).as_bytes())
            .await;
        let mut line = Vec::new();
        let mut from = BufReader::new(from).take(LINE as u64);
        from.read_until(b'\n', &mut line).await.ok()?;
        serde_json::from_slice::<FromPlugin>(&line).ok()
    };
    let mut above = None;
    let answered = tokio::select! {
        answered = timeout(TRIAL, answered) => answered.ok().flatten(),
        why = over(pid, it.own.path()) => { above = Some(why); None }
    };
    let busy = Busy::new(&Arc::new(watch::channel(0).0));
    if !gone(it.child, it.guard, busy, false).await {
        return Err(no("it was told to end and was not seen gone"));
    }
    if answered.is_some() {
        return Ok(());
    }
    let mut why = above.unwrap_or("it starts, but gives no answer").to_owned();
    if let Some(errors) = errors
        && let Ok(Ok(words)) = timeout(LEAVE, errors).await
        && !words.is_empty()
    {
        why = format!("{why}: {words}");
    }
    Err(no(&why))
}

/// Start its program, talk with it, and see it gone.
async fn run(
    shared: &Arc<Shared>,
    ready: &Ready,
    manifest: &Manifest,
    plugin: &Plugin,
    asked: &Asked,
    id: i64,
    stop: impl Future<Output = &'static str>,
) -> Ended {
    let failed = |why: String| (PluginOutcome::Failed, Some(why.clone()), Err(why));
    let system = sei_plugin::manifest::system();
    let Some(program) = manifest.program(&system) else {
        return failed(format!("it has no program for this machine ({system})"));
    };
    let project = match manifest.access.contains(&sei_plugin::Access::ProjectFiles) {
        false => None,
        true => match shared.store.project(asked.project).await {
            Ok(project) => Some(PathBuf::from(project.root_path)),
            Err(e) => return failed(e.message),
        },
    };
    let started = launch(shared, &plugin.content.digest, program, project.as_deref());
    let Launched {
        mut child,
        guard,
        place,
        project,
        own,
    } = match started {
        Ok(started) => started,
        Err(e) => return failed(format!("it could not be started: {e}")),
    };
    let busy = Busy::new(&ready.busy);
    let mut errors = child
        .stderr
        .take()
        .map(|from| tokio::spawn(last_words(from)));
    let path = |path: PathBuf| path.to_string_lossy().into_owned();
    let call = Call {
        capability: asked.capability.clone(),
        version: asked.version,
        input: asked.input.clone(),
        plugin: path(place),
        project: project.map(path),
    };
    let pid = child.id().unwrap_or_default();
    let talked = tokio::select! {
        why = over(pid, own.path()) => (PluginOutcome::Failed, Some(why.to_owned()), Err(why.to_owned())),
        done = talk(shared, manifest, plugin, asked, id, call, &mut child) => done,
        why = stop => (PluginOutcome::Cancelled, Some(why.to_owned()), Err(why.to_owned())),
    };
    let (outcome, note, mut done) = talked;
    if !gone(child, guard, busy, outcome == PluginOutcome::Done).await {
        let why = "it was told to end and was not seen gone";
        return (
            PluginOutcome::Unknown,
            Some(why.into()),
            done.and(Err(why.into())),
        );
    }
    if let (Err(why), Some(errors)) = (&mut done, &mut errors)
        && outcome == PluginOutcome::Failed
        && let Ok(Ok(words)) = timeout(LEAVE, errors).await
        && !words.is_empty()
    {
        why.push_str(&format!("\nIts last words for you:\n{words}"));
    }
    (outcome, note, done)
}

/// The end of what it says to people.
async fn last_words(mut from: impl AsyncReadExt + Unpin) -> String {
    const MOST: usize = 2000;
    let (mut kept, mut more) = (Vec::new(), [0; 4096]);
    while let Ok(n @ 1..) = from.read(&mut more).await {
        kept.extend_from_slice(&more[..n]);
        kept.drain(..kept.len().saturating_sub(MOST));
    }
    String::from_utf8_lossy(&kept).trim().to_owned()
}

/// See it gone. If it is not, it counts until it is.
async fn gone(mut child: tokio::process::Child, guard: Guard, busy: Busy, answered: bool) -> bool {
    drop((child.stdin.take(), child.stdout.take()));
    let mut left = tokio::spawn(async move {
        let leave = if answered { LEAVE } else { Duration::ZERO };
        guard.stop(leave, LEAVE).await;
        let _ = child.wait().await;
        drop(busy);
    });
    timeout(GONE, &mut left)
        .await
        .is_ok_and(|ended| ended.is_ok())
}

async fn talk(
    shared: &Arc<Shared>,
    manifest: &Manifest,
    plugin: &Plugin,
    asked: &Asked,
    id: i64,
    call: Call,
    child: &mut tokio::process::Child,
) -> Ended {
    let failed = |note: &str, why: String| (PluginOutcome::Failed, Some(note.to_owned()), Err(why));
    let wrong = |why: &str| failed(why, why.to_owned());
    let (Some(to), Some(from)) = (&mut child.stdin, &mut child.stdout) else {
        return wrong("it could not be reached");
    };
    let Some(does) = manifest.does(&asked.capability) else {
        return wrong("it does not offer this");
    };
    let mut from = BufReader::new(from);
    // The empty line lets it begin.
    let _ = to.write_all(b"\n").await;
    let mut say = Some(ToPlugin::Call(call));
    loop {
        if let Some(said) = say.take() {
            let mut line = json!(said).to_string();
            line.push('\n');
            // One that left already said why, or its end does.
            let _ = to.write_all(line.as_bytes()).await;
            let _ = to.flush().await;
        }
        let mut line = Vec::new();
        let most = LINE as u64 + 1;
        match (&mut from).take(most).read_until(b'\n', &mut line).await {
            Err(e) => return wrong(&e.to_string()),
            Ok(_) if line.len() > LINE => return wrong("it said more at once than 4 MB"),
            Ok(_) if !line.ends_with(b"\n") => return wrong("it ended without an answer"),
            Ok(_) => {}
        }
        match serde_json::from_slice(&line) {
            Err(e) => {
                let why = format!("it said something that Sei does not understand: {e}");
                return failed("it said something that Sei does not understand", why);
            }
            Ok(FromPlugin::Failed { why }) => return failed("it says that it failed", why),
            Ok(FromPlugin::Done { output }) => {
                return match schema::fits(&does.output, &output) {
                    Ok(()) => (PluginOutcome::Done, None, Ok(output)),
                    Err(e) => {
                        let why = format!("its answer is not what it promises: {e}");
                        failed("its answer is not what it promises", why)
                    }
                };
            }
            Ok(FromPlugin::Keep {
                id,
                key,
                revision,
                value,
            }) => {
                let goes_on = manifest.workflows.contains_key(&asked.capability)
                    || manifest.hooks.contains_key(&asked.capability);
                let reads = !goes_on && does.effect.min(asked.may) < Effect::Write;
                let done = match (&manifest.keeps, revision) {
                    (None, _) => Err("its plugin.json does not say that it keeps something".into()),
                    (Some(form), None) => (shared
                        .store
                        .plugin_note(plugin.id, form.version, &key)
                        .await)
                        .map(|(value, revision)| json!({ "value": value, "revision": revision }))
                        .map_err(|e| e.message),
                    (Some(_), Some(_)) if reads => {
                        Err("it was only asked to read something, so it cannot change this".into())
                    }
                    (Some(form), Some(revision)) => {
                        let value = value.as_ref();
                        let store = &shared.store;
                        (store
                            .keep_plugin_note(plugin.id, form.version, &key, value, revision)
                            .await)
                            .map(|revision| json!({ "revision": revision }))
                            .map_err(|e| e.message)
                    }
                };
                say = Some(match done {
                    Ok(output) => ToPlugin::Answer { id, output },
                    Err(why) => ToPlugin::Refused { id, why },
                });
            }
            Ok(FromPlugin::Send { id: send_id, send }) => {
                let may = does.effect.min(asked.may);
                let version = manifest
                    .requests
                    .get(&send.name)
                    .map_or(0, |one| one.version);
                let noted = PluginCall {
                    parent: Some(id),
                    capability: send.name.clone(),
                    version,
                    ..asked.noted(Some(plugin))
                };
                let (shared, project) = (shared.clone(), asked.project);
                // Apart, because this plugin may be ended while the service is at work.
                let work =
                    tokio::spawn(async move { sent(&shared, project, noted, may, send).await });
                let answer = work.await.unwrap_or_else(|e| Err(e.to_string()));
                say = Some(match answer {
                    Ok(output) => ToPlugin::Answer {
                        id: send_id,
                        output,
                    },
                    Err(why) => ToPlugin::Refused { id: send_id, why },
                });
            }
            Ok(FromPlugin::Ask {
                id: ask_id,
                capability,
                version,
                input,
            }) => {
                let known = manifest.needs.get(&capability) == Some(&version);
                let next = Asked {
                    project: asked.project,
                    session: asked.session,
                    may: does.effect.min(asked.may),
                    chain: asked.chain.iter().copied().chain([plugin.id]).collect(),
                    parent: Some(id),
                    capability,
                    version,
                    input,
                    limit: CALL,
                    only: None,
                    digest: None,
                };
                let answer = match known {
                    true => ask(shared, next).await,
                    false => {
                        let why = "its plugin.json does not say that it needs this";
                        let noted = next.noted(None);
                        match shared.store.refuse_plugin_call(&noted, why).await {
                            Ok(()) => Err(why.to_owned()),
                            Err(e) => return wrong(&e.message),
                        }
                    }
                };
                say = Some(match answer {
                    Ok(output) => ToPlugin::Answer { id: ask_id, output },
                    Err(why) => ToPlugin::Refused { id: ask_id, why },
                });
            }
        }
    }
}

/// Have a request of the plugin sent, and write down among the calls that it asked.
async fn sent(
    shared: &Arc<Shared>,
    project: ProjectId,
    noted: PluginCall,
    may: Effect,
    send: sei_plugin::request::Send,
) -> Result<Value, String> {
    use sei_plugin::request::State;
    let said = |e: SeiError| e.message;
    if may < Effect::Write {
        let why = "it was only asked to read something, so it cannot have anything sent";
        (shared.store.refuse_plugin_call(&noted, why).await).map_err(said)?;
        return Err(why.into());
    }
    let Some((plugin, _)) = noted.plugin else {
        return Err("there is no such plugin".into());
    };
    let id = (shared.store.begin_plugin_call(&noted).await).map_err(said)?;
    let new = sei_types::store::RequestDraft {
        project,
        plugin,
        operation: format!("req_{}", ulid::Ulid::generate()),
        by: sei_types::store::RequestBy::Call(noted.session.map(SessionId::agent)),
        send,
    };
    let operation = new.operation.clone();
    let became = requests::send(shared, new).await;
    let (outcome, why) = match &became {
        Ok(became) => match became.state {
            State::Unknown => (PluginOutcome::Unknown, operation),
            State::Done => (PluginOutcome::Done, operation),
            _ => (PluginOutcome::Failed, operation),
        },
        Err(why) => (PluginOutcome::Refused, why.clone()),
    };
    (shared.store.end_plugin_call(id, outcome, Some(&why)).await).map_err(said)?;
    became.map(|became| json!(became))
}

/// Have it say what comes next in a piece of work. It gets nothing done by itself.
pub(super) async fn step(
    shared: &Arc<Shared>,
    due: &sei_types::store::DueFlow,
) -> Result<Value, String> {
    let asked = Asked {
        project: due.project,
        session: None,
        may: Effect::Read,
        chain: Vec::new(),
        parent: None,
        capability: due.workflow.clone(),
        version: due.version,
        input: due.asked.clone(),
        limit: CALL,
        only: Some(due.plugin),
        digest: due.digest.clone(),
    };
    ask(shared, asked).await
}

/// Ask a hook before something is done, or tell it what was. It gets nothing done by itself.
pub(super) async fn told(
    shared: &Arc<Shared>,
    project: ProjectId,
    hook: &sei_types::store::PluginHook,
    input: Value,
) -> Result<Value, String> {
    let asked = Asked {
        project,
        session: None,
        may: Effect::Read,
        chain: Vec::new(),
        parent: None,
        capability: hook.hook.clone(),
        version: hook.version,
        input,
        limit: VETO,
        only: Some(hook.plugin),
        digest: None,
    };
    ask(shared, asked).await
}

/// The user asks a plugin for something.
pub(super) async fn call(
    stream: &mut sei_os::net::UnixStream,
    shared: &Arc<Shared>,
    id: String,
    params: &Value,
) -> bool {
    let (read, mut write) = stream.split();
    let answer = async {
        let only = plugin_of(params).ok();
        let project = match only {
            None => super::project_id(params)?,
            Some(id) => {
                let all = shared.store.plugins(None).await?;
                let there = all.into_iter().find(|plugin| plugin.id == id);
                there
                    .ok_or_else(|| invalid("there is no such plugin"))?
                    .project
            }
        };
        let (capability, version) = named(params)?;
        let asked = Asked {
            project,
            session: None,
            may: Effect::Write,
            chain: Vec::new(),
            parent: None,
            capability,
            version,
            input: params["input"].clone(),
            limit: CALL,
            only,
            digest: None,
        };
        let done = ask(shared, asked).await;
        let output = done.map_err(|why| error(ErrorCode::Conflict, &why))?;
        Ok(json!({ "output": output }))
    };
    tokio::select! {
        answer = answer => reply(&mut write, id, answer).await.is_ok(),
        () = closed(&read) => false,
    }
}

pub(super) fn plugin_of(params: &Value) -> Result<PluginId, SeiError> {
    (params["plugin_id"].as_str().and_then(|id| id.parse().ok()))
        .ok_or_else(|| invalid("a full plugin ID is required"))
}

fn named(params: &Value) -> Result<(String, u32), SeiError> {
    let name = params["capability"].as_str().unwrap_or_default().to_owned();
    let version = params["version"].as_u64().unwrap_or(1).try_into();
    let version = version.map_err(|_| invalid("version is a number"))?;
    Ok((name, version))
}

pub(super) async fn bind(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let (name, version) = named(params)?;
    let instead = params["instead"] == true;
    let plugin = plugin_of(params)?;
    (shared.store.bind_plugin(plugin, &name, version, instead)).await?;
    Ok(json!({}))
}

pub(super) async fn unbind(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let (name, version) = named(params)?;
    (shared
        .store
        .unbind_plugin(super::project_id(params)?, &name, version))
    .await?;
    Ok(json!({}))
}

pub(super) async fn calls(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let calls = shared
        .store
        .plugin_calls(super::project_id(params)?, 200)
        .await?;
    Ok(json!({ "calls": calls }))
}

/// What agents of `project` can ask plugins for, as they read it.
pub(super) async fn offered(shared: &Shared, project: ProjectId) -> Result<Vec<Value>, String> {
    let said = |e: SeiError| e.message;
    let bound = shared
        .store
        .plugin_bindings(Some(project))
        .await
        .map_err(said)?;
    let there: BTreeMap<_, _> = (shared.store.plugins(Some(project)).await.map_err(said)?)
        .into_iter()
        .map(|plugin| (plugin.id, plugin))
        .collect();
    // Of several versions the last one, which is the one that `used` takes.
    let mut all = BTreeMap::new();
    let usable = |bound: &&sei_types::store::PluginBinding| {
        bound.broken.is_none() && !bound.capability.starts_with(harnesses::PLUGIN)
    };
    for one in bound.iter().filter(usable) {
        let Some(plugin) = there.get(&one.plugin) else {
            continue;
        };
        let what = &plugin.content.manifest["provides"][&one.capability];
        let tool = json!({ "name": one.capability, "description": what["about"], "inputSchema": what["input"] });
        all.insert(&one.capability, (one.version, tool));
    }
    let listed = all.into_values().map(|(version, tool)| {
        let mut tool = sei_worker::served::listed(NAMESPACE, &tool);
        tool["version"] = json!(version);
        tool
    });
    Ok(listed.collect())
}

/// Under which name agents find what plugins offer.
pub(super) const NAMESPACE: &str = "plugin";

/// An agent asks a plugin for something.
pub(super) async fn used(
    shared: &Arc<Shared>,
    (session, project): (AgentId, ProjectId),
    capability: &str,
    input: &Value,
) -> Result<String, String> {
    let offered = offered(shared, project).await?;
    let name = format!("{NAMESPACE}/{capability}");
    let tool = (offered.into_iter().find(|tool| tool["tool"] == name))
        .ok_or("there is no such tool in the list")?;
    if input.is_null() {
        return Ok(tool.to_string());
    }
    let asked = Asked {
        project,
        session: Some(session),
        may: Effect::Write,
        chain: Vec::new(),
        parent: None,
        capability: capability.to_owned(),
        version: tool["version"]
            .as_u64()
            .and_then(|v| v.try_into().ok())
            .unwrap_or(1),
        input: input.clone(),
        limit: CALL,
        only: None,
        digest: None,
    };
    ask(shared, asked).await.map(|output| output.to_string())
}
