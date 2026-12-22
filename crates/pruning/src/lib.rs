//! Pruning: discarding what only commits before a node's retention window reach.
//!
//! [`Pruner::register_tries`] and [`Pruner::sweep_tries`] run inside each
//! commit's transaction. They garbage-collect superseded trie rows: a row
//! superseded at commit `s` is reached only by roots before `s`, so it may be
//! deleted once `s ≤ head − window`. [`Pruner::prune_commit_keyed_rows`] drops
//! a caller's own rows keyed by commit, such as `Roots`, outside the window.
//! [`Pruner::sweep_history`] groups eligible pre-images by item to update each
//! bitmap once, then deletes the pre-images in changeset order in the same
//! transaction. Both sweeps run every commit, capped by
//! [`PruningConfig::max_sweep_rows`]; the rest wait for the next commits.

mod error;
mod gc;
mod history;

pub use error::{PruningError, Result};
pub use gc::STALE;

use std::num::NonZeroUsize;
use std::ops::Bound;

use golemdb_storage::{ReadTransaction, Table, WriteTransaction, scan};

/// Default for [`PruningConfig::max_sweep_rows`].
pub const DEFAULT_MAX_SWEEP_ROWS: NonZeroUsize = NonZeroUsize::new(40_000).unwrap();

/// Node-local pruning settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PruningConfig {
    window: u64,
    max_sweep_rows: NonZeroUsize,
}

impl PruningConfig {
    /// Keep every root of the last `window` commits, and the head, readable.
    /// Each sweep deletes at most [`DEFAULT_MAX_SWEEP_ROWS`] rows per commit.
    pub const fn new(window: u64) -> Self {
        Self {
            window,
            max_sweep_rows: DEFAULT_MAX_SWEEP_ROWS,
        }
    }

    /// Delete at most `rows` rows per sweep and commit.
    pub const fn with_max_sweep_rows(mut self, rows: NonZeroUsize) -> Self {
        self.max_sweep_rows = rows;
        self
    }

    /// Number of previous commits retained in addition to the head.
    pub const fn window(&self) -> u64 {
        self.window
    }

    /// Most due rows one commit takes, independently for trie GC, each changeset
    /// table and each segment's metadata. Due rows past it wait for the next
    /// commits, so commits must not keep making more rows due than this, or the
    /// backlog grows.
    pub const fn max_sweep_rows(&self) -> NonZeroUsize {
        self.max_sweep_rows
    }
}

/// Prunes inside each commit's transaction, by its configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pruner {
    config: PruningConfig,
}

impl Pruner {
    /// A pruner with `config`.
    pub const fn new(config: PruningConfig) -> Self {
        Self { config }
    }

    pub const fn config(&self) -> PruningConfig {
        self.config
    }

    /// Initialize pruning metadata in a new database's genesis transaction,
    /// including when pruning is disabled. Never use this to repair an existing
    /// database; existing metadata is preserved and returns `AlreadyExists`.
    pub fn initialize(tx: &mut impl WriteTransaction) -> Result<()> {
        history::initialize(tx)
    }

    /// Validate persisted pruning metadata against the snapshot head and genesis minimum,
    /// including when pruning is disabled. Does not repair metadata or scan history.
    pub fn validate(tx: &impl ReadTransaction, head: u64, min_retention: u64) -> Result<()> {
        history::validate(tx, head, min_retention)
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
        config: Option<PruningConfig>,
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
        config: Option<PruningConfig>,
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
    /// [`PruningConfig::max_sweep_rows`].
    pub fn sweep_tries(&self, tx: &mut impl WriteTransaction, head: u64) -> Result<()> {
        gc::sweep(tx, self.cutoff(head), self.config.max_sweep_rows.get())
    }

    /// Prune the oldest due cell and index-container pre-images, at most
    /// [`PruningConfig::max_sweep_rows`] per table. Abort the writer on error.
    pub fn sweep_history(&self, tx: &mut impl WriteTransaction, head: u64) -> Result<()> {
        let max_rows = self.config.max_sweep_rows.get();
        history::sweep(tx, head, self.cutoff(head), max_rows)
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
