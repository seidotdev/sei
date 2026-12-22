//! Owner-confirmed permanent purge. Each purge first publishes an immutable out-of-database
//! manifest, so restoring an older database snapshot cannot resurrect the purged content.
use super::{Result, StoreError, StorePool, authorization, gates, segment};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, EventId},
    sanitize::canonical_content_sha256,
    schema::{GrantTarget, Permission},
    store::{
        PurgeReceipt, PurgeRequest, PurgeReview, PurgeScope, PurgeStore, PurgeTarget, StoreCaller,
        StoreResult,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

const VERSION: u32 = 1;
const METHOD: &str = "history.purge";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    space_id: String,
    idempotency_key: String,
    order: u64,
    scope: PurgeScope,
    scope_sha256: String,
}

impl Manifest {
    fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    /// Accept only the exact canonical encoding of a valid v1 record.
    fn decode(bytes: &[u8]) -> Result<Self> {
        let manifest: Self = serde_json::from_slice(bytes).map_err(|_| StoreError::Reconcile)?;
        if manifest.version != VERSION
            || manifest.encode()? != bytes
            || digest(&manifest.scope)? != manifest.scope_sha256
            || !valid_key(&manifest.idempotency_key)
        {
            return Err(StoreError::Reconcile);
        }
        Ok(manifest)
    }
}

/// Applied purges after `after`, in order. Derived stores replay them before trusting older reads.
pub(super) fn applied_since(
    db: &rusqlite::Connection,
    after: u64,
) -> Result<Vec<(u64, PurgeScope)>> {
    let mut query = db.prepare_cached(
        "SELECT response_json FROM rpc_idempotency_receipts
         WHERE kind='purge_outbox' AND caller_key LIKE 'purge/%' AND caller_key>?
           AND response_json IS NOT NULL ORDER BY caller_key",
    )?;
    let rows = query
        .query_map([format!("purge/{after:020}")], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|json| {
            let manifest = Manifest::decode(json.as_bytes())?;
            Ok((manifest.order, manifest.scope))
        })
        .collect()
}

fn valid_key(key: &str) -> bool {
    (1..=128).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_graphic())
}

fn digest(scope: &PurgeScope) -> Result<String> {
    Ok(canonical_content_sha256(&serde_json::to_value(scope)?)?)
}

fn parse<T: std::str::FromStr>(text: String) -> Result<T> {
    text.parse().map_err(|_| StoreError::Reconcile)
}

