use golemdb_api::{
    Api, CellLimits, Database, Genesis, HashAlgorithm, OpenConfig, OpenError, PricingConfig,
    PruningConfig, RecordLimits,
};
use golemdb_branch::{BranchError, Branches, CommitId};
use golemdb_cells::{
    CellKey, CellKind, CellNameRef, CellReader, CellType, CellValue, reserved, system,
    tables as cells,
};
use golemdb_index::{ContainerId, IndexKey, IndexReader, IndexTerm, tables as index};
use golemdb_merkle::Keccak256Hasher;
use golemdb_storage::{
    MemoryStore, ReadTransaction, Store, Table, WriteTransaction, log_key, scan_prefix,
    split_log_key,
};
use golemdb_storage_mdbx::MdbxStore;

const SUPERBLOCK: Table = Table("Superblock");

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
}

fn key(id: u64) -> CellKey {
    CellKey::new(id, CellNameRef::raw(b"color"))
}
fn value(s: &str) -> CellValue {
    CellValue::from_str(s)
        .with_kind(CellKind::Attribute)
        .unwrap()
}
fn index_key(s: &str, hi: u64) -> IndexKey {
    IndexKey {
        term: IndexTerm::new("color", CellType::Str, s.as_bytes()).unwrap(),
        container_id: ContainerId::new(hi).unwrap(),
    }
}
/// The `Index` and `Cell` graves, then the change rows in `Log`.
fn history_snapshot(tx: &impl ReadTransaction) -> Vec<Vec<golemdb_storage::Entry>> {
    let rows = |table| {
        scan_prefix(tx, table, vec![])
            .unwrap()
            .collect::<golemdb_storage::Result<Vec<_>>>()
            .unwrap()
    };
    let mut containers = rows(golemdb_index::tables::INDEX);
    containers.retain(|(key, _)| golemdb_index::is_grave(key));
    let mut graves = rows(cells::CELL);
    graves.retain(|(key, _)| golemdb_cells::is_grave(key));
    let mut log = rows(cells::LOG);
    use cells::kind::{CELL_CHANGE, INDEX_CHANGE};
    log.retain(|(key, _)| matches!(split_log_key(key).unwrap().1, CELL_CHANGE | INDEX_CHANGE));
    vec![containers, graves, log]
}

