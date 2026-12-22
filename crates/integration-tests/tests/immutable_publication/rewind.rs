use super::*;

#[test]
fn empty_current_shard_follows_head_even_when_no_ordinals_change() {
    let _files = FILE_TESTS.read().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStore::open(dir.path().join("kv")).unwrap();
    seed(&store);
    let files = dir.path().join("files");
    let open = || {
        let storage = ImmutableDataStorage::open(config(), [7; 32], &files).unwrap();
        Branches::new(store.clone(), Keccak256Hasher, Some(storage), None).unwrap()
    };
    let shard =
        |name: &str, start: u64| files.join(format!("segment-{name}-{start}-{}.jar", start + 2));
    let mut branches = open();
    assert!(shard("events", 0).is_file());
    assert!(shard("receipts", 0).is_file());
    commit_row(&branches, 1);
    for n in 2..=6 {
        assert_eq!(branches.commit(branches.begin().unwrap()).unwrap().get(), n);
        let current = n / 2 * 2;
        for start in (0..=current).step_by(2) {
            assert_eq!(
                shard("events", start).exists(),
                start == 0 || start == current
            );
            assert_eq!(shard("receipts", start).exists(), start == current);
        }
    }
    // Both segments need a new current file, even though neither lost rows.
    branches.rewind(CommitId::new(3)).unwrap();
    for name in ["events", "receipts"] {
        assert!(!shard(name, 6).exists());
        assert_eq!(shard(name, 2).metadata().unwrap().len(), 0);
    }
    drop(branches);
    let branches = open();
    let id = branches.begin().unwrap();
    for (name, ordinal) in [("events", 1), ("receipts", 0)] {
        assert_eq!(
            branches
                .immutable_data_append(id, name, None, row(4))
                .unwrap(),
            ordinal
        );
    }
    branches.commit(id).unwrap();
    assert!(shard("events", 0).is_file());
    for name in ["events", "receipts"] {
        assert!(!shard(name, 2).exists());
        assert!(shard(name, 4).is_file());
    }
}

#[test]
fn rewind_to_empty_span_after_pruning_preserves_nonzero_ordinal() {
    use golemdb_pruning::{PruningConfig, SegmentRetention};

    let _files = FILE_TESTS.read().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStore::open(dir.path().join("kv")).unwrap();
    seed(&store);
    let files = dir.path().join("files");
    let open = || {
        let mut cfg = config();
        cfg.shard_span = 50;
        let storage = ImmutableDataStorage::open(cfg, [7; 32], &files).unwrap();
        let reader = storage.reader();
        // Only events can lose the predecessor shard. State still covers genesis.
        let pruning = Some(
            PruningConfig::new(100).with_segment_retention("events", SegmentRetention::Window(20)),
        );
        let branches =
            Branches::new(store.clone(), Keccak256Hasher, Some(storage), pruning).unwrap();
        (branches, reader)
    };
    let (mut branches, mut reader) = open();
    for n in 1..=49 {
        commit_row(&branches, n);
    }
    for _ in 50..=70 {
        branches.commit(branches.begin().unwrap()).unwrap();
    }
    assert_eq!(commit_row(&branches, 71).get(), 71);
    assert!(!files.join("segment-events-0-50.jar").exists());
    let current = files.join("segment-events-50-100.jar");
    assert!(current.metadata().unwrap().len() > 0);
    branches.rewind(CommitId::new(70)).unwrap();
    assert_eq!(current.metadata().unwrap().len(), 0);
    let tx = store.begin_read().unwrap();
    assert_eq!(metadata::floor(&tx, 0, 70).unwrap(), 51);
    assert_eq!(metadata::floor(&tx, 1, 70).unwrap(), 0);
    assert_eq!(metadata::end_ordinal_at(&tx, 0, 70).unwrap(), 49);
    assert_eq!(metadata::commit_range(&tx, 0, 70).unwrap(), None);
    assert_eq!(metadata::ordinal_for_key(&tx, 0, key(71)).unwrap(), None);
    drop(tx);
    // Reuse the ordinal both immediately and after recovering the empty shard.
    for reopen in [false, true] {
        if reopen {
            drop(branches);
            drop(reader);
            (branches, reader) = open();
        }
        let id = branches.begin().unwrap();
        assert_eq!(
            branches
                .immutable_data_append(id, "events", Some(key(71)), row(99))
                .unwrap(),
            49
        );
        assert_eq!(branches.commit(id).unwrap().get(), 71);
        assert_eq!(number(&store, &reader, 49), 99);
        branches.rewind(CommitId::new(70)).unwrap();
        assert_eq!(current.metadata().unwrap().len(), 0);
    }
}

