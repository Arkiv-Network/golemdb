use golemdb_api::*;
use golemdb_storage::{MemoryStore, ReadTransaction, Store};
use std::collections::BTreeMap;

fn genesis(hash: HashAlgorithm) -> Genesis {
    Genesis::new(
        hash,
        CellLimits {
            max_cell_name_len: 32,
            max_str_len: 4,
            max_bytes_len: 4,
        },
        golemdb_api::RecordLimits {
            max_cells: 100,
            max_indexed_cells: 100,
        },
        0,
        Some(ImmutableDataConfig::new(
            2,
            vec![
                ImmutableDataSegment {
                    name: "events".into(),
                    columns: vec![
                        ImmutableDataColumn::new("height").with_type(CellType::Uint(Width::W8)),
                        ImmutableDataColumn::new("hash")
                            .with_type(CellType::FixedBytes(Width::W32)),
                        ImmutableDataColumn::new("payload"),
                    ],
                    compression: ImmutableDataCompression::Lz4,
                },
                ImmutableDataSegment {
                    name: "receipts".into(),
                    columns: vec![ImmutableDataColumn::new("value")],
                    compression: ImmutableDataCompression::None,
                },
            ],
        )),
        golemdb_api::PricingConfig::zero(),
    )
}
fn row(n: u8) -> ImmutableDataRow {
    ImmutableDataRow::new(vec![
        CellValue::from_u64(u64::from(n)),
        CellValue::from_bytes32([n; 32]),
        CellValue::from_bytes(&[n; 128]),
    ])
}
fn key(n: u8) -> ImmutableDataKey {
    ImmutableDataKey([n; 32])
}
fn ordinal(n: u64) -> ImmutableDataAddress {
    ImmutableDataAddress::Ordinal(n)
}
fn all() -> ImmutableDataReadOptions {
    ImmutableDataReadOptions::all()
}
fn assert_row(actual: ImmutableDataRow, n: u8) {
    assert_eq!(actual, row(n));
    assert_eq!(actual.get::<u64>("height").unwrap(), u64::from(n));
    assert_eq!(actual.get::<[u8; 32]>("hash").unwrap(), [n; 32]);
    assert_eq!(actual.get::<Vec<u8>>("payload").unwrap(), vec![n; 128]);
}

/// Run with TMPDIR on btrfs to exercise concurrent configuration replacement.
#[test]
fn keyed_get_succeeds_while_another_thread_commits() {
    let dir = tempfile::tempdir().unwrap();
    let mut genesis = genesis(HashAlgorithm::Keccak256);
    genesis.immutable_data.as_mut().unwrap().shard_span = 500_000;
    let db = Database::open(dir.path(), &OpenConfig::new(genesis)).unwrap();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader = {
        let (db, done) = (db.clone(), done.clone());
        std::thread::spawn(move || {
            let mut errors = Vec::new();
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let head = db.head().unwrap().get() as u8;
                let address = ImmutableDataAddress::Key(key(head));
                if head > 0
                    && let Err(error) = db.immutable_data_get("events", address, &all())
                {
                    errors.push(error);
                }
            }
            errors
        })
    };
    for n in 1..=250 {
        let branch = db.begin().unwrap();
        db.immutable_data_append(branch, "events", Some(key(n)), row(n))
            .unwrap();
        db.commit(branch).unwrap();
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let errors = reader.join().unwrap();
    assert!(
        errors.is_empty(),
        "{} reads failed: {errors:?}",
        errors.len()
    );
}

