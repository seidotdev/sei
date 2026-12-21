use crate::sqlite::{Result, StoreError};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::store::LeaseFence;

fn utc_deadline(value: &str) -> Option<String> {
    use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
    let midnight;
    let timestamp = if value.parse::<sei_types::sanitize::DiaryDate>().is_ok() {
        midnight = format!("{value}T00:00:00Z");
        &midnight
    } else {
        value
    };
    OffsetDateTime::parse(timestamp, &Rfc3339)
        .ok()?
        .checked_to_offset(UtcOffset::UTC)?
        .format(&Rfc3339)
        .ok()
}

pub(in crate::sqlite) fn renew(
    tx: &Transaction<'_>,
    run: &str,
    step: &str,
    fence: LeaseFence,
    owner: &str,
    expires_at: &str,
) -> Result<()> {
    let expires_at = utc_deadline(expires_at).ok_or(StoreError::InvalidEvent)?;
    if owner.trim().is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    let old: Option<String> = tx
        .query_row(
            "SELECT lease_expires_at FROM run_steps WHERE run_id=? AND step_name=?",
            (run, step),
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let old = old
        .as_deref()
        .and_then(utc_deadline)
        .ok_or(StoreError::Conflict)?;
    let to_i64 =
        |value: std::num::NonZeroU64| i64::try_from(value.get()).map_err(|_| StoreError::Conflict);
    let updated = tx.execute(
        "UPDATE run_steps SET lease_expires_at=strftime('%Y-%m-%dT%H:%M:%fZ',?1)
         WHERE run_id=?2 AND step_name=?3 AND fencing_token=?4 AND lease_owner=?5
           AND ended_at IS NULL AND phase IN ('running','completing') AND julianday(?9)>julianday('now')
           AND julianday(?1)>julianday(?9)
           AND EXISTS(SELECT 1 FROM space_state WHERE singleton=1 AND space_generation=?6)
           AND EXISTS(SELECT 1 FROM runs WHERE id=?2 AND generation=?7 AND attempt_no=?8
                      AND outcome IS NULL AND ended_at IS NULL)
           AND EXISTS(SELECT 1 FROM run_attempts WHERE run_id=?2 AND generation=?7 AND attempt_no=?8
                      AND ended_at IS NULL)",
        (
            expires_at,
            run,
            step,
            to_i64(fence.step_token)?,
            owner,
            to_i64(fence.space_generation)?,
            to_i64(fence.run_generation)?,
            to_i64(fence.attempt_no)?,
            old,
        ),
    )?;
    if updated != 1 {
        return Err(StoreError::Conflict);
    }
    Ok(())
}
