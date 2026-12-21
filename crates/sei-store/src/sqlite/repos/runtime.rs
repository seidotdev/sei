use crate::sqlite::{Result, StoreError};
use rusqlite::Transaction;
use std::num::NonZeroU64;

pub(in crate::sqlite) fn renew(
    tx: &Transaction<'_>,
    run: &str,
    step: &str,
    token: NonZeroU64,
    owner: &str,
    expires_at: &str,
) -> Result<()> {
    let available: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='run_steps')",
        [],
        |r| r.get(0),
    )?;
    if !available {
        return Err(StoreError::Conflict);
    }
    let token = i64::try_from(token.get()).map_err(|_| StoreError::Conflict)?;
    let updated = tx.execute(
        "UPDATE run_steps SET lease_expires_at=?1 WHERE run_id=?2 AND step_name=?3 AND fencing_token=?4
         AND lease_owner=?5 AND julianday(lease_expires_at)>julianday('now')
         AND julianday(?1)>julianday(lease_expires_at)",
        (expires_at, run, step, token, owner),
    )?;
    if updated != 1 {
        return Err(StoreError::Conflict);
    }
    Ok(())
}
