//! Times `seal` and `commit` of record batches on an MDBX database with
//! 100,000 records, pruning as it commits.

#[path = "../common/mod.rs"]
mod common;
mod workload;

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::{Duration, Instant};

use criterion::measurement::WallTime;
use criterion::{BatchSize, BenchmarkGroup, Criterion, SamplingMode, criterion_group};
use golemdb_api::{Api, BranchId, CommitId, Database, OpenMode, ReadTarget, RecordOp};
use golemdb_storage::{Store, StoreStats};
use golemdb_storage_mdbx::{MdbxOptions, MdbxStore};
use tempfile::TempDir;

use common::{BUDGET, RETENTION, bench_dir, config, key};
use workload::{Batch, Workload};

const RECORDS: u64 = 100_000;
const PRELOAD_BATCH: u64 = 5_000;
const _: () = assert!(RECORDS.is_multiple_of(PRELOAD_BATCH));
/// Mixed commits after preloading, so cases run on a churned database with a
/// pruned history rather than a freshly loaded one.
const CHURN: u64 = 2 * RETENTION.window();
/// The last records of the preload, patched in every churn commit. Deletes,
/// oldest first, reach them last.
const HOT: u64 = 100;
/// How far back history cases read when the distance is not what they vary:
/// half the window.
const BACK: u64 = RETENTION.window() / 2;

const DATA: &str = "mdbx.dat";
const MIB: f64 = 1024.0 * 1024.0;

#[rustfmt::skip]
const MIXED: Batch = Batch { creates: 70, patches: 60, deletes: 70 };
#[rustfmt::skip]
const BATCHES: [(&str, Batch); 4] = [
    ("create", Batch { creates: 200, patches: 0, deletes: 0 }),
    ("patch", Batch { creates: 0, patches: 200, deletes: 0 }),
    ("delete", Batch { creates: 0, patches: 0, deletes: 200 }),
    ("mixed", MIXED),
];

/// Commits a commit sample averages over, so pruning done every few commits is
/// included.
const RUN: u32 = 100;
// A run prunes only the snapshot's history, so every case prunes the same and
// cases differ only by their batch.
const _: () = assert!(RUN as u64 <= RETENTION.window());

/// Seal cases run on the preloaded database, since sealing writes nothing;
/// commit cases run on a copy reset to it.
struct Snapshot {
    fixture: Fixture,
    // After `fixture`, which must close before its directory is deleted.
    dir: TempDir,
    copy_dir: TempDir,
}

impl Snapshot {
    fn build() -> Self {
        let dir = bench_dir();
        let mut fixture = Fixture::open(dir.path(), OpenMode::CreateNew, Workload::default());
        for _ in 0..RECORDS / PRELOAD_BATCH {
            fixture.commit(Batch {
                creates: PRELOAD_BATCH,
                patches: 0,
                deletes: 0,
            });
        }
        for _ in 0..CHURN {
            let hot = RECORDS - HOT..RECORDS;
            fixture
                .workload
                .commit_patching(&fixture.db, MIXED, hot)
                .unwrap();
        }
        // Not `fs::copy`, which can clone: a clone makes the timed commits
        // allocate blocks. Copied now, the disk settles before commits are timed.
        let copy_dir = bench_dir();
        let copy = copy_dir.path().join(DATA);
        fs::write(&copy, fs::read(dir.path().join(DATA)).unwrap()).unwrap();
        File::open(&copy).unwrap().sync_all().unwrap();
        Self {
            fixture,
            dir,
            copy_dir,
        }
    }

    /// The copy, reset to the snapshot and opened.
    fn fresh_copy(&self) -> Fixture {
        restore(self.dir.path(), self.copy_dir.path());
        Fixture::open(
            self.copy_dir.path(),
            OpenMode::ExistingOnly,
            self.fixture.workload,
        )
    }
}

struct Fixture {
    db: Database,
    store: MdbxStore,
    workload: Workload,
}

impl Fixture {
    fn open(dir: &Path, mode: OpenMode, workload: Workload) -> Self {
        let store = MdbxStore::open(dir).unwrap();
        let db = Database::from_store(store.clone(), &config().with_mode(mode)).unwrap();
        Self {
            db,
            store,
            workload,
        }
    }

