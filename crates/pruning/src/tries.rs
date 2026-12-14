//! Rolling tries (see [`crate::Pruner::prune_tries`] for the rule). Each branch
//! reference carries the reach of its subtrie, the oldest commit of a row in
//! it, so the roll descends only into subtries holding a row to rewrite. The
//! trie rows of commits before the reach of the oldest retained root then go,
//! in key order, a bounded run per commit; no row a retained root reaches is
//! deleted. The reach of a commit's tries is in its roots row.

use golemdb_cells::{CELL_BRANCH_DOMAIN, tables::CELL_TRIE};
use golemdb_index::{INDEX_BRANCH_DOMAIN, tables::INDEX_TRIE};
use golemdb_merkle::{HashProvider, Trie};
use golemdb_storage::{WriteTransaction, kind};

use crate::{
    Result, Roots,
    floor::{self, TRIE_FLOOR},
};

/// What a commit's roll did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rolled {
    /// The roots to publish: the same hashes, with new locators where a root
    /// row was rewritten.
    pub roots: Roots,
    /// Rows rewritten under the commit.
    pub rows: usize,
}

/// Roll the tries of commit `head`, whose roots are `roots`, towards reaching
/// no row before `below`, oldest rows first. Each pass rewrites the rows of
/// the oldest commit either trie reaches, so rows rewritten under `head` wait
/// behind every older one. The passes share `max_rows`, counting every row
/// put, and the last stops descending once it is spent, so at most `max_rows`
/// rows plus a trie's depth are rewritten.
pub(crate) fn roll<W: WriteTransaction>(
    tx: &mut W,
    head: u64,
    below: u64,
    max_rows: usize,
    mut roots: Roots,
    hasher: &impl HashProvider,
) -> Result<Rolled> {
    let cells = Trie::new(CELL_TRIE, CELL_BRANCH_DOMAIN, hasher);
    let index = Trie::new(INDEX_TRIE, INDEX_BRANCH_DOMAIN, hasher);
    let mut rows = 0;
    loop {
        let reach = roots.reach(head);
        if reach >= below || rows >= max_rows {
            break;
        }
        let budget = max_rows - rows;
        let put = if roots.state.reach() == Some(reach) {
            let (state, put) = cells.roll(tx, head, roots.state, reach + 1, budget)?;
            roots.state = state;
            put
        } else {
            let (index, put) = index.roll(tx, head, roots.index, reach + 1, budget)?;
            roots.index = index;
            put
        };
        rows += put;
    }
    Ok(Rolled { roots, rows })
}

