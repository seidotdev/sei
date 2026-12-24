//! Which phones get notices through a push gateway.
use super::{Result, StoreError, StorePool};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sei_types::{
    id::DeviceId,
    push::Provider,
    store::{PushRegistration, PushState, PushStore, StoreResult},
};
use serde_json::Value;

const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%fZ','now')";

fn registrations(db: &Connection) -> Result<Vec<PushRegistration>> {
    let mut query = db.prepare_cached(
        "SELECT id,device_id,provider,gateway,space_key,salt,push_key,state,told_json,since,
           (julianday('now')-julianday(since))*86400
         FROM push_registrations ORDER BY since,id",
    )?;
    let mut rows = query.query([])?;
    let mut found = Vec::new();
    while let Some(r) = rows.next()? {
        let told: Option<String> = r.get(8)?;
        found.push(PushRegistration {
            id: r.get(0)?,
            device_id: (r.get::<_, String>(1)?.parse()).map_err(|_| StoreError::Reconcile)?,
            provider: match r.get_ref(2)?.as_str().map_err(rusqlite::Error::from)? {
                "apns" => Provider::Apns,
                _ => Provider::Fcm,
            },
            gateway: r.get(3)?,
            space_key: r.get(4)?,
            salt: r.get(5)?,
            push_key: r.get(6)?,
            state: match r.get_ref(7)?.as_str().map_err(rusqlite::Error::from)? {
                "pending" => PushState::Pending,
                "active" => PushState::Active,
                _ => PushState::Retired,
            },
            told: told.map(|told| serde_json::from_str(&told)).transpose()?,
            since: r.get(9)?,
            age_seconds: r.get::<_, f64>(10)? as i64,
        });
    }
    Ok(found)
}

fn retire(tx: &Transaction<'_>, device: DeviceId) -> Result<bool> {
    let ended = tx.execute(
        &format!(
            "UPDATE push_registrations SET state='retired',told_json=NULL,since={NOW}
             WHERE device_id=? AND state<>'retired'"
        ),
        [device.to_string()],
    )?;
    Ok(ended > 0)
}

impl PushStore for StorePool {
    async fn push_registrations(&self) -> StoreResult<Vec<PushRegistration>> {
        self.reading(registrations).await
    }

    async fn push_begin(&self, new: PushRegistration) -> StoreResult<()> {
        self.queued(move |tx| {
            let live = "SELECT 1 FROM paired_devices WHERE id=? AND revoked_at IS NULL";
            if !tx.prepare_cached(live)?.exists([new.device_id.to_string()])? {
                return Err(StoreError::Revoked);
            }
            retire(tx, new.device_id)?;
            tx.execute(
                &format!(
                    "INSERT INTO push_registrations(id,device_id,provider,gateway,space_key,salt,push_key,state,since)
                     VALUES(?,?,?,?,?,?,?,'pending',{NOW})"
                ),
                params![
                    new.id,
                    new.device_id.to_string(),
                    new.provider.name(),
                    new.gateway,
                    new.space_key,
                    new.salt,
                    new.push_key
                ],
            )?;
            Ok(())
        })
        .await
    }

    async fn push_next(&self, id: &str, of: PushState) -> StoreResult<Option<i64>> {
        let id = id.to_owned();
        let state = match of {
            PushState::Pending => "pending",
            PushState::Active => "active",
            PushState::Retired => "retired",
        };
        self.queued(move |tx| {
            let next = tx
                .query_row(
                    "UPDATE push_registrations SET seq=seq+1 WHERE id=? AND state=? RETURNING seq",
                    [&id, state],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(next)
        })
        .await
    }

    async fn push_confirmed(&self, id: &str) -> StoreResult<bool> {
        let id = id.to_owned();
        self.queued(move |tx| {
            let done = tx.execute(
                &format!(
                    "UPDATE push_registrations SET state='active',since={NOW} WHERE id=? AND state='pending'"
                ),
                [&id],
            )?;
            Ok(done == 1)
        })
        .await
    }

    async fn push_told(&self, id: &str, told: &Value) -> StoreResult<()> {
        let (id, told) = (id.to_owned(), told.to_string());
        self.queued(move |tx| {
            tx.execute(
                "UPDATE push_registrations SET told_json=? WHERE id=? AND state='active'",
                [&told, &id],
            )?;
            Ok(())
        })
        .await
    }

    async fn push_retire(&self, device: DeviceId) -> StoreResult<bool> {
        self.queued(move |tx| retire(tx, device)).await
    }

    async fn push_forget(&self, id: &str) -> StoreResult<()> {
        let id = id.to_owned();
        self.queued(move |tx| {
            tx.execute("DELETE FROM push_registrations WHERE id=?", [&id])?;
            Ok(())
        })
        .await
    }
}