fn contract(db: &Database) {
    let clone = db.clone();
    let api: &dyn Api = &clone;
    let schema = api.immutable_data_schema("events").unwrap();
    assert_eq!(schema.columns().len(), 3);
    assert_eq!(
        schema.columns()[1].value_type,
        CellType::FixedBytes(Width::W32)
    );
    assert!(
        api.immutable_data_rows_of("events", CommitId::GENESIS, &all())
            .unwrap()
            .is_empty()
    );
    let branch = api.begin().unwrap();
    let loser = api.begin().unwrap();
    assert_eq!(
        api.immutable_data_append(branch, "events", Some(key(1)), row(1))
            .unwrap(),
        0
    );
    assert_eq!(
        api.immutable_data_append(loser, "events", Some(key(1)), row(9))
            .unwrap(),
        0
    );
    for address in [ordinal(0), ImmutableDataAddress::Key(key(1))] {
        assert!(matches!(
            api.immutable_data_get("events", address, &all()),
            Err(ApiError::NotFound)
        ));
    }
    api.checkpoint(branch).unwrap();
    assert_eq!(
        api.immutable_data_append(branch, "events", Some(key(2)), row(2))
            .unwrap(),
        1
    );
    api.rollback(branch).unwrap(); // immutable rows are independent of cell frames
    let seal = api.seal(branch).unwrap();
    assert_eq!(
        api.immutable_data_append(branch, "events", None, row(3))
            .unwrap(),
        2
    );
    api.immutable_data_truncate(branch, "events", 1).unwrap();
    assert_eq!(
        api.immutable_data_append(branch, "events", Some(key(2)), row(4))
            .unwrap(),
        1
    );
    assert_eq!(api.seal(branch).unwrap(), seal);
    let first = api.commit(branch).unwrap();
    assert!(matches!(api.commit(loser), Err(ApiError::Conflict)));
    assert!(matches!(
        api.immutable_data_truncate(branch, "events", 0),
        Err(ApiError::HandleInvalid)
    ));
    assert_row(
        api.immutable_data_get("events", ordinal(0), &all())
            .unwrap(),
        1,
    );
    assert_row(
        api.immutable_data_get("events", ImmutableDataAddress::Key(key(2)), &all())
            .unwrap(),
        4,
    );
    let rows = api.immutable_data_rows_of("events", first, &all()).unwrap();
    assert_eq!(rows.len(), 2);
    assert_row(rows[0].clone(), 1);
    assert_row(rows[1].clone(), 4);
    assert!(
        api.immutable_data_rows_of("receipts", first, &all())
            .unwrap()
            .is_empty()
    );

    let projection = ImmutableDataReadOptions::columns(["hash", "height"]);
    let projected = api
        .immutable_data_get("events", ordinal(0), &projection)
        .unwrap();
    assert_eq!(projected.get::<[u8; 32]>("hash").unwrap(), [1; 32]);
    assert_eq!(
        projected
            .iter()
            .unwrap()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        vec!["hash", "height"]
    );
    assert!(matches!(
        projected.value("payload"),
        Err(ImmutableDataError::ColumnNotSelected { .. })
    ));
    assert!(projected.get::<u32>("height").is_err());
    let rows = api
        .immutable_data_rows_of("events", first, &projection)
        .unwrap();
    assert_eq!(rows[1].get::<u64>("height").unwrap(), 4);
    assert_eq!(rows[1].values().len(), 2);

    let empty = api.commit(api.begin().unwrap()).unwrap();
    assert!(
        api.immutable_data_rows_of("events", empty, &all())
            .unwrap()
            .is_empty()
    );
    assert!(
        matches!(api.immutable_data_rows_of("events", CommitId::new(empty.get() + 1), &all()),
        Err(ApiError::CommitUnavailable { requested, head }) if requested.get() == empty.get() + 1 && head == empty)
    );
    let branch = api.begin().unwrap();
    assert_eq!(
        api.immutable_data_append(branch, "events", None, row(5))
            .unwrap(),
        2
    );
    api.commit(branch).unwrap(); // rotate files by commit span, with continuous ordinals
    assert_row(
        api.immutable_data_get("events", ordinal(2), &all())
            .unwrap(),
        5,
    );
    assert_eq!(
        api.immutable_data_rows_of("events", first, &all())
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn typed_rows_projection_and_branch_lifecycle_in_memory_and_files() {
    for hash in [HashAlgorithm::Keccak256, HashAlgorithm::Blake3] {
        let genesis = genesis(hash);
        contract(&Database::open_memory(&genesis).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let config = OpenConfig::new(genesis);
        {
            let db = Database::open(dir.path(), &config).unwrap();
            contract(&db);
        }
        let db = Database::open(
            dir.path(),
            &config.clone().with_mode(OpenMode::ExistingOnly),
        )
        .unwrap();
        assert_row(
            db.immutable_data_get("events", ordinal(0), &all()).unwrap(),
            1,
        );
        assert_row(
            db.immutable_data_get("events", ordinal(2), &all()).unwrap(),
            5,
        );
        assert!(
            dir.path()
                .join("immutable-data/segment-events-2-4.jar")
                .is_file()
        );
    }
}

#[test]
fn invalid_inputs_and_disabled_segments_have_public_errors() {
    let db = Database::open_memory(&genesis(HashAlgorithm::Keccak256)).unwrap();
    let id = db.begin().unwrap();
    for invalid in [
        ImmutableDataRow::new(vec![]),
        ImmutableDataRow::new(vec![
            CellValue::from_u32(1),
            CellValue::from_bytes32([1; 32]),
            CellValue::from_bytes(&[]),
        ]),
    ] {
        assert!(matches!(
            db.immutable_data_append(id, "events", None, invalid),
            Err(ApiError::InvalidArgument { .. })
        ));
    }
    db.immutable_data_append(id, "events", Some(key(1)), row(1))
        .unwrap();
    assert!(matches!(
        db.immutable_data_truncate(id, "events", 2),
        Err(ApiError::InvalidArgument { .. })
    ));
    db.commit(id).unwrap();
    let id = db.begin().unwrap();
    assert!(matches!(
        db.immutable_data_truncate(id, "events", 0),
        Err(ApiError::InvalidArgument { .. })
    ));
    for options in [
        ImmutableDataReadOptions::columns(["missing"]),
        ImmutableDataReadOptions::columns(["height", "height"]),
        ImmutableDataReadOptions::columns(Vec::<String>::new()),
    ] {
        assert!(matches!(
            db.immutable_data_get("events", ordinal(0), &options),
            Err(ApiError::InvalidArgument { .. })
        ));
        assert!(matches!(
            db.immutable_data_rows_of("events", CommitId::new(1), &options),
            Err(ApiError::InvalidArgument { .. })
        ));
    }
    assert!(matches!(
        db.immutable_data_get("events", ordinal(u64::MAX), &all()),
        Err(ApiError::NotFound)
    ));
    db.immutable_data_append(id, "events", Some(key(2)), row(2))
        .unwrap();
    db.discard(id).unwrap();
    let id = db.begin().unwrap();
    assert_eq!(
        db.immutable_data_append(id, "events", Some(key(2)), row(2))
            .unwrap(),
        1
    );
    db.commit(id).unwrap();

    let mut disabled = genesis(HashAlgorithm::Keccak256);
    disabled.immutable_data = None;
    let dir = tempfile::tempdir().unwrap();
    let disabled = Database::open(dir.path(), &OpenConfig::new(disabled)).unwrap();
    assert!(!dir.path().join("immutable-data").exists());
    for db in [&db, &disabled] {
        assert!(matches!(
            db.immutable_data_schema("unknown"),
            Err(ApiError::NotFound)
        ));
        assert!(matches!(
            db.immutable_data_get("unknown", ordinal(0), &all()),
            Err(ApiError::NotFound)
        ));
        assert!(matches!(
            db.immutable_data_rows_of("unknown", CommitId::GENESIS, &all()),
            Err(ApiError::NotFound)
        ));
        let branch = db.begin().unwrap();
        assert!(matches!(
            db.immutable_data_append(branch, "unknown", None, row(1)),
            Err(ApiError::NotFound)
        ));
        assert!(matches!(
            db.immutable_data_truncate(branch, "unknown", 0),
            Err(ApiError::NotFound)
        ));
        db.discard(branch).unwrap();
    }
}

#[test]
fn supplied_stores_require_a_directory_and_recover_unpublished_file_tails() {
    let dir = tempfile::tempdir().unwrap();
    let config = OpenConfig::new(genesis(HashAlgorithm::Keccak256));
    let store = MemoryStore::new();
    assert!(matches!(
        Database::from_store(store.clone(), &config),
        Err(OpenError::InvalidConfig(_))
    ));
    assert!(
        store
            .begin_read()
            .unwrap()
            .get(golemdb_storage::Table("Superblock"), b"head")
            .unwrap()
            .is_none()
    );
    let config = config.with_immutable_data_directory(dir.path().join("files"));
    let info = {
        let db = Database::from_store(store.clone(), &config).unwrap();
        let id = db.begin().unwrap();
        db.immutable_data_append(id, "events", Some(key(1)), row(1))
            .unwrap();
        db.commit(id).unwrap();
        *db.info()
    };
    {
        let mut files = golemdb_immutable_data::ImmutableDataStorage::open(
            config.genesis.immutable_data.clone().unwrap(),
            info.genesis_id,
            dir.path().join("files"),
        )
        .unwrap();
        files.append("events", 2, &row(9)).unwrap();
        files.sync().unwrap();
    }
    let db = Database::from_store(store.clone(), &config).unwrap();
    assert_row(
        db.immutable_data_get("events", ordinal(0), &all()).unwrap(),
        1,
    );
    assert!(matches!(
        db.immutable_data_get("events", ordinal(1), &all()),
        Err(ApiError::NotFound)
    ));
    let id = db.begin().unwrap();
    assert_eq!(
        db.immutable_data_append(id, "events", None, row(2))
            .unwrap(),
        1
    );
    db.commit(id).unwrap();
    assert!(!dir.path().join("immutable-data").exists());
}

#[test]
fn failed_immutable_initialization_releases_directory_for_retry() {
    use golemdb_immutable_data::ImmutableDataStorageError;

    let dir = tempfile::tempdir().unwrap();
    let config = OpenConfig::new(genesis(HashAlgorithm::Keccak256))
        .with_immutable_data_directory(dir.path());
    let store = MemoryStore::new();
    let db = Database::from_store(store.clone(), &config).unwrap();
    let branch = db.begin().unwrap();
    db.immutable_data_append(branch, "events", Some(key(1)), row(1))
        .unwrap();
    db.commit(branch).unwrap();
    assert!(matches!(
        Database::from_store(store.clone(), &config),
        Err(OpenError::Internal { source }) if matches!(
            source.downcast_ref::<ImmutableDataStorageError>(),
            Some(ImmutableDataStorageError::Invalid(_))
        )
    ));
    drop(db);

    // Recovery fails after the API has obtained a reader from the opened storage.
    // Both reader and writer must be dropped so restoring the file allows retry.
    let offsets = dir.path().join("segment-events-0-2.off");
    let saved = std::fs::read(&offsets).unwrap();
    std::fs::remove_file(&offsets).unwrap();
    assert!(matches!(
        Database::from_store(store.clone(), &config),
        Err(OpenError::Internal { source }) if matches!(
            source.downcast_ref::<ImmutableDataStorageError>(),
            Some(ImmutableDataStorageError::Io(_))
        )
    ));
    std::fs::write(offsets, saved).unwrap();
    let db = Database::from_store(store, &config).unwrap();
    assert_row(
        db.immutable_data_get("events", ImmutableDataAddress::Key(key(1)), &all())
            .unwrap(),
        1,
    );
}

// Pause after acquiring the read snapshot, so another clone can commit before
// the API reads head and metadata. Both must still describe the original snapshot.
#[derive(Clone)]
struct PausingStore<S> {
    store: S,
    pause: std::sync::Arc<std::sync::Mutex<Option<ReadPause>>>,
}
type ReadPause = (
    std::sync::mpsc::SyncSender<()>,
    std::sync::mpsc::Receiver<()>,
);
impl<S: Store> Store for PausingStore<S> {
    type Read<'a>
        = S::Read<'a>
    where
        Self: 'a;
    type Write<'a>
        = S::Write<'a>
    where
        Self: 'a;
    fn max_key_size(&self) -> usize {
        self.store.max_key_size()
    }
    fn max_value_size(&self) -> usize {
        self.store.max_value_size()
    }
    fn begin_read(&self) -> golemdb_storage::Result<Self::Read<'_>> {
        let snapshot = self.store.begin_read()?;
        let pause = self.pause.lock().unwrap().take();
        if let Some((entered, resume)) = pause {
            entered.send(()).unwrap();
            resume
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
        }
        Ok(snapshot)
    }
    fn begin_write(&self) -> golemdb_storage::Result<Self::Write<'_>> {
        self.store.begin_write()
    }
}

#[test]
fn committed_reads_use_head_and_metadata_from_one_snapshot() {
    for by_commit in [false, true] {
        let pause = std::sync::Arc::new(std::sync::Mutex::new(None));
        let dir = tempfile::tempdir().unwrap();
        let db = Database::from_store(
            PausingStore {
                store: MemoryStore::new(),
                pause: pause.clone(),
            },
            &OpenConfig::new(genesis(HashAlgorithm::Keccak256))
                .with_immutable_data_directory(dir.path()),
        )
        .unwrap();
        let branch = db.begin().unwrap();
        db.immutable_data_append(branch, "events", Some(key(1)), row(1))
            .unwrap();
        let reader = db.clone();
        let (entered, waiting) = std::sync::mpsc::sync_channel(0);
        let (resume, paused) = std::sync::mpsc::sync_channel(0);
        *pause.lock().unwrap() = Some((entered, paused));
        let reading = std::thread::spawn(move || {
            if by_commit {
                reader.immutable_data_rows_of("events", CommitId::new(1), &all())
            } else {
                reader
                    .immutable_data_get("events", ordinal(0), &all())
                    .map(|row| vec![row])
            }
        });
        waiting
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        db.commit(branch).unwrap();
        resume.send(()).unwrap();
        let result = reading.join().unwrap();
        if by_commit {
            assert!(
                matches!(result, Err(ApiError::CommitUnavailable { head, .. }) if head == CommitId::GENESIS)
            );
        } else {
            assert!(matches!(result, Err(ApiError::NotFound)));
        }
        assert_row(
            db.immutable_data_get("events", ordinal(0), &all()).unwrap(),
            1,
        );
    }
}

#[test]
fn reads_before_the_pruning_window_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let config =
        OpenConfig::new(genesis(HashAlgorithm::Keccak256)).with_pruning(PruningConfig::new(1));
    let db = Database::open(dir.path(), &config).unwrap();
    for n in 1..=3 {
        let id = db.begin().unwrap();
        db.immutable_data_append(id, "events", Some(key(n)), row(n))
            .unwrap();
        db.commit(id).unwrap();
    }
    // Head 3 with a window of 1 serves commits 2 and 3; commit 1 appended row 0.
    assert!(matches!(
        db.immutable_data_get("events", ordinal(0), &all()),
        Err(ApiError::Pruned)
    ));
    assert!(matches!(
        db.immutable_data_get("events", ImmutableDataAddress::Key(key(1)), &all()),
        Err(ApiError::NotFound)
    ));
    assert!(matches!(
        db.immutable_data_rows_of("events", CommitId::new(1), &all()),
        Err(ApiError::Pruned)
    ));
    assert_row(
        db.immutable_data_get("events", ordinal(1), &all()).unwrap(),
        2,
    );
    assert_eq!(
        db.immutable_data_rows_of("events", CommitId::new(2), &all())
            .unwrap(),
        [row(2)]
    );
}

