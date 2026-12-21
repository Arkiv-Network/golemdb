//! History for individual `(term, container_id)` rows.
//!
//! Each `Index` row stamps its container's last change (see `row` and
//! [`golemdb_history::Chains`]); a walk back starts from that change's `Log`
//! row. Each change but a creation has one `Log` row, keyed by commit first,
//! holding its links and pre-image. A deleted container's live row goes and
//! the deletion's node moves to its grave, after every live row of `Index`
//! (see [`crate::tables::INDEX`]), so one chain spans all of the container's
//! lives; an empty pre-image is a change from absent.
//!
//! ```
//! use golemdb_cells::CellType;
//! use golemdb_index::{ContainerId, Index, IndexKey, IndexReader, IndexTerm, PostingChange};
//! use golemdb_merkle::{Keccak256Hasher, RootRef};
//! use golemdb_storage::{MemoryStore, Store, WriteTransaction};
//!
//! let db = MemoryStore::new();
//! let key = IndexKey {
//!     term: IndexTerm::new("color", CellType::Str, b"blue")?,
//!     container_id: ContainerId::split(42).0,
//! };
//! let mut tx = db.begin_write()?;
//! Index::new(&Keccak256Hasher).apply(&mut tx, 1, RootRef::Empty, [
//!     PostingChange::Add { term: key.term.clone(), record_id: 42 },
//! ])?;
//! tx.commit()?;
//! let tx = db.begin_read()?;
//! assert!(IndexReader::at(&tx, 0).container(&key)?.is_none());
//! assert_eq!(IndexReader::at(&tx, 1).container(&key)?.unwrap().iter().collect::<Vec<_>>(), [42]);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::ops::ControlFlow;

use golemdb_history::{HistoryError, Last, Node, ReadOperation};
use golemdb_storage::ReadTransaction;

use crate::{IndexError, Result, key, row, tables};

/// The deletion node in the grave of the container `key`, if it has one.
pub(crate) fn grave(tx: &impl ReadTransaction, key: &[u8]) -> Result<Option<Node>> {
    tx.with_value(tables::INDEX, &key::grave_key(key), |row| {
        row.map(row::grave_node)
    })?
    .transpose()
}

/// Borrow selected raw bytes; parsing/charging belongs to the caller. A live
/// row or a selected change row is inspected in place, without a copy.
/// `before` authorizes the live row's lookup, the grave's when the live row
/// is absent, and each change row the walk reads. The owner must validate
/// target/head and retention coverage first.
pub(crate) fn with_encoded_container<C, T, E>(
    tx: &impl ReadTransaction,
    key: &[u8],
    target: u64,
    context: &mut C,
    mut before: impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
    inspect: impl FnOnce(&mut C, Option<&[u8]>) -> std::result::Result<T, E>,
) -> std::result::Result<T, E>
where
    E: From<IndexError> + From<HistoryError>,
{
    let mut inspect = Some(inspect);
    before(context, ReadOperation::Lookup(tables::INDEX))?;
    let read = tx
        .with_value(tables::INDEX, key, |stored| -> std::result::Result<_, E> {
            let Some(stored) = stored else {
                return Ok(ControlFlow::Continue(None));
            };
            let (value, stamp) = row::split(stored)?;
            Ok(match inspect.take_if(|_| stamp.commit <= target) {
                Some(inspect) => ControlFlow::Break(inspect(context, Some(value))?),
                None => ControlFlow::Continue(Some(Last::Stamp(stamp))),
            })
        })
        .map_err(IndexError::from)??;
    let last = match read {
        ControlFlow::Break(value) => return Ok(value),
        ControlFlow::Continue(Some(last)) => Some(last),
        ControlFlow::Continue(None) => {
            before(context, ReadOperation::Lookup(tables::INDEX))?;
            grave(tx, key)?.map(Last::Grave)
        }
    };
    let inspect = inspect.expect("not yet inspected");
    tables::INDEX_CHAINS.resolve(tx, key, last, target, (context, before), inspect)
}

