use crate::sqlite::{Result, StoreError, StorePool};
use rusqlite::Transaction;
use sei_types::id::{CheckoutId, WorkspaceId};

pub(in crate::sqlite) fn archive(tx: &Transaction<'_>, id: WorkspaceId) -> Result<()> {
    let updated = tx.execute(
        "UPDATE workspaces SET triage_status='archived', archived_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'),
         updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE id=? AND archived_at IS NULL AND deleted_at IS NULL",
        [id.to_string()],
    )?;
    if updated != 1 {
        return Err(StoreError::Conflict);
    }
    Ok(())
}

pub(in crate::sqlite) fn active_refs(pool: &StorePool, id: CheckoutId) -> Result<u64> {
    pool.read(|db| {
        let count: i64 = db.query_row(
            "SELECT count(w.id) FROM checkouts c LEFT JOIN workspaces w ON w.checkout_id=c.id
             AND w.archived_at IS NULL AND w.deleted_at IS NULL AND w.triage_status<>'archived'
             WHERE c.id=? GROUP BY c.id",
            [id.to_string()],
            |r| r.get(0),
        )?;
        count.try_into().map_err(|_| StoreError::InvalidEvent)
    })
}
