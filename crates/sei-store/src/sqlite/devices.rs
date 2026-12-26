//! Devices that may reach this Space from elsewhere.
use super::{Result, StoreError, StorePool, authorization, repos::topology};
use rusqlite::{Connection, OptionalExtension, Row};
use sei_types::{
    error::ErrorCode,
    id::{AgentId, DeviceId, SpaceId},
    schema::{DeviceGrant, DeviceKind, DeviceTransport, PairedDevice, RevocationReason},
    store::{DeviceStore, StoreResult},
};
use serde::de::DeserializeOwned;
use serde_json::Value;

const COLUMNS: &str = "id,host_id,member_id,label,device_kind,endpoint_id,signing_public_key,
    role,scopes_json,paired_via,last_transport,last_seen_at,created_at,revoked_at,revoked_reason,
    delegated_by";

fn parse<T: DeserializeOwned>(text: Option<String>) -> Result<T> {
    serde_json::from_value(text.map_or(Value::Null, Value::String))
        .map_err(|_| StoreError::Reconcile)
}

fn device(r: &Row<'_>) -> Result<PairedDevice> {
    // A grant written in another form gives nothing; `require` refuses it as well.
    let scopes: Option<String> = r.get(8)?;
    Ok(PairedDevice {
        id: parse(r.get(0)?)?,
        host_id: parse(r.get(1)?)?,
        member_id: r.get(2)?,
        label: r.get(3)?,
        device_kind: parse(r.get(4)?)?,
        endpoint_id: r.get(5)?,
        signing_public_key: r.get(6)?,
        role: parse(r.get(7)?)?,
        scopes_json: scopes
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        paired_via: parse(r.get(9)?)?,
        last_transport: parse(r.get(10)?)?,
        last_seen_at: r.get(11)?,
        created_at: r.get(12)?,
        revoked_at: r.get(13)?,
        revoked_reason: parse(r.get(14)?)?,
        delegated_by: parse(r.get(15)?)?,
    })
}

fn devices(db: &Connection) -> Result<Vec<PairedDevice>> {
    let mut query = db.prepare(&format!(
        "SELECT {COLUMNS} FROM paired_devices ORDER BY created_at,id"
    ))?;
    let mut rows = query.query([])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        found.push(device(row)?);
    }
    Ok(found)
}

impl StorePool {
    pub(super) async fn reading<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> StoreResult<T> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(f))
            .await
            .map_err(Into::into)
    }
}

impl DeviceStore for StorePool {
    async fn devices(&self) -> StoreResult<Vec<PairedDevice>> {
        self.reading(devices).await
    }

    async fn device_by_key(&self, endpoint_id: &str) -> StoreResult<Option<PairedDevice>> {
        let key = endpoint_id.to_owned();
        self.reading(move |db| {
            let mut query = db.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM paired_devices WHERE endpoint_id=?"
            ))?;
            let mut rows = query.query([key])?;
            rows.next()?.map(device).transpose()
        })
        .await
    }

    async fn space_id(&self) -> StoreResult<SpaceId> {
        self.reading(|db| {
            db.query_row(
                "SELECT space_id FROM space_state WHERE singleton=1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|id| id.parse().ok())
            .ok_or(StoreError::Reconcile)
        })
        .await
    }

    async fn check_grants(
        &self,
        grants: Vec<DeviceGrant>,
        by: Option<DeviceId>,
    ) -> StoreResult<()> {
        self.reading(move |db| {
            authorization::validate_targets(db, &grants)?;
            by.map_or(Ok(()), |by| authorization::may_give(db, by, &grants))
        })
        .await
    }

    async fn access(&self, id: DeviceId) -> StoreResult<Option<Vec<Vec<DeviceGrant>>>> {
        let access = self.reading(move |db| authorization::access(db, id)).await;
        match access {
            Ok(access) => Ok(Some(access)),
            Err(e) if e.code == ErrorCode::DeviceRevoked => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn set_access(
        &self,
        id: DeviceId,
        grants: Vec<DeviceGrant>,
        by: Option<DeviceId>,
    ) -> StoreResult<()> {
        self.queued(move |tx| topology::set_access(tx, id, &grants, by))
            .await
    }

    async fn pair_device(&self, device: PairedDevice) -> StoreResult<()> {
        self.queued(move |tx| topology::pair(tx, device)).await
    }

    async fn replace_device(
        &self,
        id: DeviceId,
        kind: DeviceKind,
        endpoint_id: &str,
    ) -> StoreResult<()> {
        let key = endpoint_id.to_owned();
        self.queued(move |tx| topology::replace(tx, id, kind, &key))
            .await
    }

    async fn revoke_device(&self, id: DeviceId, reason: RevocationReason) -> StoreResult<()> {
        let revoked = self
            .queued(move |tx| topology::revoke(tx, id, reason))
            .await;
        // Also when it was revoked before, but not written down.
        let mut pool = self.clone();
        // A device may give up its own access.
        pool.writer.acting = None;
        blocking::unblock(move || super::transfer::record_revocations(&pool)).await?;
        revoked
    }

    async fn saw_device(
        &self,
        id: DeviceId,
        transport: Option<DeviceTransport>,
    ) -> StoreResult<()> {
        self.queued(move |tx| {
            tx.execute(
                "UPDATE paired_devices SET last_transport=?,
                   last_seen_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?",
                (serde_json::to_value(transport)?.as_str(), id.to_string()),
            )?;
            Ok(())
        })
        .await
    }

    async fn readable(&self, device: DeviceId, agents: Vec<AgentId>) -> StoreResult<Vec<AgentId>> {
        self.reading(move |db| authorization::readable(db, device, agents))
            .await
    }
}
