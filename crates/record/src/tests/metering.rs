use golemdb_branch::{BranchId, Branches};
use golemdb_cells::{CellKey, CellKind, CellLimits, CellNameRef, CellValue, reserved, system};
use golemdb_merkle::Keccak256Hasher;
use golemdb_metering::{
    Budget, FailureReason, ModeledDepths, Schedule, WRITE_CODE_VERSION, WeightName as W,
};
use golemdb_storage::{Entry, MemoryStore, ReadCursor, ReadTransaction, Store, Table};
use std::sync::{Arc, Mutex};

use crate::{
    CreateEntry, Effects, PatchChange, PatchEntry, ReadTarget, RecordError, RecordKey,
    RecordLimits, Records, WritePricing, crud_tests,
};

const KEY: RecordKey = RecordKey([0x42; 32]);
const OTHER: RecordKey = RecordKey([0x43; 32]);

fn pricing() -> WritePricing {
    WritePricing {
        provider: crud_tests::pricing_provider(
            Schedule::new(
                WRITE_CODE_VERSION,
                [
                    (W::READ_ADMISSION_BASE, 0),
                    (W::READ_ADMISSION_ENTRY, 0),
                    (W::READ_ADMISSION_BYTE, 0),
                    (W::READ_BASE, 0),
                    (W::READ_CELL_SCAN, 0),
                    (W::READ_BYTE, 0),
                    (W::WRITE_ADMISSION_BASE, 2),
                    (W::WRITE_ADMISSION_ENTRY, 1),
                    (W::WRITE_ADMISSION_BYTE, 1),
                    (W::READ_KEY, 1),
                    (W::WRITE_RECORD_CREATE, 2),
                    (W::WRITE_RECORD_PATCH, 2),
                    (W::WRITE_RECORD_DELETE, 2),
                    (W::READ_CELL, 2),
                    (W::READ_TERM, 2),
                    (W::WRITE_CELL_CREATE, 5),
                    (W::WRITE_CELL_UPDATE, 6),
                    (W::WRITE_CELL_DELETE, 4),
                    (W::WRITE_CELL_TRIE_UPDATE, 1),
                    (W::WRITE_CELL_BYTE, 1),
                    (W::WRITE_INDEX_JOIN, 3),
                    (W::WRITE_INDEX_LEAVE, 2),
                    (W::WRITE_INDEX_TRIE_UPDATE, 1),
                    (W::WRITE_INDEX_TERM_CREATE, 7),
                    (W::WRITE_INDEX_BYTE, 1),
                ],
            )
            .unwrap(),
        ),
        depths: ModeledDepths {
            cell_trie: 4,
            index_trie: 4,
        },
        cell_limits: CellLimits {
            max_cell_name_len: 32,
            max_str_len: 64,
            max_bytes_len: 128,
        },
        record_limits: RecordLimits {
            max_cells: 100,
            max_indexed_cells: 100,
        },
    }
}

fn entry(name: &[u8], value: CellValue, kind: CellKind) -> CreateEntry {
    CreateEntry {
        name: CellNameRef::raw(name).into(),
        value,
        kind,
    }
}

fn entries() -> Vec<CreateEntry> {
    vec![
        entry(b"age", CellValue::from_u32(7), CellKind::Field),
        entry(b"color", CellValue::from_str("red"), CellKind::Attribute),
    ]
}

fn patch(name: &[u8], change: PatchChange) -> Vec<PatchEntry> {
    vec![PatchEntry {
        name: CellNameRef::raw(name).into(),
        change,
    }]
}

fn snapshot<S: Store>(
    branches: &Branches<S, Keccak256Hasher>,
    branch: BranchId,
) -> Vec<(CellKey, CellValue)> {
    branches
        .read(branch, |r| {
            r.scan_prefix(&[])?.collect::<golemdb_branch::Result<_>>()
        })
        .unwrap()
}

#[test]
fn real_create_matches_the_worked_example_and_keeps_system_charges_out_of_effects() {
    let (_, branches, _) = crud_tests::setup();
    let snapshot = pricing().provider.snapshot(0).unwrap();
    let schedule = &snapshot.model.schedule;
    let records = Records::new(branches.clone(), pricing());
    let branch = branches.begin().unwrap();
    let result = records.create(branch, KEY, entries(), Budget::Limited(320));
    assert_eq!(result.result.unwrap(), KEY);
    assert_eq!(result.accounting.cost, 320);
    assert_eq!(schedule.price(&result.accounting.ledger).unwrap(), 320);
    // The user cells, then #meta, #key, #is_live and the binding.
    assert_eq!(result.accounting.ledger.count("write.cell.create"), 6);
    assert_eq!(result.accounting.ledger.count("write.cell_byte"), 191);
    assert_eq!(result.accounting.ledger.count("read.cell"), 0);
    // `color`, then `#is_live`: its term, new in an empty index.
    assert_eq!(result.accounting.ledger.count("read.term"), 2);
    assert_eq!(result.accounting.ledger.count("write.index.join"), 2);
    assert_eq!(result.accounting.ledger.count("write.index_term_create"), 2);
    assert_eq!(result.effects.cells_created, 2);
    assert_eq!(result.effects.cell_bytes_written, 33);
    assert_eq!(result.effects.index_joins, 1);
    let record = records
        .get(ReadTarget::Branch(branch), KEY, None, Budget::Unlimited)
        .result
        .unwrap();
    assert_eq!(record.meta().unwrap().cells, 2);
    branches.commit(branch).unwrap();
}

