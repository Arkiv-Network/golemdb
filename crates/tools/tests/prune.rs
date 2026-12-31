use std::cell::Cell;
use std::collections::BTreeSet;
use std::ops::Bound;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use golemdb_api::{
    CellLimits, Database, FORMAT, Genesis, HashAlgorithm, OpenConfig, PricingConfig, RecordLimits,
};
use golemdb_branch::{Branches, CommitId, ROOTS, read_roots};
use golemdb_cells::{
    CELL_BRANCH_DOMAIN, CellKey, CellNameRef, CellReader, CellType, CellValue, CellValueRef,
    tables::{CELL, CELL_TRIE},
};
use golemdb_immutable_data::{
    ImmutableDataColumn, ImmutableDataCompression, ImmutableDataConfig, ImmutableDataKey,
    ImmutableDataRow, ImmutableDataSegment, ImmutableDataSegmentId, ImmutableDataStorage, metadata,
};
use golemdb_index::{INDEX_BRANCH_DOMAIN, tables::INDEX_TRIE};
use golemdb_merkle::{Keccak256Hasher, Trie};
use golemdb_pruning::{Pruner, PruningConfig, STALE, SegmentRetention};
use golemdb_storage::{
    MemoryStore, ReadTransaction, StorageError, Store, Table, WriteTransaction, scan,
};
use golemdb_storage_mdbx::MdbxStore;
use golemdb_tools::prune::{PruneError, PruneOptions, Report, SegmentReport, TrieReport, prune};

const SUPERBLOCK: Table = Table("Superblock");
const OTHER: Table = Table("Other");
const LIVE: [Table; 2] = [CELL, golemdb_index::tables::INDEX];
const IMMUTABLE: [Table; 3] = [metadata::KEYS, metadata::COMMIT_RANGES, metadata::FLOORS];
const ROUNDS: u64 = 80;

fn genesis_config(min_retention: u64, immutable: Option<ImmutableDataConfig>) -> Genesis {
    Genesis::new(
        HashAlgorithm::Keccak256,
        CellLimits {
            max_cell_name_len: 32,
            max_str_len: 16,
            max_bytes_len: 16,
        },
        RecordLimits {
            max_cells: 100,
            max_indexed_cells: 100,
        },
        min_retention,
        immutable,
        PricingConfig::zero(),
    )
}

fn genesis<S: Store + Clone + Send + Sync + 'static>(db: &S) {
    Database::from_store(db.clone(), &OpenConfig::new(genesis_config(0, None))).unwrap();
}

/// The record IDs [`history`] writes a `tag` to.
fn tags() -> impl Iterator<Item = CellKey> {
    let tag = CellNameRef::parse_user(b"tag", 64).unwrap();
    (0..24).map(move |record| CellKey::new((record % 3) << 16 | (64 + record), tag))
}

/// `ROUNDS` commits of random tag puts and deletes, each with the pruning
/// `phase` gives its round.
fn history<S: Store + Clone + Send + Sync + 'static>(
    db: &S,
    seed: u64,
    phase: impl Fn(u64) -> Option<u64>,
) {
    genesis(db);
    let mut state = seed;
    let mut random = move |bound: u64| {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) % bound
    };
    for round in 0..ROUNDS {
        let pruning = phase(round).map(PruningConfig::new);
        let branches = Branches::new(db.clone(), Keccak256Hasher, None, pruning).unwrap();
        let branch = branches.begin().unwrap();
        let ops: Vec<_> = (0..1 + random(12))
            .map(|_| (random(24), random(6)))
            .collect();
        branches
            .write(branch, |cells| {
                for (record, choice) in ops {
                    let key = tags().nth(record as usize).unwrap();
                    match choice {
                        0 => cells.delete(key),
                        _ => {
                            let text = format!("t{choice}");
                            let value = CellValueRef::new(CellType::Str, text.as_bytes(), true);
                            cells.put(key, CellValue::from(value.unwrap()))
                        }
                    }
                }
                Ok::<_, ()>(())
            })
            .unwrap();
        branches.commit(branch).unwrap();
    }
}

