use crate::support::mdbx as fixture;
use golemdb_index::{CONTAINER_LEAF_DOMAIN, INDEX_BRANCH_DOMAIN};

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
};

use golemdb_cells::{CellNameRef, CellType, CellValue, Width};
use golemdb_index::{
    Bitmap, BitmapContainer, ContainerId, INDEX_TRIE_PATH_BYTES, Index, IndexError, IndexKey,
    IndexTerm, PostingChange, Regions, TermRange, tables,
};
use golemdb_merkle::{HASH_BYTES, HashProvider, Keccak256Hasher, LeafRef, RootRef, Trie};
use golemdb_storage::{MemoryStore, ReadTransaction, Store, WriteTransaction, scan_prefix};
use proptest::prelude::*;

const HASH: Keccak256Hasher = Keccak256Hasher;
fn term(value: u8) -> IndexTerm {
    IndexTerm::new("tag", CellType::Str, &[b'a' + value]).unwrap()
}

/// The `str` terms of `tag` between the values of [`term`] `lower` and
/// `upper`, `None` when the bounds admit none.
fn tag_range(lower: Bound<u8>, upper: Bound<u8>) -> Option<TermRange> {
    let value = |n: u8| CellValue::from_str(&char::from(b'a' + n).to_string());
    let (lower, upper) = (lower.map(value), upper.map(value));
    TermRange::between(
        CellNameRef::raw(b"tag"),
        CellType::Str,
        lower.as_ref().map(CellValue::as_view),
        upper.as_ref().map(CellValue::as_view),
    )
    .unwrap()
}

fn add(t: &IndexTerm, id: u64) -> PostingChange {
    PostingChange::Add {
        term: t.clone(),
        record_id: id,
    }
}
fn remove(t: &IndexTerm, id: u64) -> PostingChange {
    PostingChange::Remove {
        term: t.clone(),
        record_id: id,
    }
}
fn rows(tx: &impl ReadTransaction, table: golemdb_storage::Table) -> Vec<golemdb_storage::Entry> {
    scan_prefix(tx, table, vec![])
        .unwrap()
        .collect::<golemdb_storage::Result<_>>()
        .unwrap()
}
/// The `Index` row key of a term's container `container_id`.
fn index_key(t: &IndexTerm, container_id: u64) -> Vec<u8> {
    let key = IndexKey {
        term: t.clone(),
        container_id: ContainerId::new(container_id).unwrap(),
    };
    key.encode()
}

/// The record ID at `offset` in container `container_id`.
fn record_id(container_id: u64, offset: u16) -> u64 {
    ContainerId::new(container_id).unwrap().record_id(offset)
}

/// A term's containers, each as its `hi48` bytes and value, `None` for a term absent
/// from the index.
fn root_for(tx: &impl ReadTransaction, t: &IndexTerm) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
    let containers: Vec<_> = rows(tx, tables::INDEX)
        .into_iter()
        .filter_map(|(key, value)| {
            let IndexKey { term, container_id } = IndexKey::decode(&key).unwrap();
            let hi48 = container_id.to_bytes();
            (&term == t).then(|| (hi48.to_vec(), value))
        })
        .collect();
    (!containers.is_empty()).then_some(containers)
}

