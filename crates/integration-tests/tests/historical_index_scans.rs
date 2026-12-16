use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

use golemdb_cells::{CellNameRef, CellType, CellValue};
use golemdb_history::{HistoryError, Link, Node, parse_change};
use golemdb_index::{
    ContainerId, INDEX_TRIE_PATH_BYTES, Index, IndexError, IndexKey, IndexReader, IndexTerm,
    PostingChange, TermRange, grave_key, row,
    tables::{self, kind},
};
use golemdb_merkle::{Keccak256Hasher, RootRef};
use golemdb_storage::{
    MemoryStore, ReadCursor, ReadTransaction, StorageError, Store, Table, WriteTransaction,
    log_key, split_log_key,
};
use golemdb_storage_mdbx::MdbxStore;
use proptest::prelude::*;

type State = BTreeMap<IndexTerm, BTreeSet<u64>>;
type Terms = Vec<(IndexTerm, Vec<u64>)>;

fn term(name: &str, value: CellValue) -> IndexTerm {
    IndexTerm::from_str_name(name, value.as_view()).unwrap()
}

fn string(value: &str) -> IndexTerm {
    term("color", CellValue::from_str(value))
}

fn key(term: &IndexTerm, hi: u64) -> IndexKey {
    IndexKey {
        term: term.clone(),
        container_id: ContainerId::new(hi).unwrap(),
    }
}

fn posting(term: &IndexTerm, id: u64, present: bool) -> PostingChange {
    if present {
        PostingChange::Add {
            term: term.clone(),
            record_id: id,
        }
    } else {
        PostingChange::Remove {
            term: term.clone(),
            record_id: id,
        }
    }
}

fn publish(
    store: &impl Store,
    root: &mut RootRef<INDEX_TRIE_PATH_BYTES>,
    state: &mut State,
    commit: u64,
    changes: Vec<PostingChange>,
) {
    // Independent logical model: requests update sets, without reading history
    // or using the production container grouping/resolution code.
    for change in &changes {
        match change {
            PostingChange::Add { term, record_id } => {
                state.entry(term.clone()).or_default().insert(*record_id);
            }
            PostingChange::Remove { term, record_id } => {
                if let Some(ids) = state.get_mut(term) {
                    ids.remove(record_id);
                    if ids.is_empty() {
                        state.remove(term);
                    }
                }
            }
        }
    }
    let mut tx = store.begin_write().unwrap();
    let update = Index::new(&Keccak256Hasher)
        .apply(&mut tx, commit, *root, changes)
        .unwrap();
    *root = update.root;
    tx.commit().unwrap();
}

fn expected(state: &State, range: &TermRange) -> Terms {
    let (lower, upper) = range.bounds();
    state
        .iter()
        .filter(|(term, _)| {
            let bytes = term.as_bytes();
            let after = match lower {
                Bound::Unbounded => true,
                Bound::Included(low) => bytes >= low,
                Bound::Excluded(low) => bytes > low,
            };
            let before = match upper {
                Bound::Unbounded => true,
                Bound::Included(high) => bytes <= high,
                Bound::Excluded(high) => bytes < high,
            };
            after && before
        })
        .map(|(term, ids)| (term.clone(), ids.iter().copied().collect()))
        .collect()
}

fn scanned(reader: &IndexReader<'_, impl ReadTransaction>, range: TermRange) -> Terms {
    reader
        .terms(range)
        .unwrap()
        .map(|row| {
            let (term, bitmap) = row.unwrap();
            (term, bitmap.treemap().iter().collect())
        })
        .collect()
}