type Rows = BTreeSet<(Table, Vec<u8>, Vec<u8>)>;

fn rows(db: &impl Store, tables: &[Table]) -> Rows {
    let tx = db.begin_read().unwrap();
    let mut rows = Rows::new();
    for &table in tables {
        for row in scan(&tx, table, Bound::Unbounded, Bound::Unbounded).unwrap() {
            let (key, value) = row.unwrap();
            rows.insert((table, key, value));
        }
    }
    rows
}

/// Every tag as of each commit from `from` to the head.
fn reads(db: &impl Store, from: u64) -> Vec<Option<CellValue>> {
    let tx = db.begin_read().unwrap();
    (from..=ROUNDS)
        .flat_map(|commit| tags().map(move |key| (commit, key)))
        .map(|(commit, key)| CellReader::at(&tx, commit).get(&key).unwrap())
        .collect()
}

fn history_floor(db: &impl Store) -> u64 {
    Pruner::history_floor(&db.begin_read().unwrap(), ROUNDS).unwrap()
}

fn stale(db: &impl Store) -> BTreeSet<(u64, u8, Vec<u8>)> {
    rows(db, &[STALE])
        .into_iter()
        .map(|(_, key, _)| {
            let commit = u64::from_be_bytes(key[..8].try_into().unwrap());
            (commit, key[8], key[9..].to_vec())
        })
        .collect()
}

/// Small batches, so every step crosses several.
fn options(window: u64) -> PruneOptions {
    PruneOptions::new(PruningConfig::new(window)).batch_rows(7)
}

/// Indexed by `Stale` table code.
fn tries() -> [Table; 2] {
    [CELL_TRIE.table(), INDEX_TRIE.table()]
}

/// `store`'s tries match one pruned with `window` from genesis, and its history
/// is pruned to the window with reads inside it unchanged; other tables are
/// untouched.
fn assert_matches_pruned(store: &impl Store, window: u64, seed: u64) -> Report {
    let pruned = MemoryStore::new();
    history(&pruned, seed, |_| Some(window));
    let untouched = [&LIVE[..], &[OTHER]].concat();
    let before = rows(store, &untouched);
    let tries_before = rows(store, &tries()).len() as u64;
    let cutoff = ROUNDS.saturating_sub(window);
    let reads_before = reads(store, cutoff);
    let floor_before = history_floor(store);
    let report = prune(store, &MemoryStore::new(), options(window)).unwrap();

    let pruned_stale = stale(&pruned);
    let gone: BTreeSet<_> = (pruned_stale.iter())
        .filter(|(commit, _, _)| *commit <= cutoff)
        .map(|(_, code, key)| (tries()[*code as usize], key.clone()))
        .collect();
    let kept: BTreeSet<_> = (rows(&pruned, &tries()).into_iter())
        .filter(|(table, key, _)| !gone.contains(&(*table, key.clone())))
        .collect();
    let stored = rows(store, &tries());
    assert_eq!(stored, kept, "trie rows");
    let pending: BTreeSet<_> = (pruned_stale.into_iter())
        .filter(|(commit, _, _)| *commit > cutoff)
        .collect();
    let listed = stale(store);
    assert!(listed.iter().all(|(commit, _, _)| *commit > cutoff));
    assert_eq!(listed, pending, "Stale");
    assert_eq!(rows(store, &[ROOTS]), rows(&pruned, &[ROOTS]), "Roots");
    assert_eq!(rows(store, &untouched), before, "other tables");
    let floor = history_floor(store);
    assert!((floor_before..=cutoff).contains(&floor), "history floor");
    let mut tx = store.begin_write().unwrap();
    let swept = Pruner::new(PruningConfig::new(window)).sweep_history(&mut tx, ROUNDS);
    assert!(!swept.unwrap(), "history left for the pruner");
    drop(tx);
    assert_eq!(reads(store, cutoff), reads_before, "reads in the window");
    assert_eq!(
        report,
        Report {
            head: ROUNDS,
            tries: TrieReport {
                earliest: cutoff,
                kept: kept.len() as u64,
                listed: pending.len() as u64,
                deleted: tries_before - kept.len() as u64,
            },
            history_floor: floor,
            segments: Vec::new(),
            files: 0,
        }
    );
    report
}

