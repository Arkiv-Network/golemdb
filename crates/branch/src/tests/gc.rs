use std::collections::BTreeSet;

use golemdb_cells::tables::CELL_TRIE;
use golemdb_cells::{CELL_TRIE_PATH_BYTES, CellReader, CellType, CellValue, Width};
use golemdb_immutable_data::{
    ImmutableDataColumn, ImmutableDataCompression, ImmutableDataConfig, ImmutableDataRow,
    ImmutableDataSegment, ImmutableDataStorage,
};
use golemdb_index::tables::INDEX_TRIE;
use golemdb_index::{INDEX_BRANCH_DOMAIN, INDEX_TRIE_PATH_BYTES, IndexReader, IndexTerm};
use golemdb_merkle::{Keccak256Hasher, Trie, TrieTable};
use golemdb_storage::{
    LOG, MemoryStore, ReadTransaction, Store, Table, kind, scan_prefix, split_log_key,
};

use crate::publication_tests::{key, reachable_rows, seed, value};
use golemdb_pruning::{Pruner, PruningConfig, budget};

use crate::{Branches, CommitId};

/// Trie rows by `Log` key.
type Rows = BTreeSet<Vec<u8>>;

/// Every row the tries of retained `commit` reach, with every reach on the
/// way checked to be exact.
fn reachable(tx: &impl ReadTransaction, commit: u64) -> Rows {
    let roots = crate::read_roots(tx, CommitId::new(commit))
        .unwrap()
        .unwrap();
    let cell_domain = golemdb_cells::CELL_BRANCH_DOMAIN;
    let mut rows = reachable_rows(tx, CELL_TRIE, cell_domain, &[roots.state]);
    rows.extend(reachable_rows(
        tx,
        INDEX_TRIE,
        INDEX_BRANCH_DOMAIN,
        &[roots.index],
    ));
    rows
}

fn keys(tx: &impl ReadTransaction, table: Table) -> Vec<Vec<u8>> {
    scan_prefix(tx, table, vec![])
        .unwrap()
        .map(|row| row.unwrap().0)
        .collect()
}

/// A trie row key's kind and route, one nibble per byte.
fn position(key: &[u8]) -> (u8, Vec<u8>) {
    let (_, kind, route) = split_log_key(key).unwrap();
    let (len, packed) = (route[0] as usize, &route[1..]);
    let nibble = |i: usize| (packed[i / 2] >> (4 * (1 - i % 2))) & 0xf;
    (kind, (0..len).map(nibble).collect())
}

/// The commit of a `Log` key.
fn commit_of(key: &[u8]) -> u64 {
    split_log_key(key).unwrap().0
}

/// The kind of a `Log` key.
fn kind_of(key: &[u8]) -> u8 {
    split_log_key(key).unwrap().1
}

/// Each stored trie row.
fn trie_keys(tx: &impl ReadTransaction) -> Rows {
    (keys(tx, LOG).into_iter())
        .filter(|key| [kind::CELL_TRIE, kind::INDEX_TRIE].contains(&kind_of(key)))
        .collect()
}

/// Each stored trie row of `commit`.
fn rows_of(tx: &impl ReadTransaction, commit: u64) -> Rows {
    (trie_keys(tx).into_iter())
        .filter(|row| commit_of(row) == commit)
        .collect()
}

/// The oldest commit of a row the tries of `commit` reach, as its roots row
/// holds it.
fn reach(tx: &impl ReadTransaction, commit: u64) -> Option<u64> {
    let roots = crate::read_roots(tx, CommitId::new(commit)).unwrap()?;
    Some(roots.reach(commit))
}

/// The leaves of both tries at `commit`, walked from its roots with every
/// branch checked against its hash.
fn leaves(tx: &impl ReadTransaction, commit: u64) -> Vec<String> {
    let roots = crate::read_roots(tx, CommitId::new(commit))
        .unwrap()
        .unwrap();
    let cells = Trie::<_, { golemdb_cells::CELL_TRIE_PATH_BYTES }>::new(
        CELL_TRIE,
        golemdb_cells::CELL_BRANCH_DOMAIN,
        &Keccak256Hasher,
    );
    let index = Trie::<_, { golemdb_index::INDEX_TRIE_PATH_BYTES }>::new(
        INDEX_TRIE,
        INDEX_BRANCH_DOMAIN,
        &Keccak256Hasher,
    );
    let walked = |table: TrieTable| format!("{table:?}");
    let mut out = vec![walked(CELL_TRIE)];
    out.extend(
        cells
            .walk(tx, roots.state)
            .map(|leaf| format!("{:?}", leaf.unwrap())),
    );
    out.push(walked(INDEX_TRIE));
    out.extend(
        index
            .walk(tx, roots.index)
            .map(|leaf| format!("{:?}", leaf.unwrap())),
    );
    out
}