#[test]
fn every_create_checkpoint_rejects_without_writes_or_id_consumption() {
    for (budget, spent, required) in [
        (0, 0, None),
        (1, 0, None),
        (2, 2, None),
        (3, 3, None),
        (9, 3, None),
        (10, 10, None),
        (11, 11, None),
        (18, 11, None),
        (19, 19, None),
        (21, 19, None),
        (22, 22, None),
        (23, 22, None),
        // The `#is_live` term read.
        (24, 24, None),
        (25, 24, None),
        (26, 26, Some(320)),
        (319, 26, Some(320)),
    ] {
        let (_, branches, _) = crud_tests::setup();
        let records = Records::new(branches.clone(), pricing());
        let branch = branches.begin().unwrap();
        let before = snapshot(&branches, branch);
        let version = branches.branch_info(branch).unwrap().version;
        let outcome = records.create(branch, KEY, entries(), Budget::Limited(budget));
        let Err(RecordError::Metering(failure)) = outcome.result else {
            panic!("budget {budget}")
        };
        assert_eq!(failure.reason, FailureReason::BudgetExceeded);
        assert_eq!(failure.required, required, "budget {budget}");
        assert_eq!(outcome.accounting, failure.accounting);
        assert_eq!(outcome.accounting.cost, spent, "budget {budget}");
        assert_eq!(outcome.effects, Effects::default());
        assert_eq!(outcome.accounting.ledger.count("write.cell.create"), 0);
        assert_eq!(snapshot(&branches, branch), before);
        assert_eq!(branches.branch_info(branch).unwrap().version, version);
        records
            .create(branch, KEY, entries(), Budget::Unlimited)
            .result
            .unwrap();
        let next = branches
            .read(branch, |r| {
                r.get(&CellKey::new(system::ALLOC.id, reserved::NEXT_RECORD_ID))
            })
            .unwrap()
            .unwrap();
        assert_eq!(next.as_u64(), Some(65));
    }
}

#[test]
fn rejected_admission_pays_only_the_reached_checks_in_input_order() {
    let (_, branches, _) = crud_tests::setup();
    let records = Records::new(branches.clone(), pricing());
    let branch = branches.begin().unwrap();
    let bad_name = entry(b"!bad", CellValue::from_bool(true), CellKind::Field);
    let outcome = records.create(branch, KEY, vec![bad_name], Budget::Unlimited);
    assert!(matches!(
        outcome.result,
        Err(RecordError::InvalidInput { .. })
    ));
    assert_eq!(outcome.accounting.cost, 8); // base 2 + entry 1 + bytes 5
    assert_eq!(outcome.accounting.ledger.count("read.key"), 0);
    let overlong = entry(&[b'a'; 33], CellValue::from_bool(true), CellKind::Field);
    let outcome = records.create(branch, KEY, vec![overlong], Budget::Unlimited);
    assert_eq!(outcome.accounting.cost, 3);
    assert_eq!(outcome.accounting.ledger.count("write.admission.byte"), 0);
    let reserved = RecordKey(system::PARAMS.key);
    let outcome = records.create(branch, reserved, entries(), Budget::Unlimited);
    assert!(matches!(outcome.result, Err(RecordError::Reserved)));
    assert_eq!(outcome.accounting.cost, 2);
    let duplicate = entry(b"age", CellValue::from_u32(8), CellKind::Field);
    let outcome = records.create(
        branch,
        KEY,
        vec![entries().remove(0), duplicate],
        Budget::Unlimited,
    );
    assert!(matches!(
        outcome.result,
        Err(RecordError::InvalidInput { .. })
    ));
    assert_eq!(outcome.accounting.cost, 18); // base 2 + twice (entry 1 + bytes 7)
    assert_eq!(outcome.accounting.ledger.count("read.key"), 0);
}

#[test]
fn patch_entry_count_can_exceed_record_caps_without_growing_the_record() {
    let (_, branches, _) = crud_tests::setup();
    let records = Records::new(branches.clone(), pricing());
    let branch = branches.begin().unwrap();
    records
        .create(branch, KEY, vec![], Budget::Unlimited)
        .result
        .unwrap();
    let version = branches.branch_info(branch).unwrap().version;
    // Exceed the former request cap; absent removals leave the empty record intact.
    let entries = (0..65_537)
        .map(|i| PatchEntry {
            name: CellNameRef::raw(format!("missing{i}").as_bytes()).into(),
            change: PatchChange::Remove,
        })
        .collect();
    let result = records.patch(branch, KEY, entries, Budget::Unlimited);
    result.result.unwrap();
    assert_eq!(
        result.accounting.ledger.count("write.admission.entry"),
        65_537
    );
    assert_eq!(result.accounting.ledger.count("read.cell"), 65_539);
    assert_eq!(result.effects, Effects::default());
    assert_eq!(branches.branch_info(branch).unwrap().version, version);
}

#[test]
fn admission_uses_configured_cell_lengths_without_a_total_request_byte_cap() {
    let (_, branches, _) = crud_tests::setup();
    let mut p = pricing();
    let payload_len = 16 * 1024 * 1024;
    p.cell_limits.max_bytes_len = payload_len;
    let records = Records::new(branches.clone(), p);
    let branch = branches.begin().unwrap();
    // The payload fits the configured limit; its name exceeds the former total cap.
    let big = entry(
        b"a",
        CellValue::from_bytes(&vec![0; payload_len as usize]),
        CellKind::Field,
    );
    let result = records.create(branch, KEY, vec![big], Budget::Unlimited);
    result.result.unwrap();
    assert_eq!(
        result.accounting.ledger.count("write.admission.byte"),
        u64::from(payload_len) + 1
    );
    assert_eq!(result.effects.cells_created, 1);
}

