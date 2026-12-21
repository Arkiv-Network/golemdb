use crate::support::mdbx as fixture;

use std::{cell::RefCell, collections::BTreeMap};

use golemdb_cells::CellType;
use golemdb_index::{ContainerId, Index, IndexError, IndexTerm, PostingChange, tables};
use golemdb_merkle::{Keccak256Hasher, RootRef};
use golemdb_storage::{
    ReadTransaction, Result, StorageError, Store, Table, WriteTransaction, scan_prefix,
};

const HASH: Keccak256Hasher = Keccak256Hasher;
fn term(value: u8) -> IndexTerm {
    IndexTerm::new("tag", CellType::Str, &[b'a' + value]).unwrap()
}
fn add(term: IndexTerm, id: u64) -> PostingChange {
    PostingChange::Add {
        term,
        record_id: id,
    }
}

#[derive(Default)]
struct Counts {
    hits: BTreeMap<Table, usize>,
    writes: BTreeMap<Table, usize>,
    /// `Log` writes by row kind, the byte after the commit.
    log_writes: BTreeMap<u8, usize>,
}
struct Observed<T> {
    tx: T,
    counts: RefCell<Counts>,
    fail_table: Option<Table>,
}
impl<T> Observed<T> {
    fn new(tx: T) -> Self {
        Self {
            tx,
            counts: RefCell::default(),
            fail_table: None,
        }
    }
    fn writing(&self, table: Table, key: &[u8]) -> Result<()> {
        let mut counts = self.counts.borrow_mut();
        *counts.writes.entry(table).or_default() += 1;
        if table == tables::LOG {
            let kind = golemdb_storage::split_log_key(key).unwrap().1;
            *counts.log_writes.entry(kind).or_default() += 1;
        }
        drop(counts);
        if self.fail_table == Some(table) {
            return Err(StorageError::Backend(
                std::io::Error::other("injected write failure").into(),
            ));
        }
        Ok(())
    }
    fn reset(&self) {
        *self.counts.borrow_mut() = Counts::default();
    }
}
impl<T: ReadTransaction> ReadTransaction for Observed<T> {
    type Cursor<'a>
        = T::Cursor<'a>
    where
        Self: 'a;
    fn get(&self, t: Table, k: &[u8]) -> Result<Option<Vec<u8>>> {
        let result = self.tx.get(t, k)?;
        if result.is_some() {
            *self.counts.borrow_mut().hits.entry(t).or_default() += 1;
        }
        Ok(result)
    }
    fn cursor(&self, t: Table, k: &[u8]) -> Result<Self::Cursor<'_>> {
        self.tx.cursor(t, k)
    }

    fn with_value<Output>(
        &self,
        table: golemdb_storage::Table,
        key: &[u8],
        inspect: impl FnOnce(Option<&[u8]>) -> Output,
    ) -> golemdb_storage::Result<Output> {
        self.tx.with_value(table, key, |row| {
            if row.is_some() {
                *self.counts.borrow_mut().hits.entry(table).or_default() += 1;
            }
            inspect(row)
        })
    }
}
impl<T: WriteTransaction> WriteTransaction for Observed<T> {
    fn put(&mut self, t: Table, k: &[u8], v: &[u8]) -> Result<()> {
        self.writing(t, k)?;
        self.tx.put(t, k, v)
    }
    fn insert(&mut self, t: Table, k: &[u8], v: &[u8]) -> Result<()> {
        self.writing(t, k)?;
        self.tx.insert(t, k, v)
    }
    fn delete(&mut self, t: Table, k: &[u8]) -> Result<bool> {
        self.writing(t, k)?;
        self.tx.delete(t, k)
    }
    fn commit(self) -> Result<()> {
        self.tx.commit()
    }
    fn abort(self) {
        self.tx.abort()
    }
}

