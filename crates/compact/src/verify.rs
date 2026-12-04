use golemdb_branch::{head_roots, read_head_state};
use golemdb_cells::{CELL_BRANCH_DOMAIN, tables::CELL_TRIE};
use golemdb_index::{INDEX_BRANCH_DOMAIN, tables::INDEX_TRIE};
use golemdb_merkle::{HashProvider, Trie};
use golemdb_storage::Store;

use crate::Result;

/// Read the head in full with the engine's readers. Runs after the deletions,
/// so it reports a wrongly deleted row rather than preventing it.
pub(crate) fn verify_head<H: HashProvider>(store: &impl Store, hasher: &H) -> Result<()> {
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
