//! Exercise the exclusive branch coordinator against real published records.

use golemdb_api::{
    Api, Budget, CellLimits, Database, Genesis, HashAlgorithm, OpenConfig, PricingConfig,
    RecordKey, RecordLimits, RecordOp,
};
use golemdb_branch::{BranchError, Branches, CommitId, ROOTS};
use golemdb_cells::{CellKey, CellNameRef, CellReader, CellValue, system, tables as cells};
use golemdb_index::{IndexError, tables as index};
use golemdb_merkle::Keccak256Hasher;
use golemdb_pruning::{PruningConfig, PruningError, STALE};
use golemdb_storage::{
    Entry, MemoryStore, ReadTransaction, Store, Table, WriteTransaction, scan_prefix,
};
use golemdb_storage_mdbx::MdbxStore;

const BUDGET: Budget = Budget::Limited(u64::MAX);
const ALICE: RecordKey = RecordKey([1; 32]);
const BOB: RecordKey = RecordKey([2; 32]);

fn config() -> OpenConfig {
    OpenConfig::new(Genesis::new(
        HashAlgorithm::Keccak256,
        CellLimits {
            max_cell_name_len: 32,
            max_str_len: 64,
            max_bytes_len: 128,
        },
        RecordLimits {
            max_cells: 100,
            max_indexed_cells: 100,
        },
        0,
        None,
        PricingConfig::zero(),
    ))
    .with_pruning(PruningConfig::new(10))
}

fn snapshot(tx: &impl ReadTransaction) -> Vec<(Table, Vec<Entry>)> {
    [
        Table("Superblock"),
        ROOTS,
        STALE,
        cells::CELL,
        cells::CELL_HISTORY,
        cells::CELL_CHANGE_SET,
        cells::CELL_TRIE.table(),
        index::INDEX,
        index::INDEX_HISTORY,
        index::INDEX_CHANGE_SET,
        index::INDEX_TRIE.table(),
    ]
    .into_iter()
    .map(|table| {
        let rows = scan_prefix(tx, table, vec![])
            .unwrap()
            .collect::<golemdb_storage::Result<_>>()
            .unwrap();
        (table, rows)
    })
    .collect()
}

fn create(db: &Database, key: RecordKey, color: &str) -> CommitId {
    let b = db.begin().unwrap();
    db.create(
        b,
        RecordOp::create(key, BUDGET)
            .attribute("color", CellValue::from_str(color))
            .field("empty", CellValue::from_bytes(b"")),
    )
    .into_result()
    .unwrap();
    db.commit(b).unwrap()
}

fn discarded_suffix(db: &Database) {
    let b = db.begin().unwrap();
    db.patch(
        b,
        RecordOp::patch(ALICE, BUDGET)
            .attribute("color", CellValue::from_str("blue"))
            .remove("empty"),
    )
    .into_result()
    .unwrap();
    db.commit(b).unwrap();
    let b = db.begin().unwrap();
    db.delete(b, RecordOp::delete(ALICE, BUDGET))
        .into_result()
        .unwrap();
    db.commit(b).unwrap();
    create(db, ALICE, "green");
}

fn round_trip<S: Store + Clone + Send + Sync + 'static>(store: S) {
    let cfg = config();
    let db = Database::from_store(store.clone(), &cfg).unwrap();
    let genesis = snapshot(&store.begin_read().unwrap());
    let reference = MemoryStore::new();
    let prefix = Database::from_store(reference.clone(), &cfg).unwrap();
    let target = create(&prefix, ALICE, "red");
    create(&db, ALICE, "red");
    discarded_suffix(&db);
    drop(db);

    let old = store.begin_read().unwrap();
    let original = snapshot(&old);
    let mut branches =
        Branches::new(store.clone(), Keccak256Hasher, None, cfg.pruning.clone()).unwrap();
    let sealed = branches.begin().unwrap();
    branches.seal(sealed).unwrap();
    let head = branches.head().unwrap();
    assert_eq!(branches.rewind(head).unwrap(), head);
    assert!(matches!(
        branches.rewind(5.into()),
        Err(BranchError::Pruning(PruningError::CommitInFuture { .. }))
    ));
    assert!(branches.branch_info(sealed).unwrap().sealed);
    assert_eq!(snapshot(&store.begin_read().unwrap()), original);
    assert_eq!(branches.rewind(target).unwrap(), target);
    assert!(matches!(
        branches.commit(sealed),
        Err(BranchError::HandleInvalid)
    ));
    assert_eq!(
        snapshot(&store.begin_read().unwrap()),
        snapshot(&reference.begin_read().unwrap())
    );
    assert_eq!(snapshot(&old), original);
    drop(old);
    drop(branches);

    // Both stores now allocate the same ID and reuse the discarded commit
    // number, including versioned keys written with append.
    let db = Database::from_store(store.clone(), &cfg).unwrap();
    assert_eq!(create(&db, BOB, "red"), create(&prefix, BOB, "red"));
    let tx = store.begin_read().unwrap();
    let binding = CellKey::new(system::RECORD_KEYS.id, CellNameRef::raw(&BOB.0));
    assert_eq!(
        CellReader::new(&tx)
            .get(&binding)
            .unwrap()
            .unwrap()
            .as_u64(),
        Some(65)
    );
    assert_eq!(snapshot(&tx), snapshot(&reference.begin_read().unwrap()));
    drop(tx);
    drop(db);

    let mut branches = Branches::new(store.clone(), Keccak256Hasher, None, cfg.pruning).unwrap();
    branches.rewind(CommitId::GENESIS).unwrap();
    assert_eq!(snapshot(&store.begin_read().unwrap()), genesis);
}