#[test]
fn publication_prunes_rows_before_the_segment_floor() {
    use golemdb_immutable_data::metadata;

    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::new();
    let config = OpenConfig::new(genesis(HashAlgorithm::Keccak256))
        .with_immutable_data_directory(dir.path())
        .with_pruning(PruningConfig::new(1));
    let db = Database::from_store(store.clone(), &config).unwrap();
    let head = 9;
    for n in 1..=head {
        let id = db.begin().unwrap();
        db.immutable_data_append(id, "events", Some(key(n as u8)), row(n as u8))
            .unwrap();
        db.commit(id).unwrap();
    }
    let tx = store.begin_read().unwrap();
    // A window of 1 keeps the head and the commit before it.
    let floor = metadata::floor(&tx, 0, head).unwrap();
    assert_eq!(floor, head - 1);
    // Commit n appended row n - 1. The last range before the floor stays.
    assert_eq!(metadata::commit_range(&tx, 0, 1).unwrap(), None);
    assert_eq!(metadata::ordinal_for_key(&tx, 0, key(1)).unwrap(), None);
    assert_eq!(
        metadata::commit_range(&tx, 0, floor - 1).unwrap(),
        Some(floor - 2..floor - 1)
    );
    assert_eq!(
        metadata::ordinal_for_key(&tx, 0, key(floor as u8 - 1)).unwrap(),
        None
    );
    assert_eq!(
        metadata::ordinal_for_key(&tx, 0, key(floor as u8)).unwrap(),
        Some(floor - 1)
    );
    drop(tx);
    // Commit 1's file went once the floor passed its span; the newest stays.
    assert!(!dir.path().join("segment-events-0-2.jar").exists());
    let newest = head / 2 * 2;
    assert!(
        dir.path()
            .join(format!("segment-events-{newest}-{}.jar", newest + 2))
            .exists()
    );
    drop(db);
    // Reopening recovers from the pruned metadata and files.
    let db = Database::from_store(store, &config).unwrap();
    assert!(matches!(
        db.immutable_data_get("events", ordinal(0), &all()),
        Err(ApiError::Pruned)
    ));
    assert_row(
        db.immutable_data_get("events", ordinal(head - 1), &all())
            .unwrap(),
        head as u8,
    );
}