fn ranges() -> Vec<TermRange> {
    let name = CellNameRef::raw(b"color");
    let mut ranges = vec![TermRange::all()];
    for name in [
        name,
        CellNameRef::raw(b"colorful"),
        CellNameRef::raw(b"missing"),
    ] {
        for ty in [
            None,
            Some(CellType::Str),
            Some(CellValue::from_u64(0).as_view().cell_type()),
        ] {
            ranges.push(TermRange::of_name(name, ty).unwrap());
        }
    }
    for prefix in [
        "",
        "b",
        "blue",
        "blue\u{1}",
        "r",
        "é",
        "\u{10ffff}",
        "missing",
    ] {
        ranges.push(TermRange::with_prefix(name, prefix).unwrap());
    }
    let bounds = [
        Bound::Unbounded,
        Bound::Included(""),
        Bound::Excluded(""),
        Bound::Included("blue"),
        Bound::Excluded("blue"),
        Bound::Included("red"),
        Bound::Excluded("red"),
    ];
    for lower in bounds {
        for upper in bounds {
            let lower = lower.map(CellValue::from_str);
            let upper = upper.map(CellValue::from_str);
            if let Some(range) = TermRange::between(
                name,
                CellType::Str,
                lower.as_ref().map(CellValue::as_view),
                upper.as_ref().map(CellValue::as_view),
            )
            .unwrap()
            {
                ranges.push(range);
            }
        }
    }
    ranges
}

fn check(tx: &impl ReadTransaction, snapshots: &[State], earliest: usize, check_ranges: bool) {
    let all_terms = snapshots
        .iter()
        .flat_map(|state| state.keys().cloned())
        .chain([string("missing")])
        .collect::<BTreeSet<_>>();
    for (target, state) in snapshots.iter().enumerate().skip(earliest) {
        let reader = IndexReader::at(tx, target as u64);
        assert_eq!(
            scanned(&reader, TermRange::all()),
            expected(state, &TermRange::all()),
            "target {target}"
        );
        // Flattening the lower-level stream must neither duplicate memberships
        // nor omit deleted containers, independently of term assembly.
        let actual: Vec<_> = reader
            .containers_for_range(TermRange::all())
            .unwrap()
            .flat_map(|row| {
                let (key, container) = row.unwrap();
                container
                    .iter()
                    .map(|id| (key.term.clone(), id))
                    .collect::<Vec<_>>()
            })
            .collect();
        let reference: Vec<_> = state
            .iter()
            .flat_map(|(term, ids)| ids.iter().map(|id| (term.clone(), *id)))
            .collect();
        assert_eq!(actual, reference);
        for term in &all_terms {
            let expected = state
                .get(term)
                .map(|ids| ids.iter().copied().collect::<Vec<_>>());
            assert_eq!(
                reader
                    .bitmap(term)
                    .unwrap()
                    .map(|b| b.treemap().iter().collect::<Vec<_>>()),
                expected,
                "term {term:?}, target {target}"
            );
            assert_eq!(reader.term_exists(term).unwrap(), expected.is_some());
            assert_eq!(
                reader
                    .postings(term)
                    .unwrap()
                    .treemap()
                    .iter()
                    .collect::<Vec<_>>(),
                expected.unwrap_or_default()
            );
        }
        if check_ranges {
            for range in ranges() {
                assert_eq!(
                    scanned(&reader, range.clone()),
                    expected(state, &range),
                    "range {range:?}, target {target}"
                );
            }
            for value in [
                CellValue::from_str(""),
                CellValue::from_str("blue"),
                CellValue::from_str("blue\u{1}"),
                CellValue::from_str("7"),
                CellValue::from_u64(7),
            ] {
                let exact = term("color", value.clone());
                let range = TermRange::between(
                    CellNameRef::raw(b"color"),
                    value.as_view().cell_type(),
                    Bound::Included(value.as_view()),
                    Bound::Included(value.as_view()),
                )
                .unwrap()
                .unwrap();
                assert_eq!(
                    scanned(&reader, range),
                    reader
                        .bitmap(&exact)
                        .unwrap()
                        .map(|b| (exact, b.treemap().iter().collect()))
                        .into_iter()
                        .collect::<Vec<_>>()
                );
            }
        }
    }
    assert_eq!(
        scanned(&IndexReader::new(tx), TermRange::all()),
        expected(snapshots.last().unwrap(), &TermRange::all())
    );
}