/// The commit and kind of each `Log` change row of `item`.
fn logged(tx: &impl ReadTransaction, item: &[u8]) -> Vec<(u64, u8)> {
    let log = history_snapshot(tx).pop().unwrap();
    log.iter()
        .filter_map(|(key, _)| {
            let (commit, kind, rest) = split_log_key(key)?;
            (rest == item).then_some((commit, kind))
        })
        .collect()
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

fn assert_final(tx: &impl ReadTransaction) {
    golemdb_pruning::Pruner::validate(tx, 5, 0).unwrap();
    for (target, first, second) in [
        (0, None, None),
        (1, Some(value("A")), Some(value("A"))),
        (2, Some(value("C")), Some(value("C"))),
        (3, Some(CellValue::from_str("C")), Some(value("C"))),
        (4, Some(CellValue::from_str("C")), None),
        (5, Some(value("A")), None),
    ] {
        let reader = CellReader::at(tx, target);
        assert_eq!(reader.get(&key(64)).unwrap(), first);
        assert_eq!(reader.get(&key(65)).unwrap(), second);
        assert_eq!(
            reader.get(&key(65537)).unwrap(),
            (target > 0).then(|| value("A"))
        );
        for id in 80..84 {
            assert_eq!(reader.get(&key(id)).unwrap(), None);
        }
        // Genesis parameters always existed, but the first later allocator
        // update must preserve its genesis value.
        assert_eq!(
            reader
                .get(&CellKey::new(system::PARAMS.id, reserved::MAX_RECORD_CELLS))
                .unwrap(),
            Some(CellValue::from_u64(100))
        );
        assert_eq!(
            reader
                .get(&CellKey::new(system::ALLOC.id, reserved::NEXT_RECORD_ID))
                .unwrap(),
            Some(CellValue::from_u64(if target == 0 { 64 } else { 65538 }))
        );
    }
    let a0 = index_key("A", 0);
    let a1 = index_key("A", 1);
    let c0 = index_key("C", 0);
    for (target, a, c) in [
        (0, vec![], vec![]),
        (1, vec![64, 65], vec![]),
        (2, vec![], vec![64, 65]),
        (3, vec![], vec![65]),
        (4, vec![], vec![]),
        (5, vec![64], vec![]),
    ] {
        let reader = IndexReader::at(tx, target);
        let ids = |key: &IndexKey| {
            reader
                .container(key)
                .unwrap()
                .map_or_else(Vec::new, |c| c.iter().collect::<Vec<_>>())
        };
        assert_eq!(ids(&a0), a);
        assert_eq!(ids(&c0), c);
        assert_eq!(ids(&a1), if target == 0 { vec![] } else { vec![65537] });
    }
    // Creations log nothing; other changes one row, holding the links and
    // pre-image. A re-creation continues the chain, with an empty pre-image.
    use cells::kind::*;
    use golemdb_history::parse_change;
    assert!(logged(tx, &a1.encode()).is_empty());
    let changed = |commit| (commit, CELL_CHANGE);
    assert_eq!(
        logged(tx, &key(64).encode()),
        [changed(2), changed(3), changed(5)]
    );
    assert_eq!(
        logged(tx, &a0.encode()),
        [(2, INDEX_CHANGE), (5, INDEX_CHANGE)]
    );
    let row = tx
        .get(cells::LOG, &log_key(2, CELL_CHANGE, &key(64).encode()))
        .unwrap()
        .unwrap();
    assert_eq!(parse_change(2, &row).unwrap().1, value("A").into_bytes());
    // A deletion: the container's row holds its pre-image, and it reads
    // absent at the deletion's commit.
    let row = tx
        .get(cells::LOG, &log_key(2, INDEX_CHANGE, &a0.encode()))
        .unwrap()
        .expect("the container's change row");
    assert!(IndexReader::at(tx, 2).container(&a0).unwrap().is_none());
    let bytes = parse_change(2, &row).unwrap().1;
    assert_eq!(
        golemdb_index::BitmapContainer::decode(a0.container_id, bytes)
            .unwrap()
            .iter()
            .collect::<Vec<_>>(),
        [64, 65]
    );
    let row = tx
        .get(cells::LOG, &log_key(5, INDEX_CHANGE, &a0.encode()))
        .unwrap()
        .unwrap();
    assert!(parse_change(5, &row).unwrap().1.is_empty());
    for id in 80..84 {
        assert!(logged(tx, &key(id).encode()).is_empty());
    }
    for c in 0..5u64 {
        let root_cell = CellKey::new(system::ROOTS.id, CellNameRef::raw(&c.to_be_bytes()));
        assert!(logged(tx, &root_cell.encode()).is_empty());
        assert!(CellReader::at(tx, c).get(&root_cell).unwrap().is_none());
    }
}

fn publication(store: impl Store + Clone + Send + Sync + 'static) {
    let db = Database::from_store(store.clone(), &config()).unwrap();
    let genesis = store.begin_read().unwrap();
    assert!(history_snapshot(&genesis).iter().all(Vec::is_empty));
    golemdb_pruning::Pruner::validate(&genesis, 0, 0).unwrap();
    let branches = Branches::new(store.clone(), Keccak256Hasher, None, None).unwrap();
    let first = branches.begin().unwrap();
    branches
        .write(first, |c| {
            for id in [64, 65, 65537] {
                c.put(key(id), value("A"));
            }
            c.put(
                CellKey::new(system::ALLOC.id, reserved::NEXT_RECORD_ID),
                CellValue::from_u64(65538),
            );
            Ok::<_, ()>(())
        })
        .unwrap();
    branches.commit(first).unwrap();
    let old = store.begin_read().unwrap();
    let before = history_snapshot(&old);
    let winner = branches.begin().unwrap();
    let loser = branches.begin().unwrap();
    branches
        .write(winner, |c| {
            c.put(key(64), value("B"));
            c.put(key(64), value("C"));
            c.put(key(65), value("C"));
            c.put(key(65537), value("temporary"));
            c.put(key(65537), value("A"));
            c.put(key(80), value("temporary"));
            c.delete(key(80));
            Ok::<_, ()>(())
        })
        .unwrap();
    assert!(
        branches
            .write(winner, |c| {
                c.put(key(81), value("failed"));
                Err::<(), _>("failed operation")
            })
            .is_err()
    );
    branches.checkpoint(winner).unwrap();
    branches
        .write(winner, |c| {
            c.put(key(82), value("rolled back"));
            Ok::<_, ()>(())
        })
        .unwrap();
    branches.rollback(winner).unwrap();
    branches
        .write(loser, |c| {
            c.put(key(64), value("loser"));
            Ok::<_, ()>(())
        })
        .unwrap();
    branches.seal(loser).unwrap();
    let discarded = branches.begin().unwrap();
    branches
        .write(discarded, |c| {
            c.put(key(83), value("discarded"));
            Ok::<_, ()>(())
        })
        .unwrap();
    branches.seal(discarded).unwrap();
    branches.discard(discarded).unwrap();
    let sealed = branches.seal(winner).unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &sealed,
        &branches.seal(winner).unwrap()
    ));
    assert_eq!(history_snapshot(&store.begin_read().unwrap()), before);
    assert_eq!(sealed.index.changed_containers.len(), 2); // A/0 removed, C/0 created; A/1 unchanged.
    branches.commit(winner).unwrap();
    let published = history_snapshot(&store.begin_read().unwrap());
    assert!(matches!(branches.commit(loser), Err(BranchError::Conflict)));
    assert_eq!(history_snapshot(&store.begin_read().unwrap()), published);
    assert_eq!(history_snapshot(&old), before);
    assert!(history_snapshot(&genesis).iter().all(Vec::is_empty));
    let b = branches.begin().unwrap();
    branches
        .write(b, |c| {
            c.put(key(64), CellValue::from_str("C"));
            Ok::<_, ()>(())
        })
        .unwrap();
    branches.commit(b).unwrap();
    let b = branches.begin().unwrap();
    branches
        .write(b, |c| {
            c.delete(key(65));
            Ok::<_, ()>(())
        })
        .unwrap();
    branches.commit(b).unwrap();
    let b = branches.begin().unwrap();
    branches
        .write(b, |c| {
            c.put(key(64), value("A"));
            Ok::<_, ()>(())
        })
        .unwrap();
    branches.commit(b).unwrap();
    assert_final(&store.begin_read().unwrap());
    // Until record/query wiring is complete, the facade still refuses old targets.
    assert!(db.metering_model(Some(CommitId::GENESIS)).is_err());
}

