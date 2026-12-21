use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
};

use crate::{
    BranchNodeCompact, CheckedEdit, Hash, HashProvider, Keccak256Hasher, LeafRef, MAX_PATH_BYTES,
    MerkleError, RootRef, Trie, TrieTable,
};
use golemdb_storage::{MemoryStore, ReadTransaction, Store, Table, WriteTransaction, scan_prefix};
use proptest::prelude::*;

const TABLE: TrieTable = TrieTable::new(Table("TestBranches"), 0);
const TEST_LEAF_DOMAIN: u8 = 0x04;
const TEST_BRANCH_DOMAIN: u8 = 0x05;

const HASH: Keccak256Hasher = Keccak256Hasher;

fn leaf<const N: usize>(path: [u8; N], value: u32) -> LeafRef<N> {
    LeafRef::new(
        path,
        HASH.hash_parts(&[&[TEST_LEAF_DOMAIN], &path, &value.to_be_bytes()]),
    )
}

// Independent sorted-leaf oracle: groups paths by their first differing nibble,
// directly frames preimages, and never uses production node codecs or mutation.
fn bulk<const N: usize>(leaves: &[LeafRef<N>], depth: usize) -> Hash {
    let digit = |path: &[u8; N], i: usize| {
        if i.is_multiple_of(2) {
            path[i / 2] >> 4
        } else {
            path[i / 2] & 15
        }
    };
    if leaves.is_empty() {
        return HASH.hash(b"");
    }
    if leaves.len() == 1 {
        return leaves[0].hash;
    }
    let mut split = depth;
    while digit(&leaves[0].path, split) == digit(&leaves.last().unwrap().path, split) {
        split += 1;
    }
    let mut preimage = vec![TEST_BRANCH_DOMAIN, (split - depth) as u8];
    for i in (depth..split).step_by(2) {
        preimage.push(
            digit(&leaves[0].path, i) * 16
                + if i + 1 < split {
                    digit(&leaves[0].path, i + 1)
                } else {
                    0
                },
        );
    }
    let mut groups: BTreeMap<u8, Vec<LeafRef<N>>> = BTreeMap::new();
    for leaf in leaves {
        groups
            .entry(digit(&leaf.path, split))
            .or_default()
            .push(*leaf);
    }
    let state = groups.keys().fold(0u16, |mask, slot| mask | 1 << slot);
    let tree = groups
        .iter()
        .filter(|(_, group)| group.len() > 1)
        .fold(0u16, |mask, (slot, _)| mask | 1 << slot);
    preimage.extend(state.to_be_bytes());
    preimage.extend(tree.to_be_bytes());
    for group in groups.values() {
        preimage.extend(bulk(group, split + 1));
    }
    HASH.hash(&preimage)
}

fn key<const N: usize>(id: u8) -> [u8; N] {
    let mut path = [0xaa; N];
    // Deep prefixes, odd splits, different root slots and repeated keys.
    if id & 8 != 0 {
        path[0] = id >> 4;
    }
    path[N - 1] = id & 0x37;
    path
}

fn exercise<const N: usize>(ops: &[(u8, u32, u8)]) {
    let db = MemoryStore::new();
    let trie = Trie::<_, N>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let mut tx = db.begin_write().unwrap();
    let mut expected = BTreeMap::new();
    let mut root = RootRef::Empty;
    let mut history = Vec::new();
    // Each edit is its own commit, so every intermediate root stays readable.
    for (commit, &(id, value, action)) in ops.iter().enumerate() {
        let path = key(id);
        if action == 0 {
            root = trie
                .remove(&mut tx, commit as u64 + 1, root, &path)
                .unwrap();
            expected.remove(&path);
        } else {
            let leaf = leaf(path, value);
            root = trie
                .insert(&mut tx, commit as u64 + 1, root, &leaf.path, leaf.hash)
                .unwrap();
            expected.insert(path, leaf);
        }
        let sorted: Vec<_> = expected.values().copied().collect();
        assert_eq!(root.hash(&HASH), bulk(&sorted, 0));
        checked_reach(&tx, root, &[]);
        assert_eq!(
            trie.walk(&tx, root).collect::<Result<Vec<_>, _>>().unwrap(),
            sorted
        );
        for id in 0..64 {
            assert_eq!(
                trie.get(&tx, root, &key(id)).unwrap(),
                expected.get(&key(id)).copied()
            );
        }
        history.push((root, sorted));
    }
    tx.commit().unwrap();
    let read = db.begin_read().unwrap();
    for (root, leaves) in history {
        assert_eq!(
            trie.walk(&read, root)
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            leaves
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(40))]
    #[test]
    fn random_edits_match_bulk_and_preserve_history(ops in prop::collection::vec((0u8..64, any::<u32>(), 0u8..3), 0..90)) {
        exercise::<6>(&ops);
        exercise::<32>(&ops);
    }
}