// Compare both commitments to a fresh rebuild, not just flat query results.
fn assert_state(
    tx: &impl ReadTransaction,
    root: RootRef<INDEX_TRIE_PATH_BYTES>,
    expected: &BTreeMap<IndexTerm, BTreeSet<u64>>,
) {
    let index = Index::new(&HASH);
    let rebuilt_db = MemoryStore::new();
    let mut rebuilt_tx = rebuilt_db.begin_write().unwrap();
    let mut rebuilt_root = RootRef::Empty;
    for (term, ids) in expected {
        let bitmap = index.bitmap(tx, term).unwrap().unwrap();
        assert_eq!(bitmap.treemap().iter().collect::<BTreeSet<_>>(), *ids);
        rebuilt_root = index
            .apply(
                &mut rebuilt_tx,
                0,
                rebuilt_root,
                ids.iter().map(|id| add(term, *id)),
            )
            .unwrap()
            .root;
        assert_eq!(root_for(tx, term), root_for(&rebuilt_tx, term));
    }
    // Same content; the physical commit depends on each store's write history.
    assert_eq!(root.hash(&HASH), rebuilt_root.hash(&HASH));
    index.validate_root(tx, root).unwrap();
    index.verify(tx, root).unwrap();
    let actual_terms = index
        .terms(tx, TermRange::all())
        .unwrap()
        .map(|row| row.unwrap().0)
        .collect::<Vec<_>>();
    assert_eq!(actual_terms, expected.keys().cloned().collect::<Vec<_>>());
    // Independently verify that each container row is committed in the trie.
    let trie =
        Trie::<_, INDEX_TRIE_PATH_BYTES>::new(tables::INDEX_TRIE, INDEX_BRANCH_DOMAIN, &HASH);
    let mut leaves = rows(tx, tables::INDEX)
        .into_iter()
        .map(|(key, value)| {
            let IndexKey { term, container_id } = IndexKey::decode(&key).unwrap();
            let hi48 = container_id.to_bytes();
            let path = [&term.routing_path(&HASH)[..], &hi48].concat();
            let hash = HASH.hash_parts(&[&[CONTAINER_LEAF_DOMAIN], &path, &value]);
            LeafRef::new(path.try_into().unwrap(), hash)
        })
        .collect::<Vec<_>>();
    leaves.sort_by_key(|leaf| leaf.path);
    assert_eq!(
        trie.walk(tx, root)
            .collect::<golemdb_merkle::Result<Vec<_>>>()
            .unwrap(),
        leaves
    );
}

#[test]
fn empty_singleton_branches_and_last_posting_removal() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let mut tx = db.begin_write().unwrap();
    let t = term(0);
    index.validate_root(&tx, RootRef::Empty).unwrap();
    assert_eq!(index.bitmap(&tx, &t).unwrap(), None);
    let update = index
        .apply(&mut tx, 0, RootRef::Empty, [add(&t, 0)])
        .unwrap();
    assert!(matches!(update.root, RootRef::Leaf(_)));
    assert_eq!(update.changed_terms, std::slice::from_ref(&t));
    assert!(rows(&tx, tables::INDEX_TRIE.table()).is_empty());
    let update = index
        .apply(
            &mut tx,
            0,
            update.root,
            [
                add(&t, 65535),
                add(&t, 65536),
                add(&t, u64::MAX),
                add(&term(1), 8),
            ],
        )
        .unwrap();
    assert!(matches!(update.root, RootRef::Branch(_)));
    assert_state(
        &tx,
        update.root,
        &BTreeMap::from([
            (t.clone(), BTreeSet::from([0, 65535, 65536, u64::MAX])),
            (term(1), BTreeSet::from([8])),
        ]),
    );
    let update = index
        .apply(
            &mut tx,
            0,
            update.root,
            [
                remove(&term(1), 8),
                remove(&t, 0),
                remove(&t, 65535),
                remove(&t, 65536),
            ],
        )
        .unwrap();
    assert_state(
        &tx,
        update.root,
        &BTreeMap::from([(t.clone(), BTreeSet::from([u64::MAX]))]),
    );
    let update = index
        .apply(&mut tx, 0, update.root, [remove(&t, u64::MAX)])
        .unwrap();
    assert_eq!(update.root, RootRef::Empty);
    assert_eq!(update.changed_terms, std::slice::from_ref(&t));
    // Containers are live rows: removing the last posting leaves none.
    assert!(rows(&tx, tables::INDEX).is_empty());
}

#[test]
fn duplicate_changes_cancel_and_equal_terms_keep_separate_rows() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let mut tx = db.begin_write().unwrap();
    let a = term(0);
    let b = term(1);
    let update = index
        .apply(
            &mut tx,
            0,
            RootRef::Empty,
            [add(&a, 1), add(&a, 1), add(&b, 1)],
        )
        .unwrap();
    // Identical containers of different terms are separate rows, one per term.
    assert_eq!(rows(&tx, tables::INDEX).len(), 2);
    assert_eq!(root_for(&tx, &a), root_for(&tx, &b));
    let before = root_for(&tx, &a);
    let noop = index
        .apply(
            &mut tx,
            0,
            update.root,
            [
                remove(&a, 1),
                add(&a, 1),
                add(&a, 2),
                remove(&a, 2),
                remove(&b, 9),
            ],
        )
        .unwrap();
    assert_eq!(noop.root, update.root);
    assert!(noop.changed_terms.is_empty());
    let changed = index
        .apply(&mut tx, 0, noop.root, [add(&a, 2), add(&a, 65536)])
        .unwrap();
    assert_eq!(changed.changed_terms, std::slice::from_ref(&a));
    assert_ne!(root_for(&tx, &a), before);
    assert_eq!(root_for(&tx, &b), before);
    assert_eq!(
        index
            .bitmap(&tx, &b)
            .unwrap()
            .unwrap()
            .treemap()
            .iter()
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert_state(
        &tx,
        changed.root,
        &BTreeMap::from([(a, BTreeSet::from([1, 2, 65536])), (b, BTreeSet::from([1]))]),
    );
}

