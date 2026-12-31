//! Owner-confirmed permanent purge. Each purge first publishes an immutable out-of-database
//! manifest, so restoring an older database snapshot cannot resurrect the purged content.
use super::{
    Result, StoreError, StorePool, authorization, branch, failures, files, gates, inputs, library,
    memory, origins, project, race, review, segment, session, steps, talk,
};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    id::{AgentId, EventId},
    sanitize::canonical_content_sha256,
    schema::{ActorKind, GrantTarget, Permission},
    store::{
        PurgeGrant, PurgeReceipt, PurgeRequest, PurgeReview, PurgeScope, PurgeStore, PurgeTarget,
        PurgedInput, PurgedRange, PurgedSeal, StoreCaller, StoreResult, VendorCopy,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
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
fn blob_refs(tx: &Transaction<'_>, sql: &str, key: impl rusqlite::Params) -> Result<Vec<String>> {
    let mut query = tx.prepare_cached(sql)?;
    let mut refs = query
        .query_map(key, |r| r.get::<_, String>(0))?
        .filter(|r| r.as_ref().map_or(true, |d| is_digest(d)))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    refs.sort();
    refs.dedup();
    Ok(refs)
}

/// Whether a purge is confirmed but not in the database yet. Its scope must not change meanwhile.
pub(super) fn publishing(tx: &Transaction<'_>) -> Result<bool> {
    Ok(tx
        .prepare_cached(
            "SELECT 1 FROM rpc_idempotency_receipts
             WHERE kind='purge_outbox' AND caller_key LIKE 'purge/%' AND response_json IS NULL",
        )?
        .exists([])?)
}

/// Live agents that read a segment, and how far. Also those that went back past it: they wrote
/// where it can be read from, and can return there.
const READ_BY: &str =
    "FROM segment_paths p JOIN agents a ON a.deleted_at IS NULL AND (a.head_segment_id=p.segment_id
       OR a.id=(SELECT e.agent_id FROM timeline_events e WHERE e.segment_id=p.segment_id LIMIT 1))
     WHERE p.member_id=?1";

