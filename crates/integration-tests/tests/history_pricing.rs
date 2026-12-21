//! Pricing on the chained history layout, including upfront failures.
use std::{cell::RefCell, collections::BTreeMap};

use golemdb_cells::{
    CellChange, CellError, CellKey, CellNameRef, CellReader, CellValue, Cells, grave_key, row,
    tables::{self, kind},
};
use golemdb_history::{ReadOperation, parse_change};
use golemdb_index::{
    ContainerId, Index, IndexError, IndexKey, IndexReader, IndexTerm, PostingChange, TermRange,
    tables as index,
};
use golemdb_merkle::{Keccak256Hasher, RootRef};
use golemdb_metering::{
    Accounting, Budget, Ledger, ReadMeter, Schedule, WRITE_CODE_VERSION, WeightName as W,
};
use golemdb_record::{
    RecordError, RecordMeta,
    read_metering::{self, LookupRole, MeteredCellFetcher, RecordPrepayment},
};
use golemdb_storage::{
    MemoryStore, ReadCursor, ReadTransaction, StorageError, Store, Table, WriteTransaction, log_key,
};
use golemdb_storage_mdbx::MdbxStore;

fn key(name: &[u8]) -> CellKey {
    CellKey::new(64, CellNameRef::raw(name))
}
fn schedule() -> Schedule {
    Schedule::new(
        WRITE_CODE_VERSION,
        [
            (W::READ_CELL, 1),
            (W::READ_KEY, 2),
            (W::READ_CELL_SCAN, 3),
            (W::READ_COMMIT_SET, 5),
            (W::READ_BYTE, 1),
        ],
    )
    .unwrap()
}
fn counts(values: impl IntoIterator<Item = (W, u64)>) -> BTreeMap<W, u64> {
    values.into_iter().filter(|(_, n)| *n != 0).collect()
}
fn ledger(value: &Ledger) -> BTreeMap<W, u64> {
    value.iter().map(|(w, n)| (w.clone(), n)).collect()
}
fn point<R: ReadTransaction>(
    tx: &R,
    name: &[u8],
    target: u64,
    budget: Budget,
) -> (golemdb_record::Result<Option<CellValue>>, Accounting) {
    let schedule = schedule();
    let mut meter = ReadMeter::new(&schedule, budget);
    let k = key(name);
    let result = MeteredCellFetcher::Committed(CellReader::at(tx, target)).with_value(
        &k,
        LookupRole::Cell,
        &mut meter,
        |meter, raw| {
            raw.map(|raw| read_metering::returned(&k.name().into(), raw, meter))
                .transpose()
        },
    );
    (result, meter.into_accounting())
}
fn scan<R: ReadTransaction>(
    tx: &R,
    target: u64,
    budget: Budget,
) -> (
    golemdb_record::Result<Vec<(CellKey, CellValue)>>,
    Accounting,
) {
    let schedule = schedule();
    let mut meter = ReadMeter::new(&schedule, budget);
    let mut scan = CellReader::at(tx, target).scan_record(64).unwrap();
    let mut rows = vec![];
    let result = loop {
        match read_metering::next_cell(&mut scan, &mut meter, None) {
            Ok(Some(row)) => rows.push(row),
            Ok(None) => break Ok(rows),
            Err(e) => {
                assert!(scan.next().is_none());
                break Err(e);
            }
        }
    };
    (result, meter.into_accounting())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Advance(Table),
    Lookup(Table),
}
struct Observed<R> {
    inner: R,
    accesses: RefCell<Vec<Access>>,
    fail: Option<Access>,
}
struct Cursor<'a, C> {
    inner: C,
    table: Table,
    accesses: &'a RefCell<Vec<Access>>,
    fail: bool,
}
impl<C: ReadCursor> ReadCursor for Cursor<'_, C> {
    fn next(&mut self) -> golemdb_storage::Result<Option<golemdb_storage::Entry>> {
        panic!("borrow before copying")
    }
    fn prev(&mut self) -> golemdb_storage::Result<Option<golemdb_storage::Entry>> {
        panic!("no rewind")
    }
    fn with_next<T>(
        &mut self,
        inspect: impl FnOnce(Option<(&[u8], &[u8])>) -> T,
    ) -> golemdb_storage::Result<T> {
        self.accesses.borrow_mut().push(Access::Advance(self.table));
        if self.fail {
            return Err(StorageError::Full);
        }
        self.inner.with_next(inspect)
    }
}
impl<R: ReadTransaction> ReadTransaction for Observed<R> {
    type Cursor<'a>
        = Cursor<'a, R::Cursor<'a>>
    where
        Self: 'a;
    fn get(&self, _: Table, _: &[u8]) -> golemdb_storage::Result<Option<Vec<u8>>> {
        panic!("borrow before copying")
    }
    fn with_value<T>(
        &self,
        table: Table,
        key: &[u8],
        inspect: impl FnOnce(Option<&[u8]>) -> T,
    ) -> golemdb_storage::Result<T> {
        self.accesses.borrow_mut().push(Access::Lookup(table));
        if self.fail == Some(Access::Lookup(table)) {
            return Err(StorageError::Full);
        }
        self.inner.with_value(table, key, inspect)
    }
    fn cursor(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Self::Cursor<'_>> {
        Ok(Cursor {
            inner: self.inner.cursor(table, key)?,
            table,
            accesses: &self.accesses,
            fail: self.fail == Some(Access::Advance(table)),
        })
    }
}
fn observed<R>(inner: R) -> Observed<R> {
    Observed {
        inner,
        accesses: RefCell::new(vec![]),
        fail: None,
    }
}

