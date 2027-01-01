//! Domain operations implemented by the control plane's persistence adapter.
#![allow(
    async_fn_in_trait,
    reason = "These traits use static dispatch inside the control plane."
)]

use crate::{
    error::SeiError,
    id::{AgentId, EventId, GateId, PhysicalSessionId},
    schema::{ActorKind, DiaryChannel, GateStatus, TrustRole},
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

#[derive(Debug, Serialize, Deserialize)]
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

/// Stands in records for the user of Windows that the Space belongs to, whom no number names. On
/// Unix nobody has it, and it lets nobody in by itself.
pub const WINDOWS_USER: u32 = u32::MAX;

/// Identity supplied by the authenticated daemon session, outside the request body.
#[derive(Clone, Debug, Serialize)]
pub enum StoreCaller {
    Host,
    /// The person at this machine, by the user ID that the socket proves. Known apart from the
    /// host only where that is not enough: to purge.
    Local {
        uid: u32,
    },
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
    Dispatch,
    TerminalPause,
    RetryDispatch,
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

#[derive(Debug, Serialize)]
pub enum BindingAction {
    Begin {
        provider: String,
        model: Option<String>,
        account_ref: Option<String>,
        host_id: Option<crate::id::HostId>,
        strategy: Option<crate::schema::PhysicalSessionHandoffStrategy>,
    },
    /// The turn a delegated Session has just opened is the target.
    Attach,
    Finish {
        intent: EventId,
    },
}

#[derive(Debug, Serialize)]
pub struct SessionSwitch {
    pub previous: Option<PhysicalSessionId>,
    pub action: BindingAction,
    pub handoff: crate::event::Handoff,
}

/// Coordinates captured when the daemon issues the step lease.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct LeaseFence {
    pub space_generation: NonZeroU64,
    pub run_generation: NonZeroU64,
    pub attempt_no: NonZeroU64,
    pub step_token: NonZeroU64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchTask {
    pub task_id: crate::id::WorkItemId,
    pub run_id: String,
    pub generation: NonZeroU64,
    pub attempt_no: NonZeroU64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchTarget {
    pub queue_item_id: crate::id::QueueItemId,
    pub physical_session_id: PhysicalSessionId,
    pub turn_id: String,
    pub space_generation: NonZeroU64,
    pub task: Option<DispatchTask>,
}

/// Who queued an input, as the transport proved it. It is always stated: an input without an
/// origin belongs to nobody and is never dispatched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum InputOrigin {
    #[serde(rename = "origin_device")]
    Device(crate::id::DeviceId),
    /// The user the daemon runs as, from the peer check on its local socket.
    #[serde(rename = "origin_local_uid")]
    LocalUser(u32),
    /// Sei itself, and only to a Bot that leads work something happened to.
    #[serde(rename = "origin_host")]
    Host {},
    /// The agent of a Session that a person linked to this one.
    #[serde(rename = "origin_session")]
    Session(AgentId),
}

#[derive(Clone, Debug, Serialize)]
pub struct DispatchRequest {
    pub input_id: EventId,
    /// Written as the one field `origin_device` or `origin_local_uid`.
    #[serde(flatten)]
    pub origin: InputOrigin,
    pub target: DispatchTarget,
}

/// Content addresses of the verifier's immutable, attempt-scoped records.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryEvidenceRefs {
    pub nonconsumption: [u8; 32],
    pub fence: [u8; 32],
    pub inventory: [u8; 32],
}

#[derive(Clone, Debug, Serialize)]
pub struct RetryRequest {
    pub dispatch: DispatchRequest,
    pub previous_attempt: EventId,
    pub evidence: RetryEvidenceRefs,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub enum PausedQueueAction {
    Resume,
    Discard,
}

#[derive(Debug, Serialize)]
pub enum StorageWrite {
    /// Write this host operation fact in the same transaction as the associated changes.
    Request(HostOperation),
    Dispatch(Box<DispatchRequest>),
    RetryDispatch(Box<RetryRequest>),
    ReviewPaused {
        expected: ExpectedHead,
        item: crate::id::QueueItemId,
        task: Option<crate::id::WorkItemId>,
        action: PausedQueueAction,
    },
    SwitchSession(Box<SessionSwitch>),

    Append {
        expected: ExpectedHead,
        events: Vec<NewEvent>,
    },
    Fork {
        expected: ExpectedHead,
        child_id: AgentId,
        /// A segment on the parent's visible path that holds the cut. `None` means the head segment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_segment_id: Option<i64>,
        through_stream_seq: i64,
    },
    ArchiveWorkspace {
        workspace_id: crate::id::WorkspaceId,
    },
    SetDiaryReadGrants {
        reader: AgentId,
        expected_revision: u64,
        #[serde(rename = "diaryReadGrants")]
        diary_read_grants: Vec<crate::policy::DiaryReadGrant>,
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
        fence: LeaseFence,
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
    /// Canonical input for the first post-commit delivery. Never persisted or replayed.
    #[serde(skip)]
    pub delivery: Option<String>,
}

pub trait ControlStore {
    async fn diary_read_policy(
        &self,
        caller: &StoreCaller,
        reader: AgentId,
    ) -> StoreResult<crate::policy::DiaryReadPolicy>;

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

/// The daemon derives these fields from the active invocation, outside model tool arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelDiaryReader {
    pub bot: AgentId,
    /// None for the Owner's private main conversation. A project-scoped invocation
    /// cannot access an unscoped specialist conversation.
    pub project: Option<crate::id::ProjectId>,
    pub channel: DiaryChannel,
    pub role: TrustRole,
    pub patrol: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiaryQuery {
    pub source: AgentId,
    pub task: Option<crate::id::WorkItemId>,
    pub subagent_key: Option<String>,
    pub after_seq: Option<i64>,
    pub before_seq: Option<i64>,
    /// UTC bounds for the selected local calendar dates, inclusive start and exclusive end.
    pub from_unix_seconds: Option<i64>,
    pub until_unix_seconds: Option<i64>,
    /// Only messages with every one of these in them, whatever the case.
    pub words: Vec<String>,
}

/// Who reads one agent's diary without a grant. The host knows which it is; no argument of a
/// tool or a request can say so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SliceReader {
    /// The person at this computer.
    Owner,
    /// The model of the turn that runs in this vendor session. It reads its own Session, from
    /// its last reset on, and only while it holds the write.
    Turn(PhysicalSessionId),
    /// The Bot whose turn that is, about one Task in its charge that its owner let it read.
    Task {
        turn: PhysicalSessionId,
        task: crate::id::WorkItemId,
    },
}

#[derive(Debug, Serialize)]
pub struct DiarySlice {
    /// Newest first.
    pub entries: Vec<DiaryEntry>,
    /// There are older ones: read on before the last `seq`.
    pub more: bool,
    /// What came right before all of these was archived and then purged.
    pub purged: bool,
}

#[derive(Debug, Serialize)]
pub struct DiaryEntry {
    pub seq: i64,
    pub id: EventId,
    pub occurred_at: String,
    pub kind: String,
    pub channel: DiaryChannel,
    pub acts_for_role: TrustRole,
    pub actor_kind: ActorKind,
    pub text: String,
    pub truncated: bool,
}

#[derive(Debug)]
pub struct DiaryPage<C> {
    pub entries: Vec<DiaryEntry>,
    pub earlier: Option<C>,
}

pub trait TimelineStore {
    type DiaryCursor;
    /// Return authorized model-visible summaries, newest first.
    async fn diary_page(
        &self,
        reader: &ModelDiaryReader,
        query: &DiaryQuery,
        cursor: Option<&Self::DiaryCursor>,
        limit: NonZeroU32,
    ) -> StoreResult<DiaryPage<Self::DiaryCursor>>;

    /// The same summaries under the same limits, for a reader the host names itself.
    async fn diary_slice(
        &self,
        reader: SliceReader,
        query: &DiaryQuery,
        limit: NonZeroU32,
    ) -> StoreResult<DiarySlice>;
    /// One event such a reader may see, whole. Refused alike when it is hidden or unknown.
    async fn diary_event(
        &self,
        reader: SliceReader,
        source: AgentId,
        event: EventId,
    ) -> StoreResult<crate::schema::ReadEvent>;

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

/// One diary search hit. The caller checks visibility against primary storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchHit {
    Event(EventId),
    /// The title or final report of a sealed Session.
    Seal(String),
}

/// The Owner's search. Days are in the zone of the index, both ends included.
#[derive(Clone, Debug)]
pub struct DiarySearch {
    pub query: String,
    pub agent: Option<AgentId>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub limit: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiaryMatch {
    pub session_id: crate::id::SessionId,
    /// Or the ID of an archived stretch, which is found by its title and last report.
    pub event_id: String,
    pub seq: i64,
    pub date: Option<String>,
    pub sender: String,
    /// The text around the first match, not all of it.
    pub excerpt: String,
}

/// Rebuildable full-text index. It trails primary storage and never takes its write lock.
pub trait SearchIndex {
    /// Diary hits visible to one Session or Bot, newest first. Project results never match here.
    async fn search(
        &self,
        agent: AgentId,
        query: &str,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<SearchHit>>;
    /// What may match among the results shared in a project, newest first, by reference. Diary
    /// entries never match here. Primary storage decides on each before it is shown.
    async fn search_results(
        &self,
        project: crate::id::ProjectId,
        query: &str,
        limit: NonZeroU32,
    ) -> StoreResult<Vec<String>>;
    /// What the Owner finds in every Session and Bot, or in one, newest first. Nothing that
    /// was erased is returned, even while the index still trails that.
    async fn search_all(&self, search: &DiarySearch) -> StoreResult<Vec<DiaryMatch>>;
    /// Catch up with primary storage: applied purges first, then new history and results.
    async fn flush(&self) -> StoreResult<()>;
    /// Drop every row and index primary storage again.
    async fn rebuild(&self) -> StoreResult<()>;
    /// Flush, then truncate the index WAL. Return false while a reader blocks truncation.
    async fn collect_purges(&self) -> StoreResult<bool>;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PurgeTarget {
    /// One hot event, chosen through a Session or Bot that can see it.
    Event { agent: AgentId, event: EventId },
    /// A whole sealed archive. A sealed event is never erased alone.
    Seal { seal_id: String },
    /// Everything a Session itself wrote, archived or not. What forks of it still read stays,
    /// unless `shared` says that it goes there too.
    Session { session: AgentId, shared: bool },
    /// Every version of a file of a Bot, or of one that Bots share.
    File { bot: Option<AgentId>, path: String },
    /// A version of a file in a project's library as `fil_…@2`, or all of them without that.
    Library {
        project: crate::id::ProjectId,
        file: String,
    },
}

/// One sealed archive, as its record names it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PurgedSeal {
    pub seal_id: String,
    pub segment: String,
    pub first_seq: i64,
    pub last_seq: i64,
    pub blob_key: String,
    pub sha256: String,
}

/// Stored events of one segment, both ends included.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PurgedRange {
    pub segment: String,
    pub from: i64,
    pub through: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PurgedInput {
    pub event_id: EventId,
    pub writer: AgentId,
    pub segment: String,
    pub stream_seq: i64,
    pub seq: i64,
}

/// Stable identifiers that locate a purge in any snapshot. Never contains content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PurgeScope {
    Event {
        event_id: EventId,
        writer: AgentId,
        segment: String,
        stream_seq: i64,
        /// Later events that repeat it for a Task, word for word. They go with it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        copies: Vec<PurgedInput>,
        /// Every live Session or Bot whose visible history includes the event, shared forks included.
        readers: Vec<AgentId>,
        /// Content addresses the event referenced. Each is removed once nothing else holds it.
        blobs: Vec<String>,
    },
    Seal {
        agent: AgentId,
        seal: PurgedSeal,
        /// What other Sessions were given of it to work from.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        copies: Vec<PurgedInput>,
        readers: Vec<AgentId>,
        blobs: Vec<String>,
    },
    Session {
        agent: AgentId,
        ranges: Vec<PurgedRange>,
        seals: Vec<PurgedSeal>,
        /// Forks that go on reading what they share with it, which therefore stays.
        kept_for: Vec<AgentId>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        copies: Vec<PurgedInput>,
        readers: Vec<AgentId>,
        blobs: Vec<String>,
    },
    File {
        bot: Option<AgentId>,
        path: String,
        /// The newest version when that was confirmed.
        through: i64,
        /// The Bots that may read it. Their harnesses were told it.
        readers: Vec<AgentId>,
    },
    Library {
        project: crate::id::ProjectId,
        file: String,
        path: String,
        versions: Vec<i64>,
        /// Who opened one of these.
        readers: Vec<AgentId>,
        blobs: Vec<String>,
    },
}

impl PurgeScope {
    pub fn readers(&self) -> &[AgentId] {
        match self {
            Self::Event { readers, .. }
            | Self::Seal { readers, .. }
            | Self::Session { readers, .. }
            | Self::File { readers, .. }
            | Self::Library { readers, .. } => readers,
        }
    }

    pub fn copies(&self) -> &[PurgedInput] {
        match self {
            Self::Event { copies, .. }
            | Self::Seal { copies, .. }
            | Self::Session { copies, .. } => copies,
            Self::File { .. } | Self::Library { .. } => &[],
        }
    }

    pub fn blobs(&self) -> &[String] {
        match self {
            Self::Event { blobs, .. }
            | Self::Seal { blobs, .. }
            | Self::Session { blobs, .. }
            | Self::Library { blobs, .. } => blobs,
            Self::File { .. } => &[],
        }
    }

    pub fn seals(&self) -> &[PurgedSeal] {
        match self {
            Self::Event { .. } | Self::File { .. } | Self::Library { .. } => &[],
            Self::Seal { seal, .. } => std::slice::from_ref(seal),
            Self::Session { seals, .. } => seals,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeReview {
    pub scope: PurgeScope,
    /// The confirmation must quote this digest. Any change to the scope needs a new review.
    pub scope_sha256: String,
    /// How many events still have their text, without those in archives. Of a file, how many versions.
    pub events: u64,
    /// How many snapshots of the code go with a Session.
    pub snapshots: u64,
    /// The harnesses' own native sessions that were given it. Purging does not reach what they keep.
    pub copies: Vec<VendorCopy>,
}

/// A harness's own record of a conversation, by the ID it gave.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendorCopy {
    pub agent: AgentId,
    pub provider: String,
    pub native_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PurgeRequest {
    pub target: PurgeTarget,
    pub idempotency_key: String,
    pub confirmed_scope_sha256: String,
    /// What a local caller needs, and a device does not: its own rights cover a purge or do not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    /// Whether the harnesses' own records go too. The caller does that once the purge is done.
    #[serde(default)]
    pub vendor_copies: bool,
}

/// Permission of the person at this machine for one purge of exactly what they looked at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeGrant {
    pub id: String,
    pub scope_sha256: String,
    /// Whether the harnesses' own records may go too.
    pub vendor_copies: bool,
    pub expires_at: String,
    /// Whether a purge was asked for with it. That one alone can be asked for again.
    pub used: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeReceipt {
    pub order: u64,
    pub scope_sha256: String,
}

/// Owner-confirmed permanent purge of history.
pub trait PurgeStore {
    /// Resolve the exact scope from trusted records. The Owner confirms its digest.
    async fn purge_preview(
        &self,
        caller: &StoreCaller,
        target: &PurgeTarget,
    ) -> StoreResult<PurgeReview>;
    /// Permit one purge of exactly this scope, for a few minutes. Only the person at this machine
    /// can, and nothing does it for them.
    async fn allow_purge(
        &self,
        caller: &StoreCaller,
        target: &PurgeTarget,
        confirmed_scope_sha256: &str,
        vendor_copies: bool,
    ) -> StoreResult<PurgeGrant>;
    /// A permission this caller gave.
    async fn purge_grant(&self, caller: &StoreCaller, id: &str) -> StoreResult<PurgeGrant>;
    /// Who wrote an event that is not archived.
    async fn writer_of(&self, event: EventId) -> StoreResult<Option<AgentId>>;
    /// Record the confirmed intent durably, then purge. Retries recheck authority and scope.
    async fn purge(
        &self,
        caller: &StoreCaller,
        request: &PurgeRequest,
    ) -> StoreResult<PurgeReceipt>;
    /// Finish store-side cleanup: archive objects, released attachments, mirrors and the WAL.
    /// Return false while cleanup is still blocked. Copies of the database made
    /// before the purge are gone by then; the search index finishes separately.
    async fn collect_purges(&self) -> StoreResult<bool>;
}

/// The Space's built-in Coordinator and its local host, created once at initialization.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceInit {
    /// Stable for the life of the Space; grants, purge records and transfers name it.
    pub space_id: crate::id::SpaceId,
    pub coordinator_id: AgentId,
    pub host_id: crate::id::HostId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectRegistration {
    pub idempotency_key: String,
    /// `git:<host/path>`, optionally with `#subdir:<rel>`, or `dir:<host>:<hash>`.
    pub canonical_key: String,
    pub kind: crate::schema::ProjectKind,
    pub title: String,
    /// Absolute root on the local host.
    pub root_path: String,
}

/// The `canonical_key` of the one project that keeps what belongs to none. Nobody is shown it.
pub const LOOSE: &str = "loose:";

/// Where work goes that belonged to no project.
#[derive(Clone, Debug)]
pub enum Adopt {
    Into(crate::id::ProjectId),
    /// Made in the same step.
    New(ProjectRegistration),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredProject {
    pub project_id: crate::id::ProjectId,
    pub coordinator_id: AgentId,
    pub coordinator_slug: String,
    pub canonical_key: String,
    pub root_path: String,
}

/// Space initialization and project registration.
/// A project as a list shows it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProjectState {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
}

pub trait ProjectStore {
    /// Create `@sei` and the local host on first use. Later calls return the same records.
    async fn init_space(&self) -> StoreResult<SpaceInit>;
    /// Create the project and its one Project Coordinator in a single transaction. A retry with
    /// the same key returns the original result, across restarts; different parameters conflict.
    async fn register_project(
        &self,
        caller: &StoreCaller,
        request: &ProjectRegistration,
    ) -> StoreResult<RegisteredProject>;
    /// Tombstone a project and archive its coordinator together. Refused while workspaces or
    /// agents are live. Removing a removed project succeeds.
    async fn remove_project(
        &self,
        caller: &StoreCaller,
        id: crate::id::ProjectId,
    ) -> StoreResult<()>;
    /// What a person decided about how this project works.
    async fn project_settings(&self, id: crate::id::ProjectId) -> StoreResult<ProjectSettings>;
    /// Put these in their place, all at once.
    async fn set_project_settings(
        &self,
        caller: &StoreCaller,
        id: crate::id::ProjectId,
        to: &ProjectSettings,
    ) -> StoreResult<()>;
    /// The projects of which a person does not want to be told what is merely done.
    async fn quiet_projects(&self) -> StoreResult<Vec<String>>;
    /// Archive a project that is paused, with its coordinator. What was allowed for it is
    /// withdrawn, and does not come back with it.
    async fn archive_project(
        &self,
        caller: &StoreCaller,
        id: crate::id::ProjectId,
    ) -> StoreResult<()>;
    /// Undo a removal or an archiving under the original project and coordinator IDs. A project
    /// that was paused stays so.
    async fn restore_project(
        &self,
        caller: &StoreCaller,
        id: crate::id::ProjectId,
    ) -> StoreResult<RegisteredProject>;
    /// Give a Session that belongs to no project one, with its Tasks and its folder, all of which
    /// stay what and where they are. Nothing that has a project ever gets another.
    async fn adopt(
        &self,
        caller: &StoreCaller,
        session: crate::id::AgentId,
        to: &Adopt,
    ) -> StoreResult<RegisteredProject>;
    async fn project(&self, id: crate::id::ProjectId) -> StoreResult<RegisteredProject>;
    /// Every project there is.
    async fn projects(&self) -> StoreResult<Vec<(RegisteredProject, ProjectState)>>;
    /// Names of the launching-environment variables an Owner lets this project's harnesses
    /// see. Stored in the Space, never read from the repository.
    async fn harness_env(&self, id: crate::id::ProjectId) -> StoreResult<Vec<String>>;
    /// Replace that list. Names must look like `NAME_1`; `SEI_` names are reserved.
    async fn set_harness_env(
        &self,
        caller: &StoreCaller,
        id: crate::id::ProjectId,
        names: Vec<String>,
    ) -> StoreResult<Vec<String>>;
    /// What this project's harnesses may do with the credentials that Sei keeps.
    async fn outbound(
        &self,
        id: crate::id::ProjectId,
    ) -> StoreResult<Vec<crate::policy::OutboundGrant>>;
    /// Replace that list.
    async fn set_outbound(
        &self,
        caller: &StoreCaller,
        id: crate::id::ProjectId,
        grants: Vec<crate::policy::OutboundGrant>,
    ) -> StoreResult<Vec<crate::policy::OutboundGrant>>;
    /// The same list for a request that `session` makes right now. It is refused unless one of
    /// its turns runs and whoever asked for that turn still may. Without a project it is what a Bot
    /// may do by itself.
    async fn outbound_now(
        &self,
        id: Option<crate::id::ProjectId>,
        session: crate::id::AgentId,
    ) -> StoreResult<Vec<crate::policy::OutboundGrant>>;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceCreate {
    pub idempotency_key: String,
    pub project_id: crate::id::ProjectId,
    pub title: String,
    pub kind: crate::schema::CheckoutKind,
    /// Absolute checkout root. For a new managed checkout it is derived from the key, so a retry
    /// after a crash finds the same directory.
    pub root_path: String,
    pub branch: Option<String>,
    pub base_ref: Option<String>,
    pub managed: bool,
    /// For a task folder: `[{ name, repoPath, worktreePath, branch }]`.
    pub repos: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceView {
    pub workspace_id: crate::id::WorkspaceId,
    pub project_id: crate::id::ProjectId,
    pub checkout_id: crate::id::CheckoutId,
    pub title: String,
    pub triage_status: crate::schema::WorkspaceTriageStatus,
    pub kind: crate::schema::CheckoutKind,
    pub root_path: String,
    pub branch: Option<String>,
    pub base_ref: Option<String>,
    pub managed: bool,
    pub repos: Option<Value>,
    pub cleaned: bool,
    /// Other live workspaces on the same checkout.
    pub other_refs: u64,
    /// Agents on this workspace's checkout that are running now.
    pub running_agents: u64,
    /// Agents and tasks that own work in this workspace.
    pub owners: u64,
}

/// The harness and model a Session's next inputs run on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub provider: String,
    /// `None` leaves it to the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// How much the model is to think, in the harness's own word for it. `None` leaves it to the
    /// harness. One that it does not take stops the turn before anything is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// What a person decided about how a project works. It counts for what begins after that: what was
/// chosen for one piece of work, and what runs, stay as they are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSettings {
    pub title: String,
    /// What new Sessions run on where nobody named something else. What the coordinator itself runs
    /// on is chosen for the Bot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub works_on: Option<Choice>,
    /// Whether runs that a usage limit stopped go on by themselves once it is over.
    pub goes_on_after_limit: bool,
    /// Whether what is merely done is not worth a notice. What waits for an answer always is.
    pub quiet: bool,
    /// Whether the Sessions of new Tasks go on with their pull requests by themselves.
    #[serde(default)]
    pub follows_pulls: bool,
    /// What other repositories on this machine belong to it, beside the folder of the project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repositories: Vec<Repository>,
    /// What everybody who works in it is told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// One of the repositories that a project has here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repository {
    /// What Tasks call it.
    pub name: String,
    pub path: String,
}

/// A turn delegated to a fresh Session under the project's coordinator.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionDelegation {
    pub idempotency_key: String,
    pub workspace_id: crate::id::WorkspaceId,
    pub title: String,
    /// Harness ID, such as `codex`.
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The user's whole input, already redacted. Committed once as the turn's `message.user`.
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attach: Vec<Attach>,
    /// The acceptance check and repair limit asked for, part of what the key stands for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<serde_json::Value>,
}

/// Another turn on an existing delegated Session. On the harness and model of its last turn it
/// continues that native session; on others it hands the conversation over.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionResumption {
    pub idempotency_key: String,
    pub session_id: crate::id::SessionId,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Redacted. `None` resumes without sending anything.
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attach: Vec<Attach>,
    /// The harness or model was asked for with this input: later inputs follow it.
    #[serde(default)]
    pub switch: bool,
    /// Who wrote the prompt: the user, or the system asking for a repair.
    pub author: crate::schema::ActorKind,
    /// Start a new vendor session, because the last one cannot be continued. Refused while
    /// it still can.
    #[serde(default)]
    pub rebuild: bool,
}

/// What made a Session. None of it ever changes, whoever is in charge of its work later.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Made {
    /// The Agent that made it. `None` if nobody can prove which one it was.
    pub parent_agent_id: Option<AgentId>,
    /// The Session of that Agent.
    pub parent_session_id: Option<crate::id::SessionId>,
    /// Where in that history it was made, and its number among those made there. `None` for one
    /// from before this was kept.
    pub at: Option<MadeAt>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MadeAt {
    pub event_id: EventId,
    pub seq: i64,
    pub ordinal: i64,
}

/// One delegated Session as `sei agents` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: crate::id::SessionId,
    /// Where in the tree of its creators it hangs. A Bot has none: it is a root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made: Option<Made>,
    /// Set for the conversation of a Bot: what it is addressed by, without the `@`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
    pub title: String,
    pub status: String,
    /// The harness its latest turn ran on.
    #[serde(default)]
    pub provider: String,
    /// What its next inputs run on.
    pub next: Choice,
    pub project_id: Option<crate::id::ProjectId>,
    pub workspace_id: Option<crate::id::WorkspaceId>,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegatedSession {
    pub session_id: crate::id::SessionId,
    pub physical_session_id: crate::id::PhysicalSessionId,
    /// The Bot in charge. A Bot is in charge of its own conversation.
    pub coordinator_id: AgentId,
    /// `None` for a Bot, which works through others and has no files itself.
    pub workspace_id: Option<crate::id::WorkspaceId>,
    /// `false` when the key replays an earlier delegation, whose turn is never run again.
    pub fresh: bool,
    /// The Session's current status.
    pub status: String,
    /// The turn's `message.user`, linked to this vendor session and settled by the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_event_id: Option<EventId>,
    /// Set on a resumed turn: the native session to continue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_native_session_id: Option<String>,
    /// The last turn that native session confirmed. A native session without it no longer holds what this
    /// Session believes it does, whatever its ID says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Set when the Session comes back to a native session it had left: the account that native session belongs
    /// to. Under another account, or when the native session is gone, a new one takes its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub returning_to: Option<String>,
    /// The binding a switch leaves with this turn. It is the Session's again if nothing is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<PhysicalSessionId>,
    /// What later inputs ran on before this one switched them. It holds again if nothing is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_choice: Option<Choice>,
}

/// What a harness said about itself once its native session was open, before anything was sent.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Opened {
    /// It continues the native session it was asked to continue.
    pub resumed: bool,
    /// Which account and endpoint the native session belongs to, as a digest. `None` when unknown.
    #[serde(default)]
    pub account_ref: Option<String>,
    /// Who is signed in to the harness, whoever pays for this native session. `None` when unknown.
    #[serde(default)]
    pub who: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// It can take history as separate messages, without a turn.
    #[serde(default)]
    pub injects: bool,
    /// A plan pays for it. What is not known to be paid that way counts as paid by use.
    #[serde(default)]
    pub subscription: bool,
    /// This native session replaces one whose context window is full or fuller than the user wants.
    #[serde(default)]
    pub rollover: bool,
    /// Where the harness sends what the model is told, by its own settings. `None` when unknown.
    #[serde(default)]
    pub endpoint: Option<String>,
}

/// Where what a model is told goes, and by what rules it is kept there. What nobody stated is
/// `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Destination {
    pub endpoint: Option<String>,
    /// A digest for a login of the harness, or the name of a credential with one of its source.
    pub account: Option<String>,
    pub region: Option<String>,
    pub retention: Option<String>,
}

/// One thing that work which nobody asked about may run on, and where that sends what it is told.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    #[serde(flatten)]
    pub choice: Choice,
    pub to: Destination,
}

/// What a native session has not seen of its Session. It is delivered once or not at all.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Handover {
    /// Messages to add to the native session before the prompt.
    #[serde(default)]
    pub items: Vec<Said>,
    /// Or text to put in front of the prompt.
    #[serde(default)]
    pub text: Option<String>,
    /// Where the Session's stream ends now.
    pub expected_end_seq: i64,
    /// Nothing may be sent, neither this nor the prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<Refused>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Said {
    /// `user` or `assistant`.
    pub role: String,
    pub text: String,
}

/// What became of messages added to a native session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoverState {
    Delivered,
    /// Certainly not taken.
    Unsent,
    Unknown,
}

/// What a turn used, as its harness reported it. A figure it did not report is `None`, not zero.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// Everything sent to the model, with what came from its cache.
    pub input_tokens: Option<u64>,
    /// The part of the input read from the cache.
    pub cached_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_microusd: Option<u64>,
    /// The size of the last request with its answer.
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    /// How long the turn ran without waiting for a tool.
    pub model_ms: Option<u64>,
    /// Counted by the host. No harness says it.
    #[serde(skip)]
    pub calls: Option<Calls>,
}

