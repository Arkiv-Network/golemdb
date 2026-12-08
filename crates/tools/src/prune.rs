//! Offline pruning of a closed database: tries and immutable-data metadata
//! and files to their retention windows, and history as the node's pruner
//! would. An interrupted run leaves a valid store.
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
mod params;
mod write;

use std::{ops::Bound, path::PathBuf};

use golemdb_branch::{BranchError, ROOTS, head_roots, read_head_state};
use golemdb_cells::{CELL_BRANCH_DOMAIN, CellError, tables::CELL_TRIE};
use golemdb_immutable_data::{
    ImmutableDataConfig, ImmutableDataConfigError, ImmutableDataStorage, ImmutableDataStorageError,
    metadata,
};
use golemdb_index::{INDEX_BRANCH_DOMAIN, tables::INDEX_TRIE};
use golemdb_merkle::{
    Blake3Hasher, HashAlgorithm, HashProvider, Keccak256Hasher, MerkleError, Trie,
};
use golemdb_pruning::{Pruner, PruningConfig, PruningError, STALE};
use golemdb_storage::{ReadTransaction, StorageError, Store, Table, scan};

use mark::mark;
use params::StoreParams;
use write::{Writer, delete, drain};

use crate::superblock::SuperblockError;

const TRIES: [Table; 2] = [CELL_TRIE.table(), INDEX_TRIE.table()];

