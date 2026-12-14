//! Grave sweeping. `Cell` and `Index` keep their graves after every live row
//! (see `golemdb_cells::grave_key` and `golemdb_index::grave_key`). A sweep
//! visits a bounded run of one table's graves in key order, from where the
//! table's last sweep stopped, and deletes those whose deletion, which each
//! grave holds, is before the history floor; it reads no `Log` row. Past the
//! last grave, the next sweep starts again at the first.

use golemdb_history::Node;
use golemdb_storage::{Table, WriteTransaction};

use crate::{
    Result,
    floor::{SUPERBLOCK, Visit, trail},
};

/// One table's graves, as a sweep visits them.
#[derive(Clone, Copy)]
pub(crate) struct Graves {
    table: Table,
    /// Superblock key of the next key the table's sweep visits.
    position: &'static [u8],
    /// The key of the grave of a live key: of the empty key, the first grave.
    grave_key: fn(&[u8]) -> Vec<u8>,
    /// The deletion's node a grave holds.
    node: fn(&[u8]) -> Result<Node>,
}

/// The graves of `Cell`.
pub(crate) const CELL: Graves = Graves {
    table: golemdb_cells::tables::CELL,
    position: b"cell_sweep",
    grave_key: golemdb_cells::grave_key,
    node: |row| Ok(golemdb_cells::row::grave_node(row)?),
};

/// The graves of `Index`.
pub(crate) const INDEX: Graves = Graves {
    table: golemdb_index::tables::INDEX,
    position: b"index_sweep",
    grave_key: golemdb_index::grave_key,
    node: |row| Ok(golemdb_index::row::grave_node(row)?),
};

/// Visit up to `budget` of `graves` from where the last sweep stopped,
/// deleting those whose deletion is before `floor`, and store where the next
/// sweep starts: past the last grave visited, or at the first once none is
/// left.
pub(crate) fn sweep(
    tx: &mut impl WriteTransaction,
    graves: Graves,
    floor: u64,
    budget: usize,
) -> Result<()> {
    let first = (graves.grave_key)(&[]);
    let from = tx.get(SUPERBLOCK, graves.position)?;
    let from = from.unwrap_or_else(|| first.clone());
    let next = trail(tx, graves.table, from, None, budget, |_, value| {
        let expired = (graves.node)(value)?.commit < floor;
        Ok(if expired { Visit::Delete } else { Visit::Keep })
    })?;
    tx.put(SUPERBLOCK, graves.position, &next.unwrap_or(first))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use golemdb_storage::{MemoryStore, ReadTransaction, Store, scan_prefix};

    use super::*;
    use crate::PruningError;

    /// Graves deleted at commits 1 to 6, after a live row: each sweep visits
    /// its budget of them in key order from where the last stopped, deleting
    /// those deleted before the floor and keeping the rest and the live row;
    /// past the last grave, the next sweep starts again at the first.
    #[test]
    fn sweeps_take_turns_over_the_graves_and_delete_the_expired() {
        for graves in [CELL, INDEX] {
            let store = MemoryStore::new();
            let mut tx = store.begin_write().unwrap();
            let grave = |n: u8| (graves.grave_key)(&[n; 9]);
            tx.put(graves.table, &[1; 9], b"live").unwrap();
            for n in 1..=6u8 {
                let node = Node::created(0).next(n.into());
                tx.put(graves.table, &grave(n), &node.grave()).unwrap();
            }
            let rows = |tx: &<MemoryStore as Store>::Write<'_>| -> Vec<Vec<u8>> {
                let rows = scan_prefix(tx, graves.table, vec![]).unwrap();
                rows.map(|row| row.unwrap().0).collect()
            };
            let live = vec![1; 9];
            // Graves 1 to 4: 1 to 3 go.
            sweep(&mut tx, graves, 4, 4).unwrap();
            assert_eq!(rows(&tx), [live.clone(), grave(4), grave(5), grave(6)]);
            // Graves 5 and 6, then the end: 5 goes.
            sweep(&mut tx, graves, 6, 4).unwrap();
            assert_eq!(rows(&tx), [live.clone(), grave(4), grave(6)]);
            // From the first again, one at a time.
            sweep(&mut tx, graves, 7, 1).unwrap();
            assert_eq!(rows(&tx), [live.clone(), grave(6)]);
            sweep(&mut tx, graves, 7, 1).unwrap();
            assert_eq!(rows(&tx), [live]);
            sweep(&mut tx, graves, 7, 1).unwrap();
            let next = tx.get(SUPERBLOCK, graves.position).unwrap();
            assert_eq!(next, Some((graves.grave_key)(&[])));
        }
    }

    /// A malformed grave is corruption, and the sweep leaves every row.
    #[test]
    fn a_malformed_grave_fails_the_sweep() {
        let store = MemoryStore::new();
        let mut tx = store.begin_write().unwrap();
        tx.put(CELL.table, &(CELL.grave_key)(b"x"), b"bad").unwrap();
        assert!(matches!(
            sweep(&mut tx, CELL, 10, 4),
            Err(PruningError::Cells(_))
        ));
        assert!(tx.get(SUPERBLOCK, CELL.position).unwrap().is_none());
    }
}