type Root = RootRef<{ golemdb_cells::CELL_TRIE_PATH_BYTES }>;
/// Apply each commit's cell changes in turn on `root`; the last root.
fn published(
    store: &impl Store,
    mut root: Root,
    commits: impl IntoIterator<Item = (u64, Vec<CellChange>)>,
) -> Root {
    let mut tx = store.begin_write().unwrap();
    for (commit, changes) in commits {
        root = Cells::new(&Keccak256Hasher)
            .apply(&mut tx, commit, root, changes)
            .unwrap()
            .root;
    }
    tx.commit().unwrap();
    root
}
fn put(name: &[u8], value: u64) -> CellChange {
    CellChange::Put {
        key: key(name),
        value: CellValue::from_u64(value),
    }
}
fn delete(name: &[u8]) -> CellChange {
    CellChange::Delete { key: key(name) }
}
/// The change row of `a` at commit 10.
fn change_of_a() -> Vec<u8> {
    log_key(10, kind::CELL_CHANGE, &key(b"a").encode())
}

fn point_contract(store: &impl Store) {
    let root = published(store, RootRef::Empty, [(0, vec![put(b"a", 7)])]);
    let tx = store.begin_read().unwrap();
    let (_, created) = point(&tx, b"a", 0, Budget::Unlimited);
    assert_eq!(
        ledger(&created.ledger),
        counts([(W::READ_CELL, 1), (W::READ_BYTE, 18)])
    );
    drop(tx);
    published(store, root, [(10, vec![put(b"a", 8)])]);
    // Lookup1 (live row) + lookup1 (change row at 10) + returned bytes18 = 20.
    // Refusal retains only fully admitted packages.
    for budget in 0..=20 {
        let tx = observed(store.begin_read().unwrap());
        let (result, accounting) = point(&tx, b"a", 9, Budget::Limited(budget));
        let (cost, accesses) = match budget {
            0 => (0, vec![]),
            1 => (1, vec![Access::Lookup(tables::CELL)]),
            2..=20 => (
                if budget == 20 { 20 } else { 2 },
                vec![Access::Lookup(tables::CELL), Access::Lookup(tables::LOG)],
            ),
            _ => unreachable!(),
        };
        assert_eq!(accounting.cost, cost, "budget {budget}");
        assert_eq!(*tx.accesses.borrow(), accesses, "budget {budget}");
        if budget == 20 {
            assert_eq!(result.unwrap(), Some(CellValue::from_u64(7)));
        } else {
            assert!(matches!(result, Err(RecordError::Metering(_))));
        }
    }
    for target in [0, 9, 10, u64::MAX] {
        let tx = observed(store.begin_read().unwrap());
        let (result, accounting) = point(&tx, b"a", target, Budget::Unlimited);
        let before = target < 10;
        let value = if before { 7 } else { 8 };
        assert_eq!(result.unwrap(), Some(CellValue::from_u64(value)));
        let lookups = if before { 2 } else { 1 };
        assert_eq!(
            ledger(&accounting.ledger),
            counts([(W::READ_CELL, lookups), (W::READ_BYTE, 18)])
        );
        let mut accesses = vec![Access::Lookup(tables::CELL)];
        if before {
            accesses.push(Access::Lookup(tables::LOG));
        }
        assert_eq!(*tx.accesses.borrow(), accesses);
    }
    // The binding's live-row lookup pays read.key, the change row ordinary
    // cell work, with no returned-byte charge for internal binding
    // materialization.
    let tx = store.begin_read().unwrap();
    let schedule = schedule();
    let mut meter = ReadMeter::new(&schedule, Budget::Unlimited);
    MeteredCellFetcher::Committed(CellReader::at(&tx, 9))
        .with_value(&key(b"a"), LookupRole::Binding, &mut meter, |_, raw| {
            Ok(raw.unwrap().len())
        })
        .unwrap();
    assert_eq!(
        ledger(&meter.into_accounting().ledger),
        counts([(W::READ_CELL, 1), (W::READ_KEY, 1)])
    );
    drop(tx);
    let mut tx = store.begin_write().unwrap();
    let logged = tx.get(tables::LOG, &change_of_a()).unwrap().unwrap();
    let preimage = parse_change(10, &logged).unwrap().1.len();
    tx.put(
        tables::LOG,
        &change_of_a(),
        &logged[..logged.len() - preimage],
    )
    .unwrap();
    let (result, accounting) = point(&tx, b"a", 9, Budget::Unlimited);
    assert!(result.unwrap().is_none());
    assert_eq!(accounting.cost, 2);
    tx.delete(tables::LOG, &change_of_a()).unwrap();
    let (result, accounting) = point(&tx, b"a", 9, Budget::Unlimited);
    assert!(matches!(
        result,
        Err(RecordError::Cells(CellError::History(
            golemdb_history::HistoryError::MissingChange { .. }
        )))
    ));
    assert_eq!(accounting.cost, 2);
}
#[test]
fn point_charges_and_every_budget_boundary_on_memory_and_mdbx() {
    point_contract(&MemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    point_contract(&MdbxStore::open(dir.path()).unwrap());
}

/// `a` live throughout; `b` deleted at 10; `c` created at 10; a malformed
/// dead row of the next record, which scans of record 64 never read.
fn scan_fixture(store: &impl Store) {
    published(
        store,
        RootRef::Empty,
        [
            (0, vec![put(b"a", 7), put(b"b", 7)]),
            (10, vec![delete(b"b"), put(b"c", 7)]),
        ],
    );
    let mut tx = store.begin_write().unwrap();
    let outside = CellKey::new(65, CellNameRef::raw(b"bad")).encode();
    tx.put(tables::CELL, &grave_key(&outside), b"bad node")
        .unwrap();
    tx.commit().unwrap();
}
fn scan_contract(store: &impl Store) {
    scan_fixture(store);
    let tx = observed(store.begin_read().unwrap());
    let schedule = schedule();
    let mut meter = ReadMeter::new(&schedule, Budget::Unlimited);
    let mut cells = CellReader::at(&tx, 0).scan_record(64).unwrap();
    assert!(tx.accesses.borrow().is_empty());
    assert_eq!(
        read_metering::next_cell(&mut cells, &mut meter, None)
            .unwrap()
            .unwrap()
            .0,
        key(b"a")
    );
    let first = meter.into_accounting();
    // b's dead row was already paid before copying it into lookahead,
    // although the first emitted cell is the live a: two advances, a's
    // lookup and its bytes.
    assert_eq!(first.cost, 25);
    let mut meter = ReadMeter::new(&schedule, Budget::Unlimited);
    assert_eq!(
        read_metering::next_cell(&mut cells, &mut meter, None)
            .unwrap()
            .unwrap()
            .0,
        key(b"b")
    );
    // The live side's advance to c, b's change row and its bytes.
    let second = meter.into_accounting();
    assert_eq!(second.cost, 22);
    let mut meter = ReadMeter::new(&schedule, Budget::Unlimited);
    assert!(
        read_metering::next_cell(&mut cells, &mut meter, None)
            .unwrap()
            .is_none()
    );
    // The dead side's end and the live side's: c is absent at 0 without a
    // lookup.
    assert_eq!(meter.into_accounting().cost, 6);
    let accesses = tx.accesses.borrow();
    let lookups = |table| {
        accesses
            .iter()
            .filter(|a| **a == Access::Lookup(table))
            .count()
    };
    assert_eq!(
        (lookups(tables::CELL), lookups(tables::LOG)),
        (1, 1),
        "dead rows are read by the scan's cursor, not looked up"
    );
    drop(accesses);
    drop(cells);
    drop(tx);
    for budget in 0..=53 {
        let tx = store.begin_read().unwrap();
        let (result, accounting) = scan(&tx, 0, Budget::Limited(budget));
        assert!(accounting.cost <= budget);
        if budget == 53 {
            assert_eq!(result.unwrap().len(), 2);
            assert_eq!(
                ledger(&accounting.ledger),
                counts([
                    (W::READ_CELL, 2),
                    (W::READ_CELL_SCAN, 5),
                    (W::READ_BYTE, 36)
                ])
            );
        } else {
            assert!(matches!(result, Err(RecordError::Metering(_))));
        }
    }
}
#[test]
fn scans_charge_lookahead_once_count_both_cursors_and_skip_boundary_rows() {
    scan_contract(&MemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    scan_contract(&MdbxStore::open(dir.path()).unwrap());
}

fn deleted_cell_pricing(store: &impl Store) {
    let cell = key(b"age");
    let value = CellValue::from_u64(7);
    published(
        store,
        RootRef::Empty,
        [(0, vec![put(b"age", 7)]), (8, vec![delete(b"age")])],
    );
    let tx = store.begin_read().unwrap();
    let returned_bytes = (cell.encode().len() + value.encoded_bytes().len()) as u64;
    let tx = observed(tx);

    let (rows, at_deletion) = scan(&tx, 8, Budget::Unlimited);
    assert!(rows.unwrap().is_empty());
    assert_eq!(
        *tx.accesses.borrow(),
        [const { Access::Advance(tables::CELL) }; 3]
    );
    assert_eq!(
        ledger(&at_deletion.ledger),
        counts([(W::READ_CELL_SCAN, 3)])
    );

    tx.accesses.borrow_mut().clear();
    let (rows, before_deletion) = scan(&tx, 7, Budget::Unlimited);
    assert_eq!(rows.unwrap(), vec![(cell, value)]);
    assert_eq!(
        *tx.accesses.borrow(),
        [
            Access::Advance(tables::CELL),
            Access::Advance(tables::CELL),
            Access::Lookup(tables::LOG),
            Access::Advance(tables::CELL)
        ]
    );
    assert_eq!(
        ledger(&before_deletion.ledger),
        counts([
            (W::READ_CELL_SCAN, 3),
            (W::READ_CELL, 1),
            (W::READ_BYTE, returned_bytes),
        ])
    );
}

#[test]
fn a_deleted_cell_scan_charges_a_lookup_only_when_it_reads_the_preimage() {
    deleted_cell_pricing(&MemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    deleted_cell_pricing(&MdbxStore::open(dir.path()).unwrap());
}

#[test]
fn every_scan_event_precedes_its_storage_operation_and_rejection_fuses() {
    let store = MemoryStore::new();
    scan_fixture(&store);
    let mut reached_end = false;
    for stop in 0..30 {
        let tx = observed(store.begin_read().unwrap());
        let mut scan = CellReader::at(&tx, 0).scan_record(64).unwrap();
        let mut authorized = vec![];
        let mut seen = 0;
        loop {
            let result = scan
                .next_with(
                    &mut (),
                    |_, event| {
                        if seen == stop {
                            return Err(CellError::Storage(StorageError::Full));
                        }
                        seen += 1;
                        authorized.push(match event {
                            ReadOperation::Advance(t) => Access::Advance(t),
                            ReadOperation::Lookup(t) => Access::Lookup(t),
                        });
                        Ok(())
                    },
                    |_, _, _| Ok(()),
                )
                .unwrap_or(None);
            if result.is_none() {
                break;
            }
        }
        assert_eq!(*tx.accesses.borrow(), authorized, "stop {stop}");
        assert!(scan.next().is_none());
        assert_eq!(*tx.accesses.borrow(), authorized);
        if seen < stop {
            reached_end = true;
            break;
        }
    }
    assert!(reached_end);
}

#[test]
fn processing_and_returned_bytes_are_authorized_before_decode() {
    let store = MemoryStore::new();
    published(
        &store,
        RootRef::Empty,
        [(0, vec![put(b"a", 7)]), (10, vec![put(b"a", 8)])],
    );
    let mut tx = store.begin_write().unwrap();
    // A change row that does not parse is refused before it is read.
    tx.put(tables::LOG, &change_of_a(), &[0]).unwrap();
    let (result, accounting) = point(&tx, b"a", 0, Budget::Limited(1));
    assert!(matches!(result, Err(RecordError::Metering(_))));
    assert_eq!(accounting.cost, 1);
    assert!(matches!(
        point(&tx, b"a", 0, Budget::Unlimited).0,
        Err(RecordError::Cells(CellError::History(_)))
    ));
    // The same malformed row must be refused at the scan's checkpoint.
    let (result, accounting) = scan(&tx, 0, Budget::Limited(6));
    assert!(matches!(result, Err(RecordError::Metering(_))));
    assert_eq!(accounting.cost, 6);
    assert!(matches!(
        scan(&tx, 0, Budget::Unlimited).0,
        Err(RecordError::Cells(CellError::History(_)))
    ));
    // A live value that does not parse is refused before its bytes return.
    let k = key(b"a").encode();
    let live = tx.get(tables::CELL, &k).unwrap().unwrap();
    let node = row::split(&live).unwrap().1;
    tx.put(tables::CELL, &k, &row::join(&[0], &node)).unwrap();
    assert!(matches!(
        point(&tx, b"a", 10, Budget::Limited(1)).0,
        Err(RecordError::Metering(_))
    ));
    assert!(matches!(
        point(&tx, b"a", 10, Budget::Unlimited).0,
        Err(RecordError::Cells(CellError::Value(_)))
    ));
}

#[test]
fn storage_failures_keep_only_admitted_charges() {
    let store = MemoryStore::new();
    scan_fixture(&store);
    // b's live row, then its dead row, then its change row.
    for (access, cost) in [
        (Access::Lookup(tables::CELL), 1),
        (Access::Lookup(tables::LOG), 3),
    ] {
        let mut tx = observed(store.begin_read().unwrap());
        tx.fail = Some(access);
        let (result, accounting) = point(&tx, b"b", 0, Budget::Unlimited);
        assert!(matches!(result, Err(RecordError::Cells(_))));
        assert_eq!(accounting.cost, cost);
    }
}

#[test]
fn full_record_prepays_only_returned_bytes_and_checks_counters_before_copying() {
    let store = MemoryStore::new();
    scan_fixture(&store);
    let tx = store.begin_read().unwrap();
    let (rows, per_cell) = scan(&tx, 0, Budget::Unlimited);
    let rows = rows.unwrap();
    let bytes = rows
        .iter()
        .map(|(k, v)| (k.encode().len() + v.encoded_bytes().len()) as u64)
        .sum();
    let meta = RecordMeta {
        cells: rows.len() as u64,
        cell_bytes: bytes,
        ..Default::default()
    };
    let schedule = schedule();
    let mut meter = ReadMeter::new(&schedule, Budget::Unlimited);
    let mut prepaid = RecordPrepayment::new(&meta, &mut meter).unwrap();
    let mut cells = CellReader::at(&tx, 0).scan_user_cells(64).unwrap();
    let mut actual = vec![];
    while let Some(row) =
        read_metering::next_cell(&mut cells, &mut meter, Some(&mut prepaid)).unwrap()
    {
        actual.push(row);
    }
    prepaid.finish().unwrap();
    assert_eq!(actual, rows);
    let total = meter.into_accounting();
    // `#key` (45), `#meta` (46) and `#is_live` (18) bytes, on top of the user cells.
    assert_eq!(total.cost, per_cell.cost + 109);
    assert_eq!(
        total.ledger.count("read.cell_scan"),
        per_cell.ledger.count("read.cell_scan")
    );
    let mut meter = ReadMeter::new(&schedule, Budget::Limited(bytes + 108));
    assert!(RecordPrepayment::new(&meta, &mut meter).is_err());
    assert!(meter.into_accounting().ledger.is_empty());
    let mut meter = ReadMeter::new(&schedule, Budget::Unlimited);
    let mut prepaid = RecordPrepayment::new(&RecordMeta::default(), &mut meter).unwrap();
    let mut cells = CellReader::at(&tx, 0).scan_user_cells(64).unwrap();
    assert!(matches!(
        read_metering::next_cell(&mut cells, &mut meter, Some(&mut prepaid)),
        Err(RecordError::CorruptState(_))
    ));
    assert!(cells.next().is_none());
}

fn retention_contract(store: &impl Store) {
    published(
        store,
        RootRef::Empty,
        [
            (0, vec![put(b"a", 7), put(b"old", 7)]),
            (1, vec![put(b"a", 8)]),
            (100, vec![put(b"a", 9), delete(b"old")]),
            (1000, vec![put(b"a", 10)]),
        ],
    );
    let old = store.begin_read().unwrap();
    let (old_value, old_point) = point(&old, b"a", 500, Budget::Unlimited);
    let (old_rows, old_scan) = scan(&old, 500, Budget::Unlimited);
    // Test-only cleanup below T, as pruning drops history below its floor.
    let k = key(b"a").encode();
    let gone = key(b"old").encode();
    let mut tx = store.begin_write().unwrap();
    for commit in [1, 100] {
        tx.delete(tables::LOG, &log_key(commit, kind::CELL_CHANGE, &k))
            .unwrap();
    }
    tx.delete(tables::LOG, &log_key(100, kind::CELL_CHANGE, &gone))
        .unwrap();
    tx.delete(tables::CELL, &grave_key(&gone)).unwrap();
    tx.commit().unwrap();
    let tx = store.begin_read().unwrap();
    let (value, new_point) = point(&tx, b"a", 500, Budget::Unlimited);
    let (rows, new_scan) = scan(&tx, 500, Budget::Unlimited);
    assert_eq!(value.unwrap(), old_value.unwrap());
    assert_eq!(rows.unwrap(), old_rows.unwrap());
    // A point read walks the same rows; a scan no longer passes the pruned
    // dead row.
    assert_eq!(ledger(&old_point.ledger), ledger(&new_point.ledger));
    assert!(old_scan.cost > new_scan.cost);
    assert!(old_scan.ledger.count("read.cell_scan") > new_scan.ledger.count("read.cell_scan"));
    assert!(scan(&tx, 500, Budget::Limited(new_scan.cost)).0.is_ok());
    assert!(scan(&old, 500, Budget::Limited(new_scan.cost)).0.is_err());
}
#[test]
fn retention_changes_scan_totals_but_not_point_reads() {
    retention_contract(&MemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    retention_contract(&MdbxStore::open(dir.path()).unwrap());
}

#[test]
fn index_point_container_and_term_hooks_authorize_each_operation() {
    let store = MemoryStore::new();
    let term = IndexTerm::new("color", golemdb_cells::CellType::Str, b"blue").unwrap();
    let postings = |add| {
        (0..2)
            .map(|hi: u64| {
                let (term, record_id) = (term.clone(), (hi << 16) + 1);
                match add {
                    true => PostingChange::Add { term, record_id },
                    false => PostingChange::Remove { term, record_id },
                }
            })
            .collect::<Vec<_>>()
    };
    // Both containers deleted at 10.
    let mut tx = store.begin_write().unwrap();
    let index = Index::new(&Keccak256Hasher);
    let root = index
        .apply(&mut tx, 0, RootRef::Empty, postings(true))
        .unwrap()
        .root;
    index.apply(&mut tx, 10, root, postings(false)).unwrap();
    tx.commit().unwrap();
    let k = IndexKey {
        term: term.clone(),
        container_id: ContainerId::new(0).unwrap(),
    };
    let tx = observed(store.begin_read().unwrap());
    let mut events = vec![];
    IndexReader::at(&tx, 0)
        .with_encoded_container_with_callbacks(
            &k,
            &mut events,
            |events, event| {
                events.push(event);
                Ok::<_, IndexError>(())
            },
            |_, raw| Ok(raw.unwrap().len()),
        )
        .unwrap();
    // The live row, absent; the dead row; the deletion's change row.
    assert_eq!(
        events,
        [
            ReadOperation::Lookup(index::INDEX),
            ReadOperation::Lookup(index::INDEX),
            ReadOperation::Lookup(index::LOG)
        ]
    );
    // Rejection at every generic event, including term assembly lookahead.
    for stop in 0..12 {
        let tx = observed(store.begin_read().unwrap());
        let mut terms = IndexReader::at(&tx, 0).terms(TermRange::all()).unwrap();
        let mut authorized = vec![];
        let mut seen = 0;
        let result = terms.next_with(
            &mut (),
            |_, event| {
                if seen == stop {
                    return Err(IndexError::Storage(StorageError::Full));
                }
                seen += 1;
                authorized.push(match event {
                    ReadOperation::Lookup(t) => Access::Lookup(t),
                    ReadOperation::Advance(t) => Access::Advance(t),
                });
                Ok(())
            },
            |_, _, _| Ok(()),
        );
        assert_eq!(*tx.accesses.borrow(), authorized);
        match result {
            Ok(row) => assert_eq!(row.unwrap().1.treemap().len(), 2),
            Err(_) => {
                assert!(terms.next().is_none());
                assert_eq!(*tx.accesses.borrow(), authorized);
            }
        }
    }
    let mut terms = IndexReader::at(&tx, 0).terms(TermRange::all()).unwrap();
    assert!(
        terms
            .next_with(
                &mut (),
                |_, _| Ok(()),
                |_, _, _| Err(IndexError::Storage(StorageError::Full))
            )
            .is_err()
    );
    assert!(terms.next().is_none());
}
