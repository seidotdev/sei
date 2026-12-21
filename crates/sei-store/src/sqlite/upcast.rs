use super::{Result, StoreError};
use rusqlite::{Connection, Row, types::ValueRef};
use sei_types::{
    id::AgentId,
    schema::{ReadEvent, SUPPORTED_MAX_SCHEMA_VERSION},
};
use serde_json::{Map, Value};

pub(super) fn require_writable(db: &Connection, agent: AgentId) -> Result<()> {
    let newer: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_events WHERE agent_id=? AND schema_version>?)",
        (agent.to_string(), SUPPORTED_MAX_SCHEMA_VERSION),
        |r| r.get(0),
    )?;
    if newer {
        Err(StoreError::NewerSchema)
    } else {
        Ok(())
    }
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
                let payload = serde_json::from_str(&row.get::<_, String>(i)?)?;
                if version > SUPPORTED_MAX_SCHEMA_VERSION || row.get::<_, u32>("codec")? == 254 {
                    payload
                } else {
                    projected_payload(payload, version, UPGRADES)?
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
