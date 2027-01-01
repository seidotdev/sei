//! Space initialization and project registration.
use super::{Result, StoreError, StorePool, authorization};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, HostId, ProjectHostId, ProjectId, SpaceId},
    policy::OutboundGrant,
    sanitize::canonical_content_sha256,
    schema::{GrantTarget, Permission},
    store::{
        Adopt, LOOSE, ProjectRegistration, ProjectSettings, ProjectState, ProjectStore,
        RegisteredProject, Repository, SpaceInit, StoreCaller, StoreResult,
    },
};
use serde_json::json;
use std::collections::BTreeMap;

const METHOD: &str = "project.register";
pub(super) const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now')";

pub(super) fn new_id<T: std::str::FromStr>(prefix: &str) -> T {
    format!("{prefix}{}", ulid::Ulid::generate())
        .parse()
        .unwrap_or_else(|_| unreachable!("a fresh ULID always parses"))
}

pub(super) fn root_segment(tx: &Transaction<'_>) -> Result<i64> {
    let segment: i64 = tx.query_row(
        &format!("INSERT INTO segments(segment_uuid,created_at) VALUES(lower(hex(randomblob(16))),{NOW}) RETURNING segment_id"),
        [],
        |r| r.get(0),
    )?;
    tx.execute("INSERT INTO segment_paths VALUES(?1,?1,NULL)", [segment])?;
    Ok(segment)
}

fn ensure_space(tx: &Transaction<'_>) -> Result<SpaceInit> {
    let coordinator: Option<String> = tx
        .query_row(
            "SELECT id FROM agents WHERE bot_role='space_coordinator'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let coordinator_id = match coordinator {
        Some(id) => id.parse().map_err(|_| StoreError::Reconcile)?,
        None => {
            let id: AgentId = new_id("agt_");
            let head = root_segment(tx)?;
            tx.execute(
                &format!("INSERT INTO agents(id,kind,bot_role,head_segment_id,slug,title,model_config_json,created_at,updated_at)
                 VALUES(?,'bot','space_coordinator',?,'sei','Sei','{{}}',{NOW},{NOW})"),
                (id.to_string(), head),
            )?;
            id
        }
    };
    let host: Option<String> = tx
        .query_row(
            "SELECT id FROM hosts WHERE kind='local' AND deleted_at IS NULL ORDER BY created_at LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let host_id = match host {
        Some(id) => id.parse().map_err(|_| StoreError::Reconcile)?,
        None => {
            let id: HostId = new_id("hst_");
            tx.execute(
                &format!("INSERT INTO hosts(id,name,kind,status,active_transport,created_at) VALUES(?,'local','local','online','local',{NOW})"),
                [id.to_string()],
            )?;
            id
        }
    };
    // An existing row keeps its identity, generation and transfer state.
    tx.execute(
        &format!("INSERT INTO space_state(singleton,space_id,primary_host_id,local_owner,updated_at) VALUES(1,?,?,?,{NOW}) ON CONFLICT DO NOTHING"),
        (new_id::<SpaceId>("spc_").to_string(), host_id.to_string(), super::owner::of_new()?),
    )?;
    let space_id: String = tx.query_row(
        "SELECT space_id FROM space_state WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    Ok(SpaceInit {
        space_id: space_id.parse().map_err(|_| StoreError::Reconcile)?,
        coordinator_id,
        host_id,
    })
}

/// `<project-slug>`, then `-coord` and a number until no Agent holds it. `sei` stays with `@sei`.
fn coordinator_slug(tx: &Transaction<'_>, title: &str) -> Result<String> {
    let mut base = String::new();
    for c in title.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            base.push(c);
        } else if !base.ends_with('-') && !base.is_empty() {
            base.push('-');
        }
    }
    let base = match base.trim_end_matches('-') {
        "" => "project",
        b => b,
    };
    let mut taken = tx.prepare("SELECT EXISTS(SELECT 1 FROM agents WHERE slug=?)")?;
    for n in 0.. {
        let slug = match n {
            0 => base.to_owned(),
            1 => format!("{base}-coord"),
            n => format!("{base}-coord-{n}"),
        };
        if slug != "sei" && !taken.query_row([&slug], |r| r.get::<_, bool>(0))? {
            return Ok(slug);
        }
    }
    unreachable!()
}