fn with_other_table(store: &impl Store) {
    let mut tx = store.begin_write().unwrap();
    tx.put(OTHER, b"key", b"value").unwrap();
    tx.commit().unwrap();
}

#[test]
fn pruning_an_unpruned_store_matches_pruning_from_genesis() {
    for window in [0, 1, 3, 20, ROUNDS] {
        for seed in [1, 2] {
            let store = MemoryStore::new();
            history(&store, seed, |_| None);
            with_other_table(&store);
            assert_matches_pruned(&store, window, seed);
        }
    }
}

#[test]
fn pruning_deletes_rows_superseded_while_pruning_was_off() {
    for window in [2, 10] {
        let store = MemoryStore::new();
        history(&store, 3, |round| {
            (!(20..50).contains(&round)).then_some(window)
        });
        with_other_table(&store);
        let listed_before = stale(&store).len() as u64;
        let report = assert_matches_pruned(&store, window, 3);
        assert!(report.tries.deleted > listed_before);
    }
}

#[test]
fn pruning_again_changes_nothing() {
    let store = MemoryStore::new();
    history(&store, 4, |_| None);
    prune(&store, &MemoryStore::new(), options(5)).unwrap();
    let all = [&LIVE[..], &tries(), &[SUPERBLOCK, STALE, ROOTS]].concat();
    let before = rows(&store, &all);
    let report = prune(&store, &MemoryStore::new(), options(5)).unwrap();
    assert_eq!(report.tries.deleted, 0);
    assert_eq!(rows(&store, &all), before);
}

#[test]
fn a_bigger_window_keeps_the_roots_the_store_holds() {
    let store = MemoryStore::new();
    history(&store, 8, |_| Some(3));
    let report = prune(&store, &MemoryStore::new(), options(10)).unwrap();
    assert_eq!(report.tries.earliest, ROUNDS - 3);
    assert_eq!(rows(&store, &[ROOTS]).len(), 4);
    // Rows superseded by `earliest` are gone, so are their listings.
    assert!(
        stale(&store)
            .iter()
            .all(|(commit, ..)| *commit > report.tries.earliest)
    );
    assert_eq!(assert_matches_pruned(&store, 3, 8).tries.deleted, 0);
}

/// Fails writes after `writes` transactions.
struct Interrupted<'a> {
    store: &'a MemoryStore,
    writes: Cell<usize>,
}

impl Store for Interrupted<'_> {
    type Read<'a>
        = <MemoryStore as Store>::Read<'a>
    where
        Self: 'a;
    type Write<'a>
        = <MemoryStore as Store>::Write<'a>
    where
        Self: 'a;
    fn max_key_size(&self) -> usize {
        self.store.max_key_size()
    }
    fn max_value_size(&self) -> usize {
        self.store.max_value_size()
    }
    fn begin_read(&self) -> golemdb_storage::Result<Self::Read<'_>> {
        self.store.begin_read()
    }
    fn begin_write(&self) -> golemdb_storage::Result<Self::Write<'_>> {
        let Some(writes) = self.writes.get().checked_sub(1) else {
            return Err(StorageError::Backend(
                std::io::Error::other("interrupted").into(),
            ));
        };
        self.writes.set(writes);
        self.store.begin_write()
    }
}

fn assert_roots_readable(store: &impl Store) {
    let tx = store.begin_read().unwrap();
    let cells = Trie::new(CELL_TRIE, CELL_BRANCH_DOMAIN, &Keccak256Hasher);
    let index = Trie::new(INDEX_TRIE, INDEX_BRANCH_DOMAIN, &Keccak256Hasher);
    for (key, _) in rows(store, &[ROOTS]).into_iter().map(|(_, k, v)| (k, v)) {
        let commit = u64::from_be_bytes(key.try_into().unwrap());
        let roots = read_roots(&tx, CommitId::new(commit)).unwrap().unwrap();
        for leaf in cells.walk(&tx, roots.state) {
            leaf.unwrap();
        }
        for leaf in index.walk(&tx, roots.index) {
            leaf.unwrap();
        }
    }
}