/// Live agents that read the segment at or beyond this stream position.
fn readers(tx: &Transaction<'_>, segment: i64, stream_seq: i64) -> Result<Vec<AgentId>> {
    let mut query = tx.prepare_cached(&format!(
        "SELECT DISTINCT a.id {READ_BY} AND (p.end_seq IS NULL OR p.end_seq>=?2) ORDER BY a.id"
    ))?;
    let ids = query
        .query_map((segment, stream_seq), |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ids.into_iter().map(parse).collect()
}

fn readers_of(tx: &Transaction<'_>, segment: &str, stream_seq: i64) -> Result<Vec<AgentId>> {
    let id: Option<i64> = tx
        .query_row(
            "SELECT segment_id FROM segments WHERE segment_uuid=?",
            [segment],
            |r| r.get(0),
        )
        .optional()?;
    id.map_or_else(|| Ok(Vec::new()), |id| readers(tx, id, stream_seq))
}

/// All that repeats what goes, wherever it was passed on to: `ids`, and what agents were given that
/// `writer` handed in in this turn or in all of them, and so on from there.
fn passed_on(
    tx: &Transaction<'_>,
    writer: &str,
    turn: Option<&str>,
    ids: Vec<String>,
) -> Result<Vec<PurgedInput>> {
    let mut ids = ids;
    ids.extend(inputs::copies(tx, writer, turn)?);
    let mut found: Vec<PurgedInput> = Vec::new();
    while let Some(id) = ids.pop() {
        if (found.iter()).any(|one| one.event_id.to_string() == id) {
            continue;
        }
        type Row = (String, String, i64, i64, bool, Option<String>);
        let row: Option<Row> = tx
            .query_row(
                "SELECT e.agent_id,g.segment_uuid,e.stream_seq,e.seq,EXISTS(SELECT 1 FROM session_seals l
                   WHERE l.segment_id=e.segment_id AND e.seq BETWEEN l.first_seq AND l.last_seq AND l.purged_at IS NULL),
                   iif(e.kind='tool.call',NULL,e.physical_session_id)
                 FROM timeline_events e JOIN segments g ON g.segment_id=e.segment_id WHERE e.id=? AND e.codec<>254",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?;
        let Some((agent, segment, stream_seq, seq, archived, turn)) = row else {
            continue;
        };
        if archived {
            return Err(StoreError::Refused(format!(
                "the archived Session {agent} was given what this says; purge that Session first"
            )));
        }
        if let Some(turn) = turn {
            ids.extend(inputs::copies(tx, &agent, Some(&turn))?);
        }
        found.push(PurgedInput {
            event_id: id.parse().map_err(|_| StoreError::Reconcile)?,
            writer: parse(agent)?,
            segment,
            stream_seq,
            seq,
        });
    }
    found.sort_by_key(|one| one.seq);
    Ok(found)
}

fn add(all: &mut Vec<AgentId>, more: Vec<AgentId>) {
    all.extend(more);
    all.sort_by_key(ToString::to_string);
    all.dedup();
}

const SEAL: &str =
    "SELECT s.agent_id,s.segment_id,s.seal_id,g.segment_uuid,s.first_seq,s.last_seq,s.blob_key,s.sha256
     FROM session_seals s JOIN segments g ON g.segment_id=s.segment_id";

fn seal_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(String, i64, PurgedSeal)> {
    let seal = PurgedSeal {
        seal_id: r.get(2)?,
        segment: r.get(3)?,
        first_seq: r.get(4)?,
        last_seq: r.get(5)?,
        blob_key: r.get(6)?,
        sha256: r.get(7)?,
    };
    Ok((r.get(0)?, r.get(1)?, seal))
}

fn seal_blobs(tx: &Transaction<'_>, seal: &str) -> Result<Vec<String>> {
    blob_refs(
        tx,
        "SELECT j.value FROM session_seals s, json_each(s.blob_refs_json) j WHERE s.seal_id=? AND j.type='text'",
        [seal],
    )
}

/// All that `session` wrote itself. History it took over from its own source belongs to that.
fn whole(tx: &Transaction<'_>, session: AgentId, shared: bool) -> Result<PurgeScope> {
    let me = session.to_string();
    let kind: Option<String> = tx
        .query_row(
            "SELECT kind FROM agents WHERE id=? AND deleted_at IS NULL",
            [&me],
            |r| r.get(0),
        )
        .optional()?;
    if kind.ok_or(StoreError::Forbidden)? != "session" {
        return Err(StoreError::CannotRun(
            "only a Session can be purged as a whole; a Bot's history goes event by event",
        ));
    }
    let (mut all, mut kept, mut blobs) = (vec![session], Vec::new(), Vec::new());
    let (mut ranges, mut seals) = (Vec::new(), Vec::new());
    let found = tx
        .prepare(&format!(
            "{SEAL} WHERE s.agent_id=? AND s.purged_at IS NULL ORDER BY s.first_seq"
        ))?
        .query_map([&me], seal_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (_, segment, seal) in found {
        let mut others = readers(tx, segment, 1)?;
        others.retain(|other| *other != session);
        if !shared && !others.is_empty() {
            // An archive goes whole or not at all.
            add(&mut kept, others);
            continue;
        }
        add(&mut all, others);
        blobs.extend(seal_blobs(tx, &seal.seal_id)?);
        seals.push(seal);
    }
    // shortcut: looks at every segment, once per purge; index events by agent if that gets slow.
    let mine = tx
        .prepare(
            "SELECT g.segment_id,g.segment_uuid FROM segments g
             WHERE (SELECT e.agent_id FROM timeline_events e WHERE e.segment_id=g.segment_id LIMIT 1)=? ORDER BY 1",
        )?
        .query_map([&me], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
    for (id, segment) in mine {
        let read = tx
            .prepare_cached(&format!("SELECT a.id,p.end_seq {READ_BY} AND a.id<>?2"))?
            .query_map((id, &me), |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(String, Option<i64>)>>>()?;
        let mut from = 1;
        for (other, end) in read.into_iter().filter(|_| !shared) {
            from = from.max(end.ok_or(StoreError::Reconcile)?.saturating_add(1));
            add(&mut kept, vec![parse(other)?]);
        }
        let through: Option<i64> = tx.query_row(
            "SELECT max(stream_seq) FROM timeline_events WHERE segment_id=? AND stream_seq>=? AND codec<>254",
            (id, from),
            |r| r.get(0),
        )?;
        let Some(through) = through else { continue };
        add(&mut all, readers(tx, id, from)?);
        blobs.extend(blob_refs(
            tx,
            "SELECT j.value FROM timeline_events e, json_tree(e.payload_json) j
             WHERE e.segment_id=? AND e.stream_seq BETWEEN ? AND ? AND instr(e.payload_json,'blob_sha256')
               AND j.key='blob_sha256' AND j.type='text'",
            (id, from, through),
        )?);
        ranges.push(PurgedRange {
            segment,
            from,
            through,
        });
    }
    blobs.sort();
    blobs.dedup();
    let copies = passed_on(tx, &me, None, Vec::new())?;
    for copy in &copies {
        add(&mut all, readers_of(tx, &copy.segment, copy.stream_seq)?);
    }
    add(&mut all, memory::told_that(tx, &me, None)?);
    add(&mut all, talk::told_that(tx, &me, None)?);
    Ok(PurgeScope::Session {
        agent: session,
        copies,
        ranges,
        seals,
        kept_for: kept,
        readers: all,
        blobs,
    })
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
            let row = match row {
                Some(row) => Some(row),
                // What the Session itself wrote and then went back past is still stored.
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
            let turn: Option<String> = tx.query_row(
                "SELECT physical_session_id FROM timeline_events WHERE id=?",
                [event.to_string()],
                |r| r.get(0),
            )?;
            let quoted = origins::copies(tx, &event.to_string())?;
            let copies = match &turn {
                Some(turn) => passed_on(tx, &writer, Some(turn), quoted)?,
                None => passed_on(tx, &writer, Some(""), quoted)?,
            };
            let mut all = readers(tx, segment_id, stream_seq)?;
            for copy in &copies {
                add(&mut all, readers_of(tx, &copy.segment, copy.stream_seq)?);
            }
            if let Some(turn) = &turn {
                add(&mut all, memory::told_that(tx, &writer, Some(turn))?);
                add(&mut all, talk::told_that(tx, &writer, Some(turn))?);
            }
            Ok(PurgeScope::Event {
                event_id: *event,
                writer: parse(writer)?,
                segment,
                stream_seq,
                copies,
                readers: all,
                blobs: blob_refs(
                    tx,
                    "SELECT j.value FROM timeline_events e, json_tree(e.payload_json) j
                     WHERE e.id=? AND j.key='blob_sha256' AND j.type='text'",
                    [event.to_string()],
                )?,
            })
        }
        PurgeTarget::Seal { seal_id } => {
            let (agent, segment, seal) = tx
                .query_row(&format!("{SEAL} WHERE s.seal_id=?"), [seal_id], seal_row)
                .optional()?
                .ok_or(StoreError::Forbidden)?;
            let copies = passed_on(tx, &agent, None, Vec::new())?;
            let mut all = readers(tx, segment, 1)?;
            for copy in &copies {
                add(&mut all, readers_of(tx, &copy.segment, copy.stream_seq)?);
            }
            add(&mut all, memory::told_that(tx, &agent, None)?);
            add(&mut all, talk::told_that(tx, &agent, None)?);
            Ok(PurgeScope::Seal {
                agent: parse(agent)?,
                copies,
                readers: all,
                blobs: seal_blobs(tx, seal_id)?,
                seal,
            })
        }
        PurgeTarget::Session { session, shared } => whole(tx, *session, *shared),
        PurgeTarget::File { bot, path } => {
            let (through, _, readers) = files::all_of(tx, *bot, path)?;
            Ok(PurgeScope::File {
                bot: *bot,
                path: path.clone(),
                through,
                readers,
            })
        }
        PurgeTarget::Library { project, file } => {
            let (path, versions, readers, blobs) = library::all_of(tx, *project, file)?;
            Ok(PurgeScope::Library {
                project: *project,
                file: file.clone(),
                path,
                versions,
                readers,
                blobs,
            })
        }
    }
}

/// Everybody who can read what `scope` names now, after its text went as well as before.
fn present_readers(tx: &Transaction<'_>, scope: &PurgeScope) -> Result<Vec<AgentId>> {
    let mut places: Vec<(&String, i64)> = scope
        .seals()
        .iter()
        .map(|seal| (&seal.segment, 1))
        .collect();
    let copies = scope.copies().iter();
    places.extend(copies.map(|copy| (&copy.segment, copy.stream_seq)));
    match scope {
        PurgeScope::Event {
            segment,
            stream_seq,
            ..
        } => places.push((segment, *stream_seq)),
        PurgeScope::Seal { .. } => {}
        PurgeScope::Session { ranges, .. } => {
            places.extend(ranges.iter().map(|range| (&range.segment, range.from)));
        }
        PurgeScope::File { .. } | PurgeScope::Library { .. } => {}
    }
    let mut all = Vec::new();
    for (segment, from) in places {
        add(&mut all, readers_of(tx, segment, from)?);
    }
    Ok(all)
}

/// A device needs an explicit grant that covers every reader. The person at this machine may
/// look; to purge takes a permission of its own, see `take_grant`.
fn authorize(tx: &Transaction<'_>, caller: &StoreCaller, readers: &[AgentId]) -> Result<()> {
    match caller {
        StoreCaller::Host => Err(StoreError::Forbidden),
        StoreCaller::Local { uid } if super::owner::is_here(tx, *uid)? => Ok(()),
        StoreCaller::Local { .. } => Err(StoreError::Forbidden),
        StoreCaller::Device { id, member_id } => {
            let auth = authorization::device_authority(tx, *id, member_id)?;
            if readers.is_empty() {
                auth.require(Permission::HistoryPurge, GrantTarget::Space(auth.space))?;
            }
            for reader in readers {
                auth.require(Permission::HistoryPurge, GrantTarget::Agent(*reader))?;
            }
            Ok(())
        }
    }
}

fn review(tx: &Transaction<'_>, caller: &StoreCaller, target: &PurgeTarget) -> Result<PurgeReview> {
    // Whoever may not purge at all is not told what there is.
    if let StoreCaller::Device { id, member_id } = caller {
        authorization::device_authority(tx, *id, member_id)?;
    }
    let scope = resolve(tx, target)?;
    authorize(tx, caller, scope.readers())?;
    let mut events = scope.copies().len() as u64;
    events += u64::from(matches!(scope, PurgeScope::Event { .. }));
    if let PurgeTarget::File { bot, path } = target {
        events = files::all_of(tx, *bot, path)?.1;
    }
    if let PurgeScope::Library { versions, .. } = &scope {
        events = versions.len() as u64;
    }
    if let PurgeScope::Session { ranges, .. } = &scope {
        for PurgedRange {
            segment,
            from,
            through,
        } in ranges
        {
            let left: i64 = tx.query_row(
                "SELECT count(*) FROM timeline_events WHERE codec<>254 AND stream_seq BETWEEN ?2 AND ?3
                 AND segment_id=(SELECT segment_id FROM segments WHERE segment_uuid=?1)",
                (segment, from, through),
                |r| r.get(0),
            )?;
            events += left.unsigned_abs();
        }
    }
    let mut copies = Vec::new();
    for reader in scope.readers() {
        let mut query = tx.prepare_cached(
            "SELECT DISTINCT provider,native_session_id FROM physical_sessions
             WHERE agent_id=? AND native_session_id IS NOT NULL ORDER BY 1,2",
        )?;
        let rows = query.query_map([reader.to_string()], |r| {
            Ok(VendorCopy {
                agent: *reader,
                provider: r.get(0)?,
                native_id: r.get(1)?,
            })
        })?;
        for row in rows {
            copies.push(row?);
        }
    }
    let scope_sha256 = digest(&scope)?;
    Ok(PurgeReview {
        snapshots: snapshots(tx, &scope)?.len() as u64,
        scope,
        scope_sha256,
        events,
        copies,
    })
}

/// How long a permission waits for the purge it is for.
const GRANT: &str = "+15 minutes";

/// Bind the local caller's permission to this request, or check that it is bound to it. One that
/// was for other text, another person or another Space, or was used, permits nothing.
fn take_grant(
    tx: &Transaction<'_>,
    caller: &StoreCaller,
    req: &PurgeRequest,
    space: &str,
    again: bool,
) -> Result<()> {
    let StoreCaller::Local { uid } = caller else {
        return Ok(());
    };
    if !super::owner::is_here(tx, *uid)? {
        return Err(StoreError::PurgeNotAllowed);
    }
    let grant = req.grant.as_deref().ok_or(StoreError::PurgeNotAllowed)?;
    let taken = tx.execute(
        "UPDATE purge_grants SET used_by_key=?1 WHERE id=?2 AND space_id=?3 AND local_uid=?4 AND scope_sha256=?5 AND vendor_copies=?7
           AND CASE WHEN ?6 THEN used_by_key IS ?1
             ELSE used_by_key IS NULL AND expires_at>strftime('%Y-%m-%dT%H:%M:%fZ','now') END",
        (
            &req.idempotency_key,
            grant,
            space,
            uid,
            &req.confirmed_scope_sha256,
            again,
            req.vendor_copies,
        ),
    )?;
    if taken == 1 {
        Ok(())
    } else {
        Err(StoreError::PurgeNotAllowed)
    }
}

/// Take back a request that never took effect, so that its permission can still be used.
fn withdraw(tx: &Transaction<'_>, key: &str) -> Result<()> {
    let gone = tx.execute(
        "DELETE FROM rpc_idempotency_receipts WHERE kind='purge_outbox' AND idempotency_key=? AND response_json IS NULL",
        [key],
    )?;
    if gone > 0 {
        tx.execute(
            "UPDATE purge_grants SET used_by_key=NULL WHERE used_by_key=?",
            [key],
        )?;
    }
    Ok(())
}

/// Whether the confirmed record is of what this request names.
fn is_of(target: &PurgeTarget, scope: &PurgeScope) -> bool {
    match (target, scope) {
        (PurgeTarget::Event { event, .. }, PurgeScope::Event { event_id, .. }) => event == event_id,
        (PurgeTarget::Seal { seal_id }, PurgeScope::Seal { seal, .. }) => *seal_id == seal.seal_id,
        (
            PurgeTarget::Session { session, shared },
            PurgeScope::Session {
                agent, kept_for, ..
            },
        ) => session == agent && !(*shared && !kept_for.is_empty()),
        (
            PurgeTarget::File { bot, path },
            PurgeScope::File {
                bot: of, path: was, ..
            },
        ) => bot == of && path == was,
        (
            PurgeTarget::Library { project, file },
            PurgeScope::Library {
                project: of,
                file: was,
                ..
            },
        ) => project == of && file == was,
        _ => false,
    }
}

/// Have the host say something in the history of a Session, which is nothing of a turn.
pub(super) fn leave_trace(tx: &Transaction<'_>, writer: &AgentId, note: &str) -> Result<()> {
    leave(tx, writer, note).map(drop)
}

/// The same, and the ID of what it said, if the Session is still there.
pub(super) fn leave(tx: &Transaction<'_>, writer: &AgentId, note: &str) -> Result<Option<String>> {
    let kept: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id=? AND deleted_at IS NULL)",
        [writer.to_string()],
        |r| r.get(0),
    )?;
    if kept {
        let what = serde_json::json!({ "kind": "message.system", "payload_json": {
            "text": note, "content_blocks": [], "privileged": true,
        }});
        let id: sei_types::id::EventId = project::new_id("evt_");
        let event = branch::fact(id, ActorKind::System, what)?;
        session::append(tx, session::head(tx, *writer)?, vec![event])?;
        return Ok(Some(id.to_string()));
    }
    Ok(None)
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
        // The native session that waits for answers is gone.
        super::calls::withdraw(tx, &agent.to_string(), "what asked for it was taken back")?;
    }
    Ok(())
}