/// What usage is summed up by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageBy {
    #[default]
    Model,
    /// Newest first, in the zone that is given.
    Day,
    Goal,
    Purpose,
    /// What Bots used to coordinate a project apart from what its Sessions used.
    Project,
    Task,
}

#[derive(Clone, Debug, Default)]
pub struct UsageQuery {
    pub project: Option<crate::id::ProjectId>,
    /// The first day that counts, in the zone that is given.
    pub since: Option<String>,
    pub agent: Option<AgentId>,
    pub provider: Option<String>,
    pub by: UsageBy,
    pub zone: String,
}

/// What turns used on one model of one harness, or in all of `group`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct UsageTotal {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// A day, a purpose, or the ID of a project, Goal or Task. Empty for what belongs to none, and for
    /// what a Bot used for several projects at once, which is part of none of their sums.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// By project: `coordination` or `execution`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part: Option<String>,
    pub turns: i64,
    /// Turns nobody reported tokens for; the sums below leave them out.
    pub without_tokens: i64,
    /// Turns nobody reported a cost for.
    pub without_cost: i64,
    pub input_tokens: i64,
    pub cached_tokens: i64,
    pub output_tokens: i64,
    /// `None` when no turn has a known cost.
    pub cost_microusd: Option<i64>,
    /// Over the turns that report both; `None` without any.
    pub output_tokens_per_second: Option<f64>,
}

/// How full a Session's native session was after its last turn.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ContextUse {
    pub tokens: i64,
    pub window: Option<i64>,
    /// `None` when the harness does not say how big the window is.
    pub ratio: Option<f64>,
}

/// Why a turn failed, when its harness named a cause that says what can help.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// The conversation no longer fits the model's context window.
    ContextFull,
    /// The model's answer hit its output limit. Not a full context window.
    OutputCut,
    RateLimited,
    /// The plan, balance or spending limit is used up.
    QuotaUsedUp,
    NotSignedIn,
    /// The model's service failed or could not be reached.
    ServiceDown,
    /// It asked for something that nobody could approve then.
    NeedsApproval,
    /// The host ended it: the model took longer over one answer than it may.
    TimedOut,
    /// The host ended it: it took longer, or went on more often, than one turn may.
    TooLong,
}

/// Why the host does not let a prompt be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    OverBudget,
    /// The model took too long to answer in the last turns.
    CircuitOpen,
    /// The harness was not tried out the way it is now.
    Untried,
    /// It would go where the user did not let it go without being asked.
    Elsewhere,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    pub why: Limit,
    pub reason: String,
}

/// The limits of a Task or a Goal, and what its turns used. Costs are what harnesses estimate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BudgetView {
    pub limit_microusd: Option<i64>,
    pub spent_microusd: Option<i64>,
    /// Some turns did not say what they cost, so more was spent.
    pub without_cost: bool,
    pub max_tokens: Option<i64>,
    pub tokens: i64,
    /// Some turns did not say how many tokens they used.
    pub without_tokens: bool,
}

/// How a delegated turn ended, as the host records it. `Unknown` means the host lost sight of
/// the turn, not that it failed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TurnSettlement {
    pub outcome: crate::event::Outcome,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// The model that answered, when the harness named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The frozen acceptance check run after the turn, written with the settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerificationFact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
}

/// One run of a frozen check against one candidate revision.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VerificationFact {
    /// The checkpoint the candidate was captured as after the turn.
    pub candidate_revision: String,
    /// The digest of the frozen check: the same for the first check and every repair.
    pub check_id: String,
    pub outcome: crate::event::Outcome,
    pub reason: String,
    /// Attempt number, frozen start, exit code, duration, redacted output, changed pins.
    pub detail: serde_json::Value,
}

/// Delegated Sessions and their vendor sessions.
pub trait SessionStore {
    /// Create the Session and its first vendor session in one transaction. The same key
    /// returns the original Session with `fresh = false`, across restarts.
    async fn delegate_session(
        &self,
        caller: &StoreCaller,
        request: &SessionDelegation,
    ) -> StoreResult<DelegatedSession>;
    /// Close the turn: append the host's settlement fact and end the vendor session in one
    /// transaction. This also closes the fence, so a late Worker batch is refused.
    async fn finish_session(
        &self,
        session: &DelegatedSession,
        settlement: TurnSettlement,
    ) -> StoreResult<()>;
    /// The harness and ID of the native session the Session goes on in, if there is one.
    async fn native_session(&self, agent: AgentId) -> StoreResult<Option<(String, String)>>;
    /// The stream position a Worker appends after.
    async fn stream_head(&self, agent: AgentId) -> StoreResult<ExpectedHead>;
    /// Append a Worker's batch. Refused unless `fence` is still the Session's active vendor
    /// session and still delivering. A retransmitted batch returns its original receipt.
    async fn append_turn(
        &self,
        fence: PhysicalSessionId,
        expected: ExpectedHead,
        events: Vec<NewEvent>,
    ) -> StoreResult<(CommitReceipt, i64)>;
    /// Settle every turn a previous daemon left running, as lost, except those whose Worker was
    /// found and joined. Nothing is run again. Returns the Sessions settled.
    async fn reconcile_sessions(
        &self,
        adopted: &[crate::id::PhysicalSessionId],
    ) -> StoreResult<Vec<AgentId>>;
    /// Open another turn on an idle Session whose last vendor session can be continued. The
    /// same key returns the original turn with `fresh = false` and nothing is sent again.
    async fn resume_session(
        &self,
        caller: &StoreCaller,
        request: &SessionResumption,
    ) -> StoreResult<DelegatedSession>;
    /// Choose what the Session's next inputs run on. Inputs that already wait keep what they
    /// were queued with, and a running turn is not touched. Only for a Session nobody but the
    /// Owner controls.
    async fn choose(
        &self,
        caller: &StoreCaller,
        idempotency_key: &str,
        session: AgentId,
        choice: &Choice,
    ) -> StoreResult<SessionSummary>;
    /// Record which native session the turn got and freeze what it has not seen of the Session. The
    /// intent is committed before the content is handed out.
    async fn hand_over(&self, turn: &DelegatedSession, opened: &Opened) -> StoreResult<Handover>;
    /// Record what became of the messages handed out for this turn. After `Unsent` the same
    /// content is handed out again as text.
    async fn note_handover(
        &self,
        turn: &DelegatedSession,
        state: HandoverState,
        native_session_id: &str,
    ) -> StoreResult<Handover>;
    /// What turns used.
    async fn usage(&self, query: UsageQuery) -> StoreResult<Vec<UsageTotal>>;
    /// `None` when its harness did not report it, and for a Session that has no native session to go on.
    async fn context_use(&self, session: AgentId) -> StoreResult<Option<ContextUse>>;
    /// Whether the native session `turn` continues took up `limit` tokens or more. `None` when the
    /// Session may not move to a new native session by itself.
    async fn over_context(
        &self,
        turn: &DelegatedSession,
        limit: Option<i64>,
    ) -> StoreResult<Option<bool>>;
    /// Delegated Sessions, most recently active first.
    async fn list_sessions(&self) -> StoreResult<Vec<SessionSummary>>;
    /// Those with this full ID or exact title; with `bots`, also a Bot by its ID or as `@slug`.
    async fn find(&self, target: &str, bots: bool) -> StoreResult<Vec<SessionSummary>>;

    /// Record facts about work a turn left running, after that turn was settled.
    async fn append_late(
        &self,
        session: &DelegatedSession,
        events: Vec<NewEvent>,
    ) -> StoreResult<()>;

    /// Record that nobody saw how the commands ended that went on without a turn, because nothing
    /// is left that would say so: for `of`, or else for every Session except those in `kept`.
    async fn lose_commands(&self, of: Option<AgentId>, kept: Vec<AgentId>) -> StoreResult<()>;
}

/// One input to queue. `content` is stored and later sent exactly as it is here.
#[derive(Clone, Debug)]
pub struct QueueInput {
    pub idempotency_key: String,
    pub session_id: crate::id::SessionId,
    pub content: String,
    pub attach: Vec<Attach>,
    /// Names of the variables its turn asks for. Their approval is checked when it is sent.
    pub pass_env: Vec<String>,
    pub origin: InputOrigin,
    /// Guidance for the turn that runs when it is accepted, and for no other. Refused when none does.
    pub steer: bool,
    /// The turn the sender was looking at. Any other one refuses the input.
    pub turn: Option<PhysicalSessionId>,
    /// A person sent it from a screen just now. Only the machine's own user can say so.
    pub attended: bool,
}

/// How far guidance for a running turn is known to have come.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerState {
    /// Nobody saw whether the harness took it.
    Unknown,
    /// The harness certainly did not take it.
    NotTaken,
    /// The harness accepted it. The model may not have read it yet.
    HandedOver,
    /// The harness reported it as part of the running turn's input.
    Read,
}

/// Guidance the running turn's Worker may now deliver, once.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Steer {
    pub queue_item_id: crate::id::QueueItemId,
    pub content: String,
    /// Where the Session's stream ends now.
    pub expected_end_seq: i64,
}

/// What a running turn is known to be doing.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TurnProgress {
    /// Names this one turn.
    pub turn: PhysicalSessionId,
    pub started_at: String,
    /// The last thing it finished that is in history, and when.
    pub last: Option<String>,
    pub last_at: String,
}

/// A tool call without a result yet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolProgress {
    pub what: String,
    pub since: String,
}

impl ToolProgress {
    /// One line about a call: the tool, and what it works on when that is obvious.
    pub fn line(tool: &str, input: &serde_json::Value) -> String {
        let about = ["command", "path", "file_path"]
            .iter()
            .find_map(|key| input[*key].as_str());
        let line = about.map_or(tool.to_owned(), |about| format!("{tool}: {about}"));
        (line.chars().take(200).collect::<String>()).replace(char::is_control, " ")
    }
}

/// Where a queued input stands. Everything after `dispatched` is read from recorded evidence.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct QueueEntry {
    pub queue_item_id: crate::id::QueueItemId,
    pub session_id: crate::id::SessionId,
    pub position: i64,
    pub status: crate::schema::QueueItemStatus,
    /// The harness and model it was queued for.
    pub choice: Option<Choice>,
    /// Only while the input can still be recalled.
    pub content: Option<String>,
    /// The files that go with it, while it waits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    pub pass_env: Vec<String>,
    pub input_event_id: Option<EventId>,
    pub physical_session_id: Option<PhysicalSessionId>,
    /// Whether the harness acknowledged the input. `false` means there is no evidence of it.
    pub confirmed: bool,
    /// How its turn ended; `None` until it is settled.
    pub outcome: Option<crate::event::Outcome>,
    pub reason: Option<String>,
    /// Its outcome is unknown and nobody has checked it. Nothing after it is sent.
    pub needs_review: bool,
    pub urgency: crate::schema::QueueItemUrgency,
    pub target_task_id: Option<crate::id::WorkItemId>,
    /// For guidance that was sent: the strongest evidence there is.
    pub steer: Option<SteerState>,
    /// The first thing the agent did after it read the guidance. Not a claim that it obeyed.
    pub next: Option<String>,
    /// For a specialist: the projects that its turn may know of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects: Within,
}

/// The projects that a context may hold. `None` is no limit, and an empty list is no project.
pub type Within = Option<Vec<Held>>;

/// How much of a project a context may hold: all that a Bot may know there, or just what was handed in
/// for a Goal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub enum Held {
    All(crate::id::ProjectId),
    HandedIn(crate::id::ProjectId),
}

impl Held {
    const HANDED_IN: &str = "handed_in:";

    pub fn project(self) -> crate::id::ProjectId {
        match self {
            Self::All(id) | Self::HandedIn(id) => id,
        }
    }
}

impl From<crate::id::ProjectId> for Held {
    fn from(id: crate::id::ProjectId) -> Self {
        Self::All(id)
    }
}

impl From<Held> for String {
    fn from(held: Held) -> Self {
        match held {
            Held::All(id) => id.to_string(),
            Held::HandedIn(id) => format!("{}{id}", Held::HANDED_IN),
        }
    }
}

impl TryFrom<String> for Held {
    type Error = <crate::id::ProjectId as std::str::FromStr>::Err;

    fn try_from(text: String) -> std::result::Result<Self, Self::Error> {
        Ok(match text.strip_prefix(Self::HANDED_IN) {
            Some(id) => Self::HandedIn(id.parse()?),
            None => Self::All(text.parse()?),
        })
    }
}

/// What a person says a message to a specialist is about.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum About {
    /// Nothing, so it goes on with what they last talked about.
    #[default]
    Same,
    /// Nothing either, but the words name these.
    Named(Vec<crate::id::ProjectId>),
    /// No project.
    Nothing,
    Project(crate::id::ProjectId),
    /// All projects of a Goal that the Bot leads.
    Goal(crate::id::WorkItemId),
    /// What that turn was about, because it asked for this.
    Turn(PhysicalSessionId),
}

pub trait ScopeStore {
    /// Queue what a person says to a Bot, and what it is about.
    async fn enqueue_about(&self, input: &QueueInput, about: &About) -> StoreResult<QueueEntry>;
    /// The projects that the Bot would know of if it was asked `about` that now.
    async fn talks_about(&self, bot: AgentId, about: About) -> StoreResult<Within>;
    /// The projects that this turn of a Bot knows of. Refused if one of `named`, as IDs of anything,
    /// is of another.
    async fn within(&self, turn: PhysicalSessionId, named: Vec<String>) -> StoreResult<Within>;
    /// The work of these that such a context may hold.
    async fn work_within(&self, within: Within, work: Vec<String>) -> StoreResult<Vec<String>>;
    /// The events of these that were in such a context.
    async fn said_within(&self, within: Within, events: Vec<EventId>) -> StoreResult<Vec<EventId>>;
    /// The Bot's running turn, if it knows of a project that the Bot does not work in any more.
    async fn astray(&self, bot: AgentId) -> StoreResult<Option<PhysicalSessionId>>;
    /// The Bot goes on with one project of a Goal, in a turn that knows of no other.
    async fn go_to_project(
        &self,
        turn: PhysicalSessionId,
        goal: crate::id::WorkItemId,
        project: crate::id::ProjectId,
    ) -> StoreResult<()>;
    /// Ask the owner whether the Bot may note this for all of its projects.
    async fn wish_for_all(&self, turn: PhysicalSessionId, note: &str) -> StoreResult<()>;
}

/// A file that is to go with a message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Attach {
    /// One handed over for it.
    Upload { upload: crate::id::UploadId },
    /// The `n`th one of an earlier message, from 0.
    Earlier {
        event: EventId,
        #[serde(default)]
        n: usize,
    },
}

/// A file that goes with a message, as history keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename = "attachment")]
pub struct Attachment {
    pub name: String,
    /// `text/plain`, or the image format that Sei wrote.
    pub media_type: String,
    pub bytes: i64,
    /// `None` once the message it was taken from was purged.
    pub blob_sha256: Option<String>,
    /// The earlier message it was taken from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<EventId>,
}

pub trait AttachmentStore {
    /// Note a stored file as handed over by `device`, or at the Space's own machine.
    async fn keep_upload(
        &self,
        device: Option<crate::id::DeviceId>,
        name: &str,
        media_type: &str,
        bytes: i64,
        blob_sha256: &str,
    ) -> StoreResult<crate::id::UploadId>;
    /// The files of the message that this event is.
    async fn attached(&self, event: EventId) -> StoreResult<Vec<Attachment>>;
}

/// Inputs waiting for their turn. Each opens its own turn, in order.
pub trait QueueStore {
    /// Accept an input and its receipt in one transaction. The same key returns the same item.
    /// It starts paused while the queue is paused or an earlier input needs a review.
    async fn enqueue(&self, input: &QueueInput) -> StoreResult<QueueEntry>;
    /// Accept an input that only says that the calls of `set` have their answers. Not if these went
    /// to the agent already, or go with a turn that runs or an input that waits. Gives the input
    /// that they go with, if there is one.
    async fn enqueue_answers(
        &self,
        set: crate::id::EffectId,
        input: &QueueInput,
    ) -> StoreResult<Option<crate::id::QueueItemId>>;
    /// Inputs that are waiting, running or need a review, in order.
    async fn queue(&self, session: AgentId) -> StoreResult<Vec<QueueEntry>>;
    async fn queue_item(&self, item: crate::id::QueueItemId) -> StoreResult<QueueEntry>;
    /// The input that was sent with this key.
    async fn queued_as(&self, key: &str) -> StoreResult<Option<crate::id::QueueItemId>>;
    /// Withdraw an input that was not dispatched. A dispatched one is returned as it is.
    async fn recall(&self, item: crate::id::QueueItemId) -> StoreResult<QueueEntry>;
    /// Put a waiting input directly before another one, or last.
    async fn reorder(
        &self,
        item: crate::id::QueueItemId,
        before: Option<crate::id::QueueItemId>,
    ) -> StoreResult<QueueEntry>;
    /// Let the paused inputs wait for their turn again. Refused while one needs a review.
    async fn resume_queue(&self, session: AgentId) -> StoreResult<Vec<QueueEntry>>;
    /// Record that the user checked what became of an input whose outcome is unknown. It says
    /// nothing about the outcome and never sends the input again.
    async fn review(&self, item: crate::id::QueueItemId) -> StoreResult<QueueEntry>;
    /// Keep the waiting inputs from being sent until the queue is resumed.
    /// With `turn`, only while that one runs. Returns the turn that does.
    async fn pause_queue(
        &self,
        session: AgentId,
        turn: Option<PhysicalSessionId>,
    ) -> StoreResult<Option<PhysicalSessionId>>;
    /// Check the origin's current rights, then commit the input, its dispatch intent and a new
    /// vendor session together. `None` when it is not the first waiting input or nothing may
    /// be sent now. An input whose origin lost its rights is paused instead.
    async fn dispatch(
        &self,
        item: crate::id::QueueItemId,
    ) -> StoreResult<Option<(DelegatedSession, String)>>;
    /// Sessions with an input waiting.
    async fn waiting(&self) -> StoreResult<Vec<AgentId>>;
    /// Make an input that still waits guidance for the running turn, and for `turn` only when
    /// it is given. It stays the same item: its ID, text, sender and place do not change.
    async fn steer(
        &self,
        item: crate::id::QueueItemId,
        turn: Option<crate::id::PhysicalSessionId>,
    ) -> StoreResult<QueueEntry>;
    /// Send guidance that never reached its turn as an ordinary input after all.
    async fn send_draft(&self, item: crate::id::QueueItemId) -> StoreResult<QueueEntry>;
    /// Commit the next guidance for exactly this running turn and hand it out once. `None`
    /// when there is none or it must wait, such as behind an open approval.
    async fn take_steer(&self, turn: &DelegatedSession) -> StoreResult<Option<Steer>>;
    /// Record what became of guidance handed out for this turn. Returns where the stream ends.
    async fn note_steer(
        &self,
        turn: &DelegatedSession,
        item: crate::id::QueueItemId,
        state: SteerState,
        reason: String,
    ) -> StoreResult<i64>;
    /// What the Session's running turn is doing; `None` when no turn runs.
    async fn progress(&self, session: AgentId) -> StoreResult<Option<TurnProgress>>;
}

/// What a machine that runs Sessions says about itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFacts {
    pub version: String,
    pub os: String,
    pub arch: String,
    pub cpus: u32,
    pub ram_bytes: u64,
    /// Where its copies go.
    pub free_bytes: u64,
    /// The harnesses it can run, and where each one is there.
    pub harnesses: std::collections::BTreeMap<String, String>,
    /// How many turns it takes at once.
    pub turns: u32,
    /// How many graphics cards those can use.
    #[serde(default)]
    pub gpus: u32,
    /// For how long it may be away before its work goes on elsewhere.
    #[serde(default)]
    pub window_secs: u32,
    /// Why it gets no work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// The digest of its `sei`, and which version of what it says to a Space.
    #[serde(default)]
    pub build: Option<String>,
    #[serde(default)]
    pub protocol: u32,
    #[serde(default)]
    pub updates: HostUpdates,
}

/// What a machine lets the Space do about the version of Sei that it has.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostUpdates {
    /// Somebody there agreed that it takes the versions of this Space.
    pub allowed: bool,
    /// Why it takes none all the same.
    pub why: Option<String>,
    /// Why it does not have the last one that it was to have.
    pub went_back: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostView {
    pub host_id: Option<crate::id::HostId>,
    pub name: String,
    pub device_id: Option<crate::id::DeviceId>,
    /// The machine of the Space itself.
    pub here: bool,
    pub online: bool,
    pub drained_at: Option<String>,
    pub last_seen_at: Option<String>,
    pub facts: Option<HostFacts>,
    /// Workspaces that are on it, and turns that run there now.
    pub workspaces: u32,
    pub running: u32,
}

/// A workspace that a machine has or had a copy of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCopy {
    pub workspace_id: crate::id::WorkspaceId,
    /// Of the checkout in the Space.
    pub root_path: String,
    pub needed: bool,
    /// Who works in it, the last one first.
    pub sessions: Vec<AgentId>,
}

/// The machines that run Sessions.
pub trait HostStore {
    async fn hosts(&self) -> StoreResult<Vec<HostView>>;
    async fn host_named(&self, name: &str) -> StoreResult<crate::id::HostId>;
    /// Note how much is free there. `true` when it can take work again since.
    async fn host_room(&self, host: crate::id::HostId, free_bytes: u64) -> StoreResult<bool>;
    /// The machine that connects as `device` is there and says this of itself.
    async fn host_up(
        &self,
        device: crate::id::DeviceId,
        facts: &HostFacts,
    ) -> StoreResult<crate::id::HostId>;
    /// It is not connected any more. Without one, none is.
    async fn host_down(&self, host: Option<crate::id::HostId>) -> StoreResult<()>;
    /// Whether it gets no more work. What it has stays until its next turn.
    async fn drain(&self, host: crate::id::HostId, on: bool) -> StoreResult<()>;
    async fn forget_host(&self, host: crate::id::HostId) -> StoreResult<()>;
    /// The other machine that a turn runs on, if it is one.
    async fn elsewhere(
        &self,
        turn: crate::id::PhysicalSessionId,
    ) -> StoreResult<Option<crate::id::HostId>>;
    /// The checkouts that are on it by what the Space knows, and those at `roots`, needed there or
    /// not.
    async fn copies(
        &self,
        host: crate::id::HostId,
        roots: Vec<String>,
    ) -> StoreResult<Vec<HostCopy>>;
    /// Returns where it was.
    async fn put_on(
        &self,
        workspace: crate::id::WorkspaceId,
        host: crate::id::HostId,
    ) -> StoreResult<crate::id::HostId>;
    /// Have a Session at rest work in `workspace` of its project from now on, on `host`.
    async fn move_session(
        &self,
        session: AgentId,
        workspace: crate::id::WorkspaceId,
        host: crate::id::HostId,
    ) -> StoreResult<()>;
    /// Say something in the Session's history that Sei itself did.
    async fn note(&self, session: AgentId, note: &str) -> StoreResult<()>;
}