#[test]
fn memory_commits_record_only_net_changes_including_system_cells() {
    publication(MemoryStore::new());
}

#[test]
fn mdbx_history_reopens_with_its_committed_head() {
    let dir = tempfile::tempdir().unwrap();
    {
        publication(MdbxStore::open(dir.path()).unwrap());
    }
    let store = MdbxStore::open(dir.path()).unwrap();
    let db = Database::from_store(store.clone(), &config()).unwrap();
    assert_eq!(db.info().commit_id, CommitId::new(5));
    assert_final(&store.begin_read().unwrap());
}

fn metadata_checks(store: impl Store + Clone + Send + Sync + 'static) {
    let cfg = config();
    let original = *Database::from_store(store.clone(), &cfg).unwrap().info();
    let format = store
        .begin_read()
        .unwrap()
        .get(SUPERBLOCK, b"format")
        .unwrap()
        .expect("an initialized database records its format");
    let mut tx = store.begin_write().unwrap();
    tx.put(SUPERBLOCK, b"format", &1u32.to_be_bytes()).unwrap();
    tx.commit().unwrap();
    let before = scan_prefix(&store.begin_read().unwrap(), SUPERBLOCK, vec![])
        .unwrap()
        .collect::<golemdb_storage::Result<Vec<_>>>()
        .unwrap();
    assert!(matches!(
        Database::from_store(store.clone(), &cfg),
        Err(OpenError::UnsupportedFormat(1))
    ));
    assert_eq!(
        scan_prefix(&store.begin_read().unwrap(), SUPERBLOCK, vec![])
            .unwrap()
            .collect::<golemdb_storage::Result<Vec<_>>>()
            .unwrap(),
        before
    );
    let mut tx = store.begin_write().unwrap();
    tx.put(SUPERBLOCK, b"format", &format).unwrap();
    tx.commit().unwrap();
    for bytes in [
        None,
        Some(vec![]),
        Some(vec![0; 7]),
        Some(vec![0; 9]),
        Some(1u64.to_be_bytes().to_vec()),
    ] {
        let mut tx = store.begin_write().unwrap();
        match &bytes {
            Some(b) => tx.put(SUPERBLOCK, b"history_floor", b).unwrap(),
            None => {
                tx.delete(SUPERBLOCK, b"history_floor").unwrap();
            }
        }
        tx.commit().unwrap();
        assert!(matches!(
            Database::from_store(store.clone(), &cfg),
            Err(OpenError::Pruning(
                golemdb_pruning::PruningError::InvalidMetadata(_)
            ))
        ));
        assert_eq!(
            store
                .begin_read()
                .unwrap()
                .get(SUPERBLOCK, b"history_floor")
                .unwrap(),
            bytes
        );
    }
    let mut tx = store.begin_write().unwrap();
    tx.put(SUPERBLOCK, b"history_floor", &0u64.to_be_bytes())
        .unwrap();
    tx.commit().unwrap();
    // The positions of the history and trie rows' deletes are checked as
    // well: present, eight bytes, and not past the history floor.
    for position in [&b"history_drop"[..], b"trie_floor"] {
        for bytes in [None, Some(vec![0; 7]), Some(1u64.to_be_bytes().to_vec())] {
            let mut tx = store.begin_write().unwrap();
            match &bytes {
                Some(b) => tx.put(SUPERBLOCK, position, b).unwrap(),
                None => {
                    tx.delete(SUPERBLOCK, position).unwrap();
                }
            }
            tx.commit().unwrap();
            assert!(matches!(
                Database::from_store(store.clone(), &cfg),
                Err(OpenError::Pruning(
                    golemdb_pruning::PruningError::InvalidMetadata(_)
                ))
            ));
        }
        let mut tx = store.begin_write().unwrap();
        tx.put(SUPERBLOCK, position, &0u64.to_be_bytes()).unwrap();
        tx.commit().unwrap();
    }
    // The existing pruning window is local configuration, not genesis identity.
    for window in [0, 17] {
        let other = cfg
            .clone()
            .with_pruning(PruningConfig::new(window).with_roll_age(window));
        let reopened = Database::from_store(store.clone(), &other).unwrap();
        assert_eq!(reopened.info().genesis_id, original.genesis_id);
        assert_eq!(
            store
                .begin_read()
                .unwrap()
                .get(SUPERBLOCK, b"history_floor")
                .unwrap(),
            Some(0u64.to_be_bytes().to_vec())
        );
    }
    let reopened = Database::from_store(store.clone(), &cfg).unwrap();
    assert_eq!(reopened.info().genesis_id, original.genesis_id);
    let param = CellKey::new(system::PARAMS.id, reserved::MAX_RECORD_CELLS);
    let tx = store.begin_read().unwrap();
    assert_eq!(
        CellReader::at(&tx, 0).get(&param).unwrap(),
        Some(CellValue::from_u64(100))
    );
    assert!(history_snapshot(&tx).iter().all(Vec::is_empty));
    drop(tx);
    let mut tx = store.begin_write().unwrap();
    tx.delete(cells::CELL, &param.encode()).unwrap();
    tx.commit().unwrap();
    assert!(Database::from_store(store.clone(), &cfg).is_err());
    assert!(
        store
            .begin_read()
            .unwrap()
            .get(cells::CELL, &param.encode())
            .unwrap()
            .is_none()
    );
}