fn load(tx: &rusqlite::Connection, id: &str) -> Result<RegisteredProject> {
    tx.query_row(
        "SELECT p.id,a.id,a.slug,p.canonical_key,ph.root_path FROM projects p
         JOIN agents a ON a.project_id=p.id AND a.bot_role='project_coordinator'
         JOIN project_hosts ph ON ph.project_id=p.id
         JOIN hosts h ON h.id=ph.host_id AND h.kind='local'
         WHERE p.id=? AND p.deleted_at IS NULL",
        [id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
            ))
        },
    )
    .optional()?
    .ok_or(StoreError::Conflict)
    .and_then(|(p, a, coordinator_slug, canonical_key, root_path)| {
        Ok(RegisteredProject {
            project_id: p.parse().map_err(|_| StoreError::Reconcile)?,
            coordinator_id: a.parse().map_err(|_| StoreError::Reconcile)?,
            coordinator_slug,
            canonical_key,
            root_path,
        })
    })
}

/// Project changes need `workspace.manage` on the Space; returns the caller's receipt key.
pub(super) fn authorize(tx: &Transaction<'_>, caller: &StoreCaller) -> Result<String> {
    Ok(match caller {
        StoreCaller::Host => "host".to_owned(),
        StoreCaller::Local { .. } => return Err(StoreError::Forbidden),
        StoreCaller::Device { id, member_id } => {
            let auth = authorization::device_authority(tx, *id, member_id)?;
            auth.require(Permission::WorkspaceManage, GrantTarget::Space(auth.space))?;
            id.to_string()
        }
    })
}