/// Devices that may reach this Space from elsewhere. Each acts for its Owner, within its grants.
pub trait DeviceStore {
    async fn devices(&self) -> StoreResult<Vec<crate::schema::PairedDevice>>;
    /// Also finds a revoked one: a key that was revoked is never let in again.
    async fn device_by_key(
        &self,
        endpoint_id: &str,
    ) -> StoreResult<Option<crate::schema::PairedDevice>>;
    async fn space_id(&self) -> StoreResult<crate::id::SpaceId>;
    /// Refuses grants on something that does not exist, or that `by` cannot give.
    async fn check_grants(
        &self,
        grants: Vec<crate::schema::DeviceGrant>,
        by: Option<crate::id::DeviceId>,
    ) -> StoreResult<()>;
    /// What the device was given, and then each one before it that its access comes from: it may
    /// do what all of them may. `None` if any of them was revoked.
    async fn access(
        &self,
        id: crate::id::DeviceId,
    ) -> StoreResult<Option<Vec<Vec<crate::schema::DeviceGrant>>>>;
    /// Give a device other access from now on. `by` can take some away, and can only add to what
    /// it gave itself.
    async fn set_access(
        &self,
        id: crate::id::DeviceId,
        grants: Vec<crate::schema::DeviceGrant>,
        by: Option<crate::id::DeviceId>,
    ) -> StoreResult<()>;
    async fn pair_device(&self, device: crate::schema::PairedDevice) -> StoreResult<()>;
    /// Let a device that was paired before keys changed go on under its new one, with all that it
    /// had and set up. Conflicts for any other device, and for one of another kind.
    async fn replace_device(
        &self,
        id: crate::id::DeviceId,
        kind: crate::schema::DeviceKind,
        endpoint_id: &str,
    ) -> StoreResult<()>;
    /// Revoke one device, with all that have their access from it, and pause what they sent that
    /// still waits. Conflicts when it has no
    /// access any more.
    async fn revoke_device(
        &self,
        id: crate::id::DeviceId,
        reason: crate::schema::RevocationReason,
    ) -> StoreResult<()>;
    /// It connected just now. How is asked of the connection itself, since that changes.
    async fn saw_device(&self, id: crate::id::DeviceId) -> StoreResult<()>;
    /// Which of `agents` the device may read now.
    async fn readable(
        &self,
        device: crate::id::DeviceId,
        agents: Vec<AgentId>,
    ) -> StoreResult<Vec<AgentId>>;
}

/// Where a phone stands with the push gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PushState {
    /// The phone has not given back what was sent to it.
    Pending,
    Active,
    /// It is over, and the gateway has to be told.
    Retired,
}

/// A phone that agreed to get notices, or did.
#[derive(Clone, Debug)]
pub struct PushRegistration {
    /// What the gateway calls it.
    pub id: String,
    pub device_id: crate::id::DeviceId,
    pub provider: crate::push::Provider,
    pub gateway: String,
    pub space_key: String,
    pub salt: String,
    pub push_key: String,
    pub state: PushState,
    /// What it was told of already.
    pub told: Option<Value>,
    pub since: String,
    pub age_seconds: i64,
}

pub trait PushStore {
    async fn push_registrations(&self) -> StoreResult<Vec<PushRegistration>>;
    /// It takes the place of what the device had. A device without access gets none.
    async fn push_begin(&self, new: PushRegistration) -> StoreResult<()>;
    /// The number of the next request for it, if it still is in that state.
    async fn push_next(&self, id: &str, of: PushState) -> StoreResult<Option<i64>>;
    /// Whether it counts from now on.
    async fn push_confirmed(&self, id: &str) -> StoreResult<bool>;
    async fn push_told(&self, id: &str, told: &Value) -> StoreResult<()>;
    /// Whether the device had one.
    async fn push_retire(&self, device: crate::id::DeviceId) -> StoreResult<bool>;
    /// The gateway does not know it any more either.
    async fn push_forget(&self, id: &str) -> StoreResult<()>;
}

/// How far the run of a Task knows what is noted about its project now.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GivenTo {
    pub task: crate::id::WorkItemId,
    /// `waiting` until its agent is told what is new, `told` while it takes the turn that it was told
    /// in, and `answered` once it ended that one.
    pub state: String,
    /// The notes that it does not have.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<i64>,
}

/// What whoever works in a project is told of it.
pub trait BriefStore {
    /// For this running turn. `None` if it is of no project.
    async fn brief(&self, turn: PhysicalSessionId) -> StoreResult<Option<crate::memory::Brief>>;
    /// The agent of this running turn asks for it, and goes by it from then on.
    async fn look_at_brief(&self, turn: PhysicalSessionId) -> StoreResult<crate::memory::Brief>;
    async fn project_context(&self, id: crate::id::ProjectId) -> StoreResult<ProjectContext>;
}

/// What there is to know about a project, for its owner.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProjectContext {
    pub instructions: Option<String>,
    /// What counts now, with what it came of.
    pub notes: Vec<crate::memory::Note>,
    /// What counted before, and why it does not any more.
    pub earlier: Vec<crate::memory::Note>,
    pub given_to: Vec<GivenTo>,
}

/// The files that the user keeps with a project.
pub trait LibraryStore {
    /// All of them with all their versions, the newest first, also what is left of those that went.
    async fn library(
        &self,
        project: crate::id::ProjectId,
    ) -> StoreResult<Vec<crate::library::LibraryFile>>;
    /// The version that `file` names, if it is kept.
    async fn library_file(
        &self,
        project: crate::id::ProjectId,
        file: &str,
    ) -> StoreResult<Option<crate::library::LibraryFile>>;
    /// Keep a new version, whose bytes are stored already. The same once more is the same version.
    async fn add_to_library(
        &self,
        caller: &StoreCaller,
        project: crate::id::ProjectId,
        path: (&str, Option<&str>),
        content: (&str, i64),
    ) -> StoreResult<crate::library::LibraryFile>;
    /// Take out one version, or all of them. What works from it waits until another is chosen.
    async fn remove_from_library(
        &self,
        caller: &StoreCaller,
        project: crate::id::ProjectId,
        file: &str,
    ) -> StoreResult<()>;
    /// What the agent of this running turn may open.
    async fn library_of_turn(
        &self,
        turn: PhysicalSessionId,
        project: Option<crate::id::ProjectId>,
    ) -> StoreResult<Vec<crate::library::LibraryFile>>;
    /// It opens this version.
    async fn open_from_library(
        &self,
        turn: PhysicalSessionId,
        project: Option<crate::id::ProjectId>,
        file: &str,
    ) -> StoreResult<crate::library::LibraryFile>;
}

/// More repositories for work that is under way.
pub trait ReachStore {
    /// What the work of this turn has. Refused if it can get nothing beside that.
    async fn reach(&self, turn: PhysicalSessionId) -> StoreResult<Reach>;
    /// Note the copy `new` of a repository of the project. `own` is what the work has, if that is
    /// not kept yet. The run goes on with it after this turn.
    async fn add_copy(&self, turn: PhysicalSessionId, own: Value, new: Value) -> StoreResult<()>;
    /// Whether the user said in this run that exactly this may be added.
    async fn repository_agreed(&self, turn: PhysicalSessionId, sha256: &str) -> StoreResult<bool>;
    /// Ask them once this turn has ended.
    async fn ask_repository(&self, turn: PhysicalSessionId, asked: Asked) -> StoreResult<()>;
}

/// Workspaces and the checkouts they use.
pub trait WorkspaceStore {
    /// The workspace an earlier call with this key created, if any. Different parameters
    /// under the same key conflict.
    async fn workspace_replay(
        &self,
        caller: &StoreCaller,
        request: &WorkspaceCreate,
    ) -> StoreResult<Option<WorkspaceView>>;
    async fn create_workspace(
        &self,
        caller: &StoreCaller,
        request: &WorkspaceCreate,
    ) -> StoreResult<WorkspaceView>;
    async fn workspace(&self, id: crate::id::WorkspaceId) -> StoreResult<WorkspaceView>;
    async fn settle_workspace(&self, id: crate::id::WorkspaceId) -> StoreResult<WorkspaceView>;
    /// Archive the record. Disk cleanup is a separate, later step. Archiving again is a no-op.
    async fn archive_workspace(
        &self,
        caller: &StoreCaller,
        id: crate::id::WorkspaceId,
    ) -> StoreResult<WorkspaceView>;
    async fn mark_checkout_cleaned(&self, id: crate::id::CheckoutId) -> StoreResult<()>;
    /// The path of every checkout Sei ever recorded as its own, cleaned ones included.
    async fn managed_checkouts(&self) -> StoreResult<Vec<String>>;
    /// Note what is open in a workspace that is not archived. Gives when that was.
    async fn add_surface(&self, surface: &crate::schema::WorkspaceSurface) -> StoreResult<String>;
    async fn surfaces(&self) -> StoreResult<Vec<crate::schema::WorkspaceSurface>>;
    async fn remove_surface(&self, id: crate::id::WorkspaceSurfaceId) -> StoreResult<()>;
}

/// Optional daily Markdown copy of a Bot's diary.
pub trait MirrorStore {
    /// Rebuild one calendar day in the user's IANA time zone, such as `Europe/Paris`.
    async fn write_mirror_day(
        &self,
        agent: AgentId,
        date: &str,
        time_zone: &str,
    ) -> StoreResult<()>;
    /// Bring every enabled mirror up to date. Returns the Bots whose mirror could not be
    /// written; they are tried again on the next call.
    async fn catch_up_mirrors(
        &self,
        time_zone: &str,
    ) -> StoreResult<Vec<(AgentId, crate::error::SeiError)>>;
}

/// A workspace snapshot to record. `refs_json` is the disk side's description of it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewCheckpoint {
    pub id: crate::id::CheckpointId,
    pub workspace_id: crate::id::WorkspaceId,
    pub agent_id: AgentId,
    pub turn_id: Option<String>,
    pub kind: crate::schema::CheckpointKind,
    pub refs_json: Value,
}

/// Where to go back to in a Session's history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutPoint {
    /// Everything up to this position stays. It must end a step that was stored whole; 0 keeps
    /// nothing.
    At(i64),
    /// Where the Session was before its last rewind.
    Undo,
    /// The end of what is stored now, which a fork can start from.
    Latest,
}

/// A message of the user's that a rewind takes off the path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftMessage {
    pub seq: i64,
    pub text: String,
    /// The files that went with it. They can go with another message, by this event.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<EventId>,
}

/// What going back to a point would do. Looking changes nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    pub session_id: crate::id::SessionId,
    pub at_seq: i64,
    /// With `last_seq`, what the caller looked at. A change of either needs another look.
    pub path_version: i64,
    pub last_seq: i64,
    pub messages: Vec<LeftMessage>,
    pub tool_calls: u64,
    /// Tools that had started at that point and had no result yet.
    pub open_tools: Vec<String>,
    /// The code as it was at that point, if a snapshot holds exactly that.
    pub checkpoint_id: Option<crate::id::CheckpointId>,
    /// Why only a fork can start there.
    pub fork_only: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SessionFork {
    pub idempotency_key: String,
    pub session_id: crate::id::SessionId,
    pub at_seq: i64,
    /// Where the new Session works. `None` shares the source's workspace.
    pub workspace_id: Option<crate::id::WorkspaceId>,
    /// How its code was restored, when it was.
    pub code: Option<Value>,
    /// Whether the code was asked for, which is part of what the key names.
    pub with_code: bool,
    /// Tools the source is running now. History holds a call only once it has its result.
    pub running: Vec<String>,
}

impl SessionFork {
    /// What a retry must repeat. How the code came back is a result, not part of the request.
    pub fn identity(&self) -> Value {
        serde_json::json!({ "session_id": self.session_id.agent(), "at_seq": self.at_seq, "code": self.with_code })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forked {
    pub session_id: crate::id::SessionId,
    pub source_session_id: crate::id::SessionId,
    pub workspace_id: crate::id::WorkspaceId,
    pub operation_id: EventId,
    pub at_seq: i64,
    pub open_tools: Vec<String>,
    pub code: Option<Value>,
}

#[derive(Clone, Debug)]
pub struct SessionRewind {
    pub idempotency_key: String,
    pub session_id: crate::id::SessionId,
    pub point: CutPoint,
    pub path_version: i64,
    pub last_seq: i64,
    pub chat: bool,
    /// How the code was restored, when it was.
    pub code: Option<Value>,
    pub with_code: bool,
}

impl SessionRewind {
    pub fn identity(&self) -> Value {
        serde_json::json!({ "session_id": self.session_id.agent(), "point": self.point, "chat": self.chat,
            "code": self.with_code })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rewound {
    pub session_id: crate::id::SessionId,
    /// `None` when only the code went back.
    pub operation_id: Option<EventId>,
    pub at_seq: i64,
    /// The user's messages that left, oldest first, to send again if they want to.
    pub messages: Vec<LeftMessage>,
    pub open_tools: Vec<String>,
    pub code: Option<Value>,
}

/// One operation on a Session's history or code, whether or not its path is shown now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationRecord {
    pub id: EventId,
    pub seq: i64,
    pub session_id: crate::id::SessionId,
    pub occurred_at: String,
    pub operation: Value,
}

/// Ask that the model go on without anything it was given so far.
#[derive(Clone, Debug, Serialize)]
pub struct ContextReset {
    #[serde(skip)]
    pub idempotency_key: String,
    pub agent_id: AgentId,
    /// The Task a delegated Session runs, with the attempt that ends here. `None` for a Bot.
    pub task: Option<DispatchTask>,
    /// The boundary in force so far, 0 for none, so that no reset is made from an old view.
    pub previous_seq: i64,
    /// Kept in the history for the user. It never reaches the model.
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetDone {
    pub event_id: EventId,
    /// Models are given only what comes after this.
    pub context_reset_seq: i64,
    /// The attempt that goes on.
    pub task: Option<DispatchTask>,
}

/// Forking a Session, taking it back to an earlier point, and starting its model over. None of
/// them deletes anything.
pub trait BranchStore {
    async fn preview_cut(&self, session: AgentId, point: CutPoint) -> StoreResult<Cut>;
    /// What this key's fork made, if it was already done.
    async fn forked(
        &self,
        caller: &StoreCaller,
        request: &SessionFork,
    ) -> StoreResult<Option<Forked>>;
    async fn rewound(
        &self,
        caller: &StoreCaller,
        request: &SessionRewind,
    ) -> StoreResult<Option<Rewound>>;
    /// A new Session of the same Coordinator that inherits the history up to the cut. The
    /// source, its turn, its queue and its Task stay as they are.
    async fn fork_session(
        &self,
        caller: &StoreCaller,
        request: &SessionFork,
    ) -> StoreResult<Forked>;
    /// Move a Session at rest to the cut. Its native sessions are never used again and what
    /// waits in its queue is paused, in the same transaction.
    async fn rewind_session(
        &self,
        caller: &StoreCaller,
        request: &SessionRewind,
    ) -> StoreResult<Rewound>;
    /// Start the model over in the same Session. Refused while a turn runs, or while it is not
    /// known what an earlier one did.
    async fn reset_context(
        &self,
        caller: &StoreCaller,
        request: &ContextReset,
    ) -> StoreResult<ResetDone>;
    /// Every fork, rewind and rollback that affected the Session, oldest first.
    async fn operations(&self, session: AgentId) -> StoreResult<Vec<OperationRecord>>;
}

/// A new Task or Goal of a project. Its text is stored as given.
#[derive(Clone, Debug, Serialize)]
pub struct WorkItemDraft {
    #[serde(skip)]
    pub idempotency_key: String,
    pub kind: crate::schema::WorkItemKind,
    pub project_id: crate::id::ProjectId,
    /// The Task or the Goal that it is a part of. What has parts never runs itself.
    pub parent_id: Option<crate::id::WorkItemId>,
    /// The Goal that it stands in, if it is no part of a Task there. Of a check: the Goal it is for.
    pub goal_id: Option<crate::id::WorkItemId>,
    pub title: String,
    pub objective: Option<String>,
    pub done_when: Option<String>,
    /// The check every run has to pass, as `session.exec` takes it.
    pub verify: Option<Value>,
    /// Tasks that have to be completed first, of any Goal and project.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<crate::id::WorkItemId>,
    /// The results of the project that it works from, each in exactly this version.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
    /// It waits to be approved, and takes no place among the Goal's open Tasks until then.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
    /// For a new Goal: a Task that stands alone, which works towards it from now on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_task: Option<crate::id::WorkItemId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<crate::policy::Budget>,
    /// Nobody has to accept what it delivers: a run that passed closes it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_review: bool,
    /// A model that had no part in the work has to say that it is done, before it can be accepted.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub independent_review: bool,
    /// Remind the person once when it is completed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub notify: bool,
    /// It delivers nothing: at its times somebody looks whether there is something to do for its
    /// Goal. The Bot in charge does, unless this names what is to be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<Vec<crate::policy::OutboundGrant>>,
    /// Of a Goal: it is never done, and goes on until a person ends it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ongoing: bool,
    /// The Task that its text is from. It has nothing else of that one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copied_from: Option<crate::id::WorkItemId>,
    #[serde(skip_serializing_if = "How::is_plain")]
    pub how: How,
    /// Something new that goes on from a Task that is done.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goes_on: Option<GoOnFrom>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GoOnFrom {
    pub task: crate::id::WorkItemId,
    /// In another Session, also if that one could go on.
    pub apart: bool,
    /// In that Session if it can, also if its model has to read all of that anew.
    pub same: bool,
}

/// Where something new goes on from what a Task did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GoesOn {
    pub from: String,
    /// Nothing if somebody outside wrote it.
    pub title: Option<String>,
    pub project_id: Option<crate::id::ProjectId>,
    pub goal_id: Option<crate::id::WorkItemId>,
    /// The Session of that Task.
    pub was_in: Option<crate::id::SessionId>,
    /// The same, if it goes on in there. Otherwise a new one is made once the work can start.
    pub session_id: Option<crate::id::SessionId>,
    /// Its workspace then.
    pub workspace_id: Option<crate::id::WorkspaceId>,
    pub lead: Option<AgentId>,
    /// Why it does not go on in that Session.
    pub because: Option<String>,
    /// That Task may have changed files that are nowhere else yet.
    pub undelivered: bool,
}

/// Work that goes on from what another Task did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LedTo {
    pub work_item_id: String,
    pub title: Option<String>,
    /// Once it runs.
    pub session_id: Option<crate::id::SessionId>,
}

/// What a Task is for, if it is not ordinary work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Way {
    /// It looks at the code of one commit, and has no shell, no network and no other tools.
    Reads,
    /// It builds and tests in a sandbox of its own, whose files are never delivered.
    Tries,
}

/// Who is to do a Task, and nobody in their place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Named {
    #[serde(flatten)]
    pub choice: Choice,
    /// The Bot whose rules it goes by, such as `@reviewer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
}

/// How a Task is carried out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct How {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub way: Option<Way>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<Named>,
    /// What the Bot that was named goes by, added to the objective.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules: Option<String>,
    /// All with this name are asked the same, and work without seeing what the others found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apart: Option<String>,
    /// It waits for these.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<crate::id::WorkItemId>,
    /// It gets what these handed in, if there is something by then.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refers: Vec<crate::id::WorkItemId>,
    /// The repositories of the project that it works in, by their names. Without any, the folder of
    /// the project.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub repositories: Vec<String>,
}

impl How {
    pub fn is_plain(&self) -> bool {
        *self == Self::default()
    }
}

/// What somebody at work on a Task wants others to do while it waits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delegation {
    pub title: String,
    pub objective: String,
    pub done_when: Option<String>,
    /// It has to run something, in a sandbox. Otherwise it only reads.
    pub tries: bool,
    /// For how long it is waited for.
    pub hours: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delegated {
    pub work_item_id: crate::id::WorkItemId,
    /// It starts once the turn has ended. Otherwise a person decides first.
    pub approved: bool,
}

/// Who had a Task done, which is not who is in charge of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DelegatedBy {
    pub work_item_id: String,
    pub session_id: crate::id::SessionId,
    /// It goes on without the result then.
    pub until: String,
    pub waits: bool,
    /// How the wait ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The permission it goes by, if no person decided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
}

/// The code that delegated work starts from.
#[derive(Clone, Debug)]
pub enum StartsFrom {
    Commit(String),
    /// What this Task had in its files when it asked.
    Work(crate::id::WorkItemId, Box<Deliverable>),
}

/// Another Task that one waits for, or would like to know from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Need {
    pub work_item_id: String,
    pub project_id: Option<String>,
    /// Nothing if somebody outside wrote it.
    pub title: Option<String>,
    /// The Task cannot do without it.
    pub needed: bool,
    /// `done`, or why there is nothing: `proposed`, `not_started`, `at_work`, `not_accepted`,
    /// `failed`, `given_up` or `rejected`.
    pub state: String,
    /// What it handed in last.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

/// What a person changes about what a Task or a Goal says. An empty text takes it away.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Wording {
    pub title: Option<String>,
    pub objective: Option<String>,
    pub done_when: Option<String>,
    /// As `WorkItemDraft` has it.
    pub verify: Option<Value>,
    pub ongoing: Option<bool>,
    /// Whether it can only be accepted once a model that had no part in it says that it is done.
    pub review: Option<bool>,
}

/// What a suggested piece of work is about. Only two that agree in all of it are the same.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subject {
    pub object: String,
    pub version: String,
    pub action: String,
}

/// Something to do that a check came upon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub title: String,
    pub objective: Option<String>,
    pub done_when: Option<String>,
    pub subject: Option<Subject>,
    /// Harm is done if nobody hears of it soon.
    pub urgent: bool,
}

/// A look of a check that the daemon takes, because others write what is read.
#[derive(Clone, Debug)]
pub struct Round {
    pub duty_id: String,
    pub check_id: crate::id::WorkItemId,
    pub project_id: crate::id::ProjectId,
    pub lead: AgentId,
    pub title: String,
    pub objective: Option<String>,
    pub read: Vec<crate::policy::OutboundGrant>,
    /// By what was read: the digest of what was there when it was last dealt with.
    pub seen: std::collections::BTreeMap<String, String>,
    /// The ID, title and state of each Task that the Goal has already.
    pub known: Vec<[String; 3]>,
    /// The Goal has no place for another suggestion.
    pub full: bool,
}

pub enum RoundEnd {
    /// Nothing, if there is nothing to do.
    Found(Vec<Finding>),
    /// It was not looked at, since nothing could be suggested.
    Full,
    Failed(String),
    /// It says nothing about the check: the quota was used up, or the machine slept meanwhile.
    NotNow(String),
}

impl From<String> for RoundEnd {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

impl From<&str> for RoundEnd {
    fn from(why: &str) -> Self {
        Self::Failed(why.into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CheckView {
    pub read: Vec<crate::policy::OutboundGrant>,
    pub last: Option<LastRound>,
    /// Until when what it suggests may start without being approved.
    pub starts_until: Option<String>,
    pub record: CheckRecord,
}

/// How the suggestions of a check fared since it says what it says now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CheckRecord {
    pub since: Option<String>,
    #[serde(flatten)]
    pub now: CheckCounts,
    /// What it said before had these, the latest first.
    pub before: Vec<CheckCounts>,
    /// It still looks, but suggests nothing, since the user turned down several in a row.
    pub quiet: bool,
    /// What it suggests was allowed to start by itself, but several of those in a row were wrong.
    pub asks_again: bool,
    /// Several in a row were good, so the user may want to let them start by themselves.
    pub offer: bool,
}

/// A suggestion that several checks came upon counts for each of them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckCounts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    pub suggested: u32,
    pub approved: u32,
    pub refused: u32,
    /// Approved, and then accepted or found good by its check.
    pub accepted: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LastRound {
    /// `looking`, `done`, `failed`, `given up`, or `unknown` if nobody saw how it ended.
    pub state: String,
    pub at: String,
    /// The Tasks that it came upon, whether they were new or not.
    pub tasks: Vec<String>,
    /// So many more were found while the Goal had no place for a suggestion.
    pub left_out: u32,
    /// What it would have suggested if it were not quiet.
    pub held: Vec<String>,
    pub failed: Option<String>,
    /// More came up meanwhile, so there is another look after this one.
    pub again: bool,
}

/// How often checks came upon the work of a Task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Noticed {
    pub times: u32,
    pub last: String,
}

/// The looks that the daemon takes for checks.
pub trait CheckStore {
    async fn rounds(&self) -> StoreResult<Vec<Round>>;
    /// Says how the look ended, once. Returns the Tasks that may start now.
    async fn round_over(
        &self,
        duty: &str,
        seen: std::collections::BTreeMap<String, String>,
        end: RoundEnd,
    ) -> StoreResult<Vec<crate::id::WorkItemId>>;
}

/// When a Task runs by itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Timing {
    /// Minutes, hours, days, months and weekdays, as in a crontab, in an IANA time zone.
    Cron {
        expr: String,
        zone: String,
    },
    Every {
        seconds: u32,
    },
    /// Once, at an RFC 3339 time.
    Once {
        at: String,
    },
    /// Soon after something happened that a channel tells of.
    Event {
        channel: String,
        /// Such as `pull_request` or `pull_request.opened`; any, if there is none.
        kinds: Vec<String>,
        /// What the event has to say, by the path of it, such as `repository.private`.
        matches: std::collections::BTreeMap<String, String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub when: Timing,
    /// What its runs are asked for, as `work_item.run_again` takes it. Where it runs and on what
    /// only counts for the first one.
    pub run: Value,
}

/// Times that passed without a run, since the last one that was for a time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Missed {
    pub count: u32,
    pub first: String,
    pub last: String,
    /// Of the last one.
    pub why: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ScheduleView {
    #[serde(flatten)]
    pub schedule: Schedule,
    pub next_run_at: Option<String>,
    pub missed: Option<Missed>,
    /// Its time has come, but there was no room for one more since then.
    pub waits_since: Option<String>,
    /// Since then it does not run by itself: the device that set it has no access any more.
    pub stopped_at: Option<String>,
}

/// A Task whose time has come.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueRun {
    pub task_id: crate::id::WorkItemId,
    pub at: String,
    pub run: Value,
}

/// What somebody decides about a Task or a Goal that exists.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkItemChange {
    /// A draft becomes an open Task, if its Goal has a place left and nothing is sealed off.
    Approve,
    /// What it delivered is accepted.
    Complete,
    /// The person knows that it is completed.
    Seen,
    Cancel,
    /// From now on it runs by itself, or not any more.
    Schedule(Option<Schedule>),
    /// It runs by itself again as it did before that was stopped.
    Resume,
    /// Of a check: look now.
    Look,
    /// Of a check: for so many days what it suggests from now on starts without being approved, or
    /// never any more.
    Allow {
        days: Option<u32>,
    },
    /// Of a Goal: for so many days its lead may begin what the Goal needs without asking, in these
    /// of the projects, on these models, and so many at once. What is not said is what the Bot has.
    AllowIn {
        days: u32,
        projects: Vec<crate::id::ProjectId>,
        on: Vec<Choice>,
        max_open: Option<u32>,
    },
    /// Of a Goal: begin nothing new for it. What was approved is still carried out.
    End,
    /// It says something else from its next run on.
    Edit(Wording),
    /// A Task is a Goal from now on: it can have Tasks and Goals of its own, and only a person completes
    /// it. All that it has stays.
    Promote,
    /// Another Bot leads it from now on, if what the person was shown still holds.
    Lead {
        to: crate::id::AgentId,
        seen: String,
        /// Parts with a Bot of their own that go along, and follow what is above them from then on.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        also: Vec<crate::id::WorkItemId>,
    },
    /// A Goal without an end that is a part of something goes on by itself, as it is.
    Alone,
    /// Do this, if what the person was shown of it still holds.
    Confirmed {
        seen: String,
        change: Box<WorkItemChange>,
    },
    Update {
        depends_on: Vec<crate::id::WorkItemId>,
        not_depends_on: Vec<crate::id::WorkItemId>,
        /// The exact versions of results that it works from as well, or instead of another version,
        /// and those that it works from no more.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        uses: Vec<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        not_uses: Vec<String>,
        /// The Task and all of its parts work towards this Goal, for good.
        goal_id: Option<crate::id::WorkItemId>,
        /// Of a Goal: how many of its Tasks may be open, and how many may wait to be approved.
        max_open: Option<u32>,
        max_drafts: Option<u32>,
        /// New limits for it. One that names none takes all of them away.
        #[serde(skip_serializing_if = "Option::is_none")]
        budget: Option<crate::policy::Budget>,
        /// Whether other work in the project may see what it finds and delivers.
        #[serde(skip_serializing_if = "Option::is_none")]
        share_results: Option<bool>,
    },
}