#[test]
fn opening_requires_coverage_and_rejects_old_formats_without_repair() {
    metadata_checks(MemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    metadata_checks(MdbxStore::open(dir.path()).unwrap());
}

#[test]
fn history_errors_during_seal_leave_the_branch_open_and_retryable() {
    let store = MemoryStore::new();
    Database::from_store(store.clone(), &config()).unwrap();
    let branches = Branches::new(store.clone(), Keccak256Hasher, None, None).unwrap();
    let b = branches.begin().unwrap();
    branches
        .write(b, |c| {
            c.put(key(64), value("A"));
            Ok::<_, ()>(())
        })
        .unwrap();
    branches.commit(b).unwrap();
    let b = branches.begin().unwrap();
    branches
        .write(b, |c| {
            c.put(key(64), value("B"));
            Ok::<_, ()>(())
        })
        .unwrap();
    // A cell row whose chain node does not decode fails the seal.
    let k = key(64).encode();
    let mut tx = store.begin_write().unwrap();
    let original = tx.get(cells::CELL, &k).unwrap().unwrap();
    tx.put(cells::CELL, &k, &corrupt_node(&original)).unwrap();
    tx.commit().unwrap();
    let before = history_snapshot(&store.begin_read().unwrap());
    assert!(matches!(
        branches.seal(b),
        Err(BranchError::Cells(golemdb_cells::CellError::Corruption(_)))
    ));
    assert!(!branches.branch_info(b).unwrap().sealed);
    assert_eq!(history_snapshot(&store.begin_read().unwrap()), before);
    assert_eq!(
        CellReader::new(&store.begin_read().unwrap())
            .get(&key(64))
            .unwrap(),
        Some(value("A"))
    );
    let mut tx = store.begin_write().unwrap();
    tx.put(cells::CELL, &k, &original).unwrap();
    tx.commit().unwrap();
    // A container stamp that does not decode fails it after the cells' history has been staged.
    let k = index_key("A", 0).encode();
    let mut tx = store.begin_write().unwrap();
    let original = tx.get(index::INDEX, &k).unwrap().unwrap();
    tx.put(index::INDEX, &k, &corrupt_stamp(&original)).unwrap();
    tx.commit().unwrap();
    let before = history_snapshot(&store.begin_read().unwrap());
    assert!(matches!(
        branches.seal(b),
        Err(BranchError::Index(golemdb_index::IndexError::Corruption(_)))
    ));
    assert!(!branches.branch_info(b).unwrap().sealed);
    assert_eq!(history_snapshot(&store.begin_read().unwrap()), before);
    let mut tx = store.begin_write().unwrap();
    tx.put(index::INDEX, &k, &original).unwrap();
    tx.commit().unwrap();
    branches.commit(b).unwrap();
    assert_eq!(
        CellReader::at(&store.begin_read().unwrap(), 1)
            .get(&key(64))
            .unwrap(),
        Some(value("A"))
    );
}