#[test]
fn restored_state_and_replacement_match_an_independent_prefix() {
    round_trip(MemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    round_trip(MdbxStore::open(dir.path()).unwrap());
    let reopened = Database::open(dir.path(), &config()).unwrap();
    assert_eq!(reopened.head().unwrap(), CommitId::GENESIS);
}

#[test]
fn index_failure_after_cell_replay_aborts_every_table_and_can_retry() {
    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStore::open(dir.path()).unwrap();
    let cfg = config();
    let db = Database::from_store(store.clone(), &cfg).unwrap();
    let target = create(&db, ALICE, "red");
    let expected = snapshot(&store.begin_read().unwrap());
    discarded_suffix(&db);
    drop(db);
    let mut branches = Branches::new(store.clone(), Keccak256Hasher, None, cfg.pruning).unwrap();
    let (key, bytes) = scan_prefix(
        &store.begin_read().unwrap(),
        index::INDEX_CHANGE_SET,
        2u64.to_be_bytes().to_vec(),
    )
    .unwrap()
    .map(|row| row.unwrap())
    .find(|(_, bytes)| !bytes.is_empty())
    .unwrap();
    let mut tx = store.begin_write().unwrap();
    tx.put(index::INDEX_CHANGE_SET, &key, b"broken bitmap")
        .unwrap();
    tx.commit().unwrap();
    let before = snapshot(&store.begin_read().unwrap());
    assert!(matches!(
        branches.rewind(target),
        Err(BranchError::Index(IndexError::Bitmap(_)))
    ));
    assert_eq!(snapshot(&store.begin_read().unwrap()), before);
    let mut tx = store.begin_write().unwrap();
    tx.put(index::INDEX_CHANGE_SET, &key, &bytes).unwrap();
    tx.commit().unwrap();
    branches.rewind(target).unwrap();
    assert_eq!(snapshot(&store.begin_read().unwrap()), expected);
}

#[test]
fn rewind_rejects_missing_or_inconsistent_roots_before_publishing() {
    let store = MemoryStore::new();
    let cfg = config();
    let db = Database::from_store(store.clone(), &cfg).unwrap();
    let target = create(&db, ALICE, "red");
    create(&db, BOB, "green");
    drop(db);
    let mut branches = Branches::new(store.clone(), Keccak256Hasher, None, cfg.pruning).unwrap();
    let key = target.get().to_be_bytes();
    let mut tx = store.begin_write().unwrap();
    let original = tx.get(ROOTS, &key).unwrap().unwrap();
    tx.delete(ROOTS, &key).unwrap();
    tx.commit().unwrap();
    assert!(matches!(
        branches.rewind(target),
        Err(BranchError::MissingRoots(1))
    ));
    let mut tx = store.begin_write().unwrap();
    tx.put(ROOTS, &key, &original).unwrap();
    let lagged = CellKey::new(system::ROOTS.id, CellNameRef::raw(&key));
    tx.put(
        cells::CELL,
        &lagged.encode(),
        CellValue::from_bytes(&[0; 64]).encoded_bytes(),
    )
    .unwrap();
    tx.commit().unwrap();
    let before = snapshot(&store.begin_read().unwrap());
    assert!(matches!(
        branches.rewind(target),
        Err(BranchError::InvalidRoots(1))
    ));
    assert_eq!(snapshot(&store.begin_read().unwrap()), before);
}

#[test]
fn rewind_needs_exclusive_management() {
    let store = MemoryStore::new();
    let db = Database::from_store(store.clone(), &config()).unwrap();
    create(&db, ALICE, "red");
    drop(db);
    let mut branches = Branches::new(store.clone(), Keccak256Hasher, None, None).unwrap();
    let other = branches.clone();
    assert!(matches!(
        branches.rewind(0.into()),
        Err(BranchError::RewindUnavailable(_))
    ));
    assert_eq!(branches.head().unwrap().get(), 1);
    drop(other);
    branches.rewind(CommitId::GENESIS).unwrap();
    assert_eq!(branches.head().unwrap(), CommitId::GENESIS);
}
