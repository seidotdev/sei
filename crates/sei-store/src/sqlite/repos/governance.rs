use crate::sqlite::{Result, StoreError};
use rusqlite::Transaction;
use sei_types::{id::GateId, schema::GateStatus};

pub(in crate::sqlite) fn resolve(
    tx: &Transaction<'_>,
    id: GateId,
    expected: GateStatus,
    status: GateStatus,
    resolution: serde_json::Value,
) -> Result<()> {
    if expected != GateStatus::Pending || status == GateStatus::Pending {
        return Err(StoreError::Conflict);
    }
    let changed = tx.execute(
        "UPDATE gates SET status=?, resolution_json=?, resolved_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE id=? AND status='pending'",
        (serde_json::to_value(status)?.as_str(), resolution.to_string(), id.to_string()),
    )?;
    if changed != 1 {
        return Err(StoreError::Conflict);
    }
    Ok(())
}
