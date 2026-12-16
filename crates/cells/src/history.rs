//! Cell history. Each `Cell` row carries the cell's last change as a skip-chain
//! node (see [`crate::row`] and [`golemdb_history::Chains`]), so a commit
//! updates it on the page it already rewrites. Each other change has one `Log`
//! row, keyed by commit first, holding its links and pre-image; a creation
//! stores none, and a missing selected change row is an error. A deleted
//! cell's live row goes and the deletion's node moves to its grave, after
//! every live cell in `Cell`, so one chain spans all of the cell's lives;
//! an empty pre-image is a change from absent.
//!
//! ```
//! use golemdb_cells::{CellChange, CellKey, CellNameRef, CellReader, CellValue, Cells};
//! use golemdb_merkle::{Keccak256Hasher, RootRef};
//! use golemdb_storage::{MemoryStore, Store, WriteTransaction};
//!
//! let db = MemoryStore::new();
//! let key = CellKey::new(64, CellNameRef::raw(b"name"));
//! let mut tx = db.begin_write()?;
//! Cells::new(&Keccak256Hasher).apply(&mut tx, 1, RootRef::Empty, [
//!     CellChange::Put { key: key.clone(), value: CellValue::from_str("Alice") },
//! ])?;
//! tx.commit()?;
//! let tx = db.begin_read()?;
//! assert!(CellReader::at(&tx, 0).get(&key)?.is_none());
//! assert_eq!(CellReader::at(&tx, 1).get(&key)?, Some(CellValue::from_str("Alice")));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::ops::ControlFlow;

use golemdb_history::{HistoryError, Last, Node, ReadOperation};
use golemdb_storage::ReadTransaction;

use crate::{CellError, Result, grave_key, row, tables};

/// The deletion node in the grave of the cell `key`, if it has one.
pub(crate) fn grave(tx: &impl ReadTransaction, key: &[u8]) -> Result<Option<Node>> {
    tx.with_value(tables::CELL, &grave_key(key), |row| {
        row.map(row::grave_node)
    })?
    .transpose()
}

/// Resolve raw bytes before domain parsing or allocation, just like live reads,
/// borrowing the live row or the selected change's row without copying it.
/// `before` authorizes the live row's lookup, the grave's when the live row
/// is absent, and each change row the walk reads. The owner must validate
/// target/head and retention coverage first.
pub(crate) fn with_encoded_value<C, T, E>(
    tx: &impl ReadTransaction,
    key: &[u8],
    target: u64,
    context: &mut C,
    mut before: impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
    inspect: impl FnOnce(&mut C, Option<&[u8]>) -> std::result::Result<T, E>,
) -> std::result::Result<T, E>
where
    E: From<CellError> + From<HistoryError>,
{
    let mut inspect = Some(inspect);
    // A row whose last change is at or before the target is read in place.
    before(context, ReadOperation::Lookup(tables::CELL))?;
    let read = tx
        .with_value(tables::CELL, key, |stored| -> std::result::Result<_, E> {
            let Some(stored) = stored else {
                return Ok(ControlFlow::Continue(None));
            };
            let (value, node) = row::split(stored)?;
            Ok(match inspect.take_if(|_| node.commit <= target) {
                Some(inspect) => ControlFlow::Break(inspect(context, Some(value))?),
                None => ControlFlow::Continue(Some(Last::Node(node))),
            })
        })
        .map_err(CellError::from)??;
    let last = match read {
        ControlFlow::Break(value) => return Ok(value),
        ControlFlow::Continue(Some(last)) => Some(last),
        ControlFlow::Continue(None) => {
            before(context, ReadOperation::Lookup(tables::CELL))?;
            grave(tx, key)?.map(Last::Grave)
        }
    };
    let inspect = inspect.expect("not yet inspected");
    tables::CELL_CHAINS.resolve(tx, key, last, target, (context, before), inspect)
}