#[test]
fn segments_are_pruned_by_their_own_retention() {
    use golemdb_immutable_data::metadata;

    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::new();
    let config = OpenConfig::new(genesis(HashAlgorithm::Keccak256))
        .with_immutable_data_directory(dir.path())
        .with_pruning(
            PruningConfig::new(1).with_segment_retention("events", SegmentRetention::All),
        );
    let db = Database::from_store(store.clone(), &config).unwrap();
    let receipt = |n: u8| ImmutableDataRow::new(vec![CellValue::from_bytes(&[n])]);
    for n in 1..=9 {
        let id = db.begin().unwrap();
        db.immutable_data_append(id, "events", Some(key(n)), row(n))
            .unwrap();
        db.immutable_data_append(id, "receipts", None, receipt(n))
            .unwrap();
        db.commit(id).unwrap();
    }
    let tx = store.begin_read().unwrap();
    assert_eq!(metadata::floor(&tx, 0, 9).unwrap(), 0);
    // Receipts follow the default window of 1.
    assert_eq!(metadata::floor(&tx, 1, 9).unwrap(), 8);
    drop(tx);
    assert!(!dir.path().join("segment-receipts-0-2.jar").exists());
    assert!(matches!(
        db.immutable_data_get("receipts", ordinal(0), &all()),
        Err(ApiError::Pruned)
    ));
    assert_eq!(
        db.immutable_data_get("receipts", ordinal(8), &all())
            .unwrap(),
        receipt(9)
    );
    assert!(dir.path().join("segment-events-0-2.jar").exists());
    assert_row(
        db.immutable_data_get("events", ordinal(0), &all()).unwrap(),
        1,
    );
    assert_row(
        db.immutable_data_get("events", ImmutableDataAddress::Key(key(1)), &all())
            .unwrap(),
        1,
    );
}

