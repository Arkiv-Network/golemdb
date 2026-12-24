//! Graves in `Index`: after every live row, one per container a term no
//! longer holds, until pruning passes its deletion. Head reads never touch
//! them.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

use golemdb_cells::{CellNameRef, CellType, CellValue};
use golemdb_index::{
    Bitmap, ContainerId, Index, IndexKey, IndexReader, IndexTerm, PostingChange, TermRange,
    is_grave, tables,
};
use golemdb_merkle::{Keccak256Hasher, RootRef};
use golemdb_pruning::{Pruner, PruningConfig};
use golemdb_storage::{
    Entry, MemoryStore, ReadCursor, ReadTransaction, Result, Store, Table, WriteTransaction,
    scan_prefix,
};
use proptest::prelude::*;

const HASH: Keccak256Hasher = Keccak256Hasher;

fn posting(term: &IndexTerm, record_id: u64, present: bool) -> PostingChange {
    let term = term.clone();
    match present {
        true => PostingChange::Add { term, record_id },
        false => PostingChange::Remove { term, record_id },
    }
}

/// Terms of several shapes: strings, and fixed-width values.
fn terms() -> Vec<IndexTerm> {
    let mut terms: Vec<_> = ["", "a", "b"]
        .map(|value| IndexTerm::new("s", CellType::Str, value.as_bytes()).unwrap())
        .to_vec();
    for value in [
        CellValue::from_u64(0),
        CellValue::from_u64(u64::MAX),
        CellValue::from_i32(-1),
    ] {
        terms.push(IndexTerm::from_str_name("n", value.as_view()).unwrap());
    }
    terms
}

/// Each term's live containers and the containers of its graves, in `Index`
/// order.
type Regions = BTreeMap<IndexTerm, (Vec<ContainerId>, Vec<ContainerId>)>;

fn regions(tx: &impl ReadTransaction) -> Regions {
    let mut regions = Regions::new();
    let mut graves_seen = false;
    for row in scan_prefix(tx, tables::INDEX, vec![]).unwrap() {
        let key = row.unwrap().0;
        let grave = is_grave(&key);
        assert!(grave || !graves_seen, "live row after the graves");
        graves_seen |= grave;
        let IndexKey { term, container_id } = IndexKey::decode(&key[usize::from(grave)..]).unwrap();
        let (live, gone) = regions.entry(term).or_default();
        match grave {
            true => gone.push(container_id),
            false => live.push(container_id),
        }
    }
    regions
}

/// Each term's postings, as a scan reads them.
fn scanned(
    scan: impl Iterator<Item = golemdb_index::Result<(IndexTerm, Bitmap)>>,
) -> BTreeMap<IndexTerm, BTreeSet<u64>> {
    scan.map(|row| {
        let (term, bitmap) = row.unwrap();
        (term, bitmap.treemap().iter().collect())
    })
    .collect()
}

/// One posting: its term, container and offset, and whether it is added.
type Posting = (usize, usize, u16, bool);

/// One commit's changes: one in ten empties a term, one in ten deletes a
/// record (its container and offset), and the rest change postings.
type Commit = (u8, usize, usize, u16, Vec<Posting>);

/// The phases of the workload: each window, for so many commits.
const PHASES: [(Option<u64>, usize); 4] = [(None, 40), (Some(3), 40), (None, 20), (Some(1), 40)];

fn commits() -> impl Strategy<Value = Vec<Commit>> {
    let terms = terms().len();
    let posting = (0..terms, 0usize..4, 0u16..4, any::<bool>());
    let commit = (
        0u8..10,
        0..terms,
        0usize..4,
        0u16..4,
        prop::collection::vec(posting, 1..=8),
    );
    let count: usize = PHASES.iter().map(|(_, commits)| commits).sum();
    prop::collection::vec(commit, count)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]
    /// After every commit of a random workload (adds, removes, containers
    /// emptied and refilled, whole terms emptied, a record's postings removed
    /// from every term), with pruning off, on, and switched: the live rows
    /// are exactly each term's live containers, and the graves, after them,
    /// exactly those it lost whose deletion pruning has not passed. Head and
    /// historical reads match the model throughout.
    #[test]
    fn graves_hold_exactly_the_removed_containers(commits in commits()) {
        graves_hold_the_removed_containers(commits);
    }
}