/// Every record's tag and every tag's postings at `commit`, read through
/// history.
fn history_at(tx: &impl ReadTransaction, commit: u64) -> Vec<String> {
    let cells = CellReader::at(tx, commit);
    let mut out: Vec<String> = (0..RECORDS)
        .map(|record| format!("{:?}", cells.get(&key(record_id(record), b"tag")).unwrap()))
        .collect();
    let index = IndexReader::at(tx, commit);
    for choice in 1..CHOICES {
        let value = tag(choice);
        let term = IndexTerm::from_cell("tag", value.as_view())
            .unwrap()
            .unwrap();
        out.push(format!("{:?}", index.postings(&term).unwrap()));
    }
    out
}

/// Immutable storage with one segment, so commits take the `publish` path.
fn immutable_data() -> ImmutableDataStorage {
    let segment = ImmutableDataSegment {
        name: "events".into(),
        columns: vec![ImmutableDataColumn::new("n").with_type(CellType::Uint(Width::W8))],
        compression: ImmutableDataCompression::None,
    };
    let config = ImmutableDataConfig::new(4, vec![segment]);
    ImmutableDataStorage::in_memory(config, [7; 32]).unwrap()
}

const RECORDS: u64 = 24;
const CHOICES: u64 = 6;

fn record_id(record: u64) -> u64 {
    golemdb_index::ContainerId::new(record % 3)
        .unwrap()
        .record_id(64 + record as u16)
}

fn tag(choice: u64) -> CellValue {
    value(&format!("t{choice}"), true)
}

/// A branch over the head with `ops`: `(record, choice)`, choice 0 deletes the
/// record's tag and any other value sets it.
fn write<S: Store>(branches: &Branches<S, Keccak256Hasher>, ops: &[(u64, u64)]) -> crate::BranchId {
    let branch = branches.begin().unwrap();
    branches
        .write(branch, |cells| {
            for &(record, choice) in ops {
                let id = record_id(record);
                match choice {
                    0 => cells.delete(key(id, b"tag")),
                    _ => cells.put(key(id, b"tag"), tag(choice)),
                }
            }
            Ok::<_, ()>(())
        })
        .unwrap();
    branch
}

/// One property-test run's settings.
#[derive(Clone, Copy)]
struct Case {
    window: u64,
    /// The window after the reopen halfway, if it changes.
    shrunk: Option<u64>,
    seed: u64,
    immutable: bool,
    /// Reopen the store after every commit, not only halfway.
    reopen_always: bool,
    /// Whether pruning is on before and after the reopen halfway.
    pruned: [bool; 2],
}

impl Case {
    fn new(window: u64, seed: u64) -> Self {
        Self {
            window,
            shrunk: None,
            seed,
            immutable: false,
            reopen_always: false,
            pruned: [true; 2],
        }
    }
}

/// Commits per run before its quiet tail.
const ROUNDS: u64 = 120;

