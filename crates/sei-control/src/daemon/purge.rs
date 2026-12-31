//! Purging. The person at this machine looks at what would go, permits exactly that, and then
//! confirms it. Each is a request of its own, and nothing here does one for them.
use super::*;
use sei_store::PurgeStore;
use sei_types::{
    id::EventId,
    store::{PurgeRequest, PurgeReview, PurgeTarget, VendorCopy},
};
use sei_worker::native::Format;
use std::path::PathBuf;

pub(super) async fn ask(shared: &View, method: &str, params: &Value) -> Result<Value, SeiError> {
    let Caller::Local(uid) = shared.caller else {
        let why = "purging is only done on the Space's own machine";
        return Err(error(ErrorCode::ScopeForbidden, why));
    };
    let caller = StoreCaller::Local { uid };
    let step = params["step"].as_str().unwrap_or_default();
    // This is the client's word. It keeps scripts and agents from doing it by accident; what the
    // store asks for is the permission.
    if matches!(step, "allow" | "run") && params["interactive"] != true {
        return Err(error(
            ErrorCode::ScopeForbidden,
            "only somebody at a terminal of this machine can permit or confirm a purge, not a \
             script, a pipe or a command that an agent runs",
        ));
    }
    let target = target(shared, method, params).await?;
    let grant = match params["grant"].as_str() {
        Some(id) => Some(shared.store.purge_grant(&caller, id).await?),
        None => None,
    };
    let review = shared.store.purge_preview(&caller, &target).await?;
    let seen = params["scope_sha256"].as_str().unwrap_or_default();
    match (step, grant) {
        ("review", grant) => {
            let mut shown = json!(review);
            shown["copies"] = json!(records(shared, review.copies).await?);
            let sessions = shared.store.list_sessions().await?;
            let named = |id: &AgentId| {
                let title = sessions.iter().find(|s| s.session_id == (*id).into());
                json!({ "session_id": SessionId::from(*id), "title": title.map(|s| &s.title) })
            };
            shown["readers"] = review.scope.readers().iter().map(named).collect();
            if let PurgeTarget::Event { agent, event } = target {
                let store = shared.store.clone();
                let read = tokio::task::spawn_blocking(move || store.read_event(agent, event));
                shown["event"] = json!(read.await.map_err(internal)??);
            }
            shown["grant"] = json!(grant);
            Ok(shown)
        }
        ("allow", _) => {
            let vendor = params["vendor_transcripts"] == true;
            let given = shared.store.allow_purge(&caller, &target, seen, vendor);
            Ok(json!(given.await?))
        }
        ("run", Some(grant)) => {
            // Asked again, it is about what was confirmed then. That text is not here any more.
            let confirmed = match grant.used {
                true => grant.scope_sha256.clone(),
                false => seen.to_owned(),
            };
            let request = PurgeRequest {
                target,
                idempotency_key: grant.id.clone(),
                confirmed_scope_sha256: confirmed,
                grant: Some(grant.id),
                vendor_copies: grant.vendor_copies,
            };
            run(shared, &caller, request, review).await
        }
        _ => Err(error(
            ErrorCode::InvalidParams,
            "step must be review, allow, or run with a grant",
        )),
    }
}

async fn target(shared: &View, method: &str, params: &Value) -> Result<PurgeTarget, SeiError> {
    if method == "agent.purge" {
        let target = params["target"].as_str().unwrap_or_default();
        // Two Sessions may share a name, and a title is the text of a prompt.
        let session = target.parse().map(SessionId::agent).map_err(|_| {
            error(
                ErrorCode::InvalidParams,
                "a full Session ID is required, as `sei agents` lists it",
            )
        })?;
        let shared = params["shared"] == true;
        return Ok(PurgeTarget::Session { session, shared });
    }
    if method == "bot.erase_file" {
        let bot = bot_files::whose(shared, params).await?;
        let path = bot_files::path(params)?.to_owned();
        return Ok(PurgeTarget::File { bot, path });
    }
    if method == "project.erase_file" {
        let file = params["file"].as_str().unwrap_or_default().to_owned();
        let project = project_id(params)?;
        return Ok(PurgeTarget::Library { project, file });
    }
    let event: EventId = (params["event_id"].as_str().and_then(|id| id.parse().ok()))
        .ok_or_else(|| error(ErrorCode::InvalidParams, "a full event ID is required"))?;
    let agent = (shared.store.writer_of(event).await?).ok_or_else(|| {
        error(
            ErrorCode::InvalidParams,
            "no event outside the archives has that ID. An archived one can only go with all of \
             its Session: `sei session purge <session-id>`",
        )
    })?;
    Ok(PurgeTarget::Event { agent, event })
}

