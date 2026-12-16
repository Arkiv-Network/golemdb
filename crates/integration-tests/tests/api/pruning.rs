use golemdb_api::*;
use golemdb_cells::{CellKey, CellNameRef, CellReader, system, tables};
use golemdb_storage::{
    MemoryStore, ReadTransaction, Store, Table, WriteTransaction, scan_prefix, split_log_key,
};

const KEY: RecordKey = RecordKey([0x42; 32]);
const BUDGET: Budget = Budget::Limited(u64::MAX);
/// Enough commits to roll and drop several commits' trie rows.
const COMMITS: i32 = 20;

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

/// The commit of each roots row in `Log`.
fn roots_rows(db: &MemoryStore) -> Vec<u64> {
    let tx = db.begin_read().unwrap();
    let rows = scan_prefix(&tx, tables::LOG, vec![])
        .unwrap()
        .map(|row| row.unwrap().0);
    rows.filter_map(|key| {
        let (commit, kind, _) = split_log_key(&key)?;
        (kind == tables::kind::ROOTS).then_some(commit)
    })
    .collect()
}

/// The cell trie's rows: `Log` rows of its kind only, not history.
fn cell_trie_rows(db: &MemoryStore) -> usize {
    let tx = db.begin_read().unwrap();
    let rows = scan_prefix(&tx, tables::LOG, vec![])
        .unwrap()
        .map(|row| row.unwrap());
    rows.filter(|(key, _)| split_log_key(key).unwrap().1 == tables::kind::CELL_TRIE)
        .count()
}

/// Commits patching one record: the run with pruning keeps only the window's
/// roots rows and fewer trie rows, and both reach the same head.
#[test]
fn open_config_pruning_keeps_the_windows_roots_and_fewer_trie_rows() {
    let run = |config: OpenConfig| {
        let db = MemoryStore::new();
        let api = Database::from_store(db.clone(), &config).unwrap();
        let branch = api.begin().unwrap();
        let create = RecordOp::create(KEY, BUDGET).attribute("price", CellValue::from_i32(0));
        api.create(branch, create).into_result().unwrap();
        api.commit(branch).unwrap();
        for price in 1..COMMITS {
            let branch = api.begin().unwrap();
            let patch = RecordOp::patch(KEY, BUDGET).attribute("price", CellValue::from_i32(price));
            api.patch(branch, patch).into_result().unwrap();
            api.commit(branch).unwrap();
        }
        let record = api.get(ReadTarget::Head, RecordOp::get(KEY, BUDGET));
        let price = record.into_result().unwrap().cells[b"price".as_slice()].as_i32();
        assert_eq!(price, Some(COMMITS - 1));
        (db, api.head().unwrap())
    };
    let (plain, plain_head) = run(config());
    let pruning = PruningConfig::new(2).with_roll_age(2);
    let (pruned, pruned_head) = run(config().with_pruning(pruning));
    assert_eq!(pruned_head, plain_head);
    assert_eq!(roots_rows(&pruned).len(), 3);
    assert!(cell_trie_rows(&pruned) < cell_trie_rows(&plain));
}

/// Cell and container graves below the stored floor: none may be left (the
/// graves fit one sweep). Returns the floor and the commit of each change and
/// roots row, in key order.
fn check_floor(store: &MemoryStore) -> (u64, Vec<u64>) {
    use golemdb_history::Node;
    let tx = store.begin_read().unwrap();
    let floor = golemdb_pruning::Pruner::history_floor(&tx).unwrap();
    let mut history = vec![];
    for row in scan_prefix(&tx, tables::LOG, vec![]).unwrap() {
        let (commit, kind, _) = split_log_key(&row.unwrap().0).unwrap();
        if kind < tables::kind::HISTORY_END {
            history.push(commit);
        }
    }
    for row in scan_prefix(&tx, tables::CELL, vec![]).unwrap() {
        let (key, row) = row.unwrap();
        if golemdb_cells::is_grave(&key) {
            assert!(Node::decode(&row).unwrap().0.commit >= floor);
        }
    }
    for row in scan_prefix(&tx, golemdb_index::tables::INDEX, vec![]).unwrap() {
        let (key, row) = row.unwrap();
        if golemdb_index::is_grave(&key) {
            assert!(Node::decode(&row).unwrap().0.commit >= floor);
        }
    }
    (floor, history)
}