#[test]
fn segment_retention_must_name_a_segment_and_cover_min_retention() {
    let dir = tempfile::tempdir().unwrap();
    let mut genesis = genesis(HashAlgorithm::Keccak256);
    genesis.min_retention = 4;
    for (pruning, message) in [
        (
            PruningConfig::new(4).with_segment_retention("unknown", SegmentRetention::All),
            "undeclared immutable segment unknown",
        ),
        (
            PruningConfig::new(4).with_segment_retention("events", SegmentRetention::Window(3)),
            "segment events window 3 is below",
        ),
    ] {
        let config = OpenConfig::new(genesis.clone())
            .with_immutable_data_directory(dir.path())
            .with_pruning(pruning);
        assert!(matches!(
            Database::from_store(MemoryStore::new(), &config),
            Err(OpenError::InvalidConfig(error)) if error.contains(message)
        ));
    }
}

/// Reads accept exactly the commits and ordinals `retention` reports.
fn assert_retention_matches_reads(db: &Database) {
    let retention = db.retention().unwrap();
    let head = db.head().unwrap();
    assert_eq!(*retention.state.end(), head);
    for commit in (0..=head.get()).map(CommitId::new) {
        let get = RecordOp::get(RecordKey([0x42; 32]), Budget::Unlimited);
        let refused = matches!(
            db.get(ReadTarget::Commit(commit), get).into_result(),
            Err(ApiError::CommitOutsideHistory { .. })
        );
        assert_eq!(
            refused,
            !retention.state.contains(&commit),
            "state at {commit:?}"
        );
    }
    for (name, segment) in &retention.segments {
        assert_eq!(*segment.commits.end(), head);
        for commit in (0..=head.get()).map(CommitId::new) {
            let rows = db.immutable_data_rows_of(name, commit, &all());
            assert_eq!(
                rows.is_ok(),
                segment.commits.contains(&commit),
                "{name} {commit:?}"
            );
        }
        for n in 0..=segment.ordinals.end {
            let row = db.immutable_data_get(name, ordinal(n), &all());
            assert_eq!(row.is_ok(), segment.ordinals.contains(&n), "{name} row {n}");
        }
    }
}

