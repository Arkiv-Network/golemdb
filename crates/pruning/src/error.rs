use golemdb_storage::StorageError;

/// Failures validating pruning metadata, rolling tries or pruning.
#[derive(Debug, thiserror::Error)]
pub enum PruningError {
    #[error("commit {requested} is after current head {head}")]
    CommitInFuture { requested: u64, head: u64 },
    #[error("commit {requested} is outside supported history {earliest}..={head}")]
    CommitOutsideHistory {
        requested: u64,
        earliest: u64,
        head: u64,
    },
    #[error("invalid pruning metadata: {0}")]
    InvalidMetadata(&'static str),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Cells(#[from] golemdb_cells::CellError),
    #[error(transparent)]
    Index(#[from] golemdb_index::IndexError),
    #[error(transparent)]
    Merkle(#[from] golemdb_merkle::MerkleError),
}

/// A result with a [`PruningError`].
pub type Result<T> = std::result::Result<T, PruningError>;
