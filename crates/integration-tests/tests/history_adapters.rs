use std::{cell::RefCell, collections::BTreeSet};

use golemdb_cells::{
    CellChange, CellError, CellKey, CellKind, CellNameRef, CellReader, CellType, CellValue, Cells,
    RECORD_ID_END, tables as cell_tables,
};
use golemdb_history::{HistoryError, parse_change};
use golemdb_index::{
    BitmapContainer, ContainerId, Index, IndexError, IndexKey, IndexReader, IndexTerm,
    PostingChange, tables as index_tables,
};
use golemdb_merkle::{Keccak256Hasher, RootRef};
use golemdb_storage::{
    MemoryStore, ReadTransaction, StorageError, Store, Table, WriteTransaction, log_key,
    scan_prefix, split_log_key,
};
use golemdb_storage_mdbx::MdbxStore;
use proptest::prelude::*;

const HASH: Keccak256Hasher = Keccak256Hasher;
use cell_tables::kind;

/// The commits whose `Log` holds a `kind` row for `item`.
fn logged(tx: &impl ReadTransaction, kind: u8, item: &[u8]) -> Vec<u64> {
    scan_prefix(tx, cell_tables::LOG, vec![])
        .unwrap()
        .map(Result::unwrap)
        .filter_map(|(key, _)| {
            let (commit, row_kind, rest) = split_log_key(&key)?;
            (row_kind == kind && rest == item).then_some(commit)
        })
        .collect()
}

/// The `Log` row of `kind` for `item` at `commit`, if any.
fn logged_value(tx: &impl ReadTransaction, kind: u8, commit: u64, item: &[u8]) -> Option<Vec<u8>> {
    tx.get(cell_tables::LOG, &log_key(commit, kind, item))
        .unwrap()
}

fn cell_key(name: &[u8]) -> CellKey {
    CellKey::new(RECORD_ID_END - 1, CellNameRef::raw(name))
}

fn index_key(container_id: ContainerId) -> IndexKey {
    IndexKey {
        term: IndexTerm::new("color", CellType::Str, b"blue").unwrap(),
        container_id,
    }
}

fn put(key: &CellKey, value: Option<CellValue>) -> CellChange {
    match value {
        Some(value) => CellChange::Put {
            key: key.clone(),
            value,
        },
        None => CellChange::Delete { key: key.clone() },
    }
}

fn posting(key: &IndexKey, offset: u16, present: bool) -> PostingChange {
    let term = key.term.clone();
    let record_id = key.container_id.record_id(offset);
    if present {
        PostingChange::Add { term, record_id }
    } else {
        PostingChange::Remove { term, record_id }
    }
}

/// The live bytes of container `key`, without its stamp.
fn live_container(tx: &impl ReadTransaction, key: &IndexKey) -> Option<Vec<u8>> {
    let row = tx.get(index_tables::INDEX, &key.encode()).unwrap();
    row.map(|row| golemdb_index::row::value(&row).unwrap().to_vec())
}

fn offsets(reader: &IndexReader<'_, impl ReadTransaction>, key: &IndexKey) -> Vec<u32> {
    reader
        .container(key)
        .unwrap()
        .map_or_else(Vec::new, |c| c.bitmap().iter().collect())
}

// Commit 60 deliberately changes then restores both items within the batch.
fn cell_states() -> Vec<Option<CellValue>> {
    let field = CellValue::from_str("blue");
    vec![
        None,
        Some(field.clone()),
        Some(field.clone().with_kind(CellKind::Attribute).unwrap()),
        Some(
            CellValue::from_u64(7)
                .with_kind(CellKind::Attribute)
                .unwrap(),
        ),
        None,
        Some(field.clone()),
        Some(field),
    ]
}

