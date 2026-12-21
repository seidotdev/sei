use super::{Result, StoreError};
use rusqlite::Transaction;
use sei_types::{
    sanitize::canonical_content_sha256,
    store::{ExpectedHead, NewEvent},
};

fn tag(value: serde_json::Value) -> Result<String> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or(StoreError::InvalidEvent)
}

pub(super) enum Evidence<'a> {
    Append(Option<&'a str>),
    Terminal(&'a super::settlement::StoredTerminal),
    Handoff(&'a super::replay::StoredProof),
}

pub(super) fn insert(
    tx: &Transaction<'_>,
    head: &ExpectedHead,
    seq: i64,
    end: i64,
    e: &NewEvent,
    evidence: Evidence,
) -> Result<()> {
    let content = serde_json::to_value(&e.content)?;
    let kind = content["kind"].as_str().ok_or(StoreError::InvalidEvent)?;
    let payload = &content["payload_json"];
    let wrapped;
    let (version, payload, batch_hash) = match evidence {
        Evidence::Append(hash) => (sei_types::schema::SCHEMA_VERSION, payload, hash),
        Evidence::Terminal(stored) => {
            wrapped = serde_json::to_value(stored)?;
            (sei_types::schema::TERMINAL_PAUSE_VERSION, &wrapped, None)
        }
        Evidence::Handoff(proof) => {
            let sei_types::event::EventContent::Handoff(handoff) = &e.content else {
                return Err(StoreError::InvalidEvent);
            };
            wrapped = serde_json::to_value(super::replay::StoredHandoff {
                handoff: handoff.clone(),
                store_operation: proof.clone(),
            })?;
            (sei_types::schema::HANDOFF_PROOF_VERSION, &wrapped, None)
        }
    };
    if let Some(session) = e.physical_session_id {
        let bound: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM physical_sessions WHERE id=? AND agent_id=?)",
            (session.to_string(), head.agent_id.to_string()),
            |r| r.get(0),
        )?;
        if !bound {
            return Err(StoreError::Conflict);
        }
    }
    tx.prepare_cached("INSERT INTO timeline_events(id,segment_id,stream_seq,batch_end_stream_seq,agent_id,channel,
        subagent_key,acts_for_role,turn_id,causation_event_id,trace_id,physical_session_id,raw_event_id,actor_kind,kind,is_state_block,payload_json,content_sha256,occurred_at,batch_request_sha256,schema_version)
        VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,unhex(?),?)")?.execute(rusqlite::params![
            e.id.to_string(),head.head_segment_id,seq,end,head.agent_id.to_string(),tag(serde_json::to_value(e.channel)?)?,
            e.subagent_key,tag(serde_json::to_value(e.acts_for_role)?)?,e.turn_id,e.causation_event_id.map(|v|v.to_string()),e.trace_id,
            e.physical_session_id.map(|v|v.to_string()),e.raw_event_id,tag(serde_json::to_value(e.actor_kind)?)?,kind,e.is_state_block,
            serde_json::to_string(payload)?,canonical_content_sha256(payload)?,e.occurred_at,batch_hash,version])?;
    Ok(())
}

use super::{StorePool, upcast};
use sei_types::{
    id::AgentId,
    schema::ReadEvent,
    store::{FrozenSegment, ReadSegment, StoreResult, TimelineStore},
};
use std::num::NonZeroU32;

pub(super) fn visible_segments(
    db: &rusqlite::Connection,
    agent: AgentId,
) -> Result<Vec<FrozenSegment>> {
    let mut query = db.prepare_cached(
        "SELECT a.path_version, p.member_id, coalesce(p.end_seq,
                    max(coalesce((SELECT max(stream_seq) FROM timeline_events WHERE segment_id=p.member_id),0),
                        coalesce((SELECT max(last_stream_seq) FROM session_seals WHERE segment_id=p.member_id),0)))
                 FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
                 WHERE a.id=? AND a.deleted_at IS NULL ORDER BY p.member_id",
    )?;
    let rows = query.query_and_then([agent.to_string()], |row| {
        Ok(FrozenSegment {
            agent_id: agent,
            path_version: row.get(0)?,
            bounds: ReadSegment {
                segment_id: u64::try_from(row.get::<_, i64>(1)?)
                    .map_err(|_| StoreError::InvalidEvent)?,
                after_stream_seq: 0,
                through_stream_seq: u64::try_from(row.get::<_, i64>(2)?)
                    .map_err(|_| StoreError::InvalidEvent)?,
            },
        })
    })?;
    rows.collect()
}