fn graves_hold_the_removed_containers(commits: Vec<Commit>) {
    let store = MemoryStore::new();
    let index = Index::new(&HASH);
    let terms = terms();
    let containers = [0, 1, 7, ContainerId::MAX.get()].map(|c| ContainerId::new(c).unwrap());
    let mut commits = commits.into_iter();
    // Postings per (term, container); deleted containers with their deletion.
    let mut live: BTreeMap<(usize, ContainerId), BTreeSet<u16>> = BTreeMap::new();
    let mut graves: BTreeMap<(usize, ContainerId), u64> = BTreeMap::new();
    let mut snapshots = vec![BTreeMap::new()];
    let mut root = RootRef::Empty;
    let mut tx = store.begin_write().unwrap();
    Pruner::initialize(&mut tx).unwrap();
    tx.commit().unwrap();
    let (mut deletions, mut recreations, mut pruned, mut commit) = (0, 0, 0, 0u64);
    for (window, count) in PHASES {
        for (action, t, c, offset, postings) in commits.by_ref().take(count) {
            commit += 1;
            let mut changes = Vec::new();
            let mut next = live.clone();
            match action {
                // Empty a whole term.
                0 => {
                    for ((_, c), set) in next.iter_mut().filter(|((tt, _), _)| *tt == t) {
                        for offset in std::mem::take(set) {
                            changes.push(posting(&terms[t], c.record_id(offset), false));
                        }
                    }
                }
                // Delete a record: its postings leave every term.
                1 => {
                    let c = containers[c];
                    for ((t, _), set) in next.iter_mut().filter(|((_, cc), _)| *cc == c) {
                        if set.remove(&offset) {
                            changes.push(posting(&terms[*t], c.record_id(offset), false));
                        }
                    }
                }
                _ => {
                    for (t, c, offset, present) in postings {
                        let c = containers[c];
                        let set = next.entry((t, c)).or_default();
                        let changed = match present {
                            true => set.insert(offset),
                            false => set.remove(&offset),
                        };
                        if changed {
                            changes.push(posting(&terms[t], c.record_id(offset), present));
                        }
                    }
                }
            }
            next.retain(|_, set| !set.is_empty());
            for key in live.keys().filter(|key| !next.contains_key(key)) {
                graves.insert(*key, commit);
                deletions += 1;
            }
            for key in next.keys().filter(|key| !live.contains_key(key)) {
                recreations += usize::from(graves.remove(key).is_some());
            }
            live = next;
            let mut tx = store.begin_write().unwrap();
            let floor = Pruner::history_floor(&tx).unwrap();
            let writer = Index::new(&HASH).with_history_floor(floor);
            root = writer.apply(&mut tx, commit, root, changes).unwrap().root;
            if let Some(window) = window {
                let pruner = Pruner::new(PruningConfig::new(window).with_roll_age(window));
                pruner.prune_history(&mut tx, commit, 0).unwrap();
                pruner.sweep_graves(&mut tx, 0, 0).unwrap();
            }
            tx.commit().unwrap();
            let mut postings: BTreeMap<usize, BTreeSet<u64>> = BTreeMap::new();
            for ((t, c), set) in &live {
                let ids = set.iter().map(|&offset| c.record_id(offset));
                postings.entry(*t).or_default().extend(ids);
            }
            snapshots.push(postings);

            let tx = store.begin_read().unwrap();
            let floor = Pruner::history_floor(&tx).unwrap();
            let before = graves.len();
            graves.retain(|_, deleted| *deleted >= floor);
            pruned += before - graves.len();
            let mut want = Regions::new();
            for &(t, c) in live.keys() {
                want.entry(terms[t].clone()).or_default().0.push(c);
            }
            for &(t, c) in graves.keys() {
                want.entry(terms[t].clone()).or_default().1.push(c);
            }
            assert_eq!(regions(&tx), want, "@{commit}");

            index.validate_root(&tx, root).unwrap();
            let at = |target: u64| -> BTreeMap<_, _> {
                (snapshots[target as usize].iter())
                    .map(|(t, ids)| (terms[*t].clone(), ids.clone()))
                    .collect()
            };
            let head = index.terms(&tx, TermRange::all()).unwrap();
            assert_eq!(scanned(head), at(commit));
            for (t, term) in terms.iter().enumerate() {
                let has = snapshots[commit as usize].contains_key(&t);
                assert_eq!(golemdb_index::term_exists(&tx, term).unwrap(), has);
                assert_eq!(index.bitmap(&tx, term).unwrap().is_some(), has);
            }
            for target in floor.max(commit.saturating_sub(5))..=commit {
                let scan = IndexReader::at(&tx, target)
                    .terms(TermRange::all())
                    .unwrap();
                assert_eq!(scanned(scan), at(target), "@{commit} at {target}");
                for (t, term) in terms.iter().enumerate() {
                    let ids: BTreeSet<_> = (IndexReader::at(&tx, target).postings(term).unwrap())
                        .treemap()
                        .iter()
                        .collect();
                    let want = snapshots[target as usize]
                        .get(&t)
                        .cloned()
                        .unwrap_or_default();
                    assert_eq!(ids, want, "@{commit} {t} at {target}");
                }
            }
        }
    }
    assert!(deletions > 20 && recreations > 3 && pruned > 5);
}