#[test]
fn singleton_cache_survives_inserting_an_earlier_container() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let mut tx = db.begin_write().unwrap();
    let t = term(0);
    let root = index
        .apply(&mut tx, 0, RootRef::Empty, [add(&t, record_id(9, 0))])
        .unwrap()
        .root;
    let root = index
        .apply(
            &mut tx,
            0,
            root,
            [
                add(&t, 1),
                add(&t, record_id(9, 1)),
                add(&t, record_id(12, 0)),
            ],
        )
        .unwrap()
        .root;
    assert_state(
        &tx,
        root,
        &BTreeMap::from([(
            t,
            BTreeSet::from([1, record_id(9, 0), record_id(9, 1), record_id(12, 0)]),
        )]),
    );
}

#[test]
fn snapshots_reopen_and_abort_keep_all_tables_consistent() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let t = term(0);
    let empty = db.begin_read().unwrap();
    let mut tx = db.begin_write().unwrap();
    let root = index
        .apply(&mut tx, 0, RootRef::Empty, [add(&t, 1)])
        .unwrap()
        .root;
    tx.commit().unwrap();
    assert_eq!(index.bitmap(&empty, &t).unwrap(), None);
    let old = db.begin_read().unwrap();
    index.validate_root(&old, root).unwrap();
    let singleton = root;
    let mut tx = db.begin_write().unwrap();
    let update = index
        .apply(&mut tx, 0, singleton, [add(&t, 65536), add(&term(1), 42)])
        .unwrap();
    tx.put(
        golemdb_storage::Table("Head"),
        b"root",
        &update.root.hash(&HASH),
    )
    .unwrap();
    tx.abort();
    let latest = db.begin_read().unwrap();
    assert_state(
        &latest,
        root,
        &BTreeMap::from([(t.clone(), BTreeSet::from([1]))]),
    );
    assert!(
        latest
            .get(golemdb_storage::Table("Head"), b"root")
            .unwrap()
            .is_none()
    );
    let mut tx = db.begin_write().unwrap();
    let next = index
        .apply(&mut tx, 0, singleton, [add(&t, 65536), add(&term(1), 42)])
        .unwrap()
        .root;
    tx.commit().unwrap();
    assert_state(
        &old,
        root,
        &BTreeMap::from([(t.clone(), BTreeSet::from([1]))]),
    );
    let latest = db.begin_read().unwrap();
    assert_state(
        &latest,
        next,
        &BTreeMap::from([
            (t, BTreeSet::from([1, 65536])),
            (term(1), BTreeSet::from([42])),
        ]),
    );
    assert!(index.validate_root(&latest, root).is_err()); // old singleton needs old flat state
}

#[test]
fn typed_range_and_prefix_scans() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let mut tx = db.begin_write().unwrap();
    index
        .apply(
            &mut tx,
            0,
            RootRef::Empty,
            (0..5).map(|i| add(&term(i), i as u64)),
        )
        .unwrap();
    let found = index
        .terms(
            &tx,
            tag_range(Bound::Included(1), Bound::Excluded(4)).unwrap(),
        )
        .unwrap()
        .map(|entry| entry.unwrap().0)
        .collect::<Vec<_>>();
    assert_eq!(found, vec![term(1), term(2), term(3)]);
    let prefix = TermRange::with_prefix(CellNameRef::raw(b"tag"), "c").unwrap();
    assert_eq!(
        index.terms(&tx, prefix).unwrap().next().unwrap().unwrap().0,
        term(2)
    );
    assert_eq!(tag_range(Bound::Included(3), Bound::Included(0)), None);
    // A key without the name separator is no term.
    tx.put(tables::INDEX, b"\x01", &[]).unwrap();
    let mut scan = index.terms(&tx, TermRange::all()).unwrap();
    assert!(scan.next().unwrap().is_err());
    assert!(scan.next().is_none());
    assert!(scan.next().is_none());
}