async fn run(
    shared: &View,
    caller: &StoreCaller,
    request: PurgeRequest,
    review: PurgeReview,
) -> Result<Value, SeiError> {
    let mut held = Vec::new();
    if review.scope_sha256 == request.confirmed_scope_sha256 {
        // Their processes know the text, so they end first, and none starts until it is gone.
        for reader in review.scope.readers() {
            let busy = || {
                error(
                    ErrorCode::Conflict,
                    &format!(
                        "{reader} is working and can read this; stop it with `sei stop {reader}` \
                         first, then look again"
                    ),
                )
            };
            if shared.live.lock().unwrap().contains_key(reader) {
                return Err(busy());
            }
            let gate = shared.slots.acquire(*reader);
            let mut lease = (tokio::time::timeout(crate::worker::STOP_GRACE, gate).await)
                .map_err(|_| busy())?;
            if (lease.loaded().as_ref()).is_some_and(|loaded| loaded.hold.count() > 0) {
                return Err(busy());
            }
            if let Some(loaded) = lease.loaded().take() {
                unload(shared, loaded).await;
            }
            held.push(lease);
        }
    }
    let there = hosts::held_by(shared, review.scope.readers()).await?;
    let untold = || match request.target {
        PurgeTarget::Session { session, .. } => telemetry::forget(shared, session),
        _ => Ok(()),
    };
    let quiet = shared.telemetry.purging();
    untold()?;
    let done = shared.store.purge(caller, &request).await;
    drop(held);
    // Runs and inputs that would have been told it are over.
    shared.queues.send_replace(());
    shared.alarm.notify_one();
    let done = done?;
    let cleared = finish_purges(&shared.path, &shared.store).await;
    // Again, for what was counted until it was purged.
    untold()?;
    drop(quiet);
    let indexed = shared.derived.catch_up().await;
    let finished = indexed && matches!(cleared, Ok(true));
    let workers = match request.vendor_copies {
        true => hosts::erase(shared, there).await?,
        false => (there.iter())
            .map(|(host, _)| json!({ "worker": host.name, "kept": true }))
            .collect(),
    };
    let copies = match request.vendor_copies {
        true => delete(shared, review.copies).await?,
        false => json!(records(shared, review.copies).await?),
    };
    Ok(
        json!({ "purge": done, "finished": finished, "blocked": cleared.err().map(|e| e.message), "vendor_transcripts": copies,
            "workers": workers }),
    )
}

/// Where the harnesses themselves still have it. `None`: Sei does not know where to look.
async fn records(
    shared: &Shared,
    copies: Vec<VendorCopy>,
) -> Result<Vec<(VendorCopy, Option<Vec<PathBuf>>)>, SeiError> {
    let env = shared.ambient.clone();
    let sandboxes = shared.path.join("sandboxes");
    let look = move || {
        let homes = sei_worker::sandbox::homes(&sandboxes);
        let env = |name: &str| env.get(name).cloned().or_else(|| std::env::var(name).ok());
        let find = |copy: &VendorCopy| {
            let format = Format::named(&copy.provider)?;
            let id = copy.native_id.parse().ok()?;
            let mut found = format.records(env, &id).ok()?;
            for home in &homes {
                let env = |name: &str| (name == "HOME").then(|| home.display().to_string());
                // What runs in there could have put a link in the way.
                let inside = |path: &PathBuf| {
                    let real = path.parent().and_then(|dir| sei_os::fs::full(dir).ok());
                    real.is_some_and(|dir| dir.starts_with(home))
                };
                found.extend(format.records(env, &id).ok()?.into_iter().filter(inside));
            }
            Some(found)
        };
        (copies.into_iter())
            .map(|copy| {
                let found = find(&copy);
                (copy, found)
            })
            .collect()
    };
    tokio::task::spawn_blocking(look).await.map_err(internal)
}

/// Delete them, and say for each how that went.
async fn delete(shared: &Shared, copies: Vec<VendorCopy>) -> Result<Value, SeiError> {
    let found = records(shared, copies).await?;
    let delete = move || {
        let gone = |path: PathBuf| {
            let done = match std::fs::symlink_metadata(&path) {
                Ok(at) if at.is_dir() => std::fs::remove_dir_all(&path),
                _ => std::fs::remove_file(&path),
            };
            json!({ "path": path, "error": done.err().map(|e| e.to_string()) })
        };
        let each = |(copy, paths): (VendorCopy, Option<Vec<PathBuf>>)| {
            let deleted = paths.map(|paths| paths.into_iter().map(gone).collect::<Vec<_>>());
            json!([copy, deleted])
        };
        found.into_iter().map(each).collect()
    };
    tokio::task::spawn_blocking(delete).await.map_err(internal)
}
