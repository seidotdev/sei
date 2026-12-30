//! The machines that run Sessions, and which one a workspace is on. It is settled where a turn is
//! opened, in the same transaction, from what each machine said last.
use super::{
    Result, StoreError, StorePool, handoff,
    project::{NOW, new_id},
    purge,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, DeviceId, HostId, PhysicalSessionId, WorkspaceId},
    store::{HostCopy, HostFacts, HostStore, HostView, StoreResult},
};

const LOCAL: &str =
    "SELECT id,drained_at IS NULL FROM hosts WHERE kind='local' AND deleted_at IS NULL
     ORDER BY created_at LIMIT 1";
const NOT_HERE: &str = "this Space gives its own machine no work, and only a sandbox can go to another \
     one; use a workspace made with `--checkout sandbox`";
const AWAY: &str = "the machine this workspace is on is not connected. If it does not come back in 5 \
     minutes, its work can go on elsewhere";
const NOWHERE: &str = "no connected machine can take this now; see `sei worker list`";

/// What a machine has to have free to get another turn.
const ROOM: u64 = 5 << 30;

struct Remote {
    id: String,
    online: bool,
    drained: bool,
    /// For how many seconds it was not seen.
    gone: i64,
    facts: HostFacts,
    /// Turns it has now.
    running: i64,
    /// It has a copy of a workspace of the same project.
    warm: bool,
}

impl Remote {
    fn fits(&self, harness: &str) -> bool {
        let facts = &self.facts;
        let able = facts.harnesses.contains_key(harness) && facts.free_bytes >= ROOM;
        self.online && !self.drained && able
    }
}

fn remotes(tx: &Connection, project: &str) -> Result<Vec<Remote>> {
    let mut query = tx.prepare_cached(
        "SELECT h.id,h.status='online',h.drained_at IS NOT NULL,
           coalesce(unixepoch('now')-unixepoch(h.last_seen_at),0),h.platform_json,
           (SELECT count(*) FROM physical_sessions p JOIN agents a ON a.active_physical_session_id=p.id
              WHERE p.host_id=h.id AND a.status='running'),
           EXISTS(SELECT 1 FROM workspaces k WHERE k.host_id=h.id AND k.project_id=?1 AND k.archived_at IS NULL)
         FROM hosts h WHERE h.kind='remote_daemon' AND h.deleted_at IS NULL ORDER BY h.name,h.id",
    )?;
    let found = query.query_map([project], |r| {
        Ok(Remote {
            id: r.get(0)?,
            online: r.get(1)?,
            drained: r.get(2)?,
            gone: r.get(3)?,
            facts: facts(r.get(4)?).unwrap_or_default(),
            running: r.get(5)?,
            warm: r.get(6)?,
        })
    })?;
    Ok(found.collect::<rusqlite::Result<_>>()?)
}

fn facts(text: Option<String>) -> Option<HostFacts> {
    serde_json::from_str(&text?).ok()
}