/// Branch rows reachable from `root`, keyed by commit and route.
fn branches<const N: usize>(tx: &impl ReadTransaction, root: RootRef<N>) -> BTreeSet<Vec<u8>> {
    let trie = Trie::<_, N>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let mut seen = BTreeSet::new();
    let mut stack = vec![(root, Vec::new())];
    while let Some((root, route)) = stack.pop() {
        if let RootRef::Branch(branch) = root {
            let key = trie.node_key(branch.commit, &route);
            let row = tx.get(TABLE.table(), &key).unwrap().unwrap();
            let node = BranchNodeCompact::<N>::decode(&row, branch.commit, &route).unwrap();
            let base: Vec<u8> = route.iter().copied().chain(node.unpack_prefix()).collect();
            for slot in 0..crate::BRANCH_SLOTS as u8 {
                if let Some(child) = node.child(slot) {
                    stack.push((child, [&base[..], &[slot]].concat()));
                }
            }
            seen.insert(key);
        }
    }
    seen
}

/// The oldest commit of a row under `root` at `route`, `None` without rows,
/// asserting that every branch reference on the way carries exactly that
/// reach for its own subtrie.
fn checked_reach<const N: usize>(
    tx: &impl ReadTransaction,
    root: RootRef<N>,
    route: &[u8],
) -> Option<u64> {
    let RootRef::Branch(branch) = root else {
        return None;
    };
    let trie = Trie::<_, N>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let key = trie.node_key(branch.commit, route);
    let row = tx.get(TABLE.table(), &key).unwrap().unwrap();
    let node = BranchNodeCompact::<N>::decode(&row, branch.commit, route).unwrap();
    let base = [route, &node.unpack_prefix()].concat();
    let oldest = (0..crate::BRANCH_SLOTS as u8)
        .filter_map(|slot| checked_reach(tx, node.child(slot)?, &[&base[..], &[slot]].concat()))
        .fold(branch.commit, u64::min);
    assert_eq!(branch.reach, oldest, "reach at {route:?}");
    Some(oldest)
}

/// Every row of the test branch table.
fn rows(tx: &impl ReadTransaction) -> BTreeSet<Vec<u8>> {
    scan_prefix(tx, TABLE.table(), vec![])
        .unwrap()
        .map(|row| row.unwrap().0)
        .collect()
}

/// `batch` over the paths `key` gives each id.
fn batch_ids<const N: usize>(base: &[(u8, u32)], edits: &[(u8, u32, bool)]) {
    let base: Vec<_> = base.iter().map(|&(id, value)| (key(id), value)).collect();
    let edits: Vec<_> = (edits.iter())
        .map(|&(id, value, present)| (key(id), value, present))
        .collect();
    batch::<N>(&base, &edits);
}