/// What a change brings for the work and for all that goes along with it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Moving {
    pub work: Vec<Moved>,
    /// Stands for all of this, and for what it is a part of.
    pub seen: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Moved {
    pub id: String,
    pub title: String,
    pub project_id: Option<String>,
    pub revision: i64,
    pub now: Standing,
    pub then: Standing,
}

/// What holds for work because of where it stands.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Standing {
    pub kind: String,
    pub parent_id: Option<String>,
    pub goal_id: Option<String>,
    pub bot_id: Option<String>,
    /// Other work in the project may see what it finds and delivers.
    pub shared: bool,
    /// Each that limits it, its own and those above it.
    pub budgets: std::collections::BTreeMap<String, crate::policy::Budget>,
    /// The Goals of which the user said that work like this begins without asking, or this check if
    /// that was said of it. It is for the models that were named.
    pub begins: Vec<String>,
}

/// What another Bot would take over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HandOver {
    pub from: Option<crate::id::AgentId>,
    pub to: crate::id::AgentId,
    /// What it would lead. Empty if it does already.
    pub moves: Vec<HandedOver>,
    /// What somebody named a Bot for goes on with that Bot, and so does all that is below it.
    pub stays: Vec<String>,
    /// What was approved of rules for any of it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<HandedRule>,
    /// Stands for all of this, but not for how far it is right now.
    pub seen: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HandedRule {
    pub id: crate::id::TriggerId,
    pub version: u32,
    pub name: String,
    /// Whom it wakes after that, or the Bot that it names, which still does what it says.
    pub bot_id: crate::id::AgentId,
    /// It was approved for whoever led this, so somebody has to approve it again. Otherwise its own Bot
    /// goes on with it.
    pub ends: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HandedOver {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub project_id: Option<String>,
    pub revision: i64,
    /// The Session that works on it, which goes on as it is.
    pub session_id: Option<crate::id::SessionId>,
    pub running: bool,
    /// It waits for this many answers of the user.
    pub questions: i64,
    /// It only has its Bot look at something from time to time.
    pub check: bool,
    /// So much that came back is not dealt with yet. The new Bot is told.
    pub duties: i64,
    /// What was to change something outside and is not settled: allowed and not done yet, or done
    /// with nobody knowing what came of it.
    pub actions: Vec<String>,
}

/// What is a part of a Goal that this Bot leads, but has another Bot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LedElsewhere {
    pub id: String,
    /// The Goal of the Bot that it is a part of.
    pub goal: String,
    pub kind: String,
    /// `None`: somebody outside wrote it, so only the user sees it.
    pub title: Option<String>,
    pub project_id: Option<String>,
    pub lead: Option<String>,
    pub lifecycle: String,
    /// What it and its own parts handed in at the end, if that still counts.
    pub results: Vec<PartResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PartResult {
    pub result: String,
    pub title: String,
    pub project_id: Option<String>,
    /// `None`: the Bot does not work in that project, and what this says is not shared.
    pub summary: Option<String>,
}

/// Open Tasks wait for a draft that cannot be approved, because they take the places of its Goal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MutualWait {
    /// The Goal without a place left.
    pub goal_id: Option<String>,
    /// The draft that has to go first.
    pub first: String,
    pub waiting: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GoalView {
    pub id: String,
    pub title: String,
    pub lifecycle: String,
    pub open: i64,
    pub max_open: i64,
    pub drafts: i64,
    pub max_drafts: i64,
    pub stuck: Vec<MutualWait>,
    /// How many of its Tasks were completed in the last 7 days, and what was used for all of them
    /// then, as harnesses estimate it.
    pub completed: i64,
    pub cost_microusd: Option<i64>,
    /// Some turns did not say what they cost, so more was used.
    pub without_cost: bool,
    /// What is left of its budget, and not set aside for one of its open Tasks. That much can go to
    /// another Goal.
    pub spare_microusd: Option<i64>,
    /// Suggestions of checks that nobody did anything about for two weeks.
    pub set_aside: i64,
    /// It goes on until a person ends it.
    pub ongoing: bool,
    /// It has an end, and nothing happened for it in the last 7 days.
    pub stands_still: bool,
}

/// Run a Task once, from its definition as it is now.
#[derive(Clone, Debug)]
pub struct RunRequest {
    pub idempotency_key: String,
    /// What was asked for, which a retry must repeat.
    pub request: Value,
    pub task_id: crate::id::WorkItemId,
    /// The revision the caller prepared the run for.
    pub revision: i64,
    /// Where the Task's Session is opened. Only its first run uses this.
    pub workspace_id: Option<crate::id::WorkspaceId>,
    /// `None` stays on what the Session last ran on.
    pub choice: Option<Choice>,
    /// Why the model starts over, without anything from earlier runs.
    pub fresh_context: Option<String>,
    /// Somebody checked what a turn left behind whose end nobody saw.
    pub reviewed: bool,
    /// Try this run again, as it was admitted, instead of starting another one. It is the Task's
    /// last one and failed; `revision`, `workspace_id` and `fresh_context` do not matter then.
    pub retry: Option<String>,
    /// The batch it was sent out in, which must be watched already.
    pub batch: Option<String>,
    /// The Bot that leads the Task has it run, so what becomes of it comes back to that Bot.
    pub for_lead: bool,
    /// The time of the Task's schedule that it is for.
    pub scheduled_at: Option<String>,
    /// What the daemon needs to go on with it after a restart. The store only keeps it.
    pub launch: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStarted {
    pub run_id: String,
    pub task_id: crate::id::WorkItemId,
    pub task_revision: i64,
    /// What the harness is given, made from the frozen definition. Not in the request's receipt,
    /// which is kept for good and out of a purge's reach.
    #[serde(skip)]
    pub prompt: String,
    pub session: DelegatedSession,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AttemptView {
    pub attempt_no: i64,
    pub reason: String,
    pub physical_session_id: Option<String>,
    /// The Worker it ran on, if not on the Space's own machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
}

/// What a run does after the turn that just ended.
#[derive(Clone, Debug)]
pub struct NextStep {
    pub prompt: String,
    /// See [`RunRequest::launch`].
    pub launch: Value,
    pub when: When,
}

#[derive(Clone, Debug)]
pub enum When {
    /// A new step, now.
    Now,
    /// The same step goes on at this time, and rests until then.
    At(String),
    /// The same step goes on once somebody approves all of this.
    Approved(Vec<Asked>),
}

/// What came of the last run of a Task.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunReport {
    pub said: Option<String>,
    /// The check that Sei ran itself: `command`, `status` and `exit_code`.
    pub check: Option<Value>,
    /// What a person told its Session directly since that run began, oldest first.
    pub told: Vec<String>,
    /// What it handed in so far that still counts: each result and its title, newest first.
    pub found: Vec<(String, String)>,
    /// What its Session asks the user and waits for, oldest first.
    pub asks: Vec<String>,
    pub review: Option<ReviewView>,
    /// What it waits for or would like to know from, as far as the Bot gets anything of that.
    pub needs: Vec<Need>,
    /// The results that it works from, in the same way.
    pub inputs: Vec<WorkInput>,
}

/// How much may be under way before what no person started waits.
#[derive(Clone, Copy, Debug)]
pub struct Most {
    /// Of work for a person, waiting or about to.
    pub minutes: u32,
    /// Runs of the Tasks that one Bot is in charge of.
    pub per_bot: u32,
}

/// The `tool` of an [`Asked`] that is a question to the user, answered in words.
pub const QUESTION: &str = "question";
/// What takes the place of the tool in [`Asked`] when a person is asked whether to go on after a
/// usage limit.
pub const AFTER_LIMIT: &str = "after_limit";
/// The tool with which work asks for one more repository, and the `tool` of an [`Asked`] for one
/// that the project does not have.
pub const ADD_REPOSITORY: &str = "sei_add_repository";

/// What work that asks for one more repository has so far.
#[derive(Clone, Debug)]
pub struct Reach {
    pub project_id: crate::id::ProjectId,
    pub workspace: WorkspaceView,
    /// All that the project has, first its own folder.
    pub known: Vec<Repository>,
}

/// One request of a harness that nobody could answer while its turn ran.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    /// In words, for the person who decides.
    pub what: String,
    pub tool: String,
    /// All that the harness said it would do, without the secrets known here.
    pub params: Value,
    /// Of the tool, its place and `params`. An approval holds for exactly this.
    pub sha256: String,
}

/// How far a Task and all of its parts are cancelled.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CancelProgress {
    /// How many are still open.
    pub left: u32,
    /// Those whose turn has not ended yet, with their Sessions. They stay open until it has.
    pub running: Vec<(String, AgentId)>,
}

/// What a Bot is woken for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DutyWake {
    pub duty_id: String,
    pub lead: AgentId,
    pub work_item_id: String,
    pub batch_id: String,
    /// The run that failed, or `None` when the whole batch came back.
    pub run_id: Option<String>,
}

/// What a Bot looks at beside its own conversation, since nobody waits for an answer.
#[derive(Clone, Debug)]
pub struct Beside {
    pub lead: AgentId,
    /// When it began to look.
    pub at: String,
    pub duties: Vec<Woken>,
    pub within: Within,
}

/// How such a look ended.
#[derive(Clone, Debug)]
pub enum BesideEnd {
    /// Its own conversation has to look at `needs`. All else needs nothing.
    Looked {
        needs: Vec<String>,
    },
    Failed(String),
    /// It says nothing about what was looked at: the quota was used up, or the machine slept.
    NotNow,
}

/// Something that came back to a lead, as it stands when the lead looks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Woken {
    pub work_item_id: String,
    pub title: String,
    /// Of a check: what to look for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub look_for: Option<String>,
    pub why: Option<String>,
    /// The Tasks of the batch that came back.
    pub parts: Vec<String>,
    /// What was said in the Task's Session while a person had it.
    pub since: Vec<Heard>,
    /// There was more before that.
    pub more: bool,
    /// By this the lead says that it dealt with it.
    pub duty_id: String,
    /// This turn was shown it before.
    #[serde(skip)]
    pub read: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Heard {
    pub at: String,
    pub by: String,
    pub text: String,
}

/// A Task that its lead wants to go on, because of this duty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoOn {
    pub duty_id: String,
    pub work_item_id: crate::id::WorkItemId,
}

/// Something that waits, or waited, for a person's answer.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GateView {
    pub gate_id: crate::id::GateId,
    pub status: String,
    pub title: String,
    pub work_item_id: Option<String>,
    pub session_id: Option<crate::id::SessionId>,
    /// The run that goes on, or ends, with the answer.
    pub run_id: Option<String>,
    /// What nobody followed up on in time. An approval wakes the Bot for it again.
    pub duty_id: Option<String>,
    pub requests: Vec<Asked>,
    pub created_at: String,
    pub resolved_at: Option<String>,
    pub resolution: Option<Value>,
}

#[derive(Clone, Debug, Serialize)]
pub struct GateAnswer {
    #[serde(skip)]
    pub idempotency_key: String,
    pub gate_id: crate::id::GateId,
    pub approve: bool,
    /// Given to the model with an approval, kept with a refusal.
    pub note: Option<String>,
    /// For two Goals that contradict each other: the ID of the one that counts, or `both`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
}

/// One of two Goals that want what does not go together.
#[derive(Clone, Debug, Serialize)]
pub struct ConflictSide {
    pub goal_id: crate::id::WorkItemId,
    /// Its Tasks that would act on this. Only they wait for the answer.
    pub tasks: Vec<crate::id::WorkItemId>,
    pub demand: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CardOption {
    pub id: String,
    pub label: String,
    /// Why this cannot be chosen now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// Something that waits for a person, or that one wanted to hear about.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FeedCard {
    pub card_id: String,
    /// `gate`, `review`, `failed`, `race`, `queue`, `background`, `proposal` or `done`.
    pub kind: String,
    /// An answer names the one it was given to.
    pub version: String,
    /// Work stands still until somebody answers.
    pub needs_you: bool,
    pub title: String,
    pub project_id: Option<String>,
    pub work_item_id: Option<String>,
    pub session_id: Option<crate::id::SessionId>,
    /// The Bot in charge now, which goes on with the answer.
    pub lead: Option<String>,
    pub options: Vec<CardOption>,
    pub details: Value,
    /// How many Tasks wait for it.
    pub blocks: i64,
    pub created_at: String,
}

impl FeedCard {
    /// What a device needs access to for this card. `None` is the whole Space.
    pub fn target(&self) -> Option<crate::schema::GrantTarget> {
        use crate::schema::GrantTarget::{Agent, Project};
        let about_session = matches!(
            self.kind.as_str(),
            "gate" | "queue" | "background" | "client_call"
        );
        match (&self.session_id, &self.project_id) {
            (Some(session), _) if about_session => Some(Agent(session.agent())),
            (_, Some(project)) => project.parse().ok().map(Project),
            _ => None,
        }
    }
}

impl FeedCard {
    /// It stops more than what it is about, or costs more the longer it waits.
    pub fn urgent(&self) -> bool {
        self.kind == "storage" || self.details["over_budget"] == true
    }

    /// About how long it takes to decide about it.
    // shortcut: estimates, not measured; replace them once people have answered enough cards.
    pub fn minutes(&self) -> u32 {
        match self.kind.as_str() {
            _ if !self.needs_you => 0,
            "review" => REVIEW_MINUTES,
            "race" => 15,
            "failed" => 5,
            "proposal" => 3,
            _ => 2,
        }
    }

    /// Those that failed in one project for the same reason are one thing to look at, and so are
    /// those that one workflow of an installed plugin left for the same reason. Each is still
    /// answered by itself.
    pub fn cause(&self) -> Option<[&str; 4]> {
        let detail = |name: &str| self.details[name].as_str();
        let (of, workflow) = match self.kind.as_str() {
            "failed" => (self.project_id.as_deref()?, ""),
            "workflow" => (detail("plugin_id")?, detail("workflow")?),
            _ => return None,
        };
        Some([&self.kind, of, workflow, detail("reason")?])
    }
}

/// What a Task delivered takes the longest to look at, apart from a race.
pub const REVIEW_MINUTES: u32 = 10;

/// Whether somebody is there to answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    /// At this machine.
    #[default]
    Active,
    /// There, but not to be disturbed by what can wait.
    Quiet,
    #[serde(rename = "afk")]
    Away,
}

/// Presence, and what may be used up until somebody is back.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attention {
    pub mode: Presence,
    pub since: Option<String>,
    /// By what the harnesses estimate.
    #[serde(rename = "budget_microusd")]
    pub most_microusd: Option<i64>,
    /// How many Tasks may be worked on at once before nothing more starts by itself.
    #[serde(rename = "max_workers")]
    pub most_workers: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Finished {
    pub tasks: i64,
    /// Of the last ones.
    pub names: Vec<String>,
    pub failed_runs: i64,
    pub delivered: i64,
}

/// What somebody needs to know who comes back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReturnBrief {
    pub since: String,
    /// An emergency stop is in force.
    pub stopped: bool,
    pub decisions: u64,
    /// The most pressing of them: the card and its title.
    pub blockers: Vec<(String, String)>,
    pub finished: Finished,
    pub spent_microusd: i64,
    /// Some turns did not say what they cost.
    pub without_cost: bool,
}

/// What a model would have said to a question that a person decides.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Guess {
    pub by: String,
    /// Neither, if it could not tell.
    pub approve: Option<bool>,
    /// Between 0 and 1, by its own account.
    pub confidence: f64,
}

/// A question that a model may guess the answer to.
#[derive(Clone, Debug, PartialEq)]
pub struct Guessable {
    pub gate_id: crate::id::GateId,
    pub session_id: crate::id::SessionId,
    pub task_id: crate::id::WorkItemId,
    pub task: String,
    pub requests: Value,
}

/// A guess beside what the person decided.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Compared {
    pub gate_id: String,
    pub approved: bool,
    #[serde(flatten)]
    pub guess: Guess,
}

pub trait AttentionStore {
    /// And what happened so far, while nobody is there.
    async fn attention(&self) -> StoreResult<(Attention, Option<ReturnBrief>)>;
    async fn presence(&self) -> StoreResult<Presence>;
    /// Returns what happened if somebody was away until now.
    async fn set_attention(&self, to: &Attention) -> StoreResult<Option<ReturnBrief>>;
    /// Whether a Task that no person started may start now. If not, it comes up in
    /// `due_schedules` once there is room: when what waits for a person takes less than half of
    /// `most` minutes.
    /// `run` names the `harness` and `model` it will use.
    async fn has_room(
        &self,
        task: crate::id::WorkItemId,
        most: Most,
        run: &serde_json::Value,
    ) -> StoreResult<bool>;
    /// There was room, and it did not start all the same. A person has to look at that.
    async fn not_begun(&self, task: crate::id::WorkItemId, why: &str) -> StoreResult<()>;
    /// Open questions about something on this machine that nobody guessed yet.
    async fn to_guess(&self) -> StoreResult<Vec<Guessable>>;
    /// It is only kept to be compared. The question stays as open as it was.
    async fn guessed(&self, gate: crate::id::GateId, guess: &Guess) -> StoreResult<()>;
    /// Of the questions that a person has decided since, the latest first.
    async fn guesses(&self) -> StoreResult<Vec<Compared>>;
}

/// A credential for a model, as the daemon is configured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lane {
    pub name: String,
    pub harness: String,
    /// Two with the same address send to the same place, so one can stand in for the other.
    pub url: String,
    /// Only while the harness's own login is at its limit.
    pub fallback: bool,
    /// Where it sends, and for whom.
    pub to: Destination,
}

/// What pays for a turn: a credential, or `None` for the harness's own login.
pub type Account = Option<String>;

/// Which account a turn uses, of those its project may use for this harness.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Pick {
    pub account: Account,
    /// Whether that one is not at a limit.
    pub open: bool,
}

/// What comes of a turn that ended at a limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AtLimit {
    /// When it is worth to go on, in seconds since 1970. `None` when nobody knows.
    pub until: Option<i64>,
    /// Another account can go on at once.
    pub other: bool,
}

/// One account at its limit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LimitView {
    /// `None` when it holds for all of them.
    pub model: Option<String>,
    pub hard: bool,
    pub until: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AccountView {
    pub harness: String,
    pub account: Account,
    pub fallback: bool,
    /// It is asked first.
    pub first: bool,
    pub limits: Vec<LimitView>,
    /// What the vendor said last about how much is used.
    pub windows: Vec<crate::limit::Window>,
    /// How many runs wait for it.
    pub waiting: i64,
    /// Estimated by the harness, for the last 24 hours. Nobody was billed this for a subscription.
    pub cost_microusd: Option<i64>,
    pub without_cost: bool,
}

pub trait LimitStore {
    /// Choose for this turn, and keep what pays for it with the turn.
    async fn pick_account(&self, turn: PhysicalSessionId) -> StoreResult<Pick>;
    /// Which of the harness's accounts are at a limit for this model.
    async fn at_limit(&self, harness: &str, model: &str) -> StoreResult<Vec<Account>>;
    /// A request of the running turn was refused by `credential`, or answered after another one
    /// was.
    async fn account_used(
        &self,
        session: AgentId,
        credential: &str,
        model: &str,
        refused: Option<crate::limit::Reached>,
    ) -> StoreResult<()>;
    /// What the turn said about its account at its end. `worked` when a model answered to the end.
    /// `picked` is what it began with, if that is known.
    async fn account_said(
        &self,
        turn: PhysicalSessionId,
        picked: Option<Account>,
        reached: Option<crate::limit::Reached>,
        windows: &[crate::limit::Window],
        worked: bool,
    ) -> StoreResult<AtLimit>;
    async fn accounts(&self) -> StoreResult<Vec<AccountView>>;
    /// Ask the next one of this harness first from now on. Returns which.
    async fn rotate_account(&self, harness: &str) -> StoreResult<Account>;
    /// Somebody says that this account works again.
    async fn reopen_account(&self, harness: &str, account: Account) -> StoreResult<bool>;
}

/// How a command stands that was sent with an ID.
#[derive(Clone, Debug, PartialEq)]
pub enum Begun {
    /// It was never sent before, and is noted as begun now.
    New,
    /// It was done, and this was the answer, unless that could not be kept.
    Done(Option<Value>),
    /// It is being done right now.
    Going,
    /// It was begun by a daemon that is gone, and nothing says how far it came.
    Lost,
}

/// The receipts of commands that have none of their own.
pub trait CommandStore {
    /// Note that `by` wants this done, before it is. The same ID with other content is refused.
    /// `run` stands for this start of the daemon.
    async fn begin(
        &self,
        by: &str,
        key: &str,
        method: &str,
        params: &Value,
        run: &str,
    ) -> StoreResult<Begun>;
    /// It was done, with this answer if it may be kept. `None` if it was refused, so that it can
    /// be sent again.
    async fn ended(&self, by: &str, key: &str, told: Option<Option<&Value>>) -> StoreResult<()>;
}

pub trait FeedStore {
    /// All cards there are now, or those that the device may see, the most pressing one first.
    async fn cards(&self, device: Option<crate::id::DeviceId>) -> StoreResult<Vec<FeedCard>>;
    /// Decide about the Task of a card, unless what the card asks has changed since `seen`,
    /// which is its version or the start of it. The key belongs to the device, if one asks.
    async fn answer_task(
        &self,
        device: Option<crate::id::DeviceId>,
        key: &str,
        id: crate::id::WorkItemId,
        change: &WorkItemChange,
        seen: &str,
    ) -> StoreResult<Vec<MutualWait>>;
    /// What `by` was told when it gave this very answer to a card before.
    async fn told(&self, by: &str, key: &str, answer: &Value) -> StoreResult<Option<Value>>;
    /// Keep for a day what it was told, for when that is lost on the way.
    async fn tell(&self, by: &str, key: &str, answer: &Value, told: &Value) -> StoreResult<()>;
    /// Ask which of two Goals counts, for the Bot that takes this turn.
    async fn report_conflict(
        &self,
        turn: PhysicalSessionId,
        key: &str,
        sides: &[ConflictSide; 2],
    ) -> StoreResult<crate::id::GateId>;
}

/// Work that goes back to a message, as it is now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Outcome {
    /// The message.
    pub event_id: String,
    /// The message was erased since.
    pub erased: bool,
    pub work_item_id: String,
    pub title: String,
    pub project_id: Option<String>,
    /// `suggested`, `open`, `running`, `failed`, `done` or `cancelled`.
    pub state: String,
    /// Its newest report.
    pub result: Option<HandedIn>,
    /// The message that told this conversation of it.
    pub told_in: Option<String>,
    /// The rejected version that makes wrong what was told.
    pub wrong_since: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HandedIn {
    /// With its version.
    pub result: String,
    /// `submitted`, `verified`, `doubted`, `rejected`, `erased` or `unknown`.
    pub state: String,
    pub summary: String,
}

/// What became of something since somebody saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Still {
    Same,
    Changed,
    Gone,
}

/// How work ended, told where it was asked for.
#[allow(async_fn_in_trait)]
pub trait OutcomeStore {
    /// Say what is due in the conversations that no Bot tells it in. Returns when more is.
    async fn say_outcomes(&self) -> StoreResult<Option<std::time::Duration>>;
    /// All work that goes back to a message in this conversation.
    async fn outcomes(&self, session: AgentId) -> StoreResult<Vec<Outcome>>;
    /// For each ID with the version in which somebody saw it.
    async fn still(&self, shown: Vec<(String, String)>) -> StoreResult<Vec<Still>>;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateAnswered {
    pub gate_id: crate::id::GateId,
    pub status: String,
    pub session_id: crate::id::SessionId,
    pub run: Option<RunState>,
    /// Tasks that are to be stopped now, because the other Goal counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cancelled: Vec<crate::id::WorkItemId>,
}

/// Where a run is after one of its steps ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunState {
    pub run_id: String,
    /// `None` while it goes on.
    pub outcome: Option<String>,
    /// It rests until then.
    pub wakes_at: Option<String>,
    /// It waits for this to be answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_id: Option<crate::id::GateId>,
}