/// Where the next turn in `workspace` runs, which is where it was unless that cannot be. A Bot has
/// no files and runs here.
pub(super) fn place(
    tx: &Transaction<'_>,
    workspace: Option<&str>,
    harness: &str,
) -> Result<Option<String>> {
    let local: Option<(String, bool)> = tx
        .prepare_cached(LOCAL)?
        .query_row([], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    let Some((local, here)) = local else {
        return Ok(None);
    };
    let Some(workspace) = workspace else {
        return Ok(Some(local));
    };
    let (root, project, now, others): (String, String, String, bool) = tx.query_row(
        "SELECT c.root_path,w.project_id,w.host_id,c.repos_json IS NOT NULL FROM workspaces w JOIN checkouts c ON c.id=w.checkout_id
         WHERE w.id=?",
        [workspace],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    // Another machine only ever gets the project's own repository.
    if now == local && (here || others) {
        return Ok(Some(local));
    }
    if sei_types::sandbox::place(std::path::Path::new(&root)).is_none() {
        return Err(StoreError::CannotRun(NOT_HERE));
    }
    let all = remotes(tx, &project)?;
    let was = all.iter().find(|host| host.id == now);
    if was.is_some_and(|was| was.fits(harness)) {
        return Ok(Some(now));
    }
    if was.is_some_and(|was| {
        !was.online && !was.drained && was.gone < i64::from(was.facts.window_secs)
    }) {
        return Err(StoreError::CannotRun(AWAY));
    }
    let load = |host: &Remote| host.running * 1000 / i64::from(host.facts.turns.max(1));
    let best = (all.iter())
        .filter(|host| host.fits(harness) && host.running < i64::from(host.facts.turns))
        .min_by_key(|host| (!host.warm, load(host)));
    let to = match best {
        Some(host) => host.id.clone(),
        None if here => local,
        None => return Err(StoreError::CannotRun(NOWHERE)),
    };
    set(tx, workspace, &to)?;
    Ok(Some(to))
}

fn set(tx: &Transaction<'_>, workspace: &str, host: &str) -> Result<()> {
    tx.execute(
        &format!("UPDATE workspaces SET host_id=?,updated_at={NOW} WHERE id=?"),
        (host, workspace),
    )?;
    Ok(())
}

/// Whether the Session's next turn has nowhere to run at the moment.
pub(super) fn waits(tx: &Transaction<'_>, agent: &str) -> Result<bool> {
    let workspace: Option<Option<String>> = tx
        .prepare_cached("SELECT workspace_id FROM agents WHERE id=?")?
        .query_row([agent], |r| r.get(0))
        .optional()?;
    let Some(workspace) = workspace else {
        return Ok(false);
    };
    let harness = handoff::choice(tx, agent)?.provider;
    match place(tx, workspace.as_deref(), &harness) {
        Err(StoreError::CannotRun(_)) => Ok(true),
        placed => placed.map(|_| false),
    }
}

fn hosts(db: &Connection) -> Result<Vec<HostView>> {
    let mut query = db.prepare(
        "SELECT h.id,h.name,h.device_id,h.kind='local',h.status='online',h.drained_at,h.last_seen_at,h.platform_json,
           (SELECT count(*) FROM workspaces k WHERE k.host_id=h.id AND k.archived_at IS NULL AND k.deleted_at IS NULL),
           (SELECT count(*) FROM physical_sessions p JOIN agents a ON a.active_physical_session_id=p.id
              WHERE p.host_id=h.id AND a.status='running')
         FROM hosts h WHERE h.deleted_at IS NULL ORDER BY h.kind<>'local',h.name,h.id",
    )?;
    let rows = query.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(2)?,
            HostView {
                host_id: None,
                name: r.get(1)?,
                device_id: None,
                here: r.get(3)?,
                online: r.get(4)?,
                drained_at: r.get(5)?,
                last_seen_at: r.get(6)?,
                facts: facts(r.get(7)?),
                workspaces: r.get(8)?,
                running: r.get(9)?,
            },
        ))
    })?;
    rows.map(|row| {
        let (id, device, view) = row?;
        let device: Option<DeviceId> =
            (device.map(|id| id.parse()).transpose()).map_err(|_| StoreError::Reconcile)?;
        Ok(HostView {
            host_id: Some(id.parse().map_err(|_| StoreError::Reconcile)?),
            device_id: device,
            ..view
        })
    })
    .collect()
}

fn up(tx: &Transaction<'_>, device: DeviceId, facts: &HostFacts) -> Result<HostId> {
    let device = device.to_string();
    let known: Option<String> = tx
        .query_row(
            "SELECT id FROM hosts WHERE device_id=? AND deleted_at IS NULL",
            [&device],
            |r| r.get(0),
        )
        .optional()?;
    let id = match known {
        Some(id) => id,
        None => {
            let id = new_id::<HostId>("hst_").to_string();
            tx.execute(
                &format!(
                    "INSERT INTO hosts(id,name,kind,endpoint_id,device_id,created_at)
                     SELECT ?,label,'remote_daemon',endpoint_id,id,{NOW} FROM paired_devices WHERE id=?"
                ),
                (&id, &device),
            )?;
            id
        }
    };
    tx.execute(
        &format!("UPDATE hosts SET status=?,last_seen_at={NOW},platform_json=? WHERE id=?"),
        (
            if facts.refused.is_some() {
                "error"
            } else {
                "online"
            },
            serde_json::to_string(facts)?,
            &id,
        ),
    )?;
    id.parse().map_err(|_| StoreError::Reconcile)
}

fn room(tx: &Transaction<'_>, host: HostId, free: u64) -> Result<bool> {
    let id = host.to_string();
    let known = tx.query_row("SELECT platform_json FROM hosts WHERE id=?", [&id], |r| {
        r.get(0)
    })?;
    let Some(mut known) = facts(known) else {
        return Ok(false);
    };
    let had = std::mem::replace(&mut known.free_bytes, free) >= ROOM;
    let has = free >= ROOM;
    // Nothing is written as long as it makes no difference.
    if had != has {
        tx.execute(
            "UPDATE hosts SET platform_json=? WHERE id=?",
            (serde_json::to_string(&known)?, &id),
        )?;
    }
    Ok(has && !had)
}

/// The machine that `name` is, by its ID or its name. `local` is the Space's own.
fn named(tx: &Connection, name: &str) -> Result<HostId> {
    let all: Vec<HostId> = (hosts(tx)?.into_iter())
        .filter(|host| {
            let id = host.host_id.is_some_and(|id| id.to_string() == name);
            id || host.name == name || host.here && name == "local"
        })
        .filter_map(|host| host.host_id)
        .collect();
    match all[..] {
        [one] => Ok(one),
        [] => Err(StoreError::CannotRun(
            "no such Worker; `sei worker list` has their names",
        )),
        _ => Err(StoreError::CannotRun(
            "several Workers have that name; use the ID",
        )),
    }
}

impl HostStore for StorePool {
    async fn hosts(&self) -> StoreResult<Vec<HostView>> {
        self.reading(hosts).await
    }

    async fn host_named(&self, name: &str) -> StoreResult<HostId> {
        let name = name.to_owned();
        self.reading(move |db| named(db, &name)).await
    }