fn check_timeline(tx: &impl ReadTransaction) {
    let key = cell_key(b"\0\xff");
    let first = index_key(ContainerId::new(0).unwrap());
    let last = index_key(ContainerId::MAX);
    let stable = index_key(ContainerId::new(1).unwrap());
    let states = cell_states();
    let expected_offsets = [
        vec![],
        vec![1, 2],
        vec![2, 3],
        vec![1, 2],
        vec![],
        vec![1, 2],
        vec![1, 2],
    ];
    for target in 0..=60 {
        let step = target as usize / 10;
        let cells = CellReader::at(tx, target);
        assert_eq!(cells.get(&key).unwrap(), states[step], "cell at {target}");
        assert_eq!(
            cells
                .with_encoded_value(&key, |bytes| bytes.map(<[u8]>::to_vec))
                .unwrap(),
            states[step].as_ref().map(|v| v.encoded_bytes().to_vec()),
        );
        assert_eq!(
            cells.get(&cell_key(b"stable")).unwrap(),
            Some(CellValue::from_bool(true))
        );
        let index = IndexReader::at(tx, target);
        assert_eq!(
            offsets(&index, &first),
            expected_offsets[step],
            "container at {target}"
        );
        assert_eq!(
            offsets(&index, &last),
            if target < 10 { vec![] } else { vec![65535] }
        );
        assert_eq!(offsets(&index, &stable), vec![42]);
        // Presence means this container, not the whole term, existed.
        assert_eq!(
            index
                .with_encoded_container(&first, |bytes| bytes.is_some())
                .unwrap(),
            !expected_offsets[step].is_empty(),
        );
    }
    // Creations at 10 log nothing; 20, 30 and the deletion at 40 log a
    // change row each; the re-creations at 50 continue their chains (an
    // empty pre-image), and the dead rows go.
    for (kind, item) in [
        (kind::CELL_CHANGE, key.encode()),
        (kind::INDEX_CHANGE, first.encode()),
    ] {
        let row = logged_value(tx, kind, 50, &item).unwrap();
        assert_eq!(parse_change(50, &row).unwrap().1, []);
    }
    for (kind, item, changed) in [
        (kind::CELL_CHANGE, key.encode(), vec![20, 30, 40, 50]),
        (kind::INDEX_CHANGE, first.encode(), vec![20, 30, 40, 50]),
        (kind::INDEX_CHANGE, last.encode(), vec![]),
    ] {
        assert_eq!(logged(tx, kind, &item), changed);
    }
    let dead_cell = golemdb_cells::grave_key(&key.encode());
    assert_eq!(tx.get(cell_tables::CELL, &dead_cell).unwrap(), None);
    let dead_container = golemdb_index::grave_key(&first.encode());
    assert_eq!(tx.get(index_tables::INDEX, &dead_container).unwrap(), None);
}

fn timeline(db: &impl Store) {
    let cells = Cells::new(&HASH);
    let index = Index::new(&HASH);
    let key = cell_key(b"\0\xff");
    let first = index_key(ContainerId::new(0).unwrap());
    let last = index_key(ContainerId::MAX);
    let stable = index_key(ContainerId::new(1).unwrap());
    let states = cell_states();
    let mut tx = db.begin_write().unwrap();
    let mut cell_root = cells
        .apply(
            &mut tx,
            0,
            RootRef::Empty,
            [put(&cell_key(b"stable"), Some(CellValue::from_bool(true)))],
        )
        .unwrap()
        .root;
    let mut index_root = index
        .apply(&mut tx, 0, RootRef::Empty, [posting(&stable, 42, true)])
        .unwrap()
        .root;
    tx.commit().unwrap();
    // Genesis-like baseline rows have no artificial history and use live fallback.
    let old = db.begin_read().unwrap();
    let batches = [
        vec![
            posting(&last, 65535, true),
            posting(&first, 2, true),
            posting(&first, 1, true),
        ],
        vec![posting(&first, 1, false), posting(&first, 3, true)],
        vec![posting(&first, 1, true), posting(&first, 3, false)],
        vec![posting(&first, 1, false), posting(&first, 2, false)],
        vec![posting(&first, 1, true), posting(&first, 2, true)],
        vec![
            posting(&first, 1, false),
            posting(&first, 1, true),
            posting(&first, 9, true),
            posting(&first, 9, false),
        ],
    ];
    for (step, postings) in batches.into_iter().enumerate() {
        let commit = (step as u64 + 1) * 10;
        let mut tx = db.begin_write().unwrap();
        let cell_update = cells
            .apply(
                &mut tx,
                commit,
                cell_root,
                [
                    put(&key, Some(CellValue::from_str("intermediate"))),
                    put(&key, states[step + 1].clone()),
                ],
            )
            .unwrap();
        let before_first = live_container(&tx, &first);
        let update = index.apply(&mut tx, commit, index_root, postings).unwrap();
        assert_eq!(
            update.changed_containers.len(),
            if step == 0 {
                2
            } else if step == 5 {
                0
            } else {
                1
            }
        );
        assert_eq!(
            update.changed_terms,
            if step == 5 {
                vec![]
            } else {
                vec![first.term.clone()]
            }
        );
        if let Some(change) = update.changed_containers.first() {
            assert_eq!(change.key, first);
            assert_eq!(change.before, before_first);
            assert_eq!(change.after, live_container(&tx, &first));
        }
        if step == 5 {
            assert!(cell_update.changed_cells.is_empty());
            assert_eq!(cell_update.root, cell_root);
            assert_eq!(update.root, index_root);
        }
        // Only the deletion at 40 leaves graves.
        let dead_cell = golemdb_cells::grave_key(&key.encode());
        let dead_container = golemdb_index::grave_key(&first.encode());
        let graves = [
            tx.get(cell_tables::CELL, &dead_cell).unwrap(),
            tx.get(index_tables::INDEX, &dead_container).unwrap(),
        ];
        assert_eq!(graves.map(|grave| grave.is_some()), [commit == 40; 2]);
        cells.validate_root(&tx, cell_update.root).unwrap();
        index.validate_root(&tx, update.root).unwrap();
        cell_root = cell_update.root;
        index_root = update.root;
        tx.commit().unwrap();
    }
    assert!(CellReader::at(&old, 0).get(&key).unwrap().is_none());
    assert!(
        IndexReader::at(&old, 0)
            .container(&first)
            .unwrap()
            .is_none()
    );
    assert_eq!(offsets(&IndexReader::at(&old, 0), &stable), vec![42]);
    check_timeline(&db.begin_read().unwrap());
}

