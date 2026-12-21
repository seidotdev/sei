//! Domain operations implemented by the control plane's persistence adapter.
#![allow(
    async_fn_in_trait,
    reason = "These traits use static dispatch inside the control plane."
)]

use crate::{
    error::SeiError,
    id::{AgentId, EventId, GateId, PhysicalSessionId},
    schema::{ActorKind, DiaryChannel, GateStatus, TimelineEvent, TimelineEventKind, TrustRole},
};
use serde_json::Value;
use std::num::{NonZeroU32, NonZeroU64};

pub type StoreResult<T> = Result<T, SeiError>;

#[derive(Clone, Copy, Debug)]
pub struct ExpectedHead {
    pub agent_id: AgentId,
    pub head_segment_id: i64,
    pub path_version: i64,
    pub stream_seq: i64,
}

#[derive(Debug)]
pub struct NewEvent {
    pub id: EventId,
    pub channel: DiaryChannel,
    pub subagent_key: Option<String>,
    pub acts_for_role: TrustRole,
    pub turn_id: Option<String>,
    pub causation_event_id: Option<EventId>,
    pub trace_id: Option<String>,
    pub physical_session_id: Option<PhysicalSessionId>,
    pub raw_event_id: Option<String>,
    pub actor_kind: ActorKind,
    pub kind: TimelineEventKind,
    pub is_state_block: bool,
    pub payload: Value,
    pub occurred_at: String,
}

#[derive(Debug)]
pub enum StorageWrite {
    Append {
        expected: ExpectedHead,
        events: Vec<NewEvent>,
    },
    Fork {
        expected: ExpectedHead,
        child_id: AgentId,
        through_stream_seq: i64,
    },
    ResolveGate {
        gate_id: GateId,
        expected: GateStatus,
        status: GateStatus,
        resolution: Value,
    },
    RenewLease {
        step_id: String,
        expected_fencing_token: NonZeroU64,
        lease_owner: String,
        expires_at: String,
    },
}

#[derive(Debug)]
pub struct CommitReceipt {
    pub appended: Vec<EventId>,
}

pub trait ControlStore {
    /// Each inner batch is atomic. Deliver one outcome per batch, in submission order,
    /// after releasing its write lock. An unknown commit outcome stops further writes.
    async fn commit(
        &self,
        batches: Vec<Vec<StorageWrite>>,
        receive: impl FnMut(StoreResult<CommitReceipt>) + Send,
    ) -> StoreResult<()>;
}

#[derive(Clone, Debug)]
pub struct ReadSegment {
    pub segment_id: i64,
    pub after_stream_seq: i64,
    pub through_stream_seq: i64,
}

pub trait TimelineStore {
    /// Freeze the current path. Reading it later must not include newer appends.
    async fn segments(&self, agent: AgentId) -> StoreResult<Vec<ReadSegment>>;
    /// Read after the cursor through the fixed upper bound, ending on a batch boundary.
    async fn read_page(
        &self,
        agent: AgentId,
        segment: &ReadSegment,
        after: i64,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<TimelineEvent>>;
}

pub trait BlobStore {
    async fn put(&self, bytes: &[u8]) -> StoreResult<[u8; 32]>;
    async fn get(&self, digest: &[u8; 32]) -> StoreResult<Option<Vec<u8>>>;
}

pub trait SearchIndex {
    /// Search yields candidate IDs. The caller checks visibility against primary storage.
    async fn search(
        &self,
        agent: AgentId,
        query: &str,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<EventId>>;
    async fn index(&self, events: &[TimelineEvent], observed_purge_seq: i64) -> StoreResult<()>;
    async fn purge(&self, ids: &[EventId], purge_seq: i64) -> StoreResult<()>;
}