    async fn host_up(&self, device: DeviceId, facts: &HostFacts) -> StoreResult<HostId> {
        let facts = facts.clone();
        self.queued(move |tx| up(tx, device, &facts)).await
    }

    async fn host_room(&self, host: HostId, free_bytes: u64) -> StoreResult<bool> {
        self.queued(move |tx| room(tx, host, free_bytes)).await
    }

    async fn host_down(&self, host: Option<HostId>) -> StoreResult<()> {
        self.queued(move |tx| {
            tx.execute(
                &format!(
                    "UPDATE hosts SET status='offline',last_seen_at={NOW}
                     WHERE kind='remote_daemon' AND status<>'offline' AND id=coalesce(?,id)"
                ),
                [host.map(|id| id.to_string())],
            )?;
            Ok(())
        })
        .await
    }

    async fn drain(&self, host: HostId, on: bool) -> StoreResult<()> {
        self.queued(move |tx| {
            tx.execute(
                &format!(
                    "UPDATE hosts SET drained_at=CASE WHEN ? THEN coalesce(drained_at,{NOW}) END WHERE id=?"
                ),
                (on, host.to_string()),
            )?;
            Ok(())
        })
        .await
    }

    async fn forget_host(&self, host: HostId) -> StoreResult<()> {
        self.queued(move |tx| {
            // What is on it goes on elsewhere from now on.
            tx.execute(
                &format!("UPDATE hosts SET deleted_at={NOW},status='offline' WHERE id=? AND kind='remote_daemon'"),
                [host.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn elsewhere(&self, turn: PhysicalSessionId) -> StoreResult<Option<HostId>> {
        self.reading(move |db| {
            let host: Option<String> = db
                .query_row(
                    "SELECT h.id FROM physical_sessions p JOIN hosts h ON h.id=p.host_id AND h.kind='remote_daemon'
                     WHERE p.id=?",
                    [turn.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            (host.map(|id| id.parse()).transpose()).map_err(|_| StoreError::Reconcile)
        })
        .await
    }

    async fn copies(&self, host: HostId, roots: Vec<String>) -> StoreResult<Vec<HostCopy>> {
        self.reading(move |db| {
            let mut query = db.prepare(
                "SELECT k.id,c.root_path,k.host_id=?1 AND k.archived_at IS NULL AND k.deleted_at IS NULL AND c.cleaned_at IS NULL
                     AND EXISTS(SELECT 1 FROM hosts h WHERE h.id=?1 AND h.deleted_at IS NULL),
                   (SELECT json_group_array(id) FROM (SELECT a.id FROM agents a WHERE a.workspace_id=k.id AND a.kind='session'
                      AND a.deleted_at IS NULL ORDER BY a.updated_at DESC))
                 FROM workspaces k JOIN checkouts c ON c.id=k.checkout_id
                 WHERE k.host_id=?1 OR c.root_path IN (SELECT value FROM json_each(?2))",
            )?;
            let roots = serde_json::to_string(&roots)?;
            let rows = query.query_map((host.to_string(), roots), |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?))
            })?;
            rows.map(|row| {
                let (id, root_path, needed, sessions) = row?;
                Ok(HostCopy {
                    workspace_id: id.parse().map_err(|_| StoreError::Reconcile)?,
                    root_path,
                    needed,
                    sessions: serde_json::from_str(&sessions)?,
                })
            })
            .collect()
        })
        .await
    }

    async fn put_on(&self, workspace: WorkspaceId, host: HostId) -> StoreResult<HostId> {
        self.queued(move |tx| {
            let id = workspace.to_string();
            let was = "SELECT host_id FROM workspaces WHERE id=?";
            let was: String = tx.query_row(was, [&id], |r| r.get(0))?;
            set(tx, &id, &host.to_string())?;
            was.parse().map_err(|_| StoreError::Reconcile)
        })
        .await
    }

    async fn move_session(
        &self,
        session: AgentId,
        workspace: WorkspaceId,
        host: HostId,
    ) -> StoreResult<()> {
        self.queued(move |tx| {
            let moved = tx.execute(
                &format!(
                    "UPDATE agents SET workspace_id=?1,updated_at={NOW} WHERE id=?2 AND kind='session'
                     AND status IN ('idle','error') AND deleted_at IS NULL
                     AND EXISTS(SELECT 1 FROM workspaces w WHERE w.id=?1 AND w.project_id=agents.project_id)"
                ),
                (workspace.to_string(), session.to_string()),
            )?;
            if moved != 1 {
                return Err(StoreError::Conflict);
            }
            tx.execute(
                "UPDATE work_items SET workspace_id=? WHERE bound_agent_id=?",
                (workspace.to_string(), session.to_string()),
            )?;
            set(tx, &workspace.to_string(), &host.to_string())
        })
        .await
    }

    async fn note(&self, session: AgentId, note: &str) -> StoreResult<()> {
        let note = note.to_owned();
        self.queued(move |tx| purge::leave_trace(tx, &session, &note))
            .await
    }
}
