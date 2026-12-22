use super::{Result, StoreError};
use rusqlite::{Connection, Row, types::ValueRef};
use sei_types::{
    id::AgentId,
    schema::{
        HANDOFF_PROOF_VERSION, ReadEvent, SUPPORTED_MAX_SCHEMA_VERSION, supports_event_version,
    },
};
use serde_json::{Map, Value};

/// Archived history can be followed by new events once its Session is open again, but not by those
/// of a Sei that does not know what is in it.
fn require_open(db: &Connection, agent: AgentId) -> Result<()> {
    let agent = agent.to_string();
    super::seal::not_archived(db, &agent)?;
    let newer = db
        .prepare_cached(
            "SELECT 1 FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
             JOIN session_seals s ON s.segment_id=p.member_id
             WHERE a.id=? AND (p.end_seq IS NULL OR p.end_seq>0) AND s.max_schema_version>? LIMIT 1",
        )?
        .exists((agent, SUPPORTED_MAX_SCHEMA_VERSION))?;
    if newer {
        return Err(StoreError::NewerSchema);
    }
    Ok(())
}

pub(super) fn require_writable(db: &Connection, agent: AgentId) -> Result<()> {
    require_open(db, agent)?;
    let mut kinds = db
        .prepare_cached("SELECT DISTINCT kind,schema_version FROM agent_events WHERE agent_id=?")?;
    let mut rows = kinds.query([agent.to_string()])?;
    while let Some(row) = rows.next()? {
        let version: i64 = row.get(1)?;
        if !supports_event_version(&row.get::<_, String>(0)?, version as u64) {
            return Err(StoreError::NewerSchema);
        }
    }
    Ok(())
}

/// Cache only contiguous, immutable positions. A rollback also rolls back the checked prefix.
/// Each fork checks its own visible upper bound, including a cut before an unknown event.
pub(super) fn fence_writer(tx: &rusqlite::Transaction<'_>, agent: AgentId) -> Result<()> {
    require_open(tx, agent)?;
    let mut path = tx.prepare_cached("SELECT p.member_id,coalesce(p.end_seq,
        (SELECT max(stream_seq) FROM timeline_events WHERE segment_id=p.member_id),0),max(coalesce(c.through_seq,0),
        coalesce((SELECT max(last_stream_seq) FROM session_seals WHERE segment_id=p.member_id),0))
        FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
        LEFT JOIN temp.checked_prefix c ON c.segment_id=p.member_id WHERE a.id=?")?;
    let mut bounds = path.query([agent.to_string()])?;
    while let Some(row) = bounds.next()? {
        let (segment, end, start): (i64, i64, i64) = (row.get(0)?, row.get(1)?, row.get(2)?);
        if start >= end {
            continue;
        }
        let mut q = tx.prepare_cached(
            "SELECT stream_seq,kind,schema_version FROM timeline_events
            WHERE segment_id=? AND stream_seq>? AND stream_seq<=? ORDER BY stream_seq",
        )?;
        let mut events = q.query((segment, start, end))?;
        let mut prefix = start;
        while let Some(event) = events.next()? {
            let version: i64 = event.get(2)?;
            if !supports_event_version(&event.get::<_, String>(1)?, version as u64) {
                return Err(StoreError::NewerSchema);
            }
            if prefix.checked_add(1) == Some(event.get(0)?) {
                prefix += 1;
            }
        }
        if prefix > start {
            tx.execute(
                "INSERT INTO temp.checked_prefix VALUES(?,?) ON CONFLICT(segment_id)
                DO UPDATE SET through_seq=excluded.through_seq",
                (segment, prefix),
            )?;
        }
    }
    Ok(())
}

type Upgrade = fn(&mut Value) -> Result<()>;

/// The first durable payload version is 1. Each subsequent version adds one pure step here.
const UPGRADES: &[Upgrade] = &[];

fn projected_payload(mut payload: Value, version: u32, steps: &[Upgrade]) -> Result<Value> {
    let start = version.checked_sub(1).ok_or(StoreError::InvalidEvent)? as usize;
    for upgrade in steps.get(start..).unwrap_or_default() {
        upgrade(&mut payload)?;
    }
    Ok(payload)
}