/// Commit `base` one leaf at a time, then apply `edits` as one batch. The batch
/// must match the oracle and the same edits made one at a time, keep the old
/// root readable, and write only branches the new root reaches.
fn batch<const N: usize>(base: &[([u8; N], u32)], edits: &[([u8; N], u32, bool)]) {
    let db = MemoryStore::new();
    let trie = Trie::<_, N>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let mut tx = db.begin_write().unwrap();
    let mut expected = BTreeMap::new();
    let mut old = RootRef::Empty;
    for &(path, value) in base {
        old = trie
            .insert(&mut tx, 0, old, &path, leaf(path, value).hash)
            .unwrap();
        expected.insert(path, leaf(path, value));
    }
    tx.commit().unwrap();
    let old_leaves: Vec<_> = expected.values().copied().collect();
    let before = rows(&db.begin_read().unwrap());
    let mut changes = Vec::new();
    for &(path, value, present) in edits {
        let new = leaf(path, value);
        changes.push((new.path, present.then_some(new.hash)));
        if present {
            expected.insert(new.path, new);
        } else {
            expected.remove(&new.path);
        }
    }
    // The batch is the next commit; the base stays readable at its own.
    let mut tx = db.begin_write().unwrap();
    let root = trie.apply(&mut tx, 1, old, changes).unwrap();
    tx.commit().unwrap();
    let read = db.begin_read().unwrap();
    let sorted: Vec<_> = expected.values().copied().collect();
    assert_eq!(root.hash(&HASH), bulk(&sorted, 0));
    assert_eq!(
        trie.walk(&read, root)
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        sorted
    );
    // History is kept, and the batch wrote no branch the new root misses.
    assert_eq!(
        trie.walk(&read, old)
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        old_leaves
    );
    let written: BTreeSet<_> = rows(&read).difference(&before).cloned().collect();
    assert!(written.is_subset(&branches(&read, root)));
    let mut tx = db.begin_write().unwrap();
    let mut one_at_a_time = old;
    for &(path, value, present) in edits {
        one_at_a_time = if present {
            trie.insert(&mut tx, 1, one_at_a_time, &path, leaf(path, value).hash)
        } else {
            trie.remove(&mut tx, 1, one_at_a_time, &path)
        }
        .unwrap();
    }
    tx.abort();
    // A net no-op batch keeps the old root's rows; edits that cancel out store
    // the same branch again at the batch's commit. The content is identical.
    assert_eq!(root.hash(&HASH), one_at_a_time.hash(&HASH));
    // Checked edits that expect the old leaves give the same root; a wrong
    // expectation on any one path fails the batch.
    let old_hash = |path: &[u8; N]| {
        (old_leaves.iter())
            .find(|l| l.path == *path)
            .map(|l| l.hash)
    };
    let checked: Vec<_> = (edits.iter())
        .map(|&(path, value, present)| CheckedEdit {
            path,
            before: old_hash(&path),
            after: present.then_some(leaf(path, value).hash),
        })
        .collect();
    let mut tx = db.begin_write().unwrap();
    let checked_root = trie
        .apply_with_check(&mut tx, 1, old, checked.clone())
        .unwrap();
    assert_eq!(checked_root, root);
    tx.abort();
    for wrong in 0..checked.len() {
        let mut checked = checked.clone();
        // Only the first expectation of a path counts.
        if checked[..wrong]
            .iter()
            .any(|edit| edit.path == checked[wrong].path)
        {
            continue;
        }
        checked[wrong].before = match checked[wrong].before {
            Some(_) => None,
            None => Some([0; 32]),
        };
        let mut tx = db.begin_write().unwrap();
        assert!(matches!(
            trie.apply_with_check(&mut tx, 1, old, checked),
            Err(MerkleError::LeafMismatch)
        ));
        tx.abort();
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]
    #[test]
    fn batched_edits_match_bulk_and_write_only_reachable_branches(
        base in prop::collection::vec((0u8..64, any::<u32>()), 0..40),
        edits in prop::collection::vec((0u8..64, any::<u32>(), any::<bool>()), 0..60),
    ) {
        batch_ids::<6>(&base, &edits);
        batch_ids::<32>(&base, &edits);
    }
}

/// Path bytes whose nibbles are mostly 0 and 1, so random paths share long
/// prefixes and part at every depth, including inside a branch's prefix.
const DENSE_BYTES: [u8; 5] = [0x00, 0x01, 0x10, 0x11, 0xa0];
/// Trailing path bytes drawn from `DENSE_BYTES`; wider paths are padded like `key`.
const DENSE_TAIL_BYTES: usize = 3;

/// A random path tail of `DENSE_TAIL_BYTES` bytes from `DENSE_BYTES`.
fn dense_tail() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(prop::sample::select(&DENSE_BYTES[..]), DENSE_TAIL_BYTES)
}

/// `batch` over paths ending in each tail, or in its last `N` bytes if shorter.
fn dense_batch<const N: usize>(base: &[(Vec<u8>, u32)], edits: &[(Vec<u8>, u32, bool)]) {
    let path = |tail: &[u8]| {
        let mut path = [0xaa; N];
        let width = tail.len().min(N);
        path[N - width..].copy_from_slice(&tail[tail.len() - width..]);
        path
    };
    let base: Vec<_> = base
        .iter()
        .map(|(tail, value)| (path(tail), *value))
        .collect();
    let edits: Vec<_> = (edits.iter())
        .map(|(tail, value, present)| (path(tail), *value, *present))
        .collect();
    batch::<N>(&base, &edits);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(300))]
    // Few values, so some insertions repeat the stored leaf.
    #[test]
    fn batched_edits_on_dense_paths_match_edits_made_one_at_a_time(
        base in prop::collection::vec((dense_tail(), 0u32..4), 0..24),
        edits in prop::collection::vec((dense_tail(), 0u32..4, any::<bool>()), 0..24),
    ) {
        dense_batch::<1>(&base, &edits);
        dense_batch::<2>(&base, &edits);
        dense_batch::<6>(&base, &edits);
        dense_batch::<32>(&base, &edits);
    }
}

#[test]
fn batch_removing_every_leaf_empties_the_trie() {
    let all: Vec<_> = (0..64).map(|id| (id, 0, false)).collect();
    batch_ids::<6>(&(0..64).map(|id| (id, 7)).collect::<Vec<_>>(), &all);
    batch_ids::<32>(&[(3, 1), (40, 2)], &all);
}

