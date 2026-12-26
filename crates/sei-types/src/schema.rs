//! Domain records and values shared by the runtime and its clients.

use crate::{id::*, policy::Policy};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Ordinary events retain this write format until their own payload contract changes.
pub const SCHEMA_VERSION: u32 = 1;
pub const HANDOFF_PROOF_VERSION: u32 = 2;
pub const DISPATCH_INTENT_VERSION: u32 = 3;
pub const TERMINAL_PAUSE_VERSION: u32 = 4;
pub const RETRY_INTENT_VERSION: u32 = 5;
pub const SUPPORTED_MAX_SCHEMA_VERSION: u32 = RETRY_INTENT_VERSION;

pub fn supports_event_version(kind: &str, version: u64) -> bool {
    match version {
        1 => TimelineEventKind::deserialize(serde_json::Value::String(kind.into())).is_ok(),
        2 => kind == "handoff",
        3..=5 => kind == "execution.observed",
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineEventKind {
    #[serde(rename = "message.user")]
    MessageUser,
    #[serde(rename = "message.assistant")]
    MessageAssistant,
    #[serde(rename = "message.system")]
    MessageSystem,
    #[serde(rename = "message.thinking")]
    MessageThinking,
    Plan,
    #[serde(rename = "tool.call")]
    ToolCall,
    #[serde(rename = "tool.result")]
    ToolResult,
    #[serde(rename = "execution.observed")]
    ExecutionObserved,
    Error,
    #[serde(rename = "gate.opened")]
    GateOpened,
    #[serde(rename = "gate.resolved")]
    GateResolved,
    #[serde(rename = "bot.wake")]
    BotWake,
    #[serde(rename = "input.withdrawn")]
    InputWithdrawn,
    Compaction,
    Context,
    #[serde(rename = "context.reset")]
    ContextReset,
    #[serde(rename = "native.confirmed")]
    NativeConfirmed,
    Handoff,
    #[serde(rename = "branch.created")]
    BranchCreated,
    #[serde(rename = "branch.ended")]
    BranchEnded,
    Checkpoint,
    Correction,
    #[serde(rename = "provider.unhandled")]
    ProviderUnhandled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostKind {
    Local,
    RemoteDaemon,
    Ssh,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostStatus {
    Online,
    Offline,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostActiveTransport {
    Local,
    Lan,
    Tailscale,
    Ssh,
    E2eeRelay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferState {
    Normal,
    Exporting,
    Frozen,
    Recovering,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    Ios,
    Android,
    Desktop,
    Web,
    Cli,
    Companion,
    Worker,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceRole {
    Owner,
    Admin,
    Member,
    Observer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingMethod {
    QrOffer,
    CliToken,
    LocalApproval,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceTransport {
    Local,
    Lan,
    Tailscale,
    Ssh,
    E2eeRelay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevocationReason {
    LostDevice,
    ManualRevoke,
    Rotated,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    Git,
    Subdir,
    MultiRepo,
    Folder,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectDefaultVisibility {
    Restricted,
    ProjectShared,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectDefaultIsolation {
    Local,
    Worktree,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectHostSetupState {
    Ready,
    SettingUp,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutKind {
    LocalCheckout,
    Directory,
    Worktree,
    TaskFolder,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceTriageStatus {
    Active,
    Settled,
    Archived,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalLinkProvider {
    Github,
    Gitlab,
    Gitea,
    Linear,
    Jira,
    Custom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalLinkKind {
    Pr,
    Mr,
    Issue,
    Doc,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalLinkState {
    Open,
    Draft,
    Merged,
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Session,
    Bot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotRole {
    SpaceCoordinator,
    ProjectCoordinator,
    Specialist,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Idle,
    Running,
    WaitingGate,
    Paused,
    Error,
    Archived,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhysicalSessionHandoffStrategy {
    None,
    FullRecentBudget,
    CheckpointFork,
    DailyRollover,
    DeltaSinceLastSeen,
    NativeImport,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhysicalSessionStatus {
    Delivering,
    Active,
    Expired,
    Closed,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiaryChannel {
    SeiUi,
    Cli,
    Slack,
    Telegram,
    Discord,
    Lark,
    Github,
    Linear,
    Email,
    Webhook,
    Task,
    Subagent,
    Acp,
    Mcp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustRole {
    Owner,
    Member,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    User,
    Agent,
    Bot,
    Tool,
    System,
    External,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointKind {
    Baseline,
    TurnEnd,
    PreRollback,
    Manual,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointStatus {
    Ready,
    Stale,
    Missing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateKind {
    Permission,
    Approval,
    Question,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateStatus {
    Pending,
    Approved,
    Denied,
    Expired,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkItemKind {
    Task,
    Goal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkItemLifecycle {
    Open,
    Completing,
    Completed,
    Parked,
    Archived,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkItemPlanStatus {
    Draft,
    Ready,
    NeedsInput,
    Rejected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkItemTriggerKind {
    None,
    Cron,
    Interval,
    Once,
    Email,
    Pr,
    Ci,
    Webhook,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkItemOutcomeKind {
    Answer,
    Proposal,
    Implementation,
    Partial,
    Blocked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkItemVisibility {
    Restricted,
    ProjectShared,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceSurfaceKind {
    Terminal,
    Files,
    Diff,
    Preview,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueItemUrgency {
    Queued,
    Steer,
    Interrupt,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueItemStatus {
    Pending,
    Paused,
    Dispatched,
    Recalled,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcIdempotencyReceiptKind {
    Rpc,
    WebhookReplay,
    PurgeOutbox,
    RunLifetime,
    TaskSubmit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcIdempotencyReceiptState {
    Pending,
    Completed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Host {
    pub id: HostId,
    pub name: String,
    pub kind: HostKind,
    pub endpoints_json: Value,
    pub relay_url: Option<String>,
    pub endpoint_id: Option<String>,
    pub signing_public_key: Option<String>,
    pub platform_json: Option<Value>,
    pub status: HostStatus,
    pub active_transport: Option<HostActiveTransport>,
    pub last_seen_at: Option<String>,
    pub created_at: String,
    pub deleted_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpaceState {
    pub singleton: i64,
    pub space_id: SpaceId,
    pub space_generation: i64,
    pub primary_host_id: Option<HostId>,
    pub estop_at: Option<String>,
    pub transfer_state: TransferState,
    pub updated_at: String,
}

/// A grant authorizes one operation in one resource scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceGrant {
    pub permission: Permission,
    pub target: GrantTarget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantTarget {
    Space(SpaceId),
    Project(ProjectId),
    Agent(AgentId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Permission {
    #[serde(rename = "daemon.read")]
    DaemonRead,
    #[serde(rename = "daemon.manage")]
    DaemonManage,
    #[serde(rename = "access.manage")]
    AccessManage,
    #[serde(rename = "workspace.read")]
    WorkspaceRead,
    #[serde(rename = "workspace.write")]
    WorkspaceWrite,
    #[serde(rename = "workspace.manage")]
    WorkspaceManage,
    #[serde(rename = "automation.manage")]
    AutomationManage,
    #[serde(rename = "gate.approve")]
    GateApprove,
    #[serde(rename = "terminal.read")]
    TerminalRead,
    #[serde(rename = "terminal.write")]
    TerminalWrite,
    #[serde(rename = "plugin.manage")]
    PluginManage,
    /// Give access on to another device, never more than its own.
    #[serde(rename = "access.delegate")]
    AccessDelegate,
    /// What acts on the Space's machine itself: its settings, files, tools and other machines.
    #[serde(rename = "system.control")]
    SystemControl,
    /// Permanently purge history. No other permission or role implies it.
    #[serde(rename = "history.purge")]
    HistoryPurge,
}

impl Permission {
    pub const ALL: [Self; 14] = [
        Self::DaemonRead,
        Self::DaemonManage,
        Self::AccessManage,
        Self::WorkspaceRead,
        Self::WorkspaceWrite,
        Self::WorkspaceManage,
        Self::AutomationManage,
        Self::GateApprove,
        Self::TerminalRead,
        Self::TerminalWrite,
        Self::PluginManage,
        Self::AccessDelegate,
        Self::SystemControl,
        Self::HistoryPurge,
    ];

    /// Whether it means something for one project or Session, and not only for the whole Space.
    pub fn has_parts(self) -> bool {
        matches!(
            self,
            Self::WorkspaceRead
                | Self::WorkspaceWrite
                | Self::GateApprove
                | Self::TerminalRead
                | Self::TerminalWrite
                | Self::AccessDelegate
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PairedDevice {
    pub id: DeviceId,
    pub host_id: HostId,
    pub member_id: String,
    pub label: String,
    pub device_kind: DeviceKind,
    pub endpoint_id: String,
    pub signing_public_key: Option<String>,
    pub role: DeviceRole,
    pub scopes_json: Vec<DeviceGrant>,
    pub paired_via: PairingMethod,
    pub last_transport: Option<DeviceTransport>,
    pub last_seen_at: Option<String>,
    pub created_at: String,
    pub revoked_at: Option<String>,
    pub revoked_reason: Option<RevocationReason>,
    /// The device that gave it its access, if one did. Each has at most the access of that one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_by: Option<DeviceId>,
}

impl PairedDevice {
    /// Whether it was paired before keys changed. It has all that it had, and cannot connect until
    /// it is paired in place of itself.
    pub fn needs_pairing(&self) -> bool {
        self.revoked_at.is_none() && self.endpoint_id.starts_with("x25519:")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Project {
    pub id: ProjectId,
    pub canonical_key: String,
    pub kind: ProjectKind,
    pub title: String,
    pub default_visibility: ProjectDefaultVisibility,
    pub default_isolation: ProjectDefaultIsolation,
    pub default_model_json: Option<Value>,
    pub instructions_md: Option<String>,
    pub meta_json: Option<Value>,
    pub artifacts_path: Option<String>,
    pub paused_at: Option<String>,
    pub pinned_at: Option<String>,
    pub archived_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectHost {
    pub id: ProjectHostId,
    pub project_id: ProjectId,
    pub host_id: HostId,
    pub root_path: String,
    pub worktree_base_path: Option<String>,
    pub members_json: Option<Value>,
    pub setup_state: ProjectHostSetupState,
    pub config_snapshot_json: Option<Value>,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Checkout {
    pub id: CheckoutId,
    pub project_host_id: ProjectHostId,
    pub kind: CheckoutKind,
    pub root_path: String,
    pub branch: Option<String>,
    pub base_ref: Option<String>,
    pub is_sei_managed: bool,
    pub repos_json: Option<Value>,
    pub created_at: String,
    pub cleaned_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub project_id: ProjectId,
    pub host_id: HostId,
    pub checkout_id: CheckoutId,
    pub owner_bot_id: Option<AgentId>,
    pub parent_workspace_id: Option<WorkspaceId>,
    pub title: String,
    pub triage_status: WorkspaceTriageStatus,
    pub snoozed_until: Option<String>,
    pub pinned_at: Option<String>,
    pub auto_archive_on_merge: bool,
    pub created_at: String,
    pub updated_at: String,
    pub archived_at: Option<String>,
    pub deleted_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalLink {
    pub id: ExternalLinkId,
    pub workspace_id: WorkspaceId,
    pub provider: ExternalLinkProvider,
    pub kind: ExternalLinkKind,
    pub external_id: String,
    pub url: String,
    pub title: Option<String>,
    pub state: Option<ExternalLinkState>,
    pub pr_auto_fix: bool,
    pub meta_json: Option<Value>,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Segment {
    pub segment_id: i64,
    pub segment_uuid: String,
    pub parent_id: Option<i64>,
    pub base_seq: i64,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SegmentPath {
    pub segment_id: i64,
    pub member_id: i64,
    pub end_seq: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Agent {
    pub id: AgentId,
    pub kind: AgentKind,
    pub workspace_id: Option<WorkspaceId>,
    pub project_id: Option<ProjectId>,
    pub bot_role: Option<BotRole>,
    pub goal_id: Option<WorkItemId>,
    pub head_segment_id: i64,
    pub path_version: i64,
    pub execution_host_id: Option<HostId>,
    pub checkout_id: Option<CheckoutId>,
    pub parent_agent_id: Option<AgentId>,
    pub fork_from_agent_id: Option<AgentId>,
    pub fork_at_seq: Option<i64>,
    pub linked_agent_ids_json: Option<Value>,
    pub write_scope_globs_json: Option<Value>,
    pub slug: Option<String>,
    pub title: String,
    pub status: AgentStatus,
    pub active_physical_session_id: Option<PhysicalSessionId>,
    pub context_reset_seq: i64,
    pub model_config_json: Value,
    pub home_path: Option<String>,
    pub persona_json: Option<Value>,
    pub policy_json: Option<Policy>,
    pub diary_mirror_enabled: bool,
    pub requires_attention: bool,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BotProject {
    pub bot_id: AgentId,
    pub project_id: ProjectId,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PhysicalSession {
    pub id: PhysicalSessionId,
    pub agent_id: AgentId,
    pub ordinal: i64,
    pub provider: String,
    pub model: Option<String>,
    pub account_ref: Option<String>,
    pub host_id: Option<HostId>,
    pub native_session_id: Option<String>,
    pub native_thread_id: Option<String>,
    pub handoff_strategy: Option<PhysicalSessionHandoffStrategy>,
    pub handoff_summary: Option<String>,
    pub status: PhysicalSessionStatus,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TimelineEvent {
    pub seq: i64,
    pub id: EventId,
    pub schema_version: u32,
    pub segment_id: i64,
    pub stream_seq: i64,
    pub batch_end_stream_seq: i64,
    pub agent_id: AgentId,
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
    pub payload_json: Value,
    pub codec: u32,
    pub content_sha256: String,
    pub occurred_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: CheckpointId,
    pub workspace_id: WorkspaceId,
    pub agent_id: AgentId,
    pub turn_id: Option<String>,
    pub parent_checkpoint_id: Option<CheckpointId>,
    pub ordinal: i64,
    pub kind: CheckpointKind,
    pub refs_json: Value,
    pub status: CheckpointStatus,
    pub captured_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Gate {
    pub id: GateId,
    pub workspace_id: Option<WorkspaceId>,
    pub work_item_id: Option<WorkItemId>,
    pub agent_id: Option<AgentId>,
    pub kind: GateKind,
    pub triggered_by_role: TrustRole,
    pub title: String,
    pub payload_json: crate::gate::GateCard,
    pub status: GateStatus,
    pub resolution_json: Option<Value>,
    pub created_at: String,
    pub resolved_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkItem {
    pub id: WorkItemId,
    pub kind: WorkItemKind,
    pub parent_id: Option<WorkItemId>,
    pub goal_id: Option<WorkItemId>,
    pub origin_role: TrustRole,
    pub work_fingerprint: Option<String>,
    pub revision: i64,
    pub lifecycle: WorkItemLifecycle,
    pub plan_status: WorkItemPlanStatus,
    pub blocked_by: Option<String>,
    pub owner_agent_id: Option<AgentId>,
    pub active_agent_id: Option<AgentId>,
    pub return_to_work_item_id: Option<WorkItemId>,
    pub project_id: Option<ProjectId>,
    pub workspace_id: Option<WorkspaceId>,
    pub checkout_id: Option<CheckoutId>,
    pub write_scope_globs_json: Option<Value>,
    pub trigger_kind: WorkItemTriggerKind,
    pub next_run_at: Option<String>,
    pub event_match_key: Option<String>,
    pub has_triggered_wait: bool,
    pub snooze_until: Option<String>,
    pub title: String,
    pub objective_md: Option<String>,
    pub done_when_md: Option<String>,
    pub plan_artifact_json: Option<Value>,
    pub todo_snapshot_json: Option<Value>,
    pub work_refs_json: Option<Value>,
    pub outcome_kind: Option<WorkItemOutcomeKind>,
    pub visibility: WorkItemVisibility,
    pub result_summary: Option<String>,
    pub result_report_md: Option<String>,
    pub artifacts_json: Option<Value>,
    pub trigger_config_json: Option<Value>,
    pub budget_json: Option<Value>,
    pub verifier_json: Option<Value>,
    pub due_at: Option<String>,
    pub last_progress_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceSurface {
    pub id: WorkspaceSurfaceId,
    pub workspace_id: WorkspaceId,
    pub kind: WorkspaceSurfaceKind,
    pub name: String,
    pub cwd: Option<String>,
    pub port: Option<i64>,
    pub preview_url: Option<String>,
    pub stop_on_settle: bool,
    pub meta_json: Option<Value>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: QueueItemId,
    pub agent_id: AgentId,
    pub position: i64,
    pub urgency: QueueItemUrgency,
    pub channel: String,
    pub sender_ref: Option<String>,
    pub input_event_id: Option<EventId>,
    pub origin_device_id: Option<DeviceId>,
    pub origin_local_uid: Option<u32>,
    pub pass_env_json: Option<Value>,
    pub content: Option<String>,
    pub target_task_id: Option<WorkItemId>,
    pub model_config_json: Option<Value>,
    pub provider_switch_json: Option<Value>,
    pub status: QueueItemStatus,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RpcIdempotencyReceipt {
    pub seq: i64,
    pub kind: RpcIdempotencyReceiptKind,
    pub caller_key: String,
    pub idempotency_key: String,
    pub method: String,
    pub payload_sha256: String,
    pub state: RpcIdempotencyReceiptState,
    pub response_json: Option<Value>,
    pub expires_at: Option<String>,
}

/// Events from a newer stream can be inspected as data without interpreting their fields.
#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum ReadEvent {
    Current(Box<TimelineEvent>),
    Newer(serde_json::Map<String, Value>),
}

impl<'de> Deserialize<'de> for ReadEvent {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let object = serde_json::Map::<String, Value>::deserialize(input)?;
        let version = object
            .get("schema_version")
            .and_then(Value::as_u64)
            .ok_or_else(|| D::Error::custom("missing or invalid event schema version"))?;
        let kind = object.get("kind").and_then(Value::as_str).unwrap_or("");
        if !supports_event_version(kind, version) {
            if version == 1 {
                return Err(D::Error::custom("invalid kind in version 1 event"));
            }
            return Ok(Self::Newer(object));
        }
        if version == u64::from(HANDOFF_PROOF_VERSION) {
            let payload = object
                .get("payload_json")
                .ok_or_else(|| D::Error::custom("missing handoff"))?;
            match object.get("codec").and_then(Value::as_u64) {
                Some(0) => {
                    crate::event::Handoff::deserialize(payload).map_err(D::Error::custom)?;
                }
                Some(254) if payload.as_object().is_some_and(|o| o.is_empty()) => {}
                _ => return Err(D::Error::custom("invalid handoff encoding")),
            }
        }
        let event: TimelineEvent =
            serde_json::from_value(Value::Object(object)).map_err(D::Error::custom)?;
        if version == u64::from(DISPATCH_INTENT_VERSION) {
            if event.actor_kind != ActorKind::System
                || event.causation_event_id.is_none()
                || event
                    .turn_id
                    .as_deref()
                    .is_none_or(|id| id.trim().is_empty())
                || event.physical_session_id.is_none()
            {
                return Err(D::Error::custom("invalid dispatch envelope"));
            }
            match event.codec {
                0 => {
                    let intent: crate::event::DispatchIntent =
                        serde_json::from_value(event.payload_json.clone())
                            .map_err(D::Error::custom)?;
                    if serde_json::to_value(&intent).map_err(D::Error::custom)?
                        != event.payload_json
                        || Some(intent.target.physical_session_id) != event.physical_session_id
                        || Some(intent.target.turn_id) != event.turn_id
                    {
                        return Err(D::Error::custom("invalid dispatch linkage"));
                    }
                }
                254 if event.payload_json == serde_json::json!({}) => {}
                _ => return Err(D::Error::custom("invalid dispatch encoding")),
            }
        }
        if version == u64::from(RETRY_INTENT_VERSION) {
            if event.actor_kind != ActorKind::System
                || event.is_state_block
                || event.subagent_key.is_some()
                || event.turn_id.as_deref().is_none_or(|t| t.trim().is_empty())
                || event.causation_event_id.is_none()
                || event.physical_session_id.is_none()
            {
                return Err(D::Error::custom("invalid retry envelope"));
            }
            match event.codec {
                0 => {
                    let intent: crate::event::RetryIntent =
                        serde_json::from_value(event.payload_json.clone())
                            .map_err(D::Error::custom)?;
                    if !intent.valid(event.id)
                        || event.causation_event_id != Some(intent.input_id)
                        || event.turn_id.as_ref() != Some(&intent.target.turn_id)
                        || event.physical_session_id != Some(intent.target.physical_session_id)
                    {
                        return Err(D::Error::custom("invalid retry linkage"));
                    }
                }
                254 if event.payload_json == serde_json::json!({}) => {}
                _ => return Err(D::Error::custom("invalid retry encoding")),
            }
        }
        if version == u64::from(TERMINAL_PAUSE_VERSION) {
            if event.is_state_block
                || event.actor_kind != ActorKind::System
                || event.subagent_key.is_some()
                || event.causation_event_id.is_none()
                || event.physical_session_id.is_none()
                || event.turn_id.as_deref().is_none_or(|s| s.trim().is_empty())
            {
                return Err(D::Error::custom("invalid terminal envelope"));
            }
            match event.codec {
                0 => {
                    let observation: crate::event::ExecutionObservation =
                        serde_json::from_value(event.payload_json.clone())
                            .map_err(D::Error::custom)?;
                    if !observation.pauses_dispatch()
                        || serde_json::to_value(observation).map_err(D::Error::custom)?
                            != event.payload_json
                    {
                        return Err(D::Error::custom("invalid terminal observation"));
                    }
                }
                254 if event.payload_json == serde_json::json!({}) => {}
                _ => return Err(D::Error::custom("invalid terminal encoding")),
            }
        }
        Ok(Self::Current(Box::new(event)))
    }
}