fn is_digest(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Valid content addresses named by `sql`, sorted and unique.
fn blob_refs(tx: &Transaction<'_>, sql: &str, key: &str) -> Result<Vec<String>> {
    let mut query = tx.prepare_cached(sql)?;
    let mut refs = query
        .query_map([key], |r| r.get::<_, String>(0))?
        .filter(|r| r.as_ref().map_or(true, |d| is_digest(d)))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    refs.sort();
    refs.dedup();
    Ok(refs)
}

/// Live agents whose path reads the segment at or beyond this stream position.
fn readers(tx: &Transaction<'_>, segment: i64, stream_seq: i64) -> Result<Vec<AgentId>> {
    let mut query = tx.prepare_cached(
        "SELECT DISTINCT a.id FROM segment_paths p JOIN agents a ON a.head_segment_id=p.segment_id
         WHERE p.member_id=? AND (p.end_seq IS NULL OR p.end_seq>=?) AND a.deleted_at IS NULL ORDER BY a.id",
    )?;
    let ids = query
        .query_map((segment, stream_seq), |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ids.into_iter().map(parse).collect()
}

fn resolve(tx: &Transaction<'_>, target: &PurgeTarget) -> Result<PurgeScope> {
    match target {
        PurgeTarget::Event { agent, event } => {
            let row: Option<(String, i64, i64, i64, String)> = tx
                .query_row(
                    "SELECT e.writer_agent_id,e.segment_id,e.stream_seq,e.seq,s.segment_uuid FROM agent_events e
                     JOIN agents a ON a.id=e.agent_id AND a.deleted_at IS NULL
                     JOIN segments s ON s.segment_id=e.segment_id WHERE e.agent_id=? AND e.id=?",
                    (agent.to_string(), event.to_string()),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            // What the Session itself wrote and then rewound past is still stored.
            let left = row.is_none();
            let row = match row {
                Some(row) => Some(row),
                None => tx
                    .query_row(
                        "SELECT e.agent_id,e.segment_id,e.stream_seq,e.seq,s.segment_uuid FROM timeline_events e
                         JOIN agents a ON a.id=e.agent_id AND a.deleted_at IS NULL
                         JOIN segments s ON s.segment_id=e.segment_id WHERE e.agent_id=? AND e.id=?",
                        (agent.to_string(), event.to_string()),
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()?,
            };
            let Some((writer, segment_id, stream_seq, seq, segment)) = row else {
                // Archived history is visible only through its seal. Do not widen the request.
                return if segment::require_hot_history(tx, *agent).is_err() {
                    Err(StoreError::SealedEvent)
                } else {
                    Err(StoreError::Forbidden)
                };
            };
            let sealed: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM session_seals WHERE segment_id=? AND ? BETWEEN first_seq AND last_seq)",
                (segment_id, seq),
                |r| r.get(0),
            )?;
            if sealed {
                return Err(StoreError::SealedEvent);
            }
            let mut readers = readers(tx, segment_id, stream_seq)?;
            if left {
                // It can go back there, so it needs the same permission as a reader.
                readers.push(*agent);
                readers.sort_by_key(ToString::to_string);
            }
            Ok(PurgeScope::Event {
                event_id: *event,
                writer: parse(writer)?,
                segment,
                stream_seq,
                readers,
                blobs: blob_refs(
                    tx,
                    "SELECT j.value FROM timeline_events e, json_tree(e.payload_json) j
                     WHERE e.id=? AND j.key='blob_sha256' AND j.type='text'",
                    &event.to_string(),
                )?,
            })
        }
        PurgeTarget::Seal { seal_id } => {
            let row: Option<(String, i64, String, i64, i64, String, String)> = tx
                .query_row(
                    "SELECT s.agent_id,s.segment_id,g.segment_uuid,s.first_seq,s.last_seq,s.blob_key,s.sha256
                     FROM session_seals s JOIN segments g ON g.segment_id=s.segment_id WHERE s.seal_id=?",
                    [seal_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                )
                .optional()?;
            let (agent, segment_id, segment, first_seq, last_seq, blob_key, sha256) =
                row.ok_or(StoreError::Forbidden)?;
            Ok(PurgeScope::Seal {
                seal_id: seal_id.clone(),
                agent: parse(agent)?,
                segment,
                first_seq,
                last_seq,
                blob_key,
                sha256,
                readers: readers(tx, segment_id, 1)?,
                blobs: blob_refs(
                    tx,
                    "SELECT j.value FROM session_seals s, json_each(s.blob_refs_json) j
                     WHERE s.seal_id=? AND j.type='text'",
                    seal_id,
                )?,
            })
        }
    }
}

/// Only an authenticated Owner device with an explicit grant covering every reader may purge.
fn review(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    target: &PurgeTarget,
) -> Result<(String, PurgeReview)> {
    let StoreCaller::Device { id, member_id } = caller else {
        return Err(StoreError::Forbidden);
    };
    let auth = authorization::device_authority(tx, *id, member_id)?;
    let scope = resolve(tx, target)?;
    if scope.readers().is_empty() {
        auth.require(Permission::HistoryPurge, GrantTarget::Space(auth.space))?;
    }
    for reader in scope.readers() {
        auth.require(Permission::HistoryPurge, GrantTarget::Agent(*reader))?;
    }
    let scope_sha256 = digest(&scope)?;
    Ok((
        auth.space.to_string(),
        PurgeReview {
            scope,
            scope_sha256,
        },
    ))
}

pub(super) fn invalidate_bindings(tx: &Transaction<'_>, agents: &[AgentId]) -> Result<()> {
    for agent in agents {
        // Native handles may hold the erased text. The next turn starts from purged history.
        tx.execute(
            "UPDATE physical_sessions SET status='expired',updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
             WHERE agent_id=? AND status IN ('delivering','active','closed')",
            [agent.to_string()],
        )?;
        tx.execute(
            "UPDATE agents SET active_physical_session_id=NULL WHERE id=?",
            [agent.to_string()],
        )?;
    }
    Ok(())
}

/// A run that was given this very text no longer shows it, and cannot be retried.
fn forget_run(tx: &Transaction<'_>, writer: &str, event: &EventId) -> Result<()> {
    let text: Option<Option<String>> = tx
        .query_row(
            "SELECT CASE codec WHEN 0 THEN payload_json->>'$.text' END FROM timeline_events
             WHERE id=? AND kind='message.user' AND codec<>254",
            [event.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(text) = text else { return Ok(()) };
    // Text that is not at hand could be of any of them.
    let input =
        (text.map(|text| canonical_content_sha256(&serde_json::json!(text)))).transpose()?;
    tx.execute(
        "UPDATE runs SET definition_snapshot_json='{\"purged\":true}' WHERE agent_id=?1 AND input_sha256=coalesce(?2,input_sha256)",
        (writer, input),
    )?;
    Ok(())
}

/// Apply a durable manifest. Recovery applies it even if the requesting device is now revoked.
fn apply(tx: &Transaction<'_>, manifest: &Manifest) -> Result<()> {
    match &manifest.scope {
        PurgeScope::Event {
            event_id,
            writer,
            segment,
            stream_seq,
            readers: confirmed,
            ..
        } => {
            let row: Option<(String, String, i64, i64, i64)> = tx
                .query_row(
                    "SELECT e.agent_id,s.segment_uuid,e.stream_seq,e.seq,e.segment_id FROM timeline_events e
                     JOIN segments s ON s.segment_id=e.segment_id WHERE e.id=?",
                    [event_id.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            let mut affected = confirmed.clone();
            if let Some((agent, uuid, position, seq, segment_id)) = row {
                if agent != writer.to_string() || uuid != *segment || position != *stream_seq {
                    return Err(StoreError::Reconcile);
                }
                forget_run(tx, &agent, event_id)?;
                let turn: Option<String> = tx.query_row(
                    "SELECT physical_session_id FROM timeline_events WHERE id=?",
                    [event_id.to_string()],
                    |r| r.get(0),
                )?;
                if let Some(turn) = turn {
                    gates::forget(tx, &agent, Some(&turn))?;
                }
                let changed = tx.execute(
                    "UPDATE timeline_events SET codec=254,payload_json='{}' WHERE id=? AND codec<>254
                     AND NOT EXISTS(SELECT 1 FROM session_seals WHERE segment_id=? AND ? BETWEEN first_seq AND last_seq AND purged_at IS NULL)",
                    (event_id.to_string(), segment_id, seq),
                )?;
                let erased: bool = tx.query_row(
                    "SELECT codec=254 FROM timeline_events WHERE id=?",
                    [event_id.to_string()],
                    |r| r.get(0),
                )?;
                if changed == 0 && !erased {
                    // The event was sealed after the purge was confirmed. Keep the Space isolated.
                    return Err(StoreError::Reconcile);
                }
                affected.extend(readers(tx, segment_id, position)?);
            } else {
                // Absent from a snapshot taken before the event existed, unless it is now archived.
                let archived: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_seals l JOIN segments s ON s.segment_id=l.segment_id
                     WHERE s.segment_uuid=? AND l.last_stream_seq>=? AND l.purged_at IS NULL)",
                    (segment, stream_seq),
                    |r| r.get(0),
                )?;
                if archived {
                    return Err(StoreError::Reconcile);
                }
            }
            tx.execute(
                "UPDATE agent_queue_items SET content=NULL WHERE input_event_id=?",
                [event_id.to_string()],
            )?;
            invalidate_bindings(tx, &affected)?;
        }
        PurgeScope::Seal {
            seal_id,
            agent,
            segment,
            first_seq,
            last_seq,
            blob_key,
            sha256,
            readers: confirmed,
            ..
        } => {
            let row: Option<(String, String, i64, i64, String, String)> = tx
                .query_row(
                    "SELECT l.agent_id,s.segment_uuid,l.first_seq,l.last_seq,l.blob_key,l.sha256 FROM session_seals l
                     JOIN segments s ON s.segment_id=l.segment_id WHERE l.seal_id=?",
                    [seal_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()?;
            if let Some(found) = row {
                if found
                    != (
                        agent.to_string(),
                        segment.clone(),
                        *first_seq,
                        *last_seq,
                        blob_key.clone(),
                        sha256.clone(),
                    )
                {
                    return Err(StoreError::Reconcile);
                }
                tx.execute(
                    "UPDATE session_seals SET purged_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'),title='',final_report_md=NULL
                     WHERE seal_id=? AND purged_at IS NULL",
                    [seal_id],
                )?;
            }
            // Rows still hot, or a snapshot taken before sealing, hold the same range.
            tx.execute(
                "UPDATE timeline_events SET codec=254,payload_json='{}' WHERE codec<>254 AND seq BETWEEN ?2 AND ?3
                 AND segment_id=(SELECT segment_id FROM segments WHERE segment_uuid=?1)",
                (segment, first_seq, last_seq),
            )?;
            let agent = agent.to_string();
            gates::forget(tx, &agent, None)?;
            tx.execute("UPDATE work_items SET result_report_md=NULL,result_summary=NULL WHERE bound_agent_id=?", [&agent])?;
            tx.execute(
                "UPDATE runs SET definition_snapshot_json='{\"purged\":true}' WHERE agent_id=?",
                [&agent],
            )?;
            tx.execute(
                "UPDATE agent_queue_items SET content=NULL,
                 status=CASE WHEN status IN ('pending','paused') THEN 'cancelled' ELSE status END WHERE agent_id=?",
                [&agent],
            )?;
            tx.execute(
                "UPDATE effect_receipts SET payload_json='{}',
                 state=CASE state WHEN 'pending' THEN 'withdrawn' ELSE state END WHERE agent_id=?",
                [&agent],
            )?;
            let mut affected = confirmed.clone();
            affected.push(parse(agent)?);
            invalidate_bindings(tx, &affected)?;
        }
    }
    tx.execute(
        "UPDATE rpc_idempotency_receipts SET response_json=? WHERE kind='purge_outbox' AND idempotency_key=? AND response_json IS NULL",
        (String::from_utf8(manifest.encode()?).map_err(|_| StoreError::Reconcile)?, &manifest.idempotency_key),
    )?;
    Ok(())
}

const PURGE: &str = "purge";

/// A directory of the Space with records that never change once they are there.
pub(super) fn record_dir(home: &Path, name: &str, create: bool) -> Result<Option<PathBuf>> {
    let dir = home.join(name);
    if create {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e.into()),
            _ => File::open(home)?.sync_all()?,
        }
    }
    match fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => Ok(Some(dir)),
        Ok(_) => Err(StoreError::Reconcile),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn file_name(order: u64) -> String {
    format!("{order:020}.json")
}

pub(super) enum Published {
    Yes,
    /// Nothing durable exists. The request was not accepted.
    No(StoreError),
    /// The record may exist. Treat the purge as confirmed and keep the content isolated.
    Unknown,
}

fn publish(home: &Path, manifest: &Manifest) -> Published {
    let record = record_dir(home, PURGE, true)
        .and_then(|dir| Ok((dir.ok_or(StoreError::Reconcile)?, manifest.encode()?)));
    match record {
        Ok((dir, bytes)) => publish_record(&dir, &file_name(manifest.order), &bytes),
        Err(e) => Published::No(e),
    }
}

pub(super) fn publish_record(dir: &Path, name: &str, bytes: &[u8]) -> Published {
    let target = dir.join(name);
    let tmp = target.with_extension("tmp");
    let staged = (|| -> Result<()> {
        let _ = fs::remove_file(&tmp);
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = staged {
        let _ = fs::remove_file(&tmp);
        return Published::No(e);
    }
    // A hard link publishes atomically and never replaces an existing record.
    let linked = fs::hard_link(&tmp, &target);
    let _ = fs::remove_file(&tmp);
    match linked {
        Ok(()) => {}
        Err(e) if e.kind() != ErrorKind::AlreadyExists && !target.exists() => {
            return Published::No(e.into());
        }
        Err(_) if fs::read(&target).is_ok_and(|there| there == bytes) => {}
        Err(_) => return Published::Unknown,
    }
    match File::open(dir).and_then(|d| d.sync_all()) {
        Ok(()) => Published::Yes,
        Err(_) => Published::Unknown,
    }
}

fn space_id(tx: &Transaction<'_>) -> Result<Option<String>> {
    Ok(tx
        .query_row(
            "SELECT space_id FROM space_state WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()?)
}

enum Reserved {
    Done(PurgeReceipt),
    New(Box<Manifest>),
}

impl PurgeStore for StorePool {
    async fn purge_preview(
        &self,
        caller: &StoreCaller,
        target: &PurgeTarget,
    ) -> StoreResult<PurgeReview> {
        let (pool, caller, target) = (self.clone(), caller.clone(), target.clone());
        blocking::unblock(move || pool.preview_now(&caller, &target))
            .await
            .map_err(Into::into)
    }

    async fn purge(
        &self,
        caller: &StoreCaller,
        request: &PurgeRequest,
    ) -> StoreResult<PurgeReceipt> {
        let (pool, caller, request) = (self.clone(), caller.clone(), request.clone());
        blocking::unblock(move || pool.purge_now(&caller, &request, || {}))
            .await
            .map_err(Into::into)
    }

    async fn collect_purges(&self) -> StoreResult<bool> {
        let pool = self.clone();
        blocking::unblock(move || pool.collect_now())
            .await
            .map_err(Into::into)
    }
}

/// How long an unreferenced object must stay untouched before removal. `put` refreshes it.
// shortcut: fixed window covering a put followed by its reference commit; measure under load.
pub(super) const BLOB_GRACE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

impl StorePool {
    /// Show the exact scope and its digest. The Owner confirms this digest.
    fn preview_now(&self, caller: &StoreCaller, target: &PurgeTarget) -> Result<PurgeReview> {
        let (caller, target) = (caller.clone(), target.clone());
        self.writer
            .transaction(None, move |tx| Ok(review(tx, &caller, &target)?.1))
    }

    /// Publish the confirmed intent outside the database, then commit the purge.
    fn purge_now(
        &self,
        caller: &StoreCaller,
        request: &PurgeRequest,
        between: impl FnOnce(),
    ) -> Result<PurgeReceipt> {
        if !valid_key(&request.idempotency_key) {
            return Err(StoreError::InvalidEvent);
        }
        let _serial = self.purge_lock.lock().unwrap();
        let (caller, req) = (caller.clone(), request.clone());
        let reserved = self.writer.transaction(None, move |tx| {
            // Recheck authority, revocation and scope on every request, retries included.
            let (space, review) = review(tx, &caller, &req.target)?;
            if review.scope_sha256 != req.confirmed_scope_sha256 {
                return Err(StoreError::ScopeChanged);
            }
            let prior: Option<(String, String, Option<String>)> = tx
                .query_row(
                    "SELECT caller_key,payload_sha256,response_json FROM rpc_idempotency_receipts
                     WHERE kind='purge_outbox' AND idempotency_key=?",
                    [&req.idempotency_key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if let Some((_, hash, json)) = prior {
                if hash != review.scope_sha256 {
                    return Err(StoreError::KeyConflict);
                }
                let manifest = Manifest::decode(json.ok_or(StoreError::Reconcile)?.as_bytes())?;
                return Ok(Reserved::Done(PurgeReceipt { order: manifest.order, scope_sha256: hash }));
            }
            let (count, unresolved): (i64, bool) = tx.query_row(
                "SELECT count(*),coalesce(max(response_json IS NULL),0) FROM rpc_idempotency_receipts
                 WHERE kind='purge_outbox' AND caller_key LIKE 'purge/%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if unresolved {
                // An earlier publication has an unknown outcome. Restart verifies it first.
                return Err(StoreError::Reconcile);
            }
            let order = count.unsigned_abs() + 1;
            // The pending row freezes archived reads, dispatch and retries until collection ends.
            tx.execute(
                "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state)
                 VALUES('purge_outbox',?,?,?,?,'pending')",
                (format!("purge/{order:020}"), &req.idempotency_key, METHOD, &review.scope_sha256),
            )?;
            Ok(Reserved::New(Box::new(Manifest {
                version: VERSION,
                space_id: space,
                idempotency_key: req.idempotency_key,
                order,
                scope: review.scope,
                scope_sha256: review.scope_sha256,
            })))
        })?;
        let manifest = match reserved {
            Reserved::Done(receipt) => return Ok(receipt),
            Reserved::New(manifest) => *manifest,
        };
        // The write lock is free here. The reservation alone blocks scope changes.
        between();
        let home = self.path.parent().unwrap().to_owned();
        let receipt = PurgeReceipt {
            order: manifest.order,
            scope_sha256: manifest.scope_sha256.clone(),
        };
        match publish(&home, &manifest) {
            Published::No(error) => {
                let key = manifest.idempotency_key;
                self.writer.transaction(None, move |tx| {
                    tx.execute(
                        "DELETE FROM rpc_idempotency_receipts WHERE kind='purge_outbox' AND idempotency_key=? AND response_json IS NULL",
                        [key],
                    )?;
                    Ok(())
                })?;
                Err(error)
            }
            Published::Yes => {
                self.writer
                    .transaction(None, move |tx| apply(tx, &manifest))?;
                Ok(receipt)
            }
            Published::Unknown => {
                let _ = self
                    .writer
                    .transaction(None, move |tx| apply(tx, &manifest));
                Err(StoreError::Unknown)
            }
        }
    }

    /// Finish local cleanup for applied purges. Return false while a reader blocks truncation.
    fn collect_now(&self) -> Result<bool> {
        let _serial = self.purge_lock.lock().unwrap();
        let pending = self.read(|db| {
            let mut query = db.prepare(
                "SELECT seq,response_json FROM rpc_idempotency_receipts
                 WHERE kind='purge_outbox' AND caller_key LIKE 'purge/%' AND state='pending'
                   AND response_json IS NOT NULL ORDER BY seq",
            )?;
            let rows = query
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .map(|(seq, json)| Ok((seq, Manifest::decode(json.as_bytes())?)))
                .collect::<Result<Vec<_>>>()
        })?;
        if pending.is_empty() {
            return Ok(true);
        }
        let home = self.path.parent().unwrap();
        let mut blocked = false;
        for (_, manifest) in &pending {
            if let PurgeScope::Seal {
                blob_key, sha256, ..
            } = &manifest.scope
            {
                // The archive object belongs to exactly one seal (blob_key is unique).
                if sha256.len() != 64
                    || !sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    || *blob_key != format!("seals/{}/{}/{sha256}.zst", &sha256[..2], &sha256[2..4])
                {
                    return Err(StoreError::CorruptSeal);
                }
                let path = home.join("blobs").join(blob_key);
                match fs::remove_file(&path) {
                    Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                    _ => File::open(path.parent().unwrap())
                        .and_then(|d| d.sync_all())
                        .or_else(|e| {
                            if e.kind() == ErrorKind::NotFound {
                                Ok(())
                            } else {
                                Err(e)
                            }
                        })?,
                }
            }
            super::mirror::rebuild(self, manifest.scope.readers())?;
            for blob in manifest.scope.blobs() {
                blocked |= !self.release_blob(home, blob)?;
            }
        }
        if blocked {
            return Ok(false);
        }
        // Old page images stay in the WAL until it is checkpointed and truncated.
        if !self.writer.maintenance.truncate()? {
            return Ok(false);
        }
        let done: Vec<i64> = pending.iter().map(|(seq, _)| *seq).collect();
        self.writer.transaction(None, move |tx| {
            for seq in done {
                tx.execute(
                    "UPDATE rpc_idempotency_receipts SET state='completed' WHERE seq=?",
                    [seq],
                )?;
            }
            Ok(())
        })?;
        Ok(true)
    }
}

impl StorePool {
    /// Remove an object no live record references. Return false while its grace period runs.
    fn release_blob(&self, home: &Path, digest: &str) -> Result<bool> {
        let held: bool = self.read(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM timeline_events WHERE codec<>254 AND instr(payload_json,?1))
                 OR EXISTS(SELECT 1 FROM session_seals WHERE purged_at IS NULL AND instr(blob_refs_json,?1))
                 OR EXISTS(SELECT 1 FROM checkpoints WHERE instr(refs_json,?1))
                 OR EXISTS(SELECT 1 FROM effect_receipts WHERE state IN ('pending','sending','unknown') AND instr(payload_json,?1))
                 OR EXISTS(SELECT 1 FROM agent_queue_items WHERE status IN ('pending','paused') AND instr(content,?1))",
                [digest],
                |r| r.get(0),
            )?)
        })?;
        // A shared object stays for its other holders. This purge no longer depends on it.
        if held {
            return Ok(true);
        }
        Ok(super::blob_fs::release(home, digest, BLOB_GRACE)?)
    }
}

/// Reconcile the manifest directory with the database before the Space serves anything.
pub(super) fn recover(pool: &StorePool) -> Result<()> {
    let home = pool.path.parent().unwrap().to_owned();
    let mut manifests = Vec::new();
    if let Some(dir) = record_dir(&home, PURGE, false)? {
        let mut names = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let name = entry?
                .file_name()
                .into_string()
                .map_err(|_| StoreError::Reconcile)?;
            if name.len() == 24 && name.ends_with(".tmp") {
                // A staged record was never linked into place.
                fs::remove_file(dir.join(&name))?;
            } else {
                names.push(name);
            }
        }
        names.sort();
        for (index, name) in names.iter().enumerate() {
            let manifest = Manifest::decode(&fs::read(dir.join(name))?)?;
            if *name != file_name(index as u64 + 1) || manifest.order != index as u64 + 1 {
                // A gap or a stray file means the record set cannot be trusted.
                return Err(StoreError::Reconcile);
            }
            manifests.push(manifest);
        }
    }
    let tracked = pool.read(|db| {
        Ok(db
            .prepare("SELECT 1 FROM rpc_idempotency_receipts WHERE kind='purge_outbox' AND caller_key LIKE 'purge/%'")?
            .exists([])?)
    })?;
    if manifests.is_empty() && !tracked {
        return Ok(());
    }
    pool.writer.transaction(None, move |tx| {
        let space = space_id(tx)?;
        let mut query = tx.prepare(
            // Rows in any other format stay pending and keep archived reads closed.
            "SELECT caller_key,idempotency_key,payload_sha256,response_json FROM rpc_idempotency_receipts
             WHERE kind='purge_outbox' AND caller_key LIKE 'purge/%'",
        )?;
        let rows = query
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(query);
        for (order, key, _, json) in &rows {
            let known = manifests.iter().any(|m| format!("purge/{:020}", m.order) == *order);
            if !known {
                if json.is_some() {
                    // The database records a purge whose manifest is missing.
                    return Err(StoreError::Reconcile);
                }
                tx.execute(
                    "DELETE FROM rpc_idempotency_receipts WHERE kind='purge_outbox' AND idempotency_key=?",
                    [key],
                )?;
            }
        }
        for manifest in &manifests {
            if space.as_deref() != Some(manifest.space_id.as_str()) {
                return Err(StoreError::Reconcile);
            }
            let order = format!("purge/{:020}", manifest.order);
            match rows.iter().find(|r| r.0 == order || r.1 == manifest.idempotency_key) {
                None => {
                    tx.execute(
                        "INSERT INTO rpc_idempotency_receipts(kind,caller_key,idempotency_key,method,payload_sha256,state)
                         VALUES('purge_outbox',?,?,?,?,'pending')",
                        (&order, &manifest.idempotency_key, METHOD, &manifest.scope_sha256),
                    )?;
                    apply(tx, manifest)?;
                    // Its row is committed before the record is made, so this database is older than
                    // the record. What else is missing from it cannot be known.
                    super::transfer::set_frozen(tx, true)?;
                }
                Some((found, key, hash, json)) => {
                    if *found != order || *key != manifest.idempotency_key || *hash != manifest.scope_sha256 {
                        return Err(StoreError::Reconcile);
                    }
                    match json {
                        None => apply(tx, manifest)?,
                        Some(json) if json.as_bytes() == manifest.encode()? => {}
                        Some(_) => return Err(StoreError::Reconcile),
                    }
                }
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_lite::future::block_on;
    use sei_types::store::{
        ControlStore, ExpectedHead, HostOperation, OperationKind, StorageWrite,
    };

    const A: &str = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const B: &str = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    const C: &str = "agt_01ARZ3NDEKTSV4RRFFQ69G5FAX";
    const DEVICE: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";

    fn fork(
        pool: &StorePool,
        child: &str,
        op: u32,
    ) -> StoreResult<sei_types::store::CommitReceipt> {
        let expected = ExpectedHead {
            agent_id: A.parse().unwrap(),
            head_segment_id: 1,
            path_version: 0,
            stream_seq: 1,
        };
        let batch = vec![
            StorageWrite::Request(HostOperation {
                id: format!("evt_{op:026}").parse().unwrap(),
                method: "agent.fork".into(),
                expected,
                kind: OperationKind::BranchCreated,
                channel: sei_types::schema::DiaryChannel::Cli,
                occurred_at: "2026-12-21T00:01:00Z".into(),
            }),
            StorageWrite::Fork {
                expected,
                child_id: child.parse().unwrap(),
                from_segment_id: None,
                through_stream_seq: 1,
            },
        ];
        let mut outcome = None;
        block_on(pool.commit(vec![batch], |_, r| outcome = Some(r)))?;
        outcome.unwrap()
    }

    #[test]
    fn a_fork_cannot_add_a_reader_between_reservation_and_commit() {
        let dir = tempfile::tempdir().unwrap();
        let pool = StorePool::open(&dir.path().join("space")).unwrap();
        pool.writer
            .transaction(None, |tx| {
                tx.execute_batch(&format!(
                    "INSERT INTO hosts(id,name,kind,created_at) VALUES('hst_01ARZ3NDEKTSV4RRFFQ69G5FAV','local','local','now');
                     INSERT INTO space_state(singleton,space_id,updated_at) VALUES(1,'spc_01ARZ3NDEKTSV4RRFFQ69G5FAV','now');
                     INSERT INTO segments(segment_id,segment_uuid,created_at) VALUES(1,'one','now'),(2,'two','now'),(3,'three','now');
                     INSERT INTO segment_paths VALUES(1,1,NULL),(2,2,NULL),(3,3,NULL);
                     INSERT INTO agents(id,kind,head_segment_id,title,model_config_json,created_at,updated_at)
                       VALUES('{A}','bot',1,'a','{{}}','now','now'),('{B}','bot',2,'b','{{}}','now','now'),('{C}','bot',3,'c','{{}}','now','now');
                     INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,acts_for_role,actor_kind,kind,payload_json,content_sha256,occurred_at)
                       VALUES('evt_01ARZ3NDEKTSV4RRFFQ69G5FAV',1,1,1,'{A}','cli','owner','user','message.user','{{\"text\":\"secret\"}}','x','now');
                     INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,noise_public_key,role,scopes_json,paired_via,created_at)
                       VALUES('{DEVICE}','hst_01ARZ3NDEKTSV4RRFFQ69G5FAV','owner','phone','ios','key','owner',
                       '[{{\"permission\":\"history.purge\",\"target\":{{\"agent\":\"{A}\"}}}}]','local_approval','now');"
                ))?;
                Ok(())
            })
            .unwrap();
        let caller = StoreCaller::Device {
            id: DEVICE.parse().unwrap(),
            member_id: "owner".into(),
        };
        let target = PurgeTarget::Event {
            agent: A.parse().unwrap(),
            event: "evt_01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        };
        let review = pool.preview_now(&caller, &target).unwrap();
        assert_eq!(review.scope.readers().len(), 1);
        let request = PurgeRequest {
            target,
            idempotency_key: "k".into(),
            confirmed_scope_sha256: review.scope_sha256,
        };
        let mut raced = None;
        // The fork runs on the sole writer while the manifest is being published.
        pool.purge_now(&caller, &request, || raced = Some(fork(&pool, B, 90)))
            .unwrap();
        assert_eq!(
            raced.unwrap().unwrap_err().code,
            sei_types::error::ErrorCode::Conflict
        );
        assert_eq!(
            pool.read(|db| Ok(db.query_row(
                "SELECT count(*) FROM segment_paths WHERE member_id=1",
                [],
                |r| r.get::<_, i64>(0)
            )?))
            .unwrap(),
            1
        );
        // After the commit the fork proceeds and only reads the erased placeholder.
        fork(&pool, C, 91).unwrap();
        let codec: i64 = pool
            .read(|db| Ok(db.query_row("SELECT codec FROM agent_events WHERE agent_id=? AND id='evt_01ARZ3NDEKTSV4RRFFQ69G5FAV'", [C], |r| r.get(0))?))
            .unwrap();
        assert_eq!(codec, 254);
    }
}
