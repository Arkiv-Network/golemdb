use golemdb_storage::{StorageError, Table};

pub type Result<T> = std::result::Result<T, HistoryError>;

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// A change at `commit` to an item whose last change, at `previous`, is
    /// not before it: the chain would lose or misorder its past.
    #[error("commit {commit} does not follow {previous} in {table:?} for {key:?}")]
    NonIncreasingCommit {
        table: Table,
        key: Vec<u8>,
        previous: u64,
        commit: u64,
    },
    /// A change row already exists where a change would write its own.
    #[error("change row already exists at commit {commit} in {table:?} for {key:?}")]
    ExistingChange {
        table: Table,
        key: Vec<u8>,
        commit: u64,
    },
    /// A stored node or change row does not decode.
    #[error("invalid chain in {table:?} for {key:?}")]
    InvalidChain { table: Table, key: Vec<u8> },
    /// A walk selected, or a write followed, a change at `commit` whose change
    /// row is not stored.
    #[error("missing change row at commit {commit} in {table:?} for {key:?}")]
    MissingChange {
        table: Table,
        key: Vec<u8>,
        commit: u64,
    },
}
