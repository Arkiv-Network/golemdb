//! Branches.
//!
//! Where the spec and the code disagree, or the spec is silent, so nothing here
//! tests it:
//! - "History and change-sets are not written yet": the code writes history, which
//!   reads at past commits rely on.
//! - A sealed branch: the spec allows immutable-data appends; the code also allows
//!   truncation.
//! - The format of `Display` for `CommitId` and `BranchId`: the spec is silent; the
//!   code prints the number.
//!
//! Tested elsewhere:
//! - `HandleInvalid` for unknown, consumed and stale handles, sealed or not:
//!   `errors`. A `commit` that is the first call to find its branch stale returns
//!   `Conflict`, so that test is ignored there (D15, #173).
//! - `Sealed` for checkpoint and rollback, while `get`, `branch_info`, `commit` and
//!   `discard` still work: `errors`.
//! - `NoFrameToRollback` and `StoreFull`: `errors`.
//! - `Sealed` for record writes: the `records` modules.
//! - A branch reading its own writes while the head and other branches do not, a
//!   discard leaving the head as it was, a sealed branch staying readable, and
//!   reads at past commits: `records::get`.
//! - Clones sharing one registry, and branch IDs not surviving a reopen:
//!   `api_shape`.
//! - The lag-one `#roots` cell: `data_model`.
//!
//! Not reachable through the public API:
//! - How the calls work inside: validating the handle "in the same store snapshot it
//!   reads from", a rollback "without reading the store", a discard "without
//!   replay", work "proportional to the undo entries replayed", and a seal that
//!   "reopens both roots from the origin", "applies the cell diff", "derives index
//!   postings from the before and after values" and works "without opening a store
//!   writer".
//! - A stale branch being removed by "the first call that detects it": every call
//!   on it returns `HandleInvalid` either way.
//! - A failed seal leaving the branch open and unchanged: no input makes a seal
//!   fail.
//! - A commit persisting atomically, a commit that loses the race inside the store
//!   writer, and a reader holding a committed snapshot while a commit runs.
//! - `CommitId` and `BranchId` being distinct types, and plain `u64` values on a
//!   transport: a property of the types, and of transports.
//!
//! Not covered here:
//! - Immutable-data appends on a sealed branch: no module tests immutable data yet.
//! - "Further branch operations" (`begin(at)`, `branch_hash`, `rewind`): the spec
//!   lists them as not yet implemented, and the code has none of them.

use std::fmt::Display;
use std::hash::Hash;
use std::sync::Barrier;

use golemdb_conformance::*;

/// No keys, as [`keys`] returns them.
const NONE: [u8; 0] = [];

/// Creates `key(n)` on `branch`.
fn create(db: &Database, branch: BranchId, n: u8) {
    db.create(branch, RecordOp::create(key(n), B))
        .result
        .unwrap();
}

/// Which of `key(1)` … `key(8)` exist at `target`.
fn keys(db: &Database, target: ReadTarget) -> Vec<u8> {
    (1..=8)
        .filter(|&n| db.get(target, RecordOp::get(key(n), B)).result.is_ok())
        .collect()
}

/// Which of `key(1)` … `key(8)` exist on `branch`.
fn branch_keys(db: &Database, branch: BranchId) -> Vec<u8> {
    keys(db, ReadTarget::Branch(branch))
}

/// "0 = genesis (CommitId::GENESIS), +1 per commit"
/// "| `head()` | the current committed head |"
#[test]
fn commit_ids_start_at_genesis_and_count_commits() {
    assert_eq!(CommitId::GENESIS, CommitId::new(0));
    let db = TestDb::new();
    assert_eq!(db.head().unwrap(), CommitId::GENESIS);
    // Only commit 2 writes; empty commits count too.
    for n in 1..=3 {
        let branch = db.begin().unwrap();
        if n == 2 {
            create(&db, branch, 1);
        }
        assert_eq!(db.commit(branch).unwrap(), CommitId::new(n));
        assert_eq!(db.head().unwrap(), CommitId::new(n));
    }
    // A discard does not.
    let discarded = db.begin().unwrap();
    create(&db, discarded, 2);
    db.discard(discarded).unwrap();
    assert_eq!(db.head().unwrap(), CommitId::new(3));
}

/// "Both: Copy, Eq, Ord, Hash, Display; new(u64), get() -> u64, From<u64>,
/// Into<u64>."
#[test]
fn ids_convert_to_and_from_u64() {
    fn traits<T: Copy + Eq + Ord + Hash + Display>() {}
    traits::<CommitId>();
    traits::<BranchId>();
    assert_eq!(CommitId::new(7).get(), 7);
    assert_eq!(CommitId::from(7), CommitId::new(7));
    assert_eq!(u64::from(CommitId::new(7)), 7);
    assert_eq!(BranchId::new(7).get(), 7);
    assert_eq!(BranchId::from(7), BranchId::new(7));
    assert_eq!(u64::from(BranchId::new(7)), 7);
}

