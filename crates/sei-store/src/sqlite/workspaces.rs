//! Workspace records and their checkouts. Disk work happens in the control plane.
use super::{
    Result, StoreError, StorePool, authorization,
    project::{NOW, new_id},
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use sei_types::{
    id::{CheckoutId, WorkspaceId, WorkspaceSurfaceId},
    sanitize::canonical_content_sha256,
    schema::{CheckoutKind, GrantTarget, Permission, WorkspaceSurface, WorkspaceTriageStatus},
    store::{StoreCaller, StoreResult, WorkspaceCreate, WorkspaceStore, WorkspaceView},
};

const METHOD: &str = "workspace.create";

fn enum_text<T: serde::Serialize>(value: T) -> Result<String> {
    Ok(serde_json::to_value(value)?
        .as_str()
        .ok_or(StoreError::InvalidEvent)?
        .to_owned())
}

fn enum_value<T: serde::de::DeserializeOwned>(text: String) -> Result<T> {
    serde_json::from_value(text.into()).map_err(|_| StoreError::Reconcile)
}

/// The receipt owner. A device needs `workspace.manage` on the project.
fn caller_key(
    db: &Connection,
    caller: &StoreCaller,
    project: Option<&sei_types::id::ProjectId>,
) -> Result<String> {
    match caller {
        StoreCaller::Host => Ok("host".into()),
        StoreCaller::Local { .. } => Err(StoreError::Forbidden),
        StoreCaller::Device { id, member_id } => {
            let auth = authorization::device_authority(db, *id, member_id)?;
            let target =
                project.map_or(GrantTarget::Space(auth.space), |p| GrantTarget::Project(*p));
            auth.require(Permission::WorkspaceManage, target)?;
            Ok(id.to_string())
        }
    }
}

/// Agent `a` works in checkout `c`. One that names no checkout has its workspace's.
const HERE: &str = "(a.checkout_id=c.id OR (a.checkout_id IS NULL AND a.workspace_id IN
    (SELECT o.id FROM workspaces o WHERE o.checkout_id=c.id)))";