/// Under `key`, ids 0, 1, 2 and 16 differ only in the last two nibbles, so
/// {0, 1, 2} form a branch beside leaf 16. Ids 8 and 9 sit in another root slot.
fn lone_children<const N: usize>() {
    // At the root, a stored branch takes over its emptied parent's prefix.
    batch_ids::<N>(&[(0, 1), (1, 2), (16, 3)], &[(16, 0, false)]);
    // So does a branch the same batch rewrites.
    batch_ids::<N>(
        &[(0, 1), (1, 2), (2, 3), (16, 4)],
        &[(2, 0, false), (16, 0, false)],
    );
    // Below the root, beside the untouched branch {8, 9}.
    let below = [(0, 1), (1, 2), (16, 3), (8, 4), (9, 5)];
    batch_ids::<N>(&below, &[(16, 0, false)]);
    batch_ids::<N>(&below, &[(16, 0, false), (1, 7, true)]);
}

#[test]
fn lone_child_absorbs_the_prefix_of_its_emptied_parent() {
    lone_children::<6>();
    lone_children::<32>();
}

#[test]
fn empty_singleton_branch_and_replacement() {
    exercise::<6>(&[
        (1, 10, 0),
        (1, 10, 1),
        (1, 10, 1),
        (2, 20, 1),
        (1, 30, 1),
        (3, 0, 0),
        (2, 0, 0),
        (1, 0, 0),
    ]);
    exercise::<32>(&[
        (1, 10, 0),
        (1, 10, 1),
        (1, 10, 1),
        (2, 20, 1),
        (1, 30, 1),
        (3, 0, 0),
        (2, 0, 0),
        (1, 0, 0),
    ]);
}

/// At the widest path, two leaves that differ only in the final nibble share
/// the longest prefix, `2 * N - 1` nibbles. A third leaf that differs one
/// nibble earlier moves their branch to the deepest route, also `2 * N - 1`.
#[test]
fn widest_paths_store_the_longest_prefix_and_route() {
    const N: usize = MAX_PATH_BYTES;
    let db = MemoryStore::new();
    let trie = Trie::<_, N>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let mut tx = db.begin_write().unwrap();
    let ending = |last_byte| {
        let mut path = [0; N];
        path[N - 1] = last_byte;
        path
    };
    let leaves = [
        leaf([0; N], 1),
        leaf(ending(0x01), 2),
        leaf(ending(0x10), 3),
    ];
    let mut root = RootRef::Empty;
    for leaf in &leaves[..2] {
        root = trie
            .insert(&mut tx, 0, root, &leaf.path, leaf.hash)
            .unwrap();
    }
    let RootRef::Branch(branch) = root else {
        panic!("two leaves need a branch");
    };
    let row = tx.get(TABLE.table(), &trie.node_key(branch.commit, &[]));
    let node = BranchNodeCompact::<N>::decode(&row.unwrap().unwrap(), branch.commit, &[]).unwrap();
    assert_eq!(usize::from(node.prefix_len()), 2 * N - 1);
    let third = leaves[2];
    root = trie
        .insert(&mut tx, 0, root, &third.path, third.hash)
        .unwrap();
    let deepest = trie.node_key(0, &[0; 2 * N - 1]);
    assert!(tx.get(TABLE.table(), &deepest).unwrap().is_some());
    assert_eq!(root.hash(&HASH), bulk(&leaves, 0));
    assert_eq!(
        trie.walk(&tx, root).collect::<Result<Vec<_>, _>>().unwrap(),
        leaves
    );
}

fn deepest<const N: usize>() {
    let db = MemoryStore::new();
    let trie = Trie::<_, N>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let mut tx = db.begin_write().unwrap();
    let mut root = RootRef::Empty;
    let mut leaves = vec![leaf([0; N], 1)];
    for nibble in 0..N * 2 {
        let mut path = [0; N];
        path[nibble / 2] = if nibble.is_multiple_of(2) { 0x10 } else { 0x01 };
        leaves.push(leaf(path, 2));
    }
    for leaf in &leaves {
        root = trie
            .insert(&mut tx, 0, root, &leaf.path, leaf.hash)
            .unwrap();
    }
    let original = root;
    // Removals are later commits, so the original root stays readable.
    for leaf in &leaves {
        root = trie.remove(&mut tx, 1, root, &leaf.path).unwrap();
        let remaining = trie.walk(&tx, root).collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(root.hash(&HASH), bulk(&remaining, 0));
    }
    assert_eq!(root, RootRef::Empty);
    leaves.sort_by_key(|leaf| leaf.path);
    assert_eq!(
        trie.walk(&tx, original)
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        leaves
    );
}

#[test]
fn every_depth_splits_and_collapses() {
    deepest::<6>();
    deepest::<32>();
    // The cell trie's path width.
    deepest::<40>();
}

