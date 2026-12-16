//! What pruning keeps in `Superblock`, and the trailing job its deletes
//! share. Reads before the history floor are refused. The change and roots
//! rows of commits before it go after it, in key order: below the history
//! drop's position, they are gone. Below the trie floor, the trie drop's
//! position, the commits' trie rows are gone.

use std::ops::RangeInclusive;

use golemdb_storage::{
    LOG, ReadCursor, ReadTransaction, Table, WriteTransaction, log_key, split_log_key,
};

use crate::{PruningError, Result, Roots};

pub(crate) const SUPERBLOCK: Table = Table("Superblock");
/// Superblock key of the history floor.
pub(crate) const HISTORY_FLOOR: &[u8] = b"history_floor";
/// Superblock key of the history drop's position.
pub(crate) const HISTORY_DROP: &[u8] = b"history_drop";
/// Superblock key of the trie floor, the trie drop's position.
pub(crate) const TRIE_FLOOR: &[u8] = b"trie_floor";

/// Store the history floor and both positions at zero: complete history from
/// genesis. Existing metadata is kept, and returns `AlreadyExists`.
pub(crate) fn initialize(tx: &mut impl WriteTransaction) -> Result<()> {
    for key in [HISTORY_FLOOR, HISTORY_DROP, TRIE_FLOOR] {
        tx.insert(SUPERBLOCK, key, &0u64.to_be_bytes())?;
    }
    Ok(())
}

/// Check the history floor against the head less `min_retention`, and each
/// position against what its drop may delete: the history drop at or before
/// the history floor, the trie floor at or before the reach of the roots at
/// the history floor (the floor itself without its roots row).
pub(crate) fn validate(tx: &impl ReadTransaction, head: u64, min_retention: u64) -> Result<()> {
    let floor = read(tx, HISTORY_FLOOR)?;
    if floor > head {
        return Err(PruningError::InvalidMetadata("history floor exceeds head"));
    }
    if floor > head.saturating_sub(min_retention) {
        return Err(PruningError::InvalidMetadata(
            "history floor violates genesis minimum retention",
        ));
    }
    if read(tx, HISTORY_DROP)? > floor {
        return Err(PruningError::InvalidMetadata(
            "history drop exceeds history floor",
        ));
    }
    let reach = Roots::read(tx, floor)?.map_or(floor, |roots| roots.reach(floor));
    if read(tx, TRIE_FLOOR)? > reach {
        return Err(PruningError::InvalidMetadata(
            "trie floor exceeds the retained reach",
        ));
    }
    Ok(())
}

/// The commit stored under `key`; a missing or malformed one is invalid
/// metadata.
pub(crate) fn read(tx: &impl ReadTransaction, key: &[u8]) -> Result<u64> {
    let bytes = (tx.get(SUPERBLOCK, key)?).ok_or(PruningError::InvalidMetadata("missing floor"))?;
    let bytes = (bytes.try_into()).map_err(|_| PruningError::InvalidMetadata("malformed floor"))?;
    Ok(u64::from_be_bytes(bytes))
}

/// What a trailing job does with a row it visits.
pub(crate) enum Visit {
    /// Leave the row.
    Keep,
    /// Delete the row.
    Delete,
    /// Leave the row and go on from this key, which must sort after it.
    Seek(Vec<u8>),
}

/// A trailing job's run: visit up to `budget` rows of `table` in key order
/// from `from`, short of `end` if given, and delete those `visit` says to.
/// Returns the next key to visit; `None` once past the last row before `end`.
pub(crate) fn trail(
    tx: &mut impl WriteTransaction,
    table: Table,
    from: Vec<u8>,
    end: Option<&[u8]>,
    budget: usize,
    mut visit: impl FnMut(&[u8], &[u8]) -> Result<Visit>,
) -> Result<Option<Vec<u8>>> {
    let mut cursor = tx.cursor(table, &from)?;
    let (mut next, mut doomed) = (Some(from), Vec::new());
    for _ in 0..budget {
        let row = cursor.with_next(|row| {
            let (key, value) = row.filter(|(key, _)| end.is_none_or(|end| *key < end))?;
            Some(visit(key, value).map(|then| (key.to_vec(), then)))
        })?;
        let Some((mut key, then)) = row.transpose()? else {
            next = None;
            break;
        };
        match then {
            Visit::Keep => key.push(0),
            Visit::Delete => {
                doomed.push(key.clone());
                key.push(0);
            }
            Visit::Seek(to) => {
                cursor = tx.cursor(table, &to)?;
                key = to;
            }
        }
        next = Some(key);
    }
    drop(cursor);
    for key in &doomed {
        tx.delete(table, key)?;
    }
    Ok(next)
}

