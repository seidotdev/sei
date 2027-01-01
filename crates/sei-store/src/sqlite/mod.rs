mod attention;
mod authorization;
mod automations;
mod backup;
mod blob_fs;
mod bots;
mod branch;
mod brief;
mod budget;
mod calls;
mod census;
mod channels;
mod cold;
mod commands;
mod corpus;
mod deliveries;
mod devices;
mod diary;
mod dispatch;
mod duties;
mod effects;
mod estop;
mod evidence;
mod failures;
mod feed;
mod files;
mod folder;
mod followup;
mod forest;
mod gates;
mod lead;
mod wording;
pub use census::Census;
pub use diary::DiaryCursor;
pub use folder::{GONE, Looked};
mod attachments;
mod checkpoints;
mod graph;
mod group_commit;
mod handed;
mod handoff;
mod hosts;
mod inputs;
mod library;
mod limits;
mod links;
mod maintenance;
mod memory;
mod migrate;
mod mirror;
mod moving;
mod native;
mod notes;
mod open_work;
mod origins;
mod owner;
mod patrols;
mod project;
mod pulls;
mod purge;
mod push;
mod queue;
mod race;
mod reach;
mod replay;
mod requests;
mod rerun;
mod results;
mod retry;
mod review;
mod routes;
mod runs;
mod schedule;
mod session;
mod steps;
mod takeover;
mod talk;
mod trace;
mod upkeep;
mod workspaces;
pub use retry::{ClosedAttempt, JournalRecord, RetryBilling, RetryEvidenceSource};
mod repos;
mod scope;
mod seal;
mod search;
pub use search::SearchDb;
mod segment;
mod settlement;
pub mod telemetry;
mod timeline;
mod told;
mod tools;
mod transfer;
pub use maintenance::{Problem, WalStatus, floor, short_of_space};
pub use transfer::SpaceFacts;
mod drafts;
mod flows;
mod objects;
mod panels;
mod plugins;
mod pool;
mod upcast;
mod usage;
mod ways;
mod writer;

