//! Pruning: discarding what only commits before a database's retention
//! window reach.
//!
//! [`Pruner::prune_history`] moves the history floor to `head − window` at
//! once: reads before it are refused, and the roots retained are those from
//! the floor on. The cell and container history and the [`Roots`] rows of
//! the commits before it go after it, in key order, a bounded run per commit:
//! a huge commit's rows go over several. [`Pruner::sweep_graves`] deletes the
//! graves of deletions below the floor, a bounded run of each table's graves
//! per commit. [`Pruner::prune_tries`] then rolls the head's tries and
//! deletes the trie rows no retained root reaches the same way, advancing the
//! trie floor. Each branch reference carries its subtrie's reach, the oldest
//! commit of a row in it, so the roll finds the rows to rewrite from the
//! tries themselves.

mod error;
mod floor;
mod graves;
mod history;
mod roots;
mod tries;

pub use error::{PruningError, Result};
pub use roots::Roots;
pub use tries::Rolled;

use std::collections::BTreeMap;

use golemdb_merkle::HashProvider;
use golemdb_storage::{ReadTransaction, WriteTransaction};

/// The most rows a commit's roll may rewrite, or one of its deletes visit
/// (see [`budget`]).
pub const MAX_BATCH_ROWS: usize = 40_000;

/// The fewest rows a commit's roll may rewrite, or one of its deletes visit
/// (see [`budget`]).
pub const MIN_BATCH_ROWS: usize = 1024;

/// The rows a commit's roll may rewrite, or one of its deletes (of history,
/// of a table's graves, or of trie rows) visit, for the `written` rows of
/// that kind the commit wrote: twice that, at least [`MIN_BATCH_ROWS`] and
/// at most [`MAX_BATCH_ROWS`]. The work runs about twice as fast as rows
/// arrive, and a commit that writes few or none still takes up to
/// [`MIN_BATCH_ROWS`] of what is due, so pruning catches up after a bulk
/// load, a huge commit or once a window is enabled, and quiet periods still
/// clean up graves.
pub fn budget(written: usize) -> usize {
    (2 * written).clamp(MIN_BATCH_ROWS, MAX_BATCH_ROWS)
}

/// The youngest age at which the tries roll. A roll at age `A` rewrites
/// about (still-reached trie rows ÷ `A`) rows per commit, which a smaller
/// window's age would push past the roll's largest budget on a large state.
pub const MIN_ROLL_AGE: u64 = 100;

/// Database-local pruning settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PruningConfig {
    window: u64,
    roll_age: u64,
    segments: BTreeMap<String, SegmentRetention>,
}

impl PruningConfig {
    /// Keep every root of the last `window` commits, and the head, readable.
    /// The tries roll at the window's age, at least [`MIN_ROLL_AGE`] (see
    /// [`Pruner::prune_tries`]).
    pub const fn new(window: u64) -> Self {
        let roll_age = if window > MIN_ROLL_AGE {
            window
        } else {
            MIN_ROLL_AGE
        };
        Self {
            window,
            roll_age,
            segments: BTreeMap::new(),
        }
    }