fn sparse_rewind(store: impl Store + Clone, directory: Option<&Path>) {
    seed(&store);
    let mut config = config();
    config.shard_span = 4;
    let mut untouched = config.segments[0].clone();
    untouched.name = "untouched".into();
    config.segments.push(untouched);
    let open = || match directory {
        Some(path) => ImmutableDataStorage::open(config.clone(), [7; 32], path).unwrap(),
        None => ImmutableDataStorage::in_memory(config.clone(), [7; 32]).unwrap(),
    };
    let storage = open();
    let mut reader = storage.reader();
    let mut branches = Branches::new(store.clone(), Keccak256Hasher, Some(storage), None).unwrap();
    for commit in 1..=6 {
        let branch = branches.begin().unwrap();
        if commit != 2 && commit != 6 {
            let bound = if commit == 4 { key(1) } else { key(commit) };
            branches
                .immutable_data_append(branch, "events", Some(bound), row(commit.into()))
                .unwrap();
            branches
                .immutable_data_append(branch, "receipts", None, row(commit.into()))
                .unwrap();
        }
        assert_eq!(branches.commit(branch).unwrap().get(), u64::from(commit));
    }
    let stale = branches.begin().unwrap();
    branches.seal(stale).unwrap();
    let target = CommitId::new(2); // No appends: inherit commit 1's boundary.
    let shard_size = |path: &Path| {
        std::fs::metadata(path.join("segment-events-0-4.jar"))
            .unwrap()
            .len()
    };
    let original_size = directory.map(shard_size);
    assert_eq!(branches.rewind(target).unwrap(), target);
    if let Some(path) = directory {
        // Verify physical cleanup before reopening can repair any leftovers.
        assert!(shard_size(path) < original_size.unwrap());
        assert!(!path.join("segment-events-4-8.jar").exists());
    }
    assert!(matches!(
        branches.commit(stale),
        Err(BranchError::HandleInvalid)
    ));
    let verify = |reader: &ImmutableDataReader| {
        assert_eq!(number(&store, reader, 0), 1);
        let tx = store.begin_read().unwrap();
        assert_eq!(read_head(&tx).unwrap(), target);
        for segment in 0..2 {
            assert_eq!(metadata::end_ordinal_at(&tx, segment, 6).unwrap(), 1);
            assert_eq!(metadata::commit_range(&tx, segment, 3).unwrap(), None);
        }
        // A reused key loses its binding; rewind never restores old bindings.
        assert_eq!(metadata::ordinal_for_key(&tx, 0, key(1)).unwrap(), None);
        assert_eq!(metadata::ordinal_for_key(&tx, 0, key(3)).unwrap(), None);
        assert_eq!(metadata::key_for_ordinal(&tx, 0, 1).unwrap(), None);
        for segment in ["events", "receipts", "untouched"] {
            assert!(
                reader
                    .rows_of(&tx, 0..=2, segment, 2, &ImmutableDataReadOptions::all())
                    .unwrap()
                    .is_empty()
            );
            assert!(matches!(
                reader.get(
                    &tx,
                    0..=2,
                    segment,
                    ImmutableDataAddress::Ordinal(1),
                    &ImmutableDataReadOptions::all()
                ),
                Err(ImmutableDataStorageError::NotFound)
            ));
            assert!(matches!(
                reader.rows_of(&tx, 0..=2, segment, 3, &ImmutableDataReadOptions::all()),
                Err(ImmutableDataStorageError::CommitUnavailable { .. })
            ));
        }
    };
    verify(&reader);
    if directory.is_some() {
        // Reopening twice must not resurrect the truncated tail or its bindings.
        for _ in 0..2 {
            drop(branches);
            drop(reader);
            let storage = open();
            reader = storage.reader();
            branches = Branches::new(store.clone(), Keccak256Hasher, Some(storage), None).unwrap();
            verify(&reader);
        }
    }
    let replacement = branches.begin().unwrap();
    assert_eq!(
        branches
            .immutable_data_append(replacement, "events", Some(key(3)), row(99))
            .unwrap(),
        1
    );
    assert_eq!(branches.commit(replacement).unwrap().get(), 3);
    assert_eq!(number(&store, &reader, 1), 99);
    assert_eq!(
        read(
            &store,
            &reader,
            "events",
            ImmutableDataAddress::Key(key(3)),
            &ImmutableDataReadOptions::all()
        )
        .unwrap()
        .get::<u64>("number")
        .unwrap(),
        99
    );
    assert_eq!(
        rows_of(
            &store,
            &reader,
            "events",
            CommitId::new(3),
            &ImmutableDataReadOptions::all()
        )
        .unwrap()
        .len(),
        1
    );
    branches.rewind(CommitId::GENESIS).unwrap();
    assert!(matches!(
        read(
            &store,
            &reader,
            "events",
            ImmutableDataAddress::Ordinal(0),
            &ImmutableDataReadOptions::all()
        ),
        Err(BranchError::ImmutableData(
            ImmutableDataStorageError::NotFound
        ))
    ));
    assert_eq!(commit_row(&branches, 8).get(), 1);
    assert_eq!(number(&store, &reader, 0), 8);
}