/// Delete the trie rows no root from `retained` on reaches: those of commits
/// before the reach of the roots at `retained`, which never goes back, from
/// the trie floor on, visiting up to `budget` rows (see
/// [`floor::drop_below`]). `roots` are the head's, as rolled.
pub(crate) fn drop_unretained(
    tx: &mut impl WriteTransaction,
    head: u64,
    retained: u64,
    roots: Roots,
    budget: usize,
) -> Result<()> {
    // The head's roots row is written after pruning, with the head.
    let to = if retained < head {
        Roots::read(tx, retained)?.map(|roots| roots.reach(retained))
    } else {
        Some(roots.reach(head))
    };
    if let Some(to) = to {
        let kinds = kind::CELL_TRIE..=kind::INDEX_TRIE;
        floor::drop_below(tx, TRIE_FLOOR, to, kinds, budget)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use golemdb_cells::{CELL_BRANCH_DOMAIN, CELL_TRIE_PATH_BYTES, tables::CELL_TRIE};
    use golemdb_index::{INDEX_BRANCH_DOMAIN, INDEX_TRIE_PATH_BYTES, tables::INDEX_TRIE};
    use golemdb_merkle::{
        BRANCH_SLOTS, BranchNodeCompact, Keccak256Hasher, LeafRef, RootRef, Trie,
    };
    use golemdb_storage::{
        LOG, MemoryStore, ReadTransaction, Store, WriteTransaction, kind, log_key, scan_prefix,
        split_log_key,
    };

    use super::{TRIE_FLOOR, drop_unretained, roll};
    use crate::{MIN_BATCH_ROWS, Pruner, PruningConfig, Roots, budget, floor};

    const N: usize = CELL_TRIE_PATH_BYTES;

    fn log_keys(tx: &impl ReadTransaction) -> Vec<Vec<u8>> {
        (scan_prefix(tx, LOG, vec![]).unwrap())
            .map(|row| row.unwrap().0)
            .collect()
    }

    fn commit_of(key: &[u8]) -> u64 {
        split_log_key(key).unwrap().0
    }

    fn is_trie_row(key: &[u8]) -> bool {
        split_log_key(key).unwrap().1 >= kind::HISTORY_END
    }

    fn trie_floor(tx: &impl ReadTransaction) -> u64 {
        floor::read(tx, TRIE_FLOOR).unwrap()
    }

    /// The oldest commit of a row the tries of `commit` reach, from its roots
    /// row.
    fn reach(tx: &impl ReadTransaction, commit: u64) -> Option<u64> {
        Some(Roots::read(tx, commit).unwrap()?.reach(commit))
    }

    /// A drop removes the trie rows of the commits from the trie floor up to
    /// the reach of the retained roots, in key order within its budget, and
    /// stores the trie floor; history and roots rows stay to history
    /// pruning. A drop to the floor or below changes nothing. A commit's
    /// reach comes from its roots row: its own commit for empty tries, none
    /// without the row; the head's, from its roots as rolled.
    #[test]
    fn a_drop_trails_up_to_the_retained_reach() {
        let db = MemoryStore::new();
        let mut tx = db.begin_write().unwrap();
        floor::initialize(&mut tx).unwrap();
        let empty = Roots {
            state: RootRef::Empty,
            index: RootRef::Empty,
        };
        for c in 1..=5u64 {
            tx.put(LOG, &log_key(c, kind::CELL_CHANGE, b"x"), b"old")
                .unwrap();
            tx.put(LOG, &Roots::key(c), &empty.encode()).unwrap();
            tx.put(LOG, &log_key(c, kind::CELL_TRIE, &[1]), b"node")
                .unwrap();
            tx.put(LOG, &log_key(c, kind::INDEX_TRIE, &[1]), b"node")
                .unwrap();
        }
        assert_eq!(reach(&tx, 4), Some(4));
        assert_eq!(reach(&tx, 9), None);
        let mut run = |retained, budget| {
            drop_unretained(&mut tx, 5, retained, empty, budget).unwrap();
            let trie: Vec<u64> = (log_keys(&tx).iter())
                .filter(|key| is_trie_row(key))
                .map(|key| commit_of(key))
                .collect();
            (trie, trie_floor(&tx))
        };
        assert_eq!(run(3, usize::MAX), (vec![3, 3, 4, 4, 5, 5], 3));
        assert_eq!(run(2, usize::MAX), (vec![3, 3, 4, 4, 5, 5], 3));
        // Commit 3's rows, then a skip over commit 4's history rows.
        assert_eq!(run(5, 3), (vec![4, 4, 5, 5], 4));
        // One row, splitting commit 4.
        assert_eq!(run(5, 1), (vec![4, 5, 5], 4));
        assert_eq!(run(5, usize::MAX), (vec![5, 5], 5));
        assert_eq!(log_keys(&tx).len(), 10 + 2);
    }

    /// Every branch row `root` reaches, each reference's reach checked
    /// against the oldest row of its subtrie.
    fn reachable(tx: &impl ReadTransaction, root: RootRef<N>) -> BTreeSet<Vec<u8>> {
        fn walk(
            tx: &impl ReadTransaction,
            root: RootRef<N>,
            route: Vec<u8>,
            seen: &mut BTreeSet<Vec<u8>>,
        ) -> Option<u64> {
            let RootRef::Branch(branch) = root else {
                return None;
            };
            let trie = Trie::<_, N>::new(CELL_TRIE, CELL_BRANCH_DOMAIN, &Keccak256Hasher);
            let key = trie.node_key(branch.commit, &route);
            let bytes = tx.get(LOG, &key).unwrap().expect("reachable row is stored");
            let node = BranchNodeCompact::<N>::decode(&bytes, branch.commit, &route).unwrap();
            seen.insert(key);
            let base = [&route[..], &node.unpack_prefix()].concat();
            let oldest = (0..BRANCH_SLOTS as u8)
                .filter_map(|slot| {
                    let child = node.child(slot)?;
                    walk(tx, child, [&base[..], &[slot]].concat(), seen)
                })
                .fold(branch.commit, u64::min);
            assert_eq!(branch.reach, oldest, "reach at {route:?}");
            Some(oldest)
        }
        let mut seen = BTreeSet::new();
        walk(tx, root, Vec::new(), &mut seen);
        seen
    }

    /// The roots row of `commit`, as publication writes it after the roll.
    fn put_roots(tx: &mut impl WriteTransaction, commit: u64, state: RootRef<N>) {
        let roots = Roots {
            state,
            index: RootRef::Empty,
        };
        tx.put(LOG, &Roots::key(commit), &roots.encode()).unwrap();
    }

    /// A long history written without pruning, then pruning with a small
    /// window and a tiny row budget: each commit rewrites and deletes a
    /// bounded number of rows until it has caught up.
    /// After every commit the head's roots reach an oldest commit that never
    /// decreases, every reach is exact, every row a retained root reaches is
    /// stored, and the tries walk as before.
    #[test]
    fn rolling_and_dropping_catch_up_in_bounded_steps() {
        const UNPRUNED: u64 = 150;
        const WINDOW: u64 = 2;
        const AGE: u64 = 16;
        const BUDGET: usize = 40;
        const DEPTH: usize = 2 * N;
        let db = MemoryStore::new();
        let mut tx = db.begin_write().unwrap();
        floor::initialize(&mut tx).unwrap();
        tx.commit().unwrap();
        let trie = Trie::<_, N>::new(CELL_TRIE, CELL_BRANCH_DOMAIN, &Keccak256Hasher);
        let mut state = 7u64;
        let mut random = move |bound: u64| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) % bound
        };
        let mut roots = vec![RootRef::<N>::Empty];
        let mut model = std::collections::BTreeMap::new();
        let (mut last_reach, mut caught_up) = (0, None);
        for commit in 1..=UNPRUNED + 60 {
            let pruned = commit > UNPRUNED;
            let mut tx = db.begin_write().unwrap();
            let edits: Vec<_> = (0..6)
                .map(|_| {
                    let mut path = [0; N];
                    path[..4].copy_from_slice(&(random(1 << 24) as u32).to_be_bytes());
                    let hash = (random(3) > 0).then(|| [random(255) as u8; 32]);
                    (path, hash)
                })
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_iter()
                .collect();
            for (path, hash) in &edits {
                match hash {
                    Some(hash) => model.insert(*path, *hash),
                    None => model.remove(path),
                };
            }
            let mut root = trie
                .apply(&mut tx, commit, roots[commit as usize - 1], edits)
                .unwrap();
            if pruned {
                let below = (commit + 1).saturating_sub(AGE);
                let floor_before = trie_floor(&tx);
                let rolled = roll(
                    &mut tx,
                    commit,
                    below,
                    BUDGET,
                    Roots {
                        state: root,
                        index: RootRef::Empty,
                    },
                    &Keccak256Hasher,
                )
                .unwrap();
                drop_unretained(&mut tx, commit, commit - WINDOW, rolled.roots, BUDGET).unwrap();
                assert!(rolled.rows <= BUDGET + DEPTH, "{} rows", rolled.rows);
                root = rolled.roots.state;
                put_roots(&mut tx, commit, root);
                let rows = reachable(&tx, root);
                let oldest = rows.iter().map(|row| commit_of(row)).min();
                let recorded = reach(&tx, commit).unwrap();
                assert_eq!(recorded, oldest.unwrap_or(commit));
                assert!(
                    recorded >= last_reach,
                    "{last_reach} → {recorded} at {commit}"
                );
                if recorded >= below {
                    caught_up.get_or_insert(commit);
                }
                last_reach = recorded;
                let dropped_to = trie_floor(&tx);
                assert!(dropped_to >= floor_before);
                let retained_reach = reach(&tx, commit - WINDOW).unwrap();
                assert!(dropped_to <= retained_reach.max(floor_before));
                for row in log_keys(&tx) {
                    if is_trie_row(&row) {
                        assert!(commit_of(&row) >= dropped_to, "a row below the trie floor");
                    }
                }
                for retained in commit - WINDOW..commit {
                    reachable(&tx, roots[retained as usize]);
                }
            } else {
                put_roots(&mut tx, commit, root);
            }
            let walked: Vec<_> = trie.walk(&tx, root).map(Result::unwrap).collect();
            let expected: Vec<_> = (model.iter())
                .map(|(path, hash)| LeafRef::new(*path, *hash))
                .collect();
            assert_eq!(walked, expected, "leaves at {commit}");
            tx.commit().unwrap();
            roots.push(root);
        }
        let caught_up = caught_up.expect("never caught up");
        assert!(caught_up > UNPRUNED + 2, "caught up at once ({caught_up})");
        assert!(trie_floor(&db.begin_read().unwrap()) > 0);
    }

    /// A bulk load at commit 1, then four leaves at odd commits and none at
    /// even ones: more rows still reached than the roll age times the budget,
    /// so the roll can't keep up. Every commit rolls up to a quarter of its
    /// [`budget`], a commit that wrote no trie rows included, so the head's
    /// reach still advances every few commits, the trie floor reaches the
    /// oldest retained root's reach every few commits, and the trie rows
    /// stored stay within a few times the rows the retained roots reach.
    #[test]
    fn a_roll_that_cannot_keep_up_still_advances_the_reach() {
        const COMMITS: u64 = 30;
        const BULK: u64 = 2_000;
        const WINDOW: u64 = 2;
        const DEPTH: usize = 2 * N;
        let db = MemoryStore::new();
        let mut tx = db.begin_write().unwrap();
        floor::initialize(&mut tx).unwrap();
        let pruner = Pruner::new(PruningConfig::new(WINDOW).with_roll_age(WINDOW));
        let trie = Trie::<_, N>::new(CELL_TRIE, CELL_BRANCH_DOMAIN, &Keccak256Hasher);
        let mut roots = vec![RootRef::<N>::Empty];
        let (mut last, mut advanced, mut lagged, mut idle) = (0, 0, false, 0);
        let mut dropped = 0;
        for commit in 1..=COMMITS {
            let leaves = match commit {
                1 => 0..BULK,
                c if c % 2 == 0 => 0..0,
                c => BULK + 4 * c..BULK + 4 * c + 4,
            };
            let edits = leaves.map(|i| {
                let mut path = [0; N];
                path[..4].copy_from_slice(&(i as u32).wrapping_mul(0x9e37_79b9).to_be_bytes());
                (path, Some([1; 32]))
            });
            let root = trie
                .apply(&mut tx, commit, roots[commit as usize - 1], edits)
                .unwrap();
            let written = (log_keys(&tx).iter())
                .filter(|key| is_trie_row(key) && commit_of(key) == commit)
                .count();
            pruner.prune_history(&mut tx, commit, 0).unwrap();
            let rolled = pruner
                .prune_tries(
                    &mut tx,
                    commit,
                    Roots {
                        state: root,
                        index: RootRef::Empty,
                    },
                    written,
                    &Keccak256Hasher,
                )
                .unwrap();
            assert!(rolled.rows <= budget(written) / 4 + DEPTH);
            put_roots(&mut tx, commit, rolled.roots.state);
            roots.push(rolled.roots.state);
            let below = commit - 1;
            let due = last < below;
            assert!(
                !due || rolled.rows > 0,
                "commit {commit} wrote {written} trie rows and rolled none while behind"
            );
            idle += usize::from(due && written == 0);
            let reached = reach(&tx, commit).unwrap();
            if reached > last || reached >= below {
                advanced = commit;
            }
            // A pass over the bulk load's rows takes a few commits.
            assert!(
                commit - advanced <= 5,
                "the reach stalled at {reached} by {commit}"
            );
            lagged |= reached < below;
            last = reached;
            let retained = commit.saturating_sub(WINDOW);
            let due = reach(&tx, retained).unwrap_or(0);
            if trie_floor(&tx) == due {
                dropped = commit;
            }
            // Deleting a pass's rows takes a few commits.
            assert!(
                commit - dropped <= 4,
                "the trie floor is at {} short of {due} at {commit}",
                trie_floor(&tx)
            );
            let reachable: BTreeSet<_> = (retained..=commit)
                .flat_map(|c| reachable(&tx, roots[c as usize]))
                .collect();
            let stored = (log_keys(&tx).iter())
                .filter(|key| is_trie_row(key))
                .count();
            assert!(
                stored <= 3 * reachable.len(),
                "{stored} trie rows stored for {} reached at {commit}",
                reachable.len()
            );
        }
        assert!(lagged, "the roll kept up");
        assert!(idle > 0, "no idle commit while the roll was behind");
    }

    /// A bulk load at commit 1, deleted at commit 2, then four leaves a
    /// commit under a small window: once the oldest retained root no longer
    /// reaches the bulk load's trie rows, they go over several commits, in
    /// key order, each commit deleting at most its budget, while every
    /// retained root's rows stay stored and the trie floor never goes back
    /// nor passes the oldest retained root's reach.
    #[test]
    fn a_huge_commits_trie_rows_are_deleted_in_pieces() {
        const BULK: u32 = 8_000;
        const WINDOW: u64 = 2;
        let db = MemoryStore::new();
        let mut tx = db.begin_write().unwrap();
        floor::initialize(&mut tx).unwrap();
        tx.commit().unwrap();
        let pruner = Pruner::new(PruningConfig::new(WINDOW).with_roll_age(WINDOW));
        let trie = Trie::<_, N>::new(CELL_TRIE, CELL_BRANCH_DOMAIN, &Keccak256Hasher);
        let trie_rows = |tx: &<MemoryStore as Store>::Write<'_>| -> Vec<Vec<u8>> {
            (log_keys(tx).into_iter())
                .filter(|key| is_trie_row(key))
                .collect()
        };
        let of = |rows: &[Vec<u8>], commit: u64| -> Vec<Vec<u8>> {
            (rows.iter())
                .filter(|key| commit_of(key) == commit)
                .cloned()
                .collect()
        };
        let mut roots = vec![RootRef::<N>::Empty];
        let (mut bulk, mut pieces, mut last_floor) = (Vec::new(), 0, 0);
        for commit in 1..=12u64 {
            let mut tx = db.begin_write().unwrap();
            let (leaves, hash) = match commit {
                1 => (0..BULK, Some([1; 32])),
                2 => (0..BULK, None),
                c => (BULK + 4 * c as u32..BULK + 4 * c as u32 + 4, Some([1; 32])),
            };
            let edits = leaves.map(|i| {
                let mut path = [0; N];
                path[..4].copy_from_slice(&i.wrapping_mul(0x9e37_79b9).to_be_bytes());
                (path, hash)
            });
            let root = trie
                .apply(&mut tx, commit, roots[commit as usize - 1], edits)
                .unwrap();
            let before = trie_rows(&tx);
            let written = of(&before, commit).len();
            pruner.prune_history(&mut tx, commit, 0).unwrap();
            let roots_now = Roots {
                state: root,
                index: RootRef::Empty,
            };
            let rolled = pruner
                .prune_tries(&mut tx, commit, roots_now, written, &Keccak256Hasher)
                .unwrap();
            put_roots(&mut tx, commit, rolled.roots.state);
            roots.push(rolled.roots.state);
            let after = trie_rows(&tx);
            // The roll adds rows of this commit alone.
            let older =
                |rows: &[Vec<u8>]| rows.iter().filter(|key| commit_of(key) < commit).count();
            let deleted = older(&before) - older(&after);
            assert!(
                deleted <= budget(written + rolled.rows),
                "{deleted} rows at {commit}"
            );
            if commit == 1 {
                bulk = of(&after, 1);
            }
            let left = of(&after, 1);
            assert!(bulk.ends_with(&left), "out of key order at {commit}");
            pieces += usize::from(left.len() < of(&before, 1).len());
            let retained = commit.saturating_sub(WINDOW);
            for c in retained..=commit {
                reachable(&tx, roots[c as usize]);
            }
            let floor = trie_floor(&tx);
            assert!(floor >= last_floor, "the trie floor went back at {commit}");
            let due = reach(&tx, retained).unwrap_or(0);
            assert!(floor <= due, "the trie floor passed {due} at {commit}");
            last_floor = floor;
            tx.commit().unwrap();
        }
        assert!(bulk.len() > 2 * MIN_BATCH_ROWS, "{} rows", bulk.len());
        let left = of(&trie_rows(&db.begin_write().unwrap()), 1);
        assert!(left.is_empty(), "{} rows left", left.len());
        assert!(pieces >= 3, "deleted in {pieces} commits");
    }

    /// 200 leaves of `hash`, their paths' leading bytes spread over the trie.
    fn leaves<const P: usize>(hash: u8) -> impl Iterator<Item = ([u8; P], Option<[u8; 32]>)> {
        (0..200u32).map(move |i| {
            let mut path = [0; P];
            path[..4].copy_from_slice(&i.wrapping_mul(0x9e37_79b9).to_be_bytes());
            (path, Some([hash; 32]))
        })
    }

    /// Both tries far behind, the index trie's rows the older: with a budget
    /// of a few rows per commit, the trie with the older reach rolls first,
    /// and the head's reach rises until both tries are caught up. Hashes and
    /// leaves stay as they were.
    #[test]
    fn the_older_trie_rolls_first_until_both_catch_up() {
        const BUDGET: usize = 4;
        const BELOW: u64 = 5;
        let db = MemoryStore::new();
        let mut tx = db.begin_write().unwrap();
        floor::initialize(&mut tx).unwrap();
        let cells = Trie::<_, N>::new(CELL_TRIE, CELL_BRANCH_DOMAIN, &Keccak256Hasher);
        let index = Trie::<_, INDEX_TRIE_PATH_BYTES>::new(
            INDEX_TRIE,
            INDEX_BRANCH_DOMAIN,
            &Keccak256Hasher,
        );
        let mut roots = Roots {
            index: index.apply(&mut tx, 1, RootRef::Empty, leaves(1)).unwrap(),
            state: cells.apply(&mut tx, 2, RootRef::Empty, leaves(2)).unwrap(),
        };
        let hashes = |roots: &Roots| {
            (
                roots.state.hash(&Keccak256Hasher),
                roots.index.hash(&Keccak256Hasher),
            )
        };
        let before = hashes(&roots);
        let mut head = 10;
        while roots.reach(head) < BELOW {
            let rolled = roll(&mut tx, head, BELOW, BUDGET, roots, &Keccak256Hasher).unwrap();
            if roots.index.reach() < roots.state.reach() {
                assert_ne!(rolled.roots.index, roots.index, "index first at {head}");
            } else {
                assert_ne!(rolled.roots.state, roots.state, "cells first at {head}");
            }
            assert!(rolled.roots.reach(head) >= roots.reach(head));
            assert_eq!(hashes(&rolled.roots), before);
            roots = rolled.roots;
            head += 1;
            assert!(head < 1_000, "never caught up");
        }
        assert!(roots.state.reach() >= Some(BELOW) && roots.index.reach() >= Some(BELOW));
        assert_eq!(cells.walk(&tx, roots.state).count(), 200);
        assert_eq!(index.walk(&tx, roots.index).count(), 200);
    }
}
