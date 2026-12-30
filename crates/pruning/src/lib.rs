//! Pruning: discarding what only commits before a node's retention window reach.
//!
//! [`Pruner::register_tries`] and [`Pruner::sweep_tries`] run inside each
//! commit's transaction. They garbage-collect superseded trie rows: a row
//! superseded at commit `s` is reached only by roots before `s`, so it may be
//! deleted once `s ≤ head − window`. Due rows are deleted in batches, sorted by
//! table and key, so rows sharing a page are deleted together.
//! [`Pruner::prune_commit_keyed_rows`] drops a caller's own rows keyed by
//! commit, such as `Roots`, outside the window. [`Pruner::sweep_history`] groups
//! eligible pre-images by item to update each bitmap once, then deletes the
//! pre-images in changeset order in the same transaction.

mod error;
mod gc;
mod history;

pub use error::{PruningError, Result};
pub use gc::STALE;

use std::{collections::BTreeMap, ops::Bound};

use golemdb_storage::{ReadTransaction, Table, WriteTransaction, scan};

/// Due rows a sweep waits for before deleting a batch, so each batch is large
/// enough for rows sharing a page to be deleted together.
pub const MIN_BATCH_ROWS: usize = 10_000;

/// Maximum rows selected per batch, independently for trie GC and each changeset table.
pub const MAX_BATCH_ROWS: usize = 40_000;

/// Commits a due row waits at most: past this, a sweep deletes a smaller batch,
/// so a quiet node still drains.
pub const MAX_WAIT_COMMITS: u64 = 50;

/// When a sweep deletes a batch, and how large one may be.
#[derive(Clone, Copy)]
struct Batch {
    /// Due rows to wait for.
    min: usize,
    /// Most rows to delete.
    max: usize,
    /// Commits the oldest due row may wait before a smaller batch goes.
    max_wait: u64,
}

impl Batch {
    const DEFAULT: Self = Self {
        min: MIN_BATCH_ROWS,
        max: MAX_BATCH_ROWS,
        max_wait: MAX_WAIT_COMMITS,
    };

    fn ready(self, rows: usize, oldest: u64, cutoff: u64) -> bool {
        rows >= self.min || cutoff - oldest >= self.max_wait
    }
}

/// Node-local pruning settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PruningConfig {
    window: u64,
    segments: BTreeMap<String, SegmentRetention>,
}

impl PruningConfig {
    /// Keep every root of the last `window` commits, and the head, readable.
    pub const fn new(window: u64) -> Self {
        Self {
            window,
            segments: BTreeMap::new(),
        }
    }

    /// Keep immutable-data segment `name` for `retention` instead of `window`.
    pub fn with_segment_retention(
        mut self,
        name: impl Into<String>,
        retention: SegmentRetention,
    ) -> Self {
        self.segments.insert(name.into(), retention);
        self
    }

    /// Number of previous commits retained in addition to the head.
    pub const fn window(&self) -> u64 {
        self.window
    }

    /// Immutable-data segment `name`'s retention: its override, else `window`.
    pub fn segment_retention(&self, name: &str) -> SegmentRetention {
        self.segments
            .get(name)
            .copied()
            .unwrap_or(SegmentRetention::Window(self.window))
    }

    /// The immutable-data segment overrides, by name.
    pub fn segment_retentions(&self) -> impl Iterator<Item = (&str, SegmentRetention)> {
        self.segments
            .iter()
            .map(|(name, retention)| (name.as_str(), *retention))
    }
}

/// How long an immutable-data segment's rows are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentRetention {
    /// Rows of the last `n` commits, and the head.
    Window(u64),
    /// Never pruned.
    All,
}

impl SegmentRetention {
    /// Commits before this may be pruned at `head`; 0 keeps every commit.
    pub const fn cutoff(self, head: u64) -> u64 {
        match self {
            Self::Window(window) => head.saturating_sub(window),
            Self::All => 0,
        }
    }
}

/// Prunes inside each commit's transaction, by its configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pruner {
    config: PruningConfig,
}

impl Pruner {
    /// A pruner with `config`.
    pub const fn new(config: PruningConfig) -> Self {
        Self { config }
    }

    pub const fn config(&self) -> &PruningConfig {
        &self.config
    }

    /// Initialize pruning metadata in a new database's genesis transaction,
    /// including when pruning is disabled. Never use this to repair an existing
    /// database; existing metadata is preserved and returns `AlreadyExists`.
    pub fn initialize(tx: &mut impl WriteTransaction) -> Result<()> {
        history::initialize(tx)
    }

    /// Validate persisted pruning metadata even when pruning is disabled.
    /// Rewind may have consumed the entire configured window.
    pub fn validate(tx: &impl ReadTransaction, head: u64) -> Result<()> {
        history::read_floor(tx, head).map(|_| ())
    }