#[test]
fn retention_reports_what_reads_accept() {
    let dir = tempfile::tempdir().unwrap();
    let store = MemoryStore::new();
    let open = |pruning: Option<PruningConfig>| {
        let mut config = OpenConfig::new(genesis(HashAlgorithm::Keccak256))
            .with_immutable_data_directory(dir.path());
        config.pruning = pruning;
        Database::from_store(store.clone(), &config).unwrap()
    };
    let segment = |commits, ordinals| RetainedSegment { commits, ordinals };
    let commits = |start, head| CommitId::new(start)..=CommitId::new(head);
    let keep_events =
        |window| PruningConfig::new(window).with_segment_retention("events", SegmentRetention::All);

    let db = open(Some(keep_events(1)));
    assert_eq!(
        db.retention().unwrap(),
        Retention {
            state: commits(0, 0),
            segments: ["events", "receipts"]
                .map(|name| (name.into(), segment(commits(0, 0), 0..0)))
                .into(),
        }
    );
    for n in 1..=4 {
        let id = db.begin().unwrap();
        db.immutable_data_append(id, "events", None, row(n))
            .unwrap();
        let receipt = ImmutableDataRow::new(vec![CellValue::from_bytes(&[n])]);
        db.immutable_data_append(id, "receipts", None, receipt)
            .unwrap();
        db.commit(id).unwrap();
    }
    let retention = db.retention().unwrap();
    assert_eq!(retention.state, commits(3, 4));
    assert_eq!(retention.segments["events"], segment(commits(0, 4), 0..4));
    assert_eq!(retention.segments["receipts"], segment(commits(3, 4), 2..4));
    assert_retention_matches_reads(&db);

    // Commits without rows leave the receipts window empty.
    for _ in 5..=6 {
        db.commit(db.begin().unwrap()).unwrap();
    }
    let retention = db.retention().unwrap();
    assert_eq!(retention.segments["receipts"], segment(commits(5, 6), 4..4));
    assert_retention_matches_reads(&db);
    drop(db);

    // A wider window, or none, brings no pruned rows back.
    for pruning in [Some(keep_events(4)), None] {
        let db = open(pruning);
        let retention = db.retention().unwrap();
        assert_eq!(retention.segments["receipts"], segment(commits(5, 6), 4..4));
        assert_retention_matches_reads(&db);
    }
}

#[test]
fn retention_without_segments_or_pruning_covers_all_history() {
    let mut genesis = genesis(HashAlgorithm::Keccak256);
    genesis.immutable_data = None;
    let db = Database::open_memory(&genesis).unwrap();
    let head = db.commit(db.begin().unwrap()).unwrap();
    assert_eq!(
        db.retention().unwrap(),
        Retention {
            state: CommitId::GENESIS..=head,
            segments: BTreeMap::new(),
        }
    );
}
