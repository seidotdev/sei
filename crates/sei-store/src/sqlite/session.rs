//! Sessions a project's coordinator delegates a turn to.
use super::{
    Result, StoreError, StorePool, authorization,
    project::{NOW, new_id},
};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, PhysicalSessionId},
    sanitize::canonical_content_sha256,
    schema::{GrantTarget, Permission},
    store::{DelegatedSession, SessionDelegation, SessionStore, StoreCaller, StoreResult},
};
use serde_json::json;

const METHOD: &str = "session.exec";

fn delegate(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    req: &SessionDelegation,
) -> Result<DelegatedSession> {
    let caller_key = match caller {
        StoreCaller::Host => "host".to_owned(),
        StoreCaller::Device { id, member_id } => {
            let auth = authorization::device_authority(tx, *id, member_id)?;
            auth.require(Permission::WorkspaceManage, GrantTarget::Space(auth.space))?;
            id.to_string()
        }
    };
    if req.idempotency_key.trim().is_empty()
        || req.title.trim().is_empty()
        || req.provider.is_empty()
    {
        return Err(StoreError::InvalidEvent);
    }
    let digest = canonical_content_sha256(&json!({
        "workspace_id": req.workspace_id, "title": req.title, "provider": req.provider,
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
        let mut original: DelegatedSession =
            serde_json::from_str(json.as_deref().ok_or(StoreError::Reconcile)?)
                .map_err(|_| StoreError::Reconcile)?;
        original.fresh = false;
        original.status = tx.query_row(
            "SELECT status FROM agents WHERE id=?",
            [original.session_id.to_string()],
            |r| r.get(0),
        )?;
        return Ok(original);
    }
    // The workspace must be live and its project active; the coordinator delegates.
    let (project, coordinator, host): (String, String, Option<String>) = tx
        .query_row(
            "SELECT w.project_id, a.id, (SELECT id FROM hosts WHERE kind='local' AND deleted_at IS NULL ORDER BY created_at LIMIT 1)
             FROM workspaces w JOIN projects p ON p.id=w.project_id AND p.deleted_at IS NULL
             JOIN agents a ON a.project_id=p.id AND a.bot_role='project_coordinator'
             WHERE w.id=? AND w.archived_at IS NULL AND w.deleted_at IS NULL",
            [req.workspace_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or(StoreError::Conflict)?;
    let session: AgentId = new_id("agt_");
    let physical: PhysicalSessionId = new_id("psn_");
    let segment: i64 = tx.query_row(
        &format!("INSERT INTO segments(segment_uuid,created_at) VALUES(lower(hex(randomblob(16))),{NOW}) RETURNING segment_id"),
        [],
        |r| r.get(0),
    )?;
    tx.execute("INSERT INTO segment_paths VALUES(?1,?1,NULL)", [segment])?;
    tx.execute(
        &format!("INSERT INTO agents(id,kind,workspace_id,project_id,head_segment_id,parent_agent_id,title,status,active_physical_session_id,model_config_json,created_at,updated_at)
         VALUES(?,'session',?,?,?,?,?,'running',?,'{{}}',{NOW},{NOW})"),
        (session.to_string(), req.workspace_id.to_string(), &project, segment, &coordinator, req.title.trim(), physical.to_string()),
    )?;
    tx.execute(
        &format!("INSERT INTO physical_sessions(id,agent_id,ordinal,provider,host_id,status,created_at,updated_at)
         VALUES(?,?,1,?,?,'delivering',{NOW},{NOW})"),
        (physical.to_string(), session.to_string(), &req.provider, host),
    )?;
    let delegated = DelegatedSession {
        session_id: session,
        physical_session_id: physical,
        coordinator_id: coordinator.parse().map_err(|_| StoreError::Reconcile)?,
        workspace_id: req.workspace_id,
        fresh: true,
        status: "running".into(),
    };
    tx.execute(
        "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state,response_json,expires_at)
         VALUES('rpc',?,?,?,?,'completed',?,strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 day'))
         ON CONFLICT(kind,caller_key,idempotency_key) DO UPDATE SET method=excluded.method,
           payload_sha256=excluded.payload_sha256,response_json=excluded.response_json,expires_at=excluded.expires_at",
        (&caller_key, &req.idempotency_key, METHOD, &digest, serde_json::to_string(&delegated)?),
    )?;
    Ok(delegated)
}

fn finish(
    tx: &Transaction<'_>,
    session: &DelegatedSession,
    thread: Option<&str>,
    succeeded: bool,
) -> Result<()> {
    tx.execute(
        &format!("UPDATE physical_sessions SET native_thread_id=coalesce(?,native_thread_id),status=?,updated_at={NOW} WHERE id=?"),
        (thread, if succeeded { "closed" } else { "failed" }, session.physical_session_id.to_string()),
    )?;
    tx.execute(
        &format!("UPDATE agents SET status=?,updated_at={NOW} WHERE id=? AND status='running'"),
        (
            if succeeded { "idle" } else { "error" },
            session.session_id.to_string(),
        ),
    )?;
    Ok(())
}

impl SessionStore for StorePool {
    async fn delegate_session(
        &self,
        caller: &StoreCaller,
        request: &SessionDelegation,
    ) -> StoreResult<DelegatedSession> {
        let (writer, caller, request) = (self.writer.clone(), caller.clone(), request.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| delegate(tx, &caller, &request))
        })
        .await
        .map_err(Into::into)
    }

    async fn finish_session(
        &self,
        session: &DelegatedSession,
        native_thread_id: Option<String>,
        succeeded: bool,
    ) -> StoreResult<()> {
        let (writer, session) = (self.writer.clone(), session.clone());
        blocking::unblock(move || {
            writer.transaction(None, move |tx| {
                finish(tx, &session, native_thread_id.as_deref(), succeeded)
            })
        })
        .await
        .map_err(Into::into)
    }
}