pub(super) fn view(db: &Connection, id: &str) -> Result<WorkspaceView> {
    let row = db
        .query_row(
            &format!("SELECT w.id,w.project_id,w.checkout_id,w.title,w.triage_status,c.kind,c.root_path,c.branch,
                c.base_ref,c.is_sei_managed,c.repos_json,c.cleaned_at IS NOT NULL,
                (SELECT count(*) FROM workspaces o WHERE o.checkout_id=c.id AND o.id<>w.id
                   AND o.archived_at IS NULL AND o.deleted_at IS NULL),
                (SELECT count(*) FROM agents a WHERE a.status='running' AND {HERE}),
                (SELECT count(*) FROM agents a WHERE a.deleted_at IS NULL AND {HERE})
                 + (SELECT count(*) FROM work_items t WHERE t.workspace_id=w.id)
             FROM workspaces w JOIN checkouts c ON c.id=w.checkout_id
             WHERE w.id=? AND w.deleted_at IS NULL"),
            [id],
            |r| {
                Ok((
                    (r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?),
                    (r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?),
                    (r.get::<_, String>(6)?, r.get(7)?, r.get(8)?, r.get(9)?),
                    (r.get::<_, Option<String>>(10)?, r.get(11)?),
                    (r.get::<_, i64>(12)?, r.get::<_, i64>(13)?, r.get::<_, i64>(14)?),
                ))
            },
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    let (
        (wid, pid, cid),
        (title, triage, kind),
        (root_path, branch, base_ref, managed),
        (repos, cleaned),
        counts,
    ) = row;
    let bad = |_| StoreError::Reconcile;
    Ok(WorkspaceView {
        workspace_id: wid.parse().map_err(bad)?,
        project_id: pid.parse().map_err(bad)?,
        checkout_id: cid.parse().map_err(bad)?,
        title,
        triage_status: enum_value(triage)?,
        kind: enum_value(kind)?,
        root_path,
        branch,
        base_ref,
        managed,
        repos: repos.map(|r| serde_json::from_str(&r)).transpose()?,
        cleaned,
        other_refs: counts.0.unsigned_abs(),
        running_agents: counts.1.unsigned_abs(),
        owners: counts.2.unsigned_abs(),
    })
}

fn digest(req: &WorkspaceCreate) -> Result<String> {
    let mut value = serde_json::to_value(req)?;
    value
        .as_object_mut()
        .ok_or(StoreError::InvalidEvent)?
        .remove("idempotency_key");
    Ok(canonical_content_sha256(&value)?)
}

fn replay(
    db: &Connection,
    caller: &StoreCaller,
    req: &WorkspaceCreate,
) -> Result<Option<WorkspaceView>> {
    let key = caller_key(db, caller, Some(&req.project_id))?;
    let prior: Option<(String, String, Option<String>)> = db
        .query_row(
            "SELECT method,payload_sha256,response_json FROM rpc_idempotency_receipts
             WHERE kind='rpc' AND caller_key=? AND idempotency_key=? AND julianday(expires_at)>julianday('now')",
            (&key, &req.idempotency_key),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((method, hash, id)) = prior else {
        return Ok(None);
    };
    if method != METHOD || hash != digest(req)? {
        return Err(StoreError::KeyConflict);
    }
    view(db, &id.ok_or(StoreError::Reconcile)?).map(Some)
}

fn create(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    req: &WorkspaceCreate,
) -> Result<WorkspaceView> {
    if let Some(prior) = replay(tx, caller, req)? {
        return Ok(prior);
    }
    let key = caller_key(tx, caller, Some(&req.project_id))?;
    if req.idempotency_key.trim().is_empty()
        || req.title.trim().is_empty()
        || !std::path::Path::new(&req.root_path).is_absolute()
        // Only a new worktree or task folder is Sei's to delete later.
        || req.managed != matches!(req.kind, CheckoutKind::Worktree | CheckoutKind::TaskFolder)
    {
        return Err(StoreError::InvalidEvent);
    }
    let (host_id, project_host): (String, String) = tx
        .query_row(
            "SELECT ph.host_id,ph.id FROM project_hosts ph JOIN hosts h ON h.id=ph.host_id AND h.kind='local'
             JOIN projects p ON p.id=ph.project_id AND p.deleted_at IS NULL AND p.archived_at IS NULL
             WHERE ph.project_id=?",
            [req.project_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    let kind = enum_text(req.kind)?;
    // A user's own directory is one checkout, shared by every workspace that uses it.
    let shared: Option<String> = if req.managed {
        None
    } else {
        tx.query_row(
            "SELECT id FROM checkouts WHERE project_host_id=? AND kind=? AND root_path=? AND cleaned_at IS NULL",
            (&project_host, &kind, &req.root_path),
            |r| r.get(0),
        )
        .optional()?
    };
    let checkout = match shared {
        Some(id) => id,
        None => {
            let id: CheckoutId = new_id("chk_");
            tx.execute(
                &format!(
                    "INSERT INTO checkouts(id,project_host_id,kind,root_path,branch,base_ref,is_sei_managed,repos_json,created_at)
                     VALUES(?,?,?,?,?,?,?,?,{NOW})"
                ),
                rusqlite::params![
                    id.to_string(),
                    project_host,
                    kind,
                    req.root_path,
                    req.branch,
                    req.base_ref,
                    req.managed,
                    req.repos.as_ref().map(serde_json::to_string).transpose()?,
                ],
            )?;
            id.to_string()
        }
    };
    let workspace: WorkspaceId = new_id("wks_");
    tx.execute(
        &format!(
            "INSERT INTO workspaces(id,project_id,host_id,checkout_id,title,auto_archive_on_merge,created_at,updated_at)
             VALUES(?,?,?,?,?,?,{NOW},{NOW})"
        ),
        (
            workspace.to_string(),
            req.project_id.to_string(),
            host_id,
            checkout,
            req.title.trim(),
            req.managed,
        ),
    )?;
    tx.execute(
        "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json,expires_at)
         VALUES('rpc',?,?,?,?,'completed',?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 day'))
         ON CONFLICT(kind,caller_key,idempotency_key) DO UPDATE SET method=excluded.method,
           payload_sha256=excluded.payload_sha256,response_json=excluded.response_json,expires_at=excluded.expires_at",
        (&key, &req.idempotency_key, METHOD, digest(req)?, workspace.to_string()),
    )?;
    view(tx, &workspace.to_string())
}

fn set_triage(
    tx: &Transaction<'_>,
    id: &str,
    status: WorkspaceTriageStatus,
) -> Result<WorkspaceView> {
    let current = view(tx, id)?;
    if current.triage_status == WorkspaceTriageStatus::Archived {
        return if status == WorkspaceTriageStatus::Archived {
            Ok(current)
        } else {
            Err(StoreError::Conflict)
        };
    }
    if status == WorkspaceTriageStatus::Archived {
        super::repos::workspace::archive(tx, current.workspace_id)?;
    } else {
        tx.execute(
            &format!("UPDATE workspaces SET triage_status=?,updated_at={NOW} WHERE id=?"),
            (enum_text(status)?, id),
        )?;
    }
    view(tx, id)
}

impl WorkspaceStore for StorePool {
    async fn workspace_replay(
        &self,
        caller: &StoreCaller,
        request: &WorkspaceCreate,
    ) -> StoreResult<Option<WorkspaceView>> {
        let (pool, caller, request) = (self.clone(), caller.clone(), request.clone());
        blocking::unblock(move || pool.read(|db| replay(db, &caller, &request)))
            .await
            .map_err(Into::into)
    }

    async fn create_workspace(
        &self,
        caller: &StoreCaller,
        request: &WorkspaceCreate,
    ) -> StoreResult<WorkspaceView> {
        let (writer, caller, request) = (self.writer.clone(), caller.clone(), request.clone());
        blocking::unblock(move || writer.transaction(None, move |tx| create(tx, &caller, &request)))
            .await
            .map_err(Into::into)
    }

    async fn workspace(&self, id: WorkspaceId) -> StoreResult<WorkspaceView> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| view(db, &id.to_string())))
            .await
            .map_err(Into::into)
    }

    async fn settle_workspace(&self, id: WorkspaceId) -> StoreResult<WorkspaceView> {
        let writer = self.writer.clone();
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                set_triage(tx, &id.to_string(), WorkspaceTriageStatus::Settled)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn archive_workspace(
        &self,
        caller: &StoreCaller,
        id: WorkspaceId,
    ) -> StoreResult<WorkspaceView> {
        let (writer, caller) = (self.writer.clone(), caller.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                let project = view(tx, &id.to_string())?.project_id;
                caller_key(tx, &caller, Some(&project))?;
                set_triage(tx, &id.to_string(), WorkspaceTriageStatus::Archived)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn mark_checkout_cleaned(&self, id: CheckoutId) -> StoreResult<()> {
        let writer = self.writer.clone();
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                tx.execute(
                    &format!("UPDATE checkouts SET cleaned_at={NOW} WHERE id=? AND is_sei_managed=1 AND cleaned_at IS NULL"),
                    [id.to_string()],
                )?;
                Ok(())
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn managed_checkouts(&self) -> StoreResult<Vec<String>> {
        let pool = self.clone();
        blocking::unblock(move || {
            pool.read(|db| {
                db.prepare("SELECT root_path FROM checkouts WHERE is_sei_managed=1")?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()
                    .map_err(Into::into)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn add_surface(&self, surface: &WorkspaceSurface) -> StoreResult<String> {
        let (writer, s) = (self.writer.clone(), surface.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                let open = "SELECT 1 FROM workspaces WHERE id=? AND archived_at IS NULL AND deleted_at IS NULL";
                if !tx.prepare(open)?.exists([s.workspace_id.to_string()])? {
                    return Err(StoreError::Conflict);
                }
                let since = tx.query_row(
                    &format!(
                        "INSERT INTO workspace_surfaces(id,workspace_id,kind,name,cwd,port,preview_url,stop_on_settle,meta_json,created_at)
                         VALUES(?,?,?,?,?,?,?,?,?,{NOW}) RETURNING created_at"
                    ),
                    (
                        s.id.to_string(),
                        s.workspace_id.to_string(),
                        enum_text(s.kind)?,
                        s.name,
                        s.cwd,
                        s.port,
                        s.preview_url,
                        s.stop_on_settle,
                        s.meta_json.map(|m| m.to_string()),
                    ),
                    |r| r.get(0),
                )?;
                Ok(since)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn surfaces(&self) -> StoreResult<Vec<WorkspaceSurface>> {
        let pool = self.clone();
        blocking::unblock(move || {
            pool.read(|db| {
                let mut found = db.prepare(
                    "SELECT id,workspace_id,kind,name,cwd,port,preview_url,stop_on_settle,meta_json,created_at
                     FROM workspace_surfaces ORDER BY id",
                )?;
                let mut rows = found.query([])?;
                let mut surfaces = Vec::new();
                while let Some(r) = rows.next()? {
                    let id = |i| -> Result<String> { Ok(r.get(i)?) };
                    surfaces.push(WorkspaceSurface {
                        id: id(0)?.parse().map_err(|_| StoreError::Reconcile)?,
                        workspace_id: id(1)?.parse().map_err(|_| StoreError::Reconcile)?,
                        kind: enum_value(id(2)?)?,
                        name: r.get(3)?,
                        cwd: r.get(4)?,
                        port: r.get(5)?,
                        preview_url: r.get(6)?,
                        stop_on_settle: r.get(7)?,
                        meta_json: (r.get::<_, Option<String>>(8)?)
                            .map(|m| serde_json::from_str(&m))
                            .transpose()?,
                        created_at: r.get(9)?,
                    });
                }
                Ok(surfaces)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn remove_surface(&self, id: WorkspaceSurfaceId) -> StoreResult<()> {
        let writer = self.writer.clone();
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                tx.execute(
                    "DELETE FROM workspace_surfaces WHERE id=?",
                    [id.to_string()],
                )?;
                Ok(())
            })
        })
        .await
        .map_err(Into::into)
    }
}
