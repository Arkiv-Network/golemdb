use std::{
    cmp::Ordering,
    collections::btree_map,
    iter::{FusedIterator, Peekable},
    ops::Bound::{Excluded, Included, Unbounded},
};

use golemdb_cells::{CellKey, CellValue, CellValueRef, LiveRows};
use golemdb_storage::ReadTransaction;

use crate::{BranchError, Result, overlay::Entries};

/// Lazy forward merge of cells matching an encoded cell-key prefix. Values are owned; errors are
/// yielded once and exhaust the iterator. No index is consulted or maintained. Origin graves end
/// the origin's cells (see [`LiveRows`]).
pub struct CellScan<'a, R: ReadTransaction + 'a> {
    origin: Peekable<LiveRows<'a, R>>,
    overlay: Peekable<btree_map::Range<'a, CellKey, Option<CellValue>>>,
    done: bool,
}

impl<'a, R: ReadTransaction> CellScan<'a, R> {
    pub(crate) fn new(origin: &'a R, entries: &'a Entries, prefix: &[u8]) -> Result<Self> {
        // Cell keys have an eight-byte minimum. Padding short byte bounds with
        // zeros finds the first representable key at or above each bound.
        let lower_key = |bytes: &[u8]| {
            let mut bytes = bytes.to_vec();
            bytes.resize(bytes.len().max(8), 0);
            CellKey::decode(&bytes).expect("padded cell-key bound")
        };
        let first = lower_key(prefix);
        let mut successor = prefix.to_vec();
        let end = match successor.iter().rposition(|byte| *byte != u8::MAX) {
            Some(index) => {
                successor[index] += 1;
                successor.truncate(index + 1);
                Excluded(lower_key(&successor))
            }
            None => Unbounded,
        };
        Ok(Self {
            origin: LiveRows::new(origin, prefix.to_vec())
                .map_err(BranchError::from_cell_read)?
                .peekable(),
            overlay: entries.range((Included(first), end)).peekable(),
            done: false,
        })
    }

    fn advance(&mut self) -> Result<Option<(CellKey, CellValue)>> {
        loop {
            let order = match (self.origin.peek(), self.overlay.peek()) {
                (Some(Err(_)), _) => {
                    let error = self.origin.next().unwrap().unwrap_err();
                    return Err(BranchError::from_cell_read(error));
                }
                (Some(Ok((key, _))), Some((overlay_key, _))) => key.cmp(&overlay_key.encode()),
                (Some(Ok(_)), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => return Ok(None),
            };
            if order == Ordering::Less {
                let (key, value) = self.origin.next().unwrap()?;
                let value = CellValueRef::parse(&value)?;
                return Ok(Some((CellKey::decode(&key)?, value.into())));
            }
            if order == Ordering::Equal {
                // Do not decode an origin value shadowed by a put or tombstone.
                self.origin.next();
            }
            let (key, value) = self.overlay.next().unwrap();
            if let Some(value) = value {
                return Ok(Some((key.clone(), value.clone())));
            }
        }
    }
}

impl<R: ReadTransaction> Iterator for CellScan<'_, R> {
    type Item = Result<(CellKey, CellValue)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.advance() {
            Ok(Some(row)) => Some(Ok(row)),
            Ok(None) => {
                self.done = true;
                None
            }
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}

impl<R: ReadTransaction> FusedIterator for CellScan<'_, R> {}