#[test]
fn insertion_order_does_not_change_root() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let leaves = [1, 2, 8, 32].map(|id| leaf(key(id), id as u32));
    let mut sorted = leaves.to_vec();
    sorted.sort_by_key(|leaf| leaf.path);
    let expected = bulk(&sorted, 0);
    let mut tx = db.begin_write().unwrap();
    for a in 0..4 {
        for b in 0..4 {
            for c in 0..4 {
                for d in 0..4 {
                    if [a, b, c, d]
                        .iter()
                        .copied()
                        .collect::<std::collections::BTreeSet<_>>()
                        .len()
                        != 4
                    {
                        continue;
                    }
                    let mut root = RootRef::Empty;
                    for i in [a, b, c, d] {
                        root = trie
                            .insert(&mut tx, 0, root, &leaves[i].path, leaves[i].hash)
                            .unwrap();
                    }
                    assert_eq!(root.hash(&HASH), expected);
                }
            }
        }
    }
}

#[test]
fn snapshots_commit_abort_and_missing_branches() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let old_read = db.begin_read().unwrap();
    let a = leaf(key(1), 1);
    let b = leaf(key(2), 2);
    let mut tx = db.begin_write().unwrap();
    let root = trie
        .insert(&mut tx, 0, RootRef::Leaf(a), &b.path, b.hash)
        .unwrap();
    assert!(matches!(
        trie.get(&old_read, root, &a.path),
        Err(MerkleError::MissingBranch(_))
    ));
    tx.commit().unwrap();
    assert!(matches!(
        trie.get(&old_read, root, &a.path),
        Err(MerkleError::MissingBranch(_))
    ));
    let read = db.begin_read().unwrap();
    assert_eq!(trie.get(&read, root, &a.path).unwrap(), Some(a));
    let mut tx = db.begin_write().unwrap();
    let c = leaf(key(3), 3);
    let aborted = trie.insert(&mut tx, 1, root, &c.path, c.hash).unwrap();
    tx.abort();
    let latest = db.begin_read().unwrap();
    assert!(matches!(
        trie.get(&latest, aborted, &a.path),
        Err(MerkleError::MissingBranch(_))
    ));
    assert_eq!(trie.walk(&latest, root).count(), 2);
    let mut walk = trie.walk(&latest, aborted);
    assert!(matches!(
        walk.next(),
        Some(Err(MerkleError::MissingBranch(_)))
    ));
    assert!(walk.next().is_none());
    assert!(walk.next().is_none());
}

struct Counted<T> {
    tx: T,
    reads: Cell<usize>,
    writes: usize,
    fail_reads: bool,
    fail_write: Option<usize>,
}
impl<T: ReadTransaction> ReadTransaction for Counted<T> {
    type Cursor<'a>
        = T::Cursor<'a>
    where
        Self: 'a;
    fn get(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Option<Vec<u8>>> {
        self.reads.set(self.reads.get() + 1);
        if self.fail_reads {
            return Err(injected_error());
        }
        self.tx.get(table, key)
    }
    fn cursor(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Self::Cursor<'_>> {
        self.tx.cursor(table, key)
    }

    fn with_value<Output>(
        &self,
        table: golemdb_storage::Table,
        key: &[u8],
        inspect: impl FnOnce(Option<&[u8]>) -> Output,
    ) -> golemdb_storage::Result<Output> {
        self.reads.set(self.reads.get() + 1);
        if self.fail_reads {
            return Err(injected_error());
        }
        self.tx.with_value(table, key, inspect)
    }
}
impl<T: WriteTransaction> WriteTransaction for Counted<T> {
    fn insert(&mut self, t: Table, k: &[u8], v: &[u8]) -> golemdb_storage::Result<()> {
        self.writes += 1;
        if self.fail_write == Some(self.writes) {
            return Err(injected_error());
        }
        self.tx.insert(t, k, v)
    }
    fn put(&mut self, t: Table, k: &[u8], v: &[u8]) -> golemdb_storage::Result<()> {
        self.writes += 1;
        if self.fail_write == Some(self.writes) {
            return Err(injected_error());
        }
        self.tx.put(t, k, v)
    }
    fn delete(&mut self, _: Table, _: &[u8]) -> golemdb_storage::Result<bool> {
        panic!("unexpected delete")
    }
    fn commit(self) -> golemdb_storage::Result<()> {
        self.tx.commit()
    }
    fn abort(self) {
        self.tx.abort()
    }
}

#[test]
fn updates_touch_only_affected_branches_and_walk_is_lazy() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let mut tx = Counted {
        tx: db.begin_write().unwrap(),
        reads: Cell::new(0),
        writes: 0,
        fail_reads: false,
        fail_write: None,
    };
    let mut root = RootRef::Empty;
    for i in 0u16..256 {
        let mut path = [0; 6];
        path[0] = i as u8;
        root = trie
            .insert(&mut tx, 0, root, &path, leaf(path, 0).hash)
            .unwrap();
    }
    tx.writes = 0;
    tx.reads.set(0);
    let unchanged = trie
        .insert(&mut tx, 0, root, &[0; 6], leaf([0; 6], 0).hash)
        .unwrap();
    assert_eq!(unchanged, root);
    assert_eq!(tx.writes, 0);
    let mut absent = [0; 6];
    absent[5] = 1;
    assert_eq!(trie.remove(&mut tx, 0, root, &absent).unwrap(), root);
    assert_eq!(tx.writes, 0);
    tx.reads.set(0);
    root = trie
        .insert(&mut tx, 0, root, &[0; 6], leaf([0; 6], 1).hash)
        .unwrap();
    assert_eq!(tx.writes, 2);
    assert_eq!(tx.reads.get(), 2);
    tx.reads.set(0);
    let mut walk = trie.walk(&tx, root);
    assert_eq!(tx.reads.get(), 0);
    assert_eq!(walk.next().unwrap().unwrap(), leaf([0; 6], 1));
    assert_eq!(tx.reads.get(), 2);
}