/// A step that is to be carried out now.
#[derive(Clone, Debug, PartialEq)]
pub struct DueStep {
    pub session_id: crate::id::SessionId,
    pub launch: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StepView {
    pub step: String,
    pub phase: String,
    /// How often a daemon died during it since it last got further.
    pub restarts: i64,
    pub wakes_at: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RunView {
    pub run_id: String,
    pub task_revision: i64,
    /// `None` while it goes on.
    pub outcome: Option<String>,
    pub admitted_at: String,
    pub ended_at: Option<String>,
    /// The Task as it was when the run started.
    pub definition: Value,
    pub attempts: Vec<AttemptView>,
    pub steps: Vec<StepView>,
    /// What it did, or may have done, outside of this machine.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<EffectView>,
    /// The time of the schedule that it was for.
    pub scheduled_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WorkItemView {
    pub id: String,
    pub kind: String,
    pub project_id: Option<crate::id::ProjectId>,
    pub parent_id: Option<String>,
    pub goal_id: Option<String>,
    pub revision: i64,
    pub lifecycle: String,
    pub plan_status: String,
    pub depends_on: Vec<String>,
    /// Why nothing goes on with it now, if it is open.
    pub held_back: Option<String>,
    pub title: String,
    pub objective: Option<String>,
    pub done_when: Option<String>,
    pub verify: Option<Value>,
    pub workspace_id: Option<crate::id::WorkspaceId>,
    /// The Session every run of the Task uses.
    pub session_id: Option<crate::id::SessionId>,
    /// Newest first.
    pub runs: Vec<RunView>,
    pub budget: Option<BudgetView>,
    /// The Bot in charge.
    pub bot_id: Option<AgentId>,
    /// The Bot suggested it.
    pub proposed: bool,
    /// It holds what somebody wrote who is not known to be the user.
    pub outside: bool,
    pub schedule: Option<ScheduleView>,
    /// Of a check.
    pub check: Option<CheckView>,
    pub noticed: Option<Noticed>,
    /// The last one to each branch.
    pub deliveries: Vec<DeliveryView>,
    /// A Goal that goes on until a person ends it.
    pub ongoing: bool,
    pub copied_from: Option<String>,
    /// What it goes back to, first what it was made for. Nothing if nobody knows any more.
    pub origins: Vec<Origin>,
    /// The results that its next run works from.
    pub inputs: Vec<WorkInput>,
    /// Nothing for ordinary work.
    pub way: Option<Way>,
    /// Who was named to do it.
    pub worker: Option<Named>,
    /// It works without seeing what others found who are asked the same.
    pub apart: bool,
    /// Where it works, if somebody said so.
    pub repositories: Vec<Repository>,
    pub needs: Vec<Need>,
    /// What goes on from it.
    pub led_to: Vec<LedTo>,
    /// Another agent had it done.
    pub delegated: Option<DelegatedBy>,
    /// What Sei waits for on its behalf, or on that of a Goal's Tasks.
    pub waits: Vec<WaitView>,
    /// Those that its Session opened.
    pub pulls: Vec<PullView>,
    /// Of a Goal: what the user said last about beginning work in it without asking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<GoalScope>,
}

/// What may begin in a Goal, and in all that is a part of it, without asking anybody.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GoalScope {
    pub id: String,
    /// Its lead, which is let do so.
    pub bot_id: AgentId,
    /// Each project, with what may run there and where that sends what it is told.
    pub projects: std::collections::BTreeMap<String, Vec<Route>>,
    pub max_open: u32,
    pub expires_at: String,
    /// Why nothing more begins by it, if so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked_reason: Option<String>,
}

/// A pull request that a Session opened from its own branch, as far as the service told of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PullView {
    pub id: String,
    pub url: String,
    /// Such as `acme/api#42`.
    pub name: String,
    pub title: String,
    /// `open`, `draft`, `merged` or `closed`.
    pub state: String,
    pub branch: String,
    pub base: String,
    pub head: String,
    /// What the checks of the newest commit came to, if that is known: `passed` or `failed`.
    pub checks: Option<String>,
    /// It waits for its turn in the merge queue of the service.
    pub landing: bool,
    /// The files that clash with the branch it is to go into.
    pub clashes: Vec<String>,
    /// Why nobody knows whether there are any.
    pub not_compared: Option<String>,
    /// Its Session goes on by itself after failed checks, a request of the owner or a clash.
    pub follows: bool,
    /// How often it did so since the checks last passed.
    pub rounds: u32,
    /// Why its folder was not removed once it was merged.
    pub kept_folder: Option<String>,
}

/// What is to be done now about a pull request that is open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullDue {
    /// Try whether its branch still goes together with `base`.
    Compare {
        id: String,
        repo: String,
        /// The repository on this machine.
        path: String,
        branch: String,
        head: String,
        base: String,
        /// How often `base` had moved then.
        moves: u32,
    },
    /// Start its Session again.
    Start {
        id: String,
        task_id: crate::id::WorkItemId,
        key: String,
        /// What the last run was given.
        pass_env: Value,
    },
}

/// One that was merged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullOver {
    pub id: String,
    pub task_id: crate::id::WorkItemId,
    /// Nobody accepted yet what the Task delivered. Whoever merged it did.
    pub open: bool,
    /// Whose folder goes now.
    pub workspace_id: Option<crate::id::WorkspaceId>,
}

pub trait PullStore {
    async fn pulls_due(&self) -> StoreResult<Vec<PullDue>>;
    /// `files` clash between `head` and the commit `base`, none if they go together, or nobody could
    /// find out.
    async fn pull_compared(
        &self,
        id: &str,
        head: &str,
        moves: u32,
        base: &str,
        files: Result<Vec<String>, String>,
    ) -> StoreResult<()>;
    async fn pull_stuck(&self, id: &str, why: &str) -> StoreResult<()>;
    /// Whether the Task's Session goes on with its pull requests by itself.
    async fn follow_pull(&self, task: crate::id::WorkItemId, on: bool) -> StoreResult<()>;
    async fn answer_pull(&self, id: &str, seen: &str, choice: &str) -> StoreResult<()>;
    async fn pulls_over(&self) -> StoreResult<Vec<PullOver>>;
    /// Its work is closed. `kept` says why its folder stays.
    async fn pull_tidied(&self, id: &str, kept: Option<&str>) -> StoreResult<()>;
}

/// One result that a Task works from, in the version that somebody chose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WorkInput {
    pub result: String,
    pub digest: String,
    /// Nothing once it was erased.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `current`, or `doubted`, `rejected`, `removed`, `erased`, `unknown` or `not_readable`.
    pub state: String,
    /// A person said that it has to be this version.
    pub fixed: bool,
    /// The newest version of it, if there is a newer one. The Task does not work from that.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newer: Option<String>,
}

/// Something that work goes back to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Origin {
    /// `person` made it directly, `message` was said to a Bot, `work` is another Task or Goal, and
    /// `channel`, `program` and `plugin` are what came from outside.
    pub kind: String,
    /// The event, the work or the channel by its ID, and the others by their name.
    pub of: Option<String>,
    /// The conversation that the message is in. To read it takes the right to that.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<crate::id::SessionId>,
    /// The work was made for this. Otherwise it was said later, or along with it.
    pub began: bool,
    /// What of the message the Task repeats.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    /// The message was erased.
    pub erased: bool,
    /// It is the origin of this other work, which this work came of.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub through: Option<String>,
}

/// The code that the last run of a completed Task left, and what shows that it is good.
#[derive(Clone, Debug)]
pub struct Deliverable {
    pub title: String,
    /// The folder of the project.
    pub project: (crate::id::ProjectId, String),
    /// Where the work was done.
    pub checkout: String,
    /// The copy of each repository that is there, if they are others than that of the project.
    pub repositories: Option<Value>,
    pub snapshot: crate::id::CheckpointId,
    /// The check that the Task has now. Without one, the user looked at it and accepted it.
    pub check: Option<String>,
    /// This exact code passed that check, or there is none.
    pub checked: bool,
    /// How it passed that check, if it has one.
    pub passed: Option<Passed>,
}

/// Where a check ran. The same tools under other versions on the same machine look the same.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
    pub system: String,
    pub release: String,
    pub machine: String,
    /// What the computer calls itself.
    pub name: String,
    /// The other machine it was, as this Space knows it. Its Worker does not say so itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<crate::id::HostId>,
}

impl std::fmt::Display for Environment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            system,
            release,
            machine,
            name,
            ..
        } = self;
        write!(f, "{name} ({system} {release}, {machine})")
    }
}

/// Exactly what passed a check, and where.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Passed {
    pub snapshot: crate::id::CheckpointId,
    /// The digest of the command.
    pub check: String,
    /// `None` if nobody kept it.
    pub environment: Option<Environment>,
}

/// To move the line of a branch from exactly `old` to `new`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryIntent {
    pub operation_id: String,
    pub task_id: crate::id::WorkItemId,
    /// In another repository than the project's own, its name comes first, as in `web:main`.
    pub line: String,
    /// The path of that one.
    pub repository: Option<String>,
    pub old: Option<String>,
    /// `None` if it came to no such commit.
    pub new: Option<String>,
    pub snapshot: crate::id::CheckpointId,
    /// Its check was not run again, since these exact files passed it before.
    pub unchecked: bool,
    /// How they did, if that counts here or the user can say that it does.
    pub passed: Option<Passed>,
    /// The user said that it counts.
    pub released: bool,
    /// The card that this began at, and the version of it that they saw. Nothing comes of it once
    /// that is not there any more.
    pub by_card: Option<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DeliveryView {
    pub operation_id: String,
    pub task_id: String,
    pub line: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// `sending`, `sent`, `failed`, `unknown`, or `dropped` once the user has seen that.
    pub state: String,
    pub old: Option<String>,
    pub commit: Option<String>,
    pub reason: Option<String>,
    /// It failed its check here, and exactly this passed the same one somewhere else.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elsewhere: Option<Passed>,
    pub at: String,
}

/// What was delivered to the lines of a project. One that is under way holds up the others to the
/// same line, until it is known what became of it.
pub trait DeliveryStore {
    /// Refused if the Task has nothing that may be delivered now.
    async fn deliverable(&self, task: crate::id::WorkItemId) -> StoreResult<Deliverable>;
    async fn delivery(&self, operation_id: &str) -> StoreResult<Option<DeliveryView>>;
    /// Asked for right before the line is moved. All of [`Self::deliverable`] has to hold still.
    async fn begin_delivery(&self, intent: &DeliveryIntent) -> StoreResult<()>;
    /// Nothing was moved, and `why`.
    async fn delivery_failed(&self, intent: &DeliveryIntent, why: &str) -> StoreResult<()>;
    async fn delivery_is(&self, operation_id: &str, fact: EffectFact) -> StoreResult<DeliveryView>;
    /// Those that nobody knows the end of, with the project of each.
    async fn deliveries_left(&self) -> StoreResult<Vec<(crate::id::ProjectId, DeliveryView)>>;
    /// The user has looked at a card about one. What nobody knew counts as over with that.
    async fn delivery_seen(&self, card: &str, version: &str) -> StoreResult<()>;
    /// The user's own folder at this path, if Sessions worked there.
    async fn checkout_at(&self, root: &str) -> StoreResult<Option<crate::id::CheckoutId>>;
}

/// The same Task given to several, from the same start and by the same check.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RaceStart {
    /// The commit that each of them starts from.
    pub start: String,
    /// Changed files of the project's folder that are not in it, and those that were put in.
    pub left_out: Vec<String>,
    pub included: Vec<String>,
    /// The check fails now, and that it passes is what the Task is about.
    pub fails_now: bool,
    /// Pick by itself if one passed and all others clearly did not.
    pub auto_pick: bool,
    pub sandbox: bool,
    /// How many repairs each of them may need.
    pub repairs: u64,
    /// The check as it was frozen at the start.
    pub check: Option<Value>,
    pub candidates: Vec<Choice>,
}

/// What a candidate starts from, and what it may still do.
#[derive(Clone, Debug)]
pub struct Seat {
    pub race: crate::id::WorkItemId,
    pub start: String,
    pub sandbox: bool,
    /// It has to find its way without the others, since nobody picked one yet.
    pub alone: bool,
    pub choice: Choice,
    pub check: Option<Value>,
    pub repairs: u64,
}

/// One time that the check of a race ran apart from the work it is about.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Trial {
    /// `passed`, `failed`, `timed_out` or `unverified`.
    pub status: String,
    pub reason: String,
    pub output: String,
    pub duration_ms: u64,
}

/// What a candidate left, and how the check at the start judges exactly that.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Judged {
    /// The same for two that left the same files.
    pub tree: String,
    pub files: usize,
    pub insertions: u64,
    pub deletions: u64,
    /// Files of the check that it changed. They were put back before the check ran.
    pub changed: Vec<String>,
    /// Tests that it added, and how the check ends together with them.
    pub added: Vec<String>,
    pub with_added: Option<String>,
    pub trials: Vec<Trial>,
}

/// What a race still has to know.
#[derive(Clone, Debug, PartialEq)]
pub enum RaceNeeds {
    /// Whether the check passes at the start.
    Start,
    Candidate {
        task: crate::id::WorkItemId,
        snapshot: crate::id::CheckpointId,
        /// Where the work was done.
        checkout: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CandidateView {
    pub task_id: String,
    pub harness: String,
    pub model: Option<String>,
    pub session_id: Option<crate::id::SessionId>,
    pub workspace_id: Option<crate::id::WorkspaceId>,
    /// `waiting`, `running`, `checking`, `not_started`, `cancelled`, `passed`, `failed`,
    /// `failed_at_start`, `changed_check`, `conflict`, `timed_out`, `unverified` or `unchecked`.
    pub verdict: String,
    pub reason: Option<String>,
    pub snapshot: Option<String>,
    pub judged: Option<Judged>,
    pub repairs: u64,
    pub attempts: i64,
    pub duration_ms: i64,
    pub cost_microusd: i64,
    /// Some of it did not say what it cost.
    pub without_cost: bool,
    pub tokens: i64,
    /// `asked`, `stopped` or `held` by a person, once the others were to stop.
    pub stopping: Option<String>,
    /// What a model said about exactly this that had no part in it.
    pub review: Option<Review>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RaceView {
    /// A candidate also needs a review.
    pub review: bool,
    pub task_id: String,
    pub title: String,
    pub project_id: Option<crate::id::ProjectId>,
    pub root_path: String,
    pub round: usize,
    /// An answer names the one it was given to.
    pub version: String,
    pub start: String,
    pub sandbox: bool,
    pub left_out: Vec<String>,
    pub included: Vec<String>,
    pub fails_now: bool,
    pub auto_pick: bool,
    /// How the check ended at the start, once somebody had to know.
    pub baseline: Option<Trial>,
    pub candidates: Vec<CandidateView>,
    /// Nothing of it runs, rests or is being checked any more.
    pub over: bool,
    pub picked: Option<String>,
    /// Every choice, the last one at the end.
    pub picks: Vec<Value>,
}

pub trait RaceStore {
    /// Turn an open Task into a race, or into another round of one that came to nothing. Returns
    /// a Task for each candidate, in the order given.
    async fn begin_race(
        &self,
        key: &str,
        task: crate::id::WorkItemId,
        start: &RaceStart,
    ) -> StoreResult<Vec<crate::id::WorkItemId>>;
    /// The place of a Task in a race, if it has one.
    async fn seat(&self, task: crate::id::WorkItemId) -> StoreResult<Option<Seat>>;
    async fn seat_of(&self, session: AgentId)
    -> StoreResult<Option<(crate::id::WorkItemId, Seat)>>;
    async fn not_started(&self, task: crate::id::WorkItemId, why: &str) -> StoreResult<()>;
    async fn race(&self, task: crate::id::WorkItemId) -> StoreResult<Option<RaceView>>;
    /// The frozen check of a race.
    async fn race_check(&self, task: crate::id::WorkItemId) -> StoreResult<Option<Value>>;
    /// Whom a Bot suggested for a Task that no race has begun for yet.
    async fn race_asked(&self, task: crate::id::WorkItemId) -> StoreResult<Vec<Choice>>;
    /// Races that something still has to be known of.
    async fn races_due(&self) -> StoreResult<Vec<crate::id::WorkItemId>>;
    async fn race_needs(&self, task: crate::id::WorkItemId) -> StoreResult<Option<RaceNeeds>>;
    async fn race_start_is(&self, task: crate::id::WorkItemId, found: &Trial) -> StoreResult<()>;
    /// `judged` has the one trial that ran now.
    async fn race_judged(
        &self,
        task: crate::id::WorkItemId,
        snapshot: crate::id::CheckpointId,
        judged: &Judged,
    ) -> StoreResult<()>;
    /// Count one more repair of a candidate, if it may have one.
    async fn race_repair(&self, task: crate::id::WorkItemId) -> StoreResult<bool>;
    /// Pick by itself if that was allowed and there is no doubt.
    async fn race_settle(&self, task: crate::id::WorkItemId) -> StoreResult<()>;
    async fn race_auto_pick(&self, task: crate::id::WorkItemId, on: bool) -> StoreResult<()>;
    /// Go on with `candidate`, if nothing changed since `seen`. Returns the others that are to be
    /// stopped.
    async fn race_pick(
        &self,
        by: &str,
        key: &str,
        candidate: crate::id::WorkItemId,
        seen: &str,
        stop_others: bool,
    ) -> StoreResult<Vec<crate::id::WorkItemId>>;
    async fn race_unpick(
        &self,
        by: &str,
        key: &str,
        task: crate::id::WorkItemId,
    ) -> StoreResult<()>;
}

/// How far a reviewer is from whoever did the work, the furthest first.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Independence {
    CrossVendor,
    SameVendor,
    SameModel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Done,
    /// Something is missing or wrong.
    Continue,
    /// Nobody can tell from what there is.
    Blocked,
}

/// What a model said that had no part in the work, or why none could say anything.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    /// What exactly it is about. It says nothing about anything else.
    pub version: String,
    pub verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<Choice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub independence: Option<Independence>,
    /// Why nobody further away did it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    pub findings: Vec<String>,
    /// The store sets it.
    #[serde(default)]
    pub at: String,
}

/// What its lead found when it held all that the parts of its work left against what was wanted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Whole {
    /// What exactly it is about, as in [`Review::version`]. At first it may be only the start of it.
    pub version: String,
    pub done: bool,
    /// The results that show it, and the Tasks whose own check does.
    pub shown_by: Vec<String>,
    pub missing: Vec<String>,
    /// The store sets this and what follows: who leads the work, in which turn it said so, and what
    /// it had been woken for.
    #[serde(default)]
    pub by: String,
    #[serde(default)]
    pub turn: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub duties: Vec<String>,
    #[serde(default)]
    pub at: String,
}

/// Something that a Goal, or a Task with parts, lacks although all of it is over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Gap {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub why: String,
}

impl std::fmt::Display for Gap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.title {
            Some(title) => write!(f, "\"{title}\" {}", self.why),
            None => f.write_str(&self.why),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReviewView {
    pub task_id: String,
    /// It cannot be accepted without one.
    pub required: bool,
    /// `earlier` if that is only because every Goal needed one when it was made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_from: Option<String>,
    /// All that it consists of is over.
    pub over: bool,
    /// What it lacks all the same.
    pub gaps: Vec<Gap>,
    /// Of a Goal: with this a person accepts it with these gaps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seen: Option<String>,
    /// Stands for what is there now, once all of it is over.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// What its lead found about all of it together, if that is about what is there now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whole: Option<Whole>,
    /// The last one, if it is about what is there now.
    pub current: Option<Review>,
    pub earlier: usize,
}

/// A part of what is reviewed that has a result of its own.
#[derive(Clone, Debug, Serialize)]
pub struct Part {
    pub task_id: String,
    pub title: String,
    pub done_when: Option<String>,
    pub state: String,
    pub check: Option<String>,
    pub last_check: Option<Value>,
    pub report: Option<String>,
}

/// All that a reviewer is told, apart from the files.
#[derive(Clone, Debug)]
pub struct ReviewSubject {
    pub version: String,
    pub project: (crate::id::ProjectId, String),
    /// Whom the cost is noted for.
    pub about: AgentId,
    pub this: Part,
    pub objective: Option<String>,
    /// What it consists of, if it did not run itself.
    pub parts: Vec<Part>,
    /// Whoever worked on it, with the model that really ran if that is known.
    pub authors: Vec<Choice>,
    /// What else runs in this project already.
    pub known: Vec<String>,
    /// What its last run left, or the last run of each completed Task it consists of.
    pub left: Vec<Left>,
    /// If it is a candidate of a race: what was found out about it there.
    pub race: Option<Value>,
}

/// The files that a run left.
#[derive(Clone, Debug)]
pub struct Left {
    pub title: String,
    pub workspace: crate::id::WorkspaceId,
    pub session: AgentId,
    pub snapshot: crate::id::CheckpointId,
}

pub trait ReviewStore {
    /// Refused while there is nothing to look at.
    async fn review_subject(&self, id: crate::id::WorkItemId) -> StoreResult<ReviewSubject>;
    async fn review(&self, id: crate::id::WorkItemId) -> StoreResult<ReviewView>;
    /// Keep it, and close the Task if that was all it waited for.
    async fn reviewed(&self, id: crate::id::WorkItemId, review: &Review)
    -> StoreResult<ReviewView>;
    /// The Bot whose turn this is wants one of what it leads.
    async fn ask_review(
        &self,
        turn: crate::id::PhysicalSessionId,
        id: crate::id::WorkItemId,
    ) -> StoreResult<ReviewView>;
    /// The Bot whose turn this is held all that the parts of its work left against what was wanted.
    /// This closes a Task with parts if nothing else is missing, and never a Goal.
    async fn check_whole(
        &self,
        turn: crate::id::PhysicalSessionId,
        id: crate::id::WorkItemId,
        found: &Whole,
    ) -> StoreResult<ReviewView>;
    /// Tasks that wait for nothing but a review, and what its lead wants one of.
    async fn reviews_due(&self) -> StoreResult<Vec<crate::id::WorkItemId>>;
}

/// What a check or a reviewer found wrong with a Task's work.
#[derive(Clone, Debug, Serialize)]
pub struct Failure {
    /// The event that recorded it, or `review:` with the time of the review.
    pub id: String,
    pub at: String,
    /// `check` or `review`.
    pub from: String,
    pub says: String,
    /// What the user says about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correction: Option<String>,
    /// Why the next try is not told, if so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_told: Option<String>,
}

/// What the user makes of a failure. The empty one takes back what they said before.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FailureNote {
    #[serde(default)]
    pub ignored: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub says: Option<String>,
}

pub trait FailureStore {
    /// All since the Task's context began anew, newest first.
    async fn failures(&self, task: crate::id::WorkItemId) -> StoreResult<Vec<Failure>>;
    async fn note_failure(
        &self,
        task: crate::id::WorkItemId,
        failure: &str,
        note: FailureNote,
    ) -> StoreResult<Vec<Failure>>;
}

/// Tasks, and the runs that carry them out one at a time in the Task's own Session.
pub trait TaskStore {
    /// The commit that the next run of a Task that is no ordinary work begins at: `head`, unless
    /// that was settled before.
    async fn begins_at(&self, task: crate::id::WorkItemId, head: &str) -> StoreResult<String>;
    /// What the Task of this Session is for, if it is no ordinary work, at which commit, and of
    /// which repository if it names one.
    async fn way(
        &self,
        session: AgentId,
    ) -> StoreResult<Option<(Way, Option<String>, Option<String>)>>;
    /// Have others do something for the Task that this turn works on. The run goes on once that is
    /// over.
    async fn delegate(
        &self,
        turn: PhysicalSessionId,
        key: &str,
        asked: &Delegation,
    ) -> StoreResult<Delegated>;
    /// What a delegated Task starts from, if it is one.
    async fn starts_from(&self, task: crate::id::WorkItemId) -> StoreResult<Option<StartsFrom>>;
    /// Where something new for `goal` would go on from this Task or Session. Without a Goal it is that
    /// of the Task. `apart` says why it is to be in another Session, and `same` that it is to be in that
    /// one if it can, whatever that costs.
    async fn goes_on_from(
        &self,
        from: String,
        goal: Option<String>,
        apart: Option<String>,
        same: bool,
    ) -> StoreResult<GoesOn>;
    /// What goes on from the Tasks of this Session.
    async fn led_to(&self, session: AgentId) -> StoreResult<Vec<LedTo>>;
    async fn create_work_item(
        &self,
        caller: &StoreCaller,
        draft: &WorkItemDraft,
    ) -> StoreResult<crate::id::WorkItemId>;
    /// A draft that another program on this machine asks for, under the name that it gives. For the
    /// same key it always gets the same Task, however long ago that was.
    async fn submit_work_item(
        &self,
        from: &str,
        draft: &WorkItemDraft,
    ) -> StoreResult<crate::id::WorkItemId>;
    /// Whether the program of that name submitted this Task.
    async fn submitted(&self, from: &str, id: crate::id::WorkItemId) -> StoreResult<bool>;
    /// The Tasks and Goals that go back to this message, also through other work.
    async fn work_from(&self, message: EventId) -> StoreResult<Vec<String>>;
    /// Every Task and Goal with its runs, newest first, or only the one asked for.
    async fn work_items(
        &self,
        only: Option<crate::id::WorkItemId>,
    ) -> StoreResult<Vec<WorkItemView>>;
    /// Returns the mutual waits there are afterwards. The same key never changes anything twice.
    async fn change_work_item(
        &self,
        caller: &StoreCaller,
        key: &str,
        id: crate::id::WorkItemId,
        change: &WorkItemChange,
    ) -> StoreResult<Vec<MutualWait>>;
    /// What this change would bring, or why it cannot be. Nothing is changed by that.
    async fn would_bring(
        &self,
        id: crate::id::WorkItemId,
        change: WorkItemChange,
    ) -> StoreResult<Moving>;
    /// What changes if this Bot leads the Task or Goal, or why it cannot.
    async fn led_by(
        &self,
        id: crate::id::WorkItemId,
        to: crate::id::AgentId,
        also: Vec<crate::id::WorkItemId>,
    ) -> StoreResult<HandOver>;
    /// Go on cancelling a Task and its parts, a few at a time and the innermost first, so that
    /// other writes get their turn in between.
    async fn cancel_task(&self, id: crate::id::WorkItemId) -> StoreResult<CancelProgress>;
    async fn goals(&self) -> StoreResult<Vec<GoalView>>;
    /// Admit one run and open its turn, in one transaction. The same key never starts a second.
    async fn run_task(&self, caller: &StoreCaller, request: &RunRequest)
    -> StoreResult<RunStarted>;
    /// The Tasks whose time has come. Times that are over are merged into one note, and at most one
    /// run makes up for them.
    async fn due_schedules(&self, most: Most) -> StoreResult<Vec<DueRun>>;
    /// Nothing ran for this time, and nothing will.
    async fn skip_schedule(&self, due: &DueRun, why: &str) -> StoreResult<()>;
    /// Take the run's step that `turn` carries out. After this, a daemon that dies leaves it to
    /// the turn's Worker or to nobody: it is never carried out twice. A turn that is of no run
    /// needs no step.
    async fn claim_step(&self, turn: &DelegatedSession, owner: &str) -> StoreResult<()>;
    /// `finish_session`, and what the run does next, in one transaction. A run without a next
    /// step ends with this one. `None` when the turn is of no run.
    async fn finish_step(
        &self,
        turn: &DelegatedSession,
        settlement: TurnSettlement,
        next: Option<NextStep>,
    ) -> StoreResult<Option<RunState>>;
    /// Open the turn of the Session's waiting step, or return the one opened before a restart.
    async fn open_step(&self, session: AgentId) -> StoreResult<(DelegatedSession, String)>;
    /// End a step that waits or rests, and its run. `None` when there is none.
    async fn drop_step(
        &self,
        session: AgentId,
        cancelled: bool,
        reason: &str,
    ) -> StoreResult<Option<RunState>>;
    /// This daemon leaves on purpose while the turn's Worker goes on, so it is no crash.
    async fn park_step(&self, turn: &DelegatedSession) -> StoreResult<()>;
    /// Take over what a previous daemon left, before anything else is settled. `adopted` are the
    /// turns whose Worker was found. Returns those of them that kept killing daemons: their
    /// Workers are to be stopped.
    async fn recover_steps(
        &self,
        owner: &str,
        adopted: &[crate::id::PhysicalSessionId],
    ) -> StoreResult<Vec<crate::id::PhysicalSessionId>>;
    /// Steps whose time has come, at most a batch of them. With `left`, first those that a
    /// previous daemon never got to.
    async fn due_steps(&self, left: bool) -> StoreResult<Vec<DueStep>>;
    /// Milliseconds until the first resting step is due, or somebody should have followed up.
    async fn next_wake(&self) -> StoreResult<Option<i64>>;
    /// Newest first. `open` leaves out those that were answered or withdrawn.
    async fn gates(
        &self,
        only: Option<crate::id::GateId>,
        open: bool,
    ) -> StoreResult<Vec<GateView>>;
    /// Answer what a run waits for. An approval lets the same step go on, unless the Task may no
    /// longer run: then it is refused and the gate stays open. A refusal ends the run. The first
    /// answer counts.
    async fn resolve_gate(
        &self,
        caller: &StoreCaller,
        answer: &GateAnswer,
    ) -> StoreResult<GateAnswered>;
}