/// Resolve the cell `key` at `target` from its last change, and `inspect` its
/// value then (`None`: absent). A live row changed at or before `target` is
/// read in place, after a lookup `before` authorizes; otherwise the walk
/// along the cell's chain reads the change rows `before` authorizes.
pub(crate) fn resolve<C, T, E>(
    tx: &impl ReadTransaction,
    key: &[u8],
    last: Last,
    target: u64,
    context: &mut C,
    mut before: impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
    inspect: impl FnOnce(&mut C, Option<&[u8]>) -> std::result::Result<T, E>,
) -> std::result::Result<T, E>
where
    E: From<CellError> + From<HistoryError>,
{
    if last.is_live_at(target) {
        before(context, ReadOperation::Lookup(tables::CELL))?;
        return tx
            .with_value(tables::CELL, key, |row| {
                inspect(context, row.map(row::value).transpose()?)
            })
            .map_err(CellError::from)?;
    }
    tables::CELL_CHAINS.resolve(tx, key, Some(last), target, (context, before), inspect)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use golemdb_merkle::{Keccak256Hasher, RootRef};
    use golemdb_storage::{MemoryStore, Store, WriteTransaction};
    use proptest::prelude::*;

    use crate::{CellChange, CellKey, CellNameRef, CellReader, CellValue, Cells};

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        /// Random puts and deletes over many commits, raw names starting
        /// with 0xFE or 0xFF included: every cell and record scan at every
        /// commit matches a model, through deletions and re-creations. After
        /// each commit the live rows are exactly the live cells, and the
        /// graves, after them, exactly the deleted ones.
        #[test]
        fn cell_history_matches_a_model_at_every_commit(
            commits in prop::collection::vec(
                prop::collection::vec((0u64..6, 0usize..6, 0u8..3, 0u8..4), 0..12),
                1..120,
            )
        ) {
            history_matches_a_model(commits);
        }
    }

    fn history_matches_a_model(commits: Vec<Vec<(u64, usize, u8, u8)>>) {
        use std::collections::BTreeSet;

        use golemdb_storage::scan_prefix;

        use crate::{grave_key, is_grave, tables};

        let hasher = Keccak256Hasher;
        let cells = Cells::new(&hasher);
        let db = MemoryStore::new();
        let names = [&b"a"[..], b"ab", b"b", b"\x00raw", b"\xfe", b"\xff\x01"];
        let key = |record: u64, name: usize| CellKey::new(record, CellNameRef::raw(names[name]));
        let mut model: BTreeMap<CellKey, CellValue> = BTreeMap::new();
        let mut snapshots = vec![model.clone()];
        let mut ever = BTreeSet::new();
        let mut root = RootRef::Empty;
        for (commit, writes) in (1u64..).zip(commits) {
            let mut tx = db.begin_write().unwrap();
            cells.validate_root(&tx, root).unwrap();
            let mut changes = Vec::new();
            for (record, name, op, value) in writes {
                let k = key(record, name);
                if op == 0 {
                    model.remove(&k);
                    changes.push(CellChange::Delete { key: k });
                } else {
                    let value = CellValue::from_str(&format!("v{value}"));
                    model.insert(k.clone(), value.clone());
                    changes.push(CellChange::Put { key: k, value });
                }
            }
            root = cells.apply(&mut tx, commit, root, changes).unwrap().root;
            ever.extend(model.keys().cloned());
            let rows: Vec<_> = scan_prefix(&tx, tables::CELL, vec![])
                .unwrap()
                .map(|row| row.unwrap().0)
                .collect();
            let mut want: Vec<_> = model.keys().map(CellKey::encode).collect();
            let graves = ever.iter().filter(|k| !model.contains_key(k));
            want.extend(graves.map(|k| grave_key(&k.encode())));
            assert_eq!(rows, want, "@{commit}");
            assert!(
                rows.iter()
                    .all(|k| is_grave(k) || CellKey::decode(k).is_ok())
            );
            tx.commit().unwrap();
            snapshots.push(model.clone());
        }
        let tx = db.begin_read().unwrap();
        cells.validate_root(&tx, root).unwrap();
        for (target, expected) in snapshots.iter().enumerate() {
            let reader = CellReader::at(&tx, target as u64);
            for record in 0..6 {
                for name in 0..names.len() {
                    let k = key(record, name);
                    assert_eq!(
                        reader.get(&k).unwrap().as_ref(),
                        expected.get(&k),
                        "{k:?} @{target}"
                    );
                }
                let scanned: Vec<_> = reader
                    .scan_record(record)
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                let want: Vec<_> = (expected.iter())
                    .filter(|(k, _)| k.record_id() == record)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                assert_eq!(scanned, want, "scan of record {record} @{target}");
            }
        }
        let head = snapshots.last().unwrap();
        for record in 0..6 {
            let scanned: BTreeMap<_, _> = cells
                .scan_record(&tx, record)
                .unwrap()
                .map(Result::unwrap)
                .collect();
            let want: BTreeMap<_, _> = head
                .iter()
                .filter(|(k, _)| k.record_id() == record)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert_eq!(scanned, want, "head scan of record {record}");
            for name in 0..names.len() {
                let k = key(record, name);
                assert_eq!(cells.get(&tx, &k).unwrap().as_ref(), head.get(&k));
            }
        }
    }

    /// A deleted cell's live row goes and its grave, after every live cell,
    /// keeps the deletion's node, whether its record lives on or is
    /// deleted with it. Written again, a cell continues its chain and its
    /// grave goes, but not at or before the deletion's commit; so do a
    /// deleted record's cells when its `#key` is written again.
    #[test]
    fn deleted_cells_leave_graves() {
        use golemdb_history::HistoryError;
        use golemdb_storage::{ReadTransaction, scan_prefix};

        use crate::{CellError, grave_key, reserved, tables};

        let hasher = Keccak256Hasher;
        let cells = Cells::new(&hasher);
        let db = MemoryStore::new();
        let key = |record: u64, name: &[u8]| CellKey::new(record, CellNameRef::raw(name));
        let put = |record, name, v: &str| CellChange::Put {
            key: key(record, name),
            value: CellValue::from_str(v),
        };
        let delete = |record, name| CellChange::Delete {
            key: key(record, name),
        };
        let mut tx = db.begin_write().unwrap();
        let root = cells
            .apply(
                &mut tx,
                1,
                RootRef::Empty,
                [
                    put(64, b"a", "1"),
                    put(64, b"z", "1"),
                    put(64, reserved::KEY.as_bytes(), "k"),
                    put(65, b"a", "1"),
                    put(65, reserved::KEY.as_bytes(), "k"),
                ],
            )
            .unwrap()
            .root;
        let root = cells
            .apply(
                &mut tx,
                2,
                root,
                [
                    delete(64, b"a"),
                    delete(65, b"a"),
                    delete(65, reserved::KEY.as_bytes()),
                ],
            )
            .unwrap()
            .root;
        tx.commit().unwrap();
        fn rows(tx: &impl ReadTransaction) -> Vec<Vec<u8>> {
            scan_prefix(tx, tables::CELL, vec![])
                .unwrap()
                .map(|row| row.unwrap().0)
                .collect()
        }
        let grave = |record, name| grave_key(&key(record, name).encode());
        assert_eq!(
            rows(&db.begin_read().unwrap()),
            [
                key(64, b"#key").encode(),
                key(64, b"z").encode(),
                grave(64, b"a"),
                grave(65, b"#key"),
                grave(65, b"a"),
            ]
        );
        let tx = db.begin_read().unwrap();
        let scan = |target, record| -> Vec<_> {
            let scan = CellReader::at(&tx, target).scan_record(record).unwrap();
            scan.map(|row| row.unwrap().0).collect()
        };
        assert_eq!(scan(1, 65), [key(65, b"#key"), key(65, b"a")]);
        assert_eq!(
            scan(1, 64),
            [key(64, b"#key"), key(64, b"a"), key(64, b"z")]
        );
        assert!(scan(2, 65).is_empty());
        assert_eq!(scan(2, 64), [key(64, b"#key"), key(64, b"z")]);
        for target in [0, 1, 2] {
            let want = (target == 1).then(|| CellValue::from_str("1"));
            for record in [64, 65] {
                let got = CellReader::at(&tx, target).get(&key(record, b"a")).unwrap();
                assert_eq!(got, want, "{record} @{target}");
            }
        }
        drop(tx);
        for commit in [2, 1] {
            let mut tx = db.begin_write().unwrap();
            assert!(matches!(
                cells.apply(&mut tx, commit, root, [put(64, b"a", "2")]),
                Err(CellError::History(HistoryError::NonIncreasingCommit {
                    previous: 2,
                    ..
                }))
            ));
            tx.abort();
        }
        let mut tx = db.begin_write().unwrap();
        let changes = [
            put(64, b"a", "3"),
            put(65, b"a", "3"),
            put(65, reserved::KEY.as_bytes(), "k"),
        ];
        cells.apply(&mut tx, 3, root, changes).unwrap();
        tx.commit().unwrap();
        assert!(
            rows(&db.begin_read().unwrap())
                .iter()
                .all(|key| !crate::is_grave(key))
        );
        let tx = db.begin_read().unwrap();
        assert_eq!(tx.get(tables::CELL, &grave(64, b"a")).unwrap(), None);
        for record in [64, 65] {
            for (target, want) in [(0, None), (1, Some("1")), (2, None), (3, Some("3"))] {
                let got = CellReader::at(&tx, target).get(&key(record, b"a")).unwrap();
                assert_eq!(got, want.map(CellValue::from_str), "{record} @{target}");
            }
        }
        let scanned: Vec<_> = CellReader::at(&tx, 1)
            .scan_record(64)
            .unwrap()
            .map(|row| row.unwrap().0)
            .collect();
        assert_eq!(scanned, [key(64, b"#key"), key(64, b"a"), key(64, b"z")]);
    }

    /// A second batch changing a cell at the commit of its last change, or a
    /// batch at an earlier commit, is refused: the cell's history keeps the
    /// value before that change.
    #[test]
    fn changes_at_or_before_a_cells_last_change_are_refused() {
        use golemdb_history::HistoryError;

        use crate::CellError;

        let hasher = Keccak256Hasher;
        let cells = Cells::new(&hasher);
        let db = MemoryStore::new();
        let key = CellKey::new(64, CellNameRef::raw(b"a"));
        let put = |v: &str| CellChange::Put {
            key: key.clone(),
            value: CellValue::from_str(v),
        };
        let mut tx = db.begin_write().unwrap();
        let root = cells
            .apply(&mut tx, 5, RootRef::Empty, [put("v1")])
            .unwrap()
            .root;
        let root = cells.apply(&mut tx, 10, root, [put("v2")]).unwrap().root;
        tx.commit().unwrap();
        for commit in [10, 7] {
            let mut tx = db.begin_write().unwrap();
            assert!(matches!(
                cells.apply(&mut tx, commit, root, [put("v3")]),
                Err(CellError::History(HistoryError::NonIncreasingCommit {
                    previous: 10,
                    ..
                }))
            ));
            tx.abort();
        }
        let tx = db.begin_read().unwrap();
        assert_eq!(CellReader::at(&tx, 4).get(&key).unwrap(), None);
        assert_eq!(
            CellReader::at(&tx, 9).get(&key).unwrap(),
            Some(CellValue::from_str("v1"))
        );
        assert_eq!(
            CellReader::at(&tx, 10).get(&key).unwrap(),
            Some(CellValue::from_str("v2"))
        );
    }
}