#[test]
fn an_interrupted_run_leaves_a_valid_store() {
    let all = [&LIVE[..], &tries(), &[SUPERBLOCK, STALE, ROOTS]].concat();
    let clean = MemoryStore::new();
    history(&clean, 9, |_| None);
    prune(&clean, &MemoryStore::new(), options(5)).unwrap();
    for writes in 0.. {
        let store = MemoryStore::new();
        history(&store, 9, |_| None);
        let interrupted = Interrupted {
            store: &store,
            writes: Cell::new(writes),
        };
        if prune(
            &interrupted,
            &MemoryStore::new(),
            options(5).batch_rows(100),
        )
        .is_ok()
        {
            assert!(writes > 10, "finished in {writes} writes");
            break;
        }
        assert_roots_readable(&store);
        prune(&store, &MemoryStore::new(), options(5)).unwrap();
        assert_eq!(
            rows(&store, &all),
            rows(&clean, &all),
            "after {writes} writes"
        );
    }
}

#[test]
fn pruning_mdbx_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStore::open(dir.path()).unwrap();
    history(&store, 5, |_| None);
    with_other_table(&store);
    assert_matches_pruned(&store, 5, 5);
}

#[test]
fn a_nonempty_marks_store_is_refused() {
    let store = MemoryStore::new();
    history(&store, 5, |_| None);
    let marks = MemoryStore::new();
    genesis(&marks);
    let refused = prune(&store, &marks, options(5));
    assert!(matches!(refused, Err(PruneError::MarksNotEmpty)));
}

#[test]
fn another_format_is_refused() {
    let store = MemoryStore::new();
    history(&store, 6, |_| None);
    let before = rows(&store, &tries());
    for format in [Some(FORMAT + 1), None] {
        let mut tx = store.begin_write().unwrap();
        match format {
            Some(format) => tx.put(SUPERBLOCK, b"format", &format.to_be_bytes()),
            None => tx.delete(SUPERBLOCK, b"format").map(drop),
        }
        .unwrap();
        tx.commit().unwrap();
        let refused = prune(&store, &MemoryStore::new(), options(5));
        assert!(matches!(refused, Err(PruneError::Format(_))));
    }
    assert_eq!(rows(&store, &tries()), before);
}

#[test]
fn the_binary_prunes_and_compacts_a_closed_store_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let store = MdbxStore::open(&path).unwrap();
    history(&store, 7, |_| None);
    let tries_before = rows(&store, &tries()).len();
    let data = path.join("mdbx.dat");
    let mode = 0o640;
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
    let all = [&LIVE[..], &tries(), &[SUPERBLOCK, STALE, ROOTS]].concat();
    let pruned = {
        let pruned = MemoryStore::new();
        history(&pruned, 7, |_| None);
        prune(&pruned, &MemoryStore::new(), options(5)).unwrap();
        rows(&pruned, &all)
    };
    let scratch = || {
        let entries = std::fs::read_dir(&path).unwrap();
        (entries.map(|entry| entry.unwrap().file_name()))
            .filter(|name| name.to_string_lossy().starts_with("prune-"))
            .count()
    };
    let used = |store: &MdbxStore| store.stats().unwrap().unwrap().db_size;
    let run = |flags: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_golemdb-tools"))
            .arg("prune")
            .arg(&path)
            .args(["--retention-window", "5"])
            .args(flags)
            .output()
            .unwrap()
    };
    let refused = run(&[]);
    assert!(!refused.status.success(), "ran while the store was open");
    assert_eq!(rows(&store, &tries()).len(), tries_before);
    drop(store);

    let output = run(&["--no-compact"]);
    assert!(output.status.success(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("compacted"));
    assert_eq!(scratch(), 0);
    let store = MdbxStore::open(&path).unwrap();
    assert_eq!(rows(&store, &all), pruned);
    let used_pruned = used(&store);
    drop(store);

    let output = run(&[]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(scratch(), 0);
    let metadata = std::fs::metadata(&data).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, mode);
    let store = MdbxStore::open(&path).unwrap();
    assert!(used(&store) < used_pruned);
    assert_eq!(rows(&store, &all), pruned);
    assert_eq!(rows(&store, &[ROOTS]).len(), 6);
}