/// A storage access to a table; a step says whether it read a grave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Open(Table),
    Next(Table, bool),
    Value(Table),
}

/// Records every storage access.
struct Observed<R> {
    inner: R,
    accesses: RefCell<Vec<Access>>,
}

struct Cursor<'a, C> {
    inner: C,
    table: Table,
    accesses: &'a RefCell<Vec<Access>>,
}

impl<C> Cursor<'_, C> {
    fn step(&self, key: Option<&[u8]>) {
        let grave = key.is_some_and(is_grave);
        self.accesses
            .borrow_mut()
            .push(Access::Next(self.table, grave));
    }
}

impl<C: ReadCursor> ReadCursor for Cursor<'_, C> {
    fn next(&mut self) -> Result<Option<Entry>> {
        let row = self.inner.next()?;
        self.step(row.as_ref().map(|(key, _)| key.as_slice()));
        Ok(row)
    }

    fn prev(&mut self) -> Result<Option<Entry>> {
        let row = self.inner.prev()?;
        self.step(row.as_ref().map(|(key, _)| key.as_slice()));
        Ok(row)
    }

    fn with_next<T>(&mut self, inspect: impl FnOnce(Option<(&[u8], &[u8])>) -> T) -> Result<T> {
        let (table, accesses) = (self.table, self.accesses);
        self.inner.with_next(|row| {
            let grave = row.is_some_and(|(key, _)| is_grave(key));
            accesses.borrow_mut().push(Access::Next(table, grave));
            inspect(row)
        })
    }
}

impl<R: ReadTransaction> ReadTransaction for Observed<R> {
    type Cursor<'a>
        = Cursor<'a, R::Cursor<'a>>
    where
        Self: 'a;

    fn get(&self, table: Table, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.accesses.borrow_mut().push(Access::Value(table));
        self.inner.get(table, key)
    }

    fn with_value<T>(
        &self,
        table: Table,
        key: &[u8],
        inspect: impl FnOnce(Option<&[u8]>) -> T,
    ) -> Result<T> {
        self.accesses.borrow_mut().push(Access::Value(table));
        self.inner.with_value(table, key, inspect)
    }

    fn cursor(&self, table: Table, key: &[u8]) -> Result<Self::Cursor<'_>> {
        self.accesses.borrow_mut().push(Access::Open(table));
        Ok(Cursor {
            inner: self.inner.cursor(table, key)?,
            table,
            accesses: &self.accesses,
        })
    }
}

