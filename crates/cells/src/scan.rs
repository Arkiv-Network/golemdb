//! Enumeration over one record's live cells and, at a historical target, its
//! graves; and over the live cells under a key prefix.

use std::iter::FusedIterator;

use golemdb_history::{HistoryError, Last, ReadOperation};
use golemdb_storage::{Entry, ReadCursor, ReadTransaction, Scan, scan_prefix};

use crate::{
    CellError, CellKey, CellNameRef, CellValue, CellValueRef, Result, grave_key, history, is_grave,
    key::live_key, row, tables,
};

/// Lazy cell enumeration in name-byte order, bound to one storage snapshot.
/// Construction opens cursors without fetching rows. Live scans read the
/// record's live cells; historical scans merge them with the record's graves,
/// read by a second cursor, and skip cells absent at T.
/// Storage, codec or callback errors terminate the scan; subsequent calls do no
/// work. A missing record produces an empty iterator.
///
/// Historical work is proportional to candidate keys, the change rows their
/// walks read and selected values, not just emitted cells. A single `next`
/// can skip many absent candidates. Lookahead retains at most one live and
/// one grave key, each with its last change's node; live payloads are not
/// copied by lookahead. Use [`Self::next_with`] to control individual
/// operations and inspect borrowed payloads before copying them.
pub struct CellScan<'tx, R: ReadTransaction> {
    tx: &'tx R,
    /// The record's live keys' prefix: its record ID.
    record: [u8; 8],
    live: R::Cursor<'tx>,
    /// At a historical target, the merge with the record's graves.
    history: Option<Merge<R::Cursor<'tx>>>,
    done: bool,
}

/// A historical scan's lookahead: the record's live cells merged with its
/// graves in key order, a cursor for each side; each side is read only as far
/// as the merge needs.
struct Merge<Cursor> {
    target: u64,
    live: Ahead,
    graves: Cursor,
    /// The record's graves' prefix: [`grave_key`] of its record ID.
    graves_prefix: Vec<u8>,
    grave: Ahead,
}

/// One side's next row in a merge.
enum Ahead {
    /// Not read yet: the side's cursor is at it.
    Unread,
    /// Read, and not walked yet: its cell's storage key and last change.
    Row(Vec<u8>, Box<Last>),
    /// None is left.
    End,
}

impl<'tx, R: ReadTransaction> CellScan<'tx, R> {
    pub(crate) fn new(
        tx: &'tx R,
        record: u64,
        target: Option<u64>,
        first_name: &[u8],
    ) -> Result<Self> {
        let start = CellKey::new(record, CellNameRef::raw(first_name)).encode();
        let record = record.to_be_bytes();
        Ok(Self {
            tx,
            record,
            live: tx.cursor(tables::CELL, &start)?,
            history: target
                .map(|target| {
                    Ok::<_, CellError>(Merge {
                        target,
                        live: Ahead::Unread,
                        graves: tx.cursor(tables::CELL, &grave_key(&start))?,
                        graves_prefix: grave_key(&record),
                        grave: Ahead::Unread,
                    })
                })
                .transpose()?,
            done: false,
        })
    }

    /// Return the next present cell through a borrowed-value callback. `before`
    /// authorizes each cursor advance, selected live-value lookup and change
    /// row a historical walk reads. `inspect` runs before domain
    /// parsing/copying. Empty pre-images mean absence; empty live values
    /// remain visible to validation. Any error terminates the scan.
    pub fn next_with<C, T, E: From<CellError> + From<HistoryError>>(
        &mut self,
        context: &mut C,
        mut before: impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
        mut inspect: impl FnMut(&mut C, CellKey, &[u8]) -> std::result::Result<T, E>,
    ) -> std::result::Result<Option<T>, E> {
        if self.done {
            return Ok(None);
        }
        let result = self.advance(context, &mut before, &mut inspect);
        if !matches!(result, Ok(Some(_))) {
            self.done = true;
        }
        result
    }

    fn advance<C, T, E: From<CellError> + From<HistoryError>>(
        &mut self,
        context: &mut C,
        before: &mut impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
        inspect: &mut impl FnMut(&mut C, CellKey, &[u8]) -> std::result::Result<T, E>,
    ) -> std::result::Result<Option<T>, E> {
        let Some(target) = self.history.as_ref().map(|merge| merge.target) else {
            before(context, ReadOperation::Advance(tables::CELL))?;
            return self
                .live
                .with_next(|row| {
                    row.filter(|(key, _)| key.starts_with(&self.record))
                        .map(|(key, bytes)| {
                            let key = CellKey::decode(key).map_err(CellError::from)?;
                            inspect(context, key, row::value(bytes)?)
                        })
                        .transpose()
                })
                .map_err(CellError::from)?;
        };
        loop {
            let Some((encoded, last)) = self.next_merged(context, before)? else {
                return Ok(None);
            };
            let key = CellKey::decode(&encoded).map_err(CellError::from)?;
            let value = history::resolve(
                self.tx,
                &encoded,
                last,
                target,
                context,
                &mut *before,
                |context, bytes| bytes.map(|bytes| inspect(context, key, bytes)).transpose(),
            )?;
            if value.is_some() {
                return Ok(value);
            }
        }
    }