fn segments() -> ImmutableDataConfig {
    let segment = |name: &str| ImmutableDataSegment {
        name: name.into(),
        columns: vec![ImmutableDataColumn::new("v")],
        compression: ImmutableDataCompression::None,
    };
    ImmutableDataConfig::new(4, vec![segment("events"), segment("receipts")])
}

/// `ROUNDS` commits, each appending a row to both segments, keyed in `events`,
/// with the pruning `phase` gives its round.
fn immutable_history<S: Store + Clone + Send + Sync + 'static>(
    db: &S,
    files: &Path,
    min_retention: u64,
    phase: impl Fn(u64) -> Option<PruningConfig>,
) {
    let genesis = genesis_config(min_retention, Some(segments()));
    let config = OpenConfig::new(genesis).with_immutable_data_directory(files);
    Database::from_store(db.clone(), &config).unwrap();
    let genesis_id = (db.begin_read().unwrap().get(SUPERBLOCK, b"genesis_id"))
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    for round in 0..ROUNDS {
        let storage = ImmutableDataStorage::open(segments(), genesis_id, files).unwrap();
        let branches =
            Branches::new(db.clone(), Keccak256Hasher, Some(storage), phase(round)).unwrap();
        let branch = branches.begin().unwrap();
        let row = ImmutableDataRow::new(vec![CellValue::from_bytes(&round.to_be_bytes())]);
        let key = ImmutableDataKey([round as u8; 32]);
        (branches.immutable_data_append(branch, "events", Some(key), row.clone())).unwrap();
        (branches.immutable_data_append(branch, "receipts", None, row)).unwrap();
        branches.commit(branch).unwrap();
    }
}

/// `events` kept in full, `receipts` for `window`.
fn retention(window: u64) -> PruningConfig {
    PruningConfig::new(window)
        .with_segment_retention("events", SegmentRetention::All)
        .with_segment_retention("receipts", SegmentRetention::Window(window))
}

