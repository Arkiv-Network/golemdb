#[path = "immutable_storage/contract.rs"]
mod contract;

use golemdb_branch::{Branches, CommitId, Roots, write_head};
use golemdb_cells::{CellType, CellValue, Width};
use golemdb_immutable_data::{
    ImmutableDataOrdinal as Ordinal, ImmutableDataSegmentId as SegmentId, metadata, *,
};
use golemdb_merkle::{Keccak256Hasher, RootRef};
use golemdb_storage::{ReadTransaction, Store, Table, WriteTransaction};
use golemdb_storage_mdbx::MdbxStore;

fn config() -> ImmutableDataConfig {
    ImmutableDataConfig::new(
        3,
        vec![ImmutableDataSegment {
            name: "events".into(),
            columns: vec![
                ImmutableDataColumn::new("height").with_type(CellType::Uint(Width::W8)),
                ImmutableDataColumn::new("payload"),
            ],
            compression: ImmutableDataCompression::Zstd,
        }],
    )
}
fn row(height: u64) -> ImmutableDataRow {
    ImmutableDataRow::new(vec![
        CellValue::from_u64(height),
        CellValue::from_bytes(b"event"),
    ])
}

#[test]
fn committed_reads_route_sparse_shards_from_their_snapshot() {
    fn check(store: impl Store) {
        let dir = tempfile::tempdir().unwrap();
        let mut storage = ImmutableDataStorage::open(config(), [9; 32], dir.path()).unwrap();
        let reader = storage.reader();
        let mut snapshots = Vec::new();
        let mut end = 0;
        // span=3: include commit zero, exact boundaries, missing boundaries,
        // multiple batches per shard, and several entirely empty spans.
        for (commit, count) in [(0, 2), (2, 1), (3, 2), (5, 1), (22, 2), (23, 2)] {
            let mut tx = store.begin_write().unwrap();
            for ordinal in end..end + count {
                storage.append("events", commit, &row(ordinal)).unwrap();
                metadata::bind_key(
                    &mut tx,
                    SegmentId(0),
                    ImmutableDataKey([ordinal as u8; 32]),
                    Ordinal(ordinal),
                )
                .unwrap();
            }
            metadata::record_commit_range(
                &mut tx,
                SegmentId(0),
                commit,
                Ordinal(end)..Ordinal(end + count),
            )
            .unwrap();
            storage.sync().unwrap();
            tx.commit().unwrap();
            end += count;
            snapshots.push((store.begin_read().unwrap(), commit, end));
        }
        // All physical configurations now include later appends. Older database
        // snapshots must still route correctly and hide those later rows/keys.
        for (tx, commit, end) in snapshots {
            for ordinal in 0..end {
                for address in [
                    ImmutableDataAddress::Ordinal(Ordinal(ordinal)),
                    ImmutableDataAddress::Key(ImmutableDataKey([ordinal as u8; 32])),
                ] {
                    assert_eq!(
                        reader
                            .get(
                                &tx,
                                commit + 100,
                                0,
                                "events",
                                address,
                                &ImmutableDataReadOptions::all()
                            )
                            .unwrap(),
                        row(ordinal),
                    );
                }
            }
            for address in [
                ImmutableDataAddress::Ordinal(Ordinal(end)),
                ImmutableDataAddress::Key(ImmutableDataKey([end as u8; 32])),
            ] {
                assert!(matches!(
                    reader.get(
                        &tx,
                        commit + 100,
                        0,
                        "events",
                        address,
                        &ImmutableDataReadOptions::all()
                    ),
                    Err(ImmutableDataStorageError::NotFound),
                ));
            }
        }
    }
    check(golemdb_storage::MemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    check(MdbxStore::open(dir.path()).unwrap());
}

#[test]
fn caller_publishes_key_and_range_metadata_and_rolls_back_files_explicitly() {
    let dir = tempfile::tempdir().unwrap();
    let kv = dir.path().join("kv");
    let files = dir.path().join("files");
    let options = ImmutableDataReadOptions::columns(["payload", "height"]);
    {
        let store = MdbxStore::open(&kv).unwrap();
        let mut storage = ImmutableDataStorage::open(config(), [9; 32], &files).unwrap();
        for height in 10..12 {
            storage.append("events", 1, &row(height)).unwrap();
        }
        storage.sync().unwrap();
        let mut tx = store.begin_write().unwrap();
        storage
            .bind_key(&mut tx, "events", ImmutableDataKey([1; 32]), Ordinal(0))
            .unwrap();
        storage
            .record_commit_range(&mut tx, "events", 1, Ordinal(0)..Ordinal(2))
            .unwrap();
        tx.put(Table("CallerState"), b"published", &1u64.to_be_bytes())
            .unwrap();
        tx.commit().unwrap();
        let old = store.begin_read().unwrap();
        let original_end = storage.end_ordinal("events").unwrap();
        // A caller may append into several files before publication fails.
        storage.append("events", 2, &row(12)).unwrap();
        storage.append("events", 7, &row(13)).unwrap();
        storage.sync().unwrap();
        let mut tx = store.begin_write().unwrap();
        storage
            .bind_key(&mut tx, "events", ImmutableDataKey([2; 32]), Ordinal(2))
            .unwrap();
        storage
            .record_commit_range(&mut tx, "events", 2, Ordinal(2)..Ordinal(3))
            .unwrap();
        storage
            .record_commit_range(&mut tx, "events", 7, Ordinal(3)..Ordinal(4))
            .unwrap();
        tx.put(Table("CallerState"), b"published", &7u64.to_be_bytes())
            .unwrap();
        drop(tx); // simulate publication abort
        assert_eq!(
            metadata::ordinal_for_key(&old, SegmentId(0), ImmutableDataKey([2; 32])).unwrap(),
            None
        );
        assert_eq!(metadata::commit_range(&old, SegmentId(0), 2).unwrap(), None);
        assert_eq!(
            old.get(Table("CallerState"), b"published").unwrap(),
            Some(1u64.to_be_bytes().to_vec())
        );
        // Physical rows remain readable until the caller rolls them back.
        assert_eq!(
            storage
                .get("events", Ordinal(3), &options)
                .unwrap()
                .get::<u64>("height")
                .unwrap(),
            13
        );
        storage.truncate("events", original_end).unwrap();
        storage.sync().unwrap();
        assert!(matches!(
            storage.get("events", Ordinal(2), &options),
            Err(ImmutableDataStorageError::NotFound)
        ));
        assert_eq!(
            storage.rows_of(&old, "events", 1, &options).unwrap().len(),
            2
        );
        assert!(old.get(Table("Superblock"), b"head").unwrap().is_none());
    }
    {
        let store = MdbxStore::open(&kv).unwrap();
        let mut storage = ImmutableDataStorage::open(config(), [9; 32], &files).unwrap();
        let tx = store.begin_read().unwrap();
        assert_eq!(storage.end_ordinal("events").unwrap(), Ordinal(2));
        assert_eq!(
            storage
                .get_by_key(&tx, "events", ImmutableDataKey([1; 32]), &options)
                .unwrap()
                .get::<u64>("height")
                .unwrap(),
            10
        );
        assert_eq!(
            storage.rows_of(&tx, "events", 1, &options).unwrap().len(),
            2
        );
        assert!(
            storage
                .rows_of(&tx, "events", 2, &options)
                .unwrap()
                .is_empty()
        );
        drop(tx);
        assert_eq!(storage.append("events", 2, &row(22)).unwrap(), Ordinal(2));
        storage.sync().unwrap();
        let mut tx = store.begin_write().unwrap();
        storage
            .bind_key(&mut tx, "events", ImmutableDataKey([2; 32]), Ordinal(2))
            .unwrap();
        storage
            .record_commit_range(&mut tx, "events", 2, Ordinal(2)..Ordinal(3))
            .unwrap();
        tx.commit().unwrap();
    }
    let store = MdbxStore::open(&kv).unwrap();
    let tx = store.begin_read().unwrap();
    let storage = ImmutableDataStorage::open(config(), [9; 32], &files).unwrap();
    assert_eq!(
        storage
            .get_by_key(&tx, "events", ImmutableDataKey([2; 32]), &options)
            .unwrap()
            .get::<u64>("height")
            .unwrap(),
        22
    );
    assert_eq!(
        metadata::commit_range(&tx, SegmentId(0), 2).unwrap(),
        Some(Ordinal(2)..Ordinal(3))
    );
}

#[test]
fn builder_recovers_tail_and_staging_uses_published_mdbx_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStore::open(dir.path().join("kv")).unwrap();
    let mut files =
        ImmutableDataStorage::open(config(), [9; 32], dir.path().join("files")).unwrap();
    files.append("events", 1, &row(10)).unwrap();
    files.sync().unwrap();
    let mut tx = store.begin_write().unwrap();
    files
        .bind_key(&mut tx, "events", ImmutableDataKey([1; 32]), Ordinal(0))
        .unwrap();
    files
        .record_commit_range(&mut tx, "events", 1, Ordinal(0)..Ordinal(1))
        .unwrap();
    let empty = Roots {
        state: RootRef::Empty,
        index: RootRef::Empty,
    };
    write_head(&mut tx, CommitId::new(3), &empty, &Keccak256Hasher).unwrap();
    golemdb_pruning::Pruner::initialize(&mut tx).unwrap();
    tx.commit().unwrap();
    // A physical tail is not publication. The branch must not allocate from it.
    files.append("events", 4, &row(99)).unwrap();
    files.sync().unwrap();
    drop(files);
    let files = ImmutableDataStorage::open(config(), [9; 32], dir.path().join("files")).unwrap();
    let reader = files.reader();
    let branches = Branches::new(store.clone(), Keccak256Hasher, Some(files), None).unwrap();
    let id = branches.begin().unwrap();
    assert_eq!(
        branches
            .immutable_data_append(id, "events", Some(ImmutableDataKey([2; 32])), row(11))
            .unwrap(),
        Ordinal(1)
    );
    branches.seal(id).unwrap();
    assert_eq!(
        branches
            .immutable_data_append(id, "events", None, row(12))
            .unwrap(),
        Ordinal(2)
    );
    assert!(matches!(
        reader.get(
            &store.begin_read().unwrap(),
            3,
            0,
            "events",
            golemdb_immutable_data::ImmutableDataAddress::Ordinal(Ordinal(1)),
            &ImmutableDataReadOptions::all()
        ),
        Err(ImmutableDataStorageError::NotFound)
    ));
    branches
        .immutable_data_truncate(id, "events", Ordinal(1))
        .unwrap();
    branches.discard(id).unwrap();
    let tx = store.begin_read().unwrap();
    assert_eq!(
        metadata::end_ordinal_at(&tx, SegmentId(0), 3).unwrap(),
        Ordinal(1)
    );
    assert_eq!(
        metadata::ordinal_for_key(&tx, SegmentId(0), ImmutableDataKey([2; 32])).unwrap(),
        None
    );
    assert_eq!(branches.head().unwrap().get(), 3);
    drop(tx);
    drop(branches);
    drop(reader);
    let files = ImmutableDataStorage::open(config(), [9; 32], dir.path().join("files")).unwrap();
    assert_eq!(files.end_ordinal("events").unwrap(), Ordinal(1));
}