/// Leaves below the long prefix in `edits_off_a_prefix_cost_the_same_at_any_subtrie_size`.
const PREFIXED_LEAVES: u16 = 1024;

#[test]
fn edits_off_a_prefix_cost_the_same_at_any_subtrie_size() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 32>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    // The leaves differ only in their last two bytes, so the root branch's
    // prefix covers everything before them.
    let leaves = (0..PREFIXED_LEAVES).map(|i| {
        let mut path = [0xaa; 32];
        let tail = i.to_be_bytes();
        path[32 - tail.len()..].copy_from_slice(&tail);
        (path, Some(leaf(path, 0).hash))
    });
    let mut tx = db.begin_write().unwrap();
    let root = trie.apply(&mut tx, 0, RootRef::Empty, leaves).unwrap();
    tx.commit().unwrap();
    let mut tx = Counted {
        tx: db.begin_write().unwrap(),
        reads: Cell::new(0),
        writes: 0,
        fail_reads: false,
        fail_write: None,
    };
    let off = leaf([0; 32], 1);
    // A removal off the prefix has nothing to remove.
    let unchanged = trie.apply(&mut tx, 0, root, [(off.path, None)]).unwrap();
    assert_eq!((unchanged, tx.reads.get(), tx.writes), (root, 1, 0));
    // An insertion there reads only the root, then writes the root moved one
    // level down with a shorter prefix, and its new parent.
    tx.reads.set(0);
    let split = trie
        .apply(&mut tx, 1, root, [(off.path, Some(off.hash))])
        .unwrap();
    assert_eq!((tx.reads.get(), tx.writes), (1, 2));
    assert_eq!(
        split,
        trie.insert(&mut tx, 1, root, &off.path, off.hash).unwrap()
    );
}

fn injected_error() -> golemdb_storage::StorageError {
    golemdb_storage::StorageError::Backend(std::io::Error::other("injected failure").into())
}

#[test]
fn storage_errors_propagate_and_abort_discards_partial_branches() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let mut tx = db.begin_write().unwrap();
    let a = leaf([0; 6], 1);
    let b = leaf([0, 0, 0, 0, 0, 1], 2);
    let root = trie
        .insert(&mut tx, 0, RootRef::Leaf(a), &b.path, b.hash)
        .unwrap();
    tx.commit().unwrap();
    let mut tx = Counted {
        tx: db.begin_write().unwrap(),
        reads: Cell::new(0),
        writes: 0,
        fail_reads: true,
        fail_write: Some(2),
    };
    assert!(matches!(
        trie.get(&tx, root, &a.path),
        Err(MerkleError::Storage(_))
    ));
    let mut walk = trie.walk(&tx, root);
    assert!(matches!(walk.next(), Some(Err(MerkleError::Storage(_)))));
    assert!(walk.next().is_none());
    tx.fail_reads = false;
    // Splits the existing long prefix: the trimmed child is written first,
    // then writing the new parent fails. The enclosing transaction must abort.
    assert!(matches!(
        trie.insert(&mut tx, 0, root, &[0x10; 6], leaf([0x10; 6], 3).hash),
        Err(MerkleError::Storage(_))
    ));
    assert_eq!(tx.writes, 2);
    let rows = golemdb_storage::scan_prefix(&tx, TABLE.table(), vec![])
        .unwrap()
        .collect::<golemdb_storage::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(rows.len(), 2);
    tx.abort();
    let read = db.begin_read().unwrap();
    assert_eq!(
        golemdb_storage::scan_prefix(&read, TABLE.table(), vec![])
            .unwrap()
            .count(),
        1
    );
    assert_eq!(
        trie.walk(&read, root)
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        vec![a, b]
    );
}