#[test]
fn one_container_update_does_not_rebuild_256_container_postings() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let mut tx = Observed::new(db.begin_write().unwrap());
    let update = index
        .apply(
            &mut tx,
            0,
            RootRef::Empty,
            (0u64..256).flat_map(|hi| {
                let id = ContainerId::new(hi).unwrap().record_id(0);
                [add(term(0), id), add(term(1), id)]
            }),
        )
        .unwrap();
    tx.reset();
    let update = index
        .apply(
            &mut tx,
            1,
            update.root,
            [add(term(0), 1), add(term(0), 2), add(term(0), 1)],
        )
        .unwrap();
    assert_eq!(tx.counts.borrow().hits.get(&tables::INDEX), Some(&1));
    assert_eq!(update.changed_containers.len(), 1);
    assert_eq!(
        update.changed_containers[0].key.container_id,
        ContainerId::new(0).unwrap()
    );
    // One container row rewritten in place, the trie branches above it, and
    // the container's one change row.
    let counts = tx.counts.borrow();
    assert_eq!(counts.writes.get(&tables::INDEX), Some(&1));
    assert!(counts.log_writes[&tables::kind::INDEX_TRIE] >= 1);
    assert_eq!(counts.log_writes.get(&tables::kind::INDEX_CHANGE), Some(&1));
    assert_eq!(counts.log_writes.len(), 2);
    assert_eq!(counts.writes.len(), 2);
    drop(counts);
    tx.reset();
    let noop = index
        .apply(&mut tx, 2, update.root, [add(term(0), 1), add(term(0), 2)])
        .unwrap();
    assert!(noop.changed_terms.is_empty());
    assert!(noop.changed_containers.is_empty());
    assert!(tx.counts.borrow().writes.is_empty());
    tx.reset();
    let bitmap = index.bitmap(&tx, &term(0)).unwrap().unwrap();
    assert!(bitmap.treemap().contains(2));
    // The term's containers by one cursor scan, without point reads.
    assert_eq!(tx.counts.borrow().hits.get(&tables::INDEX), None);
    assert_eq!(bitmap.treemap().len(), 258);
    assert!(tx.counts.borrow().writes.is_empty());
}

#[test]
fn reopened_singleton_loads_and_finalizes_its_container_once() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let mut tx = Observed::new(db.begin_write().unwrap());
    let root = index
        .apply(&mut tx, 0, RootRef::Empty, [add(term(0), 1)])
        .unwrap()
        .root;
    tx.reset();
    index
        .apply(&mut tx, 1, root, [add(term(0), 2), add(term(0), 3)])
        .unwrap();
    assert_eq!(tx.counts.borrow().hits.get(&tables::INDEX), Some(&1));
    assert_eq!(tx.counts.borrow().writes.get(&tables::INDEX), Some(&1));
}

#[test]
fn failure_in_the_last_write_is_rolled_back_with_flat_state() {
    let (_dir, db) = fixture::db();
    let index = Index::new(&HASH);
    let mut tx = db.begin_write().unwrap();
    let root = index
        .apply(
            &mut tx,
            0,
            RootRef::Empty,
            [add(term(0), 1), add(term(1), 1)],
        )
        .unwrap()
        .root;
    tx.commit().unwrap();
    let snapshot = db.begin_read().unwrap();
    let all_tables = [tables::INDEX, tables::INDEX_TRIE.table()];
    let before = all_tables.map(|table| {
        scan_prefix(&snapshot, table, vec![])
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap()
    });
    let mut tx = Observed::new(db.begin_write().unwrap());
    // The index trie is written last, after the container rows.
    tx.fail_table = Some(tables::INDEX_TRIE.table());
    assert!(matches!(
        index.apply(&mut tx, 0, root, [add(term(0), 65536)]),
        Err(IndexError::Merkle(golemdb_merkle::MerkleError::Storage(_)))
    ));
    assert_eq!(tx.counts.borrow().writes.get(&tables::INDEX), Some(&1));
    assert_eq!(
        tx.counts.borrow().writes.get(&tables::INDEX_TRIE.table()),
        Some(&1)
    );
    tx.abort();
    let latest = db.begin_read().unwrap();
    for (table, old) in all_tables.into_iter().zip(before) {
        assert_eq!(
            scan_prefix(&latest, table, vec![])
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap(),
            old
        );
    }
    index.validate_root(&latest, root).unwrap();
    let bitmap = index.bitmap(&latest, &term(0)).unwrap().unwrap();
    assert!(!bitmap.treemap().contains(65536));
    assert!(bitmap.treemap().contains(1));
}
