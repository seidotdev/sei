//! The checkpoint ledger. The snapshots themselves live in Git refs and the blob store.
use super::{
    Result, StoreError, StorePool,
    project::new_id,
    session::{append, head},
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction};
use sei_types::{
    event::EventContent,
    id::{CheckpointId, WorkspaceId},
    schema::{ActorKind, Checkpoint, CheckpointKind, DiaryChannel, TrustRole},
    store::{CheckpointStore, NewCheckpoint, NewEvent, StoreResult},
};
use serde_json::{Value, json};

const COLUMNS: &str = "id,workspace_id,agent_id,turn_id,parent_checkpoint_id,ordinal,kind,refs_json,status,captured_at";

fn parse<T: std::str::FromStr>(text: String) -> rusqlite::Result<T> {
    text.parse()
        .map_err(|_| rusqlite::Error::InvalidColumnType(0, text, rusqlite::types::Type::Text))
}

fn word<T: serde::de::DeserializeOwned>(text: String) -> rusqlite::Result<T> {
    serde_json::from_value(text.clone().into())
        .map_err(|_| rusqlite::Error::InvalidColumnType(0, text, rusqlite::types::Type::Text))
}

fn row(r: &Row<'_>) -> rusqlite::Result<Checkpoint> {
    Ok(Checkpoint {
        id: parse(r.get(0)?)?,
        workspace_id: parse(r.get(1)?)?,
        agent_id: parse(r.get(2)?)?,
        turn_id: r.get(3)?,
        parent_checkpoint_id: r.get::<_, Option<String>>(4)?.map(parse).transpose()?,
        ordinal: r.get(5)?,
        kind: word(r.get(6)?)?,
        refs_json: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or(Value::Null),
        status: word(r.get(8)?)?,
        captured_at: r.get(9)?,
    })
}

fn one(db: &Connection, id: &str) -> Result<Checkpoint> {
    Ok(db.query_row(
        &format!("SELECT {COLUMNS} FROM checkpoints WHERE id=?"),
        [id],
        row,
    )?)
}

fn record(tx: &Transaction<'_>, new: &NewCheckpoint) -> Result<Checkpoint> {
    let (ws, agent) = (new.workspace_id.to_string(), new.agent_id.to_string());
    let parent: Option<(String, i64)> = tx
        .query_row(
            "SELECT id,ordinal FROM checkpoints WHERE workspace_id=? AND agent_id=?
             ORDER BY ordinal DESC LIMIT 1",
            (&ws, &agent),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let kind = serde_json::to_value(new.kind)?;
    // Where the conversation stood, so that a cut there finds this code.
    let mut refs = new.refs_json.clone();
    let at = head(tx, new.agent_id)?;
    refs["at"] = tx
        .query_row(
            "SELECT seq FROM timeline_events WHERE segment_id=? AND stream_seq=?",
            (at.head_segment_id, at.stream_seq),
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .map(|seq| json!({ "segment_id": at.head_segment_id, "stream_seq": at.stream_seq, "seq": seq }))
        .into();
    tx.execute(
        "INSERT INTO checkpoints(id,workspace_id,agent_id,turn_id,parent_checkpoint_id,ordinal,kind,refs_json,captured_at)
         VALUES(?,?,?,?,?,?,?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        (
            new.id.to_string(),
            &ws,
            &agent,
            new.turn_id.as_deref(),
            parent.as_ref().map(|p| p.0.as_str()),
            parent.as_ref().map_or(1, |p| p.1 + 1),
            kind.as_str().ok_or(StoreError::InvalidEvent)?,
            refs.to_string(),
        ),
    )?;
    one(tx, &new.id.to_string())
}

fn settle(tx: &Transaction<'_>, protection: CheckpointId, outcome: &Value) -> Result<()> {
    let id = protection.to_string();
    let pre = one(tx, &id)?;
    if pre.kind != CheckpointKind::PreRollback || pre.refs_json.get("rollback").is_some() {
        return Err(StoreError::Conflict);
    }
    tx.execute(
        "UPDATE checkpoints SET refs_json=json_set(refs_json,'$.rollback',json(?)) WHERE id=?",
        (outcome.to_string(), &id),
    )?;
    let mut fields = serde_json::Map::new();
    fields.insert("action".into(), "rollback".into());
    fields.insert("protection_checkpoint_id".into(), id.into());
    if let Value::Object(more) = outcome {
        fields.extend(more.clone());
    }
    let fact = NewEvent {
        id: new_id("evt_"),
        channel: DiaryChannel::Cli,
        subagent_key: None,
        acts_for_role: TrustRole::Owner,
        turn_id: None,
        causation_event_id: None,
        trace_id: None,
        physical_session_id: None,
        raw_event_id: None,
        actor_kind: ActorKind::System,
        is_state_block: false,
        content: EventContent::Checkpoint(fields),
        occurred_at: jiff::Timestamp::now().to_string(),
    };
    append(tx, head(tx, pre.agent_id)?, vec![fact])?;
    Ok(())
}

/// Those that a purge took out of use, and whose content is still there.
pub(super) fn discarded(db: &Connection) -> Result<Vec<Checkpoint>> {
    let mut q = db.prepare(&format!(
        "SELECT {COLUMNS} FROM checkpoints WHERE status='stale' ORDER BY id"
    ))?;
    let rows = q.query_map([], row)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Its content is gone.
pub(super) fn discard(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.execute(
        "UPDATE checkpoints SET status='missing',refs_json='{}' WHERE id=? AND status='stale'",
        [id],
    )?;
    Ok(())
}

impl CheckpointStore for StorePool {
    async fn discarded_checkpoints(&self) -> StoreResult<Vec<Checkpoint>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(discarded))
            .await
            .map_err(Into::into)
    }

    async fn checkpoint_removed(&self, id: CheckpointId) -> StoreResult<()> {
        let writer = self.writer.clone();
        blocking::unblock(move || writer.transaction(None, move |tx| discard(tx, &id.to_string())))
            .await
            .map_err(Into::into)
    }

    async fn record_checkpoint(&self, new: NewCheckpoint) -> StoreResult<Checkpoint> {
        let writer = self.writer.clone();
        blocking::unblock(move || writer.transaction(None, move |tx| record(tx, &new)))
            .await
            .map_err(Into::into)
    }

    async fn find_checkpoint(&self, id: CheckpointId) -> StoreResult<Checkpoint> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| one(db, &id.to_string())))
            .await
            .map_err(Into::into)
    }

    async fn checkpoints(&self, workspace: WorkspaceId) -> StoreResult<Vec<Checkpoint>> {
        let pool = self.clone();
        blocking::unblock(move || {
            pool.read(|db| {
                let mut q = db.prepare(&format!(
                    "SELECT {COLUMNS} FROM checkpoints WHERE workspace_id=? AND status='ready' ORDER BY captured_at,ordinal"
                ))?;
                let rows = q.query_map([workspace.to_string()], row)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn settle_rollback(&self, protection: CheckpointId, outcome: Value) -> StoreResult<()> {
        let writer = self.writer.clone();
        blocking::unblock(move || {
            writer.transaction(None, move |tx| settle(tx, protection, &outcome))
        })
        .await
        .map_err(Into::into)
    }
}