/// "process-local, monotonic, never reused, never persisted"
#[test]
fn branch_ids_increase_and_are_never_reused() {
    let db = TestDb::new();
    let committed = db.begin().unwrap();
    db.commit(committed).unwrap();
    let discarded = db.begin().unwrap();
    db.discard(discarded).unwrap();
    let open = db.begin().unwrap();
    let ids = [committed, discarded, open];
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{ids:?}");
}

/// "A branch is an in-memory overlay over the head it was opened on, its
/// **origin**."
/// "| `begin()` | a new branch over the current head, with one open frame |"
/// "| `branch_info(b)` | `commit_id` = origin; … `sealed` |"
#[test]
fn a_branch_is_opened_over_the_current_head() {
    let db = TestDb::new();
    let first = db.begin().unwrap();
    assert_eq!(
        db.branch_info(first).unwrap(),
        BranchInfo {
            commit_id: CommitId::GENESIS,
            branch_id: first,
            version: 0,
            sealed: false,
        }
    );
    create(&db, first, 1);
    db.commit(first).unwrap();
    // A branch begun now sees the commit, and reports it as its origin.
    let second = db.begin().unwrap();
    assert_eq!(db.branch_info(second).unwrap().commit_id, CommitId::new(1));
    assert_eq!(branch_keys(&db, second), [1]);
    db.seal(second).unwrap();
    assert!(db.branch_info(second).unwrap().sealed);
}

/// "`version` = number of retained undo entries, not a revision counter (rollback
/// lowers it, an identical write adds none)"
#[test]
fn version_counts_retained_undo_entries() {
    let db = TestDb::new();
    let committed = db.begin().unwrap();
    db.create(
        committed,
        RecordOp::create(key(1), B).field("a", CellValue::from_u32(1)),
    )
    .result
    .unwrap();
    db.commit(committed).unwrap();
    let branch = db.begin().unwrap();
    let patch = |v| {
        db.patch(
            branch,
            RecordOp::patch(key(1), B).field("a", CellValue::from_u32(v)),
        )
        .result
        .unwrap();
    };
    // Identical to the committed value, then to the branch's own write.
    patch(1);
    assert_eq!(db.version(branch), 0);
    patch(2);
    let patched = db.version(branch);
    assert!(patched > 0);
    patch(2);
    assert_eq!(db.version(branch), patched);
    db.checkpoint(branch).unwrap();
    patch(3);
    let repatched = db.version(branch);
    assert!(repatched > patched);
    db.rollback(branch).unwrap();
    assert_eq!(db.version(branch), patched);
    // Another patch brings back the same version: it counts entries, not writes.
    patch(4);
    assert_eq!(db.version(branch), repatched);
}

/// "| `rollback(b)` | restores the start of the current frame, in memory, without
/// reading the store |"
/// "| `checkpoint(b)` | ends the current frame and opens a new one |"
#[test]
fn rollback_restores_the_start_of_the_current_frame() {
    let db = TestDb::new();
    // Without a checkpoint, the current frame is the one `begin` opened.
    let branch = db.begin().unwrap();
    create(&db, branch, 1);
    create(&db, branch, 2);
    db.rollback(branch).unwrap();
    assert_eq!(branch_keys(&db, branch), NONE);

    let branch = db.begin().unwrap();
    create(&db, branch, 1);
    db.checkpoint(branch).unwrap();
    create(&db, branch, 2);
    create(&db, branch, 3);
    db.rollback(branch).unwrap();
    assert_eq!(branch_keys(&db, branch), [1]);
    // A commit persists the kept frame, and nothing rolled back.
    db.commit(branch).unwrap();
    assert_eq!(keys(&db, ReadTarget::Head), [1]);
}

/// "A rollback restores the current frame's starting state and keeps its marker.
/// Another rollback without an intervening write or checkpoint steps back to the
/// preceding frame."
#[test]
fn rollback_keeps_its_marker_and_another_steps_back() {
    let db = TestDb::new();
    let branch = db.begin().unwrap();
    create(&db, branch, 1);
    db.checkpoint(branch).unwrap();
    create(&db, branch, 2);
    db.checkpoint(branch).unwrap();
    create(&db, branch, 3);
    db.rollback(branch).unwrap();
    assert_eq!(branch_keys(&db, branch), [1, 2]);
    // A write after it goes into the same frame, and is undone to the same marker.
    create(&db, branch, 4);
    db.rollback(branch).unwrap();
    assert_eq!(branch_keys(&db, branch), [1, 2]);
    // With nothing in between, each rollback steps back one frame.
    db.rollback(branch).unwrap();
    assert_eq!(branch_keys(&db, branch), [1]);
    db.rollback(branch).unwrap();
    assert_eq!(branch_keys(&db, branch), NONE);
}

/// "Fresh empty frames are not skipped."
#[test]
fn fresh_empty_frames_are_not_skipped() {
    let db = TestDb::new();
    let branch = db.begin().unwrap();
    create(&db, branch, 1);
    db.checkpoint(branch).unwrap();
    db.checkpoint(branch).unwrap();
    // One rollback for each empty frame, then the first frame's.
    db.rollback(branch).unwrap();
    assert_eq!(branch_keys(&db, branch), [1]);
    db.rollback(branch).unwrap();
    assert_eq!(branch_keys(&db, branch), [1]);
    db.rollback(branch).unwrap();
    assert_eq!(branch_keys(&db, branch), NONE);
}