/// Records 0 to 999, each with a unique `created` (its ID) and a unique
/// `id` (its ID as four digits), and every record but each tenth then
/// deleted; or, without `delete`, only the records kept.
fn unique_values(delete: bool) -> MemoryStore {
    let store = MemoryStore::new();
    let index = Index::new(&HASH);
    let postings = |n: u64, present| {
        let created = IndexTerm::from_str_name("created", CellValue::from_u64(n).as_view());
        let id = IndexTerm::new("id", CellType::Str, format!("{n:04}").as_bytes());
        [created, id].map(|term| posting(&term.unwrap(), n, present))
    };
    let kept = |n: &u64| n.is_multiple_of(10);
    let mut tx = store.begin_write().unwrap();
    let created = (0..1000).filter(|n| delete || kept(n));
    let root = index.apply(
        &mut tx,
        1,
        RootRef::Empty,
        created.flat_map(|n| postings(n, true)),
    );
    let deleted = (0..1000).filter(|n| delete && !kept(n));
    let gone = deleted.flat_map(|n| postings(n, false));
    index.apply(&mut tx, 2, root.unwrap().root, gone).unwrap();
    tx.commit().unwrap();
    store
}

/// Head range, prefix and exists scans over attributes with a unique value
/// per record read exactly the live containers, however many were deleted:
/// one seek, then one step per live container and one past the last, and no
/// grave. A scan of the whole index reads the first grave past the last live
/// row, and no more. A deleted term's postings and presence take one seek
/// and one step.
#[test]
fn head_reads_read_exactly_the_live_containers() {
    let name = |name: &'static str| CellNameRef::raw(name.as_bytes());
    let value = CellValue::from_u64;
    let (low, high) = (value(100), value(900));
    let ranges = [
        // `created` in [100, 900): 80 live containers.
        (
            TermRange::between(
                name("created"),
                CellType::Uint(golemdb_cells::Width::W8),
                Bound::Included(low.as_view()),
                Bound::Excluded(high.as_view()),
            )
            .unwrap()
            .unwrap(),
            80,
            false,
        ),
        // `id` starting with `01`: 10.
        (TermRange::with_prefix(name("id"), "01").unwrap(), 10, false),
        // Every `created`: 100.
        (
            TermRange::of_name(name("created"), None).unwrap(),
            100,
            false,
        ),
        // Every term: 200, then the first grave, if any.
        (TermRange::all(), 200, true),
    ];
    let deleted = IndexTerm::from_str_name("created", value(1).as_view()).unwrap();
    for delete in [true, false] {
        let store = unique_values(delete);
        let read = store.begin_read().unwrap();
        let graves = scan_prefix(&read, tables::INDEX, vec![])
            .unwrap()
            .filter(|row| is_grave(&row.as_ref().unwrap().0))
            .count();
        assert_eq!(graves, if delete { 2 * 900 } else { 0 });
        let tx = Observed {
            inner: read,
            accesses: RefCell::new(vec![]),
        };
        let index = Index::new(&HASH);
        for (range, live, past_graves) in &ranges {
            let terms = index.terms(&tx, range.clone()).unwrap();
            assert_eq!(
                terms
                    .collect::<golemdb_index::Result<Vec<_>>>()
                    .unwrap()
                    .len(),
                *live
            );
            let mut steps = vec![Access::Next(tables::INDEX, false); *live];
            steps.push(Access::Next(tables::INDEX, delete && *past_graves));
            assert_eq!(
                tx.accesses.take(),
                [&[Access::Open(tables::INDEX)][..], &steps[..]].concat()
            );
        }
        assert!(!golemdb_index::term_exists(&tx, &deleted).unwrap());
        assert_eq!(index.bitmap(&tx, &deleted).unwrap(), None);
        let one = [
            Access::Open(tables::INDEX),
            Access::Next(tables::INDEX, false),
        ];
        assert_eq!(tx.accesses.take(), [one, one].concat());
    }
}
