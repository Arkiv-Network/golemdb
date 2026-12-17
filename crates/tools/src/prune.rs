//! Offline pruning of a closed database's tries to a window. History and
//! immutable data are not touched. An interrupted run leaves a valid store.
//!
//! ```
//! use golemdb_tools::prune::{PruneOptions, prune};
//! use golemdb_pruning::PruningConfig;
//! use golemdb_storage::MemoryStore;
//!
//! let (store, marks) = (MemoryStore::new(), MemoryStore::new());
//! let options = PruneOptions::new(PruningConfig::new(10));
//! // A store without a genesis is refused.
//! assert!(prune(&store, &marks, options).is_err());
//! ```

mod mark;
mod write;

use std::ops::Bound;

use golemdb_branch::{BranchError, ROOTS, head_roots, read_head_state};
use golemdb_cells::{CELL_BRANCH_DOMAIN, tables::CELL_TRIE};
use golemdb_index::{INDEX_BRANCH_DOMAIN, tables::INDEX_TRIE};
use golemdb_merkle::{
    Blake3Hasher, HashAlgorithm, HashProvider, Keccak256Hasher, MerkleError, Trie,
};
use golemdb_pruning::{PruningConfig, PruningError, STALE};
use golemdb_storage::{ReadTransaction, StorageError, Store, Table, scan};

use mark::mark;
use write::{Writer, delete};

use crate::superblock::{SuperblockError, hash_algorithm};

const TRIES: [Table; 2] = [CELL_TRIE.table(), INDEX_TRIE.table()];

/// Why [`prune`] failed.
#[derive(Debug, thiserror::Error)]
pub enum PruneError {
    /// A store failed to read or write.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// A trie row failed to decode or its hash mismatched.
    #[error(transparent)]
    Merkle(#[from] MerkleError),
    /// The head or a retained root is unreadable.
    #[error(transparent)]
    Branch(#[from] BranchError),
    /// Listing a row in `Stale` failed.
    #[error(transparent)]
    Pruning(#[from] PruningError),
    /// The marks store is not empty.
    #[error("the marks store is not empty")]
    MarksNotEmpty,
    /// The store is not one this build reads.
    #[error(transparent)]
    Superblock(#[from] SuperblockError),
    /// A reachable row is missing.
    #[error("{table} row of commit {commit} is reachable but missing")]
    MissingRow {
        /// Trie table.
        table: &'static str,
        /// Commit that wrote the row.
        commit: u64,
    },
}

/// The result of [`prune`].
pub type Result<T> = std::result::Result<T, PruneError>;

/// How [`prune`] prunes.
#[derive(Clone, Copy, Debug)]
pub struct PruneOptions {
    config: PruningConfig,
    batch_rows: usize,
}

impl PruneOptions {
    /// Prune to `config`'s window, 100,000 rows per transaction.
    pub const fn new(config: PruningConfig) -> Self {
        Self {
            config,
            batch_rows: 100_000,
        }
    }

    /// Rows per transaction, at least one.
    pub fn batch_rows(self, rows: usize) -> Self {
        Self {
            batch_rows: rows.max(1),
            ..self
        }
    }
}

/// What [`prune`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The store's head commit.
    pub head: u64,
    /// The earliest commit whose roots are kept.
    pub earliest: u64,
    /// Trie rows kept.
    pub kept: u64,
    /// Kept trie rows listed in `Stale`.
    pub listed: u64,
    /// Trie rows deleted.
    pub deleted: u64,
}

/// Prune `store` in place, with the empty `marks` as scratch. `store` must not
/// be open elsewhere.
pub fn prune(store: &impl Store, marks: &impl Store, options: PruneOptions) -> Result<Report> {
    match hash_algorithm::<PruneError>(store)? {
        HashAlgorithm::Keccak256 => prune_with(store, marks, options, &Keccak256Hasher),
        HashAlgorithm::Blake3 => prune_with(store, marks, options, &Blake3Hasher),
    }
}

fn prune_with<H: HashProvider>(
    store: &impl Store,
    marks: &impl Store,
    options: PruneOptions,
    hasher: &H,
) -> Result<Report> {
    let batch = options.batch_rows;
    let mut report = mark(store, marks, options, hasher)?;

    let mut out = Writer::new(store, batch)?;
    for row in scan(
        &marks.begin_read()?,
        STALE,
        Bound::Unbounded,
        Bound::Unbounded,
    )? {
        out.put(STALE, &row?.0, &[])?;
    }
    out.finish()?;
    // Roots first, so no root names a deleted row.
    let before = Bound::Excluded(report.earliest.to_be_bytes().to_vec());
    delete(store, ROOTS, before, batch, |_| Ok(true))?;
    let marked = marks.begin_read()?;
    for table in TRIES {
        report.deleted += delete(store, table, Bound::Unbounded, batch, |key| {
            Ok(marked.get(table, key)?.is_none())
        })?;
    }
    // Rows superseded by `earliest` are already deleted.
    let due = (report.earliest.checked_add(1)).map_or(Bound::Unbounded, |next| {
        Bound::Excluded(next.to_be_bytes().to_vec())
    });
    delete(store, STALE, due, batch, |_| Ok(true))?;
    // Safety net: catches a head row deleted by mistake.
    walk_head(store, hasher)?;
    Ok(report)
}

/// Walk the head's tries.
fn walk_head<H: HashProvider>(store: &impl Store, hasher: &H) -> Result<()> {
    let read = store.begin_read()?;
    let roots = head_roots(&read, &read_head_state(&read)?, hasher)?;
    for leaf in Trie::new(CELL_TRIE, CELL_BRANCH_DOMAIN, hasher).walk(&read, roots.state) {
        leaf?;
    }
    for leaf in Trie::new(INDEX_TRIE, INDEX_BRANCH_DOMAIN, hasher).walk(&read, roots.index) {
        leaf?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn tries_are_the_versioned_tables() {
        let versioned = [
            &golemdb_cells::tables::VERSIONED[..],
            &golemdb_index::tables::VERSIONED,
        ]
        .concat();
        assert_eq!(super::TRIES.as_slice(), versioned.as_slice());
    }
}