    /// Times sealing `batch`, then discards it. Asserts the database is unchanged,
    /// since commit cases copy it while open.
    fn time_seal(&self, batch: Batch) -> Duration {
        let before = self.stats();
        let branch = self.apply(batch);
        let start = Instant::now();
        self.db.seal(branch).unwrap();
        let elapsed = start.elapsed();
        self.db.discard(branch).unwrap();
        assert_eq!(self.stats(), before, "sealing wrote to the database");
        elapsed
    }

    /// The mean time of [`RUN`] commits of `batch`.
    fn time_commits(mut self, batch: Batch) -> Duration {
        let total: Duration = (0..RUN)
            .map(|_| {
                let branch = self.apply(batch);
                self.db.seal(branch).unwrap();
                let start = Instant::now();
                self.db.commit(branch).unwrap();
                let elapsed = start.elapsed();
                self.workload = self.workload.after(batch);
                elapsed
            })
            .sum();
        total / RUN
    }

    /// Storage work per commit, over [`RUN`] commits of `batch`.
    fn commit_storage(mut self, batch: Batch) -> Storage {
        let before = self.stats();
        for _ in 0..RUN {
            self.commit(batch);
        }
        let after = self.stats();
        Storage {
            written: (after.session_bytes_written - before.session_bytes_written) / u64::from(RUN),
            syncs: (after.session_syncs - before.session_syncs) as f64 / f64::from(RUN),
            db_size: after.db_size,
        }
    }

    fn apply(&self, batch: Batch) -> BranchId {
        self.workload.apply(&self.db, batch).unwrap()
    }

    fn commit(&mut self, batch: Batch) {
        self.workload.commit(&self.db, batch).unwrap();
    }

    fn stats(&self) -> StoreStats {
        self.store.stats().unwrap().unwrap()
    }
}

fn write(c: &mut Criterion) {
    let prefix = format!("write/{}k", RECORDS / 1000);
    let mut group = c.benchmark_group(&prefix);
    group.sampling_mode(SamplingMode::Flat);
    // Criterion calls each closure many times, and a filtered run may call none.
    let mut snapshot: Option<Snapshot> = None;

    for (name, batch) in BATCHES {
        group.bench_function(format!("seal/{name}"), |b| {
            let snapshot = snapshot.get_or_insert_with(Snapshot::build);
            b.iter_custom(|iters| (0..iters).map(|_| snapshot.fixture.time_seal(batch)).sum())
        });
    }

    for (name, batch) in BATCHES {
        let mut storage = None;
        group.bench_function(format!("commit/{name}"), |b| {
            let snapshot = snapshot.get_or_insert_with(Snapshot::build);
            storage.get_or_insert_with(|| snapshot.fresh_copy().commit_storage(batch));
            b.iter_custom(|iters| {
                (0..iters)
                    .map(|_| snapshot.fresh_copy().time_commits(batch))
                    .sum()
            })
        });
        if let Some(storage) = storage {
            println!("commit/{name}: {storage}\n");
            let name = format!("{prefix}/commit/{name}");
            common::record(&format!("{name} written"), storage.written as f64, "bytes");
            common::record(&format!("{name} syncs"), storage.syncs, "syncs");
        }
    }
    group.finish();
    history(c, &mut snapshot);
}

/// Times `get` at earlier commits on the snapshot, which they leave unchanged.
fn history(c: &mut Criterion, snapshot: &mut Option<Snapshot>) {
    let mut group = c.benchmark_group(format!("history/{}k", RECORDS / 1000));
    // Reads vary less than commits: the query suite's settings.
    group
        .sample_size(100)
        .measurement_time(Duration::from_secs(5))
        .noise_threshold(0.03);
    let hot = || (RECORDS - HOT..RECORDS).collect();
    // At the head, of the records the next cases read in the past.
    get(&mut group, snapshot, "head", 0, |_, _| hot());
    // A record changed in every commit, changed once since.
    get(&mut group, snapshot, "hot/1", 1, |_, _| hot());
    // The same, at the oldest commit the window keeps.
    get(
        &mut group,
        snapshot,
        "hot/100",
        RETENTION.window(),
        |_, _| hot(),
    );
    // A record not changed since.
    get(&mut group, snapshot, "unchanged", BACK, unchanged);
    // A record deleted since: the churn deletes the oldest records first.
    let deleted = |db: &Database, at| {
        let records = (CHURN - BACK) * MIXED.deletes..CHURN * MIXED.deletes;
        assert!(records.clone().all(|n| !found(db, ReadTarget::Head, n)));
        assert!(records.clone().all(|n| found(db, at, n)));
        records.collect()
    };
    get(&mut group, snapshot, "deleted", BACK, deleted);
    // A key no record had yet: the churn creates records after the preload.
    let created_after = |db: &Database, at| {
        let first = |commits| RECORDS + commits * MIXED.creates;
        let records = first(CHURN - BACK)..first(CHURN);
        assert!(records.clone().all(|n| found(db, ReadTarget::Head, n)));
        assert!(records.clone().all(|n| !found(db, at, n)));
        records.collect()
    };
    get(&mut group, snapshot, "created_after", BACK, created_after);
    group.finish();
}