pub use migrate::DATABASE_VERSION;
pub use owner::local_user;
pub use pool::StorePool;
use sei_types::error::ErrorCode;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("expected storage state has changed")]
    Conflict,
    #[error("request key already names a different batch")]
    KeyConflict,
    #[error("insufficient durable evidence to repeat the operation; reconcile its outcome")]
    Reconcile,
    #[error("the visible branch requires a verified sealed history object")]
    SealedHistoryUnavailable,
    #[error("the read view changed during delivery; retry the read")]
    ReadChanged,
    #[error("sealed history failed verification")]
    CorruptSeal,
    #[error("device authorization was revoked")]
    Revoked,
    #[error("access to this operation is no longer authorized")]
    Forbidden,
    #[error("backup cancelled or its time limit expired")]
    BackupCancelled,
    #[error("insufficient free disk space for a durable write")]
    DiskPressure,
    #[error("the current budget does not permit another attempt")]
    BudgetExceeded,
    #[error("{0}")]
    OverBudget(String),
    #[error("an archived event can only be purged with its whole sealed archive")]
    SealedEvent,
    #[error("the purge scope changed after review; confirm the new scope")]
    ScopeChanged,
    #[error("{0} is working and can read this; stop it with `sei stop {0}` first, then look again")]
    Working(String),
    #[error(
        "this needs permission for exactly this purge, given on this machine within the last 15 minutes and not used yet"
    )]
    PurgeNotAllowed,
    #[error("this source is already registered as {0}")]
    AlreadyRegistered(String),
    #[error(
        "this source belongs to removed project {0}; restore it with `sei project restore {0}`"
    )]
    ProjectRemoved(String),
    #[error("archive the project's workspaces and stop its agents first: {0:?}")]
    ProjectInUse(Vec<String>),
    #[error(
        "earlier inputs of this Session wait or need a review; see them with `sei session queue list`"
    )]
    QueuePaused,
    #[error("this was closed already: it is {0}. Nothing was done")]
    GateClosed(String),
    #[error(
        "a Task runs this Session for somebody else; its harness changes with a context reset or a new run"
    )]
    NotHeld,
    #[error(
        "history can only be cut where a step was stored whole; the closest such point before is {0}"
    )]
    NotACut(i64),
    #[error("{0}; the Session cannot go back there itself, but a fork can start there")]
    ForkOnly(String),
    #[error("what is in force in this Session does not fit into another native session")]
    ContextTooLarge,
    #[error("this conversation is too long to be taken over or written out in one piece")]
    ConversationTooLarge,
    #[error("Sei already has this session as {0}, with the history that is valid here")]
    AlreadyHere(String),
    #[error("{0}")]
    CannotRun(&'static str),
    #[error("{0}")]
    Refused(String),
    #[error(
        "approving it now would leave no way to finish {0}; approve and finish that first, or raise the Goal's `--max-open`"
    )]
    Seals(String),
    #[error(
        "the history of this Session was archived; run its Task again or fork the Session to go on"
    )]
    Archived,
    #[error("this part of the history was purged; nothing of it is left to read")]
    Purged,
    #[error("this vendor session no longer holds the write; stop")]
    Fenced,
    #[error("invalid event record")]
    InvalidEvent,
    #[error(
        "at most 32 variables can be allowed, named with letters, digits and `_`, and none whose name starts with SEI_"
    )]
    EnvNames,
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("a newer version of Sei wrote this; use that version for this Space")]
    NewerSchema,
    #[error(
        "this Space belongs to another user, or was made on another computer or system. Sei serves it only to who made it, where it was made, and changed nothing; for a new one, name a folder that is not there yet with `--home`"
    )]
    NotYours,
    #[error("storage outcome unknown; close the daemon and inspect the database")]
    Unknown,
    #[error("database belongs to another application or has an unsupported header")]
    ForeignDatabase,
    #[error("use a local, private directory with WAL locking and shared memory support: {0}")]
    UnsupportedDirectory(String),
    #[error("another writer owns this space")]
    WriterActive,
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl StoreError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Revoked => ErrorCode::DeviceRevoked,
            Self::Forbidden
            | Self::NotYours
            | Self::Purged
            | Self::NotHeld
            | Self::PurgeNotAllowed => ErrorCode::ScopeForbidden,
            Self::Reconcile | Self::SealedHistoryUnavailable => ErrorCode::ResyncRequired,
            Self::Conflict
            | Self::Working(_)
            | Self::ReadChanged
            | Self::ScopeChanged
            | Self::AlreadyRegistered(_)
            | Self::ProjectRemoved(_)
            | Self::ProjectInUse(_)
            | Self::ContextTooLarge
            | Self::ConversationTooLarge
            | Self::AlreadyHere(_)
            | Self::ForkOnly(_)
            | Self::Archived
            | Self::CannotRun(_)
            | Self::Refused(_)
            | Self::Seals(_)
            | Self::Fenced => ErrorCode::Conflict,
            Self::QueuePaused => ErrorCode::QueuePaused,
            Self::GateClosed(_) => ErrorCode::CardClosed,
            Self::KeyConflict => ErrorCode::ConflictIdempotency,
            Self::NewerSchema => ErrorCode::SchemaReadOnly,
            Self::Unknown => ErrorCode::StorageOutcomeUnknown,
            Self::CorruptSeal | Self::BackupCancelled | Self::DiskPressure => ErrorCode::Internal,
            Self::WriterActive => ErrorCode::Conflict,
            Self::BudgetExceeded | Self::OverBudget(_) => ErrorCode::BudgetExceeded,
            Self::InvalidEvent | Self::EnvNames | Self::SealedEvent | Self::NotACut(_) => {
                ErrorCode::InvalidParams
            }
            Self::Json(_)
            | Self::ForeignDatabase
            | Self::UnsupportedDirectory(_)
            | Self::Sqlite(_)
            | Self::Io(_) => ErrorCode::MigrationFailed,
        }
    }
}

type Result<T> = std::result::Result<T, StoreError>;

impl From<StoreError> for sei_types::error::SeiError {
    fn from(e: StoreError) -> Self {
        Self {
            code: e.code(),
            message: e.to_string(),
            retryable: matches!(e, StoreError::ReadChanged | StoreError::DiskPressure),
            details: None,
        }
    }
}
