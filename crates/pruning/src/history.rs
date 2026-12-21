//! Cell and container history pruning, with the commits' roots rows. A new
//! database has complete history from commit zero. The history floor moves to
//! its target at once, and reads before it are refused; the rows before it go
//! after it, in key order, a bounded run per commit, and are never read again.
//! Changing the pruning window never lowers the floor.

use golemdb_storage::{ReadTransaction, WriteTransaction, kind};

use crate::{
    PruningConfig, PruningError, Result,
    floor::{self, HISTORY_DROP, HISTORY_FLOOR, SUPERBLOCK},
};

pub(crate) fn validate_target(
    tx: &impl ReadTransaction,
    head: u64,
    requested: u64,
    config: Option<&PruningConfig>,
) -> Result<()> {
    if requested > head {
        return Err(PruningError::CommitInFuture { requested, head });
    }
    let earliest = earliest(tx, head, config)?;
    if requested < earliest {
        return Err(PruningError::CommitOutsideHistory {
            requested,
            earliest,
            head,
        });
    }
    Ok(())
}

/// The earliest commit reads may target: the later of the window's start and
/// the history floor.
pub(crate) fn earliest(
    tx: &impl ReadTransaction,
    head: u64,
    config: Option<&PruningConfig>,
) -> Result<u64> {
    let floor = floor(tx)?;
    if floor > head {
        return Err(PruningError::InvalidMetadata("history floor exceeds head"));
    }
    Ok(config.map_or(floor, |config| {
        head.saturating_sub(config.window()).max(floor)
    }))
}

/// Raise the history floor to `to` unless it is past it, then delete the
/// change and roots rows of commits before the floor, visiting up to `budget`
/// rows from where the last run stopped (see [`floor::drop_below`]). Chain
/// walks for targets at or after the floor never reach what is left.
pub(crate) fn prune(tx: &mut impl WriteTransaction, to: u64, budget: usize) -> Result<()> {
    let floor = floor(tx)?;
    if to > floor {
        tx.put(SUPERBLOCK, HISTORY_FLOOR, &to.to_be_bytes())?;
    }
    let kinds = kind::CELL_CHANGE..=kind::ROOTS;
    floor::drop_below(tx, HISTORY_DROP, floor.max(to), kinds, budget)
}

