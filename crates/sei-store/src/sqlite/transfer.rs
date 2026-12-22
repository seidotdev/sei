//! What a Space needs to go somewhere else, or to come back. A copy never proves that nothing
//! happened after it, so each one marks itself read-only, and only a transfer that was agreed on
//! lifts that. The records outside the database show when an older one was put in its place.
use super::{Result, StoreError, StorePool, purge};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

const REVOKED: &str = "revoked";

/// Kept beside the database, so that an older one cannot let the device back in.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Revocation {
    version: u32,
    space_id: String,
    device_id: String,
    reason: String,
    revoked_at: String,
}

#[derive(Clone, Debug)]
pub struct SpaceFacts {
    pub space_id: String,
    pub generation: i64,
    /// It can be read, but nothing in it goes on.
    pub frozen: bool,
    /// Sessions with a turn that is not settled.
    pub running: i64,
}

pub(super) fn is_frozen(db: &Connection) -> Result<bool> {
    let sql = "SELECT 1 FROM space_state WHERE transfer_state<>'normal'";
    Ok(db.prepare(sql)?.exists([])?)
}

pub(super) fn set_frozen(db: &Connection, frozen: bool) -> Result<()> {
    let state = if frozen { "frozen" } else { "normal" };
    db.execute(
        "UPDATE space_state SET transfer_state=?,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')",
        [state],
    )?;
    Ok(())
}