    /// The same window, with the tries rolling at `roll_age` commits instead,
    /// at least one. Any age keeps every retained root's rows; a young one
    /// rewrites more rows per commit and keeps fewer.
    pub const fn with_roll_age(mut self, roll_age: u64) -> Self {
        self.roll_age = roll_age;
        self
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

    /// Commits a trie row may age before the roll rewrites it.
    pub const fn roll_age(&self) -> u64 {
        self.roll_age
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

    /// Store the history floor, the position the deletes of history rows go
    /// on from and the trie floor at zero in a new database's genesis
    /// transaction, including when pruning is disabled. Never use this to
    /// repair an existing database; existing metadata is preserved and
    /// returns `AlreadyExists`.
    pub fn initialize(tx: &mut impl WriteTransaction) -> Result<()> {
        floor::initialize(tx)
    }

    /// Validate the stored floor and positions against the head of the same
    /// snapshot and the genesis minimum retention, including when pruning is
    /// disabled: the history floor at or before the head less
    /// `min_retention`, the position of the deletes of history rows at or
    /// before the floor, and the trie floor at or before the reach of the
    /// roots at the history floor. Does not repair metadata or scan history.
    pub fn validate(tx: &impl ReadTransaction, head: u64, min_retention: u64) -> Result<()> {
        floor::validate(tx, head, min_retention)
    }

    /// The history floor in this snapshot: reads before it are refused. 0 until
    /// something is pruned; it never decreases.
    pub fn history_floor(tx: &impl ReadTransaction) -> Result<u64> {
        history::floor(tx)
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

    /// The trie floor, where the deletes of trie rows go on from: every trie
    /// row of commits before it is gone.
    pub fn trie_floor(tx: &impl ReadTransaction) -> Result<u64> {
        floor::read(tx, floor::TRIE_FLOOR)
    }

    /// Raise the history floor to [`Pruner::cutoff`] at once, never lowering
    /// it: reads before it are refused from this commit on. Then delete the
    /// change and roots rows of commits before it, in key order from where
    /// the last commit stopped, visiting at most [`budget`]`(history_rows)`
    /// rows, `history_rows` being the change rows this commit wrote. A huge
    /// commit's rows, or what a shrunk window or pruning enabled on a long
    /// history leaves behind, go over several commits, and are never read
    /// meanwhile.
    pub fn prune_history(
        &self,
        tx: &mut impl WriteTransaction,
        head: u64,
        history_rows: usize,
    ) -> Result<()> {
        history::prune(tx, self.cutoff(head), budget(history_rows))
    }

    /// Sweep the graves of `Cell` and `Index`, of which this commit wrote
    /// `cell_graves` and `index_graves`: visit the next graves of each in key
    /// order, wrapping to the first at the end, and delete those whose
    /// deletion is before the history floor. Each table's sweep visits
    /// [`budget`]`(graves)` graves, `graves` being those the commit wrote
    /// there, so it runs about twice as fast as graves arrive: an expired
    /// grave lives about two windows at most. An expired grave is harmless:
    /// reads at or after the floor find its item absent either way, and a
    /// re-creation continues the item's chain from it, whose links to pruned
    /// rows are never followed. Run it after [`Pruner::prune_history`] in the
    /// same transaction, so the floor is this commit's.
    pub fn sweep_graves(
        &self,
        tx: &mut impl WriteTransaction,
        cell_graves: usize,
        index_graves: usize,
    ) -> Result<()> {
        let floor = history::floor(tx)?;
        graves::sweep(tx, graves::CELL, floor, budget(cell_graves))?;
        graves::sweep(tx, graves::INDEX, floor, budget(index_graves))
    }

    /// Roll the tries of commit `head`, whose roots are `roots` and which wrote
    /// `trie_rows` trie rows, then drop the trie rows of every commit no
    /// retained root (from the history floor on) reaches. Run it after
    /// [`Pruner::prune_history`] in the same transaction, so the floor is this
    /// commit's. Returns the roots to publish: the same hashes, with new
    /// locators and reaches if a root row was rewritten.
    ///
    /// The roll age `A` is the configured one, at least one commit: commit `h`
    /// rewrites under itself the trie rows before `h − A + 1` its tries still
    /// reach, the rows of the oldest reached commits first, and stops
    /// descending after a quarter of [`budget`]`(trie_rows)` rewritten rows,
    /// about half the rows the commit wrote, so a commit that wrote none
    /// still rolls, leaving the rest to the next commits.
    /// Once caught up, the tries of a commit `T` reach no row before
    /// `T − A + 1`: trie rows of about the window plus `A` commits are kept,
    /// and each row still reached is rewritten at most once per `A` commits.
    /// When the budget can't keep up with about (still-reached trie rows ÷
    /// `A`) per commit, the reach lags and the effective roll age grows to
    /// about (still-reached trie rows ÷ that budget), as it does on a large
    /// trie under a short window, but the reach still advances, as the
    /// oldest rows always go first. Then the trie rows of
    /// commits before the reach of the oldest retained root go, in key order
    /// from the trie floor, visiting at most [`budget`] of the trie rows the
    /// commit wrote and rolled: the trie floor follows that reach, which lags
    /// with the roll and never goes back, and a huge commit's rows go over
    /// several commits.
    pub fn prune_tries(
        &self,
        tx: &mut impl WriteTransaction,
        head: u64,
        roots: Roots,
        trie_rows: usize,
        hasher: &impl HashProvider,
    ) -> Result<Rolled> {
        let below = (head + 1).saturating_sub(self.config.roll_age.max(1));
        let rolled = tries::roll(tx, head, below, budget(trie_rows) / 4, roots, hasher)?;
        let retained = history::floor(tx)?;
        let budget = budget(trie_rows + rolled.rows);
        tries::drop_unretained(tx, head, retained, rolled.roots, budget)?;
        Ok(rolled)
    }

    /// The history floor's target at `head`: `head − window`. The floor
    /// stays above it after the window grows.
    pub const fn cutoff(&self, head: u64) -> u64 {
        head.saturating_sub(self.config.window)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window under [`MIN_ROLL_AGE`] rolls at that age, a longer one at its
    /// own, and an explicit age replaces either.
    #[test]
    fn the_roll_age_is_the_window_at_least_the_minimum() {
        assert_eq!(PruningConfig::new(10).roll_age(), MIN_ROLL_AGE);
        assert_eq!(PruningConfig::new(1000).roll_age(), 1000);
        assert_eq!(PruningConfig::new(10).with_roll_age(4).roll_age(), 4);
        assert_eq!(PruningConfig::new(10).with_roll_age(4).window(), 10);
    }
}
