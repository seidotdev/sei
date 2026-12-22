use super::{Result, StoreError, seal};
use rusqlite::{OptionalExtension, Transaction};
use sei_types::{
    id::AgentId,
    store::{ExpectedHead, ForkResult},
};

/// The hot reader cannot verify an archived object's kinds or recover its event IDs.
pub(super) fn require_hot_history(db: &rusqlite::Connection, agent: AgentId) -> Result<()> {
    let sealed = db
        .prepare_cached(
            "SELECT 1 FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
         JOIN session_seals s ON s.segment_id=p.member_id
         WHERE a.id=? AND (p.end_seq IS NULL OR p.end_seq>0) LIMIT 1",
        )?
        .exists([agent.to_string()])?;
    if sealed {
        return Err(StoreError::SealedHistoryUnavailable);
    }
    Ok(())
}

pub(super) fn check_head(tx: &Transaction<'_>, head: &ExpectedHead) -> Result<()> {
    let matches: bool = tx.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM agents a JOIN segments s ON s.segment_id=a.head_segment_id
        WHERE a.id=?1 AND a.head_segment_id=?2 AND a.path_version=?3 AND a.deleted_at IS NULL AND {}=?4)",
            seal::end_of("?2")
        ),
        (
            head.agent_id.to_string(),
            head.head_segment_id,
            head.path_version,
            head.stream_seq,
        ),
        |r| r.get(0),
    )?;
    if !matches {
        return Err(StoreError::Conflict);
    }
    Ok(())
}

pub(super) fn fork(
    tx: &Transaction<'_>,
    head: &ExpectedHead,
    child: AgentId,
    from: Option<i64>,
    cut: i64,
    archives: Archives,
) -> Result<ForkResult> {
    check_head(tx, head)?;
    if child == head.agent_id {
        return Err(StoreError::Conflict);
    }
    // The child descends from the segment that really holds the cut.
    let source = from.unwrap_or(head.head_segment_id);
    let new = branch(tx, head.head_segment_id, source, cut, archives)?;

    // Attach the provisioned child only while its initial root is still empty.
    let untouched: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents c JOIN segments s ON s.segment_id=c.head_segment_id
         WHERE c.id=? AND c.path_version=0 AND s.parent_id IS NULL AND c.deleted_at IS NULL
         AND NOT EXISTS(SELECT 1 FROM timeline_events WHERE segment_id=c.head_segment_id))",
        [child.to_string()],
        |row| row.get(0),
    )?;
    if !untouched {
        return Err(StoreError::Conflict);
    }
    let moved = tx.execute(
        "UPDATE agents SET head_segment_id=?, path_version=path_version+1 WHERE id=? AND path_version=0",
        (new, child.to_string()),
    )?;
    if moved != 1 {
        return Err(StoreError::Conflict);
    }
    let (source_segment, child_segment) = tx.query_row(
        "SELECT parent.segment_uuid, child.segment_uuid FROM segments child
         JOIN segments parent ON parent.segment_id=child.parent_id WHERE child.segment_id=?",
        [new],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(ForkResult {
        source_agent: head.agent_id,
        source_segment,
        through_stream_seq: cut,
        child_agent: child,
        child_segment,
    })
}

/// What the caller knows of the archives on the path.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Archives {
    /// They were just read whole, and the cut was found in what they hold.
    Read,
    Unread,
}

/// A new, empty segment that inherits `path` up to `cut` in `source`. Nobody is on it yet.
pub(super) fn branch(
    tx: &Transaction<'_>,
    path: i64,
    source: i64,
    cut: i64,
    archives: Archives,
) -> Result<i64> {
    // A purge between reservation and commit covers only its confirmed readers.
    if tx
        .prepare_cached(
            "SELECT 1 FROM rpc_idempotency_receipts
             WHERE kind='purge_outbox' AND caller_key LIKE 'purge/%' AND response_json IS NULL",
        )?
        .exists([])?
    {
        return Err(StoreError::Conflict);
    }
    // The cut must lie on the path: in its last segment, or inside an ancestor's inherited range.
    let end: Option<i64> = tx
        .query_row(
            &format!(
                "SELECT coalesce(end_seq,{}) FROM segment_paths WHERE segment_id=?1 AND member_id=?2",
                seal::end_of("?2")
            ),
            (path, source),
            |r| r.get(0),
        )
        .optional()?;
    if cut < 0 || end.is_none_or(|end| cut > end) {
        return Err(StoreError::Conflict);
    }
    // Every inherited range must be complete, including ranges on older ancestors. An archive
    // covers its range from the first position on.
    let (complete, archived): (bool, bool) = tx.query_row(
        "WITH prefix AS (
            SELECT member_id, coalesce(end_seq,?2) AS last,
              coalesce((SELECT max(last_stream_seq) FROM session_seals WHERE segment_id=member_id),0) AS cold,
              coalesce((SELECT sum(event_count) FROM session_seals WHERE segment_id=member_id AND purged_at IS NULL),0) AS packed
            FROM segment_paths WHERE segment_id=?1
         ) SELECT EXISTS(SELECT 1 FROM prefix WHERE member_id=?1)
              AND NOT EXISTS(SELECT 1 FROM prefix p WHERE p.last>0 AND (p.packed<>p.cold
                OR (SELECT count(*) FROM timeline_events WHERE segment_id=p.member_id AND stream_seq>p.cold AND stream_seq<=p.last)<>max(p.last-p.cold,0)
                OR (p.last>p.cold AND NOT EXISTS(SELECT 1 FROM timeline_events WHERE segment_id=p.member_id
                    AND stream_seq=p.last AND batch_end_stream_seq=p.last)))),
              EXISTS(SELECT 1 FROM prefix WHERE last>0 AND cold>0)",
        (source, cut), |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if archived && archives == Archives::Unread {
        return Err(StoreError::SealedHistoryUnavailable);
    }
    if !complete {
        return Err(StoreError::Conflict);
    }

    let new: i64 = tx.query_row(
        "INSERT INTO segments(segment_uuid,parent_id,base_seq,created_at)
         VALUES(lower(hex(randomblob(16))),?,?,strftime('%Y-%m-%dT%H:%M:%fZ','now')) RETURNING segment_id",
        (source, cut), |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO segment_paths(segment_id,member_id,end_seq)
         SELECT ?1, member_id, coalesce(end_seq,?2) FROM segment_paths WHERE segment_id=?3",
        (new, cut, source),
    )?;
    tx.execute(
        "INSERT INTO segment_paths(segment_id,member_id,end_seq) VALUES(?,?,NULL)",
        (new, new),
    )?;
    Ok(new)
}