fn timeline(store: &impl Store) -> Vec<State> {
    let mut root = RootRef::Empty;
    let mut state = State::new();
    let blue = string("blue");
    let seven = string("7");
    let number = term("color", CellValue::from_u64(7));
    publish(
        store,
        &mut root,
        &mut state,
        0,
        vec![
            posting(&blue, 1, true),
            posting(&blue, (1 << 16) + 2, true),
            posting(&blue, (2 << 16) + 3, true),
            posting(&string("blue\u{1}"), 1, true),
            posting(&string(""), 2, true),
            posting(&seven, 7, true),
            posting(&string("é"), 8, true),
            posting(&string("\u{10ffff}"), 9, true),
            posting(&term("stable", CellValue::from_bool(true)), 42, true),
            posting(&term("colorful", CellValue::from_str("blue")), 1, true),
        ],
    );
    let mut snapshots = vec![state.clone()];
    publish(
        store,
        &mut root,
        &mut state,
        1,
        vec![
            posting(&blue, 1, false),
            posting(&blue, (3 << 16) + 4, true),
            posting(&string("blue\u{1}"), 1, false),
            posting(&string("red"), 1, true),
        ],
    );
    snapshots.push(state.clone());
    let old_tx = store.begin_read().unwrap();
    let mut old_scan = IndexReader::at(&old_tx, 1).terms(TermRange::all()).unwrap();
    let first = old_scan.next().unwrap().unwrap();
    publish(
        store,
        &mut root,
        &mut state,
        2,
        vec![
            posting(&blue, (1 << 16) + 2, false),
            posting(&blue, (1 << 16) + 5, true),
            posting(&blue, (3 << 16) + 4, false),
            posting(&blue, u64::MAX, true),
            posting(&seven, 7, false),
            posting(&number, 7, true),
        ],
    );
    snapshots.push(state.clone());
    publish(
        store,
        &mut root,
        &mut state,
        3,
        vec![
            posting(&blue, (2 << 16) + 3, false),
            posting(&blue, 1, true),
            posting(&string("red"), 1, false),
            posting(&blue, 5 << 16, true),
            posting(&blue, 5 << 16, false),
        ],
    );
    snapshots.push(state.clone());
    publish(store, &mut root, &mut state, 4, vec![]);
    snapshots.push(state.clone());
    let old: Terms = std::iter::once(Ok(first))
        .chain(old_scan)
        .map(|row| {
            let (term, bitmap) = row.unwrap();
            (term, bitmap.treemap().iter().collect())
        })
        .collect();
    assert_eq!(old, expected(&snapshots[1], &TermRange::all()));
    check(&old_tx, &snapshots[..2], 0, true);
    check(&store.begin_read().unwrap(), &snapshots, 0, true);
    snapshots
}

#[test]
fn memory_scans_match_saved_states_across_publication() {
    timeline(&MemoryStore::new());
}

#[test]
fn mdbx_scans_match_saved_states_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let snapshots = timeline(&MdbxStore::open(dir.path()).unwrap());
    let store = MdbxStore::open(dir.path()).unwrap();
    check(&store.begin_read().unwrap(), &snapshots, 0, true);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn random_histories_match_independent_posting_sets(ops in prop::collection::vec((0usize..5, 0usize..6, any::<bool>()), 1..40)) {
        let store = MemoryStore::new();
        let mut root = RootRef::Empty;
        let mut state = State::new();
        let mut snapshots = vec![state.clone()];
        let terms = [string(""), string("blue"), string("blue\u{1}"), string("red"), term("color", CellValue::from_u64(7))];
        let ids = [0, 65535, 65536, (1 << 32) + 1, u64::MAX - 1, u64::MAX];
        for (step, (term, id, present)) in ops.into_iter().enumerate() {
            publish(&store, &mut root, &mut state, step as u64 + 1, vec![posting(&terms[term], ids[id], present)]);
            snapshots.push(state.clone());
        }
        check(&store.begin_read().unwrap(), &snapshots, 0, false);
    }
}