const FORGOTTEN: &str = "what it was to do was purged";

/// Titles are the first words of a prompt, and a fork's starts with its source's. A workspace made
/// for the prompt has the same.
fn forget_title(tx: &Transaction<'_>, agents: &[AgentId], said: &str) -> Result<()> {
    for agent in agents {
        tx.execute(
            "UPDATE workspaces SET title='(purged)'||substr(title,length(?2)+1)
             WHERE id=(SELECT workspace_id FROM agents WHERE id=?1) AND ?2<>'' AND substr(title,1,length(?2))=?2",
            (agent.to_string(), said),
        )?;
        tx.execute(
            "UPDATE agents SET title='(purged)'||substr(title,length(?2)+1) WHERE id=?1 AND ?2<>'' AND substr(title,1,length(?2))=?2",
            (agent.to_string(), said),
        )?;
    }
    Ok(())
}

/// A run that was given this very text no longer shows it, and cannot be retried.
fn forget_run(
    tx: &Transaction<'_>,
    writer: &str,
    event: &EventId,
    readers: &[AgentId],
) -> Result<()> {
    let text: Option<Option<String>> = tx
        .query_row(
            "SELECT CASE codec WHEN 0 THEN payload_json->>'$.text' END FROM timeline_events
             WHERE id=? AND kind='message.user' AND codec<>254",
            [event.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(text) = text else { return Ok(()) };
    let words: Option<String> = match &text {
        Some(text) => Some(text.chars().take(60).collect()),
        // Kept apart, and what the title was made of if it was the first.
        None => tx
            .query_row(
                "SELECT title FROM agents WHERE id=?1 AND ?2=(SELECT e.id FROM agent_events e
                 WHERE e.agent_id=?1 AND e.kind='message.user' ORDER BY e.seq LIMIT 1)",
                (writer, event.to_string()),
                |r| r.get(0),
            )
            .optional()?,
    };
    if let Some(words) = words {
        forget_title(tx, readers, words.trim())?;
    }
    // Text that is not at hand could be of any of them.
    let input =
        (text.map(|text| canonical_content_sha256(&serde_json::json!(text)))).transpose()?;
    // Some were told more than what they are known by.
    let runs = tx.execute(
        "UPDATE runs SET definition_snapshot_json='{\"purged\":true}' WHERE agent_id=?1 AND (input_sha256=coalesce(?2,input_sha256)
           OR id IN (SELECT response_json->>'$.run_id' FROM rpc_idempotency_receipts
             WHERE kind='run_lifetime' AND response_json->>'$.session.prompt_event_id'=?3))",
        (writer, input, event.to_string()),
    )?;
    if runs > 0 {
        // One that waits would be told it again.
        steps::abandon(tx, writer, "failed", FORGOTTEN)?;
    }
    Ok(())
}