    /// A rewind needs both retained history and a walkable pair of roots.
    /// The caller reads the oldest root in this same transaction. Root pruning
    /// and trie GC use the same cutoff, even when history cleanup lags behind.
    pub fn validate_rewind(
        tx: &impl ReadTransaction,
        head: u64,
        requested: u64,
        oldest_root: u64,
        config: Option<&PruningConfig>,
    ) -> Result<()> {
        if requested > head {
            return Err(PruningError::CommitInFuture { requested, head });
        }
        let floor = history::read_floor(tx, head)?.max(oldest_root);
        let cutoff = config.map_or(0, |config| head.saturating_sub(config.window()));
        if requested < cutoff && cutoff > floor {
            return Err(PruningError::CommitOutsideHistory {
                requested,
                earliest: cutoff,
                head,
            });
        }
        if requested < floor {
            return Err(PruningError::RewindPruned {
                requested,
                earliest: floor,
            });
        }
        Ok(())
    }

    /// Drop later roots, trie versions and supersession notices together.
    /// Cancel each discarded notice without deleting the node it names.
    /// Required even when the node has since disabled pruning.
    /// The caller must validate that the target is strictly before the current head.
    pub fn rewind_versions(
        tx: &mut impl WriteTransaction,
        roots: Table,
        target: u64,
    ) -> Result<()> {
        gc::rewind_versions(tx, roots, target)
    }

    /// The history floor in this snapshot: reads before it are refused. 0 until
    /// something is pruned; it never decreases.
    pub fn history_floor(tx: &impl ReadTransaction, head: u64) -> Result<u64> {
        history::read_floor(tx, head)
    }

    /// The earliest commit reads may target in this snapshot: the later of the
    /// window's start and the history floor.
    pub fn earliest(
        tx: &impl ReadTransaction,
        head: u64,
        config: Option<&PruningConfig>,
    ) -> Result<u64> {
        history::earliest(tx, head, config)
    }

    /// Validate a historical target using this snapshot's head and history metadata.
    /// The supported interval respects both the configured window and earlier
    /// cleanup. Disabling pruning cannot restore history already removed.
    pub fn validate_target(
        tx: &impl ReadTransaction,
        head: u64,
        requested: u64,
        config: Option<&PruningConfig>,
    ) -> Result<()> {
        history::validate_target(tx, head, requested, config)
    }

    /// Register the rows `commit` superseded, to delete once they leave the
    /// window.
    pub fn register_tries<'a>(
        &self,
        tx: &mut impl WriteTransaction,
        commit: u64,
        superseded: impl IntoIterator<Item = (Table, &'a [u8])>,
    ) -> Result<()> {
        gc::register(tx, commit, superseded)
    }

    /// Delete the oldest rows superseded at or before `head − window`, at most
    /// [`MAX_BATCH_ROWS`], once at least [`MIN_BATCH_ROWS`] are due or the
    /// oldest has been due for [`MAX_WAIT_COMMITS`] commits; otherwise delete
    /// nothing. Commits that delete a batch take longer than the others.
    pub fn sweep_tries(&self, tx: &mut impl WriteTransaction, head: u64) -> Result<()> {
        gc::sweep(tx, self.cutoff(head), Batch::DEFAULT)
    }

    /// Prune due cell and index-container pre-images. Each table has its own
    /// batch under the trie GC thresholds. Returns whether any were pruned.
    /// Abort the writer on error.
    pub fn sweep_history(&self, tx: &mut impl WriteTransaction, head: u64) -> Result<bool> {
        history::sweep(tx, head, self.cutoff(head), Batch::DEFAULT)
    }

    /// Delete every row of `table` keyed by a big-endian commit before
    /// `cutoff(head)`, with no limit: a window shrink drops them all in one
    /// commit.
    pub fn prune_commit_keyed_rows(
        &self,
        tx: &mut impl WriteTransaction,
        table: Table,
        head: u64,
    ) -> Result<()> {
        let upper = Bound::Excluded(self.cutoff(head).to_be_bytes().to_vec());
        let keys = scan(tx, table, Bound::Unbounded, upper)?
            .map(|row| row.map(|(key, _)| key))
            .collect::<golemdb_storage::Result<Vec<_>>>()?;
        for key in keys {
            tx.delete(table, &key)?;
        }
        Ok(())
    }

    /// Commits before this may be pruned: `head − window`. Not the earliest
    /// retained commit, which can be later after the window grows.
    pub const fn cutoff(&self, head: u64) -> u64 {
        head.saturating_sub(self.config.window)
    }
}

#[cfg(test)]
mod tests {
    use golemdb_storage::{MemoryStore, Store, Table, WriteTransaction, scan_prefix};

    use crate::{Pruner, PruningConfig};

    /// Rows keyed by commits before the cutoff go, the rest stay.
    #[test]
    fn prune_commit_keyed_rows_keeps_the_window() {
        let db = MemoryStore::new();
        let table = Table("PerCommit");
        let mut tx = db.begin_write().unwrap();
        for commit in 1..=5u64 {
            tx.put(table, &commit.to_be_bytes(), b"row").unwrap();
        }
        Pruner::new(PruningConfig::new(2))
            .prune_commit_keyed_rows(&mut tx, table, 5)
            .unwrap();
        let kept: Vec<_> = (scan_prefix(&tx, table, vec![]).unwrap())
            .map(|row| row.unwrap().0)
            .collect();
        let window: Vec<_> = (3..=5u64).map(|c| c.to_be_bytes().to_vec()).collect();
        assert_eq!(kept, window);
    }
}
