//! Skip chains over caller tables: deleted items keep their node in a row the
//! caller keeps, as cells and containers do in graves.

use golemdb_history::{Chains, HistoryError, Last, Node, parse_change};
use golemdb_storage::{
    MemoryStore, ReadTransaction, StorageError, Store, Table, WriteTransaction, log_key,
};
use golemdb_storage_mdbx::MdbxStore;
use proptest::prelude::*;

const LOG: Table = Table("Log");
/// Each item's last node, a deleted one's included.
const NODES: Table = Table("Nodes");
/// Each existing item's value.
const VALUES: Table = Table("Values");

const CHAINS: Chains = Chains::new(LOG, 0);

fn last_node(tx: &impl ReadTransaction, item: &[u8]) -> Option<Node> {
    tx.get(NODES, item)
        .unwrap()
        .map(|bytes| Node::decode(&bytes).unwrap().0)
}

/// Change `item` to `after` at `commit`, as cells and containers do.
fn change(
    tx: &mut impl WriteTransaction,
    chains: Chains,
    item: &[u8],
    commit: u64,
    after: Option<&[u8]>,
) -> Result<(), HistoryError> {
    let last = last_node(tx, item);
    let before = tx.get(VALUES, item)?;
    let before = last.as_ref().map(|_| before.unwrap_or_default());
    let node = chains.append(tx, item, last.as_ref(), commit, before.as_deref())?;
    let mut encoded = Vec::new();
    node.encode(&mut encoded);
    tx.put(NODES, item, &encoded)?;
    match after {
        Some(value) => tx.put(VALUES, item, value)?,
        None => {
            tx.delete(VALUES, item)?;
        }
    }
    Ok(())
}

fn value_at(
    tx: &impl ReadTransaction,
    chains: Chains,
    item: &[u8],
    target: u64,
) -> Option<Vec<u8>> {
    try_value_at(tx, chains, item, target).unwrap()
}

fn try_value_at(
    tx: &impl ReadTransaction,
    chains: Chains,
    item: &[u8],
    target: u64,
) -> Result<Option<Vec<u8>>, HistoryError> {
    let live = tx.get(VALUES, item)?;
    let last = last_node(tx, item).map(|node| match live {
        Some(_) => Last::Node(node),
        None => Last::Grave(node),
    });
    if last.as_ref().is_some_and(|last| last.is_live_at(target)) {
        return Ok(live);
    }
    chains.resolve(
        tx,
        item,
        last,
        target,
        (&mut (), |_, _| Ok::<_, HistoryError>(())),
        |_, value| Ok(value.map(<[u8]>::to_vec)),
    )
}

/// Created at 10, changed at 20, deleted at 30, re-created at 40.
fn timeline(db: &impl Store, chains: Chains) {
    let old = db.begin_read().unwrap();
    for (commit, after) in [
        (10, Some(&b"A"[..])),
        (20, Some(b"B")),
        (30, None),
        (40, Some(b"C")),
    ] {
        let mut tx = db.begin_write().unwrap();
        change(&mut tx, chains, b"item", commit, after).unwrap();
        tx.commit().unwrap();
    }
    assert_eq!(value_at(&old, chains, b"item", 0), None);
    check_timeline(&db.begin_read().unwrap(), chains);
}

fn check_timeline(tx: &impl ReadTransaction, chains: Chains) {
    for (target, expected) in [
        (0, None),
        (9, None),
        (10, Some(&b"A"[..])),
        (19, Some(b"A")),
        (20, Some(b"B")),
        (29, Some(b"B")),
        (30, None),
        (39, None),
        (40, Some(b"C")),
        (u64::MAX, Some(b"C")),
    ] {
        assert_eq!(
            value_at(tx, chains, b"item", target),
            expected.map(<[u8]>::to_vec),
            "@{target}"
        );
    }
    // A creation stores no change row; a deletion's row holds its pre-image,
    // while the item reads absent at its commit.
    assert_eq!(
        tx.get(LOG, &log_key(10, chains.kind(), b"item")).unwrap(),
        None
    );
    let deletion = tx
        .get(LOG, &log_key(30, chains.kind(), b"item"))
        .unwrap()
        .unwrap();
    assert_eq!(parse_change(30, &deletion).unwrap().1, b"B");
    assert_eq!(value_at(tx, chains, b"never", 0), None);
}