#[test]
fn patch_prices_current_branch_values_and_skips_unchanged_mutations() {
    let (_, branches, _) = crud_tests::setup();
    let records = Records::new(branches.clone(), pricing());
    let branch = branches.begin().unwrap();
    records
        .create(branch, KEY, entries(), Budget::Unlimited)
        .result
        .unwrap();
    let version = branches.branch_info(branch).unwrap().version;
    let noop = records.patch(
        branch,
        KEY,
        patch(b"color", PatchChange::Set(CellValue::from_str("red"))),
        Budget::Unlimited,
    );
    noop.result.unwrap();
    assert_eq!(noop.accounting.cost, 20); // admission 11 + base 3 + meta/key/cell reads 6
    assert_eq!(noop.accounting.ledger.count("read.cell"), 3);
    assert_eq!(noop.accounting.ledger.count("read.term"), 0);
    assert_eq!(noop.effects, Effects::default());
    assert_eq!(branches.branch_info(branch).unwrap().version, version);
    let changed = records.patch(
        branch,
        KEY,
        patch(b"color", PatchChange::Set(CellValue::from_str("tan"))),
        Budget::Unlimited,
    );
    changed.result.unwrap();
    assert_eq!(changed.accounting.ledger.count("read.term"), 2);
    assert_eq!(changed.accounting.ledger.count("write.cell.update"), 1); // equal-size #meta stays unchanged
    assert_eq!(changed.accounting.ledger.count("write.index.leave"), 1);
    assert_eq!(changed.accounting.ledger.count("write.index.join"), 1);
    assert_eq!(changed.effects.cells_updated, 1);
    let miss = records.patch(
        branch,
        KEY,
        patch(b"missing", PatchChange::Set(CellValue::from_bool(true))),
        Budget::Unlimited,
    );
    assert!(matches!(miss.result, Err(RecordError::CellNotFound { .. })));
    assert_eq!(miss.accounting.ledger.count("write.cell.update"), 0);
    assert_eq!(miss.effects, Effects::default());
}

#[test]
fn caps_fail_without_charging_prospective_mutations() {
    let (_, branches, _) = crud_tests::setup();
    let mut p = pricing();
    p.record_limits.max_cells = 1;
    let records = Records::new(branches.clone(), p);
    let branch = branches.begin().unwrap();
    let before = snapshot(&branches, branch);
    let result = records.create(branch, KEY, entries(), Budget::Unlimited);
    assert!(matches!(
        result.result,
        Err(RecordError::InvalidInput { .. })
    ));
    assert_eq!(result.accounting.cost, 24);
    assert_eq!(result.accounting.ledger.count("write.cell.create"), 0);
    assert_eq!(snapshot(&branches, branch), before);
}

#[test]
fn term_creation_uses_the_origin_even_after_an_earlier_branch_join() {
    let (_, branches, _) = crud_tests::setup();
    let records = Records::new(branches.clone(), pricing());
    let branch = branches.begin().unwrap();
    for key in [KEY, OTHER] {
        let outcome = records.create(branch, key, entries(), Budget::Unlimited);
        outcome.result.unwrap();
        // `color` and `#is_live`, both new at the origin.
        assert_eq!(
            outcome.accounting.ledger.count("write.index_term_create"),
            2
        );
    }
    branches.commit(branch).unwrap();
    let branch = branches.begin().unwrap();
    let outcome = records.create(branch, RecordKey([0x44; 32]), entries(), Budget::Unlimited);
    outcome.result.unwrap();
    assert_eq!(
        outcome.accounting.ledger.count("write.index_term_create"),
        0
    );
    assert_eq!(outcome.accounting.cost, 306);
}

#[test]
fn invalid_and_sealed_handles_have_no_accounting() {
    let (_, branches, _) = crud_tests::setup();
    let records = Records::new(branches.clone(), pricing());
    let branch = branches.begin().unwrap();
    branches.seal(branch).unwrap();
    let result = records.create(branch, KEY, entries(), Budget::Unlimited);
    assert!(result.result.is_err());
    assert_eq!(result.priced_at, None);
    assert_eq!(result.accounting.cost, 0);
    assert!(result.accounting.ledger.is_empty());
    branches.discard(branch).unwrap();
    let result = records.delete(branch, KEY, Budget::Unlimited);
    assert_eq!(result.priced_at, None);
    assert!(result.accounting.ledger.is_empty());
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Access {
    Get(Table, Vec<u8>),
    Inspect(Table, Vec<u8>),
    Cursor(Table, Vec<u8>),
    Next(Table),
}

struct ObservedStore {
    inner: MemoryStore,
    accesses: Arc<Mutex<Vec<Access>>>,
}
struct ObservedRead<R> {
    inner: R,
    accesses: Arc<Mutex<Vec<Access>>>,
}
struct ObservedCursor<C> {
    inner: C,
    table: Table,
    accesses: Arc<Mutex<Vec<Access>>>,
}
impl Store for ObservedStore {
    type Read<'a> = ObservedRead<<MemoryStore as Store>::Read<'a>>;
    type Write<'a> = <MemoryStore as Store>::Write<'a>;
    fn begin_read(&self) -> golemdb_storage::Result<Self::Read<'_>> {
        Ok(ObservedRead {
            inner: self.inner.begin_read()?,
            accesses: self.accesses.clone(),
        })
    }
    fn begin_write(&self) -> golemdb_storage::Result<Self::Write<'_>> {
        self.inner.begin_write()
    }
}
impl<R: ReadTransaction> ReadTransaction for ObservedRead<R> {
    type Cursor<'a>
        = ObservedCursor<R::Cursor<'a>>
    where
        Self: 'a;
    fn get(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Option<Vec<u8>>> {
        self.accesses
            .lock()
            .unwrap()
            .push(Access::Get(table, key.to_vec()));
        self.inner.get(table, key)
    }
    fn cursor(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Self::Cursor<'_>> {
        self.accesses
            .lock()
            .unwrap()
            .push(Access::Cursor(table, key.to_vec()));
        Ok(ObservedCursor {
            inner: self.inner.cursor(table, key)?,
            table,
            accesses: self.accesses.clone(),
        })
    }

    fn with_value<Output>(
        &self,
        table: golemdb_storage::Table,
        key: &[u8],
        inspect: impl FnOnce(Option<&[u8]>) -> Output,
    ) -> golemdb_storage::Result<Output> {
        self.accesses
            .lock()
            .unwrap()
            .push(Access::Inspect(table, key.to_vec()));
        self.inner.with_value(table, key, inspect)
    }
}
impl<C: ReadCursor> ReadCursor for ObservedCursor<C> {
    fn next(&mut self) -> golemdb_storage::Result<Option<Entry>> {
        self.accesses.lock().unwrap().push(Access::Next(self.table));
        self.inner.next()
    }
    fn prev(&mut self) -> golemdb_storage::Result<Option<Entry>> {
        self.inner.prev()
    }