#[test]
fn a_later_write_at_the_same_commit_replaces_the_row() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let [a, b, c] = [1, 2, 3].map(|id| leaf(key(id), id as u32));
    let mut tx = db.begin_write().unwrap();
    let first = trie
        .insert(&mut tx, 1, RootRef::Leaf(a), &b.path, b.hash)
        .unwrap();
    let second = trie.insert(&mut tx, 1, first, &c.path, c.hash).unwrap();
    let at_one = |root| matches!(root, RootRef::Branch(b) if b.commit == 1);
    assert!(at_one(first) && at_one(second));
    // Both roots live at position (1, []); only the latest stays readable.
    assert_eq!(trie.get(&tx, second, &a.path).unwrap(), Some(a));
    assert!(matches!(
        trie.get(&tx, first, &a.path),
        Err(MerkleError::HashMismatch)
    ));
}

#[test]
fn aborted_rewrite_of_a_committed_row_leaves_it_intact() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let [a, b, c] = [1, 2, 3].map(|id| leaf(key(id), id as u32));
    let mut tx = db.begin_write().unwrap();
    let root = trie
        .insert(&mut tx, 0, RootRef::Leaf(a), &b.path, b.hash)
        .unwrap();
    tx.commit().unwrap();
    // Same commit, same position: the aborted write targets the committed key.
    let mut tx = db.begin_write().unwrap();
    let aborted = trie.insert(&mut tx, 0, root, &c.path, c.hash).unwrap();
    let at_zero = |root| matches!(root, RootRef::Branch(b) if b.commit == 0);
    assert!(at_zero(aborted) && at_zero(root));
    tx.abort();
    let read = db.begin_read().unwrap();
    assert_eq!(
        trie.walk(&read, root)
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        vec![a, b]
    );
    assert!(matches!(
        trie.get(&read, aborted, &a.path),
        Err(MerkleError::HashMismatch)
    ));
}

#[test]
fn roots_with_32_byte_paths_and_the_empty_root_round_trip() {
    assert!(RootRef::<32>::Empty.encode().is_empty());
    assert_eq!(RootRef::<32>::decode(&[]).unwrap(), RootRef::Empty);
    let leaf = RootRef::<32>::Leaf(LeafRef::new([7; 32], [1; 32]));
    let bytes = leaf.encode();
    assert_eq!(bytes.len(), crate::HASH_BYTES + 32);
    assert_eq!(RootRef::<32>::decode(&bytes).unwrap(), leaf);
    let branch = RootRef::<32>::Branch(crate::BranchRef {
        hash: [2; 32],
        commit: u64::MAX,
        reach: 3,
    });
    assert_eq!(RootRef::<32>::decode(&branch.encode()).unwrap(), branch);
    assert_eq!(branch.reach(), Some(3));
    // A reach after the branch's commit.
    let bytes = [&[2; 32][..], &3u64.to_be_bytes(), &4u64.to_be_bytes()].concat();
    assert!(RootRef::<32>::decode(&bytes).is_err());
    let branch_bytes = crate::BRANCH_ROOT_BYTES;
    for len in [
        1,
        crate::HASH_BYTES,
        branch_bytes - 1,
        branch_bytes + 1,
        crate::HASH_BYTES + 31,
        crate::HASH_BYTES + 33,
    ] {
        assert!(RootRef::<32>::decode(&vec![0; len]).is_err(), "{len} bytes");
    }
}

/// A reach is stored outside the hash, so loading a branch checks it against
/// the row: a reference whose reach is not the oldest commit under the row is
/// an invalid node, whether a root's or a parent row's.
#[test]
fn reaches_that_differ_from_the_rows_are_invalid() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let mut tx = db.begin_write().unwrap();
    let path = |first| [first, 0, 0, 0, 0, 0];
    let mut root = RootRef::Empty;
    for (commit, first) in [(1, 0x00), (1, 0x01), (1, 0x10), (1, 0x11), (2, 0x12)] {
        let hash = leaf(path(first), 0).hash;
        root = trie
            .insert(&mut tx, commit, root, &path(first), hash)
            .unwrap();
    }
    let RootRef::Branch(branch) = root else {
        panic!("five leaves make a branch");
    };
    assert_eq!((branch.commit, branch.reach), (2, 1));
    // The root row ends with each child's age and reach span: the first
    // child, of commit 1, then the second, of commit 2.
    let key = trie.node_key(2, &[]);
    let mut row = tx.get(TABLE.table(), &key).unwrap().unwrap();
    assert_eq!(row[row.len() - 4..], [1, 0, 0, 0]);
    let span = row.len() - 3;
    row[span] = 1;
    tx.put(TABLE.table(), &key, &row).unwrap();
    let invalid = |root| {
        matches!(
            trie.get(&tx, root, &path(0x00)),
            Err(MerkleError::InvalidNode(_))
        )
    };
    assert!(invalid(root));
    // A root claiming the row's new reach: the child's row has a later one.
    assert!(invalid(RootRef::Branch(crate::BranchRef {
        reach: 0,
        ..branch
    })));
}