#[test]
fn run_scans_stay_in_their_run_and_load_each_bitmap() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let at =
        |name: &str, value: CellValue| IndexTerm::from_str_name(name, value.as_view()).unwrap();
    let run = [0, 5, u32::MAX].map(|n| at("a", CellValue::from_u32(n)));
    let neighbours = [
        at("a", CellValue::from_u64(1)),
        at("a", CellValue::from_str("")),
        at("ab", CellValue::from_u32(1)),
        at("b", CellValue::from_u32(1)),
    ];
    let mut tx = db.begin_write().unwrap();
    let changes = run
        .iter()
        .chain(&neighbours)
        .enumerate()
        .flat_map(|(n, t)| {
            let n = n as u64;
            [add(t, n), add(t, n + (1 << 40))]
        });
    index.apply(&mut tx, 0, RootRef::Empty, changes).unwrap();
    let u32_range = |lower: Bound<u32>, upper: Bound<u32>| {
        let (lower, upper) = (
            lower.map(CellValue::from_u32),
            upper.map(CellValue::from_u32),
        );
        TermRange::between(
            CellNameRef::raw(b"a"),
            CellType::Uint(Width::W4),
            lower.as_ref().map(CellValue::as_view),
            upper.as_ref().map(CellValue::as_view),
        )
        .unwrap()
    };
    let u32_run = |lower: Bound<u32>, upper: Bound<u32>| {
        let range = u32_range(lower, upper).unwrap();
        index
            .terms(&tx, range)
            .unwrap()
            .map(|entry| {
                let (term, bitmap) = entry.unwrap();
                let expected = index.bitmap(&tx, &term).unwrap().unwrap();
                assert_eq!(bitmap.treemap(), expected.treemap());
                term
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(u32_run(Bound::Unbounded, Bound::Included(u32::MAX)), run);
    assert_eq!(u32_run(Bound::Included(0), Bound::Unbounded), run);
    assert_eq!(
        u32_run(Bound::Excluded(0), Bound::Included(u32::MAX)),
        run[1..]
    );
    // Bounds that admit no value make no range, so no scan.
    for (lower, upper) in [
        (Bound::Included(5), Bound::Excluded(5)),
        (Bound::Excluded(5), Bound::Included(5)),
        (Bound::Excluded(5), Bound::Excluded(5)),
        (Bound::Included(6), Bound::Included(5)),
    ] {
        assert_eq!(u32_range(lower, upper), None, "{lower:?}..{upper:?}");
    }
    // Excluded neighbours with no value between are still a key range: the
    // scan finds no term in it.
    assert!(u32_run(Bound::Excluded(5), Bound::Excluded(6)).is_empty());
}

#[test]
fn confined_reads_hold_the_containers_of_the_given_regions() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    // Three terms of `tag`, each in regions 0 to 7 and in one far region,
    // and one of `tagz`, whose terms sort past all of `tag`'s: a range over
    // `tag` ends at one of its rows.
    let ids = |value: u8| {
        (0..8)
            .map(move |region| record_id(region, u16::from(value) + 1))
            .chain([record_id(1 << 30, 7)])
    };
    let neighbour = IndexTerm::new("tagz", CellType::Str, b"a").unwrap();
    let mut tx = db.begin_write().unwrap();
    let changes = (0..3)
        .flat_map(|value| ids(value).map(move |id| add(&term(value), id)))
        .chain(ids(0).map(|id| add(&neighbour, id)));
    index.apply(&mut tx, 0, RootRef::Empty, changes).unwrap();
    tx.commit().unwrap();
    let read = db.begin_read().unwrap();
    let regions_of = |regions: &[u64]| {
        let containers = regions
            .iter()
            .map(|&region| BitmapContainer::from_values(ContainerId::new(region).unwrap(), [0]));
        Regions::of(&Bitmap::from_containers(containers).unwrap())
    };
    for wanted in [
        &[3][..],
        &[0, 1, 2],
        &[1, 4, 7, 1 << 30],
        &[8, 9, 1 << 31],
        &[],
    ] {
        let regions = regions_of(wanted);
        for value in 0..4 {
            assert_eq!(
                index
                    .postings_within(&read, &term(value), &regions)
                    .unwrap(),
                index
                    .postings(&read, &term(value))
                    .unwrap()
                    .within(&regions),
                "{wanted:?}, {value}"
            );
        }
        // Every term in the range with containers in the regions is yielded
        // with them, and none past it. Each term holds all of regions 0 to 7
        // and the far one, so either every term has some or none has.
        let held = wanted.iter().any(|&region| region < 8 || region == 1 << 30);
        for (range, terms) in [
            (
                Some(TermRange::all()),
                vec![term(0), term(1), term(2), neighbour.clone()],
            ),
            (
                TermRange::of_name(CellNameRef::raw(b"tag"), None).ok(),
                vec![term(0), term(1), term(2)],
            ),
            (
                tag_range(Bound::Included(1), Bound::Unbounded),
                vec![term(1), term(2)],
            ),
            (
                tag_range(Bound::Unbounded, Bound::Excluded(2)),
                vec![term(0), term(1)],
            ),
            (
                tag_range(Bound::Excluded(0), Bound::Included(1)),
                vec![term(1)],
            ),
            (
                TermRange::with_prefix(CellNameRef::raw(b"tag"), "c").ok(),
                vec![term(2)],
            ),
        ] {
            let range = range.expect("the bounds admit a term");
            let confined = index
                .terms_within(&read, range.clone(), &regions)
                .unwrap()
                .collect::<golemdb_index::Result<Vec<_>>>()
                .unwrap();
            let full = index
                .terms(&read, range.clone())
                .unwrap()
                .map(|entry| entry.map(|(term, bitmap)| (term, bitmap.within(&regions))))
                .filter(|entry| {
                    entry
                        .as_ref()
                        .map_or(true, |(_, bitmap)| !bitmap.treemap().is_empty())
                })
                .collect::<golemdb_index::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(confined, full, "{wanted:?}, {range:?}");
            let yielded: Vec<_> = confined.into_iter().map(|(term, _)| term).collect();
            let expected = if held { terms } else { Vec::new() };
            assert_eq!(yielded, expected, "{wanted:?}, {range:?}");
        }
    }
}

#[test]
fn prefix_scans_hold_the_strings_that_start_with_the_prefix() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let at =
        |name: &str, value: CellValue| IndexTerm::from_str_name(name, value.as_view()).unwrap();
    // In key order: UTF-8 bytes.
    let strings = ["", "a", "ab", "ab\u{10FFFF}", "ac", "é", "\u{10FFFF}"]
        .map(|value| at("a", CellValue::from_str(value)));
    let neighbours = [
        at("a", CellValue::from_bytes4(*b"abcd")),
        at("ab", CellValue::from_str("ab")),
        at("b", CellValue::from_str("a")),
    ];
    let mut tx = db.begin_write().unwrap();
    let changes = strings
        .iter()
        .chain(&neighbours)
        .enumerate()
        .map(|(n, t)| add(t, n as u64));
    index.apply(&mut tx, 0, RootRef::Empty, changes).unwrap();
    let scan = |prefix: &str| {
        let range = TermRange::with_prefix(CellNameRef::raw(b"a"), prefix).unwrap();
        index
            .terms(&tx, range)
            .unwrap()
            .map(|entry| entry.unwrap().0)
            .collect::<Vec<_>>()
    };
    assert_eq!(scan(""), strings);
    assert_eq!(scan("a"), strings[1..5]);
    assert_eq!(scan("ab"), strings[2..4]);
    assert_eq!(scan("é"), strings[5..6]);
    assert_eq!(scan("\u{10FFFF}"), strings[6..]);
    assert!(scan("b").is_empty());
}