#[test]
fn rewind_sparse_segments_reuses_keys_and_ordinals() {
    let _files = FILE_TESTS.read().unwrap();
    sparse_rewind(MemoryStore::new(), None);
    let dir = tempfile::tempdir().unwrap();
    sparse_rewind(
        MdbxStore::open(dir.path().join("kv")).unwrap(),
        Some(&dir.path().join("files")),
    );
}

#[test]
fn rewind_respects_the_highest_segment_floor_after_pruning_is_disabled() {
    use golemdb_pruning::{PruningConfig, PruningError, SegmentRetention};

    let _files = FILE_TESTS.read().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStore::open(dir.path().join("kv")).unwrap();
    seed(&store);
    let open = |pruning| {
        let storage =
            ImmutableDataStorage::open(config(), [7; 32], dir.path().join("files")).unwrap();
        Branches::new(store.clone(), Keccak256Hasher, Some(storage), pruning).unwrap()
    };
    let branches = open(Some(
        PruningConfig::new(10)
            .with_segment_retention("events", SegmentRetention::All)
            .with_segment_retention("receipts", SegmentRetention::Window(2)),
    ));
    for n in 1..=6 {
        let id = branches.begin().unwrap();
        for segment in ["events", "receipts"] {
            branches
                .immutable_data_append(id, segment, None, row(n))
                .unwrap();
        }
        branches.commit(id).unwrap();
    }
    drop(branches);

    // State and events still cover genesis. Receipts only cover commits 4..=6.
    let mut branches = open(None);
    let id = branches.begin().unwrap();
    assert!(matches!(
        branches.rewind(3.into()),
        Err(BranchError::Pruning(PruningError::RewindPruned {
            requested: 3,
            earliest: 4
        }))
    ));
    assert_eq!(branches.head().unwrap().get(), 6);
    branches.branch_info(id).unwrap();
    branches.rewind(4.into()).unwrap();
    drop(branches);

    let branches = open(None);
    assert_eq!(branches.head().unwrap().get(), 4);
    let tx = store.begin_read().unwrap();
    assert_eq!(metadata::floor(&tx, 0, 4).unwrap(), 0);
    assert_eq!(metadata::floor(&tx, 1, 4).unwrap(), 4);
}