/// Resolve the container `key` at `target` from its last change, and
/// `inspect` its bytes then (`None`: absent). A live row changed at or before
/// `target` is read in place, after a lookup `before` authorizes; otherwise
/// the walk along the container's chain reads the change rows `before`
/// authorizes.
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
    E: From<IndexError> + From<HistoryError>,
{
    if last.is_live_at(target) {
        before(context, ReadOperation::Lookup(tables::INDEX))?;
        return tx
            .with_value(tables::INDEX, key, |row| {
                inspect(context, row.map(row::value).transpose()?)
            })
            .map_err(IndexError::from)?;
    }
    tables::INDEX_CHAINS.resolve(tx, key, Some(last), target, (context, before), inspect)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use golemdb_cells::CellType;
    use golemdb_merkle::{Keccak256Hasher, RootRef};
    use golemdb_storage::{MemoryStore, ReadTransaction, Store, WriteTransaction};
    use proptest::prelude::*;

    use crate::{Index, IndexKey, IndexReader, IndexTerm, PostingChange, TermRange};

    /// A term's containers and records, as a container scan reads them.
    fn containers<R: ReadTransaction>(reader: &IndexReader<'_, R>, term: &IndexTerm) -> (u64, u64) {
        let scan = reader.containers_for_term(term).unwrap();
        scan.fold((0, 0), |(n, r), row| {
            (n + 1, r + row.unwrap().1.iter().count() as u64)
        })
    }

    /// One commit's random postings: a term, a container, an offset in it,
    /// and whether to remove the posting rather than add it.
    type Postings = Vec<(usize, u64, u64, bool)>;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        /// Random postings over many commits: every container and range at
        /// every commit matches a model, through deletions and re-creations.
        #[test]
        fn container_history_matches_a_model_at_every_commit(
            commits in prop::collection::vec(
                prop::collection::vec((0usize..3, 0u64..3, 0u64..6_000, prop::bool::weighted(0.25)), 0..400),
                1..120,
            )
        ) {
            history_matches_a_model(commits);
        }
    }

    fn history_matches_a_model(commits: Vec<Postings>) {
        let hasher = Keccak256Hasher;
        let index = Index::new(&hasher);
        let db = MemoryStore::new();
        let terms: Vec<_> = (0..3u8)
            .map(|t| IndexTerm::new("t", CellType::Str, &[b'a' + t]).unwrap())
            .collect();
        let mut model: BTreeMap<(usize, u64), BTreeSet<u64>> = BTreeMap::new();
        let mut snapshots = vec![model.clone()];
        let mut root = RootRef::Empty;
        for (commit, postings) in (1u64..).zip(commits) {
            let mut tx = db.begin_write().unwrap();
            index.validate_root(&tx, root).unwrap();
            let mut changes = Vec::new();
            // Term 2 empties out entirely now and then, then fills again.
            let wipe = commit % 17 == 0;
            for ((t, _), set) in model.iter_mut().filter(|((t, _), _)| wipe && *t == 2) {
                for id in std::mem::take(set) {
                    changes.push(PostingChange::Remove {
                        term: terms[*t].clone(),
                        record_id: id,
                    });
                }
            }
            for (t, container, offset, remove) in postings {
                let id = container * 65_536 + offset % if t == 0 { 6_000 } else { 300 };
                if wipe && t == 2 {
                    continue;
                }
                let set = model.entry((t, id >> 16)).or_default();
                if remove && set.remove(&id) {
                    changes.push(PostingChange::Remove {
                        term: terms[t].clone(),
                        record_id: id,
                    });
                } else if set.insert(id) {
                    changes.push(PostingChange::Add {
                        term: terms[t].clone(),
                        record_id: id,
                    });
                }
            }
            model.retain(|_, set| !set.is_empty());
            root = index.apply(&mut tx, commit, root, changes).unwrap().root;
            tx.commit().unwrap();
            snapshots.push(model.clone());
        }
        let tx = db.begin_read().unwrap();
        index.validate_root(&tx, root).unwrap();
        for (target, expected) in snapshots.iter().enumerate() {
            for (t, term) in terms.iter().enumerate() {
                for c in 0..3u64 {
                    let key = IndexKey {
                        term: term.clone(),
                        container_id: crate::ContainerId::split(c << 16).0,
                    };
                    let got = IndexReader::at(&tx, target as u64)
                        .container(&key)
                        .unwrap()
                        .map(|container| container.iter().collect::<BTreeSet<_>>());
                    assert_eq!(got.as_ref(), expected.get(&(t, c)), "t{t} c{c} @{target}");
                }
                let want = expected
                    .iter()
                    .filter(|((tt, _), _)| *tt == t)
                    .fold((0, 0), |(n, r), (_, set)| (n + 1, r + set.len() as u64));
                assert_eq!(
                    containers(&IndexReader::at(&tx, target as u64), term),
                    want,
                    "range t{t} @{target}"
                );
            }
        }
        let head = snapshots.last().unwrap();
        for (t, term) in terms.iter().enumerate() {
            let want: BTreeSet<u64> = head
                .iter()
                .filter(|((tt, _), _)| *tt == t)
                .flat_map(|(_, set)| set.iter().copied())
                .collect();
            let got: BTreeSet<u64> = index
                .postings(&tx, term)
                .unwrap()
                .treemap()
                .iter()
                .collect();
            assert_eq!(got, want, "head postings t{t}");
            assert_eq!(crate::term_exists(&tx, term).unwrap(), !want.is_empty());
            let key = IndexKey {
                term: term.clone(),
                container_id: crate::ContainerId::split(0).0,
            };
            assert_eq!(
                IndexReader::new(&tx)
                    .container(&key)
                    .unwrap()
                    .map(|c| c.iter().collect::<BTreeSet<_>>())
                    .as_ref(),
                head.get(&(t, 0))
            );
            let want = head
                .iter()
                .filter(|((tt, _), _)| *tt == t)
                .fold((0, 0), |(n, r), (_, set)| (n + 1, r + set.len() as u64));
            assert_eq!(
                containers(&IndexReader::new(&tx), term),
                want,
                "head range t{t}"
            );
        }
        let scanned: Vec<_> = index
            .terms(&tx, TermRange::all())
            .unwrap()
            .map(|row| row.unwrap().0)
            .collect();
        let live: BTreeSet<_> = head.keys().map(|(t, _)| *t).collect();
        assert_eq!(
            scanned,
            live.iter().map(|t| terms[*t].clone()).collect::<Vec<_>>()
        );
    }

    /// A container deleted by one batch at a commit cannot be created again
    /// by a second batch at that commit, nor at an earlier one: its grave
    /// keeps the deletion's place in order. A later commit may.
    #[test]
    fn re_creation_at_or_before_a_deletion_is_refused() {
        use golemdb_history::HistoryError;

        use crate::IndexError;

        let hasher = Keccak256Hasher;
        let index = Index::new(&hasher);
        let db = MemoryStore::new();
        let term = IndexTerm::new("t", CellType::Str, b"a").unwrap();
        let add = || PostingChange::Add {
            term: term.clone(),
            record_id: 1,
        };
        let mut tx = db.begin_write().unwrap();
        let root = index
            .apply(&mut tx, 5, RootRef::Empty, [add()])
            .unwrap()
            .root;
        let remove = PostingChange::Remove {
            term: term.clone(),
            record_id: 1,
        };
        let root = index.apply(&mut tx, 10, root, [remove]).unwrap().root;
        tx.commit().unwrap();
        for commit in [10, 7] {
            let mut tx = db.begin_write().unwrap();
            assert!(matches!(
                index.apply(&mut tx, commit, root, [add()]),
                Err(IndexError::History(HistoryError::NonIncreasingCommit {
                    previous: 10,
                    ..
                }))
            ));
            tx.abort();
        }
        let mut tx = db.begin_write().unwrap();
        index.apply(&mut tx, 11, root, [add()]).unwrap();
    }

    /// A row stamps its last change, whose `Log` row holds the links; a
    /// change after a last change pruned below the floor still reads right
    /// at and after the floor.
    #[test]
    fn stamps_name_the_last_change_and_survive_its_pruning() {
        use golemdb_history::{Link, parse_change};
        use golemdb_storage::log_key;

        use crate::{row, tables};

        let hasher = Keccak256Hasher;
        // The history floor the pruning below reaches.
        let index = Index::new(&hasher).with_history_floor(5);
        let db = MemoryStore::new();
        let term = IndexTerm::new("t", CellType::Str, b"a").unwrap();
        let key = IndexKey {
            term: term.clone(),
            container_id: crate::ContainerId::split(0).0,
        };
        let mut root = RootRef::Empty;
        let mut apply = |commit: u64, id: u64| {
            let mut tx = db.begin_write().unwrap();
            let change = PostingChange::Add {
                term: term.clone(),
                record_id: id,
            };
            root = index.apply(&mut tx, commit, root, [change]).unwrap().root;
            tx.commit().unwrap();
        };
        let stamp = |db: &MemoryStore| {
            let stored = db
                .begin_read()
                .unwrap()
                .get(tables::INDEX, &key.encode())
                .unwrap()
                .unwrap();
            row::split(&stored).unwrap().1
        };
        apply(1, 1);
        assert_eq!(
            stamp(&db),
            Link {
                commit: 1,
                created: true
            }
        );
        apply(2, 2);
        assert_eq!(
            stamp(&db),
            Link {
                commit: 2,
                created: false
            }
        );
        // Pruning to floor 5 drops the change rows of commits 1 to 4.
        let mut tx = db.begin_write().unwrap();
        assert!(
            tx.delete(
                tables::LOG,
                &log_key(2, tables::kind::INDEX_CHANGE, &key.encode())
            )
            .unwrap()
        );
        tx.commit().unwrap();
        apply(6, 6);
        apply(7, 7);
        let tx = db.begin_read().unwrap();
        let log = tx
            .get(
                tables::LOG,
                &log_key(6, tables::kind::INDEX_CHANGE, &key.encode()),
            )
            .unwrap()
            .unwrap();
        let (node, _) = parse_change(6, &log).unwrap();
        assert_eq!(
            node.prev,
            Some(Link {
                commit: 2,
                created: false
            })
        );
        let at = |target: u64| {
            let container = IndexReader::at(&tx, target)
                .container(&key)
                .unwrap()
                .unwrap();
            container.iter().collect::<Vec<_>>()
        };
        assert_eq!(at(5), [1, 2]);
        assert_eq!(at(6), [1, 2, 6]);
        assert_eq!(at(7), [1, 2, 6, 7]);
    }

    /// A change after a last change whose `Log` row is missing from the
    /// history floor on is refused: below the floor the row was pruned, from
    /// it on the chain is corrupt.
    #[test]
    fn a_missing_change_row_from_the_floor_on_is_refused() {
        use golemdb_history::HistoryError;
        use golemdb_storage::log_key;

        use crate::{IndexError, tables};

        let hasher = Keccak256Hasher;
        let db = MemoryStore::new();
        let term = IndexTerm::new("t", CellType::Str, b"a").unwrap();
        let add = |record_id| PostingChange::Add {
            term: term.clone(),
            record_id,
        };
        let mut tx = db.begin_write().unwrap();
        let mut root = RootRef::Empty;
        for commit in [1, 2] {
            let update = Index::new(&hasher).apply(&mut tx, commit, root, [add(commit)]);
            root = update.unwrap().root;
        }
        let key = IndexKey {
            term: term.clone(),
            container_id: crate::ContainerId::split(0).0,
        };
        let change = log_key(2, tables::kind::INDEX_CHANGE, &key.encode());
        assert!(tx.delete(tables::LOG, &change).unwrap());
        tx.commit().unwrap();
        for floor in [0, 2] {
            let mut tx = db.begin_write().unwrap();
            let index = Index::new(&hasher).with_history_floor(floor);
            assert!(matches!(
                index.apply(&mut tx, 3, root, [add(3)]),
                Err(IndexError::History(HistoryError::MissingChange {
                    commit: 2,
                    ..
                }))
            ));
            tx.abort();
        }
        let mut tx = db.begin_write().unwrap();
        let index = Index::new(&hasher).with_history_floor(3);
        index.apply(&mut tx, 3, root, [add(3)]).unwrap();
    }

    /// A change after a last change before the history floor does not read
    /// that change's row: kept, pruned or unreadable, the change row it
    /// writes and the container's row come out the same. From the floor on,
    /// the row is read.
    #[test]
    fn a_last_change_below_the_floor_is_not_read() {
        use golemdb_history::HistoryError;
        use golemdb_storage::log_key;

        use crate::{IndexError, tables};

        let hasher = Keccak256Hasher;
        let db = MemoryStore::new();
        let term = IndexTerm::new("t", CellType::Str, b"a").unwrap();
        let add = |record_id| PostingChange::Add {
            term: term.clone(),
            record_id,
        };
        let mut tx = db.begin_write().unwrap();
        let mut root = RootRef::Empty;
        for commit in [1, 2] {
            let update = Index::new(&hasher).apply(&mut tx, commit, root, [add(commit)]);
            root = update.unwrap().root;
        }
        tx.commit().unwrap();
        let key = IndexKey {
            term: term.clone(),
            container_id: crate::ContainerId::split(0).0,
        }
        .encode();
        let last = log_key(2, tables::kind::INDEX_CHANGE, &key);
        let written = [None, Some(None), Some(Some(&[0xff][..]))].map(|row| {
            let mut tx = db.begin_write().unwrap();
            match row {
                Some(Some(bytes)) => tx.put(tables::LOG, &last, bytes).unwrap(),
                Some(None) => assert!(tx.delete(tables::LOG, &last).unwrap()),
                None => {}
            }
            let index = Index::new(&hasher).with_history_floor(5);
            index.apply(&mut tx, 6, root, [add(6)]).unwrap();
            let change = log_key(6, tables::kind::INDEX_CHANGE, &key);
            let written = (
                tx.get(tables::LOG, &change).unwrap(),
                tx.get(tables::INDEX, &key).unwrap(),
            );
            tx.abort();
            written
        });
        assert!(written[0].0.is_some());
        assert!(written.iter().all(|w| *w == written[0]));
        let mut tx = db.begin_write().unwrap();
        tx.put(tables::LOG, &last, &[0xff]).unwrap();
        let index = Index::new(&hasher).with_history_floor(2);
        assert!(matches!(
            index.apply(&mut tx, 6, root, [add(6)]),
            Err(IndexError::History(HistoryError::InvalidChain { .. }))
        ));
    }
}