/// "Once the first frame has been rolled back, a further rollback is
/// `NoFrameToRollback`; a write or checkpoint makes the last marker usable again."
#[test]
fn a_write_or_checkpoint_makes_the_last_marker_usable_again() {
    let db = TestDb::new();
    let branch = db.begin().unwrap();
    create(&db, branch, 1);
    db.rollback(branch).unwrap();
    assert_err!(db.rollback(branch), ApiError::NoFrameToRollback);
    // After a write.
    create(&db, branch, 2);
    db.rollback(branch).unwrap();
    assert_eq!(branch_keys(&db, branch), NONE);
    assert_err!(db.rollback(branch), ApiError::NoFrameToRollback);
    // After a checkpoint, which reuses that marker rather than adding a frame to
    // step back to.
    db.checkpoint(branch).unwrap();
    db.rollback(branch).unwrap();
    assert_err!(db.rollback(branch), ApiError::NoFrameToRollback);
}

/// "| `seal(b)` | computes both roots and freezes the branch; publishes nothing |"
/// "The `commit_id` it returns is provisional, since another branch may still win.
/// A repeated seal returns the cached result after checking the head again."
#[test]
fn seal_publishes_nothing_and_its_commit_id_is_provisional() {
    let db = TestDb::new();
    let (first, second) = (db.begin().unwrap(), db.begin().unwrap());
    create(&db, first, 1);
    create(&db, second, 2);
    let sealed = db.seal(first).unwrap();
    // Both name the next commit; only one can become it.
    assert_eq!(sealed.commit_id, CommitId::new(1));
    assert_eq!(db.seal(second).unwrap().commit_id, CommitId::new(1));
    // Nothing is published.
    assert_eq!(db.head().unwrap(), CommitId::GENESIS);
    assert_eq!(keys(&db, ReadTarget::Head), NONE);
    assert_eq!(db.seal(first).unwrap(), sealed);
}

/// "| `commit(b)` | seals if needed, then persists atomically and advances the head;
/// consumes the branch |"
#[test]
fn commit_seals_if_needed_and_advances_the_head() {
    let db = TestDb::new();
    // Twin branches, with the same writes over the same head: one sealed first.
    let (sealed, unsealed) = (db.begin().unwrap(), db.begin().unwrap());
    create(&db, sealed, 1);
    create(&db, unsealed, 1);
    let seal = db.seal(sealed).unwrap();
    let committed = db.commit(unsealed).unwrap();
    assert_eq!(committed, seal.commit_id);
    assert_eq!(db.head().unwrap(), committed);
    assert_eq!(keys(&db, ReadTarget::Head), [1]);
    assert_err!(db.branch_info(unsealed), ApiError::HandleInvalid);
    // Its implicit seal computed the twin's roots: the next commit records them.
    db.commit(db.begin().unwrap()).unwrap();
    let roots = db.read(ReadTarget::Head, reserved_key("#roots"));
    assert_eq!(
        roots.cells[1u64.to_be_bytes().as_slice()].as_bytes(),
        Some([seal.state_root, seal.index_root].concat().as_slice())
    );
    // A sealed branch commits as the commit its seal named.
    let branch = db.begin().unwrap();
    create(&db, branch, 2);
    let seal = db.seal(branch).unwrap();
    assert_eq!(db.commit(branch).unwrap(), seal.commit_id);
    assert_eq!(db.head().unwrap(), seal.commit_id);
}

/// "**Commit.** One store writer; the head is checked again inside it before any
/// row is written; then all buffered rows and the new head are written
/// atomically. On success the branch is consumed, and every other branch over the
/// old head becomes stale."
///
/// The losers' error is not checked: a stale `commit` may return `Conflict`
/// (D15, #173).
#[test]
fn exactly_one_of_racing_commits_wins() {
    let db = TestDb::new();
    let branches: Vec<BranchId> = (1..=8)
        .map(|n| {
            let branch = db.begin().unwrap();
            create(&db, branch, n);
            branch
        })
        .collect();
    let start = Barrier::new(branches.len());
    let results: Vec<Result<CommitId>> = std::thread::scope(|scope| {
        let handles: Vec<_> = branches
            .iter()
            .map(|&branch| {
                let (db, start) = (&*db, &start);
                scope.spawn(move || {
                    start.wait();
                    db.commit(branch)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let winners: Vec<usize> = (0..results.len()).filter(|&i| results[i].is_ok()).collect();
    let [winner] = winners[..] else {
        panic!("{results:?}")
    };
    assert_eq!(*results[winner].as_ref().unwrap(), CommitId::new(1));
    assert_eq!(db.head().unwrap(), CommitId::new(1));
    // Only the winner's write reached the head.
    assert_eq!(keys(&db, ReadTarget::Head), [winner as u8 + 1]);
}