/// A Task that a person took over, or had taken over last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Takeover {
    /// Names this one takeover. Only it can be given back with it.
    pub held_ref: String,
    pub held: bool,
    pub held_at: String,
    pub work_item_id: crate::id::WorkItemId,
    pub title: String,
    pub session_id: crate::id::SessionId,
    /// The Bot that goes on with the Task after it.
    pub lead: Option<AgentId>,
}

/// A person takes the Task of a Session out of the hands of its Bot, and gives it back.
pub trait TakeoverStore {
    /// By a Session with one open Task, or by the Task. `None` when nobody ever took it over.
    async fn takeover(&self, of: &str) -> StoreResult<Option<Takeover>>;
    /// Nothing starts or goes on for the Task from now on except what a person sends.
    async fn hold_task(&self, of: &str) -> StoreResult<Takeover>;
    /// Ends the takeover `held_ref`, and has the lead look at what happened meanwhile. To say it
    /// again does nothing, and it never ends a later one.
    async fn hand_back(&self, of: &str, held_ref: &str) -> StoreResult<Takeover>;
}

/// How a configured account of a chat service is used.
#[derive(Clone, Debug)]
pub struct ChannelDraft {
    /// `telegram`, `slack`, `discord`, `lark` or `email`, or a service that tells by itself.
    pub kind: String,
    /// The name of its credential in config.toml.
    pub credential: String,
    /// Where Tasks made of its messages belong.
    pub project_id: crate::id::ProjectId,
    /// Who is in charge of them, instead of the project's coordinator.
    pub bot_id: Option<AgentId>,
    /// The senders that are the user, by their ID there.
    pub allow: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChannelView {
    pub channel_id: String,
    pub kind: String,
    pub credential: String,
    pub bot_id: Option<AgentId>,
    pub project_id: Option<crate::id::ProjectId>,
    pub allow: Vec<String>,
    /// Nobody removed it.
    pub on: bool,
    /// `connected`, `disconnected` or `error`.
    pub status: String,
    pub error: Option<String>,
    /// Up to where its messages were read, as the service counts.
    #[serde(skip)]
    pub cursor: Option<String>,
    /// The last receipt of what came before it was for this project.
    #[serde(skip)]
    pub since: i64,
    /// How many Tasks made of its messages wait for somebody to look at them.
    pub waiting: i64,
    /// How many messages were left out because too many Tasks waited.
    pub dropped: u64,
    pub last_message_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ThreadView {
    pub thread_id: String,
    pub channel_id: String,
    pub place: Option<String>,
    pub last_from: Option<String>,
    pub updated_at: String,
}

/// A message as the service delivered it.
#[derive(Clone, Debug)]
pub struct Incoming {
    /// The same for every delivery of the same message.
    pub delivery: String,
    pub cursor: Option<String>,
    /// Where an answer goes, as the service names it.
    pub thread: String,
    pub place: String,
    pub sender: String,
    pub sender_name: String,
    pub text: String,
    pub at: String,
}

/// Something that happened elsewhere, from a service that proved who it is.
#[derive(Clone, Debug)]
pub struct ChannelEvent {
    /// The same for every delivery of the same notice.
    pub delivery: String,
    /// The same for every notice of the same event, such as from two subscriptions.
    pub key: String,
    /// Such as `pull_request.opened`.
    pub kind: String,
    /// What it is about and where an answer goes, such as `acme/api#42`.
    pub thread: String,
    pub sender: String,
    /// It carries nothing that anybody could have put there, such as code from a fork.
    pub inside: bool,
    pub title: String,
    pub link: String,
    /// What somebody wrote, if that is what happened.
    pub said: Option<String>,
    /// The commit that is there now, if somebody pushed.
    pub pushed: Option<String>,
    /// How it came out, in the word of the service, such as `success`; of a pull request that was
    /// closed `merged` or `not_merged`.
    pub result: Option<String>,
    /// When the service says that it happened. It may tell of it much later.
    pub happened: Option<String>,
    pub at: String,
    pub body: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventFact {
    /// It was told before.
    Known,
    /// No Task is there for it.
    Ignored,
    /// So many Tasks run soon.
    Runs(usize),
    /// Somebody has to look at it first.
    Suggested(Option<crate::id::WorkItemId>),
}

/// One that came in the last seven days. What it said is not kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventView {
    pub at: String,
    pub kind: String,
    pub thread: String,
    pub sender: String,
    /// `started` or `suggested`, or why nothing came of it: `no_rule`, `no_match`, `own`, `bot`,
    /// `told_before` or `too_many`.
    pub became: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub happened: Option<String>,
}

/// An answer that was approved, and what became of each part.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MessageView {
    pub message_id: String,
    pub thread_id: String,
    /// `pending`, `sending`, `sent`, `failed`, `unknown` or `withdrawn`: the worst of its parts.
    pub state: String,
    pub created_at: String,
    pub parts: Vec<EffectView>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NextPart {
    /// Send this now, once.
    Send {
        operation: String,
        thread: String,
        text: String,
        /// All parts of the message, if this is the first one.
        whole: Option<Vec<String>>,
    },
    /// Nothing for so many milliseconds.
    Wait(u64),
    None,
}

/// What became of a part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartFact {
    /// It is there, under this reference.
    Sent(String),
    /// The service said no, so it is not there.
    Refused(String),
    /// Nobody knows, so it is never sent again.
    Unknown(String),
    /// The service did not take it yet, and wants to be asked again after so many seconds.
    Later(u32),
}

/// Tools that agents of some projects share, from one server.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolServer {
    #[serde(default)]
    pub name: String,
    pub projects: Vec<crate::id::ProjectId>,
    /// The program that it is, with its arguments. Without one it is at the address of `credential`.
    pub command: Vec<String>,
    /// Which credential goes into which of its variables.
    pub env: std::collections::BTreeMap<String, String>,
    pub credential: Option<String>,
    /// What the user approved, word for word, by the name of each tool.
    #[serde(default)]
    pub approved: std::collections::BTreeMap<String, Approved>,
    /// The digests of what the user has seen and did not approve.
    #[serde(default)]
    pub declined: std::collections::BTreeMap<String, String>,
    /// What came up since, and nobody has looked at. No agent can use it.
    #[serde(default)]
    pub held: std::collections::BTreeMap<String, String>,
    /// Since when something is held.
    #[serde(default)]
    pub held_since: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approved {
    pub digest: String,
    pub definition: serde_json::Value,
}

pub trait ToolStore {
    /// Add it, or change how it is started. What was approved of another program does not count.
    async fn add_tools(&self, new: &ToolServer) -> StoreResult<ToolServer>;
    async fn remove_tools(&self, name: &str) -> StoreResult<()>;
    async fn tool_servers(&self) -> StoreResult<Vec<ToolServer>>;
    /// Approve exactly these, and none of the others that it has now.
    async fn approve_tools(
        &self,
        name: &str,
        approved: std::collections::BTreeMap<String, Approved>,
        declined: std::collections::BTreeMap<String, String>,
    ) -> StoreResult<()>;
    /// The answer to its card: go on without what is held.
    async fn decline_tools(&self, card: &str, seen: &str) -> StoreResult<()>;
    /// What it has now, by the digest of each. Returns what holds.
    async fn tools_seen(
        &self,
        name: &str,
        live: std::collections::BTreeMap<String, String>,
    ) -> StoreResult<ToolServer>;
    /// The project of a turn that may use shared tools now. None of a Bot, and none of work that
    /// has something in it that somebody outside wrote.
    async fn uses_tools(
        &self,
        turn: PhysicalSessionId,
    ) -> StoreResult<Option<crate::id::ProjectId>>;
}

/// A plugin as one project has it, or would have it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plugin {
    pub id: crate::id::PluginId,
    pub project: crate::id::ProjectId,
    #[serde(flatten)]
    pub content: PluginContent,
    pub generation: i64,
    pub installed_at: String,
    /// Whether later versions take its place by themselves.
    pub follows: bool,
}

/// Exactly one version of a plugin, as its author made it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginContent {
    pub package: String,
    pub source: String,
    /// The key that signed it.
    pub publisher: Option<String>,
    pub version: String,
    pub digest: String,
    pub manifest: serde_json::Value,
    /// All that it gets, one in each line.
    pub asks: std::collections::BTreeSet<String>,
}

impl PluginContent {
    /// Whether the same author made both, and published them in the same place. Nobody knows that
    /// of what is not signed.
    pub fn continues(&self, other: &Self) -> bool {
        self.publisher.is_some()
            && (&self.package, &self.source, &self.publisher)
                == (&other.package, &other.source, &other.publisher)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDecision {
    pub package: String,
    pub version: String,
    pub source: String,
    pub publisher: Option<String>,
    pub digest: String,
    pub approved: bool,
    pub asks: std::collections::BTreeSet<String>,
    pub decided_at: String,
}

/// Which plugin a project gets something from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginBinding {
    pub project: crate::id::ProjectId,
    pub capability: String,
    pub version: u32,
    pub plugin: crate::id::PluginId,
    pub bound_at: String,
    /// Why it cannot be used now.
    pub broken: Option<String>,
}

/// What a harness did when it was tried out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessCheck {
    /// Stands for all that it was then.
    pub print: String,
    /// What it needs to be able to do and did not do.
    pub missing: Vec<String>,
    pub checked_at: String,
}

/// A plugin that is asked before, or told after, some of what leaves its project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHook {
    pub id: crate::id::HookId,
    pub plugin: crate::id::PluginId,
    pub package: String,
    /// Which version of the plugin is there now.
    pub generation: i64,
    pub hook: String,
    pub version: u32,
    /// Nothing is done without it. Otherwise it only looks.
    pub vetoes: bool,
    pub acts: std::collections::BTreeSet<String>,
    pub created_at: String,
    /// Why it cannot be asked. What it can say no to is not done until the user changed that.
    pub broken: Option<String>,
}

/// The user lets a plugin have one of its requests sent, with one credential.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginRequest {
    pub id: crate::id::RequestId,
    pub plugin: crate::id::PluginId,
    pub package: String,
    pub request: String,
    pub credential: String,
    /// The request as the user allowed it.
    pub said: Value,
    /// What its input has to say at some places.
    pub only: std::collections::BTreeMap<String, String>,
    pub created_at: String,
    /// Why it is not sent any more.
    pub broken: Option<String>,
}

/// Who wants one sent.
#[derive(Clone, Copy, Debug)]
pub enum RequestBy {
    /// A plugin at work for an agent, or for the user if there is none.
    Call(Option<AgentId>),
    Flow(crate::id::FlowId),
}

/// One to be sent.
#[derive(Clone, Debug)]
pub struct RequestDraft {
    pub project: crate::id::ProjectId,
    pub plugin: crate::id::PluginId,
    /// The same for the same step, whatever happened in between.
    pub operation: String,
    pub by: RequestBy,
    pub send: sei_plugin::request::Send,
}

/// All that is sent, but the credential, and what for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestPayload {
    pub project: crate::id::ProjectId,
    pub package: String,
    pub request: String,
    pub credential: String,
    pub filled: sei_plugin::request::Filled,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow: Option<crate::id::FlowId>,
}

/// One that may not be settled yet.
#[derive(Clone, Debug)]
pub struct RequestLeft {
    pub operation: String,
    pub state: String,
    /// None if it was erased.
    pub payload: Option<RequestPayload>,
    pub destination: String,
    /// Whether Sei may find out by itself what became of it.
    pub may_look: bool,
}

pub trait RequestStore {
    /// The user allows the request as the plugin has it now, in place of what they allowed before.
    async fn allow_request(
        &self,
        plugin: crate::id::PluginId,
        request: &str,
        credential: &str,
        only: &std::collections::BTreeMap<String, String>,
    ) -> StoreResult<PluginRequest>;
    async fn end_request(&self, id: crate::id::RequestId) -> StoreResult<()>;
    async fn plugin_requests(
        &self,
        project: crate::id::ProjectId,
    ) -> StoreResult<Vec<PluginRequest>>;
    /// Write down that this is about to be sent, if it may be.
    async fn intend_request(&self, new: &RequestDraft) -> StoreResult<()>;
    async fn request_left(&self, operation: &str) -> StoreResult<RequestLeft>;
    /// Those that were never sent, unless everything is stopped.
    async fn unsent_requests(&self) -> StoreResult<Vec<String>>;
    /// `answer` is what may be kept of what the service said.
    async fn settle_request(
        &self,
        operation: &str,
        fact: EffectFact,
        answer: Option<serde_json::Map<String, Value>>,
    ) -> StoreResult<sei_plugin::request::Became>;
    /// None while it is under way.
    async fn became(&self, operation: &str) -> StoreResult<Option<sei_plugin::request::Became>>;
    /// The last ones, the newest first.
    async fn sent_requests(
        &self,
        project: crate::id::ProjectId,
        most: u32,
    ) -> StoreResult<Vec<EffectView>>;
}

/// One time that somebody asked for something of a plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCall {
    pub project: crate::id::ProjectId,
    /// The call that led to this one.
    pub parent: Option<i64>,
    /// None if there is none to ask.
    pub plugin: Option<(crate::id::PluginId, i64)>,
    pub capability: String,
    pub version: u32,
    pub session: Option<crate::id::SessionId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginCallView {
    pub id: i64,
    #[serde(flatten)]
    pub call: PluginCall,
    pub began_at: String,
    pub ended_at: Option<String>,
    pub outcome: Option<PluginOutcome>,
    pub why: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginOutcome {
    Done,
    Failed,
    /// Nothing was started.
    Refused,
    Cancelled,
    /// Nobody saw how it ended.
    Unknown,
}

pub trait PluginStore {
    /// Those that `project` has now, or all.
    async fn plugins(&self, project: Option<crate::id::ProjectId>) -> StoreResult<Vec<Plugin>>;
    /// Every decision about plugins in `project`, the oldest first.
    async fn plugin_decisions(
        &self,
        project: crate::id::ProjectId,
    ) -> StoreResult<Vec<PluginDecision>>;
    /// The user approves exactly this for `project`, and it takes the place of what is there with
    /// the same name.
    async fn install_plugin(
        &self,
        project: crate::id::ProjectId,
        content: &PluginContent,
    ) -> StoreResult<Plugin>;
    /// The user refuses exactly this. What is there stays.
    async fn refuse_plugin(
        &self,
        project: crate::id::ProjectId,
        content: &PluginContent,
    ) -> StoreResult<()>;
    /// The same for what is known by its digest from before. What it still carried on stops.
    async fn refuse_version(&self, project: crate::id::ProjectId, digest: &str) -> StoreResult<()>;
    /// What the user said last about this content.
    async fn approved_version(
        &self,
        project: crate::id::ProjectId,
        digest: &str,
    ) -> StoreResult<Option<bool>>;
    /// Whether later versions may take the place of this one by themselves.
    async fn follow_plugin(&self, plugin: crate::id::PluginId, on: bool) -> StoreResult<()>;
    /// Put a later version in place that nobody looked at, if that changes nothing of what the
    /// user decided.
    async fn update_plugin(
        &self,
        project: crate::id::ProjectId,
        content: &PluginContent,
    ) -> StoreResult<Plugin>;
    /// Whether that could be done now.
    async fn may_update_plugin(
        &self,
        project: crate::id::ProjectId,
        content: &PluginContent,
    ) -> StoreResult<()>;
    /// The content that is still needed: what is installed, and what an earlier one carries on.
    async fn plugin_versions(&self) -> StoreResult<Vec<String>>;
    async fn remove_plugin(&self, plugin: crate::id::PluginId) -> StoreResult<()>;
    /// The user has the project get this from `plugin`. `instead` allows it to take the place of
    /// another one.
    async fn bind_plugin(
        &self,
        plugin: crate::id::PluginId,
        capability: &str,
        version: u32,
        instead: bool,
    ) -> StoreResult<()>;
    async fn unbind_plugin(
        &self,
        project: crate::id::ProjectId,
        capability: &str,
        version: u32,
    ) -> StoreResult<()>;
    async fn plugin_bindings(
        &self,
        project: Option<crate::id::ProjectId>,
    ) -> StoreResult<Vec<PluginBinding>>;
    /// The user has the plugin asked or told as it offers now under this name.
    async fn add_plugin_hook(
        &self,
        plugin: crate::id::PluginId,
        hook: &str,
    ) -> StoreResult<PluginHook>;
    async fn end_plugin_hook(&self, hook: crate::id::HookId) -> StoreResult<()>;
    /// The copy of the harness that the conversation `native` was last run with, by its digest.
    /// None: the user's own.
    async fn engine_of(&self, harness: &str, native: &str) -> StoreResult<Option<String>>;
    async fn keep_engine(
        &self,
        of: crate::id::PhysicalSessionId,
        engine: Option<&str>,
    ) -> StoreResult<()>;
    /// The copies that a conversation may go on with.
    async fn engines_used(&self) -> StoreResult<Vec<String>>;
    async fn keep_harness_check(
        &self,
        harness: &str,
        print: &str,
        missing: &[String],
    ) -> StoreResult<HarnessCheck>;
    /// The last one first.
    async fn harness_checks(&self, harness: &str) -> StoreResult<Vec<HarnessCheck>>;

    /// What was seen holds for whoever is signed in when it is first relied on. `false` when that
    /// is somebody else by now: then nothing was seen yet.
    async fn harness_check_holds(&self, harness: &str, print: &str, who: &str)
    -> StoreResult<bool>;
    /// Those of the project, also those that are broken.
    async fn plugin_hooks(&self, project: crate::id::ProjectId) -> StoreResult<Vec<PluginHook>>;
    /// Write down that this is about to be done, if the plugin still is what `call` says. Returns
    /// its number.
    async fn begin_plugin_call(&self, call: &PluginCall) -> StoreResult<i64>;
    /// Write down that this was refused.
    async fn refuse_plugin_call(&self, call: &PluginCall, why: &str) -> StoreResult<()>;
    async fn end_plugin_call(
        &self,
        id: i64,
        outcome: PluginOutcome,
        why: Option<&str>,
    ) -> StoreResult<()>;
    /// Those whose daemon is gone: nobody saw how they ended.
    async fn lose_plugin_calls(&self) -> StoreResult<()>;
    /// The last of them, the newest first.
    async fn plugin_calls(
        &self,
        project: crate::id::ProjectId,
        most: u32,
    ) -> StoreResult<Vec<PluginCallView>>;
}

/// Which events of a channel a plugin may carry work on for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub plugin: crate::id::PluginId,
    pub workflow: String,
    pub version: u32,
    pub channel: crate::id::ConnectorId,
    /// Kinds of events that begin a new piece of work, and what each has to say at some places.
    pub kinds: Vec<String>,
    pub says: std::collections::BTreeMap<String, String>,
    /// Its Tasks start without anybody looking at them first.
    pub starts: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleView {
    pub id: crate::id::RuleId,
    #[serde(flatten)]
    pub rule: Rule,
    pub created_at: String,
    /// Why nothing new begins from it.
    pub broken: Option<String>,
}

/// One piece of work that a plugin carries on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowView {
    pub id: crate::id::FlowId,
    pub rule: crate::id::RuleId,
    pub workflow: String,
    /// The event that began it.
    pub began_by: String,
    /// `ready`: a step is due. `waiting`: for an event. `task`: for its Task. `paused`: for the
    /// user. `done`, or `ended` by the user.
    pub phase: String,
    /// What it waits for.
    pub waits_for: Option<Value>,
    pub due_at: Option<String>,
    pub task_id: Option<crate::id::WorkItemId>,
    pub note: Option<String>,
    pub updated_at: String,
}

/// Paused work that a Bot may have tried again. Why it paused is not here, because that may repeat
/// what somebody wrote outside.
#[derive(Clone, Debug, Serialize)]
pub struct Retriable {
    pub id: crate::id::FlowId,
    pub plugin: crate::id::PluginId,
    pub workflow: String,
    pub project: crate::id::ProjectId,
    pub paused_at: String,
}

/// What came of a Bot asking for that.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Retried {
    pub flow_id: crate::id::FlowId,
    /// The permission that it asked by, if it has one.
    pub grant_id: Option<String>,
    /// Why it was not accepted. Nothing changed then, and it does not count.
    pub refused: Option<String>,
}

/// A step that is due.
#[derive(Clone, Debug)]
pub struct DueFlow {
    pub id: crate::id::FlowId,
    pub revision: i64,
    pub project: crate::id::ProjectId,
    pub plugin: crate::id::PluginId,
    pub workflow: String,
    pub version: u32,
    /// The earlier version that goes on with it.
    pub digest: Option<String>,
    pub asked: Value,
    /// Where its Task is at work, if it has one.
    pub session: Option<crate::id::SessionId>,
}

/// What came of a step.
#[derive(Clone, Debug)]
pub enum Stepped {
    /// The plugin of this version said this.
    Next(i64, Box<sei_plugin::workflow::Next>),
    /// What it said cannot be done, and it is told so.
    Refused(String),
    /// It said nothing that counts, and is asked the same again later.
    Failed(String),
}

/// What one installation of a plugin keeps for itself, in one form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    pub plugin: crate::id::PluginId,
    pub package: String,
    pub version: String,
    pub source: String,
    pub publisher: Option<String>,
    pub format: u32,
    pub notes: i64,
    pub bytes: i64,
    pub updated_at: String,
    /// Since when nothing can read it.
    pub removed_at: Option<String>,
}

pub trait NoteStore {
    /// What is kept under this key, and its revision: null and 0 if there is nothing.
    async fn plugin_note(
        &self,
        plugin: crate::id::PluginId,
        format: u32,
        key: &str,
    ) -> StoreResult<(serde_json::Value, i64)>;
    /// Put this in the place of exactly that revision, or delete it. Returns the new revision.
    async fn keep_plugin_note(
        &self,
        plugin: crate::id::PluginId,
        format: u32,
        key: &str,
        value: Option<&serde_json::Value>,
        revision: i64,
    ) -> StoreResult<i64>;
    async fn plugin_notes(&self, project: crate::id::ProjectId) -> StoreResult<Vec<Kept>>;
    /// Give one that is installed what the same plugin kept before it was removed.
    async fn restore_plugin_notes(
        &self,
        to: crate::id::PluginId,
        from: crate::id::PluginId,
    ) -> StoreResult<()>;
    async fn clear_plugin_notes(&self, plugin: crate::id::PluginId) -> StoreResult<()>;
}

/// Who made a panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Maker {
    /// A plugin, as it was then.
    Plugin {
        id: crate::id::PluginId,
        generation: i64,
    },
    /// An agent elsewhere, in its conversation.
    Agent(crate::id::AgentId),
}

/// What somebody has to show now.
#[derive(Clone, Debug)]
pub struct PanelContent {
    pub maker: Maker,
    /// What its maker calls it.
    pub name: String,
    /// Stands for what is in it. Another one makes another revision.
    pub mark: String,
    /// Of an agent, the `operations` that make it, and their `catalog`.
    pub content: serde_json::Value,
    /// The same without anything filled in.
    pub summary: String,
    /// Its maker wants all that is filled in with every message.
    pub wants_model: bool,
}

/// A panel that somebody has open, the same one for all devices of the user.
#[derive(Clone, Debug)]
pub struct PanelView {
    pub id: crate::id::PanelId,
    pub is: PanelContent,
    /// The way to describe panels that it began with, once it was drawn.
    pub interface: Option<String>,
    pub revision: i64,
    /// Its maker is gone, or is another one now. It can only be read.
    pub closed: bool,
    /// Its data as its maker has it, once it was drawn.
    pub model: Option<serde_json::Value>,
    pub draft: Option<DraftView>,
    /// That its maker gets all that is filled in: who that is, and what of it.
    pub allows: Option<serde_json::Value>,
}

