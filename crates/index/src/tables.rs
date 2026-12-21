//! Physical table names shared with the engine. Writes belong to one transaction.
use golemdb_history::Chains;
use golemdb_merkle::TrieTable;
use golemdb_storage::Table;

pub use golemdb_storage::{LOG, kind};

/// Live containers keyed by [`crate::IndexKey`], `term ‖ hi48`, each holding
/// its canonical Roaring bytes, the payload of an index trie leaf, and its
/// last change's stamp; then, after every live row, the graves: a row per
/// deleted container, keyed `0xFF ‖ term ‖ hi48` and holding the deletion's
/// node, until pruning sweeps it once the history floor passes the deletion
/// (see [`crate::grave_key`]). `Cell` keeps its graves the same way, after its
/// live rows.
/// Live keys are in term order, so a term's containers are contiguous, and a
/// term exists exactly while it has a live container.
pub const INDEX: Table = Table("Index");
/// The index trie's branches.
pub const INDEX_TRIE: TrieTable = TrieTable::new(LOG, kind::INDEX_TRIE);
/// Where containers keep their skip chains.
pub const INDEX_CHAINS: Chains = Chains::new(LOG, kind::INDEX_CHANGE);