#[test]
fn name_scans_hold_the_terms_of_the_name_and_load_each_bitmap() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let at =
        |name: &str, value: CellValue| IndexTerm::from_str_name(name, value.as_view()).unwrap();
    // In key order: by type tag, then by value.
    let of_a = [
        at("a", CellValue::from_bool(true)),
        at("a", CellValue::from_str("")),
        at("a", CellValue::from_str("z")),
        at("a", CellValue::from_u32(0)),
        at("a", CellValue::from_u32(u32::MAX)),
        at("a", CellValue::from_u64(1)),
        at("a", CellValue::from_i32(-1)),
        at("a", CellValue::from_timestamp64(0)),
    ];
    // A name before `a`, longer names `a` is a prefix of (`-` is the least
    // byte a name continues with), and a name after it.
    let neighbours = [
        at("A", CellValue::from_u32(1)),
        at("a-", CellValue::from_u32(1)),
        at("ab", CellValue::from_str("")),
        at("b", CellValue::from_bool(false)),
    ];
    let mut tx = db.begin_write().unwrap();
    let changes = of_a
        .iter()
        .chain(&neighbours)
        .enumerate()
        .flat_map(|(n, t)| {
            let n = n as u64;
            [add(t, n), add(t, n + (1 << 40))]
        });
    index.apply(&mut tx, 0, RootRef::Empty, changes).unwrap();
    let scan = |ty: Option<CellType>| {
        let range = TermRange::of_name(CellNameRef::raw(b"a"), ty).unwrap();
        index
            .terms(&tx, range)
            .unwrap()
            .map(|entry| {
                let (term, bitmap) = entry.unwrap();
                let expected = index.bitmap(&tx, &term).unwrap().unwrap();
                assert_eq!(bitmap.treemap(), expected.treemap());
                term
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(scan(None), of_a);
    assert_eq!(scan(Some(CellType::Str)), of_a[1..3]);
    assert_eq!(scan(Some(CellType::Uint(Width::W4))), of_a[3..5]);
    assert!(scan(Some(CellType::Int(Width::W8))).is_empty());
}

#[test]
fn corrupt_missing_and_mismatched_state_fails_checks() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let mut tx = db.begin_write().unwrap();
    let t = term(0);
    let root = index
        .apply(&mut tx, 0, RootRef::Empty, [add(&t, 1)])
        .unwrap()
        .root;
    assert!(matches!(
        index.apply(&mut tx, 0, RootRef::Empty, [add(&t, 2)]),
        Err(IndexError::RootMismatch)
    ));
    assert!(
        index
            .validate_root(
                &tx,
                RootRef::Leaf(LeafRef::new([42; INDEX_TRIE_PATH_BYTES], [42; HASH_BYTES]))
            )
            .is_err()
    );
    assert!(index.validate_root(&tx, RootRef::Empty).is_err());
    let (table, container) = (tables::INDEX, index_key(&t, 0));
    let original = tx.get(table, &container).unwrap().unwrap();
    tx.delete(table, &container).unwrap();
    // Reads trust `Index`: without its container the term reads as absent,
    // but the root contradicts it on the next write.
    assert!(index.bitmap(&tx, &t).unwrap().is_none());
    assert!(index.apply(&mut tx, 0, root, [add(&t, 2)]).is_err());
    tx.put(table, &container, &[0; 6]).unwrap();
    assert!(index.bitmap(&tx, &t).is_err());
    assert!(index.apply(&mut tx, 0, root, [add(&t, 2)]).is_err());
    tx.put(table, &container, &original).unwrap();
    // The next batch is the next commit, keeping the first commit's rows intact.
    let root = index
        .apply(&mut tx, 1, root, [add(&t, 65536), add(&term(1), 1)])
        .unwrap()
        .root;
    let hash = root.hash(&HASH);
    let RootRef::Branch(branch) = root else {
        panic!("not a branch root")
    };
    let root_row =
        Trie::<_, INDEX_TRIE_PATH_BYTES>::new(tables::INDEX_TRIE, INDEX_BRANCH_DOMAIN, &HASH)
            .node_key(branch.commit, &[]);
    tx.delete(tables::INDEX_TRIE.table(), &root_row).unwrap();
    // A missing branch row is never mistaken for an empty or singleton root.
    assert!(index.validate_root(&tx, root).is_err());
    assert!(
        index
            .validate_root(
                &tx,
                RootRef::Leaf(LeafRef::new([0; INDEX_TRIE_PATH_BYTES], hash))
            )
            .is_err()
    ); // multiple container rows cannot be a singleton
}

/// A write checks each container it touches against the root, so a row
/// rewritten, deleted or added behind the root fails it. A container the
/// write does not touch is not checked.
#[test]
fn writes_check_the_containers_they_touch_and_no_others() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let t = term(0);
    let mut tx = db.begin_write().unwrap();
    let root = index
        .apply(
            &mut tx,
            1,
            RootRef::Empty,
            [add(&t, 1), add(&t, record_id(1, 0))],
        )
        .unwrap()
        .root;
    tx.commit().unwrap();
    let other = BitmapContainer::from_values(ContainerId::new(0).unwrap(), [7])
        .encode()
        .unwrap();
    // (container rewritten, its new value, record ID the write adds, detected)
    for (hi, value, id, detected) in [
        (0, Some(&other), 2, true),
        // Adding an already-present offset is a no-op, but its corrupt origin
        // still has to be checked against the root before returning no changes.
        (0, Some(&other), 7, true),
        (0, None, 2, true),
        (2, Some(&other), record_id(2, 1), true),
        (1, Some(&other), 2, false),
    ] {
        let mut tx = db.begin_write().unwrap();
        let key = index_key(&t, hi);
        match value {
            Some(value) => tx.put(tables::INDEX, &key, value).unwrap(),
            None => assert!(tx.delete(tables::INDEX, &key).unwrap()),
        }
        let result = index.apply(&mut tx, 2, root, [add(&t, id)]);
        if detected {
            assert!(
                matches!(result, Err(IndexError::RootMismatch)),
                "{hi}: {result:?}"
            );
        } else {
            assert!(result.is_ok(), "{hi}: {result:?}");
        }
    }
}

