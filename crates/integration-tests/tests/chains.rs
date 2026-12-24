//! Long chains with commit gaps across every skip level: cells and containers
//! through many lives, pruned as they go, read against a model at every
//! retained target.

use std::collections::{BTreeMap, BTreeSet};

use golemdb_cells::{CellChange, CellKey, CellNameRef, CellReader, CellType, CellValue, Cells};
use golemdb_index::{
    ContainerId, Index, IndexKey, IndexReader, IndexTerm, PostingChange, TermRange,
};
use golemdb_merkle::{Keccak256Hasher, RootRef};
use golemdb_pruning::{Pruner, PruningConfig};
use golemdb_storage::{MemoryStore, Store, WriteTransaction};
use golemdb_storage_mdbx::MdbxStore;
use proptest::prelude::*;

type CellModel = BTreeMap<CellKey, CellValue>;
type IndexModel = BTreeMap<(usize, u64), BTreeSet<u64>>;

/// Gaps between commits, crossing block boundaries of every level.
const GAPS: [u64; 10] = [1, 1, 1, 2, 3, 15, 63, 255, 256, 1000];

/// One commit: its gap from `GAPS`; each cell's change (0 deletes it, 1 or 2
/// puts `big` of the value, the rest leave it); and each term's change (0
/// empties it, the rest add or remove postings by container and offset).
type Step = (usize, Vec<(u8, u64)>, Vec<(u8, Vec<(u64, u64, bool)>)>);

fn steps(count: usize) -> impl Strategy<Value = Vec<Step>> {
    let cell = (0u8..5, 0u64..8);
    let term = (
        0u8..6,
        prop::collection::vec((0u64..2, 0u64..5, any::<bool>()), 0..6),
    );
    let step = (
        0..GAPS.len(),
        prop::collection::vec(cell, 6),
        prop::collection::vec(term, 3),
    );
    prop::collection::vec(step, count)
}

fn big(n: u64) -> CellValue {
    let len = [0usize, 2, 5000, 30000][(n % 4) as usize];
    CellValue::from_bytes(&(0..len).map(|i| (i as u64 ^ n) as u8).collect::<Vec<_>>())
}

