use crate::sqlite::{
    Result, StoreError, automations,
    project::NOW,
    schedule::{self, STOPPED},
};
use rusqlite::{Transaction, params};
use sei_types::{
    id::DeviceId,
    sanitize::sanitize_device_label,
    schema::{DeviceGrant, DeviceKind, PairedDevice, RevocationReason},
};

pub(in crate::sqlite) fn pair(tx: &Transaction<'_>, device: PairedDevice) -> Result<()> {
    if device.endpoint_id.trim().is_empty()
        || device.member_id.trim().is_empty()
        || device.revoked_at.is_some()
        || device.revoked_reason.is_some()
    {
        return Err(StoreError::InvalidEvent);
    }
    if device.role != sei_types::schema::DeviceRole::Owner {
        return Err(StoreError::Forbidden);
    }
    crate::sqlite::authorization::check_owner(tx, &device.member_id)?;
    crate::sqlite::authorization::validate_targets(tx, &device.scopes_json)?;
    if let Some(by) = device.delegated_by {
        crate::sqlite::authorization::may_give(tx, by, &device.scopes_json)?;
    }
    let label = sanitize_device_label(&device.label).map_err(|_| StoreError::InvalidEvent)?;
    let count = tx.execute(
        "INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,endpoint_id,
            signing_public_key,role,scopes_json,paired_via,last_seen_at,created_at,delegated_by)
         VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT DO NOTHING",
        params![
            device.id.to_string(),
            device.host_id.to_string(),
            device.member_id,
            label,
            serde_json::to_value(device.device_kind)?.as_str(),
            device.endpoint_id,
            device.signing_public_key,
            serde_json::to_value(device.role)?.as_str(),
            serde_json::to_string(&device.scopes_json)?,
            serde_json::to_value(device.paired_via)?.as_str(),
            device.last_seen_at,
            device.created_at,
            device.delegated_by.map(|by| by.to_string())
        ],
    )?;
    if count != 1 {
        return Err(StoreError::Conflict);
    }
    Ok(())
}

/// Only the key changes. All that refers to the device keeps doing so, and nothing is taken back.
pub(in crate::sqlite) fn replace(
    tx: &Transaction<'_>,
    id: DeviceId,
    kind: DeviceKind,
    endpoint_id: &str,
) -> Result<()> {
    let id = id.to_string();
    // What the upgrade put before the old key marks the devices that can be replaced.
    let old = "x25519:*";
    let replaced = tx.execute(
        "UPDATE OR IGNORE paired_devices SET endpoint_id=?2
         WHERE id=?1 AND device_kind=?3 AND revoked_at IS NULL AND endpoint_id GLOB ?4
           AND trim(?2)<>'' AND ?2 NOT GLOB ?4",
        (&id, endpoint_id, serde_json::to_value(kind)?.as_str(), old),
    )?;
    if replaced != 1 {
        return Err(StoreError::Conflict);
    }
    tx.execute(
        "UPDATE hosts SET endpoint_id=?2 WHERE device_id=?1",
        (&id, endpoint_id),
    )?;
    Ok(())
}

pub(in crate::sqlite) fn revoke(
    tx: &Transaction<'_>,
    id: DeviceId,
    reason: RevocationReason,
) -> Result<()> {
    let id = id.to_string();
    let live = "SELECT 1 FROM paired_devices WHERE id=? AND revoked_at IS NULL";
    if !tx.prepare_cached(live)?.exists([&id])? {
        return Err(StoreError::Conflict);
    }
    let all: Vec<String> = tx
        .prepare_cached(
            "WITH RECURSIVE below(id) AS (SELECT ?1 UNION
               SELECT d.id FROM paired_devices d JOIN below b ON d.delegated_by=b.id)
             SELECT id FROM below",
        )?
        .query_map([&id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in all {
        tx.execute(
            "UPDATE paired_devices SET revoked_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'),revoked_reason=?
             WHERE id=? AND revoked_at IS NULL",
            (serde_json::to_value(reason)?.as_str(), &id),
        )?;
        take_back(tx, &id)?;
    }
    Ok(())
}

/// What a device that has no access any more still had going: its inputs that wait are paused,
/// what runs by itself because it said so stops, and whatever may be done without asking because it
/// said so is asked about again. Its answers in
/// channels are looked at when they are about to go out.
pub(in crate::sqlite) fn take_back(tx: &Transaction<'_>, device: &str) -> Result<()> {
    schedule::stop(tx, schedule::OF_DEVICE, &[device])?;
    automations::take_back(tx, device)?;
    for sql in [
        // Nor does a check look once more because of what came up before.
        &format!(
            "UPDATE coordination_duties SET pending_recheck=0 WHERE duty_kind='patrol' AND pending_recheck=1
               AND work_item_id IN (SELECT w.id FROM work_items w WHERE {STOPPED} AND w.trigger_config_json->>'$.by'=?1)"
        ),
        "UPDATE agent_queue_items SET status='paused',updated_at={NOW} WHERE origin_device_id=?1 AND status='pending'",
        "UPDATE standing_grants SET revoked_at={NOW},revoked_reason='device_revoked' WHERE granted_by_device=?1 AND revoked_at IS NULL",
        "UPDATE plugin_requests SET ended_at={NOW} WHERE granted_by_device=?1 AND ended_at IS NULL",
        "UPDATE projects SET updated_at={NOW},meta_json=json_set(meta_json,
           '$.outbound',json((SELECT json_group_array(g.value) FROM json_each(meta_json,'$.outbound') g
             WHERE NOT EXISTS(SELECT 1 FROM json_each(meta_json,'$.outbound_by') b WHERE b.key=g.value AND b.value=?1))),
           '$.outbound_by',json((SELECT json_group_object(b.key,b.value) FROM json_each(meta_json,'$.outbound_by') b WHERE b.value<>?1)))
         WHERE EXISTS(SELECT 1 FROM json_each(meta_json,'$.outbound_by') b WHERE b.value=?1)",
    ] {
        tx.execute(&sql.replace("{NOW}", NOW), [device])?;
    }
    Ok(())
}

pub(in crate::sqlite) fn set_access(
    tx: &Transaction<'_>,
    id: DeviceId,
    grants: &[DeviceGrant],
    by: Option<DeviceId>,
) -> Result<()> {
    use crate::sqlite::authorization;
    // Nothing at all is what `revoke` is for.
    if grants.is_empty() {
        return Err(StoreError::InvalidEvent);
    }
    authorization::validate_targets(tx, grants)?;
    if let Some(by) = by {
        authorization::may_change(tx, by, id, grants)?;
    }
    let updated = tx.execute(
        "UPDATE paired_devices SET scopes_json=? WHERE id=? AND revoked_at IS NULL AND device_kind<>'worker'",
        (serde_json::to_string(grants)?, id.to_string()),
    )?;
    match updated {
        1 => Ok(()),
        _ => Err(StoreError::Conflict),
    }
}