    fn with_next<Output>(
        &mut self,
        inspect: impl FnOnce(Option<(&[u8], &[u8])>) -> Output,
    ) -> golemdb_storage::Result<Output> {
        self.accesses.lock().unwrap().push(Access::Next(self.table));
        self.inner.with_next(inspect)
    }
}

#[test]
fn admission_and_unfunded_reads_do_not_access_record_or_index_state() {
    for budget in [0, 19, 21, 22, 23, 24, 25, 26, 319, 320] {
        let (store, _, _) = crud_tests::setup();
        let accesses = Arc::new(Mutex::new(Vec::new()));
        let branches = Branches::new(
            ObservedStore {
                inner: store,
                accesses: accesses.clone(),
            },
            Keccak256Hasher,
            None,
            None,
        )
        .unwrap();
        let records = Records::new(branches.clone(), pricing());
        let branch = branches.begin().unwrap();
        accesses.lock().unwrap().clear();
        let result = records.create(branch, KEY, entries(), Budget::Limited(budget));
        assert_eq!(result.result.is_ok(), budget == 320);
        let calls = accesses.lock().unwrap();
        let cell_gets: Vec<_> = calls
            .iter()
            .filter_map(|call| match call {
                Access::Get(table, key) | Access::Inspect(table, key)
                    if *table == golemdb_cells::tables::CELL =>
                {
                    Some(key.clone())
                }
                _ => None,
            })
            .collect();
        let expected = if budget >= 22 {
            vec![
                crate::state::binding(KEY).encode(),
                crate::state::allocator_key().encode(),
            ]
        } else {
            vec![]
        };
        assert_eq!(cell_gets, expected, "budget {budget}");
        let index_seeks = calls
            .iter()
            .filter(|call| matches!(call, Access::Cursor(Table("Index"), _)))
            .count();
        // `color`'s term, then `#is_live`'s.
        let expected = usize::from(budget >= 24) + usize::from(budget >= 26);
        assert_eq!(index_seeks, expected, "budget {budget}");
        assert!(
            !calls
                .iter()
                .any(|call| matches!(call, Access::Get(Table("Index" | "Log"), _)))
        );
        // Success and final refusal perform exactly the same planning reads;
        // application itself adds no physical reads.
    }
}

#[test]
fn patch_cutoffs_stop_at_metadata_identity_and_user_cell_boundaries() {
    for (budget, expected_names) in [
        (14, vec![]),
        (16, vec!["#meta"]),
        (18, vec!["#meta", "#key"]),
        (44, vec!["#meta", "#key", "age"]),
        (45, vec!["#meta", "#key", "age"]),
    ] {
        let (store, base_branches, base_records) = crud_tests::setup();
        let base = base_branches.begin().unwrap();
        base_records
            .create(base, KEY, entries(), Budget::Unlimited)
            .result
            .unwrap();
        base_branches.commit(base).unwrap();
        let accesses = Arc::new(Mutex::new(Vec::new()));
        let branches = Branches::new(
            ObservedStore {
                inner: store,
                accesses: accesses.clone(),
            },
            Keccak256Hasher,
            None,
            None,
        )
        .unwrap();
        let records = Records::new(branches.clone(), pricing());
        let branch = branches.begin().unwrap();
        let before = snapshot(&branches, branch);
        accesses.lock().unwrap().clear();
        let outcome = records.patch(
            branch,
            KEY,
            patch(b"age", PatchChange::Set(CellValue::from_u32(8))),
            Budget::Limited(budget),
        );
        let user_reads: Vec<_> = accesses
            .lock()
            .unwrap()
            .iter()
            .filter_map(|call| match call {
                Access::Get(table, key) | Access::Inspect(table, key)
                    if *table == golemdb_cells::tables::CELL
                        && key.starts_with(&64u64.to_be_bytes()) =>
                {
                    Some(String::from_utf8(key[8..].to_vec()).unwrap())
                }
                _ => None,
            })
            .collect();
        assert_eq!(user_reads, expected_names, "budget {budget}");
        if budget == 45 {
            outcome.result.unwrap();
            assert_eq!(outcome.accounting.cost, 45);
        } else {
            let Err(RecordError::Metering(failure)) = outcome.result else {
                panic!("budget {budget}")
            };
            assert_eq!(failure.required, if budget == 44 { Some(45) } else { None });
            assert_eq!(outcome.effects, Effects::default());
            assert_eq!(snapshot(&branches, branch), before);
            assert_eq!(branches.branch_info(branch).unwrap().version, 0);
        }
    }
}

#[test]
fn delete_counts_each_live_cell_once_and_charges_no_deleted_bytes() {
    for committed in [false, true] {
        for (budget, spent, required) in [
            (6, 5, None),
            (8, 7, None),
            (10, 9, None),
            (12, 11, None),
            (14, 13, None),
            (16, 15, None),
            (18, 17, None),
            (19, 19, Some(79)),
            (78, 19, Some(79)),
            (79, 79, None),
        ] {
            let (_, branches, _) = crud_tests::setup();
            let records = Records::new(branches.clone(), pricing());
            let mut branch = branches.begin().unwrap();
            records
                .create(branch, KEY, entries(), Budget::Unlimited)
                .result
                .unwrap();
            if committed {
                branches.commit(branch).unwrap();
                branch = branches.begin().unwrap();
            }
            branches.checkpoint(branch).unwrap();
            let before = snapshot(&branches, branch);
            let info = branches.branch_info(branch).unwrap();
            let outcome = records.delete(branch, KEY, Budget::Limited(budget));
            assert_eq!(outcome.accounting.cost, spent, "{committed}, {budget}");
            assert_eq!(outcome.accounting.ledger.count("write.cell_byte"), 0);
            assert_eq!(outcome.accounting.ledger.count("write.index_byte"), 0);
            if budget == 79 {
                outcome.result.unwrap();
                assert_eq!(outcome.accounting.ledger.count("read.cell"), 5); // #meta, #key, #is_live, two user cells
                assert_eq!(outcome.accounting.ledger.count("read.term"), 2); // `color`, `#is_live`
                assert_eq!(outcome.accounting.ledger.count("write.index.leave"), 2);
                assert_eq!(outcome.accounting.ledger.count("write.cell.delete"), 6);
                assert_eq!(outcome.effects.cells_deleted, 2);
                assert!(matches!(
                    records
                        .get(ReadTarget::Branch(branch), KEY, None, Budget::Unlimited)
                        .result,
                    Err(RecordError::NotFound)
                ));
                branches.rollback(branch).unwrap();
                assert_eq!(snapshot(&branches, branch), before);
                // The restored scan index must support another priced delete.
                records
                    .delete(branch, KEY, Budget::Limited(79))
                    .result
                    .unwrap();
                branches.commit(branch).unwrap();
            } else {
                let Err(RecordError::Metering(failure)) = outcome.result else {
                    panic!("budget {budget}")
                };
                assert_eq!(failure.required, required);
                assert_eq!(outcome.effects, Effects::default());
                assert_eq!(outcome.accounting.ledger.count("write.cell.delete"), 0);
                assert_eq!(snapshot(&branches, branch), before);
                assert_eq!(branches.branch_info(branch).unwrap(), info);
            }
        }
    }
}

#[test]
fn deletion_skips_a_long_tombstone_run_without_extra_charges_or_unfunded_steps() {
    for budget in [12, 13, 61] {
        let (store, base_branches, base_records) = crud_tests::setup();
        let base = base_branches.begin().unwrap();
        let many = (0..100)
            .map(|n| {
                entry(
                    format!("a{n:04}").as_bytes(),
                    CellValue::from_u32(n),
                    CellKind::Field,
                )
            })
            .collect();
        base_records
            .create(base, KEY, many, Budget::Unlimited)
            .result
            .unwrap();
        base_branches.commit(base).unwrap();
        let accesses = Arc::new(Mutex::new(Vec::new()));
        let branches = Branches::new(
            ObservedStore {
                inner: store,
                accesses: accesses.clone(),
            },
            Keccak256Hasher,
            None,
            None,
        )
        .unwrap();
        let records = Records::new(branches.clone(), pricing());
        let branch = branches.begin().unwrap();
        let removals = (0..99)
            .map(|n| patch(format!("a{n:04}").as_bytes(), PatchChange::Remove).remove(0))
            .collect();
        records
            .patch(branch, KEY, removals, Budget::Unlimited)
            .result
            .unwrap();
        accesses.lock().unwrap().clear();
        let result = records.delete(branch, KEY, Budget::Limited(budget));
        // User-cell scan steps; the `#is_live` term lookup steps the Index.
        let steps = accesses
            .lock()
            .unwrap()
            .iter()
            .filter(
                |call| matches!(call, Access::Next(table) if *table == golemdb_cells::tables::CELL),
            )
            .count();
        if budget == 12 {
            assert_eq!(steps, 0); // no user-cell checkpoint was funded
            assert_eq!(result.accounting.cost, 11);
        } else {
            assert!(
                steps <= 5,
                "{steps} physical steps for one remaining user cell"
            );
            assert_eq!(result.accounting.ledger.count("read.cell"), 4);
            assert_eq!(result.accounting.cost, if budget == 61 { 61 } else { 13 });
        }
        assert_eq!(result.result.is_ok(), budget == 61);
    }
}

#[test]
fn empty_records_missing_records_and_zero_weights_have_defined_charges() {
    let (_, branches, _) = crud_tests::setup();
    let records = Records::new(branches.clone(), pricing());
    let branch = branches.begin().unwrap();
    let missing = records.delete(branch, KEY, Budget::Unlimited);
    assert!(matches!(missing.result, Err(RecordError::NotFound)));
    assert_eq!(missing.accounting.cost, 5);
    let empty = records.create(branch, KEY, vec![], Budget::Unlimited);
    empty.result.unwrap();
    // 5 + 4*9 + 158 system bytes, and `#is_live`'s term: read 2, join 3 + 4 + 11 bytes + created 7.
    assert_eq!(empty.accounting.cost, 226);
    let duplicate = records.create(branch, KEY, vec![], Budget::Unlimited);
    assert!(matches!(duplicate.result, Err(RecordError::AlreadyExists)));
    assert_eq!(duplicate.accounting.cost, 5);
    // 5 + 3 system cell reads + `#is_live`'s term read 2 + 4*8 deletes + `#is_live`'s leave 2 + 4.
    let deleted = records.delete(branch, KEY, Budget::Limited(51));
    deleted.result.unwrap();
    assert_eq!(deleted.accounting.cost, 51);
    assert_eq!(deleted.effects, Effects::default());

    let mut p = pricing();
    p.provider = crud_tests::pricing_provider(Schedule::zero_write());
    let records = Records::new(branches.clone(), p);
    let created = records.create(branch, KEY, entries(), Budget::Limited(0));
    created.result.unwrap();
    assert_eq!(created.accounting.cost, 0);
    assert_eq!(created.accounting.ledger.count("write.cell.create"), 6);
    records
        .delete(branch, KEY, Budget::Limited(0))
        .result
        .unwrap();
}

#[test]
fn get_stops_before_unpaid_storage_work_and_skips_user_tombstone_runs() {
    let (store, _, _) = crud_tests::setup();
    let accesses = Arc::new(Mutex::new(Vec::new()));
    let branches = Branches::new(
        ObservedStore {
            inner: store,
            accesses: accesses.clone(),
        },
        Keccak256Hasher,
        None,
        None,
    )
    .unwrap();
    let setup = Records::new(branches.clone(), crud_tests::zero_pricing());
    let b = branches.begin().unwrap();
    setup
        .create(
            b,
            KEY,
            (0..40)
                .map(|i| {
                    entry(
                        format!("x{i:02}").as_bytes(),
                        CellValue::from_u32(i),
                        CellKind::Field,
                    )
                })
                .collect(),
            Budget::Unlimited,
        )
        .result
        .unwrap();
    branches.commit(b).unwrap();
    let b = branches.begin().unwrap();
    setup
        .patch(
            b,
            KEY,
            (0..39)
                .map(|i| PatchEntry {
                    name: CellNameRef::raw(format!("x{i:02}").as_bytes()).into(),
                    change: PatchChange::Remove,
                })
                .collect(),
            Budget::Unlimited,
        )
        .result
        .unwrap();
    let mut config = crud_tests::zero_pricing();
    let mut weights = golemdb_metering::PricingConfig::zero().weights;
    for name in ["read.key", "read.cell", "read.cell_scan", "read.byte"] {
        weights.insert(name.into(), 1);
    }
    config.provider = crud_tests::pricing_provider(
        Schedule::new(
            WRITE_CODE_VERSION,
            weights
                .into_iter()
                .map(|(name, price)| (name.into(), price)),
        )
        .unwrap(),
    );
    let records = Records::new(branches.clone(), config);
    // The surviving x39 is committed; projections must use borrowed access.
    let projection = [CellNameRef::raw(b"x39").into()];
    for (budget, inspected) in [(1, false), (2, true)] {
        accesses.lock().unwrap().clear();
        let call = records.get(
            ReadTarget::Branch(b),
            KEY,
            Some(&projection),
            Budget::Limited(budget),
        );
        assert!(matches!(call.result, Err(RecordError::Metering(_))));
        assert_eq!(call.accounting.cost, budget);
        let access = accesses.lock().unwrap();
        let cell = CellKey::new(64, CellNameRef::raw(b"x39")).encode();
        assert_eq!(
            access.contains(&Access::Inspect(golemdb_cells::tables::CELL, cell.clone())),
            inspected
        );
        assert!(!access.contains(&Access::Get(golemdb_cells::tables::CELL, cell)));
        assert_eq!(call.accounting.ledger.count("read.byte"), 0);
    }
    accesses.lock().unwrap().clear();
    let refused = records.get(ReadTarget::Branch(b), KEY, None, Budget::Limited(3));
    assert!(matches!(refused.result, Err(RecordError::Metering(_))));
    assert!(
        !accesses
            .lock()
            .unwrap()
            .iter()
            .any(|a| matches!(a, Access::Cursor(_, _)))
    );
    accesses.lock().unwrap().clear();
    let full = records.get(ReadTarget::Branch(b), KEY, None, Budget::Unlimited);
    // x39, #key, #meta and #is_live.
    assert_eq!(full.result.unwrap().cells.len(), 4);
    // #key and #meta: #is_live is returned unread.
    assert_eq!(full.accounting.ledger.count("read.cell"), 2);
    assert_eq!(full.accounting.ledger.count("read.cell_scan"), 1);
    assert!(
        accesses
            .lock()
            .unwrap()
            .iter()
            .filter(|a| matches!(a, Access::Next(_)))
            .count()
            <= 2
    );
}

/// Committed deletions leave graves and re-creations continue their
/// chains, yet every charge equals that of a store that never deleted: the
/// same final state, built in one commit, prices the same probes the same.
#[test]
fn committed_deletions_and_recreations_leave_charges_unchanged() {
    fn cells(names: &[&str]) -> Vec<CreateEntry> {
        let value = |name: &str| CellValue::from_str(name);
        names
            .iter()
            .map(|n| entry(n.as_bytes(), value(n), CellKind::Attribute))
            .collect()
    }
    fn write(name: &str, text: &str) -> PatchEntry {
        let value = CellValue::from_str(text);
        patch(
            name.as_bytes(),
            PatchChange::Write {
                value,
                kind: CellKind::Attribute,
            },
        )
        .remove(0)
    }
    fn remove(name: &str) -> PatchEntry {
        patch(name.as_bytes(), PatchChange::Remove).remove(0)
    }
    fn charges(stepwise: bool) -> Vec<(golemdb_metering::Accounting, Effects, bool)> {
        let (_, branches, setup) = crud_tests::setup();
        let mut branch = branches.begin().unwrap();
        let step = |branch: &mut BranchId| {
            if stepwise {
                branches.commit(*branch).unwrap();
                *branch = branches.begin().unwrap();
            }
        };
        fn ok<T>(outcome: crate::Outcome<T, RecordError>) {
            outcome.result.unwrap();
        }
        ok(setup.create(
            branch,
            KEY,
            cells(&["a", "b", "c", "d", "e"]),
            Budget::Unlimited,
        ));
        ok(setup.create(branch, OTHER, cells(&["x"]), Budget::Unlimited));
        step(&mut branch);
        ok(setup.patch(
            branch,
            KEY,
            vec![remove("a"), remove("c"), remove("e")],
            Budget::Unlimited,
        ));
        ok(setup.delete(branch, OTHER, Budget::Unlimited));
        step(&mut branch);
        ok(setup.patch(
            branch,
            KEY,
            vec![write("c", "again"), remove("d")],
            Budget::Unlimited,
        ));
        branches.commit(branch).unwrap();

        let records = Records::new(branches.clone(), pricing());
        let b = branches.begin().unwrap();
        fn summary<T>(
            o: crate::Outcome<T, RecordError>,
        ) -> (golemdb_metering::Accounting, Effects, bool) {
            (o.accounting, o.effects, o.result.is_ok())
        }
        let names: [golemdb_cells::CellName; 5] =
            ["a", "b", "c", "d", "e"].map(|n| CellNameRef::raw(n.as_bytes()).into());
        let edits = vec![
            write("a", "back"),
            write("e", "back"),
            remove("b"),
            write("c", "third"),
        ];
        vec![
            summary(records.get(ReadTarget::Head, KEY, None, Budget::Unlimited)),
            summary(records.get(
                ReadTarget::Branch(b),
                KEY,
                Some(&names[..]),
                Budget::Unlimited,
            )),
            summary(records.get(ReadTarget::Head, OTHER, None, Budget::Unlimited)),
            summary(records.patch(b, KEY, edits, Budget::Unlimited)),
            summary(records.get(ReadTarget::Branch(b), KEY, None, Budget::Unlimited)),
            summary(records.create(b, OTHER, cells(&["x", "y"]), Budget::Unlimited)),
            summary(records.delete(b, KEY, Budget::Unlimited)),
        ]
    }
    let fresh = charges(false);
    assert_eq!(
        fresh.iter().filter(|(_, _, ok)| *ok).count(),
        6,
        "{fresh:?}"
    );
    assert_eq!(charges(true), fresh);
}

/// The accesses an observed store records.
type Accesses = Arc<Mutex<Vec<Access>>>;

/// Records over an observed store, priced by [`pricing`].
fn observed_records() -> (
    Branches<ObservedStore, Keccak256Hasher>,
    Records<ObservedStore, Keccak256Hasher>,
    Accesses,
) {
    let (store, _, _) = crud_tests::setup();
    let accesses = Arc::new(Mutex::new(Vec::new()));
    let branches = Branches::new(
        ObservedStore {
            inner: store,
            accesses: accesses.clone(),
        },
        Keccak256Hasher,
        None,
        None,
    )
    .unwrap();
    let records = Records::new(branches.clone(), pricing());
    (branches, records, accesses)
}

/// `Cell` cursor steps and point reads since the accesses were last cleared.
fn cell_work(accesses: &Accesses) -> (usize, usize) {
    let accesses = accesses.lock().unwrap();
    let cell = golemdb_cells::tables::CELL;
    let steps = accesses
        .iter()
        .filter(|a| matches!(a, Access::Next(t) if *t == cell))
        .count();
    let points = (accesses.iter())
        .filter(|a| matches!(a, Access::Get(t, _) | Access::Inspect(t, _) if *t == cell))
        .count();
    (steps, points)
}

fn other_key(i: u32) -> RecordKey {
    let mut k = [7u8; 32];
    k[..4].copy_from_slice(&i.to_be_bytes());
    RecordKey(k)
}

/// Removing a record's last cell while the records after it are deleted
/// (their cells graves) reads as many rows as with nothing after it.
#[test]
fn remove_before_deleted_records_is_bounded() {
    const K: u32 = 300;
    let (branches, records, accesses) = observed_records();
    let b = branches.begin().unwrap();
    let zz = vec![entry(b"zz", CellValue::from_u32(1), CellKind::Field)];
    records
        .create(b, KEY, zz, Budget::Unlimited)
        .result
        .unwrap();
    for i in 0..K {
        records
            .create(b, other_key(i), entries(), Budget::Unlimited)
            .result
            .unwrap();
    }
    branches.commit(b).unwrap();
    let b = branches.begin().unwrap();
    for i in 0..K {
        records
            .delete(b, other_key(i), Budget::Unlimited)
            .result
            .unwrap();
    }
    branches.commit(b).unwrap();
    let b = branches.begin().unwrap();
    accesses.lock().unwrap().clear();
    let out = records.patch(b, KEY, patch(b"zz", PatchChange::Remove), Budget::Unlimited);
    out.result.unwrap();
    let (steps, _) = cell_work(&accesses);
    assert!(steps <= 2, "patch remove stepped over {steps} Cell rows");
}

/// A full get of a record that had many cells removed reads only its live
/// cells: removed cells leave `Cell`.
#[test]
fn full_get_over_removed_cells_is_bounded() {
    const K: usize = 300;
    let (branches, records, accesses) = observed_records();
    let b = branches.begin().unwrap();
    records
        .create(b, KEY, entries(), Budget::Unlimited)
        .result
        .unwrap();
    branches.commit(b).unwrap();
    let names: Vec<Vec<u8>> = (0..K).map(|i| format!("a{i:04}").into_bytes()).collect();
    for chunk in names.chunks(50) {
        let b = branches.begin().unwrap();
        for n in chunk {
            let w = PatchChange::Write {
                value: CellValue::from_u32(1),
                kind: CellKind::Field,
            };
            records
                .patch(b, KEY, patch(n, w), Budget::Unlimited)
                .result
                .unwrap();
        }
        branches.commit(b).unwrap();
        let b = branches.begin().unwrap();
        for n in chunk {
            records
                .patch(b, KEY, patch(n, PatchChange::Remove), Budget::Unlimited)
                .result
                .unwrap();
        }
        branches.commit(b).unwrap();
    }
    accesses.lock().unwrap().clear();
    let record = records
        .get(ReadTarget::Head, KEY, None, Budget::Unlimited)
        .result
        .unwrap();
    assert_eq!(record.cells.len(), 5);
    let (steps, _) = cell_work(&accesses);
    assert!(steps <= 3, "full get stepped over {steps} Cell rows");
}

/// Each metered path's charges and `Cell` work, over a store holding just
/// `KEY` or, `polluted`, also deleted records before and after it (their
/// cells graves) and cells removed from `KEY`.
fn metered_paths(
    polluted: bool,
) -> Vec<(&'static str, golemdb_metering::Accounting, (usize, usize))> {
    const N: u32 = 40;
    let (branches, records, accesses) = observed_records();
    fn ok<T>(outcome: crate::Outcome<T, RecordError>) {
        outcome.result.unwrap();
    }
    let b = branches.begin().unwrap();
    let others = |range: std::ops::Range<u32>| range.map(other_key);
    for other in others(0..if polluted { N } else { 0 }) {
        ok(records.create(b, other, entries(), Budget::Unlimited));
    }
    let mut cells = entries();
    cells.push(entry(b"zz", CellValue::from_u32(1), CellKind::Field));
    ok(records.create(b, KEY, cells, Budget::Unlimited));
    for other in others(if polluted { N..2 * N } else { 0..0 }) {
        ok(records.create(b, other, entries(), Budget::Unlimited));
    }
    branches.commit(b).unwrap();
    if polluted {
        let removed: Vec<Vec<u8>> = (0..N).map(|i| format!("r{i:02}").into_bytes()).collect();
        let b = branches.begin().unwrap();
        for name in &removed {
            let write = PatchChange::Write {
                value: CellValue::from_u32(2),
                kind: CellKind::Attribute,
            };
            ok(records.patch(b, KEY, patch(name, write), Budget::Unlimited));
        }
        branches.commit(b).unwrap();
        let b = branches.begin().unwrap();
        for name in &removed {
            ok(records.patch(b, KEY, patch(name, PatchChange::Remove), Budget::Unlimited));
        }
        for other in others(0..2 * N) {
            ok(records.delete(b, other, Budget::Unlimited));
        }
        branches.commit(b).unwrap();
    }
    let id = system::FIRST_USER_RECORD_ID + if polluted { u64::from(N) } else { 0 };
    let mut out = Vec::new();
    let mut observe = |name, run: &mut dyn FnMut() -> golemdb_metering::Accounting| {
        accesses.lock().unwrap().clear();
        let accounting = run();
        out.push((name, accounting, cell_work(&accesses)));
    };
    let names: Vec<golemdb_cells::CellName> = [&b"age"[..], b"zz", b"r00", b"missing"]
        .map(|n| CellNameRef::raw(n).into())
        .to_vec();
    let system_key = RecordKey(system::RECORD_KEYS.key);
    observe("get", &mut || {
        records
            .get(ReadTarget::Head, KEY, None, Budget::Unlimited)
            .accounting
    });
    observe("projection", &mut || {
        records
            .get(ReadTarget::Head, KEY, Some(&names), Budget::Unlimited)
            .accounting
    });
    observe("system get", &mut || {
        records
            .get(ReadTarget::Head, system_key, None, Budget::Unlimited)
            .accounting
    });
    let remove_last = || patch(b"zz", PatchChange::Remove);
    let write = || {
        patch(
            b"new",
            PatchChange::Write {
                value: CellValue::from_u32(3),
                kind: CellKind::Field,
            },
        )
    };
    for (name, op) in [
        ("remove last cell", 0),
        ("write", 1),
        ("delete", 2),
        ("get after remove", 3),
    ] {
        let b = branches.begin().unwrap();
        if op == 3 {
            ok(records.patch(b, KEY, remove_last(), Budget::Unlimited));
        }
        observe(name, &mut || match op {
            0 => {
                records
                    .patch(b, KEY, remove_last(), Budget::Unlimited)
                    .accounting
            }
            1 => records.patch(b, KEY, write(), Budget::Unlimited).accounting,
            2 => records.delete(b, KEY, Budget::Unlimited).accounting,
            _ => {
                records
                    .get(ReadTarget::Branch(b), KEY, None, Budget::Unlimited)
                    .accounting
            }
        });
        branches.discard(b).unwrap();
    }
    observe("materialize", &mut || {
        let tx = branches.store().begin_read().unwrap();
        crate::read_committed_by_id(&golemdb_cells::CellReader::new(&tx), id, None).unwrap();
        golemdb_metering::Accounting::default()
    });
    out
}

/// Every metered path reads a constant number of `Cell` rows per charged
/// step: with any number of deleted records around and removed cells in the
/// record, the charges and the `Cell` work equal a store without them.
#[test]
fn metered_paths_do_not_read_deleted_or_removed_cells() {
    let clean = metered_paths(false);
    // `KEY` has three user cells and six in all; `#recordKeys` nine bindings.
    let steps = [
        ("get", 3),              // one per user cell, counted by #meta
        ("projection", 0),       // point reads only
        ("system get", 9 + 1),   // one per binding and the end, each charged
        ("remove last cell", 2), // its row and the next origin key
        ("write", 0),            // point reads only
        ("delete", 3 * 3 + 1),   // per cell a scan step and a two-row locate; the end probe
        ("get after remove", 2), // the two cells left
        ("materialize", 6 + 1),  // every cell and the end
    ];
    let observed: Vec<_> = clean
        .iter()
        .map(|(name, _, (steps, _))| (*name, *steps))
        .collect();
    assert_eq!(observed, steps);
    assert!(clean.iter().all(|(_, _, (_, points))| *points <= 5));
    assert_eq!(metered_paths(true), clean);
}