#[test]
fn historical_cells_and_containers_on_memory() {
    timeline(&MemoryStore::new());
}

#[test]
fn historical_cells_and_containers_on_mdbx_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = MdbxStore::open(dir.path()).unwrap();
        timeline(&db);
    }
    let db = MdbxStore::open(dir.path()).unwrap();
    check_timeline(&db.begin_read().unwrap());
}

/// A cell and a container created at 5 and changed at 20, so reads at 10
/// select their pre-images at 20. Each commit adds `added` offsets.
fn changed_at_20(
    tx: &mut impl WriteTransaction,
    cell: &CellKey,
    values: [CellValue; 2],
    key: &IndexKey,
    added: [&[u16]; 2],
) {
    let (mut cell_root, mut index_root) = (RootRef::Empty, RootRef::Empty);
    for ((commit, value), added) in [5, 20].into_iter().zip(values).zip(added) {
        let update = Cells::new(&HASH)
            .apply(tx, commit, cell_root, [put(cell, Some(value))])
            .unwrap();
        cell_root = update.root;
        let postings = added.iter().map(|&offset| posting(key, offset, true));
        index_root = Index::new(&HASH)
            .apply(tx, commit, index_root, postings)
            .unwrap()
            .root;
    }
}

/// `row` with its chain node replaced by bytes that do not decode.
fn corrupt_node(row: &[u8]) -> Vec<u8> {
    let len = usize::from(*row.last().unwrap());
    [&row[..row.len() - 1 - len], &[0x80, 1]].concat()
}

/// An `Index` row with its stamp replaced by one whose commit overflows.
fn corrupt_stamp(row: &[u8]) -> Vec<u8> {
    let len = golemdb_history::Link::stamp_len(row).unwrap();
    [&row[..row.len() - len], &[0x7f], &[0xff; 9]].concat()
}

