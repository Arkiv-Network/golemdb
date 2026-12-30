use std::error::Error;

use golemdb_branch::BranchError;
use golemdb_cells::CellError;
use golemdb_immutable_data::ImmutableDataStorageError;
use golemdb_index::IndexError;
use golemdb_metering::ModelError;
use golemdb_pruning::PruningError;
use golemdb_storage::StorageError;

use crate::genesis::FORMAT;

/// Opening errors are separate from operation failures: callers can distinguish
/// configuration mismatch, unsupported formats, and incomplete stored state.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OpenError {
    #[error("cannot read configuration or database path: {0}")]
    Io(#[source] std::io::Error),
    /// Invalid genesis YAML.
    #[error("invalid genesis YAML: {0}")]
    Yaml(#[source] Box<dyn Error + Send + Sync>),
    #[error("invalid opening configuration: {0}")]
    InvalidConfig(String),
    #[error("database is not initialized")]
    NotInitialized,
    #[error("database is already initialized")]
    AlreadyInitialized,
    #[error("requested genesis differs from the persisted deployment")]
    GenesisMismatch,
    #[error("incomplete or corrupt database: {0}")]
    CorruptState(&'static str),
    #[error(
        "unsupported database format {0}; this build requires format {FORMAT}, create a new compatible database (no migration is available)"
    )]
    UnsupportedFormat(u32),
    #[error("unsupported hash function ID {0}")]
    UnsupportedHash(u16),
    #[error("unsupported Roaring format {0}")]
    UnsupportedRoaring(u16),
    /// A lower-layer failure, such as a storage error or stored state a
    /// component rejects.
    #[error("internal database error: {source}")]
    Internal {
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
}

pub type OpenResult<T> = std::result::Result<T, OpenError>;

impl OpenError {
    fn internal(source: impl Error + Send + Sync + 'static) -> Self {
        Self::Internal {
            source: Box::new(source),
        }
    }
}

impl From<ModelError> for OpenError {
    fn from(error: ModelError) -> Self {
        match error {
            ModelError::CorruptState(reason) => Self::CorruptState(reason),
            ModelError::InvalidConfig(_)
            | ModelError::UnsupportedGolemDbCode(_)
            | ModelError::UnsupportedHostCode(_) => Self::InvalidConfig(error.to_string()),
            error @ (ModelError::Poisoned
            | ModelError::ModelNotFound(_)
            | ModelError::ReloadRequired(_)
            | ModelError::Cells(_)
            | ModelError::Schedule(_)) => Self::internal(error),
        }
    }
}

impl From<PruningError> for OpenError {
    fn from(error: PruningError) -> Self {
        match error {
            PruningError::InvalidHistoryMetadata(reason) => Self::CorruptState(reason),
            error @ (PruningError::CommitInFuture { .. }
            | PruningError::CommitOutsideHistory { .. }
            | PruningError::History(_)
            | PruningError::Storage(_)
            | PruningError::UnversionedTable(_)) => Self::internal(error),
        }
    }
}

impl From<ImmutableDataStorageError> for OpenError {
    fn from(error: ImmutableDataStorageError) -> Self {
        match error {
            ImmutableDataStorageError::Configuration(error) => {
                Self::InvalidConfig(error.to_string())
            }
            ImmutableDataStorageError::Corrupt(reason) => Self::CorruptState(reason),
            error @ (ImmutableDataStorageError::Input(_)
            | ImmutableDataStorageError::Store(_)
            | ImmutableDataStorageError::Io(_)
            | ImmutableDataStorageError::NippyJar(_)
            | ImmutableDataStorageError::Invalid(_)
            | ImmutableDataStorageError::AlreadyExists
            | ImmutableDataStorageError::NotFound
            | ImmutableDataStorageError::Pruned
            | ImmutableDataStorageError::CommitUnavailable { .. }
            | ImmutableDataStorageError::Overflow) => Self::internal(error),
        }
    }
}

impl From<StorageError> for OpenError {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::Io(error) => Self::Io(error),
            error @ (StorageError::AlreadyExists
            | StorageError::OutOfOrder
            | StorageError::Full
            | StorageError::InvalidTableName(_)
            | StorageError::InvalidRange
            | StorageError::KeyTooLarge { .. }
            | StorageError::ValueTooLarge { .. }
            | StorageError::Poisoned(_)
            | StorageError::Backend(_)) => Self::internal(error),
        }
    }
}

impl From<CellError> for OpenError {
    fn from(error: CellError) -> Self {
        Self::internal(error)
    }
}

impl From<IndexError> for OpenError {
    fn from(error: IndexError) -> Self {
        Self::internal(error)
    }
}

impl From<BranchError> for OpenError {
    fn from(error: BranchError) -> Self {
        match error {
            BranchError::ImmutableData(error) => error.into(),
            BranchError::Pruning(error) => error.into(),
            error @ (BranchError::InvalidScanState(_)
            | BranchError::HandleInvalid
            | BranchError::Conflict
            | BranchError::Sealed
            | BranchError::CommitNumberExhausted
            | BranchError::RootsCellExists
            | BranchError::InvalidLiveCell { .. }
            | BranchError::Cells(_)
            | BranchError::Index(_)
            | BranchError::Term(_)
            | BranchError::MissingHead
            | BranchError::InvalidHead { .. }
            | BranchError::MissingRoots(_)
            | BranchError::InvalidRoots(_)
            | BranchError::InvalidRootsKey(_)
            | BranchError::CommitNotNewer { .. }
            | BranchError::HeadExists
            | BranchError::BranchNumberExhausted
            | BranchError::Poisoned(_)
            | BranchError::Storage(_)
            | BranchError::Key(_)
            | BranchError::Value(_)
            | BranchError::NoFrameToRollback
            | BranchError::RecoveryRequired
            | BranchError::PublicationRecovery { .. }) => Self::internal(error),
        }
    }
}