/// A long history without pruning, then a small window: the floor moves to
/// `head − window` at once, and the rows before it go over many commits,
/// oldest first, each commit deleting at most its budget, with reads from
/// the floor on, through the engine's historical readers, as they were after
/// every commit. The API serves the head alone.
#[test]
fn enabling_a_window_on_a_long_history_catches_up_in_bounded_steps() {
    const CELLS: u64 = 99;
    const COMMITS: u64 = 850;
    const WINDOW: u64 = 5;
    let store = MemoryStore::new();
    let other = RecordKey([0x43; 32]);
    let filter = || Filter::Exists {
        field: CellNameRef::raw(b"gone").into(),
        ty: None,
    };
    let count_op = || CountOp::filter(filter(), BUDGET);
    // Only `KEY`, the first record, has the cell.
    let gone = CellKey::new(system::FIRST_USER_RECORD_ID, CellNameRef::raw(b"gone"));
    let commit = |db: &Database, n: u64| {
        let branch = db.begin().unwrap();
        let mut patch = RecordOp::patch(KEY, BUDGET);
        for cell in 0..CELLS {
            patch = patch.field(&format!("c{cell}"), CellValue::from_u64(n));
        }
        // A cell removed and written again, and a record created and
        // deleted (dead rows), now and then.
        patch = match n % 4 {
            0 => patch.remove("gone"),
            _ => patch.attribute("gone", CellValue::from_u64(n)),
        };
        db.patch(branch, patch).into_result().unwrap();
        match n % 6 {
            1 => db
                .create(
                    branch,
                    RecordOp::create(other, BUDGET).field("x", CellValue::from_u64(n)),
                )
                .into_result()
                .map(drop),
            4 => db
                .delete(branch, RecordOp::delete(other, BUDGET))
                .into_result(),
            _ => Ok(()),
        }
        .unwrap();
        db.commit(branch).unwrap();
    };
    // The count at each commit, read when it was the head.
    let mut counts = std::collections::BTreeMap::new();
    let record = |db: &Database, counts: &mut std::collections::BTreeMap<u64, u64>| {
        counts.insert(
            db.head().unwrap().get(),
            db.count(None, count_op()).into_result().unwrap(),
        );
    };
    {
        let db = Database::from_store(store.clone(), &config()).unwrap();
        let branch = db.begin().unwrap();
        db.create(branch, RecordOp::create(KEY, BUDGET))
            .into_result()
            .unwrap();
        db.commit(branch).unwrap();
        record(&db, &mut counts);
        for n in 1..=COMMITS {
            commit(&db, n);
            record(&db, &mut counts);
        }
    }
    let (_, mut history) = check_floor(&store);
    let db = Database::from_store(
        store.clone(),
        &config().with_pruning(PruningConfig::new(WINDOW).with_roll_age(WINDOW)),
    )
    .unwrap();
    let mut steps = 0;
    for n in COMMITS + 1.. {
        commit(&db, n);
        record(&db, &mut counts);
        let head = db.head().unwrap().get();
        let (floor, now) = check_floor(&store);
        assert_eq!(floor, head - WINDOW);
        // The head's change rows, and its roots row.
        let new = now.iter().filter(|&&c| c == head).count();
        let deleted = history.len() + new - now.len();
        assert!(
            deleted <= golemdb_pruning::budget(new - 1),
            "{deleted} rows deleted"
        );
        assert_eq!(now[..now.len() - new], history[deleted..], "oldest first");
        history = now;
        steps += 1;
        let tx = store.begin_read().unwrap();
        for at in [floor - 1, floor, floor + 1, head - 1] {
            if at >= floor {
                let present = CellReader::at(&tx, at).get(&gone).unwrap().is_some();
                assert_eq!(Some(&u64::from(present)), counts.get(&at), "@{at}");
            }
            assert!(matches!(
                db.count(Some(CommitId::new(at)), count_op()).result,
                Err(ApiError::CommitUnavailable { .. })
            ));
        }
        drop(tx);
        if history[0] >= floor {
            break;
        }
    }
    assert!(steps >= 3, "caught up in {steps} commits");
}