#[test]
fn malformed_selected_payloads_and_nodes_fail() {
    let db = MemoryStore::new();
    let mut tx = db.begin_write().unwrap();
    let cell = cell_key(b"value");
    let key = index_key(ContainerId::MAX);
    let values = [CellValue::from_u64(1), CellValue::from_u64(2)];
    changed_at_20(&mut tx, &cell, values, &key, [&[1], &[2]]);
    let cs = log_key(20, kind::CELL_CHANGE, &cell.encode());
    let is = log_key(20, kind::INDEX_CHANGE, &key.encode());
    assert_eq!(
        CellReader::at(&tx, 10).get(&cell).unwrap(),
        Some(CellValue::from_u64(1))
    );
    assert_eq!(offsets(&IndexReader::at(&tx, 10), &key), [1]);
    assert!(CellReader::at(&tx, 4).get(&cell).unwrap().is_none());
    assert!(IndexReader::at(&tx, 4).container(&key).unwrap().is_none());
    // The change rows at 20 without their pre-images.
    let prefix = |kind, item: &[u8]| {
        let row = logged_value(&tx, kind, 20, item).unwrap();
        row[..row.len() - parse_change(20, &row).unwrap().1.len()].to_vec()
    };
    let cell_prefix = prefix(kind::CELL_CHANGE, &cell.encode());
    let index_prefix = prefix(kind::INDEX_CHANGE, &key.encode());
    // An empty pre-image is a change from absent, not a malformed value.
    tx.put(cell_tables::LOG, &cs, &cell_prefix).unwrap();
    assert_eq!(CellReader::at(&tx, 10).get(&cell).unwrap(), None);
    tx.put(index_tables::LOG, &is, &index_prefix).unwrap();
    assert_eq!(IndexReader::at(&tx, 10).container(&key).unwrap(), None);
    for bad in [vec![0], vec![0x8d], vec![0x82, 0xff]] {
        tx.put(cell_tables::LOG, &cs, &[&cell_prefix[..], &bad].concat())
            .unwrap();
        assert!(matches!(
            CellReader::at(&tx, 10).get(&cell),
            Err(CellError::Value(_))
        ));
    }
    let mut trailing = BitmapContainer::from_values(key.container_id, [1])
        .encode()
        .unwrap();
    trailing.push(0);
    for bad in [vec![0], vec![0x3a, 0x30, 0, 0, 0, 0, 0, 0], trailing] {
        tx.put(index_tables::LOG, &is, &[&index_prefix[..], &bad].concat())
            .unwrap();
        assert!(matches!(
            IndexReader::at(&tx, 10).container(&key),
            Err(IndexError::Bitmap(_))
        ));
    }
    // Change rows whose links do not decode are corrupt chains.
    tx.put(cell_tables::LOG, &cs, &[0xff]).unwrap();
    tx.put(index_tables::LOG, &is, &[0xff]).unwrap();
    assert!(matches!(
        CellReader::at(&tx, 10).get(&cell),
        Err(CellError::History(HistoryError::InvalidChain { .. }))
    ));
    assert!(matches!(
        IndexReader::at(&tx, 10).container(&key),
        Err(IndexError::History(HistoryError::InvalidChain { .. }))
    ));
    tx.delete(cell_tables::LOG, &cs).unwrap();
    tx.delete(index_tables::LOG, &is).unwrap();
    assert!(matches!(
        CellReader::at(&tx, 10).with_encoded_value(&cell, |_| panic!("missing pre-image")),
        Err(CellError::History(HistoryError::MissingChange { .. }))
    ));
    assert!(matches!(
        IndexReader::at(&tx, 10).with_encoded_container(&key, |_| panic!("missing pre-image")),
        Err(IndexError::History(HistoryError::MissingChange { .. }))
    ));
    // A live row whose node or stamp does not decode fails historical reads only.
    let row = tx.get(cell_tables::CELL, &cell.encode()).unwrap().unwrap();
    tx.put(cell_tables::CELL, &cell.encode(), &corrupt_node(&row))
        .unwrap();
    let row = tx.get(index_tables::INDEX, &key.encode()).unwrap().unwrap();
    tx.put(index_tables::INDEX, &key.encode(), &corrupt_stamp(&row))
        .unwrap();
    assert_eq!(
        CellReader::new(&tx).get(&cell).unwrap(),
        Some(CellValue::from_u64(2))
    );
    assert_eq!(offsets(&IndexReader::new(&tx), &key), [1, 2]);
    assert!(matches!(
        CellReader::at(&tx, 10).get(&cell),
        Err(CellError::Corruption(_))
    ));
    assert!(matches!(
        IndexReader::at(&tx, 10).container(&key),
        Err(IndexError::Corruption(_))
    ));
    // Live rows too short for a node or stamp are corrupt at every target.
    tx.put(cell_tables::CELL, &cell.encode(), &[]).unwrap();
    tx.put(index_tables::INDEX, &key.encode(), &[]).unwrap();
    for target in [None, Some(10)] {
        let cells = target.map_or_else(|| CellReader::new(&tx), |t| CellReader::at(&tx, t));
        let index = target.map_or_else(|| IndexReader::new(&tx), |t| IndexReader::at(&tx, t));
        assert!(matches!(
            cells.get(&cell),
            Err(CellError::Value(_) | CellError::Corruption(_))
        ));
        assert!(matches!(
            index.container(&key),
            Err(IndexError::Corruption(_))
        ));
    }
}

struct Observed<R> {
    inner: R,
    reads: RefCell<Vec<(&'static str, Table)>>,
    fail: Option<Table>,
}

impl<R: ReadTransaction> ReadTransaction for Observed<R> {
    type Cursor<'a>
        = R::Cursor<'a>
    where
        Self: 'a;