fn register(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    req: &ProjectRegistration,
) -> Result<RegisteredProject> {
    let caller_key = authorize(tx, caller)?;
    let title = req.title.trim();
    if req.idempotency_key.trim().is_empty()
        || req.canonical_key.trim().is_empty()
        || title.is_empty()
        || !std::path::Path::new(&req.root_path).is_absolute()
    {
        return Err(StoreError::InvalidEvent);
    }
    let digest = canonical_content_sha256(&json!({
        "canonical_key": req.canonical_key, "kind": req.kind, "title": title, "root_path": req.root_path,
    }))?;
    let prior: Option<(String, String, Option<String>)> = tx
        .query_row(
            "SELECT method,payload_sha256,response_json FROM rpc_idempotency_receipts
             WHERE kind='rpc' AND caller_key=? AND idempotency_key=? AND julianday(expires_at)>julianday('now')",
            (&caller_key, &req.idempotency_key),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((method, hash, json)) = prior {
        if method != METHOD || hash != digest {
            return Err(StoreError::KeyConflict);
        }
        let original: RegisteredProject =
            serde_json::from_str(json.as_deref().ok_or(StoreError::Reconcile)?)
                .map_err(|_| StoreError::Reconcile)?;
        // The receipt names the project; its current state is read fresh.
        return load(tx, &original.project_id.to_string());
    }
    let space = ensure_space(tx)?;
    let project: ProjectId = new_id("prj_");
    let inserted = tx.execute(
        &format!(
            "INSERT INTO projects(id,canonical_key,kind,title,created_at,updated_at)
         VALUES(?,?,?,?,{NOW},{NOW}) ON CONFLICT(canonical_key) DO NOTHING"
        ),
        (
            project.to_string(),
            &req.canonical_key,
            serde_json::to_value(req.kind)?.as_str(),
            title,
        ),
    )?;
    if inserted != 1 {
        // Another key already registered this source.
        let (existing, removed): (String, bool) = tx.query_row(
            "SELECT id, deleted_at IS NOT NULL FROM projects WHERE canonical_key=?",
            [&req.canonical_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        return Err(if removed {
            StoreError::ProjectRemoved(existing)
        } else {
            StoreError::AlreadyRegistered(existing)
        });
    }
    let coordinator: AgentId = new_id("agt_");
    let head = root_segment(tx)?;
    tx.execute(
        &format!("INSERT INTO agents(id,kind,project_id,bot_role,head_segment_id,slug,title,model_config_json,created_at,updated_at)
         VALUES(?,'bot',?,'project_coordinator',?,?,?,'{{}}',{NOW},{NOW})"),
        (
            coordinator.to_string(),
            project.to_string(),
            head,
            coordinator_slug(tx, title)?,
            title,
        ),
    )?;
    let host_row: ProjectHostId = new_id("phs_");
    tx.execute(
        &format!("INSERT INTO project_hosts(id,project_id,host_id,root_path,updated_at) VALUES(?,?,?,?,{NOW})"),
        (
            host_row.to_string(),
            project.to_string(),
            space.host_id.to_string(),
            &req.root_path,
        ),
    )?;
    let registered = load(tx, &project.to_string())?;
    tx.execute(
        "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json,expires_at)
         VALUES('rpc',?,?,?,?,'completed',?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 day'))
         ON CONFLICT(kind,caller_key,idempotency_key) DO UPDATE SET method=excluded.method,
           payload_sha256=excluded.payload_sha256,response_json=excluded.response_json,expires_at=excluded.expires_at",
        (
            &caller_key,
            &req.idempotency_key,
            METHOD,
            &digest,
            serde_json::to_string(&registered)?,
        ),
    )?;
    Ok(registered)
}

fn load_any(tx: &Transaction<'_>, id: &str) -> Result<Option<String>> {
    let key = "SELECT canonical_key FROM projects WHERE id=?";
    Ok(tx.query_row(key, [id], |r| r.get(0)).optional()?)
}

/// What moves is what one folder holds: every Session in it, and the Tasks of these.
fn adopt(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    session: &str,
    to: &Adopt,
) -> Result<RegisteredProject> {
    authorize(tx, caller)?;
    let (workspace, from): (String, String) = tx
        .query_row(
            "SELECT workspace_id,project_id FROM agents WHERE id=? AND kind='session' AND deleted_at IS NULL",
            [session],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    if load_any(tx, &from)?.as_deref() != Some(LOOSE) {
        let is = load(tx, &from)?;
        // It was done, and the answer got lost.
        let done = match to {
            Adopt::Into(id) => is.project_id == *id,
            Adopt::New(new) => is.canonical_key == new.canonical_key,
        };
        return match done {
            true => Ok(is),
            false => Err(StoreError::CannotRun(
                "it belongs to a project already, and stays there; share a result of it with the other project instead",
            )),
        };
    }
    let its = "SELECT id FROM work_items WHERE bound_agent_id IN (SELECT id FROM agents WHERE workspace_id=?1) OR workspace_id=?1";
    let holds = |sql: String| -> Result<bool> {
        Ok(tx.query_row(&format!("SELECT EXISTS({sql})"), [&workspace], |r| r.get(0))?)
    };
    let against = [
        (
            "SELECT 1 FROM agents WHERE workspace_id=?1 AND status IN ('running','waiting_gate')".to_owned(),
            "a turn of it is still open; wait for it or stop it first",
        ),
        (
            format!("SELECT 1 FROM runs WHERE outcome IS NULL AND task_id IN ({its})"),
            "a run of it is not over; wait for it or stop it first",
        ),
        (
            "SELECT 1 FROM effect_receipts WHERE state IN ('pending','sending','unknown')
               AND agent_id IN (SELECT id FROM agents WHERE workspace_id=?1)".to_owned(),
            "nobody knows yet whether something it sent arrived; `sei outbound list` shows what to settle first",
        ),
        (
            format!("SELECT 1 FROM work_items w WHERE w.id IN ({its}) AND
                 (w.goal_id NOT IN ({its}) OR w.parent_id NOT IN ({its}))
               UNION ALL SELECT 1 FROM work_items w WHERE w.id NOT IN ({its}) AND w.parent_id IN ({its})
               UNION ALL SELECT 1 FROM work_item_edges d WHERE (d.task_id IN ({its})) <> (d.depends_on_id IN ({its}))"),
            "it is tied to work in another folder; finish or cancel that first",
        ),
    ];
    for (sql, why) in against {
        if holds(sql)? {
            return Err(StoreError::CannotRun(why));
        }
    }
    let project = match to {
        Adopt::Into(id) => load(tx, &id.to_string())?,
        Adopt::New(new) => register(tx, caller, new)?,
    };
    let id = project.project_id.to_string();
    let open = "SELECT 1 FROM projects WHERE id=? AND archived_at IS NULL AND canonical_key<>?";
    if !tx.prepare(open)?.exists((&id, LOOSE))? {
        return Err(StoreError::CannotRun(
            "that project is archived or none to work in",
        ));
    }
    // Its duties go to whoever leads it from now on, by themselves.
    tx.execute(
        &format!("UPDATE work_items SET project_id=?2,owner_agent_id=?3,updated_at={NOW} WHERE id IN ({its})"),
        (&workspace, &id, project.coordinator_id.to_string()),
    )?;
    tx.execute(
        &format!("UPDATE agents SET project_id=?2,updated_at={NOW} WHERE workspace_id=?1"),
        (&workspace, &id),
    )?;
    tx.execute(
        "UPDATE checkouts SET project_host_id=(SELECT ph.id FROM project_hosts ph JOIN hosts h ON h.id=ph.host_id AND h.kind='local' WHERE ph.project_id=?2)
         WHERE id=(SELECT checkout_id FROM workspaces WHERE id=?1)",
        (&workspace, &id),
    )?;
    tx.execute(
        &format!("UPDATE workspaces SET project_id=?2,updated_at={NOW} WHERE id=?1"),
        (&workspace, &id),
    )?;
    Ok(project)
}

/// Its coordinator goes with a project, and so does what was allowed for it.
fn leave(tx: &Transaction<'_>, id: &str) -> Result<()> {
    if load_any(tx, id)?.as_deref() == Some(LOOSE) {
        return Err(StoreError::CannotRun(
            "what belongs to no project stays until you give it one",
        ));
    }
    tx.execute(
        &format!("UPDATE agents SET status='archived',updated_at={NOW} WHERE project_id=? AND bot_role='project_coordinator'"),
        [id],
    )?;
    tx.execute(
        &format!("UPDATE standing_grants SET revoked_at={NOW},revoked_reason='project_closed' WHERE project_id=? AND revoked_at IS NULL"),
        [id],
    )?;
    super::routes::narrow(tx, None, id, |_| false)?;
    Ok(())
}

/// Nothing of it runs any more: it was paused before, so nothing began since.
fn archive(tx: &Transaction<'_>, caller: &StoreCaller, id: &str) -> Result<()> {
    authorize(tx, caller)?;
    let state: Option<(bool, bool)> = tx
        .query_row(
            "SELECT archived_at IS NOT NULL,paused_at IS NOT NULL FROM projects WHERE id=? AND deleted_at IS NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match state {
        None => return Err(StoreError::Conflict),
        Some((true, _)) => return Ok(()),
        Some((false, false)) => {
            return Err(StoreError::CannotRun(
                "pause the project before you archive it",
            ));
        }
        Some((false, true)) => {}
    }
    let busy: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE project_id=? AND deleted_at IS NULL AND status='running')",
        [id],
        |r| r.get(0),
    )?;
    if busy {
        return Err(StoreError::CannotRun(
            "something in the project was not seen to end; look at `sei estop --status`",
        ));
    }
    tx.execute(
        &format!("UPDATE projects SET archived_at={NOW},updated_at={NOW} WHERE id=?"),
        [id],
    )?;
    leave(tx, id)
}

/// Tombstone the project and archive its coordinator in one transaction. Rows stay for history.
fn remove(tx: &Transaction<'_>, caller: &StoreCaller, id: &str) -> Result<()> {
    authorize(tx, caller)?;
    let state: Option<bool> = tx
        .query_row(
            "SELECT deleted_at IS NOT NULL FROM projects WHERE id=?",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    match state {
        None => return Err(StoreError::Conflict),
        Some(true) => return Ok(()),
        Some(false) => {}
    }
    // Live workspaces hold checkouts and running agents; archiving them runs the loss checks first.
    let live: Vec<String> = tx
        .prepare("SELECT id FROM workspaces WHERE project_id=? AND archived_at IS NULL AND deleted_at IS NULL ORDER BY id")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let busy: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE project_id=? AND deleted_at IS NULL
           AND status IN ('running','waiting_gate'))",
        [id],
        |r| r.get(0),
    )?;
    if !live.is_empty() || busy {
        return Err(StoreError::ProjectInUse(live));
    }
    tx.execute(
        &format!("UPDATE projects SET deleted_at={NOW},updated_at={NOW} WHERE id=?"),
        [id],
    )?;
    leave(tx, id)
}

/// Clear the tombstone and bring the coordinator back under its original ID.
fn restore(tx: &Transaction<'_>, caller: &StoreCaller, id: &str) -> Result<RegisteredProject> {
    authorize(tx, caller)?;
    tx.execute(&format!("UPDATE projects SET deleted_at=NULL,archived_at=NULL,updated_at={NOW} WHERE id=? AND (deleted_at IS NOT NULL OR archived_at IS NOT NULL)"), [id])?;
    tx.execute(
        &format!("UPDATE agents SET status='idle',updated_at={NOW} WHERE project_id=? AND bot_role='project_coordinator' AND status='archived'"),
        [id],
    )?;
    load(tx, id)
}

/// What an Owner keeps for a project under this name, empty if there is nothing.
fn listed<T: serde::de::DeserializeOwned + Default>(
    db: &rusqlite::Connection,
    id: &str,
    key: &str,
) -> Result<T> {
    let list: Option<Option<String>> = db
        .query_row(
            "SELECT json_extract(meta_json,'$.'||?) FROM projects WHERE id=? AND deleted_at IS NULL",
            [key, id],
            |r| r.get(0),
        )
        .optional()?;
    let list = list.ok_or(StoreError::Conflict)?;
    Ok(list.map_or(Ok(T::default()), |list| serde_json::from_str(&list))?)
}

fn set_listed(
    tx: &Transaction<'_>,
    id: &str,
    key: &str,
    list: &impl serde::Serialize,
) -> Result<()> {
    let changed = tx.execute(
        &format!("UPDATE projects SET meta_json=json_set(coalesce(meta_json,'{{}}'),'$.'||?,json(?)),updated_at={NOW}
                  WHERE id=? AND deleted_at IS NULL"),
        (key, serde_json::to_string(list)?, id),
    )?;
    if changed == 0 {
        return Err(StoreError::Conflict);
    }
    Ok(())
}

pub(super) fn settings(db: &rusqlite::Connection, id: &str) -> Result<ProjectSettings> {
    type Row = (String, Option<String>, bool, bool, Option<String>, bool);
    let (title, works_on, asks, quiet, instructions, follows_pulls): Row = db
        .query_row(
            "SELECT title,default_model_json,coalesce(meta_json->>'$.asks_after_limit',0),coalesce(meta_json->>'$.quiet',0),instructions_md,coalesce(meta_json->>'$.follows_pulls',0)
             FROM projects WHERE id=? AND deleted_at IS NULL",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    Ok(ProjectSettings {
        title,
        works_on: works_on
            .map(|works_on| serde_json::from_str(&works_on))
            .transpose()?,
        goes_on_after_limit: !asks,
        quiet,
        follows_pulls,
        repositories: others(db, id)?,
        instructions,
    })
}

fn others(db: &rusqlite::Connection, id: &str) -> Result<Vec<Repository>> {
    let kept: Option<Option<String>> = db
        .prepare_cached("SELECT members_json FROM project_hosts WHERE project_id=?")?
        .query_row([id], |r| r.get(0))
        .optional()?;
    let kept = kept.flatten().map(|kept| serde_json::from_str(&kept));
    Ok(kept.transpose()?.unwrap_or_default())
}

/// The last part of a path, which a repository goes by.
fn last_name(path: &str) -> String {
    let name = std::path::Path::new(path).file_name();
    name.map_or_else(|| "repo".into(), |name| name.to_string_lossy().into_owned())
}

/// All repositories of a project here, first its own folder.
pub(super) fn repositories(db: &rusqlite::Connection, id: &str) -> Result<Vec<Repository>> {
    let path: String = db
        .prepare_cached("SELECT root_path FROM project_hosts WHERE project_id=?")?
        .query_row([id], |r| r.get(0))?;
    let own = Repository {
        name: last_name(&path),
        path,
    };
    Ok([vec![own], others(db, id)?].concat())
}

/// Each Session in the project has all of it before its first word.
const INSTRUCTIONS: usize = 16 * 1024;

fn set_settings(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    id: &str,
    to: &ProjectSettings,
) -> Result<()> {
    authorize(tx, caller)?;
    let title = to.title.trim();
    if title.is_empty() || title.chars().count() > 120 {
        return Err(StoreError::Refused(
            "a project's name has 1 to 120 characters".into(),
        ));
    }
    if to
        .instructions
        .as_ref()
        .is_some_and(|text| text.trim().is_empty() || text.len() > INSTRUCTIONS)
    {
        return Err(StoreError::Refused(
            "the instructions of a project have up to 16 KiB; put more into a file and name it there".into(),
        ));
    }
    // Its coordinator goes by the project's name.
    tx.execute(
        &format!("UPDATE agents SET title=?2,updated_at={NOW} WHERE project_id=?1 AND bot_role='project_coordinator'"),
        [id, title],
    )?;
    let works_on = to
        .works_on
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    tx.execute(
        &format!("UPDATE projects SET title=?2,default_model_json=?3,instructions_md=?4,updated_at={NOW} WHERE id=?1 AND deleted_at IS NULL"),
        (id, title, works_on, &to.instructions),
    )?;
    let mut names = std::collections::BTreeSet::new();
    let mut paths = std::collections::BTreeSet::new();
    let others = (!to.repositories.is_empty()).then(|| serde_json::to_string(&to.repositories));
    tx.execute(
        "UPDATE project_hosts SET members_json=?2 WHERE project_id=?1",
        (id, others.transpose()?),
    )?;
    for one in repositories(tx, id)? {
        // It is the name of a folder, and stands before the name of a branch.
        let plain = !one.name.is_empty()
            && !one.name.starts_with('.')
            && !one.name.contains(['/', '\\', ':'])
            && !one.name.contains(char::is_control);
        if !plain || !std::path::Path::new(&one.path).is_absolute() {
            return Err(StoreError::InvalidEvent);
        }
        if !names.insert(one.name.to_lowercase()) || !paths.insert(one.path) {
            return Err(StoreError::Refused(format!(
                "the project has a repository {} already",
                one.name
            )));
        }
    }
    set_listed(tx, id, "asks_after_limit", &!to.goes_on_after_limit)?;
    set_listed(tx, id, "follows_pulls", &to.follows_pulls)?;
    set_listed(tx, id, "quiet", &to.quiet)
}

/// Whether what `agent` does goes on by itself after a usage limit.
pub(super) fn goes_on_after_limit(db: &rusqlite::Connection, agent: &str) -> Result<bool> {
    let asked = "SELECT coalesce(p.meta_json->>'$.asks_after_limit',0)=0 FROM agents a LEFT JOIN projects p ON p.id=a.project_id WHERE a.id=?";
    let goes_on = db.query_row(asked, [agent], |r| r.get(0)).optional()?;
    Ok(goes_on.unwrap_or(true))
}

const HARNESS_ENV: &str = "harness_env";
const OUTBOUND: &str = "outbound";
/// Which device added an entry of that list. One that was added at the host is not in it.
const OUTBOUND_BY: &str = "outbound_by";

pub(super) fn outbound(db: &rusqlite::Connection, id: &str) -> Result<Vec<OutboundGrant>> {
    listed(db, id, OUTBOUND)
}

pub(super) fn outbound_now(
    db: &rusqlite::Connection,
    id: Option<&str>,
    session: AgentId,
) -> Result<Vec<OutboundGrant>> {
    let turn: Option<String> = db
        .query_row(
            "SELECT p.id FROM agents a JOIN physical_sessions p ON p.id=a.active_physical_session_id
             JOIN space_state s ON s.singleton=1 AND s.transfer_state='normal'
             WHERE a.id=? AND a.status='running' AND p.status='delivering' AND a.deleted_at IS NULL",
            [session.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    let turn = turn.ok_or(StoreError::Forbidden)?;
    super::estop::refuse(db, &session.to_string())?;
    type From = (Option<String>, Option<u32>, bool, Option<String>);
    let from: Vec<From> = db
        .prepare(
            "SELECT q.origin_device_id,q.origin_local_uid,q.origin_host,q.sender_ref FROM agent_queue_items q
             JOIN timeline_events e ON e.id=q.input_event_id
             WHERE q.agent_id=? AND q.status='dispatched' AND e.physical_session_id=?",
        )?
        .query_map([session.to_string(), turn], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (device, uid, host, sender) in from {
        let origin = super::queue::origin(device, uid, host, sender.as_deref())?;
        super::authorization::input_origin(db, session, origin)?;
    }
    match id {
        Some(project) => {
            let mut all: Vec<OutboundGrant> = listed(db, project, OUTBOUND)?;
            // What only looks into something reaches its model, and nothing else outside.
            // Nor does one that has to do without what others left there.
            let session = session.to_string();
            let own = format!(
                "SELECT 1 FROM work_items w JOIN work_items r ON r.id=w.parent_id WHERE w.bound_agent_id=? AND {}
                   AND r.plan_artifact_json->>'$.race.sandbox'",
                super::race::UNDECIDED
            );
            if super::ways::of_session(db, &session)?.is_some()
                || db.prepare_cached(&own)?.exists([&session])?
            {
                all.retain(|grant| grant.as_str().starts_with("llm:"));
            }
            Ok(all)
        }
        None => Ok(super::bots::stands_for(db, &session.to_string())?
            .map(|agent| OutboundGrant::agent(&agent))
            .into_iter()
            .collect()),
    }
}

fn set_harness_env(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    id: &str,
    mut names: Vec<String>,
) -> Result<Vec<String>> {
    authorize(tx, caller)?;
    let valid = |n: &str| {
        n.len() <= 128
            && !n.starts_with("SEI_")
            && n.chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if names.len() > 32 || !names.iter().all(|n| valid(n)) {
        return Err(StoreError::EnvNames);
    }
    names.sort();
    names.dedup();
    set_listed(tx, id, HARNESS_ENV, &names)?;
    Ok(names)
}

impl ProjectStore for StorePool {
    async fn init_space(&self) -> StoreResult<SpaceInit> {
        let writer = self.writer.clone();
        blocking::unblock(move || writer.transaction(None, ensure_space))
            .await
            .map_err(Into::into)
    }

    async fn register_project(
        &self,
        caller: &StoreCaller,
        request: &ProjectRegistration,
    ) -> StoreResult<RegisteredProject> {
        let (writer, caller, request) = (self.writer.clone(), caller.clone(), request.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| register(tx, &caller, &request))
        })
        .await
        .map_err(Into::into)
    }

    async fn adopt(
        &self,
        caller: &StoreCaller,
        session: AgentId,
        to: &Adopt,
    ) -> StoreResult<RegisteredProject> {
        let (caller, to) = (caller.clone(), to.clone());
        self.queued(move |tx| adopt(tx, &caller, &session.to_string(), &to))
            .await
    }

    async fn remove_project(&self, caller: &StoreCaller, id: ProjectId) -> StoreResult<()> {
        let (writer, caller) = (self.writer.clone(), caller.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| remove(tx, &caller, &id.to_string()))
        })
        .await
        .map_err(Into::into)
    }

    async fn project_settings(&self, id: ProjectId) -> StoreResult<ProjectSettings> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| settings(db, &id.to_string())))
            .await
            .map_err(Into::into)
    }

    async fn set_project_settings(
        &self,
        caller: &StoreCaller,
        id: ProjectId,
        to: &ProjectSettings,
    ) -> StoreResult<()> {
        let (caller, to) = (caller.clone(), to.clone());
        self.queued(move |tx| set_settings(tx, &caller, &id.to_string(), &to))
            .await
    }

    async fn quiet_projects(&self) -> StoreResult<Vec<String>> {
        let pool = self.clone();
        blocking::unblock(move || {
            pool.read(|db| {
                let mut query = db.prepare(
                    "SELECT id FROM projects WHERE meta_json->>'$.quiet'=1 AND deleted_at IS NULL",
                )?;
                let ids = query
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(ids)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn archive_project(&self, caller: &StoreCaller, id: ProjectId) -> StoreResult<()> {
        let caller = caller.clone();
        self.queued(move |tx| archive(tx, &caller, &id.to_string()))
            .await
    }

    async fn restore_project(
        &self,
        caller: &StoreCaller,
        id: ProjectId,
    ) -> StoreResult<RegisteredProject> {
        let (writer, caller) = (self.writer.clone(), caller.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| restore(tx, &caller, &id.to_string()))
        })
        .await
        .map_err(Into::into)
    }

    async fn projects(&self) -> StoreResult<Vec<(RegisteredProject, ProjectState)>> {
        self.reading(|db| {
            let mut query = db.prepare(
                "SELECT id,title,paused_at,archived_at FROM projects WHERE deleted_at IS NULL ORDER BY id",
            )?;
            let rows = query.query_map([], |r| {
                let state = ProjectState {
                    name: r.get(1)?,
                    paused_at: r.get(2)?,
                    archived_at: r.get(3)?,
                };
                Ok((r.get::<_, String>(0)?, state))
            })?;
            rows.map(|row| {
                let (id, state) = row?;
                Ok((load(db, &id)?, state))
            })
            .collect()
        })
        .await
    }

    async fn harness_env(&self, id: ProjectId) -> StoreResult<Vec<String>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| listed(db, &id.to_string(), HARNESS_ENV)))
            .await
            .map_err(Into::into)
    }

    async fn set_harness_env(
        &self,
        caller: &StoreCaller,
        id: ProjectId,
        names: Vec<String>,
    ) -> StoreResult<Vec<String>> {
        let (writer, caller) = (self.writer.clone(), caller.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                set_harness_env(tx, &caller, &id.to_string(), names)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn outbound(&self, id: ProjectId) -> StoreResult<Vec<OutboundGrant>> {
        self.reading(move |db| outbound(db, &id.to_string())).await
    }

    async fn set_outbound(
        &self,
        caller: &StoreCaller,
        id: ProjectId,
        mut grants: Vec<OutboundGrant>,
    ) -> StoreResult<Vec<OutboundGrant>> {
        grants.sort();
        grants.dedup();
        let caller = caller.clone();
        let device = self.writer.acting.map(|acting| acting.device.to_string());
        self.queued(move |tx| {
            authorize(tx, &caller)?;
            let id = id.to_string();
            let before = outbound(tx, &id)?;
            let mut by: BTreeMap<String, String> = listed(tx, &id, OUTBOUND_BY)?;
            by.retain(|grant, _| grants.iter().any(|g| g.as_str() == grant));
            if let Some(device) = device {
                let new = grants.iter().filter(|grant| !before.contains(grant));
                by.extend(new.map(|grant| (grant.as_str().to_owned(), device.clone())));
            }
            set_listed(tx, &id, OUTBOUND, &grants)?;
            set_listed(tx, &id, OUTBOUND_BY, &by)?;
            Ok(grants.clone())
        })
        .await
    }

    async fn outbound_now(
        &self,
        id: Option<ProjectId>,
        session: AgentId,
    ) -> StoreResult<Vec<OutboundGrant>> {
        let id = id.map(|id| id.to_string());
        self.reading(move |db| outbound_now(db, id.as_deref(), session))
            .await
    }

    async fn project(&self, id: ProjectId) -> StoreResult<RegisteredProject> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| load(db, &id.to_string())))
            .await
            .map_err(Into::into)
    }
}