/// Random commits of creates, updates and deletes over indexed cells spread
/// across several containers, then a quiet tail of `A + 10` commits editing
/// one record only, so the rest of the tries age past the roll age `A`, the
/// window (at least one commit). After every commit: every reach a retained root
/// reaches is exact; the head's roots hold the oldest commit its tries
/// reach, and it never goes back; the rows the commit wrote beyond a run
/// without pruning are on the way to rows the previous head reached from
/// before `head − A + 1`: at most [`budget`] of the trie rows the commit
/// wrote, plus a trie's depth, and some while the head still reaches a row
/// before `head − A + 1`; every row a retained root reaches is
/// stored; the trie floor trails where the oldest retained commit's tries
/// reach, never going back, and nothing of the trie kinds is stored below
/// it; roots rows hold the window (what a smaller window kept, after it
/// grows) and older ones not yet deleted; and every retained commit walks its
/// tries and reads history as a run without pruning does. Halfway, or after
/// every commit, the store goes through `reopen` and a new manager takes
/// over; a shrunk window moves the floor at once, and what it no longer
/// retains goes over the next commits. While pruning is off, reaches stay
/// exact. A pruned run ends caught up: no roots row before the floor, and
/// the trie floor at the oldest retained commit's reach.
fn run<S: Store + Clone>(db: S, case: Case, reopen: impl Fn(S) -> S) {
    let mut window = case.window;
    let mut pruned = case.pruned[0];
    let mut db = db;
    seed(&db, &Keccak256Hasher, 0, &[]);
    let age = |window: u64| window.max(1);
    let open = |db: &S, window, pruned: bool| {
        let storage = case.immutable.then(immutable_data);
        let config = pruned.then(|| PruningConfig::new(window).with_roll_age(window));
        Branches::new(db.clone(), Keccak256Hasher, storage, config).unwrap()
    };
    let mut branches = open(&db, window, pruned);
    let plain_db = MemoryStore::new();
    seed(&plain_db, &Keccak256Hasher, 0, &[]);
    let plain = Branches::new(plain_db.clone(), Keccak256Hasher, None, None).unwrap();
    let mut state = case.seed;
    let mut random = move |bound: u64| {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) % bound
    };
    let mut rolled_any = false;
    let mut last_reach = 0;
    // A grown window keeps what the smaller one already dropped.
    let mut floor = 0;
    let (mut dropped, mut trie_floor) = (0, 0);
    let mut previous = Rows::new();
    for round in 0..ROUNDS + age(case.shrunk.unwrap_or(case.window)) + 10 {
        let halfway = round == ROUNDS / 2;
        // In-memory immutable storage would not survive a reopen.
        if (halfway || case.reopen_always && round > 0) && !case.immutable {
            drop(branches);
            db = reopen(db);
            if halfway {
                window = case.shrunk.unwrap_or(window);
                pruned = case.pruned[1];
            }
            branches = open(&db, window, pruned);
        }
        let records = if round < ROUNDS { RECORDS } else { 1 };
        let ops: Vec<_> = (0..1 + random(12))
            .map(|_| (random(records), random(CHOICES)))
            .collect();
        let branch = write(&branches, &ops);
        if case.immutable {
            let row = ImmutableDataRow::new(vec![CellValue::from_u64(round)]);
            branches
                .immutable_data_append(branch, "events", None, row)
                .unwrap();
        }
        let head = branches.commit(branch).unwrap().get();
        assert_eq!(head, round + 1);
        plain.commit(write(&plain, &ops)).unwrap();
        assert_eq!(
            crate::read_head_state(&db.begin_read().unwrap()).unwrap(),
            crate::read_head_state(&plain_db.begin_read().unwrap()).unwrap(),
            "pruning changed the head"
        );

        let tx = db.begin_read().unwrap();
        let plain_tx = plain_db.begin_read().unwrap();
        let head_rows = reachable(&tx, head);
        if pruned {
            let earliest = head.saturating_sub(window);
            floor = floor.max(earliest);
            let below = (head + 1).saturating_sub(age(window));
            let oldest = head_rows.iter().map(|row| commit_of(row)).min();
            assert_eq!(
                reach(&tx, head),
                Some(oldest.unwrap_or(head)),
                "reach at {head}"
            );
            let head_reach = oldest.unwrap_or(head);
            assert!(head_reach >= last_reach, "the reach went back at {head}");
            last_reach = head_reach;
            rolled_any |= reachable(&plain_tx, head)
                .iter()
                .any(|row| commit_of(row) < below);
            // What the roll wrote: rows of the plain run's head commit are the
            // edits'; every other row of the head commit is on the way to a
            // row the previous head reached from before `below`.
            let to_roll: Vec<_> = (previous.iter())
                .filter(|row| commit_of(row) < below)
                .map(|row| position(row))
                .collect();
            let edited = rows_of(&plain_tx, head);
            let mut rolled = rows_of(&tx, head);
            assert!(edited.is_subset(&rolled), "an edited row is missing");
            rolled.retain(|row| !edited.contains(row));
            for row in &rolled {
                let (kind, route) = position(row);
                assert!(
                    (to_roll.iter()).any(|(k, r)| *k == kind && r.starts_with(&route)),
                    "commit {head} rewrote a row on no way to an old one"
                );
            }
            let depth = 2 * CELL_TRIE_PATH_BYTES.max(INDEX_TRIE_PATH_BYTES);
            assert!(
                rolled.len() <= budget(edited.len()) + depth,
                "commit {head} rolled {} rows, having written {}",
                rolled.len(),
                edited.len()
            );
            assert!(
                head_reach >= below || !rolled.is_empty(),
                "the head reaches a row older than {below}, and rolled none"
            );
            if let Some(reached) = reach(&tx, earliest) {
                dropped = dropped.max(reached);
            }
        }
        previous = head_rows;
        let required: Rows = (floor..=head).flat_map(|c| reachable(&tx, c)).collect();
        let stored = trie_keys(&tx);
        assert!(required.is_subset(&stored), "a reached row was dropped");
        let trailed = Pruner::trie_floor(&tx).unwrap();
        assert!(
            trie_floor <= trailed && trailed <= dropped,
            "trie floor {trie_floor} → {trailed} at {head}, reach {dropped}"
        );
        trie_floor = trailed;
        for key in keys(&tx, LOG)
            .iter()
            .filter(|key| kind_of(key) >= kind::HISTORY_END)
        {
            assert!(commit_of(key) >= trie_floor, "a row below the trie floor");
        }
        let roots: Vec<u64> = (keys(&tx, LOG).iter())
            .filter(|key| kind_of(key) == kind::ROOTS)
            .map(|key| commit_of(key))
            .collect();
        assert_eq!(roots, (roots[0].min(floor)..=head).collect::<Vec<_>>());
        let retained = Pruner::history_floor(&tx).unwrap();
        for commit in retained..=head {
            assert_eq!(
                leaves(&tx, commit),
                leaves(&plain_tx, commit),
                "tries at {commit}"
            );
            assert_eq!(
                history_at(&tx, commit),
                history_at(&plain_tx, commit),
                "history at {commit}"
            );
        }
    }
    assert!(rolled_any, "no row needed rolling");
    if pruned {
        let tx = db.begin_read().unwrap();
        assert_eq!(Pruner::trie_floor(&tx).unwrap(), dropped, "trie floor");
        let roots = keys(&tx, LOG)
            .into_iter()
            .find(|key| kind_of(key) == kind::ROOTS);
        assert_eq!(roots.map(|key| commit_of(&key)), Some(floor), "roots rows");
    }
}