    /// The merge's next cell in key order, live or with a grave, with its
    /// last change. A cell has a live row or a grave, never both.
    fn next_merged<C, E: From<CellError>>(
        &mut self,
        context: &mut C,
        before: &mut impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
    ) -> std::result::Result<Option<(Vec<u8>, Last)>, E> {
        let Self {
            record,
            live,
            history: Some(merge),
            ..
        } = self
        else {
            return Ok(None);
        };
        if let Ahead::Unread = merge.live {
            merge.live = read_ahead(live, record, false, context, before)?;
        }
        if let Ahead::Unread = merge.grave {
            let graves = &mut merge.graves;
            merge.grave = read_ahead(graves, &merge.graves_prefix, true, context, before)?;
        }
        let side = match (&merge.live, &merge.grave) {
            (Ahead::Row(live, _), Ahead::Row(grave, _)) if grave < live => &mut merge.grave,
            (Ahead::Row(..), _) => &mut merge.live,
            (_, Ahead::Row(..)) => &mut merge.grave,
            _ => return Ok(None),
        };
        match std::mem::replace(side, Ahead::Unread) {
            Ahead::Row(key, last) => Ok(Some((key, *last))),
            Ahead::Unread | Ahead::End => unreachable!("the side has a row"),
        }
    }
}

/// One side's next row while its key starts with `prefix`: a live cell's, or
/// with `grave` a grave's, with the cell's storage key and last change.
fn read_ahead<C, E: From<CellError>>(
    cursor: &mut impl ReadCursor,
    prefix: &[u8],
    grave: bool,
    context: &mut C,
    before: &mut impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
) -> std::result::Result<Ahead, E> {
    before(context, ReadOperation::Advance(tables::CELL))?;
    let ahead = cursor
        .with_next(|row| -> Result<_> {
            let Some((key, bytes)) = row.filter(|(key, _)| key.starts_with(prefix)) else {
                return Ok(Ahead::End);
            };
            Ok(match grave {
                false => Ahead::Row(key.to_vec(), Box::new(Last::Node(row::split(bytes)?.1))),
                true => {
                    let node = row::grave_node(bytes)?;
                    Ahead::Row(live_key(key).to_vec(), Box::new(Last::Grave(node)))
                }
            })
        })
        .map_err(CellError::from)??;
    Ok(ahead)
}

impl<R: ReadTransaction> Iterator for CellScan<'_, R> {
    type Item = Result<(CellKey, CellValue)>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_with(
            &mut (),
            |_, _| Ok::<_, CellError>(()),
            |_, key, bytes| Ok((key, CellValueRef::parse(bytes)?.into())),
        )
        .transpose()
    }
}

impl<R: ReadTransaction> FusedIterator for CellScan<'_, R> {}

/// Lazy scan of the live cells whose storage keys begin with `prefix`, as
/// `(key, value)`: each row's value, without its last change. The graves,
/// after every live cell, end it. Errors are returned once and terminate
/// iteration.
pub struct LiveRows<'tx, T: ReadTransaction + 'tx> {
    rows: Scan<T::Cursor<'tx>>,
    done: bool,
}

impl<'tx, T: ReadTransaction> LiveRows<'tx, T> {
    /// Start a scan at `prefix`; no row is read until the first `next`.
    pub fn new(tx: &'tx T, prefix: Vec<u8>) -> Result<Self> {
        Ok(Self {
            rows: scan_prefix(tx, tables::CELL, prefix)?,
            done: false,
        })
    }
}

impl<T: ReadTransaction> Iterator for LiveRows<'_, T> {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let row = (self.rows.next()).filter(|row| !matches!(row, Ok((key, _)) if is_grave(key)));
        let result = row.map(|row| {
            let (key, mut value) = row?;
            value.truncate(row::value(&value)?.len());
            Ok((key, value))
        });
        self.done = !matches!(result, Some(Ok(_)));
        result
    }
}

impl<T: ReadTransaction> FusedIterator for LiveRows<'_, T> {}