/// The earliest commit whose history is complete.
pub(crate) fn floor(tx: &impl ReadTransaction) -> Result<u64> {
    floor::read(tx, HISTORY_FLOOR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use golemdb_storage::{LOG, MemoryStore, Store, log_key, scan_prefix, split_log_key};

    #[test]
    fn supported_targets_respect_window_and_previous_cleanup() {
        let store = MemoryStore::new();
        let mut tx = store.begin_write().unwrap();
        floor::initialize(&mut tx).unwrap();
        for (head, floor, window, earliest) in [
            (0, 0, None, 0),
            (0, 0, Some(0), 0),
            (5, 0, Some(10), 0),
            (10, 0, Some(3), 7),
            (10, 8, Some(3), 8),
            (10, 8, Some(100), 8),
            (10, 8, None, 8),
            (10, 0, Some(0), 10),
            (1000, 0, Some(64), 936),
            (1000, 0, Some(256), 744),
        ] {
            tx.put(SUPERBLOCK, HISTORY_FLOOR, &u64::to_be_bytes(floor))
                .unwrap();
            for target in 0..=head + 1 {
                let result =
                    validate_target(&tx, head, target, window.map(PruningConfig::new).as_ref());
                if target > head {
                    assert!(
                        matches!(result, Err(PruningError::CommitInFuture { requested, head: h }) if requested == target && h == head)
                    );
                } else if target < earliest {
                    assert!(
                        matches!(result, Err(PruningError::CommitOutsideHistory { requested, earliest: e, head: h }) if requested == target && e == earliest && h == head)
                    );
                } else {
                    result.unwrap();
                }
            }
        }
    }

    #[test]
    fn target_validation_never_infers_coverage_from_missing_or_invalid_metadata() {
        let store = MemoryStore::new();
        let mut tx = store.begin_write().unwrap();
        for bytes in [None, Some(vec![0; 7]), Some(11u64.to_be_bytes().to_vec())] {
            if let Some(bytes) = bytes {
                tx.put(SUPERBLOCK, HISTORY_FLOOR, &bytes).unwrap();
            }
            assert!(matches!(
                validate_target(&tx, 10, 0, None),
                Err(PruningError::InvalidMetadata(_))
            ));
        }
    }

    /// Commits 1–4 each write a row of every kind. Pruning to 3 moves the
    /// floor there and drops the change and roots rows of commits 1 and 2,
    /// and keeps every trie row and everything from commit 3 on.
    #[test]
    fn pruning_drops_history_below_the_floor() {
        let store = MemoryStore::new();
        let mut tx = store.begin_write().unwrap();
        floor::initialize(&mut tx).unwrap();
        for commit in 1..=4 {
            for kind in 0..=kind::INDEX_TRIE {
                tx.put(LOG, &log_key(commit, kind, b"x"), b"row").unwrap();
            }
        }
        prune(&mut tx, 3, usize::MAX).unwrap();
        assert_eq!(floor(&tx).unwrap(), 3);
        for row in scan_prefix(&tx, LOG, vec![]).unwrap() {
            let (commit, kind, _) = split_log_key(&row.unwrap().0).unwrap();
            assert!(commit >= 3 || kind >= kind::HISTORY_END);
        }
        let kept = scan_prefix(&tx, LOG, vec![]).unwrap().count();
        assert_eq!(kept, 2 * 2 + 2 * 5);
    }

    /// The floor moves to its target at once and never back, while each call
    /// deletes at most its budget of the rows before it, from where the last
    /// stopped, splitting a commit if need be.
    #[test]
    fn the_floor_moves_at_once_and_its_rows_trail() {
        let store = MemoryStore::new();
        let mut tx = store.begin_write().unwrap();
        floor::initialize(&mut tx).unwrap();
        for commit in 1..=4 {
            for item in [&b"x"[..], b"y"] {
                tx.put(LOG, &log_key(commit, kind::INDEX_CHANGE, item), b"row")
                    .unwrap();
            }
        }
        let history = |tx: &<MemoryStore as Store>::Write<'_>| {
            let rows = scan_prefix(tx, LOG, vec![])
                .unwrap()
                .map(|row| row.unwrap().0);
            rows.map(|key| split_log_key(&key).unwrap().0)
                .collect::<Vec<_>>()
        };
        prune(&mut tx, 4, 3).unwrap();
        assert_eq!(floor(&tx).unwrap(), 4);
        assert_eq!(history(&tx), [2, 3, 3, 4, 4]);
        // A lower target leaves the floor, and the rows still go.
        prune(&mut tx, 2, 3).unwrap();
        assert_eq!(floor(&tx).unwrap(), 4);
        assert_eq!(history(&tx), [4, 4]);
        prune(&mut tx, 5, usize::MAX).unwrap();
        assert_eq!(floor(&tx).unwrap(), 5);
        assert!(history(&tx).is_empty());
    }

    /// One commit changing many cells, then light commits under a small
    /// window: the floor moves with the head, and the huge commit's change
    /// rows go over several commits, in key order, each commit deleting at
    /// most its budget. Reads at every commit from the floor on stay right
    /// throughout.
    #[test]
    fn a_huge_commit_is_deleted_in_pieces() {
        use golemdb_cells::{CellChange, CellKey, CellNameRef, CellReader, CellValue, Cells};
        use golemdb_merkle::{Keccak256Hasher, RootRef};

        use crate::{Pruner, budget};

        const CELLS: u64 = 3_000;
        const HUGE: u64 = 2;
        const WINDOW: u64 = 2;
        let store = MemoryStore::new();
        let mut tx = store.begin_write().unwrap();
        floor::initialize(&mut tx).unwrap();
        tx.commit().unwrap();
        let cells = Cells::new(&Keccak256Hasher);
        let pruner = Pruner::new(PruningConfig::new(WINDOW).with_roll_age(WINDOW));
        let key = |i: u64| CellKey::new(64, CellNameRef::raw(&i.to_be_bytes()));
        // Commit 1 writes every cell, `HUGE` every cell again, and each later
        // commit cell 0 alone, each with its commit.
        let value = |i: u64, at: u64| {
            (at > 0).then(|| CellValue::from_u64(if i == 0 { at } else { at.min(HUGE) }))
        };
        let history = |tx: &<MemoryStore as Store>::Write<'_>| -> Vec<Vec<u8>> {
            let rows = scan_prefix(tx, LOG, vec![]).unwrap();
            (rows.map(|row| row.unwrap().0))
                .filter(|key| split_log_key(key).unwrap().1 < kind::HISTORY_END)
                .collect()
        };
        let of = |rows: &[Vec<u8>], commit: u64| -> Vec<Vec<u8>> {
            (rows.iter())
                .filter(|key| split_log_key(key).unwrap().0 == commit)
                .cloned()
                .collect()
        };
        let (mut root, mut huge, mut pieces) = (RootRef::Empty, Vec::new(), 0);
        for commit in 1..=12 {
            let mut tx = store.begin_write().unwrap();
            let changed = if commit <= HUGE { CELLS } else { 1 };
            let changes = (0..changed).map(|i| CellChange::Put {
                key: key(i),
                value: CellValue::from_u64(commit),
            });
            root = cells.apply(&mut tx, commit, root, changes).unwrap().root;
            let before = history(&tx);
            let written = of(&before, commit).len();
            pruner.prune_history(&mut tx, commit, written).unwrap();
            let after = history(&tx);
            let floor = floor(&tx).unwrap();
            assert_eq!(floor, commit.saturating_sub(WINDOW));
            let deleted = before.len() - after.len();
            assert!(deleted <= budget(written), "{deleted} rows at {commit}");
            if commit == HUGE {
                huge = of(&after, HUGE);
                assert_eq!(huge.len(), CELLS as usize);
            }
            let left = of(&after, HUGE);
            assert!(huge.ends_with(&left), "out of key order at {commit}");
            pieces += usize::from(left.len() < of(&before, HUGE).len());
            tx.commit().unwrap();
            let tx = store.begin_read().unwrap();
            for at in floor..=commit {
                let reader = CellReader::at(&tx, at);
                for i in 0..CELLS {
                    assert_eq!(reader.get(&key(i)).unwrap(), value(i, at), "{i} at {at}");
                }
            }
        }
        let tx = store.begin_write().unwrap();
        assert!(of(&history(&tx), HUGE).is_empty());
        assert!(pieces >= 3, "deleted in {pieces} commits");
    }
}