/// Rows emptied in one go, so that nothing else waits long for the write lock.
const ROWS: i64 = 2_000;

/// Empty some of the rows. Returns whether there were any.
fn empty_some(tx: &Transaction<'_>, ranges: &[PurgedRange]) -> Result<bool> {
    for PurgedRange {
        segment,
        from,
        through,
    } in ranges
    {
        let emptied = tx.execute(
            "UPDATE timeline_events SET codec=254,payload_json='{}' WHERE seq IN (SELECT seq FROM timeline_events
             WHERE segment_id=(SELECT segment_id FROM segments WHERE segment_uuid=?) AND stream_seq BETWEEN ? AND ? AND codec<>254 LIMIT ?)",
            (segment, from, through, ROWS),
        )?;
        if emptied > 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

fn forget_archive(tx: &Transaction<'_>, agent: AgentId, seal: &PurgedSeal) -> Result<()> {
    let found = tx
        .query_row(
            &format!("{SEAL} WHERE s.seal_id=?"),
            [&seal.seal_id],
            seal_row,
        )
        .optional()?;
    if let Some((of, _, found)) = found {
        if of != agent.to_string() || found != *seal {
            return Err(StoreError::Reconcile);
        }
        tx.execute(
            "UPDATE session_seals SET purged_at=strftime('%Y-%m-%dT%H:%M:%fZ','now'),title='',final_report_md=NULL
             WHERE seal_id=? AND purged_at IS NULL",
            [&seal.seal_id],
        )?;
    }
    // Rows still hot, or a snapshot taken before sealing, hold the same range.
    tx.execute(
        "UPDATE timeline_events SET codec=254,payload_json='{}' WHERE codec<>254 AND seq BETWEEN ?2 AND ?3
         AND segment_id=(SELECT segment_id FROM segments WHERE segment_uuid=?1)",
        (&seal.segment, seal.first_seq, seal.last_seq),
    )?;
    Ok(())
}

/// What else holds text of the Session: approvals, results, what its runs were given, what
/// waits and what was to be sent.
fn forget_session(tx: &Transaction<'_>, agent: AgentId) -> Result<()> {
    // Nobody can go on with what this one waited for.
    super::handed::cancel(tx, "by_agent", &agent.to_string())?;
    let agent = agent.to_string();
    gates::forget(tx, &agent, None)?;
    steps::abandon(tx, &agent, "failed", FORGOTTEN)?;
    race::forget(tx, &agent)?;
    review::forget(tx, &agent)?;
    review::unsay(tx, &agent, None)?;
    failures::forget(tx, &agent)?;
    super::memory::forget(tx, &agent, None)?;
    super::panels::forget(tx, &agent, None)?;
    super::results::forget(tx, &agent, None)?;
    talk::forget(tx, &agent, None)?;
    super::pulls::forget(tx, &agent)?;
    tx.execute(
        "UPDATE work_items SET result_report_md=NULL,result_summary=NULL WHERE bound_agent_id=?",
        [&agent],
    )?;
    tx.execute(
        "UPDATE runs SET definition_snapshot_json='{\"purged\":true}' WHERE agent_id=?",
        [&agent],
    )?;
    tx.execute(
        "UPDATE agent_queue_items SET content=NULL,attachments_json=NULL,
         status=CASE WHEN status IN ('pending','paused') THEN 'cancelled' ELSE status END WHERE agent_id=?",
        [&agent],
    )?;
    tx.execute(
        "UPDATE effect_receipts SET payload_json='{}',
         state=CASE state WHEN 'pending' THEN 'withdrawn' ELSE state END WHERE agent_id=?",
        [&agent],
    )?;
    Ok(())
}

/// The snapshots of the code that the Session made, without those that belong to history a fork
/// still reads.
fn snapshots(tx: &Transaction<'_>, scope: &PurgeScope) -> Result<Vec<String>> {
    let (agent, ranges) = match scope {
        PurgeScope::Event { .. } | PurgeScope::File { .. } | PurgeScope::Library { .. } => {
            return Ok(Vec::new());
        }
        PurgeScope::Seal { agent, .. } => (agent, &[][..]),
        PurgeScope::Session { agent, ranges, .. } => (agent, &ranges[..]),
    };
    let mut query = tx.prepare(
        "SELECT c.id,g.segment_uuid,json_extract(c.refs_json,'$.at.stream_seq'),json_extract(c.refs_json,'$.at.seq')
         FROM checkpoints c LEFT JOIN segments g ON g.segment_id=json_extract(c.refs_json,'$.at.segment_id')
         WHERE c.agent_id=? AND c.status='ready' ORDER BY c.ordinal",
    )?;
    let rows = query.query_map([agent.to_string()], |r| {
        let at: (Option<String>, Option<i64>, Option<i64>) = (r.get(1)?, r.get(2)?, r.get(3)?);
        Ok((r.get::<_, String>(0)?, at))
    })?;
    let mut found = Vec::new();
    for row in rows {
        let (id, at) = row?;
        let goes = match at {
            (Some(segment), Some(stream_seq), Some(seq)) => {
                (ranges.iter()).any(|r| r.segment == segment && stream_seq >= r.from)
                    || (scope.seals().iter())
                        .any(|s| s.segment == segment && (s.first_seq..=s.last_seq).contains(&seq))
            }
            // It cannot be told where it belongs, so no fork finds it either.
            _ => matches!(scope, PurgeScope::Session { .. }),
        };
        if goes {
            found.push(id);
        }
    }
    Ok(found)
}

/// Empty one event, with all that is known to have come of it. Returns who reads it. That a Bot passed
/// a `copy` of something on does not undo the rest of its turn.
fn empty_event(
    tx: &Transaction<'_>,
    event_id: &EventId,
    writer: &AgentId,
    segment: &str,
    stream_seq: i64,
    confirmed: &[AgentId],
    copy: bool,
) -> Result<Vec<AgentId>> {
    let row: Option<(String, String, i64, i64, i64)> = tx
        .query_row(
            "SELECT e.agent_id,s.segment_uuid,e.stream_seq,e.seq,e.segment_id FROM timeline_events e
             JOIN segments s ON s.segment_id=e.segment_id WHERE e.id=?",
            [event_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let mut affected = Vec::new();
    if let Some((agent, uuid, position, seq, segment_id)) = row {
        if agent != writer.to_string() || uuid != segment || position != stream_seq {
            return Err(StoreError::Reconcile);
        }
        forget_run(tx, &agent, event_id, confirmed)?;
        let turn: Option<String> = tx.query_row(
            "SELECT iif(kind='tool.call' AND ?2,NULL,physical_session_id) FROM timeline_events WHERE id=?1",
            (event_id.to_string(), copy),
            |r| r.get(0),
        )?;
        if let Some(turn) = turn {
            gates::forget(tx, &agent, Some(&turn))?;
            super::results::forget(tx, &agent, Some(&turn))?;
            review::unsay(tx, &agent, Some(&turn))?;
            talk::forget(tx, &agent, Some(&turn))?;
            super::pulls::forget(tx, &agent)?;
            super::memory::forget(tx, &agent, Some(&turn))?;
            super::panels::forget(tx, &agent, Some(&turn))?;
            super::calls::forget(tx, &agent, &turn)?;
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
    Ok(affected)
}

fn empty_copies(
    tx: &Transaction<'_>,
    copies: &[PurgedInput],
    confirmed: &[AgentId],
) -> Result<Vec<AgentId>> {
    let mut affected = Vec::new();
    for copy in copies {
        let (id, writer) = (&copy.event_id, &copy.writer);
        let at = copy.stream_seq;
        affected.extend(empty_event(
            tx,
            id,
            writer,
            &copy.segment,
            at,
            confirmed,
            true,
        )?);
        leave_trace(tx, writer, &format!("event_erased {id}"))?;
    }
    Ok(affected)
}

/// Apply a durable manifest. Recovery applies it even if the requesting device is now revoked.
fn apply(tx: &Transaction<'_>, manifest: &Manifest) -> Result<()> {
    for snapshot in snapshots(tx, &manifest.scope)? {
        // Nobody finds it any more. What it holds goes with the other files.
        tx.execute(
            "UPDATE checkpoints SET status='stale' WHERE id=?",
            [snapshot],
        )?;
    }
    match &manifest.scope {
        PurgeScope::Event {
            event_id,
            writer,
            segment,
            stream_seq,
            copies,
            readers: confirmed,
            ..
        } => {
            let mut affected = confirmed.clone();
            affected.extend(empty_event(
                tx,
                event_id,
                writer,
                segment,
                *stream_seq,
                confirmed,
                false,
            )?);
            origins::forget(tx, &event_id.to_string())?;
            affected.extend(empty_copies(tx, copies, confirmed)?);
            invalidate_bindings(tx, &affected)?;
        }
        PurgeScope::Seal {
            agent,
            seal,
            copies,
            readers: confirmed,
            ..
        } => {
            forget_archive(tx, *agent, seal)?;
            let mut affected = empty_copies(tx, copies, confirmed)?;
            forget_session(tx, *agent)?;
            affected.extend_from_slice(confirmed);
            affected.push(*agent);
            invalidate_bindings(tx, &affected)?;
        }
        PurgeScope::Session {
            agent,
            ranges,
            seals,
            copies,
            readers,
            ..
        } => {
            let mut told = memory::told_that(tx, &agent.to_string(), None)?;
            told.extend(talk::told_that(tx, &agent.to_string(), None)?);
            for seal in seals {
                forget_archive(tx, *agent, seal)?;
            }
            let more = empty_copies(tx, copies, readers)?;
            // Most of a long history is empty by now.
            while empty_some(tx, ranges)? {}
            forget_session(tx, *agent)?;
            invalidate_bindings(tx, &more)?;
            // Who was only given something to work from, or told a note, has a title of its own.
            let given = |id: &AgentId| {
                id != agent && (copies.iter().any(|copy| copy.writer == *id) || told.contains(id))
            };
            for reader in readers.iter().filter(|id| !given(id)) {
                // A title is the first words of a prompt, and a fork has its source's.
                tx.execute(
                    "UPDATE workspaces SET title='(purged)' WHERE EXISTS(SELECT 1 FROM agents a
                     WHERE a.id=? AND a.workspace_id=workspaces.id AND a.title=workspaces.title)",
                    [reader.to_string()],
                )?;
                tx.execute(
                    "UPDATE agents SET title='(purged)' WHERE id=?",
                    [reader.to_string()],
                )?;
            }
            invalidate_bindings(tx, readers)?;
        }
        PurgeScope::File {
            bot,
            path,
            through,
            readers,
        } => {
            let bot = bot.map(|id| id.to_string());
            files::erase(tx, bot.as_deref(), path, *through)?;
            invalidate_bindings(tx, readers)?;
        }
        PurgeScope::Library {
            file,
            versions,
            readers,
            ..
        } => {
            library::erase(tx, file, versions)?;
            invalidate_bindings(tx, readers)?;
        }
    }
    super::attachments::forget(tx, manifest.scope.blobs())?;
    // Answers to commands are kept for a day, and some say what a Session is about. An Agent and its
    // Session differ only in what their IDs begin with.
    for reader in manifest.scope.readers() {
        tx.execute(
            &format!(
                "UPDATE rpc_idempotency_receipts SET response_json=NULL
                 WHERE kind='rpc' AND state='completed' AND instr(response_json,substr(?,5))>0
                   AND json_type(response_json,'$.{}') IS NOT NULL",
                super::commands::TOLD
            ),
            [reader.to_string()],
        )?;
    }
    tx.execute(
        "UPDATE rpc_idempotency_receipts SET response_json=? WHERE kind='purge_outbox' AND idempotency_key=? AND response_json IS NULL",
        (String::from_utf8(manifest.encode()?).map_err(|_| StoreError::Reconcile)?, &manifest.idempotency_key),
    )?;
    match &manifest.scope {
        PurgeScope::Event {
            event_id, writer, ..
        } => leave_trace(tx, writer, &format!("event_erased {event_id}")),
        // An archive has a record of its own.
        PurgeScope::Seal { .. } => Ok(()),
        PurgeScope::Session { agent, .. } => leave_trace(tx, agent, "session_purged"),
        PurgeScope::File { bot: None, .. } | PurgeScope::Library { .. } => Ok(()),
        PurgeScope::File {
            bot: Some(bot),
            path,
            ..
        } => leave_trace(tx, bot, &format!("file_erased {path}")),
    }
}

const PURGE: &str = "purge";

/// A directory of the Space with records that never change once they are there.
pub(super) fn record_dir(home: &Path, name: &str, create: bool) -> Result<Option<PathBuf>> {
    let dir = home.join(name);
    if create {
        sei_os::fs::folder(&dir)?;
        sei_os::fs::sync_folder(dir.parent().unwrap_or(home))?;
    }
    match super::blob_fs::is_fit(&dir) {
        Ok(true) => Ok(Some(dir)),
        Ok(false) => Err(StoreError::Reconcile),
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
        let mut file = sei_os::fs::create(&tmp)?;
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
    match sei_os::fs::sync_folder(dir) {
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

    async fn allow_purge(
        &self,
        caller: &StoreCaller,
        target: &PurgeTarget,
        confirmed_scope_sha256: &str,
        vendor_copies: bool,
    ) -> StoreResult<PurgeGrant> {
        let (pool, caller, target) = (self.clone(), caller.clone(), target.clone());
        let confirmed = confirmed_scope_sha256.to_owned();
        blocking::unblock(move || pool.allow_now(caller, target, confirmed, vendor_copies))
            .await
            .map_err(Into::into)
    }

    async fn purge_grant(&self, caller: &StoreCaller, id: &str) -> StoreResult<PurgeGrant> {
        let (pool, caller, id) = (self.clone(), caller.clone(), id.to_owned());
        blocking::unblock(move || {
            let StoreCaller::Local { uid } = caller else {
                return Err(StoreError::Forbidden);
            };
            pool.read(|db| {
                if !super::owner::is_here(db, uid)? {
                    return Err(StoreError::PurgeNotAllowed);
                }
                db.query_row(
                    "SELECT scope_sha256,vendor_copies,expires_at,used_by_key IS NOT NULL FROM purge_grants WHERE id=? AND local_uid=?",
                    (&id, uid),
                    |r| {
                        Ok(PurgeGrant {
                            id: id.clone(),
                            scope_sha256: r.get(0)?,
                            vendor_copies: r.get(1)?,
                            expires_at: r.get(2)?,
                            used: r.get(3)?,
                        })
                    },
                )
                .optional()?
                .ok_or(StoreError::PurgeNotAllowed)
            })
        })
        .await
        .map_err(Into::into)
    }

    async fn writer_of(&self, event: EventId) -> StoreResult<Option<AgentId>> {
        let pool = self.clone();
        blocking::unblock(move || {
            pool.read(|db| {
                let writer: Option<String> = db
                    .query_row(
                        "SELECT agent_id FROM timeline_events WHERE id=?",
                        [event.to_string()],
                        |r| r.get(0),
                    )
                    .optional()?;
                writer.map(parse).transpose()
            })
        })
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
            .transaction(None, move |tx| review(tx, &caller, &target))
    }

    fn allow_now(
        &self,
        caller: StoreCaller,
        target: PurgeTarget,
        confirmed: String,
        vendor_copies: bool,
    ) -> Result<PurgeGrant> {
        self.writer.transaction(None, move |tx| {
            // A device has the rights it was paired with, and gives none here.
            let StoreCaller::Local { uid } = caller else {
                return Err(StoreError::Forbidden);
            };
            let review = review(tx, &caller, &target)?;
            if review.scope_sha256 != confirmed {
                return Err(StoreError::ScopeChanged);
            }
            let space = space_id(tx)?.ok_or(StoreError::Forbidden)?;
            let id = format!("prg_{}", ulid::Ulid::generate());
            let expires_at = tx.query_row(
                "INSERT INTO purge_grants(id,space_id,local_uid,scope_sha256,vendor_copies,created_at,expires_at)
                 VALUES(?,?,?,?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now',?)) RETURNING expires_at",
                (&id, space, uid, &confirmed, vendor_copies, GRANT),
                |r| r.get(0),
            )?;
            Ok(PurgeGrant { id, scope_sha256: confirmed, vendor_copies, expires_at, used: false })
        })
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
        let maintenance = self.writer.maintenance.clone();
        let reserved = self.writer.transaction(None, move |tx| {
            let space = space_id(tx)?.ok_or(StoreError::Forbidden)?;
            let prior: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT payload_sha256,response_json FROM rpc_idempotency_receipts
                     WHERE kind='purge_outbox' AND idempotency_key=?",
                    [&req.idempotency_key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((hash, json)) = prior {
                let manifest = Manifest::decode(json.ok_or(StoreError::Reconcile)?.as_bytes())?;
                // Recheck authority and readers before saying anything. The text itself is gone, so
                // what was confirmed is in the record only.
                let present = present_readers(tx, &manifest.scope)?;
                let mut all = present.clone();
                for reader in manifest.scope.readers() {
                    let kept: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM agents WHERE id=? AND deleted_at IS NULL)",
                        [reader.to_string()],
                        |r| r.get(0),
                    )?;
                    if kept && !all.contains(reader) {
                        all.push(*reader);
                    }
                }
                authorize(tx, &caller, &all)?;
                if hash != req.confirmed_scope_sha256 || !is_of(&req.target, &manifest.scope) {
                    return Err(StoreError::KeyConflict);
                }
                take_grant(tx, &caller, &req, &space, true)?;
                if present.iter().any(|r| !manifest.scope.readers().contains(r)) {
                    return Err(StoreError::ScopeChanged);
                }
                return Ok(Reserved::Done(PurgeReceipt { order: manifest.order, scope_sha256: hash }));
            }
            let review = review(tx, &caller, &req.target)?;
            if review.scope_sha256 != req.confirmed_scope_sha256 {
                return Err(StoreError::ScopeChanged);
            }
            // Once begun it keeps history closed until it can finish.
            maintenance.check_rewrite()?;
            for reader in review.scope.readers() {
                let working: bool = tx.query_row(
                    "SELECT status='running' FROM agents WHERE id=?",
                    [reader.to_string()],
                    |r| r.get(0),
                )?;
                if working {
                    return Err(StoreError::Working(reader.to_string()));
                }
            }
            take_grant(tx, &caller, &req, &space, false)?;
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
                self.writer
                    .transaction(None, move |tx| withdraw(tx, &key))?;
                Err(error)
            }
            Published::Yes => {
                if let PurgeScope::Session { ranges, .. } = &manifest.scope {
                    // Nothing goes on with it meanwhile, and nobody is told that it is done.
                    let ranges = std::sync::Arc::new(ranges.clone());
                    loop {
                        let ranges = ranges.clone();
                        if !(self.writer).transaction(None, move |tx| empty_some(tx, &ranges))? {
                            break;
                        }
                    }
                }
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
        self.wipe_folder()?;
        let mut blocked = false;
        for (_, manifest) in &pending {
            for PurgedSeal {
                blob_key, sha256, ..
            } in manifest.scope.seals()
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
                    _ => sei_os::fs::sync_folder(path.parent().unwrap()).or_else(|e| {
                        if e.kind() == ErrorKind::NotFound {
                            Ok(())
                        } else {
                            Err(e)
                        }
                    })?,
                }
            }
            super::mirror::rebuild(self, manifest.scope.readers())?;
            // What the next request to an agent somewhere else would repeat. Without it, it gets
            // what is left of the history.
            for reader in manifest.scope.readers() {
                let kept = home.join("bots").join(reader.to_string()).join("agui");
                match fs::remove_dir_all(kept) {
                    Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
            }
        }
        let live = self.live_objects()?;
        // An object stays for its other holders. This purge no longer depends on it.
        let release = |digest: &str| -> Result<bool> {
            Ok(live.contains(digest) || super::blob_fs::release(home, digest, BLOB_GRACE)?)
        };
        for (_, manifest) in &pending {
            for blob in manifest.scope.blobs() {
                blocked |= !release(blob)?;
            }
        }
        for snapshot in self.read(super::checkpoints::discarded)? {
            // Whoever may change the repositories removes those that are kept there.
            let Some(list) = snapshot.refs_json["manifest_blob"].as_str() else {
                blocked = true;
                continue;
            };
            let mut left = false;
            for file in super::objects::listed(home, list)? {
                left |= !release(&file)?;
            }
            // Its list goes last, so that the next try still knows the files.
            if left || !release(list)? {
                blocked = true;
                continue;
            }
            let id = snapshot.id.to_string();
            self.writer
                .transaction(None, move |tx| super::checkpoints::discard(tx, &id))?;
        }
        if blocked {
            return Ok(false);
        }
        // Old page images stay in the WAL until it is checkpointed and truncated. That comes first
        // too, so that a reader who holds this up does not make each new try add to the WAL.
        let clear = || self.writer.maintenance.truncate();
        if !clear()? {
            return Ok(false);
        }
        self.writer.rewrite()?;
        if !clear()? {
            return Ok(false);
        }
        let last = pending.iter().map(|(_, manifest)| manifest.order).max();
        self.replace_backups(last.unwrap_or_default())?;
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
            let manifest = Manifest::decode(&super::blob_fs::read_record(&dir.join(name))?)?;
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
                withdraw(tx, key)?;
            }
        }
        let mut older = false;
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
                    older = true;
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
        if older {
            super::transfer::set_frozen(tx, true)?;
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
        at: i64,
    ) -> StoreResult<sei_types::store::CommitReceipt> {
        let expected = ExpectedHead {
            agent_id: A.parse().unwrap(),
            head_segment_id: 1,
            path_version: 0,
            stream_seq: at,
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
                     INSERT INTO paired_devices(id,host_id,member_id,label,device_kind,endpoint_id,role,scopes_json,paired_via,created_at)
                       VALUES('{DEVICE}','hst_01ARZ3NDEKTSV4RRFFQ69G5FAV','owner','phone','ios','key','owner',
                       '[{{\"permission\":\"history.purge\",\"target\":{{\"agent\":\"{A}\"}}}}]','local_approval','now');"
                ))?;
                tx.execute("UPDATE space_state SET local_owner=?", [super::super::owner::of_new()?])?;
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
            grant: None,
            vendor_copies: false,
        };
        let mut raced = None;
        // The fork runs on the sole writer while the manifest is being published.
        pool.purge_now(&caller, &request, || raced = Some(fork(&pool, B, 90, 1)))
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
        fork(&pool, C, 91, 2).unwrap();
        let codec: i64 = pool
            .read(|db| Ok(db.query_row("SELECT codec FROM agent_events WHERE agent_id=? AND id='evt_01ARZ3NDEKTSV4RRFFQ69G5FAV'", [C], |r| r.get(0))?))
            .unwrap();
        assert_eq!(codec, 254);
    }
}