    fn get(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Option<Vec<u8>>> {
        self.reads.borrow_mut().push(("owned", table));
        if self.fail == Some(table) {
            return Err(StorageError::Full);
        }
        self.inner.get(table, key)
    }

    fn with_value<T>(
        &self,
        table: Table,
        key: &[u8],
        inspect: impl FnOnce(Option<&[u8]>) -> T,
    ) -> golemdb_storage::Result<T> {
        self.reads.borrow_mut().push(("borrowed", table));
        if self.fail == Some(table) {
            return Err(StorageError::Full);
        }
        self.inner.with_value(table, key, inspect)
    }

    fn cursor(&self, _: Table, _: &[u8]) -> golemdb_storage::Result<Self::Cursor<'_>> {
        panic!("point reads must not open a cursor")
    }
}

#[test]
fn reader_accesses_are_borrowed_and_head_paths_do_not_consult_history() {
    let db = MemoryStore::new();
    let mut tx = db.begin_write().unwrap();
    let cell = cell_key(b"value");
    let key = index_key(ContainerId::MAX);
    let value = CellValue::from_bytes(&[7; 100_000]);
    let container = BitmapContainer::from_values(key.container_id, [1, 2]);
    let before = CellValue::from_u64(1);
    changed_at_20(
        &mut tx,
        &cell,
        [before.clone(), value.clone()],
        &key,
        [&[1], &[2]],
    );
    tx.commit().unwrap();
    let mut tx = Observed {
        inner: db.begin_read().unwrap(),
        reads: RefCell::new(vec![]),
        fail: None,
    };
    assert_eq!(
        CellReader::new(&tx).get(&cell).unwrap(),
        Some(value.clone())
    );
    assert_eq!(tx.reads.take(), [("borrowed", cell_tables::CELL)]);
    assert_eq!(
        CellReader::new(&tx)
            .with_encoded_value(&cell, |b| b.unwrap().len())
            .unwrap(),
        100_001
    );
    assert_eq!(tx.reads.take(), [("borrowed", cell_tables::CELL)]);
    assert_eq!(
        IndexReader::new(&tx).container(&key).unwrap(),
        Some(container.clone())
    );
    assert_eq!(tx.reads.take(), [("borrowed", index_tables::INDEX)]);
    // The live row's node selects the pre-image at 20 directly.
    assert_eq!(CellReader::at(&tx, 10).get(&cell).unwrap(), Some(before));
    assert_eq!(
        tx.reads.take(),
        [
            ("borrowed", cell_tables::CELL),
            ("borrowed", cell_tables::LOG)
        ]
    );
    assert_eq!(offsets(&IndexReader::at(&tx, 10), &key), [1]);
    assert_eq!(
        tx.reads.take(),
        [
            ("borrowed", index_tables::INDEX),
            ("borrowed", index_tables::LOG)
        ]
    );
    CellReader::at(&tx, 20)
        .with_encoded_value(&cell, |_| ())
        .unwrap();
    assert_eq!(tx.reads.take(), [("borrowed", cell_tables::CELL)]);
    IndexReader::at(&tx, 20)
        .with_encoded_container(&key, |_| ())
        .unwrap();
    assert_eq!(tx.reads.take(), [("borrowed", index_tables::INDEX)]);
    for (table, target) in [(cell_tables::LOG, 10), (cell_tables::CELL, 20)] {
        tx.fail = Some(table);
        assert!(
            CellReader::at(&tx, target)
                .with_encoded_value(&cell, |_| panic!("failed read"))
                .is_err()
        );
    }
    for (table, target) in [(index_tables::LOG, 10), (index_tables::INDEX, 20)] {
        tx.fail = Some(table);
        assert!(
            IndexReader::at(&tx, target)
                .with_encoded_container(&key, |_| panic!("failed read"))
                .is_err()
        );
    }
}

/// `Cells::apply` and `Index::apply` write history and refuse a change at or
/// before an item's last change, keeping its change rows.
#[test]
fn applies_reject_repeated_commits() {
    let db = MemoryStore::new();
    let mut tx = db.begin_write().unwrap();
    let (cells, index) = (Cells::new(&HASH), Index::new(&HASH));
    let (cell, key) = (cell_key(b"x"), index_key(ContainerId::new(0).unwrap()));
    let (mut cell_root, mut index_root) = (RootRef::Empty, RootRef::Empty);
    for commit in [10, 20] {
        let value = CellValue::from_u64(commit);
        cell_root = cells
            .apply(&mut tx, commit, cell_root, [put(&cell, Some(value))])
            .unwrap()
            .root;
        let added = posting(&key, commit as u16, true);
        index_root = index
            .apply(&mut tx, commit, index_root, [added])
            .unwrap()
            .root;
    }
    tx.commit().unwrap();
    // The change rows at 20 of the cell and the container.
    fn rows(tx: &impl ReadTransaction, cell: &CellKey, key: &IndexKey) -> [Option<Vec<u8>>; 2] {
        [
            logged_value(tx, kind::CELL_CHANGE, 20, &cell.encode()),
            logged_value(tx, kind::INDEX_CHANGE, 20, &key.encode()),
        ]
    }
    let before = rows(&db.begin_read().unwrap(), &cell, &key);
    assert!(before.iter().all(Option::is_some));
    for commit in [20, 19, 0] {
        let mut tx = db.begin_write().unwrap();
        let change = put(&cell, Some(CellValue::from_u64(99)));
        assert!(matches!(
            cells.apply(&mut tx, commit, cell_root, [change]),
            Err(CellError::History(HistoryError::NonIncreasingCommit { previous: 20, commit: c, .. })) if c == commit
        ));
        assert!(matches!(
            index.apply(&mut tx, commit, index_root, [posting(&key, 99, true)]),
            Err(IndexError::History(HistoryError::NonIncreasingCommit { previous: 20, commit: c, .. })) if c == commit
        ));
        assert_eq!(rows(&tx, &cell, &key), before);
        tx.abort();
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn adapters_match_snapshots_and_history_does_not_change_roots(
        operations in prop::collection::vec((0usize..3, prop::option::of(any::<u8>()), 0u16..5, any::<bool>()), 1..40)
    ) {
        let db = MemoryStore::new();
        let control = MemoryStore::new();
        let cells = Cells::new(&HASH);
        let index = Index::new(&HASH);
        let ids = [ContainerId::new(0).unwrap(), ContainerId::new(1).unwrap(), ContainerId::MAX];
        let mut cell_state = vec![None; 3];
        let mut index_state = vec![BTreeSet::new(); 3];
        let mut snapshots = vec![(cell_state.clone(), index_state.clone())];
        let mut cell_root = RootRef::Empty;
        let mut index_root = RootRef::Empty;
        for (step, &(slot, value, offset, present)) in operations.iter().enumerate() {
            let commit = (step as u64 + 1) * 2;
            let value = value.map(|v| if v % 2 == 0 {
                CellValue::from_u64(u64::from(v)).with_kind(CellKind::Attribute).unwrap()
            } else { CellValue::from_bytes(&[v]) });
            let mut tx = db.begin_write().unwrap();
            let mut reference = control.begin_write().unwrap();
            let change = put(&cell_key(&[slot as u8]), value.clone());
            let cu = cells.apply(&mut tx, commit, cell_root, [change.clone()]).unwrap();
            let cr = cells.apply(&mut reference, commit, cell_root, [change]).unwrap();
            prop_assert_eq!(&cu, &cr);
            let key = index_key(ids[slot]);
            let change = posting(&key, offset, present);
            let iu = index.apply(&mut tx, commit, index_root, [change.clone()]).unwrap();
            let ir = index.apply(&mut reference, commit, index_root, [change]).unwrap();
            prop_assert_eq!(&iu, &ir);
            let changed = if present { index_state[slot].insert(u32::from(offset)) } else { index_state[slot].remove(&u32::from(offset)) };
            prop_assert_eq!(iu.changed_containers.len(), usize::from(changed));
            prop_assert_eq!(cu.changed_cells.len(), usize::from(cell_state[slot] != value));
            cell_root = cu.root;
            index_root = iu.root;
            tx.commit().unwrap();
            reference.commit().unwrap();
            cell_state[slot] = value;
            snapshots.push((cell_state.clone(), index_state.clone()));
        }
        let tx = db.begin_read().unwrap();
        for target in 0..=operations.len() as u64 * 2 {
            let (expected_cells, expected_index) = &snapshots[target as usize / 2];
            for slot in 0..3 {
                prop_assert_eq!(CellReader::at(&tx, target).get(&cell_key(&[slot as u8])).unwrap(), expected_cells[slot].clone());
                prop_assert_eq!(offsets(&IndexReader::at(&tx, target), &index_key(ids[slot])), expected_index[slot].iter().copied().collect::<Vec<_>>());
            }
        }
    }
}