#[test]
fn memory_timeline() {
    timeline(&MemoryStore::new(), CHAINS);
}

#[test]
fn mdbx_timeline_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = MdbxStore::open(dir.path()).unwrap();
        timeline(&db, CHAINS);
    }
    let db = MdbxStore::open(dir.path()).unwrap();
    check_timeline(&db.begin_read().unwrap(), CHAINS);
}

fn rejected_writes(db: &impl Store, chains: Chains) {
    let mut tx = db.begin_write().unwrap();
    // Prefixes and binary bytes stay opaque, and items share commits.
    for item in [b"a".as_slice(), b"a\0", b"a\0\xff"] {
        change(&mut tx, chains, item, 10, Some(item)).unwrap();
        change(&mut tx, chains, item, 20, Some(b"twenty")).unwrap();
    }
    tx.commit().unwrap();
    for commit in [20, 19, 0] {
        let mut tx = db.begin_write().unwrap();
        assert!(matches!(
            change(&mut tx, chains, b"a", commit, Some(b"wrong")),
            Err(HistoryError::NonIncreasingCommit { previous: 20, commit: c, .. }) if c == commit
        ));
        assert_eq!(value_at(&tx, chains, b"a", 19), Some(b"a".to_vec()));
        tx.abort();
    }
    // An orphan change row is not permission to overwrite it.
    let mut tx = db.begin_write().unwrap();
    tx.put(LOG, &log_key(30, chains.kind(), b"a"), b"orphan")
        .unwrap();
    assert!(matches!(
        change(&mut tx, chains, b"a", 30, Some(b"wrong")),
        Err(HistoryError::ExistingChange { commit: 30, .. })
    ));
    assert_eq!(
        tx.get(LOG, &log_key(30, chains.kind(), b"a")).unwrap(),
        Some(b"orphan".to_vec())
    );
    tx.abort();
    for item in [b"a".as_slice(), b"a\0", b"a\0\xff"] {
        let tx = db.begin_read().unwrap();
        assert_eq!(value_at(&tx, chains, item, 10), Some(item.to_vec()));
        assert_eq!(value_at(&tx, chains, item, 20), Some(b"twenty".to_vec()));
    }
}

#[test]
fn writes_never_reorder_or_replace_changes() {
    rejected_writes(&MemoryStore::new(), CHAINS);
    let dir = tempfile::tempdir().unwrap();
    rejected_writes(&MdbxStore::open(dir.path()).unwrap(), CHAINS);
}

fn large_commits(db: &impl Store, chains: Chains) {
    let commits = [1, u32::MAX as u64, 1 << 32, 1 << 63, u64::MAX];
    let mut tx = db.begin_write().unwrap();
    for (i, commit) in commits.into_iter().enumerate() {
        change(&mut tx, chains, b"large", commit, Some(&[i as u8])).unwrap();
    }
    tx.commit().unwrap();
    let tx = db.begin_read().unwrap();
    assert_eq!(value_at(&tx, chains, b"large", 0), None);
    for (i, pair) in commits.windows(2).enumerate() {
        for target in [pair[0], pair[1] - 1] {
            assert_eq!(
                value_at(&tx, chains, b"large", target),
                Some(vec![i as u8]),
                "@{target}"
            );
        }
    }
    assert_eq!(value_at(&tx, chains, b"large", u64::MAX), Some(vec![4]));
}

#[test]
fn persisted_commits_use_the_full_u64_range() {
    large_commits(&MemoryStore::new(), CHAINS);
    let dir = tempfile::tempdir().unwrap();
    large_commits(&MdbxStore::open(dir.path()).unwrap(), CHAINS);
}