/// What was filled in in a panel and not sent yet, by all devices of the user together.
#[derive(Clone, Debug, PartialEq)]
pub struct DraftView {
    pub id: crate::id::DraftId,
    pub revision: i64,
    /// The data of the panel with it.
    pub model: serde_json::Value,
    pub conflicts: Vec<DraftConflict>,
}

/// Two did not agree. What `model` has at `path` counts until somebody settles it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DraftConflict {
    pub id: i64,
    pub path: String,
    /// The other one. Nothing if it was taken out there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<serde_json::Value>,
    /// Who filled that in. Nothing stands for the Space's own machine.
    pub device: Option<crate::id::DeviceId>,
}

/// A draft as somebody saw it.
pub type DraftSeen = (crate::id::DraftId, i64);

#[derive(Clone, Debug, PartialEq)]
pub struct DraftChange {
    /// Where it is, as a JSON Pointer.
    pub path: String,
    /// What was there when it was changed, and is there now. Nothing if there was nothing.
    pub was: Option<serde_json::Value>,
    pub value: Option<serde_json::Value>,
}

#[derive(Clone, Debug)]
pub struct DraftEdit {
    /// One that comes again counts once.
    pub key: String,
    /// The draft that it goes on with. Without one, the panel is as it was at `revision`.
    pub draft: Option<crate::id::DraftId>,
    pub revision: i64,
    pub changes: Vec<DraftChange>,
    /// The conflicts that somebody saw and settled with this.
    pub settles: Vec<i64>,
    pub device: Option<crate::id::DeviceId>,
}

/// A button of a panel, as somebody was shown it.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelButton {
    pub panel: crate::id::PanelId,
    pub revision: i64,
    pub button: serde_json::Value,
    /// Who was shown it. Nothing stands for the Space's own machine.
    pub device: Option<crate::id::DeviceId>,
}

/// Something that an agent elsewhere asks the application of the user for.
#[derive(Clone, Debug)]
pub struct NewCall {
    /// What the agent calls it.
    pub call: String,
    /// A question to the user, and not a tool.
    pub question: bool,
    pub name: String,
    /// The tool as it was offered, or the question.
    pub about: Value,
    pub input: Value,
    /// Nobody can do this, for this reason. The agent hears of it with the other answers.
    pub refused: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ClientCall {
    pub id: crate::id::EffectId,
    pub session: crate::id::SessionId,
    /// All that one turn asked for goes back together.
    pub set: crate::id::EffectId,
    pub turn: PhysicalSessionId,
    #[serde(skip)]
    pub call: String,
    pub question: bool,
    pub name: String,
    pub input: Value,
    pub about: Value,
    /// A device, or `local`.
    pub offered_by: String,
    /// Those that may take it over.
    pub allowed: Vec<String>,
    /// `pending`, `sending` once a device has it, `sent` once it was done, `failed`, `dropped` or
    /// `withdrawn` if nobody does it, or `unknown`.
    pub state: String,
    pub by: Option<String>,
    pub reason: Option<String>,
    #[serde(skip)]
    pub answer: Option<Value>,
    /// It went back to the agent, or nobody waits for it any more.
    pub over: bool,
    pub created_at: String,
}

impl ClientCall {
    pub fn settled(&self) -> bool {
        matches!(
            self.state.as_str(),
            "sent" | "failed" | "dropped" | "withdrawn"
        )
    }
}

/// What became of one.
#[derive(Clone, Debug)]
pub enum CallAnswer {
    Done(Value),
    /// Why, and what there is of it.
    Failed(String, Option<Value>),
    Refused(String),
    Unknown(String),
}

impl CallAnswer {
    pub fn state(&self) -> &'static str {
        match self {
            Self::Done(_) => "sent",
            Self::Failed(..) => "failed",
            Self::Refused(_) => "dropped",
            Self::Unknown(_) => "unknown",
        }
    }

    pub fn why(&self) -> Option<&str> {
        match self {
            Self::Done(_) => None,
            Self::Failed(why, _) | Self::Refused(why) | Self::Unknown(why) => Some(why),
        }
    }

    pub fn given(&self) -> Option<&Value> {
        match self {
            Self::Done(given) | Self::Failed(_, Some(given)) => Some(given),
            _ => None,
        }
    }
}

/// Why a call would not be done twice if it is sent once more.
#[derive(Clone, Debug)]
pub enum CallProof {
    /// The device or a plugin says so, which proves nothing.
    Said,
    /// The target was asked: it knows the call by `key`, with these contents and for this account.
    /// Until then it drops a second one, and what comes later it refuses.
    Target {
        key: crate::id::EffectId,
        request_sha256: String,
        account: String,
        until: String,
    },
}

pub trait CallStore {
    /// Keep all that a turn asked for. The same turn gets the same again.
    async fn ask_client(
        &self,
        session: AgentId,
        turn: PhysicalSessionId,
        offered_by: Option<crate::id::DeviceId>,
        asked: Vec<NewCall>,
    ) -> StoreResult<Vec<ClientCall>>;
    /// What the last turn asked for, until all of it goes back.
    async fn open_calls(&self, session: AgentId) -> StoreResult<Vec<ClientCall>>;
    async fn client_call(&self, id: crate::id::EffectId) -> StoreResult<ClientCall>;
    /// The message that a turn answers, unless it was erased.
    async fn prompt_of(&self, turn: PhysicalSessionId) -> StoreResult<Option<EventId>>;
    /// Let another device take it over, as long as nobody has it.
    async fn allow_call(
        &self,
        id: crate::id::EffectId,
        device: Option<crate::id::DeviceId>,
    ) -> StoreResult<ClientCall>;
    /// Hand it to one device, once. `with` is the tool as that device has it.
    async fn take_call(
        &self,
        id: crate::id::EffectId,
        device: Option<crate::id::DeviceId>,
        with: Option<Value>,
        approves: bool,
    ) -> StoreResult<ClientCall>;
    async fn answer_call(
        &self,
        id: crate::id::EffectId,
        device: Option<crate::id::DeviceId>,
        approves: bool,
        given: CallAnswer,
    ) -> StoreResult<ClientCall>;
    /// The user says whether one that was handed over was done.
    async fn settle_call(&self, id: crate::id::EffectId, done: bool) -> StoreResult<ClientCall>;
    /// Send one again that nobody knows the end of, if the proof covers it.
    async fn repeat_call(
        &self,
        id: crate::id::EffectId,
        proof: CallProof,
    ) -> StoreResult<ClientCall>;
    /// Take all answers of the last turn, if there are all of them. They are given once.
    async fn close_calls(
        &self,
        session: AgentId,
        turn: PhysicalSessionId,
    ) -> StoreResult<Option<Vec<ClientCall>>>;
    /// The message that the answer to a call went to the agent with.
    async fn went_with(
        &self,
        own: crate::id::EffectId,
    ) -> StoreResult<Option<crate::id::QueueItemId>>;
    /// The Sessions whose answers are all there and did not go back yet.
    async fn answered_calls(&self) -> StoreResult<Vec<AgentId>>;
}

pub trait PanelStore {
    /// The open panel of this name, brought to what its maker has to show now, or a new one.
    async fn show_panel(&self, now: &PanelContent) -> StoreResult<PanelView>;
    async fn panel(&self, id: crate::id::PanelId) -> StoreResult<Option<PanelView>>;
    /// How it is described from now on, unless that was settled before, and its data described like
    /// that. What was filled in goes on with it, as far as it still fits.
    async fn draw_panel(
        &self,
        id: crate::id::PanelId,
        interface: &str,
        model: &serde_json::Value,
    ) -> StoreResult<PanelView>;
    /// Have it described in another way, with the same data. Nothing that was shown of it before
    /// can be used any more, and all that was filled in stays.
    async fn move_panel(
        &self,
        id: crate::id::PanelId,
        revision: i64,
        interface: &str,
        model: &serde_json::Value,
    ) -> StoreResult<()>;
    /// Put edits of any devices into the draft of a panel, all at once. One that does not count is
    /// refused by itself.
    async fn edit_panel(
        &self,
        id: crate::id::PanelId,
        edits: Vec<DraftEdit>,
    ) -> StoreResult<Vec<StoreResult<DraftView>>>;
    /// Drop what was filled in. Nothing brings it back.
    async fn clear_panel(&self, id: crate::id::PanelId) -> StoreResult<()>;
    async fn allow_panel(
        &self,
        id: crate::id::PanelId,
        allows: Option<&serde_json::Value>,
    ) -> StoreResult<()>;
    /// Those that this Session has open, the oldest first.
    async fn open_panels(&self, session: AgentId) -> StoreResult<Vec<PanelView>>;
    /// The agent of this Session took back those that it calls so. They can still be read.
    async fn close_panels(&self, session: AgentId, names: &[String]) -> StoreResult<()>;
    /// Something is done in a panel as it was at `revision`, which uses that up for everybody.
    /// So does what was filled in, which has to be `draft`.
    async fn use_panel(
        &self,
        id: crate::id::PanelId,
        revision: i64,
        draft: Option<DraftSeen>,
    ) -> StoreResult<()>;
    /// Give each of `buttons` in this panel a number that can be used once.
    async fn show_buttons(
        &self,
        panel: &PanelButton,
        buttons: &[serde_json::Value],
    ) -> StoreResult<Vec<crate::id::ButtonId>>;
    async fn button(&self, id: crate::id::ButtonId) -> StoreResult<PanelButton>;
    /// Use it up, if the panel is still as it was shown. All other buttons that anybody was shown
    /// in it are used up as well.
    async fn press_button(
        &self,
        id: crate::id::ButtonId,
        device: Option<crate::id::DeviceId>,
        draft: Option<DraftSeen>,
    ) -> StoreResult<()>;
}

pub trait FlowStore {
    /// The user has a plugin carry on work after these events.
    async fn add_rule(&self, rule: &Rule) -> StoreResult<RuleView>;
    /// Nothing new begins, and what goes on ends where it is. Its Tasks stay.
    async fn end_rule(&self, rule: crate::id::RuleId) -> StoreResult<()>;
    async fn rules(&self, project: crate::id::ProjectId) -> StoreResult<Vec<RuleView>>;
    /// The last of them, the newest first.
    async fn flows(&self, project: crate::id::ProjectId, most: u32) -> StoreResult<Vec<FlowView>>;
    /// The steps that are due now. Each stays due until something came of it.
    async fn due_flows(&self, most: u32) -> StoreResult<Vec<DueFlow>>;
    /// Says whether it counted: the same step counts once, and only while the plugin and the flow
    /// are what they were.
    async fn step_flow(
        &self,
        flow: crate::id::FlowId,
        revision: i64,
        came: &Stepped,
    ) -> StoreResult<bool>;
    /// The user has a paused one go on, or ends it.
    async fn resolve_flow(
        &self,
        flow: crate::id::FlowId,
        seen: &str,
        go_on: bool,
    ) -> StoreResult<()>;
    /// The oldest of those that this Bot may have tried again now.
    async fn retriable_flows(&self, bot: AgentId, most: u32) -> StoreResult<Vec<Retriable>>;
    /// The Bot whose turn this is has a paused one tried again, once.
    async fn retry_flow(
        &self,
        turn: PhysicalSessionId,
        flow: crate::id::FlowId,
    ) -> StoreResult<Retried>;
}

/// Chat services: what came from there, and what goes there.
pub trait ChannelStore {
    async fn connect_channel(&self, new: &ChannelDraft) -> StoreResult<ChannelView>;
    async fn disconnect_channel(&self, id: crate::id::ConnectorId) -> StoreResult<ChannelView>;
    async fn channel(&self, id: crate::id::ConnectorId) -> StoreResult<ChannelView>;
    async fn channels(&self) -> StoreResult<Vec<ChannelView>>;
    async fn threads(&self) -> StoreResult<Vec<ThreadView>>;
    /// Whether the service can be reached now.
    async fn channel_is(&self, id: crate::id::ConnectorId, error: Option<&str>) -> StoreResult<()>;
    /// How far it was read, for a service that brings no message along that says so.
    async fn channel_at(&self, id: crate::id::ConnectorId, cursor: &str) -> StoreResult<()>;
    /// Keep a message as a suggested Task, or add it to the one of its thread that still waits.
    /// Nothing starts. A message that was delivered before changes nothing.
    async fn intake(
        &self,
        id: crate::id::ConnectorId,
        new: &Incoming,
    ) -> StoreResult<Option<crate::id::WorkItemId>>;
    /// Have the Tasks that wait for this run soon, all that comes until then in one run. What
    /// comes from anybody the user did not name is only suggested, as a message is.
    /// `channel` is as it was when this came. What came for another project is ignored.
    async fn event(&self, channel: &ChannelView, new: &ChannelEvent) -> StoreResult<EventFact>;
    /// The last ones, the newest first.
    async fn events(&self, id: crate::id::ConnectorId, most: u32) -> StoreResult<Vec<EventView>>;
    /// What came last from outside in the projects that this Bot works in, for each of its channels
    /// that tells of events, and only since the channel is for that project.
    async fn heard_by(
        &self,
        bot: AgentId,
        most: u32,
    ) -> StoreResult<Vec<(ChannelView, Vec<EventView>)>>;
    /// Ask the user to let the agent whose turn runs answer the thread its Task came from.
    async fn draft_reply(&self, turn: PhysicalSessionId, text: &str) -> StoreResult<GateId>;
    /// Send what a person wrote. The same key sends it once.
    async fn reply(
        &self,
        key: &str,
        to: crate::id::ChannelBindingId,
        text: &str,
    ) -> StoreResult<MessageView>;
    /// Keep back the parts that were not sent yet.
    async fn cancel_message(&self, id: &str) -> StoreResult<MessageView>;
    /// The user knows that a message did not arrive, or perhaps not. `seen` is as for a Task.
    async fn message_seen(&self, id: &str, seen: &str) -> StoreResult<()>;
    async fn messages(
        &self,
        to: Option<crate::id::ChannelBindingId>,
    ) -> StoreResult<Vec<MessageView>>;
    /// The next part that may go out. The parts for one thread go one after the other.
    async fn next_part(&self, id: crate::id::ConnectorId) -> StoreResult<NextPart>;
    /// Take it, right before it goes out. False if it may not any more.
    async fn claim_part(&self, operation: &str) -> StoreResult<bool>;
    async fn part_is(&self, operation: &str, fact: PartFact) -> StoreResult<()>;
}

/// Sessions whose agents may say something to each other, because a person linked them.
pub trait LinkStore {
    async fn link_sessions(&self, one: AgentId, other: AgentId, on: bool) -> StoreResult<()>;
    async fn linked_sessions(&self, session: AgentId) -> StoreResult<Vec<Linked>>;
    /// Queue a message of the agent whose turn runs, with its name on it. The same key sends it
    /// once. Says whether an answer can come.
    async fn message_session(
        &self,
        turn: PhysicalSessionId,
        key: &str,
        to: AgentId,
        text: &str,
    ) -> StoreResult<bool>;
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Linked {
    pub session_id: crate::id::SessionId,
    pub title: String,
    pub status: String,
    /// It runs in a sandbox. Only a person gives work to one that does not.
    pub listens: bool,
}

/// What Tasks found and delivered, for other work in the same project.
pub trait ResultStore {
    /// Keep a finding with the Task whose turn runs. The same one again is kept once.
    async fn share_finding(
        &self,
        turn: crate::id::PhysicalSessionId,
        new: &NewFinding,
    ) -> StoreResult<Shared>;
    /// The one project whose shared results this turn may read now.
    async fn readable_results(
        &self,
        turn: crate::id::PhysicalSessionId,
        project: Option<crate::id::ProjectId>,
    ) -> StoreResult<crate::id::ProjectId>;
    /// Those of `candidates` that this turn may see now, the newest first. What is left out is not
    /// mentioned.
    async fn shared_results(
        &self,
        turn: crate::id::PhysicalSessionId,
        project: Option<crate::id::ProjectId>,
        candidates: Vec<String>,
        after: Option<String>,
    ) -> StoreResult<ResultPage>;
    /// Exactly this version, also when there is a newer one.
    async fn shared_result(
        &self,
        turn: crate::id::PhysicalSessionId,
        project: Option<crate::id::ProjectId>,
        result: String,
    ) -> StoreResult<SharedResult>;
    /// Every version of every result of a project, for the user.
    async fn results(&self, project: crate::id::ProjectId) -> StoreResult<Vec<OwnedResult>>;
    /// The user says that this version holds, or that the result is wrong in all versions.
    async fn judge_result(
        &self,
        caller: &StoreCaller,
        result: &str,
        holds: bool,
    ) -> StoreResult<()>;
    async fn sharing(&self, project: crate::id::ProjectId) -> StoreResult<Sharing>;
    /// Set whether new Tasks share what they find, and whether agents may read that.
    async fn set_sharing(
        &self,
        caller: &StoreCaller,
        project: crate::id::ProjectId,
        to: (Option<bool>, Option<bool>),
    ) -> StoreResult<Sharing>;
}

/// What an agent wants others to know before its Task is done, or although it failed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewFinding {
    pub title: String,
    pub summary: String,
    /// The finding of the same Task that this is a new version of: exactly its newest version, so
    /// that nobody corrects one that they have not read.
    pub replaces: Option<String>,
    /// The shared results that it builds on, and those it speaks against, by reference. It can also
    /// speak against a note about the project, by its name.
    pub based_on: Vec<String>,
    pub disputes: Vec<String>,
    /// Other Tasks of the same Goal that have to know. They are told once the user lets those that work
    /// for the Goal talk to each other.
    pub tasks: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Shared {
    pub result: String,
    /// Others can see it now.
    pub shared: bool,
}

/// One version of a result, by its reference, and a digest of what it said.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cited {
    pub result: String,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SharedResult {
    pub result: String,
    pub task: String,
    pub kind: String,
    pub title: String,
    pub summary: String,
    /// The user said that it holds.
    pub checked: bool,
    /// Whoever leads work that is based on it thinks that it may be wrong.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub doubted: bool,
    pub digest: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub based_on: Vec<Cited>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disputes: Vec<Cited>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disputed_by: Vec<Cited>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newer: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ResultPage {
    pub items: Vec<SharedResult>,
    /// There is at least one more that may be seen.
    pub has_more: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OwnedResult {
    pub result: String,
    pub task: String,
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub state: String,
    /// Others can see it now.
    pub shared: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Sharing {
    pub share: bool,
    pub read: bool,
}

/// Facts the host can verify without letting an event run anything.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WaitFor {
    Time {
        at: String,
    },
    Completed,
    Merged {
        link: String,
    },
    Event {
        channel: String,
        thread: String,
        event: String,
        /// Only one that came out like this.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
        since: String,
    },
    Workflow {
        flow: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DutyWait {
    pub condition: WaitFor,
    pub until: String,
}

/// Supplied by the host, never taken from model arguments.
#[derive(Clone, Copy, Debug)]
pub enum WaitOrigin {
    Owner(Option<crate::id::DeviceId>),
    Bot(AgentId),
}

/// A Bot wants to look at something again later.
#[derive(Clone, Debug, Serialize)]
pub struct LookLater {
    /// The Goal or the Task that it is for. Without one, the user must have asked.
    pub work: Option<crate::id::WorkItemId>,
    pub project: Option<crate::id::ProjectId>,
    /// In a few words, what it is.
    pub about: String,
    pub wait: DutyWait,
    /// The user asked in this turn to be told.
    pub asked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Looking {
    pub duty_id: String,
    pub work_item_id: String,
    pub until: String,
    /// It looked at the same so often that the user decides whether it goes on.
    pub asks: bool,
}

/// Something that Sei waits for, to have a Bot look then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WaitView {
    pub duty_id: String,
    pub work_item_id: String,
    pub about: Option<String>,
    pub condition: Value,
    pub until: String,
    /// The user asked to be told. Otherwise the Bot wants to look by itself.
    pub asked: bool,
    /// `waits`, `due`, `asks` while the user has to decide, or `stopped`.
    pub state: String,
}

/// Who follows up on what was sent out. Nothing here starts a run of a Goal.
pub trait DutyStore {
    /// Hand one duty the current lead read to the host in the same transaction.
    async fn hand_off_wait(
        &self,
        turn: PhysicalSessionId,
        duty: String,
        wait: DutyWait,
    ) -> StoreResult<String>;
    /// Register an independent reminder. A retry returns the original identity even after delivery.
    async fn follow_up(
        &self,
        key: &str,
        work: crate::id::WorkItemId,
        origin: WaitOrigin,
        wait: DutyWait,
    ) -> StoreResult<String>;
    /// The Bot whose turn this is looks again later, and nobody does until then.
    async fn look_later(
        &self,
        turn: PhysicalSessionId,
        key: &str,
        asked: &LookLater,
    ) -> StoreResult<Looking>;
    /// Wait for it no longer. Returns the work that it was for.
    async fn unwatch(&self, caller: &StoreCaller, key: &str, duty: &str) -> StoreResult<String>;
    /// Watch over `tasks`, parts of `work_item`, before the first of them runs. Its lead is woken
    /// once, when all of them came back, and at once for each that failed. Returns the batch.
    async fn watch_batch(
        &self,
        key: &str,
        work_item: crate::id::WorkItemId,
        tasks: &[crate::id::WorkItemId],
    ) -> StoreResult<String>;
    /// Put one input from Sei in the queue of each lead that something came back to, for all of it
    /// together. A lead whose turn did not follow up is woken again, a few times.
    async fn wake_leads(&self) -> StoreResult<Vec<DutyWake>>;
    /// What is due to be looked at beside the conversation of a Bot that is not `busy` with that.
    async fn beside(&self, busy: Vec<AgentId>) -> StoreResult<Vec<Beside>>;
    async fn beside_over(&self, look: &Beside, end: BesideEnd) -> StoreResult<()>;
    /// The machine slept this long, when no Bot could follow up on anything. No duty runs out for it.
    async fn slept(&self, time: std::time::Duration) -> StoreResult<()>;
    /// What the lead's running turn was woken for, and what it was not shown yet comes first.
    async fn woken_for(&self, turn: PhysicalSessionId) -> StoreResult<Vec<Woken>>;
    /// The turn is shown these duties now. Only these can go on in it, or be dealt with.
    async fn looked(&self, turn: PhysicalSessionId, duties: Vec<String>) -> StoreResult<()>;
    /// The turn says that it dealt with these. They are settled once it ends well and has said
    /// something, or found that a check needs nothing. With `through`, which is what it suggested or
    /// asked, they are settled once that runs or a person can answer it, also if the turn fails.
    /// All others stay open, whatever it says.
    async fn dealt_with(
        &self,
        turn: PhysicalSessionId,
        duties: Vec<String>,
        through: Option<String>,
    ) -> StoreResult<()>;
    /// The turn wants the Task to go on that a person just gave back.
    async fn goes_on(
        &self,
        turn: PhysicalSessionId,
        task: crate::id::WorkItemId,
    ) -> StoreResult<()>;
    /// What turns that ended want to go on.
    async fn to_go_on(&self) -> StoreResult<Vec<GoOn>>;
    /// It goes on with this run, or cannot.
    async fn went_on(&self, duty: &str, run: Option<&str>) -> StoreResult<()>;
}

/// An action towards the outside, as it will be sent. It is stored before anything is sent.
#[derive(Clone, Debug, Serialize)]
pub struct EffectIntent {
    /// Names the action at the other side too, for good.
    pub operation_id: String,
    pub agent_id: AgentId,
    pub task_id: Option<crate::id::WorkItemId>,
    pub run_id: Option<String>,
    pub action: String,
    pub destination: String,
    pub payload: Value,
    /// The answered gate or the standing grant that allows it.
    pub grant_ref: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EffectView {
    pub operation_id: String,
    pub action: String,
    pub destination: String,
    /// `pending`, `sending`, `sent`, `failed`, `unknown`, `dropped` or `withdrawn`.
    pub state: String,
    pub external_ref: Option<String>,
    pub reason: Option<String>,
}

/// What came of asking for the right to send.
#[derive(Clone, Debug, PartialEq)]
pub enum EffectClaim {
    /// Send this now, once.
    Send(Value),
    /// It may no longer be sent, and never was.
    Withdrawn(String),
    /// It was claimed before. Whoever did that may have sent it.
    Taken(String),
}

/// What is known of an action that was claimed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffectFact {
    /// The other side has it, under this reference of its own.
    Arrived(String),
    /// The other side has taken it on under this reference, and has not done it yet.
    Accepted(String),
    /// The other side never got it, or refused it.
    NeverArrived(String),
    /// Nobody knows.
    Unknown(String),
}

/// What a Session wants to do outside right now, before anything allows it.
#[derive(Clone, Debug)]
pub struct Wish {
    pub project_id: crate::id::ProjectId,
    pub agent_id: AgentId,
    pub operation_id: String,
    pub action: String,
    pub destination: String,
    pub payload: Value,
    /// In words, for the person who may be asked.
    pub what: String,
}

#[derive(Clone, Debug)]
pub enum Permit {
    /// The project or an approval allows it.
    Go(Box<EffectIntent>),
    /// This gate waits for an answer.
    Ask(crate::id::GateId),
    No(&'static str),
}

/// Actions towards the outside. Whether one was sent is looked up at the other side after a
/// crash; it is never sent a second time.
pub trait EffectStore {
    /// Find what allows `wish`, for a turn that runs now. If nothing does, a gate is opened for
    /// exactly this, or the one that is open already is returned.
    async fn permit(&self, wish: &Wish) -> StoreResult<Permit>;
    /// Where the code is that this Session works on.
    async fn code_of(&self, session: AgentId) -> StoreResult<std::path::PathBuf>;
    /// All that is not settled, oldest first. Nothing changes.
    async fn open_effects(&self) -> StoreResult<Vec<EffectView>>;
    /// Store the intent. The same one again changes nothing and says where it stands.
    async fn intend(&self, intent: &EffectIntent) -> StoreResult<EffectView>;
    /// Check once more that it is allowed, and take the only right to send it.
    async fn claim_effect(&self, operation_id: &str) -> StoreResult<EffectClaim>;
    /// It will not be sent any more. Only one that nobody has claimed can be withdrawn.
    async fn withdraw_effect(&self, operation_id: &str, why: &str) -> StoreResult<EffectView>;
    /// Returns where it stands afterwards. That it arrived is final, however late it is known.
    async fn settle_effect(&self, operation_id: &str, fact: EffectFact) -> StoreResult<EffectView>;
    /// After a restart: what an earlier process may have sent is unknown now. Returns all that
    /// is not settled, oldest first.
    async fn unsettled_effects(&self) -> StoreResult<Vec<EffectView>>;
}

/// A conversation taken over from a vendor CLI's own session file.
#[derive(Clone, Debug)]
pub struct SessionImport {
    pub idempotency_key: String,
    /// What was asked for, which a retry must repeat. What the file held is a result.
    pub request: Value,
    pub workspace_id: crate::id::WorkspaceId,
    /// Which Bot of the project the Session belongs to. `None` is its Coordinator.
    pub bot: Option<AgentId>,
    pub title: String,
    pub choice: Choice,
    /// Where it came from and what was lost, without any of its text.
    pub source: Value,
    /// The vendor's own ID of the session.
    pub native_id: Option<String>,
    /// In order, each call directly followed by its result.
    pub events: Vec<crate::transcript::Event>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Imported {
    pub session_id: crate::id::SessionId,
    pub workspace_id: crate::id::WorkspaceId,
    pub operation_id: EventId,
    pub events: u64,
    pub source: Value,
}

/// A Session's own conversation, as its history holds it now.
#[derive(Debug, Default)]
pub struct Conversation {
    pub events: Vec<crate::transcript::Event>,
    pub loss: crate::event::LossManifest,
}

/// Conversations that come from, or go to, a vendor CLI's own session file.
pub trait NativeStore {
    /// What this key's import made, if it was already done.
    async fn imported(
        &self,
        caller: &StoreCaller,
        key: &str,
        request: &Value,
    ) -> StoreResult<Option<Imported>>;
    /// A new Session at rest that starts with this history. Nothing in it is an instruction,
    /// an approval or work to do, and nobody here is named as its author.
    async fn import_session(
        &self,
        caller: &StoreCaller,
        new: SessionImport,
    ) -> StoreResult<Imported>;
    /// The main conversation since the last reset, without inputs that were taken back or that
    /// nobody saw the end of. Sealed history is read too.
    async fn conversation(&self, session: AgentId) -> StoreResult<Conversation>;
}

/// A new specialist Bot. It is the same Bot wherever it is created from.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BotDraft {
    #[serde(skip)]
    pub idempotency_key: String,
    /// What it is addressed by, as `@slug`.
    pub slug: String,
    pub title: String,
    /// What it answers and does. It turns down everything else.
    pub specialty: String,
    /// The only projects it may propose work in. None means it only answers.
    pub projects: Vec<crate::id::ProjectId>,
    pub choice: Option<Choice>,
}

/// What an Owner changes about a Bot.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BotChange {
    /// What its next turns, and the work it delegates, run on. Ends what it may start by itself,
    /// unless the user allowed that on this as well.
    Choose(Choice),
    Projects {
        bind: Vec<crate::id::ProjectId>,
        unbind: Vec<crate::id::ProjectId>,
    },
    /// It may read what work in these projects handed in, if that is a part of a Goal that it leads.
    /// Nothing else there: not what was said, nor the code, nor may it suggest anything.
    Evidence {
        add: Vec<crate::id::ProjectId>,
        remove: Vec<crate::id::ProjectId>,
    },
    /// It may start single Tasks of this project without asking, on any of these, or else on what
    /// it has now. Each holds only for where that sends what it is told now.
    AllowDispatch {
        project_id: crate::id::ProjectId,
        max_open: u32,
        days: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        on: Vec<Choice>,
    },
    /// It may have each paused work of a plugin in this project tried again once, on the model it
    /// has now.
    AllowPluginRetry {
        project_id: crate::id::ProjectId,
        days: u32,
    },
    /// The Sessions that work for it in this project may have others look into something, each
    /// within this budget, while they wait. Those may not do so again.
    AllowDelegation {
        project_id: crate::id::ProjectId,
        max_open: u32,
        /// Also run something, in a sandbox.
        tries: bool,
        budget: crate::policy::Budget,
        days: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        on: Vec<Choice>,
    },
    /// Nothing starts by itself on this any more. What else was allowed stays as it is.
    NotOn {
        project_id: crate::id::ProjectId,
        choice: Choice,
    },
    /// Ends all of these.
    ProposeFirst {
        project_id: crate::id::ProjectId,
    },
    /// Sei may start this Bot over once it saw it fail again and again, for so many days, or no
    /// longer.
    Restart {
        days: Option<u32>,
    },
    /// It may look up what was said and done in the runs of this Task, or no longer.
    ReadTask {
        task_id: crate::id::WorkItemId,
        allow: bool,
    },
    /// A permission that an emergency stop suspended holds again.
    Restore {
        grant_id: String,
    },
    Pause,
    Resume,
}

/// What a Bot may start in a project without asking.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DispatchGrant {
    pub id: String,
    pub project_id: crate::id::ProjectId,
    pub model: String,
    /// Only for starting Tasks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_open: Option<u32>,
    /// Only for delegation: whether that may run something, and what each may use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tries: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<crate::policy::Budget>,
    /// What it holds for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub on: Vec<Route>,
    pub expires_at: String,
    /// Why it no longer holds, if it does not.
    pub revoked_reason: Option<String>,
}

/// That Sei may start one Bot over without asking.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RestartGrant {
    pub id: String,
    pub model: String,
    pub expires_at: String,
    /// Why it no longer holds, if it does not.
    pub revoked_reason: Option<String>,
}

/// What `@sei` suggests to do about the Bots, for the owner to decide.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotPlan {
    Create(BotDraft),
    Choose { bot: AgentId, choice: Choice },
    Pause { bot: AgentId },
}

/// Something that `@sei` wants looked into apart from its conversation.
#[derive(Clone, Debug)]
pub struct LookInto {
    pub gate_id: crate::id::GateId,
    pub sei: AgentId,
    /// The Bot or Session whose history is read.
    pub about: AgentId,
    pub question: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BotView {
    pub id: AgentId,
    pub slug: String,
    pub title: String,
    pub role: crate::schema::BotRole,
    pub specialty: Option<String>,
    pub status: String,
    pub paused_at: Option<String>,
    pub projects: Vec<crate::id::ProjectId>,
    pub choice: Option<Choice>,
    pub dispatch: Vec<DispatchGrant>,
    /// Where it may have paused work of plugins tried again.
    pub plugin_retry: Vec<DispatchGrant>,
    pub delegation: Vec<DispatchGrant>,
    /// Whether it may be started over by itself.
    pub restart: Option<RestartGrant>,
    /// Tasks it proposed that wait for an answer.
    pub proposals: Vec<crate::id::WorkItemId>,
    /// Tasks whose history it may read.
    pub reads: Vec<crate::id::WorkItemId>,
    /// Projects where it may only read what was handed in for a Goal that it leads.
    pub evidence: Vec<crate::id::ProjectId>,
    /// Its model is given only what came after this event of its history, 0 for all.
    pub context_reset_seq: i64,
}

/// A Task that a Bot suggests during its turn.
#[derive(Clone, Debug, Serialize)]
pub struct Proposal {
    pub project_id: crate::id::ProjectId,
    pub title: String,
    pub objective: Option<String>,
    pub done_when: Option<String>,
    /// The check it came of, if the Bot was woken for several.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<crate::id::WorkItemId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<Subject>,
    /// Whom to give it to at the same time, which needs a budget.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub race: Vec<Choice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<crate::policy::Budget>,
    /// What the user said to this Bot that the Task goes back to, word for word.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quotes: Vec<String>,
    /// The shared results that the Task works from, each in exactly this version.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
    #[serde(skip_serializing_if = "How::is_plain")]
    pub how: How,
    /// The Goal it is for, which this Bot leads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<crate::id::WorkItemId>,
    /// It is a Goal itself, and groups work of its own.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub as_goal: bool,
}

/// How far an emergency stop reaches. A project that is paused is stopped in the same way.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "scope")]
pub enum StopScope {
    Space,
    Goal { goal_id: crate::id::WorkItemId },
    Project { project_id: crate::id::ProjectId },
}

/// A turn that was at work when an emergency stop was set.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StoppedTurn {
    pub session_id: crate::id::SessionId,
    pub turn: PhysicalSessionId,
    pub title: String,
    /// `stopped` once its own process said how it ended, `unknown` if nobody saw that, and
    /// `stopping` until then.
    pub state: String,
}

/// A permission that an emergency stop suspended.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SuspendedGrant {
    pub id: String,
    pub bot_id: AgentId,
    pub project_id: Option<crate::id::ProjectId>,
    pub kind: String,
    /// What it allows: a kind of Task, or an action.
    pub allows: String,
    pub expires_at: String,
}

/// An emergency stop that is in force, and what is known of the work it found.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StopView {
    #[serde(flatten)]
    pub scope: StopScope,
    pub at: String,
    pub turns: Vec<StoppedTurn>,
    /// Actions towards the outside that were open then or since. `pending` ones are held.
    pub outside: Vec<EffectView>,
    /// Only a stop of the whole Space suspends any. None comes back unless it is named.
    pub suspended: Vec<SuspendedGrant>,
}