/// Why pruning failed.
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
    /// Listing a row in `Stale`, or pruning history, failed.
    #[error(transparent)]
    Pruning(#[from] PruningError),
    /// A `#params` cell failed to read.
    #[error(transparent)]
    Cell(#[from] CellError),
    /// The store's `#immutableDataSegments` is malformed.
    #[error(transparent)]
    ImmutableDataConfig(#[from] ImmutableDataConfigError),
    /// Immutable-data metadata or files failed.
    #[error(transparent)]
    ImmutableData(#[from] ImmutableDataStorageError),
    /// The marks store is not empty.
    #[error("the marks store is not empty")]
    MarksNotEmpty,
    /// The store is not one this build reads.
    #[error(transparent)]
    Superblock(#[from] SuperblockError),
    /// A genesis value is missing or malformed.
    #[error("the store's {0} is missing or malformed")]
    Params(&'static str),
    /// The window is shorter than the store's `#minRetention`.
    #[error("window {window} is below the store's #minRetention {min}")]
    BelowMinRetention {
        /// The configured window.
        window: u64,
        /// The store's `#minRetention`.
        min: u64,
    },
    /// A segment's window is shorter than the store's `#minRetention`.
    #[error("segment {segment} window {window} is below the store's #minRetention {min}")]
    SegmentBelowMinRetention {
        /// The segment.
        segment: String,
        /// Its configured window.
        window: u64,
        /// The store's `#minRetention`.
        min: u64,
    },
    /// A retention names a segment the store does not declare.
    #[error("the store declares no immutable segment {0}")]
    UnknownSegment(String),
    /// Declared segments have no retention of their own.
    #[error("no retention set for immutable segments: {}", .0.join(", "))]
    MissingSegmentRetention(Vec<String>),
    /// The store declares immutable segments, but no directory was given.
    #[error("the store declares immutable segments, but no immutable-data directory is set")]
    NoDirectory,
    /// The immutable-data directory does not exist.
    #[error("no immutable-data directory at {}", .0.display())]
    MissingDirectory(PathBuf),
    /// A reachable row is missing.
    #[error("{table} row of commit {commit} is reachable but missing")]
    MissingRow {
        /// Trie table.
        table: &'static str,
        /// Commit that wrote the row.
        commit: u64,
    },
}

/// The result of pruning.
pub type Result<T> = std::result::Result<T, PruneError>;

/// How [`prune`] prunes.
#[derive(Clone, Debug)]
pub struct PruneOptions {
    config: PruningConfig,
    batch_rows: usize,
    immutable_data: Option<PathBuf>,
}

impl PruneOptions {
    /// Prune to `config`, 100,000 trie and metadata rows per transaction;
    /// history follows the pruner's batches. `config` must set the retention
    /// of every segment the store declares.
    pub const fn new(config: PruningConfig) -> Self {
        Self {
            config,
            batch_rows: 100_000,
            immutable_data: None,
        }
    }

    /// The existing immutable-data directory, needed when the store declares
    /// segments.
    pub fn immutable_data(self, directory: impl Into<PathBuf>) -> Self {
        Self {
            immutable_data: Some(directory.into()),
            ..self
        }
    }

    /// Trie and metadata rows per transaction, at least two: a metadata batch
    /// spends half its rows on ranges, so one row could delete nothing.
    pub fn batch_rows(self, rows: usize) -> Self {
        Self {
            batch_rows: rows.max(2),
            ..self
        }
    }
}

/// What [`prune`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// The store's head commit.
    pub head: u64,
    /// The tries.
    pub tries: TrieReport,
    /// The history floor afterwards: reads before it are refused.
    pub history_floor: u64,
    /// Each declared immutable segment, in ID order.
    pub segments: Vec<SegmentReport>,
    /// Immutable-data files deleted.
    pub files: usize,
}

/// What [`prune`] did to the tries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrieReport {
    /// The earliest commit whose roots are kept.
    pub earliest: u64,
    /// Trie rows kept.
    pub kept: u64,
    /// Kept trie rows listed in `Stale`.
    pub listed: u64,
    /// Trie rows deleted.
    pub deleted: u64,
}

/// What [`prune`] did to one immutable segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentReport {
    /// The segment's name.
    pub name: String,
    /// Its floor afterwards: rows of commits before it are pruned.
    pub floor: u64,
    /// Key and range rows deleted.
    pub pruned: u64,
}

/// Prune `store` in place, with the empty `marks` as scratch, then delete the
/// immutable-data files wholly before each segment's floor, keeping each
/// segment's newest. `store` must not be open elsewhere. Nothing is written
/// unless every window covers the store's `#minRetention`, `options` sets each
/// declared segment's retention, and their directory exists.
pub fn prune(store: &impl Store, marks: &impl Store, options: PruneOptions) -> Result<Report> {
    let params = StoreParams::read(store)?;
    params.check(&options.config)?;
    let files = (params.immutable.clone())
        .map(|config| {
            let directory = options
                .immutable_data
                .as_deref()
                .ok_or(PruneError::NoDirectory)?;
            if !directory.is_dir() {
                return Err(PruneError::MissingDirectory(directory.to_path_buf()));
            }
            Ok(ImmutableDataStorage::open(
                config,
                params.genesis_id,
                directory,
            )?)
        })
        .transpose()?;
    match params.hash {
        HashAlgorithm::Keccak256 => {
            prune_with(store, marks, &params, files, options, &Keccak256Hasher)
        }
        HashAlgorithm::Blake3 => prune_with(store, marks, &params, files, options, &Blake3Hasher),
    }
}

fn prune_with<H: HashProvider>(
    store: &impl Store,
    marks: &impl Store,
    params: &StoreParams,
    files: Option<ImmutableDataStorage>,
    options: PruneOptions,
    hasher: &H,
) -> Result<Report> {
    let (pruner, batch, head) = (Pruner::new(options.config), options.batch_rows, params.head);
    let tries = prune_tries(store, marks, &pruner, batch, hasher)?;
    drain(store, |tx| Ok(pruner.sweep_history(tx, head)?))?;
    let history_floor = Pruner::history_floor(&store.begin_read()?, head)?;
    let segments = match &params.immutable {
        Some(config) => prune_segments(store, &pruner, head, config, batch)?,
        None => Vec::new(),
    };
    // Safety net: catches a head row deleted by mistake.
    walk_head(store, hasher)?;
    let files = match files {
        Some(mut files) => files.delete_pruned_files(&store.begin_read()?, head)?,
        None => 0,
    };
    Ok(Report {
        head,
        tries,
        history_floor,
        segments,
        files,
    })
}

fn prune_tries<H: HashProvider>(
    store: &impl Store,
    marks: &impl Store,
    pruner: &Pruner,
    batch: usize,
    hasher: &H,
) -> Result<TrieReport> {
    let mut report = mark(store, marks, pruner, batch, hasher)?;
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
    Ok(report)
}

/// Raise each segment's floor to its retention's cutoff and prune its metadata
/// below the floor, as each online commit does, until none is left.
fn prune_segments(
    store: &impl Store,
    pruner: &Pruner,
    head: u64,
    config: &ImmutableDataConfig,
    batch: usize,
) -> Result<Vec<SegmentReport>> {
    (config.segments_by_id()?.into_iter())
        .map(|(id, segment)| {
            let cutoff = (pruner.config().segment_retention(&segment.name)).cutoff(head);
            let (mut floor, mut pruned) = (0, 0);
            drain(store, |tx| {
                floor = metadata::raise_floor(tx, id, cutoff)?;
                let rows = metadata::prune(tx, id, floor, batch)?;
                pruned += rows as u64;
                Ok(rows > 0)
            })?;
            Ok(SegmentReport {
                name: segment.name.clone(),
                floor,
                pruned,
            })
        })
        .collect()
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