#[test]
fn ranges_reject_empty_intervals_and_nul_prefixes() {
    let name = CellNameRef::raw(b"color");
    let value = CellValue::from_str("blue");
    assert!(
        TermRange::between(
            name,
            CellType::Str,
            Bound::Included(value.as_view()),
            Bound::Excluded(value.as_view())
        )
        .unwrap()
        .is_none()
    );
    assert!(TermRange::with_prefix(name, "blue\0").is_err());
    assert!(IndexTerm::new("color", CellType::Str, b"blue\0").is_err());
}

#[derive(Debug, PartialEq, Eq)]
enum Access {
    Open(Table),
    Next(Table),
    Value(Table),
}

#[derive(Clone, Copy)]
enum Fail {
    Cursor(Table),
    Value(Table),
}

struct Observed<R> {
    inner: R,
    accesses: RefCell<Vec<Access>>,
    fail: Option<Fail>,
}

struct Cursor<'a, C> {
    inner: C,
    table: Table,
    accesses: &'a RefCell<Vec<Access>>,
    fail: bool,
}

impl<C: ReadCursor> ReadCursor for Cursor<'_, C> {
    fn next(&mut self) -> golemdb_storage::Result<Option<golemdb_storage::Entry>> {
        panic!("borrow cursor rows before copying payloads")
    }
    fn prev(&mut self) -> golemdb_storage::Result<Option<golemdb_storage::Entry>> {
        panic!("scan must not rewind")
    }
    fn with_next<T>(
        &mut self,
        inspect: impl FnOnce(Option<(&[u8], &[u8])>) -> T,
    ) -> golemdb_storage::Result<T> {
        self.accesses.borrow_mut().push(Access::Next(self.table));
        if self.fail {
            return Err(StorageError::Full);
        }
        self.inner.with_next(inspect)
    }
}

impl<R: ReadTransaction> ReadTransaction for Observed<R> {
    type Cursor<'a>
        = Cursor<'a, R::Cursor<'a>>
    where
        Self: 'a;
    fn get(&self, _: Table, _: &[u8]) -> golemdb_storage::Result<Option<Vec<u8>>> {
        panic!("borrow values before copying")
    }
    fn with_value<T>(
        &self,
        table: Table,
        key: &[u8],
        inspect: impl FnOnce(Option<&[u8]>) -> T,
    ) -> golemdb_storage::Result<T> {
        assert!(
            table == tables::INDEX || table == tables::LOG,
            "no trie or primary-cell reads"
        );
        self.accesses.borrow_mut().push(Access::Value(table));
        if matches!(self.fail, Some(Fail::Value(t)) if t == table) {
            return Err(StorageError::Full);
        }
        self.inner.with_value(table, key, inspect)
    }
    fn cursor(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Self::Cursor<'_>> {
        assert_eq!(table, tables::INDEX);
        self.accesses.borrow_mut().push(Access::Open(table));
        Ok(Cursor {
            inner: self.inner.cursor(table, key)?,
            table,
            accesses: &self.accesses,
            fail: matches!(self.fail, Some(Fail::Cursor(t)) if t == table),
        })
    }
}

fn observed<R>(inner: R, fail: Option<Fail>) -> Observed<R> {
    Observed {
        inner,
        accesses: RefCell::new(vec![]),
        fail,
    }
}

fn count(accesses: &[Access], access: Access) -> usize {
    accesses.iter().filter(|a| **a == access).count()
}