/// Times `get` `back` commits before the head, of a different record of those
/// `records` picks each call; `records` runs once, untimed.
fn get(
    group: &mut BenchmarkGroup<'_, WallTime>,
    snapshot: &mut Option<Snapshot>,
    name: &str,
    back: u64,
    records: impl Fn(&Database, ReadTarget) -> Vec<u64>,
) {
    const STRIDE: usize = 7_919;
    let mut picked = None;
    group.bench_function(format!("get/{name}"), |b| {
        let db = &snapshot.get_or_insert_with(Snapshot::build).fixture.db;
        let at = match back {
            0 => ReadTarget::Head,
            back => ReadTarget::Commit(CommitId::new(db.head().unwrap().get() - back)),
        };
        let records = picked.get_or_insert_with(|| records(db, at));
        let mut i = 0;
        b.iter_batched(
            || {
                i = (i + STRIDE) % records.len();
                records[i]
            },
            |n| found(db, at, n),
            BatchSize::SmallInput,
        )
    });
}

/// Live records the churn never changed after `at`, spread over the preload.
/// Every patch rewrites `last_commit`, so a record equal at `at` and at the head
/// did not change in between.
fn unchanged(db: &Database, at: ReadTarget) -> Vec<u64> {
    let read = |at, n| {
        db.get(at, RecordOp::get(key(n), BUDGET))
            .into_result()
            .unwrap()
    };
    let records: Vec<u64> = (CHURN * MIXED.deletes..RECORDS - HOT)
        .step_by(37)
        .filter(|&n| read(at, n) == read(ReadTarget::Head, n))
        .collect();
    assert!(!records.is_empty());
    records
}

/// Whether record `n` exists at `at`.
fn found(db: &Database, at: ReadTarget, n: u64) -> bool {
    db.get(at, RecordOp::get(key(n), BUDGET))
        .into_result()
        .is_ok()
}

/// Storage work per commit, and the database size after the last.
struct Storage {
    written: u64,
    syncs: f64,
    db_size: u64,
}

impl fmt::Display for Storage {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "{} bytes written and {} sync(s) per commit, database {:.0} MiB",
            self.written,
            self.syncs,
            self.db_size as f64 / MIB,
        )
    }
}

/// Makes `to`'s data file equal to `from`'s, rewriting only the pages that differ.
fn restore(from: &Path, to: &Path) {
    const BLOCK: usize = 1 << 20;
    let page = MdbxOptions::default().page_size;
    let source = File::open(from.join(DATA)).unwrap();
    let copy = OpenOptions::new()
        .read(true)
        .write(true)
        .open(to.join(DATA))
        .unwrap();
    let len = source.metadata().unwrap().len();
    copy.set_len(len).unwrap();
    let (mut source_block, mut copy_block) = (vec![0; BLOCK], vec![0; BLOCK]);
    for offset in (0..len).step_by(BLOCK) {
        let n = BLOCK.min((len - offset) as usize);
        source
            .read_exact_at(&mut source_block[..n], offset)
            .unwrap();
        copy.read_exact_at(&mut copy_block[..n], offset).unwrap();
        let pages = source_block[..n]
            .chunks(page)
            .zip(copy_block[..n].chunks(page));
        for (index, (want, have)) in pages.enumerate() {
            if want != have {
                copy.write_all_at(want, offset + (index * page) as u64)
                    .unwrap();
            }
        }
    }
    copy.sync_all().unwrap();
}

criterion_group! {
    name = benches;
    // Criterion plans iterations from wall time, untimed work included, so 10 s
    // of measurement runs fewer commits than seals. A commit sample is at least
    // one run of 100 commits, so commit cases run past it.
    config = Criterion::default()
        .sample_size(10)
        .noise_threshold(0.10) // Runs of identical code can differ by ~10%.
        .measurement_time(Duration::from_secs(10));
    targets = write
}

fn main() {
    benches();
    common::finish("write");
}