/// Missing change rows, and change or node rows whose links do not decode,
/// are errors, never absence or a panic.
#[test]
fn missing_and_malformed_chains_are_errors() {
    let db = MemoryStore::new();
    let mut tx = db.begin_write().unwrap();
    change(&mut tx, CHAINS, b"item", 10, Some(b"A")).unwrap();
    change(&mut tx, CHAINS, b"item", 20, Some(b"B")).unwrap();
    let key = log_key(20, CHAINS.kind(), b"item");
    let row = tx.get(LOG, &key).unwrap().unwrap();
    // Truncated links, and a previous change before commit zero.
    for bad in [vec![], vec![0x80], vec![0xff, 0xff], vec![42, 0, 0, 0, 0]] {
        tx.put(LOG, &key, &bad).unwrap();
        assert!(matches!(
            try_value_at(&tx, CHAINS, b"item", 15),
            Err(HistoryError::InvalidChain { .. })
        ));
    }
    tx.delete(LOG, &key).unwrap();
    assert!(matches!(
        try_value_at(&tx, CHAINS, b"item", 15),
        Err(HistoryError::MissingChange { commit: 20, .. })
    ));
    tx.put(LOG, &key, &row).unwrap();
    assert_eq!(value_at(&tx, CHAINS, b"item", 15), Some(b"A".to_vec()));

    change(&mut tx, CHAINS, b"gone", 10, Some(b"A")).unwrap();
    change(&mut tx, CHAINS, b"gone", 20, None).unwrap();
    let key = log_key(20, CHAINS.kind(), b"gone");
    tx.put(LOG, &key, &[0x80]).unwrap();
    assert!(matches!(
        try_value_at(&tx, CHAINS, b"gone", 15),
        Err(HistoryError::InvalidChain { .. })
    ));
}

/// Fails the `fail_at`-th insert or put.
struct FailWrite<W> {
    inner: W,
    writes: usize,
    fail_at: usize,
}