impl TimelineStore for StorePool {
    type DiaryCursor = super::DiaryCursor;

    async fn diary_page(
        &self,
        reader: &sei_types::store::ModelDiaryReader,
        query: &sei_types::store::DiaryQuery,
        cursor: Option<&Self::DiaryCursor>,
        limit: NonZeroU32,
    ) -> StoreResult<sei_types::store::DiaryPage<Self::DiaryCursor>> {
        let pool = self.clone();
        let (reader, query, cursor) = (*reader, query.clone(), cursor.cloned());
        blocking::unblock(move || super::diary::page(&pool, reader, query, cursor, limit))
            .await
            .map_err(Into::into)
    }

    async fn segments(&self, agent: AgentId) -> StoreResult<Vec<FrozenSegment>> {
        let pool = self.clone();
        blocking::unblock(move || pool.read(|db| visible_segments(db, agent)))
            .await
            .map_err(Into::into)
    }

    async fn read_page(
        &self,
        agent: AgentId,
        segment: &FrozenSegment,
        after: u64,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<ReadEvent>> {
        if agent != segment.agent_id {
            return Err(StoreError::Conflict.into());
        }
        let pool = self.clone();
        let segment = segment.clone();
        blocking::unblock(move || pool.read(|db| {
            let tx = db.unchecked_transaction()?;
            let agent = agent.to_string();
            let bounds = segment.bounds;
            let id = i64::try_from(bounds.segment_id).map_err(|_| StoreError::InvalidEvent)?;
            let end = i64::try_from(bounds.through_stream_seq).map_err(|_| StoreError::InvalidEvent)?;
            let cursor = i64::try_from(after.max(bounds.after_stream_seq)).map_err(|_| StoreError::InvalidEvent)?;
            let visible: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM agents a JOIN segment_paths p ON p.segment_id=a.head_segment_id
                 WHERE a.id=? AND a.path_version=? AND a.deleted_at IS NULL AND p.member_id=?
                   AND (p.end_seq IS NULL OR p.end_seq>=?))",
                (&agent, segment.path_version, id, end), |r| r.get(0),
            )?;
            if cursor > end || !visible {
                return Err(StoreError::Conflict);
            }
            // The cursor itself must be a verified batch end. A strictly later hot cursor
            // lets this page proceed without reading a previous archive.
            let seal: Option<bool> = tx.query_row(
                "SELECT max(purged_at IS NOT NULL) FROM session_seals
                 WHERE segment_id=?1 AND last_stream_seq>=?2
                   AND first_seq<=coalesce((SELECT seq FROM timeline_events
                       WHERE segment_id=?1 AND stream_seq=?3),9223372036854775807)",
                (id,cursor,end), |r|r.get(0),
            )?;
            match seal {
                Some(true)=>return Err(StoreError::Forbidden),
                Some(false)=>return Err(StoreError::SealedHistoryUnavailable),
                None=>{}
            }
            for bound in [cursor, end] {
                if bound == 0 { continue; }
                let complete: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM timeline_events WHERE segment_id=? AND stream_seq=?
                     AND batch_end_stream_seq=stream_seq)", (id, bound), |r| r.get(0),
                )?;
                if !complete { return Err(StoreError::Conflict); }
            }
            let page_end: Option<i64> = tx.query_row(
                "SELECT MAX(batch_end_stream_seq) FROM (
                    SELECT batch_end_stream_seq FROM timeline_events WHERE segment_id=? AND stream_seq>?
                    AND stream_seq<=? ORDER BY stream_seq LIMIT ?)",
                (id, cursor, end, limit.get()), |r| r.get(0),
            )?;
            let mut page = Vec::new();
            if let Some(last) = page_end {
                if last > end { return Err(StoreError::InvalidEvent); }
                let mut query = tx.prepare_cached(
                    "SELECT * FROM agent_events WHERE agent_id=? AND segment_id=? AND stream_seq>?
                     AND stream_seq<=? ORDER BY stream_seq"
                )?;
                let mut rows = query.query((&agent, id, cursor, last))?;
                while let Some(row) = rows.next()? { page.push(upcast::decode(row)?); }
                if i64::try_from(page.len()).ok() != Some(last - cursor) {
                    return Err(StoreError::InvalidEvent);
                }
            } else if cursor != end {
                return Err(StoreError::InvalidEvent);
            }
            tx.commit()?;
            Ok(page)
        })).await.map_err(Into::into)
    }
}