/// Delete the `Log` rows of `kinds` of the commits before `to`, trailing:
/// visit up to `budget` rows in key order from the commit stored under
/// `position`, skipping each commit's rows of other kinds (a skip counting as
/// a visit), and store the commit to go on from, before which every row of
/// `kinds` is gone. A position at or past `to` stays.
pub(crate) fn drop_below(
    tx: &mut impl WriteTransaction,
    position: &[u8],
    to: u64,
    kinds: RangeInclusive<u8>,
    budget: usize,
) -> Result<()> {
    let from = read(tx, position)?;
    if from >= to {
        return Ok(());
    }
    let first = *kinds.start();
    let (start, end) = (log_key(from, first, &[]), log_key(to, 0, &[]));
    let next = trail(tx, LOG, start, Some(&end), budget, |key, _| {
        let (commit, kind, _) =
            split_log_key(key).ok_or(PruningError::InvalidMetadata("malformed Log key"))?;
        if kinds.contains(&kind) {
            return Ok(Visit::Delete);
        }
        // Past the commit's rows of other kinds: those before `kinds`, or
        // the rest of the commit.
        let commit = if kind < first { commit } else { commit + 1 };
        Ok(Visit::Seek(log_key(commit, first, &[])))
    })?;
    let reached = (next.as_deref().and_then(split_log_key)).map_or(to, |(commit, ..)| commit);
    if reached > from {
        tx.put(SUPERBLOCK, position, &reached.to_be_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use golemdb_merkle::{BranchRef, RootRef};
    use golemdb_storage::{MemoryStore, StorageError, Store, kind, scan_prefix};

    use super::*;

    /// The floor and positions start at zero once and are never initialized
    /// again. The history floor is checked against the head less the minimum
    /// retention, the history drop against the history floor, and the trie
    /// floor against the reach of the roots at the history floor, or the
    /// floor without them.
    #[test]
    fn floors_are_checked_and_never_reinitialized() {
        let store = MemoryStore::new();
        let mut tx = store.begin_write().unwrap();
        assert!(matches!(
            validate(&tx, 0, 0),
            Err(PruningError::InvalidMetadata(_))
        ));
        initialize(&mut tx).unwrap();
        validate(&tx, 0, 0).unwrap();
        for key in [HISTORY_FLOOR, HISTORY_DROP, TRIE_FLOOR] {
            assert_eq!(read(&tx, key).unwrap(), 0);
        }
        let put =
            |tx: &mut <MemoryStore as Store>::Write<'_>, history: u64, drop: u64, trie: u64| {
                for (key, at) in [
                    (HISTORY_FLOOR, history),
                    (HISTORY_DROP, drop),
                    (TRIE_FLOOR, trie),
                ] {
                    tx.put(SUPERBLOCK, key, &at.to_be_bytes()).unwrap();
                }
            };
        put(&mut tx, 5, 5, 5);
        validate(&tx, 5, 0).unwrap();
        // The roots at 5 reach commit 3.
        let branch = BranchRef {
            hash: [0; 32],
            commit: 5,
            reach: 3,
        };
        let roots = Roots {
            state: RootRef::Branch(branch),
            index: RootRef::Empty,
        };
        tx.put(LOG, &Roots::key(5), &roots.encode()).unwrap();
        put(&mut tx, 5, 2, 3);
        validate(&tx, 9, 0).unwrap();
        validate(&tx, 9, 4).unwrap();
        assert!(matches!(
            validate(&tx, 9, 5),
            Err(PruningError::InvalidMetadata(_))
        ));
        for (history, drop, trie, head) in [(5, 5, 3, 4), (5, 6, 3, 9), (5, 2, 4, 9)] {
            put(&mut tx, history, drop, trie);
            assert!(matches!(
                validate(&tx, head, 0),
                Err(PruningError::InvalidMetadata(_))
            ));
        }
        assert!(matches!(
            initialize(&mut tx),
            Err(PruningError::Storage(StorageError::AlreadyExists))
        ));
        assert_eq!(read(&tx, HISTORY_FLOOR).unwrap(), 5);
        for key in [HISTORY_FLOOR, HISTORY_DROP, TRIE_FLOOR] {
            tx.put(SUPERBLOCK, key, &[0; 7]).unwrap();
            assert!(matches!(
                read(&tx, key),
                Err(PruningError::InvalidMetadata(_))
            ));
            tx.delete(SUPERBLOCK, key).unwrap();
            assert!(matches!(
                read(&tx, key),
                Err(PruningError::InvalidMetadata(_))
            ));
        }
    }

    /// Commits 1 to 3 with two rows of every kind. A drop of the index
    /// change rows before commit 3 visits its budget of rows in key order
    /// from its position, a skip over other kinds counting as a visit, and
    /// stores the commit it goes on from, splitting a commit if need be. A
    /// position at or past the target stays.
    #[test]
    fn a_drop_trails_in_key_order_within_its_budget() {
        let store = MemoryStore::new();
        let mut tx = store.begin_write().unwrap();
        initialize(&mut tx).unwrap();
        for commit in 1..=3 {
            for kind in 0..=kind::INDEX_TRIE {
                for item in [b"x", b"y"] {
                    tx.put(LOG, &log_key(commit, kind, item), b"row").unwrap();
                }
            }
        }
        let index = kind::INDEX_CHANGE..=kind::INDEX_CHANGE;
        let mut run = |to, budget| {
            drop_below(&mut tx, HISTORY_DROP, to, index.clone(), budget).unwrap();
            let rows = scan_prefix(&tx, LOG, vec![])
                .unwrap()
                .map(|row| row.unwrap().0);
            let commits = rows
                .filter_map(|key| {
                    let (commit, kind, _) = split_log_key(&key).unwrap();
                    (kind == kind::INDEX_CHANGE).then_some(commit)
                })
                .collect::<Vec<_>>();
            (read(&tx, HISTORY_DROP).unwrap(), commits)
        };
        // Commit 1's change rows, skipped to its index rows.
        assert_eq!(run(3, 1), (1, vec![1, 1, 2, 2, 3, 3]));
        // Its index rows, one at a time.
        assert_eq!(run(3, 1), (1, vec![1, 2, 2, 3, 3]));
        assert_eq!(run(3, 1), (1, vec![2, 2, 3, 3]));
        // Its rows after them, skipped to commit 2's index rows, one of them.
        assert_eq!(run(3, 2), (2, vec![2, 3, 3]));
        // The other, a skip, and commit 3, which is not due.
        assert_eq!(run(3, 9), (3, vec![3, 3]));
        assert_eq!(run(3, 9), (3, vec![3, 3]));
        assert_eq!(run(2, 9), (3, vec![3, 3]));
        assert_eq!(scan_prefix(&tx, LOG, vec![]).unwrap().count(), 3 * 10 - 4);
    }
}