fn file_names(directory: &Path) -> BTreeSet<String> {
    (std::fs::read_dir(directory).unwrap())
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn segments_are_pruned_to_their_own_retention_as_online() {
    let window = 5;
    let (online, online_files) = (MemoryStore::new(), tempfile::tempdir().unwrap());
    immutable_history(&online, online_files.path(), 0, |_| Some(retention(window)));
    let (store, files) = (MemoryStore::new(), tempfile::tempdir().unwrap());
    immutable_history(&store, files.path(), 0, |_| None);
    let metadata = [metadata::KEYS, metadata::COMMIT_RANGES];
    let before = rows(&store, &metadata).len() as u64;
    let options = (PruneOptions::new(retention(window)))
        .batch_rows(7)
        .immutable_data(files.path());
    let report = prune(&store, &MemoryStore::new(), options.clone()).unwrap();

    assert_eq!(rows(&store, &IMMUTABLE), rows(&online, &IMMUTABLE));
    let after = rows(&store, &metadata).len() as u64;
    assert_eq!(
        report.segments,
        [
            SegmentReport {
                name: "events".into(),
                floor: 0,
                pruned: 0,
            },
            SegmentReport {
                name: "receipts".into(),
                floor: ROUNDS - window,
                pruned: before - after,
            },
        ]
    );
    assert!(before > after);
    assert!(report.files > 0);
    assert_eq!(file_names(files.path()), file_names(online_files.path()));
    let again = prune(&store, &MemoryStore::new(), options).unwrap();
    assert_eq!(again.files, 0);
}

#[test]
fn every_window_covers_min_retention_and_every_segment_has_one() {
    let (store, files) = (MemoryStore::new(), tempfile::tempdir().unwrap());
    immutable_history(&store, files.path(), 5, |_| None);
    let all = [&IMMUTABLE[..], &tries(), &[SUPERBLOCK, ROOTS]].concat();
    let before = rows(&store, &all);
    let refused = |config| prune(&store, &MemoryStore::new(), PruneOptions::new(config));
    assert!(matches!(
        refused(retention(4)),
        Err(PruneError::BelowMinRetention { window: 4, min: 5 })
    ));
    let short = PruningConfig::new(5)
        .with_segment_retention("events", SegmentRetention::All)
        .with_segment_retention("receipts", SegmentRetention::Window(4));
    assert!(matches!(
        refused(short),
        Err(PruneError::SegmentBelowMinRetention {
            window: 4,
            min: 5,
            ..
        })
    ));
    let missing = PruningConfig::new(5).with_segment_retention("events", SegmentRetention::All);
    assert!(matches!(
        refused(missing),
        Err(PruneError::MissingSegmentRetention(names)) if names == ["receipts"]
    ));
    let unknown = retention(5).with_segment_retention("logs", SegmentRetention::All);
    assert!(matches!(
        refused(unknown),
        Err(PruneError::UnknownSegment(name)) if name == "logs"
    ));
    assert_eq!(rows(&store, &all), before);
    let options = PruneOptions::new(retention(5)).immutable_data(files.path());
    prune(&store, &MemoryStore::new(), options).unwrap();
}

#[test]
fn pruning_needs_an_existing_directory_only_with_segments() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let plain = MemoryStore::new();
    genesis(&plain);
    let report = prune(
        &plain,
        &MemoryStore::new(),
        PruneOptions::new(PruningConfig::new(5)),
    );
    assert_eq!(report.unwrap().files, 0);
    let store = MemoryStore::new();
    immutable_history(&store, &dir.path().join("files"), 0, |_| None);
    let all = [&IMMUTABLE[..], &tries(), &[SUPERBLOCK, ROOTS]].concat();
    let before = rows(&store, &all);
    let refused = |options| prune(&store, &MemoryStore::new(), options);
    assert!(matches!(
        refused(PruneOptions::new(retention(5))),
        Err(PruneError::NoDirectory)
    ));
    assert!(matches!(
        refused(PruneOptions::new(retention(5)).immutable_data(&missing)),
        Err(PruneError::MissingDirectory(path)) if path == missing
    ));
    assert_eq!(rows(&store, &all), before);
    assert!(!missing.exists());
}

#[test]
fn the_binary_prunes_segments_and_deletes_their_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let files = path.join("immutable-data");
    immutable_history(&MdbxStore::open(&path).unwrap(), &files, 0, |_| None);
    let run = |flags: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_golemdb-tools"))
            .arg("prune")
            .arg(&path)
            .args(["--retention-window", "5", "--no-compact"])
            .args(["--segment-retention", "events=all"])
            .args(flags)
            .output()
            .unwrap()
    };
    let refused = |flags: &[&str], message: &str| {
        let output = run(flags);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(message));
    };
    refused(&[], "receipts");
    let twice = [
        "--segment-retention",
        "receipts=5",
        "--segment-retention",
        "receipts=all",
    ];
    refused(&twice, "given twice");
    let missing = dir.path().join("missing");
    let elsewhere = ["--segment-retention", "receipts=5", "--immutable-data"];
    refused(
        &[&elsewhere[..], &[missing.to_str().unwrap()]].concat(),
        "no immutable-data directory",
    );
    // Refused before pruning anything.
    let store = MdbxStore::open(&path).unwrap();
    assert_eq!(
        metadata::floor(
            &store.begin_read().unwrap(),
            ImmutableDataSegmentId(1),
            ROUNDS
        )
        .unwrap(),
        0
    );
    drop(store);
    assert!(!missing.exists());
    let output = run(&["--segment-retention", "receipts=5"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("segment receipts kept from 75"), "{stdout}");
    assert!(!files.join("segment-receipts-0-4.jar").exists());
    assert!(files.join("segment-events-0-4.jar").exists());
}