/// Verify checks every container, including one no write touches.
#[test]
fn verify_checks_every_container() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let t = term(0);
    let mut tx = db.begin_write().unwrap();
    let root = index
        .apply(
            &mut tx,
            1,
            RootRef::Empty,
            [add(&t, 1), add(&t, record_id(1, 0))],
        )
        .unwrap()
        .root;
    tx.commit().unwrap();
    index.verify(&db.begin_read().unwrap(), root).unwrap();
    let other = BitmapContainer::from_values(ContainerId::new(0).unwrap(), [7])
        .encode()
        .unwrap();
    // (container, its new value, `None` to delete)
    for (hi, value) in [
        (0, Some(&other)),
        (1, Some(&other)),
        (1, None),
        (2, Some(&other)),
    ] {
        let mut tx = db.begin_write().unwrap();
        let key = index_key(&t, hi);
        match value {
            Some(value) => tx.put(tables::INDEX, &key, value).unwrap(),
            None => assert!(tx.delete(tables::INDEX, &key).unwrap()),
        }
        let result = index.verify(&tx, root);
        assert!(
            matches!(result, Err(IndexError::RootMismatch)),
            "{hi}: {result:?}"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]
    #[test]
    fn random_batches_match_sets_and_fresh_rebuilds(batches in prop::collection::vec(prop::collection::vec((0u8..5, 0u8..12, any::<bool>()), 0..14), 0..16)) {
        let (_dir, db) = fixture::db(); let index = Index::new(&HASH);
        let mut tx = db.begin_write().unwrap(); let mut root = RootRef::Empty;
        let mut expected = BTreeMap::<IndexTerm, BTreeSet<u64>>::new();
        for batch in batches {
            let before = expected.keys().map(|t| (t.clone(), root_for(&tx, t))).collect::<BTreeMap<_, _>>();
            let changes = batch.into_iter().map(|(t, id, present)| {
                let t = term(t); let id = ContainerId::new(id as u64 / 3).unwrap().record_id(id as u16 % 3);
                if present { expected.entry(t.clone()).or_default().insert(id); add(&t, id) }
                else { if let Some(ids) = expected.get_mut(&t) { ids.remove(&id); if ids.is_empty() { expected.remove(&t); } } remove(&t, id) }
            }).collect::<Vec<_>>();
            let update = index.apply(&mut tx, 0, root, changes).unwrap(); root = update.root;
            let all_terms = before.keys().chain(expected.keys()).cloned().collect::<BTreeSet<_>>();
            let actual_changes = all_terms.into_iter().filter_map(|term| {
                let old = before.get(&term).cloned().flatten(); let new = root_for(&tx, &term);
                (old != new).then_some(term)
            }).collect::<Vec<_>>();
            prop_assert_eq!(update.changed_terms, actual_changes);
            assert_state(&tx, root, &expected);
            for t in (0..5).map(term) {
                let actual = index.bitmap(&tx, &t).unwrap()
                    .map(|bitmap| bitmap.treemap().iter().collect::<BTreeSet<_>>());
                prop_assert_eq!(actual.as_ref(), expected.get(&t));
            }
        }
    }
}
