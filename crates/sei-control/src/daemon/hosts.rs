//! The machines that run Sessions for this Space. Each connects by itself, as a device that can
//! do nothing else. What it is asked for, and how files get there, is in [`crate::remote`].
use super::{updates::fleet, *};
use crate::interaction::invalid;
use crate::remote::{Ask, Copy, Held as There, Remote, Wins, ask_over, parsed};
use crate::update::Side;
use sei_link::streams::{self, Stream};
use sei_store::{HostStore, WorkspaceStore};
use sei_types::{
    id::{DeviceId, HostId},
    store::{DelegatedSession, HostCopy, HostFacts, HostView},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How often what a machine has is compared with what it still needs.
const TIDY: Duration = Duration::from_secs(600);

/// Work with the machine that connected as `device` until it leaves.
pub(super) async fn serve(shared: Arc<Shared>, opener: streams::Opener, device: DeviceId) {
    match meet(&shared, &opener, device).await {
        Err(e) => crate::log!("sei: a Worker that connected cannot be used: {e}"),
        Ok((host, name, mut seen)) => {
            let mut moved = shared.hosts.moved.subscribe();
            let mut tidied = tokio::time::Instant::now();
            loop {
                tokio::select! {
                    () = opener.closed() => break,
                    _ = moved.changed() => {}
                    () = tokio::time::sleep(shared.updates.every()) => {
                        if let Err(e) = again(&shared, &opener, (device, host), &mut seen).await {
                            crate::log!("sei: what {name} can do now was not learned: {e}");
                        }
                        if tidied.elapsed() < TIDY {
                            continue;
                        }
                    }
                }
                tidied = tokio::time::Instant::now();
                if let Err(e) = tidy(&shared, host, &name).await {
                    crate::log!("sei: what {name} has was not looked through: {e}");
                }
            }
            if shared.hosts.left(host)
                && let Err(e) = shared.store.host_down(Some(host)).await
            {
                crate::log!("sei: that {name} left was not noted: {}", e.message);
            }
        }
    }
}

/// The one thing a machine may ask for: to have a Worker's request passed on, which carries a
/// permission of its own.
pub(super) async fn forward(space: &Path, mut stream: Stream) {
    let head = tokio::time::timeout(streams::SOON, streams::hear::<Value>(&mut stream)).await;
    if !matches!(head, Ok(Ok(head)) if head["op"] == "proxy") {
        return;
    }
    // A harness that is only tried out there asks the model that Sei plays.
    let trial = format!(" /llm/{}/", harnesses::TRIAL);
    let mut start = Vec::new();
    while start.len() < 1024 && !start.contains(&b'\n') {
        match stream.read_buf(&mut start).await {
            Ok(1..) => {}
            _ => return,
        }
    }
    let line = start.split(|b| *b == b'\n').next().unwrap_or_default();
    let to = match String::from_utf8_lossy(line).contains(&trial) {
        true => harnesses::SOCKET,
        false => proxy::SOCKET,
    };
    if let Ok(mut near) = UnixStream::connect(space.join(to)).await
        && near.write_all(&start).await.is_ok()
    {
        let _ = tokio::io::copy_bidirectional(&mut stream, &mut near).await;
    }
}

/// What a machine said of itself last, and what that came to, which is noted.
struct Seen {
    said: HostFacts,
    noted: HostFacts,
}

fn failed(e: SeiError) -> io::Error {
    io::Error::other(e.message)
}

async fn look(
    shared: &Arc<Shared>,
    opener: &streams::Opener,
    device: DeviceId,
) -> io::Result<HostFacts> {
    let space = network::greeting(shared, device).await.map_err(failed)?;
    let side = Side::own();
    let (said, _) = ask_over(opener, &Ask::Look { space, side }).await?;
    let mut said: HostFacts = parsed(said)?;
    said.window_secs = u32::try_from(shared.away().as_secs()).unwrap_or(u32::MAX);
    if said.os != "linux" && !cfg!(debug_assertions) {
        said.refused = Some("only Linux machines can run Sessions for another one now".into());
    }
    Ok(said)
}

/// What it has may have changed, and what is known about its version.
async fn again(
    shared: &Arc<Shared>,
    opener: &streams::Opener,
    (device, host): (DeviceId, HostId),
    seen: &mut Seen,
) -> io::Result<()> {
    if fleet::leaves(&shared.updates, host) {
        return Ok(());
    }
    if seen.noted.refused.is_some() {
        seen.said = look(shared, opener, device).await?;
    } else {
        let (room, _) = ask_over(opener, &Ask::Room).await?;
        if let Some(free) = room["free_bytes"].as_u64() {
            seen.said.free_bytes = free;
            if (shared.store.host_room(host, free).await).map_err(failed)? {
                look_again(shared).await;
            }
        }
        seen.said.updates = serde_json::from_value(room["updates"].clone()).unwrap_or_default();
    }
    let facts = fleet::judge(&shared.updates, &seen.said);
    // The room alone is noted above, when it makes a difference.
    seen.noted.free_bytes = facts.free_bytes;
    if facts == seen.noted || !opener.is_open() || fleet::leaves(&shared.updates, host) {
        return Ok(());
    }
    shared.hosts.does(host, facts.harnesses.clone());
    shared.store.host_up(device, &facts).await.map_err(failed)?;
    seen.noted = facts;
    look_again(shared).await;
    Ok(())
}

async fn meet(
    shared: &Arc<Shared>,
    opener: &streams::Opener,
    device: DeviceId,
) -> io::Result<(HostId, String, Seen)> {
    let said = look(shared, opener, device).await?;
    let mut facts = fleet::judge(&shared.updates, &said);
    // It gets nothing new until what it still had is settled.
    let refused = facts.refused.clone();
    facts.refused = Some(refused.clone().unwrap_or_else(|| "just connected".into()));
    let host = shared.store.host_up(device, &facts).await.map_err(failed)?;
    (shared.hosts).arrived(host, opener.clone(), facts.harnesses.clone());
    let all = shared.store.hosts().await.map_err(failed)?;
    let name = all.into_iter().find(|view| view.host_id == Some(host));
    let name = name.map_or_else(|| host.to_string(), |view| view.name);
    if let Err(e) = tidy(shared, host, &name).await {
        crate::log!("sei: what {name} has was not looked through: {e}");
    }
    facts.refused = refused;
    if !opener.is_open() {
        return Err(io::Error::other("it left again"));
    }
    shared.store.host_up(device, &facts).await.map_err(failed)?;
    look_again(shared).await;
    let noted = facts;
    Ok((host, name, Seen { said, noted }))
}

/// Have what waits for a machine tried again.
pub(super) async fn look_again(shared: &Arc<Shared>) {
    shared.update(|life| life.resting = true);
    shared.alarm.notify_one();
    queue::pump_all(shared).await;
}

/// End Workers there that no turn has any more, bring back what was changed since both sides had
/// the same, and remove copies that are not needed. It can be done as often as wanted.
async fn tidy(shared: &Shared, host: HostId, name: &str) -> io::Result<()> {
    let failed = |e: SeiError| io::Error::other(e.message);
    let remote = shared.remote(host);
    let there: There = parsed(remote.ask(&Ask::List).await?)?;
    for id in there.workers {
        let of = |session: &AgentId| session.to_string().ends_with(&id);
        let idle = async || {
            let session = shared.slots.keys().into_iter().find(of)?;
            let mut lease = shared.slots.try_acquire(&session)?;
            Some((lease.loaded().as_mut()).is_some_and(|loaded| loaded.runtime.alive()))
        };
        let at_work = shared.live.lock().unwrap().keys().any(of);
        // One that is kept for the next turn answers here. Nobody waits for any other.
        if at_work || idle().await.unwrap_or(false) {
            continue;
        }
        let groups = Vec::new();
        let gone = remote
            .ask(&Ask::Stop {
                id: id.clone(),
                groups,
            })
            .await?;
        if gone["gone"] != true {
            crate::log!("sei: an earlier Worker on {name} did not end");
        }
    }
    let all = shared.path.join("sandboxes");
    let root = |rel: &String| all.join(rel).to_string_lossy().into_owned();
    let roots = there.copies.iter().map(root).collect();
    let copies = shared.store.copies(host, roots).await.map_err(failed)?;
    for rel in there.copies {
        let root = root(&rel);
        // One that nothing here knows is left alone: this may be a restored, older Space.
        let Some(known) = copies.iter().find(|copy| copy.root_path == root) else {
            continue;
        };
        let copy = Copy::of(
            remote.clone(),
            &shared.path,
            &known.root_path,
            Duration::ZERO,
        );
        let Some(copy) = copy else { continue };
        if let Err(e) = tidy_one(shared, &copy, known, name).await {
            crate::log!("sei: the copy of {rel} on {name} stays for now: {e}");
        }
    }
    Ok(())
}

async fn tidy_one(shared: &Shared, copy: &Copy, known: &HostCopy, name: &str) -> io::Result<()> {
    let mut _turn = None;
    let session = known.sessions.first().copied();
    if let Some(session) = session
        && known.needed
    {
        // Whoever works there now settles this itself. One that is not needed changes no file
        // here, so work that goes on elsewhere is not in its way.
        let gate = shared.slots.acquire(session);
        match tokio::time::timeout(Duration::from_millis(100), gate).await {
            Ok(lease) => _turn = Some(lease),
            Err(_) => return Ok(()),
        }
    }
    if Path::new(&known.root_path).exists() {
        let wins = match known.needed {
            true => Wins::Newer,
            // Work went on elsewhere, so this only shows what an earlier try did.
            false => Wins::Here,
        };
        let aside = copy.take(wins).await?;
        told_aside(shared, session, name, aside).await;
    }
    match known.needed {
        true => Ok(()),
        false => copy.remove().await,
    }
}

async fn told_aside(shared: &Shared, session: Option<AgentId>, name: &str, aside: Option<String>) {
    let Some((session, at)) = session.zip(aside) else {
        return;
    };
    let note = format!(
        "The files here and on {name} had both changed. Those that were not used are kept in this \
         workspace's repository as {at}."
    );
    if let Err(e) = shared.store.note(session, &note).await {
        crate::log!("sei: {session} was not told of {at}: {}", e.message);
    }
}

/// Copies on other machines that `readers` worked in. What a harness says is kept beside them.
pub(super) async fn held_by(
    shared: &Shared,
    readers: &[AgentId],
) -> Result<Vec<(HostView, HostCopy)>, SeiError> {
    let mut found = Vec::new();
    for host in shared.store.hosts().await? {
        let Some(id) = host.host_id.filter(|_| !host.here) else {
            continue;
        };
        let theirs = |copy: &HostCopy| copy.sessions.iter().any(|id| readers.contains(id));
        let copies = shared.store.copies(id, Vec::new()).await?;
        found.extend((copies.into_iter().filter(theirs)).map(|copy| (host.clone(), copy)));
    }
    Ok(found)
}

/// Have nothing of those there any more but what is here too. A machine that is away does it once
/// it is back, because from now on the Space itself has the only copy.
pub(super) async fn erase(
    shared: &Shared,
    held: Vec<(HostView, HostCopy)>,
) -> Result<Value, SeiError> {
    let mut said = Vec::new();
    for (host, known) in held {
        let id = host.host_id.expect("just listed");
        let copy = Copy::of(
            shared.remote(id),
            &shared.path,
            &known.root_path,
            Duration::ZERO,
        );
        let gone = match copy {
            Some(copy) => {
                let unneeded = HostCopy {
                    needed: false,
                    ..known.clone()
                };
                tidy_one(shared, &copy, &unneeded, &host.name).await.is_ok()
            }
            None => false,
        };
        if !gone && let Some(here) = shared.store.hosts().await?.iter().find(|host| host.here) {
            let here = here.host_id.expect("just listed");
            shared.store.put_on(known.workspace_id, here).await?;
        }
        said.push(json!({ "worker": host.name, "gone": gone }));
    }
    Ok(said.into())
}

/// Where a turn that is not here runs, and what it works on.
pub(crate) struct Elsewhere {
    pub copy: Copy,
    pub name: String,
}

impl Shared {
    /// The connected machines that have this harness, and what they are called.
    pub(super) async fn having(&self, harness: &str) -> Result<Vec<(Remote, String)>, SeiError> {
        let all = self.store.hosts().await?.into_iter();
        let there = all.filter_map(|view| {
            let remote = self.remote(view.host_id?);
            (remote.program(harness).is_ok()).then_some((remote, view.name))
        });
        Ok(there.collect())
    }

    /// How long a machine may be away before its work goes on without it.
    pub(super) fn away(&self) -> Duration {
        self.window * 5
    }

    pub(super) fn remote(&self, host: HostId) -> Remote {
        Remote {
            hosts: self.hosts.clone(),
            host,
        }
    }

    pub(super) async fn elsewhere(
        &self,
        session: &DelegatedSession,
        cwd: &str,
    ) -> Result<Option<Elsewhere>, SeiError> {
        let turn = session.physical_session_id;
        let Some(host) = self.store.elsewhere(turn).await? else {
            return Ok(None);
        };
        let hosts = self.store.hosts().await?;
        let name = hosts.into_iter().find(|view| view.host_id == Some(host));
        let name = name.map_or_else(|| host.to_string(), |view| view.name);
        let copy = Copy::of(self.remote(host), &self.path, cwd, self.away())
            .ok_or_else(|| internal("only a sandbox can be on another machine"))?;
        Ok(Some(Elsewhere { copy, name }))
    }
}

impl Elsewhere {
    /// Have the machine ready for a turn. Returns where the checkout is there.
    pub(super) async fn prepare(
        &self,
        shared: &Shared,
        session: &DelegatedSession,
    ) -> Result<String, String> {
        let hooks = match session.workspace_id {
            Some(id) => shared.workspaces.setup_of(id).await,
            None => Ok(Vec::new()),
        };
        let hooks = hooks.map_err(|e| e.message)?;
        let sent = self.copy.send(hooks).await;
        let (root, aside) =
            sent.map_err(|e| format!("the files did not get to {}: {e}", self.name))?;
        told_aside(shared, Some(session.session_id.agent()), &self.name, aside).await;
        Ok(root)
    }

    /// Have here what the turn did there.
    pub async fn bring_back(
        &self,
        store: &StorePool,
        session: &DelegatedSession,
    ) -> Result<(), SeiError> {
        let taken = self.copy.take(Wins::There).await;
        let note = match taken {
            Ok(None) => return Ok(()),
            Ok(Some(at)) => format!(
                "Files changed here while the turn ran on {}. That was replaced by what the turn \
                 did, and is kept in this workspace's repository as {at}.",
                self.name
            ),
            Err(e) => {
                let note = format!(
                    "What the turn changed is only on {} so far ({e}). It comes here when that \
                     connects again.",
                    self.name
                );
                store.note(session.session_id.agent(), &note).await?;
                return Err(error(ErrorCode::HostUnreachable, &note));
            }
        };
        store.note(session.session_id.agent(), &note).await
    }
}

/// The machine that somebody wants a new workspace on.
pub(super) async fn chosen(view: &Shared, params: &Value) -> Result<Option<HostId>, SeiError> {
    if params["worker"].is_null() {
        return Ok(None);
    }
    if params["checkout"] != "sandbox" {
        return Err(invalid(
            "only a sandbox can be on another machine; use --checkout sandbox",
        ));
    }
    Ok(named(view, params).await?.host_id)
}

pub(super) async fn list(view: &View) -> Result<Value, SeiError> {
    let mut steps = fleet::steps(&view.updates);
    let all = view.store.hosts().await?.into_iter().map(|host| {
        let step = (host.host_id).and_then(|id| steps.remove(&id.to_string()));
        let mut host = json!(host);
        host["update"] = json!(step);
        host
    });
    Ok(json!({ "workers": all.collect::<Vec<_>>() }))
}

/// Have a machine, or all that can, take the version of this Space. That goes on after the answer.
pub(super) async fn update(view: &View, params: &Value) -> Result<Value, SeiError> {
    let only = match params["worker"].is_null() {
        true => None,
        false => Some(named(view, params).await?),
    };
    if only.as_ref().is_some_and(|host| host.here) {
        return Err(invalid(
            "this is the Space's own machine; `sei update apply` changes its version",
        ));
    }
    fleet::wanted(view, only).await?;
    list(view).await
}

async fn named(view: &Shared, params: &Value) -> Result<HostView, SeiError> {
    let name = (params["worker"].as_str()).ok_or_else(|| invalid("which Worker?"))?;
    let id = view.store.host_named(name).await?;
    let mut hosts = view.store.hosts().await?.into_iter();
    (hosts.find(|host| host.host_id == Some(id))).ok_or_else(|| invalid("no such Worker"))
}

/// Give a machine no more work, or give it some again. What runs there goes on.
pub(super) async fn drain(view: &View, params: &Value) -> Result<Value, SeiError> {
    let host = named(view, params).await?;
    let on = params["undo"] != true;
    let id = host.host_id.expect("just named");
    view.store.drain(id, on).await?;
    fleet::drained(&view.updates, id)?;
    look_again(view).await;
    Ok(json!({ "worker": named(view, &json!({ "worker": id })).await? }))
}

/// Let a machine go: it cannot connect any more, and its work goes on elsewhere.
pub(super) async fn remove(view: &View, params: &Value) -> Result<Value, SeiError> {
    let host = named(view, params).await?;
    let id = host.host_id.expect("just named");
    if host.here {
        return Err(invalid(
            "this is the Space's own machine; `sei worker drain local` gives it no more Sessions",
        ));
    }
    if host.running > 0 && params["force"] != true {
        return Err(error(
            ErrorCode::Conflict,
            "it is at work; wait for that, or use --force to go on elsewhere without what is only \
             there",
        ));
    }
    // What nobody has here yet is only out of reach after this.
    if view.hosts.is_up(id)
        && let Err(e) = tidy(view, id, &host.name).await
        && params["force"] != true
    {
        return Err(internal(e));
    }
    view.store.forget_host(id).await?;
    // Now nothing there is needed any more.
    if view.hosts.is_up(id)
        && let Err(e) = tidy(view, id, &host.name).await
    {
        crate::log!("sei: what {} has was not removed: {e}", host.name);
    }
    if let Some(device) = host.device_id {
        network::revoke(view, &json!({ "device_id": device })).await?;
    }
    look_again(view).await;
    Ok(json!({ "worker": host.name, "removed": true, "was_connected": host.online }))
}

/// Why some work stays here.
pub(super) const MORE: &str =
    "work in other repositories than the project's own folder stays on this machine";

/// Have a Session at rest go on on another machine from now on, or on this one.
pub(super) async fn move_session(view: &View, params: &Value) -> Result<Value, SeiError> {
    let session: SessionId = (params["session_id"].as_str())
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| invalid("a full Session ID is required"))?;
    let session = session.agent();
    let to = named(view, params).await?;
    let host = to.host_id.expect("just named");
    let conflict = |why: &str| error(ErrorCode::Conflict, why);
    if !to.here && (!to.online || to.drained_at.is_some()) {
        return Err(conflict("that machine is not connected, or is drained"));
    }
    let summary = listener(&view.store, &session.to_string()).await?;
    let workspace = summary
        .workspace_id
        .ok_or_else(|| invalid("a Bot has no files, so it stays with the Space"))?;
    if view.live.lock().unwrap().contains_key(&session) {
        return Err(conflict("it is at work; wait for its turn to end"));
    }
    let mut lease = (tokio::time::timeout(crate::worker::STOP_GRACE, view.slots.acquire(session)))
        .await
        .map_err(|_| conflict("it is at work; wait for its turn to end"))?;
    if let Some(loaded) = lease.loaded().take() {
        unload(view, loaded).await;
    }
    let old = view.store.workspace(workspace).await?;
    if !to.here && old.repos.is_some() {
        return Err(conflict(MORE));
    }
    for from in view.store.hosts().await? {
        let Some(id) = from.host_id.filter(|id| *id != host && !from.here) else {
            continue;
        };
        let copies = view.store.copies(id, Vec::new()).await?;
        let mine = |copy: &&HostCopy| copy.workspace_id == workspace && copy.needed;
        let Some(mine) = copies.iter().find(mine) else {
            continue;
        };
        if !view.hosts.is_up(id) {
            return Err(conflict(&format!(
                "nothing was moved: {0} is not connected, and may have files that are not here yet; \
                 start it again, or give it up with `sei worker remove {0}`",
                from.name
            )));
        }
        if let Some(copy) = Copy::of(view.remote(id), &view.path, &mine.root_path, view.away()) {
            let aside = (copy.take(Wins::Newer).await).map_err(|e| {
                conflict(&format!(
                    "nothing was moved: {} did not give the files: {e}",
                    from.name
                ))
            })?;
            told_aside(view, Some(session), &from.name, aside).await;
        }
    }
    let made = match sandboxed(&old) {
        true => None,
        // The user's own folder stays as it is: the Session gets a copy of what is in it now.
        false if to.here => return Err(conflict("it is on this machine already")),
        false => Some(copied(view, &old, session).await?),
    };
    let workspace = made.as_ref().unwrap_or(&old);
    let copy = Copy::of(
        view.remote(host),
        &view.path,
        &workspace.root_path,
        view.away(),
    );
    if !to.here {
        let copy = copy.ok_or_else(|| conflict("only a sandbox can be on another machine"))?;
        let hooks = view.workspaces.setup_of(workspace.workspace_id).await?;
        // From now on the copy there is not one that nobody needs. What is here stays the one that
        // counts, so nothing is lost if this ends in the middle.
        let id = workspace.workspace_id;
        let before = view.store.put_on(id, host).await?;
        if let Err(e) = copy.send(hooks).await {
            view.store.put_on(id, before).await?;
            let why = format!(
                "nothing was moved, because {} did not get the files: {e}",
                to.name
            );
            return Err(error(ErrorCode::HostUnreachable, &why));
        }
    }
    view.store
        .move_session(session, workspace.workspace_id, host)
        .await?;
    let note = match &made {
        Some(made) => format!(
            "The Session goes on on {}, in a copy of its files as they were now. The folder {} \
             stays as it is. The copy is the workspace {}.",
            to.name, old.root_path, made.workspace_id
        ),
        None => format!("The Session goes on on {}.", to.name),
    };
    view.store.note(session, &note).await?;
    drop(lease);
    view.hosts.moved.send_replace(());
    queue::pump(view, session);
    Ok(
        json!({ "session_id": SessionId::from(session), "worker": to.name, "workspace_id": workspace.workspace_id,
        "root_path": workspace.root_path,
        "copied": made.is_some() }),
    )
}

/// A sandbox with everything that `old` holds now, also what is not committed.
async fn copied(
    view: &View,
    old: &sei_types::store::WorkspaceView,
    session: AgentId,
) -> Result<sei_types::store::WorkspaceView, SeiError> {
    let kind = sei_types::schema::CheckpointKind::TurnEnd;
    let captured = (view.checkpoints)
        .capture(old.workspace_id, session, kind, None)
        .await?;
    let (commit, head) = view.checkpoints.commit_of(captured.id).await?;
    let key = format!("move:{session}:{}", captured.id);
    let base = Some(commit.clone());
    let made = own_checkout(view, old.project_id, &[], (true, base), &old.title, &key).await?;
    crate::checkpoint::uncommit(made.root_path.clone().into(), commit, head).await?;
    Ok(made)
}