#[test]
fn rewind_resolves_abort_published_error_and_unresolved_commit() {
    for mode in 0..=5 {
        let store = fault_store(MemoryStore::new());
        seed(&store);
        let storage = ImmutableDataStorage::in_memory(config(), [7; 32]).unwrap();
        let reader = storage.reader();
        let mut branches =
            Branches::new(store.clone(), Keccak256Hasher, Some(storage), None).unwrap();
        commit_row(&branches, 1);
        commit_row(&branches, 2);
        let stale = branches.begin().unwrap();
        store.faults.range_prefix_scans.store(0, Ordering::SeqCst);
        store.faults.mode.store(mode, Ordering::SeqCst);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            branches.rewind(CommitId::new(1))
        }));
        match mode {
            1 => {
                assert!(matches!(outcome.unwrap(), Err(BranchError::Storage(_))));
                assert_eq!(branches.head().unwrap().get(), 2);
                assert_eq!(number(&store, &reader, 1), 2);
                assert!(branches.branch_info(stale).is_ok());
            }
            0 | 2 => {
                assert_eq!(outcome.unwrap().unwrap().get(), 1);
                // Only an ambiguous publication needs a full recovery scan.
                let scans = store.faults.range_prefix_scans.load(Ordering::SeqCst);
                assert_eq!(scans > 0, mode == 2);
            }
            3 => {
                assert!(matches!(
                    outcome.unwrap(),
                    Err(BranchError::RecoveryRequired)
                ));
            }
            _ => {
                assert!(outcome.is_err());
            }
        }
        if mode >= 3 {
            assert!(matches!(
                read(
                    &store,
                    &reader,
                    "events",
                    ImmutableDataAddress::Ordinal(0),
                    &ImmutableDataReadOptions::all()
                ),
                Err(BranchError::ImmutableData(
                    ImmutableDataStorageError::RecoveryRequired
                ))
            ));
            assert!(matches!(
                branches.commit(branches.begin().unwrap()),
                Err(BranchError::RecoveryRequired)
            ));
        }
        branches.rewind(CommitId::new(1)).unwrap();
        assert_eq!(number(&store, &reader, 0), 1);
        assert_eq!(commit_row(&branches, 3).get(), 2);
        assert_eq!(number(&store, &reader, 1), 3);
        assert!(matches!(
            branches.commit(stale),
            Err(BranchError::HandleInvalid)
        ));
    }
}

#[test]
fn interrupted_segment_cleanup_blocks_reads_and_recovers() {
    let _files = FILE_TESTS.read().unwrap();
    for reopen in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = fault_store(MemoryStore::new());
        seed(&store);
        let open = || ImmutableDataStorage::open(config(), [7; 32], dir.path()).unwrap();
        let storage = open();
        let mut reader = storage.reader();
        let mut branches =
            Branches::new(store.clone(), Keccak256Hasher, Some(storage), None).unwrap();
        for n in 1..=3 {
            let id = branches.begin().unwrap();
            for segment in ["events", "receipts"] {
                branches
                    .immutable_data_append(id, segment, Some(key(n)), row(n.into()))
                    .unwrap();
            }
            branches.commit(id).unwrap();
        }
        let stale = branches.begin().unwrap();
        // Events can finish cleanup, but receipts lack a retained offset file.
        let offsets = dir.path().join("segment-receipts-0-2.off");
        let saved = std::fs::read(&offsets).unwrap();
        std::fs::remove_file(&offsets).unwrap();
        assert!(
            matches!(branches.rewind(CommitId::new(1)), Err(BranchError::RewindRecovery { commit, .. }) if commit.get() == 1)
        );
        assert_eq!(branches.head().unwrap().get(), 1);
        assert!(!dir.path().join("segment-events-2-4.jar").exists());
        assert!(dir.path().join("segment-receipts-2-4.jar").exists());
        assert!(matches!(
            branches.commit(stale),
            Err(BranchError::HandleInvalid)
        ));
        assert!(matches!(
            branches.commit(branches.begin().unwrap()),
            Err(BranchError::RecoveryRequired)
        ));
        assert!(matches!(
            rows_of(
                &store,
                &reader,
                "events",
                CommitId::new(1),
                &ImmutableDataReadOptions::all()
            ),
            Err(BranchError::ImmutableData(
                ImmutableDataStorageError::RecoveryRequired
            ))
        ));
        // Same-target rewind cannot silently bypass failed cleanup.
        assert!(matches!(
            branches.rewind(CommitId::new(1)),
            Err(BranchError::RewindRecovery { .. })
        ));
        std::fs::write(&offsets, saved).unwrap();
        if reopen {
            drop(branches);
            drop(reader);
            let storage = open();
            reader = storage.reader();
            branches = Branches::new(store.clone(), Keccak256Hasher, Some(storage), None).unwrap();
        } else {
            branches.rewind(CommitId::new(1)).unwrap();
        }
        assert!(!dir.path().join("segment-receipts-2-4.jar").exists());
        assert_eq!(number(&store, &reader, 0), 1);
        assert_eq!(commit_row(&branches, 2).get(), 2);
        assert_eq!(number(&store, &reader, 1), 2);
    }
}