/// The emergency stop. It is stored before anybody is told that it holds.
pub trait StopStore {
    async fn stop(
        &self,
        caller: &StoreCaller,
        key: &str,
        scope: StopScope,
    ) -> StoreResult<StopView>;
    /// End the stop that was set `at` this time, and let the named permissions hold again.
    async fn release(
        &self,
        caller: &StoreCaller,
        key: &str,
        scope: StopScope,
        at: &str,
        restore: &[String],
    ) -> StoreResult<()>;
    /// Whether a stop keeps this Session or Bot from taking a turn.
    async fn stopped(&self, agent: AgentId) -> StoreResult<bool>;
    /// Whether a stop holds back what is done for this Task or Goal.
    async fn work_stopped(&self, id: crate::id::WorkItemId) -> StoreResult<bool>;
    /// Every stop in force, that of the Space first.
    async fn stops(&self) -> StoreResult<Vec<StopView>>;
}

/// What the host decided about the proposals of a turn that ended.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Proposed {
    /// Approved by the rules alone. A run may start.
    pub ready: Option<crate::id::WorkItemId>,
    /// Approved because the user lets this Bot or this check start what it suggests.
    pub granted: Vec<crate::id::WorkItemId>,
    pub waiting: Vec<crate::id::WorkItemId>,
}

/// Bots: who they are, where they may work, and what they suggest.
/// What came of a wish to tidy up a Bot's notes.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Tidied {
    pub version: i64,
    /// Notes that the Bot no longer knows.
    pub out: usize,
    /// Notes that it only looks up now.
    pub moved: usize,
    /// Notes that came of what its owner said.
    pub added: usize,
    /// What was not done, and why.
    pub refused: Vec<String>,
}

/// What a Bot's notes are tidied up from.
#[derive(Clone, Debug, Default)]
pub struct Untidy {
    pub memory: crate::memory::Memory,
    /// What its owner said to it since the last time, oldest first.
    pub said: Vec<OwnerSaid>,
    /// The last one of these.
    pub through: i64,
    /// The last erasure.
    pub erased: i64,
    pub within: Within,
}

#[derive(Clone, Debug)]
pub struct OwnerSaid {
    pub turn: String,
    pub at: String,
    pub text: String,
}

/// What a Bot is for and what it noted, in all versions.
/// What went through Sei to the model during one turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Calls {
    pub count: u32,
    pub failed: u32,
    /// Until the first byte of each answer, in all.
    pub waited_ms: u64,
}

pub trait TraceStore {
    /// The newest runs and turns of a Task or Session, or the one run that is named.
    async fn traces(&self, of: &str, limit: u32) -> StoreResult<Vec<crate::trace::Trace>>;
    /// The number of the newest row of what was used.
    async fn spent_last(&self) -> StoreResult<i64>;
    /// What was used since the row after `after`, each with that row's number. Settled turns only.
    /// The one that ended its run comes with the run.
    async fn spent_after(
        &self,
        after: i64,
        limit: u32,
    ) -> StoreResult<Vec<(i64, crate::trace::Trace)>>;
}

/// What may be handed to a model as examples.
#[derive(Clone, Debug, Default)]
pub struct Corpus {
    /// Whose Task was completed.
    pub sessions: Vec<AgentId>,
    /// The better and the worse of two that had the same Task, start and check, as somebody chose.
    pub pairs: Vec<(AgentId, AgentId)>,
    /// How many Sessions are not in it, by reason.
    pub left_out: std::collections::BTreeMap<String, u64>,
    /// How many purges there were before it was made.
    pub purges: i64,
}

pub trait CorpusStore {
    async fn corpus(&self, project: Option<crate::id::ProjectId>) -> StoreResult<Corpus>;
    /// Refused while a purge is under way.
    async fn purges(&self) -> StoreResult<i64>;
}

pub trait ReplayStore {
    /// Go through a Session's history again. Reads only, and asks nobody.
    async fn replay(&self, session: AgentId) -> StoreResult<crate::trace::Replay>;
}

pub trait MemoryStore {
    /// All of it as it is now, or as it was at a version.
    async fn memory(
        &self,
        bot: AgentId,
        version: Option<i64>,
    ) -> StoreResult<crate::memory::Memory>;
    /// What the Bot is told of it: not what is only for a project it no longer works in, or that is
    /// not `within`.
    async fn memory_for(&self, bot: AgentId, within: Within) -> StoreResult<crate::memory::Memory>;
    /// Every note there ever was and that was not erased, oldest first.
    async fn memory_history(&self, bot: AgentId) -> StoreResult<Vec<crate::memory::Note>>;
    async fn change_memory(
        &self,
        caller: &StoreCaller,
        key: &str,
        bot: AgentId,
        change: &crate::memory::MemoryChange,
    ) -> StoreResult<crate::memory::Memory>;
    /// Keep what the Bot of this running turn wants to know later: what the user said, or what a
    /// result of its Tasks shows. What it only takes to be so, and what is other than the user said,
    /// the user is asked about.
    async fn remember(
        &self,
        turn: PhysicalSessionId,
        wanted: crate::memory::Wanted,
    ) -> StoreResult<crate::memory::Noted>;
    /// The Bot is told this at the start of a conversation. In one that goes on in `native_session`, only
    /// what is new since its last turn there is returned, and nothing in front of a command.
    async fn tell(
        &self,
        turn: PhysicalSessionId,
        native_session: Option<String>,
        told: crate::memory::Told,
        input: &str,
    ) -> StoreResult<Option<crate::memory::News>>;
    /// The Bot's turn is about to read what these Tasks did.
    async fn read_tasks(
        &self,
        turn: PhysicalSessionId,
        tasks: Vec<crate::id::WorkItemId>,
    ) -> StoreResult<()>;
    /// A specialist's notes are tidied up for each project by itself, so that nothing of one gets into
    /// those of another: for each with something new, or if there is none, with any notes.
    async fn tidied_apart(&self, bot: AgentId) -> StoreResult<Vec<Within>>;
    /// What there is to tidy up.
    async fn untidy(&self, bot: AgentId, within: Within) -> StoreResult<Untidy>;
    /// Do of a model's wishes what may be done. `None`, and nothing done, if the notes changed or
    /// something was erased since `from` was read.
    async fn tidy_memory(
        &self,
        bot: AgentId,
        from: Untidy,
        wishes: Vec<serde_json::Value>,
    ) -> StoreResult<Option<Tidied>>;
    /// The Bots whose notes are tidied up now, `minute` minutes into the local day, and in how many
    /// minutes the next one is. Only where something new was said or noted.
    async fn to_tidy(&self, minute: u32) -> StoreResult<(Vec<AgentId>, Option<u32>)>;
    /// It did not work, or with `None` only not now.
    async fn not_tidied(&self, bot: AgentId, why: Option<String>) -> StoreResult<()>;
    /// The owner wants it tried once more after it failed too often, or never again by itself.
    async fn tidies(&self, bot: AgentId, on: bool) -> StoreResult<()>;
}

/// The Markdown files of Bots. Without a Bot they are the shared ones.
pub trait FileStore {
    async fn files(&self, bot: Option<AgentId>) -> StoreResult<crate::files::Files>;
    /// Version 0 if there never was one.
    async fn file(
        &self,
        bot: Option<AgentId>,
        path: &str,
        version: Option<i64>,
    ) -> StoreResult<crate::files::BotFile>;
    /// Every version there was, oldest first.
    async fn file_history(
        &self,
        bot: Option<AgentId>,
        path: &str,
    ) -> StoreResult<Vec<crate::files::BotFile>>;
    async fn change_file(
        &self,
        caller: &StoreCaller,
        key: &str,
        bot: Option<AgentId>,
        path: &str,
        change: &crate::files::FileChange,
    ) -> StoreResult<crate::files::BotFile>;
    /// For the Bot of this running turn, if it may read it now.
    async fn open_file(
        &self,
        turn: PhysicalSessionId,
        path: &str,
    ) -> StoreResult<crate::files::BotFile>;
    /// Ask the owner for another text of AGENTS.md or SOUL.md. It takes the place of an earlier
    /// suggestion for the same file.
    async fn suggest_rules(
        &self,
        turn: PhysicalSessionId,
        path: &str,
        text: &str,
        why: &str,
    ) -> StoreResult<()>;
    /// Take the suggestion over, unless the file was changed since, or drop it.
    async fn answer_rules(&self, id: &str, take: bool) -> StoreResult<()>;
}

pub trait BotStore {
    async fn create_bot(&self, caller: &StoreCaller, draft: &BotDraft) -> StoreResult<BotView>;
    /// Every Bot, or only the one with this ID or slug.
    async fn bots(&self, only: Option<&str>) -> StoreResult<Vec<BotView>>;
    async fn change_bot(
        &self,
        caller: &StoreCaller,
        key: &str,
        bot: AgentId,
        change: &BotChange,
    ) -> StoreResult<BotView>;
    /// What a Bot's running turn has to be told in front of its `input`, once its vendor replaced
    /// the conversation by a summary: all that is still open. It is on record then.
    async fn remind(&self, turn: PhysicalSessionId, input: &str) -> StoreResult<Option<String>>;
    /// Have a Bot started over that Sei saw fail, if its owner allowed it. Only for `@sei`.
    async fn restart_bot(&self, turn: PhysicalSessionId, bot: AgentId) -> StoreResult<()>;
    /// Ask the owner for a new Bot, or for another state of one. Only for `@sei`.
    async fn plan_bot(
        &self,
        turn: PhysicalSessionId,
        plan: BotPlan,
    ) -> StoreResult<crate::id::GateId>;
    /// Have something looked into, for the owner to read. Only for `@sei`.
    async fn look_into(
        &self,
        turn: PhysicalSessionId,
        about: AgentId,
        question: &str,
    ) -> StoreResult<crate::id::GateId>;
    /// What nobody has looked into yet.
    async fn to_look_into(&self) -> StoreResult<Vec<LookInto>>;
    /// What came of it, or why nothing did.
    async fn looked_into(
        &self,
        gate: crate::id::GateId,
        answer: Result<String, String>,
    ) -> StoreResult<()>;
    /// The parts of its Goals that others lead, as far as it may read what they hand in, and as far as a
    /// context of `within` may hold that.
    async fn led_elsewhere(&self, bot: AgentId, within: Within) -> StoreResult<Vec<LedElsewhere>>;
    /// Sessions of the Bot and its own conversation that still take a turn.
    async fn at_work_for(&self, bot: AgentId) -> StoreResult<Vec<AgentId>>;
    /// Add to a Task of the Bot what the user has just said about it, word for word.
    async fn add_to_task(
        &self,
        turn: PhysicalSessionId,
        task: crate::id::WorkItemId,
        quotes: Vec<String>,
    ) -> StoreResult<()>;
    /// Let a Task of the Bot work from exactly these versions, if the Bot may start such Tasks itself.
    async fn choose_results(
        &self,
        turn: PhysicalSessionId,
        task: crate::id::WorkItemId,
        uses: Vec<String>,
    ) -> StoreResult<()>;
    /// The Bot has reason to think that a result is wrong that its Tasks work from, or no longer.
    async fn doubt_result(
        &self,
        turn: PhysicalSessionId,
        result: String,
        why: Option<String>,
    ) -> StoreResult<()>;
    /// Keep a suggestion of the Bot's running turn as a draft. The same key gives the same one.
    async fn propose(
        &self,
        turn: PhysicalSessionId,
        key: &str,
        proposal: &Proposal,
    ) -> StoreResult<crate::id::WorkItemId>;
    /// All that people said in a Bot's turn.
    async fn said_in(&self, turn: PhysicalSessionId) -> StoreResult<Vec<String>>;
    /// Decide what a Bot's turn that ended may start without asking. `named` are the projects
    /// that the person's own words named. The model has no say in it.
    async fn settle_proposals(
        &self,
        turn: PhysicalSessionId,
        named: Vec<crate::id::ProjectId>,
    ) -> StoreResult<Proposed>;
    /// The last words of the last ended run of each Task the Bot is in charge of, by the run's
    /// own vendor session, and how Sei's own check of it ended. What came before a reset, or was
    /// purged, is not among them, and what was found about all of a Goal only as far as `within` holds it.
    async fn reports(
        &self,
        bot: AgentId,
        within: Within,
    ) -> StoreResult<std::collections::HashMap<String, RunReport>>;
}

/// Snapshots of a workspace's code, one numbered series per workspace and agent.
pub trait CheckpointStore {
    /// Record a snapshot as the next in its series, after the one before it.
    async fn record_checkpoint(&self, new: NewCheckpoint)
    -> StoreResult<crate::schema::Checkpoint>;
    async fn find_checkpoint(
        &self,
        id: crate::id::CheckpointId,
    ) -> StoreResult<crate::schema::Checkpoint>;
    /// A workspace's snapshots, oldest first, without those that a purge took out of use.
    async fn checkpoints(
        &self,
        workspace: crate::id::WorkspaceId,
    ) -> StoreResult<Vec<crate::schema::Checkpoint>>;
    /// Those that a purge took out of use, and whose content is still there.
    async fn discarded_checkpoints(&self) -> StoreResult<Vec<crate::schema::Checkpoint>>;
    /// The Git refs of a snapshot that a purge took out of use are gone.
    async fn checkpoint_removed(&self, id: crate::id::CheckpointId) -> StoreResult<()>;
    /// Record how a rollback ended on its protection snapshot, and a `checkpoint` fact on the
    /// agent's timeline in the same transaction.
    async fn settle_rollback(
        &self,
        protection: crate::id::CheckpointId,
        outcome: Value,
    ) -> StoreResult<()>;
}

/// Whom the user lets talk to each other: the coordinators of two projects, or all that work for a Goal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TalkBetween {
    Projects(crate::id::ProjectId, crate::id::ProjectId),
    Goal(crate::id::WorkItemId),
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TalkGrant {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal_title: Option<String>,
    /// Each with its `id` and `name`.
    pub projects: Vec<serde_json::Value>,
    pub since: String,
}

/// What one agent tells or asks another.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Say {
    /// An agent, or a Task, which stands for whoever has it.
    pub to: String,
    pub text: String,
    /// Results that both may read.
    pub results: Vec<String>,
    pub ask: bool,
    /// Go on only when it is settled.
    pub wait: bool,
    /// How long a question is open.
    pub minutes: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uttered {
    pub id: String,
    pub state: String,
}

/// A question of one agent to another, to be answered by itself.
#[derive(Clone, Debug, PartialEq)]
pub struct ToAnswer {
    pub to: crate::id::AgentId,
    pub name: String,
    pub asker: String,
    pub grant: String,
    /// Who began to ask, and for which Task or Goal: they pay for it.
    pub payer: crate::id::AgentId,
    pub for_work: Option<crate::id::WorkItemId>,
    pub question: Question,
    /// All that it may be answered from.
    pub material: serde_json::Value,
    /// Whom it can be passed on to, with their names.
    pub others: Vec<(String, String)>,
    pub choice: Option<Choice>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub id: String,
    pub from: String,
    pub text: String,
    /// What came of it where it was passed on.
    pub heard: Vec<serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AnswerEnd {
    Said(Answered),
    /// A usage limit, or the machine slept.
    NotNow,
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Answered {
    /// It is an answer, and not why there is none.
    pub can: bool,
    pub text: String,
    /// The results that it is from.
    pub used: Vec<String>,
    /// Whom to ask instead, and what.
    pub pass_on: Option<(String, String)>,
}

/// What agents tell and ask each other, as far as the user lets them. It is never the word of a
/// person, gives no right and starts no work.
pub trait TalkStore {
    /// Without `really` it only says what that would be.
    async fn let_talk(&self, between: TalkBetween, really: bool) -> StoreResult<TalkGrant>;
    /// They may not any more, from this moment on. Returns what is not over or was not read yet: whether
    /// each `stays` because of something else that the user allowed. Without `really` nothing changes.
    async fn end_talk(&self, grant: &str, really: bool) -> StoreResult<Vec<serde_json::Value>>;
    /// What is allowed, and the newest messages, in one project or in all.
    async fn talks(
        &self,
        project: Option<crate::id::ProjectId>,
    ) -> StoreResult<(Vec<TalkGrant>, Vec<serde_json::Value>)>;
    /// Whom this turn can reach, what they are at, and what it was not told yet.
    async fn team(&self, turn: crate::id::PhysicalSessionId) -> StoreResult<serde_json::Value>;
    /// What it was not told yet. `tell`: it is, by this.
    async fn team_news(
        &self,
        turn: crate::id::PhysicalSessionId,
        tell: bool,
    ) -> StoreResult<Option<serde_json::Value>>;
    async fn say(
        &self,
        turn: crate::id::PhysicalSessionId,
        key: &str,
        what: &Say,
    ) -> StoreResult<Uttered>;
    /// Returns how the question ended.
    async fn call_off(
        &self,
        turn: crate::id::PhysicalSessionId,
        question: &str,
    ) -> StoreResult<String>;
    /// Whether an answer to it is still of use, if only as a late one.
    async fn still_asked(&self, question: &str) -> StoreResult<bool>;
    async fn open_result(
        &self,
        turn: crate::id::PhysicalSessionId,
        result: &str,
    ) -> StoreResult<serde_json::Value>;
    /// The questions that it is time for, but none for those that answer already.
    async fn to_answer(&self, busy: Vec<crate::id::AgentId>) -> StoreResult<Vec<ToAnswer>>;
    async fn answered(&self, asked: &ToAnswer, end: AnswerEnd) -> StoreResult<()>;
    /// The Bots that wait for a turn because something they asked is settled.
    async fn woken_by_talk(&self) -> StoreResult<Vec<crate::id::AgentId>>;
}