/// Publish each commit's changes in turn from an empty store.
fn published(commits: impl IntoIterator<Item = (u64, Vec<PostingChange>)>) -> MemoryStore {
    let store = MemoryStore::new();
    let mut root = RootRef::Empty;
    let mut state = State::new();
    for (commit, changes) in commits {
        publish(&store, &mut root, &mut state, commit, changes);
    }
    store
}

/// The change row of `key` at `commit`, its links kept, holding `preimage`.
fn with_preimage(tx: &impl ReadTransaction, commit: u64, key: &[u8], preimage: &[u8]) -> Vec<u8> {
    let logged = tx
        .get(tables::LOG, &log_key(commit, kind::INDEX_CHANGE, key))
        .unwrap()
        .unwrap();
    let old = parse_change(commit, &logged).unwrap().1.len();
    [&logged[..logged.len() - old], preimage].concat()
}

/// `key`'s live row, its stamp kept, holding `container`.
fn with_container(tx: &impl ReadTransaction, key: &[u8], container: &[u8]) -> Vec<u8> {
    let live = tx.get(tables::INDEX, key).unwrap().unwrap();
    row::join(container, row::split(&live).unwrap().1)
}

#[test]
fn absent_candidates_can_be_stopped_before_more_work() {
    let term = string("blue");
    let store = published([
        (0, vec![]),
        (
            1,
            (0..1000)
                .map(|hi| posting(&term, (hi << 16) + 1, true))
                .collect(),
        ),
    ]);
    let tx = observed(store.begin_read().unwrap(), None);
    let mut scan = IndexReader::at(&tx, 0).containers_for_term(&term).unwrap();
    assert_eq!(
        tx.accesses.take(),
        [Access::Open(tables::INDEX), Access::Open(tables::INDEX)]
    );
    let mut attempts = 0;
    let result: Result<Option<()>, Box<dyn std::error::Error>> = scan.next_with(
        &mut attempts,
        |n, work| {
            if work != golemdb_history::ReadOperation::Advance(tables::INDEX) {
                return Ok(());
            }
            *n += 1;
            if *n <= 3 {
                Ok(())
            } else {
                Err("budget exhausted".into())
            }
        },
        |_, _, _| panic!("all candidates are absent"),
    );
    assert_eq!(result.unwrap_err().to_string(), "budget exhausted");
    assert_eq!(attempts, 4);
    // Two live rows and the dead side, which has none; creations are absent
    // before their commit without reading a change row.
    assert_eq!(
        tx.accesses.take(),
        [const { Access::Next(tables::INDEX) }; 3]
    );
    assert!(scan.next().is_none());
    assert!(scan.next().is_none());
    assert!(tx.accesses.take().is_empty());
}

