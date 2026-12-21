mod blob_fs;
mod maintenance;
mod migrate;
pub use maintenance::WalStatus;
mod pool;
mod upcast;
mod writer;

pub use pool::StorePool;
use sei_types::error::ErrorCode;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("backup cancelled or its time limit expired")]
    BackupCancelled,
    #[error("insufficient free disk space for a durable write")]
    DiskPressure,
    #[error("invalid event record")]
    InvalidEvent,
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("the database uses a newer schema")]
    NewerSchema,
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
            Self::NewerSchema => ErrorCode::SchemaReadOnly,
            Self::Unknown => ErrorCode::StorageOutcomeUnknown,
            Self::BackupCancelled | Self::DiskPressure => ErrorCode::Internal,
            Self::WriterActive => ErrorCode::Conflict,
            Self::InvalidEvent
            | Self::Json(_)
            | Self::ForeignDatabase
            | Self::UnsupportedDirectory(_)
            | Self::Sqlite(_)
            | Self::Io(_) => ErrorCode::MigrationFailed,
        }
    }
}

type Result<T> = std::result::Result<T, StoreError>;