pub(super) fn decode(row: &Row<'_>) -> Result<ReadEvent> {
    let version: u32 = row.get("schema_version")?;
    let mut object = Map::new();
    for (i, name) in row.as_ref().column_names().enumerate() {
        if matches!(name, "agent_id" | "batch_request_sha256") {
            continue;
        } // Expose the original writer. The batch proof is private to storage.
        let value = match name {
            "is_state_block" => Value::Bool(row.get(i)?),
            "payload_json" => {
                let json: String = row.get(i)?;
                if row.get::<_, u32>("codec")? == 254 {
                    serde_json::from_str(&json)?
                } else if version == HANDOFF_PROOF_VERSION
                    && row.get::<_, String>("kind")? == "handoff"
                {
                    if row.get::<_, String>("actor_kind")? != "system"
                        || row.get::<_, u32>("codec")? != 0
                    {
                        return Err(StoreError::InvalidEvent);
                    }
                    let stored = super::replay::StoredHandoff::decode(
                        &json,
                        &row.get::<_, String>("content_sha256")?,
                        &row.get::<_, String>("id")?,
                    )?;
                    serde_json::to_value(stored.handoff)?
                } else if version == sei_types::schema::DISPATCH_INTENT_VERSION
                    && row.get::<_, String>("kind")? == "execution.observed"
                {
                    let stored = super::dispatch::StoredDispatch::decode(
                        &json,
                        &row.get::<_, String>("content_sha256")?,
                        &row.get::<_, String>("id")?,
                    )?;
                    if row.get::<_, Option<String>>("causation_event_id")?
                        != stored
                            .store_operation
                            .result
                            .appended
                            .first()
                            .map(ToString::to_string)
                    {
                        return Err(StoreError::Reconcile);
                    }
                    serde_json::to_value(stored.dispatch)?
                } else if version == sei_types::schema::TERMINAL_PAUSE_VERSION
                    && row.get::<_, String>("kind")? == "execution.observed"
                {
                    let stored = super::settlement::StoredTerminal::decode(
                        &json,
                        &row.get::<_, String>("content_sha256")?,
                        &row.get::<_, String>("id")?,
                    )?;
                    if row.get::<_, Option<String>>("turn_id")?.as_ref()
                        != Some(&stored.target.turn_id)
                        || row.get::<_, Option<String>>("causation_event_id")?
                            != Some(stored.dispatch_id.to_string())
                        || row.get::<_, Option<String>>("physical_session_id")?
                            != Some(stored.target.physical_session_id.to_string())
                    {
                        return Err(StoreError::Reconcile);
                    }
                    serde_json::to_value(stored.observation)?
                } else if version == sei_types::schema::RETRY_INTENT_VERSION
                    && row.get::<_, String>("kind")? == "execution.observed"
                {
                    let stored = super::retry::StoredRetry::decode(
                        &json,
                        &row.get::<_, String>("content_sha256")?,
                        &row.get::<_, String>("id")?,
                    )?;
                    serde_json::to_value(stored.intent)?
                } else if version != 1 {
                    serde_json::from_str(&json)?
                } else {
                    projected_payload(serde_json::from_str(&json)?, version, UPGRADES)?
                }
            }
            _ => match row.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => Value::from(n),
                ValueRef::Text(_) => Value::String(row.get(i)?),
                _ => return Err(StoreError::InvalidEvent),
            },
        };
        object.insert(
            if name == "writer_agent_id" {
                "agent_id"
            } else {
                name
            }
            .into(),
            value,
        );
    }
    Ok(serde_json::from_value(Value::Object(object))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn projecting_an_older_payload_never_rewrites_the_row() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE history(v INTEGER,payload TEXT); INSERT INTO history VALUES(1,'{\"old\":\"text\"}');").unwrap();
        let read = || {
            db.query_row("SELECT v,payload FROM history", [], |r| {
                Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?))
            })
            .unwrap()
        };
        let (v, bytes) = read();
        // A fixture upgrade exercises the path before a second payload version ships.
        let result = projected_payload(
            serde_json::from_str(&bytes).unwrap(),
            v,
            &[|p| {
                let obj = p.as_object_mut().ok_or(StoreError::InvalidEvent)?;
                let value = obj.remove("old").ok_or(StoreError::InvalidEvent)?;
                obj.insert("text".into(), value);
                Ok(())
            }],
        )
        .unwrap();
        assert_eq!(result, serde_json::json!({"text":"text"}));
        assert_eq!(read(), (v, bytes));
    }
}
