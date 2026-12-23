use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    Internal,
    InvalidParams,
    Conflict,
    ConflictIdempotency,
    Unauthorized,
    DeviceRevoked,
    FingerprintMismatch,
    ScopeForbidden,
    SsrfBlocked,
    GateRequired,
    BudgetExceeded,
    RunawayCircuitOpen,
    SchemaReadOnly,
    StorageOutcomeUnknown,
    MigrationFailed,
    HostUnreachable,
    SwitchInProgress,
    ProviderPreflightFailed,
    OfflineModeBlocked,
    DirtyWorktree,
    QueuePaused,
    CardClosed,
    ResyncRequired,
    SlowConsumer,
    DaemonDraining,
    DaemonShuttingDown,
    RateLimited,
    /// One that a newer version added. It is never sent.
    #[serde(other)]
    Unknown,
}

impl ErrorCode {
    /// Successful commands exit with 0.
    pub const fn exit_code(self) -> u8 {
        use ErrorCode::*;
        match self {
            InvalidParams => 2,
            Unauthorized | DeviceRevoked | ScopeForbidden | SsrfBlocked | GateRequired => 3,
            FingerprintMismatch | HostUnreachable => 4,
            MigrationFailed | SchemaReadOnly => 5,
            BudgetExceeded | RunawayCircuitOpen => 6,
            Internal
            | Conflict
            | ConflictIdempotency
            | SwitchInProgress
            | ProviderPreflightFailed
            | OfflineModeBlocked
            | DirtyWorktree
            | QueuePaused
            | CardClosed
            | ResyncRequired
            | SlowConsumer
            | DaemonDraining
            | DaemonShuttingDown
            | RateLimited
            | StorageOutcomeUnknown
            | Unknown => 1,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct SeiError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}