#[test]
fn hooks_can_refuse_before_cursor_work_or_selected_payload_decoding() {
    let term = string("blue");
    let k = key(&term, 0).encode();
    let store = published([
        (0, vec![posting(&term, 1, true)]),
        (1, vec![posting(&term, 2, true)]),
    ]);
    // Invalid bytes make any accidental eager decoding observable.
    let mut tx = store.begin_write().unwrap();
    let live = with_container(&tx, &k, b"malformed");
    let change = with_preimage(&tx, 1, &k, b"malformed");
    tx.put(tables::INDEX, &k, &live).unwrap();
    tx.put(tables::LOG, &log_key(1, kind::INDEX_CHANGE, &k), &change)
        .unwrap();
    tx.commit().unwrap();
    for target in [None, Some(0), Some(1)] {
        let tx = observed(store.begin_read().unwrap(), None);
        let reader = target.map_or_else(|| IndexReader::new(&tx), |t| IndexReader::at(&tx, t));
        let mut scan = reader.containers_for_term(&term).unwrap();
        tx.accesses.take();
        let result: Result<Option<()>, Box<dyn std::error::Error>> = scan.next_with(
            &mut (),
            |_, _| Err("refused".into()),
            |_, _, _| panic!("before work"),
        );
        assert_eq!(result.unwrap_err().to_string(), "refused");
        assert!(tx.accesses.take().is_empty());
        let mut scan = reader.containers_for_term(&term).unwrap();
        tx.accesses.take();
        let result: Result<Option<()>, Box<dyn std::error::Error>> = scan.next_with(
            &mut (),
            |_, _| Ok(()),
            |_, _, bytes| {
                assert_eq!(bytes, b"malformed");
                Err("decode refused".into())
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "decode refused");
        if target.is_none() {
            assert_eq!(tx.accesses.take(), [Access::Next(tables::INDEX)]);
        }
        tx.accesses.take();
        assert!(scan.next().is_none());
        assert!(tx.accesses.take().is_empty());
        let mut scan = reader.containers_for_term(&term).unwrap();
        let mut attempts = 0;
        for expected in [Some(9), None] {
            let actual: golemdb_index::Result<_> = scan.next_with(
                &mut attempts,
                |n, _| {
                    *n += 1;
                    Ok(())
                },
                |_, _, bytes| Ok(bytes.len()),
            );
            assert_eq!(actual.unwrap(), expected);
        }
        // Historically: both sides' first rows, the live row in place (at 1)
        // or its change row (at 0), then the live side's end.
        assert_eq!(attempts, if target.is_none() { 2 } else { 4 });
        tx.accesses.take();
        assert!(scan.next().is_none());
        assert!(tx.accesses.take().is_empty());
    }
}

#[test]
fn scans_use_one_pass_and_live_reads_need_no_history_or_point_lookups() {
    let terms = [string("blue"), string("red")];
    let changes = |change: fn(&IndexTerm, u64) -> Vec<PostingChange>| {
        terms
            .iter()
            .flat_map(|term| (0..4).flat_map(move |hi| change(term, hi << 16)))
            .collect()
    };
    let store = published([
        (0, changes(|term, id| vec![posting(term, id + 1, true)])),
        (
            1,
            changes(|term, id| vec![posting(term, id + 1, false), posting(term, id + 2, true)]),
        ),
    ]);
    for target in [None, Some(0), Some(1)] {
        let tx = observed(store.begin_read().unwrap(), None);
        let reader = target.map_or_else(|| IndexReader::new(&tx), |t| IndexReader::at(&tx, t));
        let scan = reader.terms(TermRange::all()).unwrap();
        let opens = tx.accesses.take();
        assert_eq!(opens.len(), if target.is_some() { 2 } else { 1 });
        let terms = scan.collect::<golemdb_index::Result<Vec<_>>>().unwrap();
        assert_eq!(terms.len(), 2);
        assert!(terms.iter().all(|(_, bitmap)| bitmap.treemap().len() == 4));
        let accesses = tx.accesses.take();
        if target.is_some() {
            // The live rows once, and one read of the empty dead region.
            assert_eq!(count(&accesses, Access::Next(tables::INDEX)), 9 + 1);
            assert_eq!(count(&accesses, Access::Open(tables::INDEX)), 0);
            let table = if target == Some(0) {
                tables::LOG
            } else {
                tables::INDEX
            };
            assert_eq!(count(&accesses, Access::Value(table)), 8);
            assert_eq!(accesses.len(), 18);
        } else {
            assert_eq!(count(&accesses, Access::Next(tables::INDEX)), 9);
            assert_eq!(accesses.len(), 9);
        }
    }
}

#[test]
fn returning_one_term_does_not_resolve_all_absent_later_terms() {
    let first = string("0000");
    let store = published([
        (0, vec![posting(&first, 1, true)]),
        (
            1,
            [posting(&first, 1, false), posting(&first, 2, true)]
                .into_iter()
                .chain((1..1000).map(|n| posting(&string(&format!("{n:04}")), 1, true)))
                .collect(),
        ),
    ]);
    let tx = observed(store.begin_read().unwrap(), None);
    let mut scan = IndexReader::at(&tx, 0).terms(TermRange::all()).unwrap();
    tx.accesses.take();
    let (term, bitmap) = scan.next().unwrap().unwrap();
    assert_eq!(term, first);
    assert_eq!(bitmap.treemap().iter().collect::<Vec<_>>(), [1]);
    let accesses = tx.accesses.take();
    // Only the current candidate and one candidate from the next term, and
    // one read of the empty dead region.
    assert_eq!(count(&accesses, Access::Next(tables::INDEX)), 2 + 1);
    assert_eq!(count(&accesses, Access::Open(tables::INDEX)), 0);
    assert_eq!(count(&accesses, Access::Value(tables::LOG)), 1);
    assert_eq!(accesses.len(), 4);
}

#[test]
fn storage_errors_are_terminal_for_container_and_term_scans() {
    let term = string("blue");
    let store = published([
        (0, vec![posting(&term, 1, true)]),
        (1, vec![posting(&term, 2, true)]),
    ]);
    for (target, fail) in [
        (0, Fail::Cursor(tables::INDEX)),
        (0, Fail::Value(tables::LOG)),
        (1, Fail::Value(tables::INDEX)),
    ] {
        let tx = observed(store.begin_read().unwrap(), Some(fail));
        let reader = IndexReader::at(&tx, target);
        let mut containers = reader.containers_for_term(&term).unwrap();
        assert!(containers.next().unwrap().is_err());
        tx.accesses.take();
        assert!(containers.next().is_none());
        assert!(tx.accesses.take().is_empty());
        let mut terms = reader.terms(TermRange::all()).unwrap();
        assert!(terms.next().unwrap().is_err());
        tx.accesses.take();
        assert!(terms.next().is_none());
        assert!(terms.next().is_none());
        assert!(tx.accesses.take().is_empty());
    }
}

#[test]
fn malformed_later_containers_never_emit_partial_terms() {
    for defect in 0..6 {
        let term = string("blue");
        let first = key(&term, 0);
        let second = key(&term, 1).encode();
        // The second container changes at 1, so reads at 0 resolve it.
        let mut commits = vec![(0, vec![posting(&term, 1, true)])];
        if defect < 4 {
            commits[0].1.push(posting(&term, (1 << 16) + 1, true));
            commits.push((1, vec![posting(&term, (1 << 16) + 2, true)]));
        }
        let store = published(commits);
        let mut tx = store.begin_write().unwrap();
        let change = log_key(1, kind::INDEX_CHANGE, &second);
        match defect {
            0 => {
                tx.delete(tables::LOG, &change).unwrap();
            }
            1 => {
                let live = tx.get(tables::INDEX, &second).unwrap().unwrap();
                let stamp = Link::stamp_len(&live).unwrap();
                let bad = [&live[..live.len() - stamp], &[0x7f], &[0xff; 9]].concat();
                tx.put(tables::INDEX, &second, &bad).unwrap();
            }
            2 => {
                let bad = with_preimage(&tx, 1, &second, b"bad container");
                tx.put(tables::LOG, &change, &bad).unwrap();
            }
            3 => {
                tx.put(tables::INDEX, &second, b"").unwrap();
            }
            4 => {
                // A grave whose key is truncated, after the valid first
                // key in byte order.
                let mut encoded = grave_key(&key(&term, 256).encode());
                encoded.pop();
                let node = Node::created(0).next(1).grave();
                tx.put(tables::INDEX, &encoded, &node).unwrap();
            }
            5 => {
                let mut encoded = second.clone();
                encoded.push(0);
                tx.put(tables::INDEX, &encoded, &row::created(b"container", 0))
                    .unwrap();
            }
            _ => unreachable!(),
        }
        tx.commit().unwrap();
        let tx = store.begin_read().unwrap();
        let reader = IndexReader::at(&tx, 0);
        let mut containers = reader.containers_for_term(&term).unwrap();
        assert_eq!(containers.next().unwrap().unwrap().0, first);
        let error = containers.next().unwrap().unwrap_err();
        if defect == 0 {
            assert!(matches!(
                error,
                IndexError::History(HistoryError::MissingChange { .. })
            ));
        }
        if defect == 1 {
            assert!(matches!(error, IndexError::Corruption(_)));
        }
        assert!(containers.next().is_none());
        let mut terms = reader.terms(TermRange::all()).unwrap();
        assert!(
            terms.next().unwrap().is_err(),
            "defect {defect}: must not emit first container alone"
        );
        assert!(terms.next().is_none());
        assert!(reader.bitmap(&term).is_err());
    }
}

#[test]
fn preimages_override_corrupt_live_payloads_and_absence_is_not_term_presence() {
    let term = string("blue");
    let future = string("red");
    let old = string("old");
    let store = published([
        (0, vec![posting(&term, 1, true), posting(&old, 1, true)]),
        // A container deleted at or before the target is absent then.
        (1, vec![posting(&old, 1, false)]),
        (2, vec![posting(&term, 2, true), posting(&future, 1, true)]),
    ]);
    let mut tx = store.begin_write().unwrap();
    for key in [key(&term, 0).encode(), key(&future, 0).encode()] {
        let corrupt = with_container(&tx, &key, b"corrupt live");
        tx.put(tables::INDEX, &key, &corrupt).unwrap();
    }
    tx.commit().unwrap();
    let tx = observed(store.begin_read().unwrap(), None);
    let reader = IndexReader::at(&tx, 1);
    assert_eq!(
        scanned(&reader, TermRange::all()),
        vec![(term.clone(), vec![1])]
    );
    assert!(!reader.term_exists(&future).unwrap());
    assert!(reader.bitmap(&future).unwrap().is_none());
    assert!(reader.postings(&future).unwrap().treemap().is_empty());
    assert!(IndexReader::new(&tx).bitmap(&term).is_err());
}

fn check_partial_cleanup(store: &impl Store) {
    let snapshots = timeline(store);
    let old = store.begin_read().unwrap();
    let mut earliest = 0;
    // Test-only cleanup of the change rows through commit 2, three at a time in
    // key order, as pruning drops history below its floor.
    loop {
        let mut tx = store.begin_write().unwrap();
        let batch: Vec<_> = golemdb_storage::scan_prefix(&tx, tables::LOG, vec![])
            .unwrap()
            .map(|row| row.unwrap().0)
            .filter(|key| {
                let (commit, row_kind, _) = split_log_key(key).unwrap();
                commit <= 2 && row_kind == kind::INDEX_CHANGE
            })
            .take(3)
            .collect();
        let Some(last) = batch.last() else { break };
        earliest = split_log_key(last).unwrap().0 as usize;
        for key in &batch {
            tx.delete(tables::LOG, key).unwrap();
        }
        tx.commit().unwrap();
        check(&store.begin_read().unwrap(), &snapshots, earliest, true);
    }
    assert_eq!(earliest, 2);
    check(&old, &snapshots, 0, true);
    // Exact postings and range scans can complete with only flat rows and pre-images.
    let mut tx = store.begin_write().unwrap();
    let trie = tables::INDEX_TRIE.table();
    let keys: Vec<_> = golemdb_storage::scan_prefix(&tx, trie, vec![])
        .unwrap()
        .map(|row| row.unwrap().0)
        .filter(|key| split_log_key(key).unwrap().1 == kind::INDEX_TRIE)
        .collect();
    assert!(!keys.is_empty());
    for key in keys {
        tx.delete(trie, &key).unwrap();
    }
    check(&tx, &snapshots, earliest, true);
}

#[test]
fn retained_scans_match_saved_states_after_each_partial_batch() {
    check_partial_cleanup(&MemoryStore::new());
    let dir = tempfile::tempdir().unwrap();
    check_partial_cleanup(&MdbxStore::open(dir.path()).unwrap());
}