impl<W: ReadTransaction> ReadTransaction for FailWrite<W> {
    type Cursor<'a>
        = W::Cursor<'a>
    where
        Self: 'a;
    fn get(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Option<Vec<u8>>> {
        self.inner.get(table, key)
    }
    fn with_value<T>(
        &self,
        table: Table,
        key: &[u8],
        inspect: impl FnOnce(Option<&[u8]>) -> T,
    ) -> golemdb_storage::Result<T> {
        self.inner.with_value(table, key, inspect)
    }
    fn cursor(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Self::Cursor<'_>> {
        self.inner.cursor(table, key)
    }
}

impl<W: WriteTransaction> FailWrite<W> {
    fn before_write(&mut self) -> golemdb_storage::Result<()> {
        self.writes += 1;
        if self.writes == self.fail_at {
            Err(StorageError::Full)
        } else {
            Ok(())
        }
    }
}

impl<W: WriteTransaction> WriteTransaction for FailWrite<W> {
    fn put(&mut self, table: Table, key: &[u8], value: &[u8]) -> golemdb_storage::Result<()> {
        self.before_write()?;
        self.inner.put(table, key, value)
    }
    fn insert(&mut self, table: Table, key: &[u8], value: &[u8]) -> golemdb_storage::Result<()> {
        self.before_write()?;
        self.inner.insert(table, key, value)
    }
    fn delete(&mut self, table: Table, key: &[u8]) -> golemdb_storage::Result<bool> {
        self.inner.delete(table, key)
    }
    fn commit(self) -> golemdb_storage::Result<()> {
        self.inner.commit()
    }
}

/// A deletion writes its `Log` row, then the caller's node row: a failure at
/// either write, or dropping the writer after both, leaves neither.
fn aborts(db: &impl Store) {
    let mut tx = db.begin_write().unwrap();
    change(&mut tx, CHAINS, b"item", 10, Some(b"origin")).unwrap();
    tx.commit().unwrap();
    for fail_at in [1, 2] {
        let mut tx = FailWrite {
            inner: db.begin_write().unwrap(),
            writes: 0,
            fail_at,
        };
        assert!(matches!(
            change(&mut tx, CHAINS, b"item", 20, None),
            Err(HistoryError::Storage(StorageError::Full))
        ));
        tx.abort();
        let tx = db.begin_read().unwrap();
        assert_eq!(
            tx.get(LOG, &log_key(20, CHAINS.kind(), b"item")).unwrap(),
            None
        );
        assert_eq!(last_node(&tx, b"item"), Some(Node::created(10)));
        assert_eq!(value_at(&tx, CHAINS, b"item", 20), Some(b"origin".to_vec()));
    }
    {
        let mut tx = db.begin_write().unwrap();
        change(&mut tx, CHAINS, b"item", 20, None).unwrap();
        assert_eq!(last_node(&tx, b"item"), Some(Node::created(10).next(20)));
        // Dropping the writer aborts both successful writes too.
    }
    let tx = db.begin_read().unwrap();
    assert_eq!(
        tx.get(LOG, &log_key(20, CHAINS.kind(), b"item")).unwrap(),
        None
    );
    assert_eq!(last_node(&tx, b"item"), Some(Node::created(10)));
}

#[test]
fn failures_between_writes_abort_both_tables() {
    aborts(&MemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    aborts(&MdbxStore::open(dir.path()).unwrap());
}

/// `Log` keys order by commit across byte boundaries, then kind, then the
/// complete item bytes.
#[test]
fn log_keys_keep_commit_kind_and_complete_item_order() {
    assert_eq!(
        log_key(1, 0, b"a\0"),
        [vec![0, 0, 0, 0, 0, 0, 0, 1, 0], b"a\0".to_vec()].concat()
    );
    for (lower, upper) in [(255, 256), (65_535, 65_536), (u32::MAX as u64, 1 << 32)] {
        assert!(log_key(lower, 3, b"z") < log_key(upper, 0, b"a"));
    }
    assert!(log_key(10, 0, b"z") < log_key(10, 1, b"a"));
    assert!(log_key(10, 0, b"a") < log_key(10, 0, b"a\0"));
    assert!(log_key(10, 0, b"a\0") < log_key(10, 0, b"a\x01"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]
    /// Random changes with gaps across every skip level, over MDBX: every item
    /// at each commit, just before it and between commits reads as the saved
    /// snapshot.
    #[test]
    fn historical_values_match_saved_snapshots(
        operations in prop::collection::vec((0u8..3, prop::option::of(1u8..10), 0usize..6), 1..60),
    ) {
        let chains = CHAINS;
        let dir = tempfile::tempdir().unwrap();
        let db = MdbxStore::open(dir.path()).unwrap();
        let mut state = [None; 3];
        let mut snapshots = vec![(0, state)];
        let mut commit = 0;
        for &(item, after, gap) in &operations {
            commit += [1, 2, 3, 17, 300, 70_000][gap];
            let mut tx = db.begin_write().unwrap();
            if state[item as usize] != after {
                let bytes = after.map(|v| [v]);
                change(&mut tx, chains, &[item], commit, bytes.as_ref().map(|v| &v[..])).unwrap();
            }
            tx.commit().unwrap();
            state[item as usize] = after;
            snapshots.push((commit, state));
        }
        let tx = db.begin_read().unwrap();
        for (i, (at, expected)) in snapshots.iter().enumerate() {
            let next = snapshots.get(i + 1).map_or(at + 2, |s| s.0);
            for target in [*at, (at + next) / 2, next - 1] {
                for item in 0u8..3 {
                    let want = expected[item as usize].map(|v| vec![v]);
                    prop_assert_eq!(value_at(&tx, chains, &[item], target), want, "@{}", target);
                }
            }
        }
    }
}