#[test]
fn opening_recovers_from_the_history_floor() {
    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStore::open(dir.path().join("kv")).unwrap();
    let mut files =
        ImmutableDataStorage::open(config(), [9; 32], dir.path().join("files")).unwrap();
    files.append("events", 1, &row(10)).unwrap();
    files.append("events", 4, &row(11)).unwrap();
    files.sync().unwrap();
    let mut tx = store.begin_write().unwrap();
    files
        .record_commit_range(&mut tx, "events", 1, Ordinal(0)..Ordinal(1))
        .unwrap();
    files
        .record_commit_range(&mut tx, "events", 4, Ordinal(1)..Ordinal(2))
        .unwrap();
    let empty = Roots {
        state: RootRef::Empty,
        index: RootRef::Empty,
    };
    write_head(&mut tx, CommitId::new(4), &empty, &Keccak256Hasher).unwrap();
    // The history floor is 4, so immutable rows of commits before it may be
    // pruned, and commit 1's span (0..3) goes.
    tx.put(Table("Superblock"), b"history_floor", &4u64.to_be_bytes())
        .unwrap();
    tx.commit().unwrap();
    drop(files);
    let files = ImmutableDataStorage::open(config(), [9; 32], dir.path().join("files")).unwrap();
    Branches::new(store, Keccak256Hasher, Some(files), None).unwrap();
    let span = |start: u64| {
        dir.path()
            .join("files")
            .join(format!("segment-events-{start}-{}.jar", start + 3))
    };
    assert!(!span(0).exists());
    assert!(span(3).exists());
}
