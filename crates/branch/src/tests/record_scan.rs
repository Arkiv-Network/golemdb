use crate::{BranchError, CellRead, overlay::CellOverlay};
use golemdb_cells::{CellKey, CellNameRef, CellValue, RECORD_ID_END, tables};
use golemdb_storage::{
    Entry, MemoryStore, ReadCursor, ReadTransaction, Store, Table, WriteTransaction,
};
use proptest::prelude::*;
use std::{cell::Cell, rc::Rc};

fn key(record: u64, n: u16) -> CellKey {
    CellKey::new(record, CellNameRef::raw(format!("a{n:04}").as_bytes()))
}
fn seed(count: u16) -> MemoryStore {
    let store = MemoryStore::new();
    let mut tx = store.begin_write().unwrap();
    for n in 0..count {
        tx.put(
            tables::CELL,
            &key(64, n).encode(),
            &golemdb_cells::row::created(CellValue::from_u32(n.into()).encoded_bytes(), 1),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    store
}

proptest! {
    #[test]
    fn bounded_scans_match_the_existing_merge_through_edits_and_undo(
        actions in prop::collection::vec((0u8..6, 0u16..16), 1..150)
    ) {
        let store = seed(8);
        let tx = store.begin_read().unwrap();
        let mut overlay = CellOverlay::new();
        for (action, n) in actions {
            match action {
                0 => overlay.write(&tx, |w| {
                    w.put(key(64, n), CellValue::from_u32(1000));
                    Ok::<_, BranchError>(())
                }).unwrap(),
                1 => overlay.write(&tx, |w| {
                    let location = w.as_read().locate_cell(&key(64, n))?;
                    w.delete_at(location);
                    Ok::<_, BranchError>(())
                }).unwrap(),
                2 => overlay.checkpoint(),
                3 => { let _ = overlay.rollback(); },
                4 => {
                    let result = overlay.write(&tx, |w| {
                        let location = w.as_read().locate_cell(&key(64, n))?;
                        w.delete_at(location);
                        w.put(key(64, (n+1)%16), CellValue::from_u32(999));
                        Err::<(), _>(BranchError::Sealed)
                    });
                    prop_assert!(result.is_err());
                },
                _ => overlay.write(&tx, |w| {
                    // Splitting and then rejoining an origin-hidden interval.
                    w.put(key(64, n), CellValue::from_u32(5));
                    let location = w.as_read().locate_cell(&key(64, n))?;
                    w.delete_at(location);
                    Ok::<_, BranchError>(())
                }).unwrap(),
            }
            let reader = CellRead::new(&overlay, &tx);
            let expected = reader.scan_prefix(&64u64.to_be_bytes()).unwrap().collect::<crate::Result<Vec<_>>>().unwrap();
            let actual = reader.scan_user_cells(64).unwrap().collect::<crate::Result<Vec<_>>>().unwrap();
            prop_assert_eq!(actual, expected);
        }
    }
}

struct CountRead<R> {
    inner: R,
    steps: Rc<Cell<usize>>,
}
struct CountCursor<C> {
    inner: C,
    steps: Rc<Cell<usize>>,
}
impl<R: ReadTransaction> ReadTransaction for CountRead<R> {
    type Cursor<'a>
        = CountCursor<R::Cursor<'a>>
    where
        Self: 'a;
    fn get(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Option<Vec<u8>>> {
        self.inner.get(table, key)
    }
    fn cursor(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Self::Cursor<'_>> {
        Ok(CountCursor {
            inner: self.inner.cursor(table, key)?,
            steps: self.steps.clone(),
        })
    }

    fn with_value<Output>(
        &self,
        table: golemdb_storage::Table,
        key: &[u8],
        inspect: impl FnOnce(Option<&[u8]>) -> Output,
    ) -> golemdb_storage::Result<Output> {
        self.inner.with_value(table, key, inspect)
    }
}
impl<C: ReadCursor> ReadCursor for CountCursor<C> {
    fn next(&mut self) -> golemdb_storage::Result<Option<Entry>> {
        self.steps.set(self.steps.get() + 1);
        self.inner.next()
    }
    fn prev(&mut self) -> golemdb_storage::Result<Option<Entry>> {
        self.steps.set(self.steps.get() + 1);
        self.inner.prev()
    }

    fn with_next<Output>(
        &mut self,
        inspect: impl FnOnce(Option<(&[u8], &[u8])>) -> Output,
    ) -> golemdb_storage::Result<Output> {
        self.steps.set(self.steps.get() + 1);
        self.inner.with_next(inspect)
    }
}

#[test]
fn long_origin_and_overlay_tombstone_runs_take_bounded_scan_work() {
    let store = seed(128);
    let steps = Rc::new(Cell::new(0));
    let tx = CountRead {
        inner: store.begin_read().unwrap(),
        steps: steps.clone(),
    };
    let mut overlay = CellOverlay::new();
    overlay
        .write(&tx, |w| {
            // Leave only the last origin cell alive; add many origin-absent deletes.
            for n in (0..127).chain(128..1024) {
                let location = w.as_read().locate_cell(&key(64, n))?;
                w.delete_at(location);
            }
            Ok::<_, BranchError>(())
        })
        .unwrap();
    let reader = CellRead::new(&overlay, &tx);
    steps.set(0);
    let mut scan = reader.scan_user_cells(64).unwrap();
    assert_eq!(steps.get(), 0);
    assert_eq!(scan.next().unwrap().unwrap().0, key(64, 127));
    assert!(steps.get() <= 2, "{} origin rows", steps.get());
    steps.set(0);
    assert!(scan.next().is_none());
    assert!(steps.get() <= 1);
    assert!(scan.next().is_none());
}

#[test]
fn raw_tombstones_are_not_silently_scanned_by_the_bounded_interface() {
    let store = seed(2);
    let tx = store.begin_read().unwrap();
    let mut overlay = CellOverlay::new();
    overlay
        .write(&tx, |w| {
            w.delete(key(64, 0));
            Ok::<_, BranchError>(())
        })
        .unwrap();
    assert!(matches!(
        CellRead::new(&overlay, &tx).scan_user_cells(64),
        Err(BranchError::InvalidScanState(_))
    ));
    overlay.rollback().unwrap();
    assert_eq!(
        CellRead::new(&overlay, &tx)
            .scan_user_cells(64)
            .unwrap()
            .count(),
        2
    );
}

#[test]
fn scan_stays_in_its_record_and_handles_the_last_record_id() {
    let store = seed(2);
    let mut tx = store.begin_write().unwrap();
    for id in [63, 65, RECORD_ID_END - 1] {
        tx.put(
            tables::CELL,
            &key(id, 0).encode(),
            &golemdb_cells::row::created(CellValue::from_u32(7).encoded_bytes(), 1),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    let tx = store.begin_read().unwrap();
    let mut overlay = CellOverlay::new();
    overlay
        .write(&tx, |w| {
            w.put(key(65, 1), CellValue::from_u32(8));
            let location = w.as_read().locate_cell(&key(RECORD_ID_END - 1, 0))?;
            w.delete_at(location);
            Ok::<_, BranchError>(())
        })
        .unwrap();
    let reader = CellRead::new(&overlay, &tx);
    assert_eq!(reader.scan_user_cells(64).unwrap().count(), 2);
    assert_eq!(reader.scan_user_cells(65).unwrap().count(), 2);
    assert_eq!(
        reader.scan_user_cells(RECORD_ID_END - 1).unwrap().count(),
        0
    );
}

/// Record 64 holding cells 1, 3 and 5, committed through `Cells`; with
/// `deleted`, cells 0, 2, 4 and 6 were also created and then deleted.
fn committed(deleted: bool) -> MemoryStore {
    use golemdb_cells::{CellChange, Cells};
    let store = MemoryStore::new();
    let hasher = golemdb_merkle::Keccak256Hasher;
    let cells = Cells::new(&hasher);
    let put = |n: u16| CellChange::Put {
        key: key(64, n),
        value: CellValue::from_u32(n.into()),
    };
    let mut tx = store.begin_write().unwrap();
    let live = [1, 3, 5].map(put);
    let root = match deleted {
        false => {
            cells
                .apply(&mut tx, 1, golemdb_merkle::RootRef::Empty, live)
                .unwrap()
                .root
        }
        true => {
            let all = (0..7).map(put);
            let root = cells
                .apply(&mut tx, 1, golemdb_merkle::RootRef::Empty, all)
                .unwrap()
                .root;
            let deletes = [0, 2, 4, 6].map(|n| CellChange::Delete { key: key(64, n) });
            cells.apply(&mut tx, 2, root, deletes).unwrap().root
        }
    };
    cells.validate_root(&tx, root).unwrap();
    tx.commit().unwrap();
    store
}

/// Committed deletions change no merged view and no visit attempt: a store
/// whose record has graves and one that never did give the same rows,
/// locations and `before_next` calls, with overlay writes on and around the
/// deleted cells.
#[test]
fn committed_deletions_are_invisible_to_merged_reads_and_visit_attempts() {
    let view = |store: MemoryStore| {
        let tx = store.begin_read().unwrap();
        let mut overlay = CellOverlay::new();
        overlay
            .write(&tx, |w| {
                w.put(key(64, 2), CellValue::from_u32(20));
                w.put(key(64, 7), CellValue::from_u32(70));
                let location = w.as_read().locate_cell(&key(64, 3))?;
                w.delete_at(location);
                let location = w.as_read().locate_cell(&key(64, 4))?;
                w.delete_at(location);
                Ok::<_, BranchError>(())
            })
            .unwrap();
        let reader = CellRead::new(&overlay, &tx);
        let mut visited = Vec::new();
        let mut attempts = 0;
        reader
            .visit_record(
                64,
                &mut attempts,
                |attempts| {
                    *attempts += 1;
                    Ok::<_, BranchError>(())
                },
                |_, key, value| {
                    visited.push((key.clone(), value.to_vec()));
                    Ok(())
                },
            )
            .unwrap();
        let scanned: Vec<_> = reader
            .scan_user_cells(64)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let prefixed: Vec<_> = reader
            .scan_prefix(&64u64.to_be_bytes())
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let got: Vec<_> = (0..8).map(|n| reader.get(&key(64, n)).unwrap()).collect();
        (visited, attempts, scanned, prefixed, got)
    };
    let fresh = view(committed(false));
    assert_eq!(fresh.0.len(), 4);
    assert_eq!(view(committed(true)), fresh);
}