/// Several writes in one commit leave no unreachable rows behind: a row the
/// commit wrote and then merged away or collapsed is deleted, not orphaned.
#[test]
fn repeated_writes_in_one_commit_store_only_reachable_rows() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 2>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let mut tx = db.begin_write().unwrap();
    let mut root = RootRef::Empty;
    for path in [[0x00, 0x00], [0x01, 0x00], [0x10, 0x00]] {
        root = trie
            .insert(&mut tx, 1, root, &path, leaf(path, 0).hash)
            .unwrap();
    }
    let update = trie.remove(&mut tx, 1, root, &[0x10, 0x00]).unwrap();
    let stored: BTreeSet<_> = (scan_prefix(&tx, TABLE.table(), vec![]).unwrap())
        .map(|row| row.unwrap().0)
        .collect();
    assert_eq!(stored, branches(&tx, update));
}

proptest! {
    #[test]
    fn random_writes_in_one_commit_store_only_reachable_rows(
        ops in prop::collection::vec((any::<u8>(), any::<bool>()), 1..40),
    ) {
        let db = MemoryStore::new();
        let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
        let mut tx = db.begin_write().unwrap();
        let mut root = RootRef::Empty;
        for (id, insert) in ops {
            let path = key::<6>(id);
            root = if insert {
                trie.insert(&mut tx, 1, root, &path, leaf(path, 1).hash).unwrap()
            } else {
                trie.remove(&mut tx, 1, root, &path).unwrap()
            };
        }
        let stored: BTreeSet<_> = (scan_prefix(&tx, TABLE.table(), vec![]).unwrap())
            .map(|row| row.unwrap().0)
            .collect();
        prop_assert_eq!(stored, branches(&tx, root));
    }
}

proptest! {
    /// Rolling at each commit, a random budget of rows at a time, towards
    /// reaching no row older than `lag` commits: the root hash and leaves are
    /// unchanged and every reach stays exact; a roll rewrites at most the
    /// budget plus the trie's depth of rows and reads at most the depth more;
    /// one that ends within its budget leaves no older row reached, and one
    /// that does not still makes progress.
    #[test]
    fn rolling_keeps_the_trie_and_reaches_no_older_row(
        commits in prop::collection::vec(
            prop::collection::vec((any::<u8>(), any::<u32>(), any::<bool>()), 0..12),
            1..16,
        ),
        lag in 1u64..4,
        budget in 1usize..6,
    ) {
        const DEPTH: usize = 2 * 6;
        let db = MemoryStore::new();
        let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
        let mut root = RootRef::Empty;
        for (commit, edits) in (1..).zip(commits) {
            let mut tx = Counted {
                tx: db.begin_write().unwrap(),
                reads: Cell::new(0),
                writes: 0,
                fail_reads: false,
                fail_write: None,
            };
            let edits: BTreeMap<_, _> = (edits.into_iter())
                .map(|(id, value, insert)| {
                    let path = key::<6>(id);
                    (path, insert.then(|| leaf(path, value).hash))
                })
                .collect();
            root = trie.apply(&mut tx, commit, root, edits).unwrap();
            checked_reach(&tx, root, &[]);
            let leaves: Vec<_> = trie.walk(&tx, root).map(Result::unwrap).collect();
            let below = (commit + 1).saturating_sub(lag);
            let old = |tx: &Counted<_>, root| {
                (branches(tx, root).iter()).filter(|key| commit_of(key) < below).count()
            };
            let old_before = old(&tx, root);
            tx.reads.set(0);
            tx.writes = 0;
            let (rolled, rows) = trie.roll(&mut tx, commit, root, below, budget).unwrap();
            prop_assert_eq!(rows, tx.writes);
            prop_assert!(rows <= budget + DEPTH, "{} rows", rows);
            prop_assert!(tx.reads.get() <= rows + DEPTH, "{} reads", tx.reads.get());
            prop_assert_eq!(rolled.hash(&HASH), root.hash(&HASH));
            prop_assert_eq!(checked_reach(&tx, rolled, &[]), rolled.reach());
            let old_after = old(&tx, rolled);
            prop_assert_eq!(old_after == 0, rolled.reach().is_none_or(|reach| reach >= below));
            if rows < budget {
                prop_assert_eq!(old_after, 0);
            }
            if old_before > 0 {
                prop_assert!(old_after < old_before, "no progress");
            }
            root = rolled;
            let rolled_leaves: Vec<_> = trie.walk(&tx, root).map(Result::unwrap).collect();
            prop_assert_eq!(rolled_leaves, leaves);
            tx.commit().unwrap();
        }
    }
}

/// The commit of a row key.
fn commit_of(key: &[u8]) -> u64 {
    golemdb_storage::split_log_key(key).unwrap().0
}