#[test]
fn rewind_crash_child() {
    let Ok(root) = std::env::var("GOLEM_REWIND_CRASH_PATH") else {
        return;
    };
    let mode: u8 = std::env::var("GOLEM_REWIND_CRASH_MODE")
        .unwrap()
        .parse()
        .unwrap();
    let root = Path::new(&root);
    let store = fault_store(MdbxStore::open(root.join("kv")).unwrap());
    let storage = ImmutableDataStorage::open(config(), [7; 32], root.join("files")).unwrap();
    let mut branches = Branches::new(store.clone(), Keccak256Hasher, Some(storage), None).unwrap();
    store.faults.mode.store(mode, Ordering::SeqCst);
    let _ = branches.rewind(CommitId::new(1));
    panic!("crash failpoint did not exit");
}

#[test]
fn rewind_restart_before_and_after_database_publication() {
    let _files = FILE_TESTS.write().unwrap();
    for mode in [6, 7] {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = MdbxStore::open(dir.path().join("kv")).unwrap();
            seed(&store);
            let storage =
                ImmutableDataStorage::open(config(), [7; 32], dir.path().join("files")).unwrap();
            let branches = Branches::new(store, Keccak256Hasher, Some(storage), None).unwrap();
            for n in 1..=3 {
                commit_row(&branches, n);
            }
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "rewind::rewind_crash_child", "--nocapture"])
            .env("GOLEM_REWIND_CRASH_PATH", dir.path())
            .env("GOLEM_REWIND_CRASH_MODE", mode.to_string())
            .output()
            .unwrap();
        assert_eq!(
            child.status.code(),
            Some(80 + mode),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        for _ in 0..2 {
            let store = MdbxStore::open(dir.path().join("kv")).unwrap();
            let storage =
                ImmutableDataStorage::open(config(), [7; 32], dir.path().join("files")).unwrap();
            let reader = storage.reader();
            let branches =
                Branches::new(store.clone(), Keccak256Hasher, Some(storage), None).unwrap();
            let head = if mode == 6 { 3 } else { 1 };
            assert_eq!(branches.head().unwrap().get(), head);
            // Receipts never had any rows. After a durable rewind the old
            // empty span is gone, and recovery must recreate the target one.
            for start in [0, 2] {
                let path = dir
                    .path()
                    .join("files")
                    .join(format!("segment-receipts-{start}-{}.jar", start + 2));
                assert_eq!(path.is_file(), start == head / 2 * 2);
            }
            for n in 1..=head {
                assert_eq!(number(&store, &reader, n - 1), n);
            }
            let tx = store.begin_read().unwrap();
            assert_eq!(metadata::end_ordinal_at(&tx, 0, 3).unwrap(), head);
            assert_eq!(
                metadata::ordinal_for_key(&tx, 0, key(3)).unwrap(),
                if mode == 6 { Some(2) } else { None }
            );
        }
    }
}