fn revoked(db: &Connection) -> Result<Vec<Revocation>> {
    let rows = db
        .prepare(
            "SELECT s.space_id,d.id,coalesce(d.revoked_reason,'manual_revoke'),d.revoked_at
             FROM paired_devices d JOIN space_state s WHERE d.revoked_at IS NOT NULL",
        )?
        .query_map([], |r| {
            Ok(Revocation {
                version: 1,
                space_id: r.get(0)?,
                device_id: r.get(1)?,
                reason: r.get(2)?,
                revoked_at: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Write down each revocation that is only in the database. That one is always committed first,
/// so a record without it shows that the database is an older one.
pub(super) fn record_revocations(pool: &StorePool) -> Result<()> {
    let home = pool.path.parent().unwrap();
    for record in pool.read(revoked)? {
        let dir = purge::record_dir(home, REVOKED, true)?.ok_or(StoreError::Reconcile)?;
        let name = format!("{}.json", record.device_id);
        if dir.join(&name).exists() {
            continue;
        }
        match purge::publish_record(&dir, &name, &serde_json::to_vec_pretty(&record)?) {
            purge::Published::Yes => {}
            purge::Published::No(e) => return Err(e),
            purge::Published::Unknown => return Err(StoreError::Reconcile),
        }
    }
    Ok(())
}

/// Revoke again whatever the records say was revoked, before anybody can connect.
pub(super) fn recover(pool: &StorePool) -> Result<()> {
    let home = pool.path.parent().unwrap();
    let mut records = Vec::new();
    if let Some(dir) = purge::record_dir(home, REVOKED, false)? {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "tmp") {
                fs::remove_file(path)?;
                continue;
            }
            let record: Revocation =
                serde_json::from_slice(&fs::read(&path)?).map_err(|_| StoreError::Reconcile)?;
            if record.version != 1 || path.file_stem() != Some(record.device_id.as_ref()) {
                return Err(StoreError::Reconcile);
            }
            records.push(record);
        }
    }
    let known: HashSet<String> = (pool.read(revoked)?.into_iter())
        .map(|record| record.device_id)
        .collect();
    let space = pool.read(facts)?.map(|facts| facts.space_id);
    if records.iter().any(|r| Some(&r.space_id) != space.as_ref()) {
        return Err(StoreError::Reconcile);
    }
    records.retain(|record| !known.contains(&record.device_id));
    if !records.is_empty() {
        pool.writer.transaction(None, move |tx| {
            for record in &records {
                tx.execute(
                    "UPDATE paired_devices SET revoked_at=?,revoked_reason=? WHERE id=?",
                    (&record.revoked_at, &record.reason, &record.device_id),
                )?;
                tx.execute(
                    "UPDATE agent_queue_items SET status='paused' WHERE origin_device_id=? AND status='pending'",
                    [&record.device_id],
                )?;
            }
            set_frozen(tx, true)
        })?;
    }
    record_revocations(pool)
}

fn facts(db: &Connection) -> Result<Option<SpaceFacts>> {
    Ok(db
        .query_row(
            "SELECT space_id,space_generation,transfer_state<>'normal',
               (SELECT count(*) FROM physical_sessions p JOIN agents a ON a.id=p.agent_id
                WHERE p.status='delivering' AND a.status='running')
             FROM space_state",
            [],
            |r| {
                Ok(SpaceFacts {
                    space_id: r.get(0)?,
                    generation: r.get(1)?,
                    frozen: r.get(2)?,
                    running: r.get(3)?,
                })
            },
        )
        .optional()?)
}

/// Every 64-digit digest in `text`.
fn digests(text: &str, found: &mut HashSet<String>) {
    let hex = |b: &u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    for word in text.as_bytes().split(|b| !hex(b)).filter(|w| w.len() == 64) {
        found.insert(String::from_utf8_lossy(word).into_owned());
    }
}

impl StorePool {
    pub fn facts(&self) -> Result<SpaceFacts> {
        self.read(facts)?.ok_or(StoreError::Reconcile)
    }

    /// Whether nothing here may go on: it was handed over, or it is a copy.
    pub fn frozen(&self) -> Result<bool> {
        self.read(is_frozen)
    }

    /// Stop everything here from going on, or let it again.
    pub fn freeze(&self, frozen: bool) -> Result<()> {
        self.writer
            .transaction(None, move |tx| set_frozen(tx, frozen))
    }

    /// Go on as the only host of this Space. The one before it is behind by a generation, vendor
    /// threads stay where they were made, and what waited goes out only when it is released.
    pub fn take_over(&self) -> Result<()> {
        self.writer.transaction(None, |tx: &Transaction<'_>| {
            super::steps::drop_all(tx, "the Space went to another host; run the Task again")?;
            tx.execute_batch(
                "UPDATE space_state SET space_generation=space_generation+1;
                 UPDATE physical_sessions SET status='expired' WHERE status IN ('delivering','active','closed');
                 UPDATE agents SET active_physical_session_id=NULL WHERE active_physical_session_id IS NOT NULL;
                 UPDATE agent_queue_items SET status='paused' WHERE status='pending';
                 UPDATE run_steps SET fencing_token=fencing_token+1;",
            )?;
            set_frozen(tx, false)
        })
    }

    /// Whether the database is whole.
    pub fn verify(&self) -> Result<()> {
        self.read(|db| {
            let sound: String = db.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
            if sound != "ok" || db.prepare("PRAGMA foreign_key_check")?.exists([])? {
                return Err(StoreError::Reconcile);
            }
            Ok(())
        })
    }

    /// The stored objects that history still refers to, relative to the Space's directory. Purged
    /// ones that were not collected yet are not among them.
    pub fn objects(&self) -> Result<Vec<PathBuf>> {
        let home = self.path.parent().unwrap();
        let mut found = HashSet::new();
        let seals = self.read(|db| {
            for sql in [
                "SELECT payload_json FROM timeline_events WHERE codec<>254",
                "SELECT blob_refs_json FROM session_seals WHERE purged_at IS NULL",
                "SELECT refs_json FROM checkpoints",
                "SELECT payload_json FROM effect_receipts",
                "SELECT content FROM agent_queue_items",
            ] {
                let mut query = db.prepare(sql)?;
                let mut rows = query.query([])?;
                while let Some(row) = rows.next()? {
                    if let Some(text) = row.get::<_, Option<String>>(0)? {
                        digests(&text, &mut found);
                    }
                }
            }
            let seals = db
                .prepare("SELECT blob_key FROM session_seals WHERE purged_at IS NULL")?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(seals)
        })?;
        let blobs = Path::new("blobs");
        let mut objects: Vec<_> = (found.iter())
            .map(|name| blobs.join(&name[..2]).join(&name[2..4]).join(name))
            .filter(|path| home.join(path).is_file())
            .collect();
        // Archived history is part of the Space: without it the copy would not be whole.
        for seal in seals {
            let path = blobs.join(seal);
            if !home.join(&path).is_file() {
                return Err(StoreError::SealedHistoryUnavailable);
            }
            objects.push(path);
        }
        objects.sort();
        Ok(objects)
    }
}
