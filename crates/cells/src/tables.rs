//! Physical tables shared with the engine, updated in its transaction.

use golemdb_history::Chains;
use golemdb_merkle::TrieTable;
use golemdb_storage::Table;

pub use golemdb_storage::{LOG, kind};

/// Live cells, keyed by [`crate::CellKey::encode`]; then, after every live
/// cell, the graves: a row per deleted cell, keyed by [`crate::grave_key`] and
/// holding the deletion's node, until pruning sweeps it once the history floor
/// passes the deletion. `Index` keeps its graves the same way, after its live
/// rows.
pub const CELL: Table = Table("Cell");
/// The cell trie's branches.
pub const CELL_TRIE: TrieTable = TrieTable::new(LOG, kind::CELL_TRIE);
/// Where cells keep their skip chains.
pub const CELL_CHAINS: Chains = Chains::new(LOG, kind::CELL_CHANGE);