#[test]
fn rolling_keeps_the_window_and_drops_the_rest() {
    for window in [0, 1, 2, 3, 5, 12] {
        for seed_value in 1..=3 {
            run(MemoryStore::new(), Case::new(window, seed_value), |db| db);
        }
    }
}

/// Reopening with a smaller window moves the floor at once; the roots rows
/// outside it, and the trie rows no retained root reaches, go over the next
/// commits.
#[test]
fn rolling_follows_a_shrunk_window() {
    for (window, shrunk) in [(100, 2), (80, 0), (30, 4)] {
        let case = Case {
            shrunk: Some(shrunk),
            ..Case::new(window, 4)
        };
        run(MemoryStore::new(), case, |db| db);
    }
}

/// A grown window drops nothing a retained root reaches.
#[test]
fn rolling_follows_a_grown_window() {
    for (window, grown) in [(2, 9), (0, 5)] {
        let case = Case {
            shrunk: Some(grown),
            ..Case::new(window, 5)
        };
        run(MemoryStore::new(), case, |db| db);
    }
}

/// Pruning turned on at the reopen halfway rolls the unpruned history's
/// rows; turned off, it leaves the rows as they are.
#[test]
fn rolling_follows_pruning_turned_on_and_off() {
    for (window, pruned) in [(2, [false, true]), (0, [false, true]), (3, [true, false])] {
        let case = Case {
            pruned,
            ..Case::new(window, 6)
        };
        run(MemoryStore::new(), case, |db| db);
    }
}

#[test]
fn rolling_runs_on_the_immutable_publish_path() {
    for window in [0, 3] {
        let case = Case {
            immutable: true,
            ..Case::new(window, 1)
        };
        run(MemoryStore::new(), case, |db| db);
    }
}

/// The same checks on MDBX, with the store closed and reopened halfway
/// through, or after every commit.
#[test]
fn rolling_survives_a_reopen_on_mdbx() {
    for (window, shrunk, reopen_always) in [
        (0, None, false),
        (3, None, true),
        (7, None, true),
        (100, Some(2), false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let open = || golemdb_storage_mdbx::MdbxStore::open(dir.path()).unwrap();
        let case = Case {
            shrunk,
            reopen_always,
            ..Case::new(window, 7)
        };
        run(open(), case, |db| {
            drop(db);
            open()
        });
    }
}
