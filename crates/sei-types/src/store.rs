//! Domain operations implemented by the control plane's persistence adapter.
#![allow(
    async_fn_in_trait,
    reason = "These traits use static dispatch inside the control plane."
)]

use crate::{
    error::SeiError,
    id::{AgentId, EventId, GateId, PhysicalSessionId},
    schema::{ActorKind, DiaryChannel, GateStatus, TimelineEvent, TrustRole},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::num::{NonZeroU32, NonZeroU64};

pub type StoreResult<T> = Result<T, SeiError>;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ExpectedHead {
    pub agent_id: AgentId,
    pub head_segment_id: i64,
    pub path_version: i64,
    pub stream_seq: i64,
}

#[derive(Debug, Serialize)]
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
    pub is_state_block: bool,
    pub content: crate::event::EventContent,
    pub occurred_at: String,
}

/// Identity supplied by the authenticated daemon session, outside the request body.
#[derive(Clone, Debug, Serialize)]
pub enum StoreCaller {
    Host,
    Device {
        id: crate::id::DeviceId,
        member_id: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum OperationKind {
    BranchCreated,
    GateResolved,
    Handoff,
}

#[derive(Clone, Debug, Serialize)]
pub struct HostOperation {
    pub id: EventId,
    pub method: String,
    pub expected: ExpectedHead,
    pub kind: OperationKind,
    pub channel: DiaryChannel,
    pub occurred_at: String,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub enum NativeHandleKind {
    Session,
    Thread,
}

#[derive(Debug, Serialize)]
pub enum BindingAction {
    Begin {
        provider: String,
        model: Option<String>,
        account_ref: Option<String>,
        host_id: Option<crate::id::HostId>,
        strategy: Option<crate::schema::PhysicalSessionHandoffStrategy>,
    },
    Finish {
        intent: EventId,
    },
}

#[derive(Debug, Serialize)]
pub struct SessionSwitch {
    pub previous: Option<PhysicalSessionId>,
    pub handle_kind: NativeHandleKind,
    pub action: BindingAction,
    pub handoff: crate::event::Handoff,
}

#[derive(Debug, Serialize)]
pub enum StorageWrite {
    /// Write this host operation fact in the same transaction as the associated changes.
    Request(HostOperation),
    SwitchSession(Box<SessionSwitch>),

    Append {
        expected: ExpectedHead,
        events: Vec<NewEvent>,
    },
    Fork {
        expected: ExpectedHead,
        child_id: AgentId,
        through_stream_seq: i64,
    },
    ArchiveWorkspace {
        workspace_id: crate::id::WorkspaceId,
    },
    PairDevice(crate::schema::PairedDevice),
    RevokeDevice {
        device_id: crate::id::DeviceId,
        reason: crate::schema::RevocationReason,
    },
    ResolveGate {
        gate_id: GateId,
        expected: GateStatus,
        status: GateStatus,
        resolution: Value,
    },
    RenewLease {
        run_id: String,
        step_name: String,
        expected_fencing_token: NonZeroU64,
        lease_owner: String,
        expires_at: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkResult {
    pub source_agent: AgentId,
    pub source_segment: String,
    pub through_stream_seq: i64,
    pub child_agent: AgentId,
    pub child_segment: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitReceipt {
    pub appended: Vec<EventId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forks: Vec<ForkResult>,
}

pub trait ControlStore {
    async fn checkout_active_refs(&self, id: crate::id::CheckoutId) -> StoreResult<u64>;

    /// Each inner batch is atomic. Report confirmed outcomes in submission order after lock release.
    /// On an unknown outcome, return an error with the first uncertain batch index in
    /// `details.uncertain_batch`. Later batches have not been submitted.
    async fn commit(
        &self,
        batches: Vec<Vec<StorageWrite>>,
        receive: impl FnMut(usize, StoreResult<CommitReceipt>) + Send,
    ) -> StoreResult<()> {
        self.commit_as(&StoreCaller::Host, batches, receive).await
    }

    async fn commit_as(
        &self,
        caller: &StoreCaller,
        batches: Vec<Vec<StorageWrite>>,
        receive: impl FnMut(usize, StoreResult<CommitReceipt>) + Send,
    ) -> StoreResult<()>;
}

#[derive(Clone, Debug)]
pub struct ReadSegment {
    pub segment_id: u64,
    pub after_stream_seq: u64,
    pub through_stream_seq: u64,
}

#[derive(Clone, Debug)]
pub struct FrozenSegment {
    pub agent_id: AgentId,
    pub path_version: i64,
    pub bounds: ReadSegment,
}

pub trait TimelineStore {
    /// Freeze the current path. Reading it later must not include newer appends.
    async fn segments(&self, agent: AgentId) -> StoreResult<Vec<FrozenSegment>>;
    /// Read after the cursor through the fixed upper bound, ending on a batch boundary.
    async fn read_page(
        &self,
        agent: AgentId,
        segment: &FrozenSegment,
        after: u64,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<crate::schema::ReadEvent>>;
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