#[test]
fn minimum_retention_is_a_required_genesis_parameter_and_applies_before_creation() {
    let mut cfg = config();
    cfg.genesis.min_retention = 64;
    let too_short = cfg.clone().with_pruning(PruningConfig::new(63));
    let store = MemoryStore::new();
    assert!(matches!(
        Database::from_store(store.clone(), &too_short),
        Err(OpenError::InvalidConfig(_))
    ));
    assert!(store.begin_write().unwrap().is_empty().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new");
    assert!(matches!(
        Database::open(&path, &too_short),
        Err(OpenError::InvalidConfig(_))
    ));
    assert!(!path.exists());

    let db = Database::from_store(store.clone(), &cfg).unwrap();
    let params = db
        .get(
            ReadTarget::Head,
            RecordOp::get(RecordKey(golemdb_cells::system::PARAMS.key), BUDGET),
        )
        .into_result()
        .unwrap();
    assert_eq!(
        params.cells[b"#minRetention".as_slice()],
        CellValue::from_u64(64)
    );
    let genesis_id = db.info().genesis_id;
    drop(db);
    for window in [64, 256] {
        let db = Database::from_store(
            store.clone(),
            &cfg.clone().with_pruning(PruningConfig::new(window)),
        )
        .unwrap();
        assert_eq!(db.info().genesis_id, genesis_id);
    }
    assert!(matches!(
        Database::from_store(store.clone(), &too_short),
        Err(OpenError::InvalidConfig(_))
    ));
    assert!(matches!(
        Database::from_store(store, &config()),
        Err(OpenError::GenesisMismatch)
    ));
    assert_ne!(
        Database::open_memory(&config().genesis)
            .unwrap()
            .info()
            .genesis_id,
        genesis_id
    );
}

fn publication_sweep<S: Store + Clone + Send + Sync + 'static>(store: S) {
    use golemdb_pruning::Roots;

    let mut cfg = config();
    cfg.genesis.min_retention = 2;
    // Accumulate history on an archival database, then enable finite retention.
    let db = Database::from_store(store.clone(), &cfg).unwrap();
    let key = CellKey::new(64, CellNameRef::raw(b"price"));
    let branch = db.begin().unwrap();
    db.create(
        branch,
        RecordOp::create(KEY, BUDGET).attribute("price", CellValue::from_i32(1)),
    )
    .into_result()
    .unwrap();
    db.commit(branch).unwrap();
    let cutoff = 4;
    for _ in 2..=cutoff {
        db.commit(db.begin().unwrap()).unwrap();
    }
    let branch = db.begin().unwrap();
    db.patch(
        branch,
        RecordOp::patch(KEY, BUDGET).attribute("price", CellValue::from_i32(2)),
    )
    .into_result()
    .unwrap();
    db.commit(branch).unwrap();
    let get = |db: &Database, target| {
        db.get(
            ReadTarget::Commit(CommitId::new(target)),
            RecordOp::get(KEY, BUDGET),
        )
        .into_result()
    };
    let at_cutoff = get(&db, cutoff).unwrap();
    assert_eq!(get(&db, 1).unwrap(), at_cutoff);
    drop(db);
    cfg.pruning = Some(PruningConfig::new(2));
    let db = Database::from_store(store.clone(), &cfg).unwrap();

    // The history is pruned first. A grave that doesn't decode fails the
    // grave sweep and must roll it back, together with the head, roots, and
    // floor. The same sealed branch can retry.
    let branch = db.begin().unwrap();
    db.seal(branch).unwrap();
    let bad = golemdb_cells::grave_key(&CellKey::new(64, CellNameRef::raw(b"bad")).encode());
    let mut tx = store.begin_write().unwrap();
    tx.put(tables::CELL, &bad, b"").unwrap();
    tx.commit().unwrap();
    let old = store.begin_read().unwrap();
    assert!(matches!(db.commit(branch), Err(ApiError::Internal { .. })));
    assert_eq!(db.head().unwrap().get(), cutoff + 1);
    let fresh = store.begin_read().unwrap();
    assert!(fresh.get(tables::LOG, &Roots::key(1)).unwrap().is_some());
    golemdb_pruning::Pruner::validate_target(&fresh, cutoff + 1, 0, None).unwrap();
    drop(fresh);

    let mut tx = store.begin_write().unwrap();
    tx.delete(tables::CELL, &bad).unwrap();
    tx.commit().unwrap();
    assert_eq!(db.commit(branch).unwrap().get(), cutoff + 2);
    let fresh = store.begin_read().unwrap();
    assert_eq!(get(&db, cutoff).unwrap(), at_cutoff);
    assert!(
        matches!(get(&db, cutoff - 1), Err(ApiError::CommitOutsideHistory { earliest, .. }) if earliest.get() == cutoff)
    );
    assert!(old.get(tables::LOG, &Roots::key(1)).unwrap().is_some());
    assert!(fresh.get(tables::LOG, &Roots::key(1)).unwrap().is_none());
    assert!(
        fresh
            .get(tables::LOG, &Roots::key(cutoff))
            .unwrap()
            .is_some()
    );
    assert!(
        fresh
            .get(tables::LOG, &Roots::key(cutoff - 1))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        CellReader::at(&old, 1).get(&key).unwrap().unwrap().as_i32(),
        Some(1)
    );
    assert_eq!(golemdb_branch::read_head(&old).unwrap().get(), cutoff + 1);
    drop(fresh);
    drop(old);
    drop(db);
    for local in [None, Some(256), Some(2)] {
        cfg.pruning = local.map(PruningConfig::new);
        let db = Database::from_store(store.clone(), &cfg).unwrap();
        assert_eq!(get(&db, cutoff).unwrap(), at_cutoff);
        assert!(
            matches!(get(&db, cutoff - 1), Err(ApiError::CommitOutsideHistory { earliest, .. }) if earliest.get() == cutoff)
        );
    }

    // Even with local pruning off, a floor inside the host's guaranteed window
    // makes this database invalid on reopen.
    let mut tx = store.begin_write().unwrap();
    tx.put(
        Table("Superblock"),
        b"history_floor",
        &(cutoff + 1).to_be_bytes(),
    )
    .unwrap();
    tx.commit().unwrap();
    cfg.pruning = None;
    assert!(matches!(
        Database::from_store(store, &cfg),
        Err(OpenError::Pruning(
            golemdb_pruning::PruningError::InvalidMetadata(_)
        ))
    ));
}

#[test]
fn publication_prunes_atomically_and_reopen_respects_the_physical_floor() {
    publication_sweep(MemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    publication_sweep(golemdb_storage_mdbx::MdbxStore::open(dir.path()).unwrap());
}