fn run(store: impl Store, steps: Vec<Step>, window: u64) {
    let hasher = Keccak256Hasher;
    let cells = Cells::new(&hasher);
    let index = Index::new(&hasher);
    let count = steps.len();
    let keys: Vec<CellKey> = (0..3u64)
        .flat_map(|r| [&b"a"[..], b"b"].map(move |n| CellKey::new(r, CellNameRef::raw(n))))
        .collect();
    let terms: Vec<IndexTerm> = (0..3u8)
        .map(|t| IndexTerm::new("t", CellType::Str, &[b'a' + t]).unwrap())
        .collect();
    let (mut cm, mut im): (CellModel, IndexModel) = Default::default();
    let mut snaps: Vec<(u64, CellModel, IndexModel)> = Vec::new();
    let (mut croot, mut iroot) = (RootRef::Empty, RootRef::Empty);
    {
        let mut tx = store.begin_write().unwrap();
        Pruner::initialize(&mut tx).unwrap();
        tx.commit().unwrap();
    }
    let mut commit = 0u64;
    snaps.push((0, cm.clone(), im.clone()));
    let pruner = Pruner::new(PruningConfig::new(window).with_roll_age(window));
    for (gap, cell_changes, term_changes) in steps {
        commit += GAPS[gap];
        let mut tx = store.begin_write().unwrap();
        let mut changes = Vec::new();
        for (k, (change, value)) in keys.iter().zip(cell_changes) {
            match change {
                0 => {
                    cm.remove(k);
                    changes.push(CellChange::Delete { key: k.clone() });
                }
                1 | 2 => {
                    let v = big(value);
                    cm.insert(k.clone(), v.clone());
                    changes.push(CellChange::Put {
                        key: k.clone(),
                        value: v,
                    });
                }
                _ => {}
            }
        }
        let update = cells.apply(&mut tx, commit, croot, changes).unwrap();
        croot = update.root;
        let mut postings = Vec::new();
        for (t, (change, postings_of)) in term_changes.into_iter().enumerate() {
            if change == 0 {
                // Empty the term: its containers leave graves.
                for ((tt, _), set) in im.iter_mut().filter(|((tt, _), _)| *tt == t) {
                    for id in std::mem::take(set) {
                        postings.push(PostingChange::Remove {
                            term: terms[*tt].clone(),
                            record_id: id,
                        });
                    }
                }
                continue;
            }
            for (container, offset, add) in postings_of {
                let id = container * 65_536 + offset;
                let set = im.entry((t, id >> 16)).or_default();
                if !add {
                    if set.remove(&id) {
                        postings.push(PostingChange::Remove {
                            term: terms[t].clone(),
                            record_id: id,
                        });
                    }
                } else if set.insert(id) {
                    postings.push(PostingChange::Add {
                        term: terms[t].clone(),
                        record_id: id,
                    });
                }
            }
        }
        im.retain(|_, s| !s.is_empty());
        let floor = Pruner::history_floor(&tx).unwrap();
        let writer = Index::new(&hasher).with_history_floor(floor);
        let update = writer.apply(&mut tx, commit, iroot, postings).unwrap();
        iroot = update.root;
        pruner.prune_history(&mut tx, commit, 0).unwrap();
        tx.commit().unwrap();
        snaps.push((commit, cm.clone(), im.clone()));
    }
    let floor = commit.saturating_sub(window);
    let tx = store.begin_read().unwrap();
    assert_eq!(Pruner::history_floor(&tx).unwrap(), floor);
    let mut checked = 0;
    for (i, (at, cmodel, imodel)) in snaps.iter().enumerate() {
        // The state at each commit holds until the next one.
        let next = snaps.get(i + 1).map_or(commit + 1, |s| s.0);
        for target in [*at, (*at + next) / 2, next - 1] {
            if target < floor || target > commit {
                continue;
            }
            checked += 1;
            let reader = CellReader::at(&tx, target);
            for k in &keys {
                assert_eq!(
                    reader.get(k).unwrap().as_ref(),
                    cmodel.get(k),
                    "{k:?} @{target}"
                );
            }
            for r in 0..3u64 {
                let got: BTreeMap<_, _> =
                    reader.scan_record(r).unwrap().map(Result::unwrap).collect();
                let want: BTreeMap<_, _> = cmodel
                    .iter()
                    .filter(|(k, _)| k.record_id() == r)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                assert_eq!(got, want, "record {r} @{target}");
            }
            let ireader = IndexReader::at(&tx, target);
            for (t, term) in terms.iter().enumerate() {
                for c in 0..2u64 {
                    let key = IndexKey {
                        term: term.clone(),
                        container_id: ContainerId::split(c << 16).0,
                    };
                    let got = ireader
                        .container(&key)
                        .unwrap()
                        .map(|x| x.iter().collect::<BTreeSet<_>>());
                    assert_eq!(got.as_ref(), imodel.get(&(t, c)), "t{t} c{c} @{target}");
                }
                let want: BTreeSet<u64> = imodel
                    .iter()
                    .filter(|((tt, _), _)| *tt == t)
                    .flat_map(|(_, s)| s.iter().copied())
                    .collect();
                let got: BTreeSet<u64> = ireader.postings(term).unwrap().treemap().iter().collect();
                assert_eq!(got, want, "postings t{t} @{target}");
            }
            let got: Vec<_> = IndexReader::at(&tx, target)
                .terms(TermRange::all())
                .unwrap()
                .map(|r| {
                    let (term, bitmap) = r.unwrap();
                    (term, bitmap.treemap().iter().collect::<BTreeSet<_>>())
                })
                .collect();
            let mut want: BTreeMap<usize, BTreeSet<u64>> = BTreeMap::new();
            for ((t, _), s) in imodel {
                want.entry(*t).or_default().extend(s.iter().copied());
            }
            let want: Vec<_> = want
                .into_iter()
                .map(|(t, s)| (terms[t].clone(), s))
                .collect();
            assert_eq!(got, want, "terms @{target}");
        }
    }
    // Head reads never see graves.
    let head = &snaps.last().unwrap().1;
    for r in 0..3u64 {
        let got: BTreeMap<_, _> = cells
            .scan_record(&tx, r)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            got.len(),
            head.keys().filter(|k| k.record_id() == r).count()
        );
    }
    cells.validate_root(&tx, croot).unwrap();
    index.validate_root(&tx, iroot).unwrap();
    assert!(checked > count / 10, "{checked}");
}

proptest! {
    // Each case is a long workload, so one per run.
    #![proptest_config(ProptestConfig::with_cases(1))]

    #[test]
    fn long_chains_memory_no_window(workload in steps(1500)) {
        run(MemoryStore::new(), workload, u64::MAX);
    }

    #[test]
    fn long_chains_memory_window(workload in steps(1500)) {
        run(MemoryStore::new(), workload, 120_000);
    }

    #[test]
    fn long_chains_mdbx_window(workload in steps(600)) {
        let dir = tempfile::tempdir().unwrap();
        run(MdbxStore::open(dir.path()).unwrap(), workload, 50_000);
    }
}
