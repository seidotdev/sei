//! What leaves a project, as its hooks see it: who may say no is asked before it is done, and who
//! only looks is told afterwards. No approval of a person takes the place of that answer.
use super::*;
use sei_plugin::hook::{Act, Asked, Verdict};
use sei_store::PluginStore;
use sei_types::store::PluginHook;
use std::sync::atomic::{AtomicUsize, Ordering};

/// How many observations may wait, and how many are told at once.
const WAITING: usize = 100;
const AT_ONCE: usize = 2;
/// How often it is asked anew because somebody changed who is asked.
const ROUNDS: usize = 3;

pub(super) struct Guards {
    waiting: AtomicUsize,
    room: tokio::sync::Semaphore,
}

impl Default for Guards {
    fn default() -> Self {
        Self {
            waiting: AtomicUsize::new(0),
            room: tokio::sync::Semaphore::new(AT_ONCE),
        }
    }
}

/// While this is held, those who agreed are all who may say no.
pub(super) type Cleared<'a> = tokio::sync::RwLockReadGuard<'a, ()>;

async fn hooks(
    shared: &Shared,
    project: ProjectId,
    act: Act,
    vetoes: bool,
) -> Result<Vec<PluginHook>, String> {
    let all = shared.store.plugin_hooks(project).await;
    let mut all = all.map_err(|e| e.message)?;
    all.retain(|hook| hook.vetoes == vetoes && hook.acts.contains(act.name()));
    Ok(all)
}

/// Ask everybody who may say no to this. Do it only while what this returns is held.
pub(super) async fn cleared<'a>(
    shared: &'a Arc<Shared>,
    project: ProjectId,
    act: Act,
    id: &str,
    what: &Value,
) -> Result<Cleared<'a>, String> {
    let mut agreed = Vec::new();
    for _ in 0..=ROUNDS {
        let held = shared.plugins.asked.read().await;
        let now = hooks(shared, project, act, true).await?;
        if now == agreed {
            return Ok(held);
        }
        drop(held);
        let input = json!(Asked {
            act,
            id: id.to_owned(),
            what: what.clone(),
            became: None,
        });
        let mut asking = tokio::task::JoinSet::new();
        for hook in now.clone() {
            let (shared, input) = (shared.clone(), input.clone());
            asking.spawn(async move { one(&shared, project, &hook, input).await });
        }
        // The first one that does not agree is enough, and the others are not waited for.
        while let Some(said) = asking.join_next().await {
            said.map_err(|e| e.to_string())??;
        }
        agreed = now;
    }
    Err("the hooks of this project changed all the time; try again".into())
}

async fn one(
    shared: &Arc<Shared>,
    project: ProjectId,
    hook: &PluginHook,
    input: Value,
) -> Result<(), String> {
    let name = format!("{} of the plugin {}", hook.hook, hook.package);
    let cannot = |why: String| {
        format!(
            "{name} has to agree first and cannot be asked: {why}. Repair it, or end it with \
             `sei plugin unhook {}`",
            hook.id
        )
    };
    if let Some(why) = &hook.broken {
        return Err(cannot(why.clone()));
    }
    let said = plugins::told(shared, project, hook, input).await;
    match Verdict::read(&said.map_err(cannot)?) {
        Ok(Verdict::NoObjection) => Ok(()),
        Ok(Verdict::Refused(why)) => Err(format!("{name} says no: {why}")),
        Err(e) => Err(cannot(e.0)),
    }
}

/// Tell those who only look. Nobody waits for them, and what goes wrong is only written down.
pub(super) async fn observed(
    shared: &Arc<Shared>,
    project: ProjectId,
    act: Act,
    id: &str,
    what: &Value,
    state: &str,
) {
    let hooks = match hooks(shared, project, act, false).await {
        Ok(hooks) => hooks,
        Err(e) => return eprintln!("sei: nobody was told of {id}: {e}"),
    };
    let became = match state {
        "sent" => "done",
        "unknown" => "unknown",
        _ => "failed",
    };
    let input = json!(Asked {
        act,
        id: id.to_owned(),
        what: what.clone(),
        became: Some(became.into()),
    });
    for hook in hooks.into_iter().filter(|hook| hook.broken.is_none()) {
        if shared.guards.waiting.fetch_add(1, Ordering::Relaxed) >= WAITING {
            shared.guards.waiting.fetch_sub(1, Ordering::Relaxed);
            eprintln!(
                "sei: {} was not told of {id}: it is too far behind",
                hook.hook
            );
            continue;
        }
        shared.update(|life| life.turns += 1);
        let (own, input) = (shared.clone(), input.clone());
        shared.turns.lock().unwrap().spawn(async move {
            let room = own.guards.room.acquire().await;
            // How it ended is among the calls of the project.
            let _ = plugins::told(&own, project, &hook, input).await;
            drop(room);
            own.guards.waiting.fetch_sub(1, Ordering::Relaxed);
            own.update(|life| life.turns -= 1);
        });
    }
}

fn invalid(why: &str) -> SeiError {
    error(ErrorCode::InvalidParams, why)
}

pub(super) async fn add(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let hook = params["hook"].as_str().unwrap_or_default();
    let plugin = plugins::plugin_of(params)?;
    let _asked = shared.plugins.asked.write().await;
    Ok(json!(shared.store.add_plugin_hook(plugin, hook).await?))
}

pub(super) async fn end(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let hook = params["hook_id"].as_str().and_then(|id| id.parse().ok());
    let hook = hook.ok_or_else(|| invalid("a full hook ID is required"))?;
    let _asked = shared.plugins.asked.write().await;
    shared.store.end_plugin_hook(hook).await?;
    Ok(json!({}))
}

pub(super) async fn list(shared: &Shared, params: &Value) -> Result<Value, SeiError> {
    let project = plugins::project_of(params)?;
    Ok(json!({ "hooks": shared.store.plugin_hooks(project).await? }))
}
