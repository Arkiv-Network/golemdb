//! Ordered container discovery, temporal resolution, and shared term assembly.

use std::{iter::FusedIterator, ops::Bound};

use golemdb_history::{HistoryError, Last, ReadOperation};
use golemdb_storage::{ReadCursor, ReadTransaction};

use crate::{
    Bitmap, BitmapContainer, IndexError, IndexKey, IndexTerm, Result, TermRange, history,
    key::{self, ScanBounds},
    row, tables,
};

/// Lazy containers in `(term, hi48)` order, bound to one storage snapshot.
/// A live scan reads live rows alone: they all sort before the graves.
/// Historical scans merge the live rows with the same terms' graves, then
/// resolve each container independently. Construction opens cursors without
/// fetching rows.
///
/// One `next` may skip many candidates absent at the target. Lookahead copies
/// at most one live and one grave key, with the live row's stamp or the
/// grave's node, never live payloads. Use [`Self::next_with`] to control
/// individual operations and inspect selected bytes before decoding/copying.
/// Any storage, codec or callback error ends the scan permanently.
pub struct ContainerScan<'tx, R: ReadTransaction> {
    tx: &'tx R,
    live: R::Cursor<'tx>,
    upper: Bound<Vec<u8>>,
    /// At a historical target, the merge with the same terms' graves.
    history: Option<Merge<R::Cursor<'tx>>>,
    done: bool,
}

/// A historical scan's lookahead: the live rows merged with the same terms'
/// graves in `(term, hi48)` order, a cursor for each side; each side is read
/// only as far as the merge needs.
struct Merge<Cursor> {
    target: u64,
    live: Ahead,
    graves: Cursor,
    grave: Ahead,
    graves_upper: Bound<Vec<u8>>,
}

/// One side's next row in a merge.
enum Ahead {
    /// Not read yet: the side's cursor is at it.
    Unread,
    /// Read, and not walked yet: its live key and last change.
    Row(Vec<u8>, Box<Last>),
    /// None is left.
    End,
}

impl Ahead {
    /// Whether the side must be sought to reach `key`: its next row may lie
    /// below it.
    fn short_of(&self, key: &[u8]) -> bool {
        match self {
            Ahead::Unread => true,
            Ahead::Row(row, _) => row.as_slice() < key,
            Ahead::End => false,
        }
    }
}

impl<'tx, R: ReadTransaction> ContainerScan<'tx, R> {
    pub(crate) fn for_term(tx: &'tx R, target: Option<u64>, term: &IndexTerm) -> Result<Self> {
        Self::new(tx, target, ScanBounds::for_term(term))
    }

    pub(crate) fn for_range(tx: &'tx R, target: Option<u64>, range: TermRange) -> Result<Self> {
        Self::new(tx, target, ScanBounds::from_term_range(&range))
    }

    /// The containers within `bounds`, at `target` (`None` for the head).
    pub(crate) fn new(tx: &'tx R, target: Option<u64>, bounds: ScanBounds) -> Result<Self> {
        let history = target
            .map(|target| {
                let graves = bounds.graves();
                Ok::<_, IndexError>(Merge {
                    target,
                    live: Ahead::Unread,
                    graves: tx.cursor(tables::INDEX, &graves.start_key)?,
                    grave: Ahead::Unread,
                    graves_upper: graves.upper,
                })
            })
            .transpose()?;
        Ok(Self {
            tx,
            live: tx.cursor(tables::INDEX, &bounds.start_key)?,
            upper: bounds.upper,
            history,
            done: false,
        })
    }

    /// Authorize each physical operation before it runs: each cursor
    /// advance, each selected live-row lookup and each change row a
    /// historical walk reads.
    pub fn next_with<C, T, E: From<IndexError> + From<HistoryError>>(
        &mut self,
        context: &mut C,
        mut before: impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
        mut inspect: impl FnMut(&mut C, IndexKey, &[u8]) -> std::result::Result<T, E>,
    ) -> std::result::Result<Option<T>, E> {
        loop {
            match self.next_candidate_with(context, &mut before, |context, key, raw| {
                raw.map(|raw| inspect(context, key, raw)).transpose()
            })? {
                Some(Some(value)) => return Ok(Some(value)),
                Some(None) => continue,
                None => return Ok(None),
            }
        }
    }

    // Keep absent candidates visible to term assembly so it can observe the
    // next term boundary without scanning arbitrarily many absent later terms.
    fn next_candidate_with<Context, Output, E: From<IndexError> + From<HistoryError>>(
        &mut self,
        context: &mut Context,
        mut before: impl FnMut(&mut Context, ReadOperation) -> std::result::Result<(), E>,
        mut inspect: impl FnMut(&mut Context, IndexKey, Option<&[u8]>) -> std::result::Result<Output, E>,
    ) -> std::result::Result<Option<Output>, E> {
        if self.done {
            return Ok(None);
        }
        let result = self.read_candidate(context, &mut before, &mut inspect);
        if !matches!(result, Ok(Some(_))) {
            self.done = true;
        }
        result
    }

    fn read_candidate<Context, Output, E: From<IndexError> + From<HistoryError>>(
        &mut self,
        context: &mut Context,
        before: &mut impl FnMut(&mut Context, ReadOperation) -> std::result::Result<(), E>,
        inspect: &mut impl FnMut(
            &mut Context,
            IndexKey,
            Option<&[u8]>,
        ) -> std::result::Result<Output, E>,
    ) -> std::result::Result<Option<Output>, E> {
        let Some(target) = self.history.as_ref().map(|merge| merge.target) else {
            before(context, ReadOperation::Advance(tables::INDEX))?;
            return self
                .live
                .with_next(|row| {
                    row.filter(|(key, _)| within(key, &self.upper))
                        .map(|(key, bytes)| {
                            inspect(context, IndexKey::decode(key)?, Some(row::value(bytes)?))
                        })
                        .transpose()
                })
                .map_err(IndexError::from)?;
        };
        let Some((encoded, last)) = self.next_merged(context, before)? else {
            return Ok(None);
        };
        let key = IndexKey::decode(&encoded)?;
        let value = history::resolve(
            self.tx,
            &encoded,
            last,
            target,
            context,
            &mut *before,
            |context, bytes| inspect(context, key, bytes),
        )?;
        Ok(Some(value))
    }

    /// Inspect the next key within the scan, `None` past the last, read in
    /// place with where its container at the scan's target lies, then move
    /// past it. Its reads are not authorized one by one.
    pub(crate) fn with_next_row<O>(
        &mut self,
        inspect: impl FnOnce(Option<Row<'_, R>>) -> Result<O>,
    ) -> Result<O> {
        let Some(target) = self.history.as_ref().map(|merge| merge.target) else {
            let upper = &self.upper;
            return self.live.with_next(|row| {
                inspect(
                    row.filter(|(key, _)| within(key, upper))
                        .map(|(key, bytes)| Row {
                            key,
                            stored: Stored::Live(bytes),
                        }),
                )
            })?;
        };
        let Some((key, last)) = self.next_merged(&mut (), &mut |_, _| Ok::<_, IndexError>(()))?
        else {
            return inspect(None);
        };
        inspect(Some(Row {
            key: &key,
            stored: Stored::At {
                tx: self.tx,
                target,
                last: &last,
            },
        }))
    }

    /// Move on to `key`, a live key past every key read so far. At a
    /// historical target, a side whose next row lies at or past `key`, or
    /// that has none left, is not sought again.
    pub(crate) fn seek(&mut self, key: &[u8]) -> Result<()> {
        let Some(merge) = &mut self.history else {
            self.live = self.tx.cursor(tables::INDEX, key)?;
            return Ok(());
        };
        if merge.live.short_of(key) {
            self.live = self.tx.cursor(tables::INDEX, key)?;
            merge.live = Ahead::Unread;
        }
        if merge.grave.short_of(key) {
            merge.graves = self.tx.cursor(tables::INDEX, &key::grave_key(key))?;
            merge.grave = Ahead::Unread;
        }
        Ok(())
    }

    /// The merge's next container key in `(term, hi48)` order, live or with
    /// a grave, with its last change. A container has a live row or a grave,
    /// never both.
    fn next_merged<C, E: From<IndexError>>(
        &mut self,
        context: &mut C,
        before: &mut impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
    ) -> std::result::Result<Option<(Vec<u8>, Last)>, E> {
        let Self {
            live,
            upper,
            history: Some(merge),
            ..
        } = self
        else {
            return Ok(None);
        };
        if let Ahead::Unread = merge.live {
            merge.live = read_ahead(live, upper, false, context, before)?;
        }
        if let Ahead::Unread = merge.grave {
            let graves = &mut merge.graves;
            merge.grave = read_ahead(graves, &merge.graves_upper, true, context, before)?;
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

impl<R: ReadTransaction> Iterator for ContainerScan<'_, R> {
    type Item = Result<(IndexKey, BitmapContainer)>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_with(
            &mut (),
            |_, _| Ok::<_, IndexError>(()),
            |_, key, bytes| {
                let container = BitmapContainer::decode(key.container_id, bytes)?;
                Ok((key, container))
            },
        )
        .transpose()
    }
}

impl<R: ReadTransaction> FusedIterator for ContainerScan<'_, R> {}

/// An index key a scan read in place, and where its container at the scan's
/// target lies.
pub(crate) struct Row<'a, R> {
    pub(crate) key: &'a [u8],
    stored: Stored<'a, R>,
}

enum Stored<'a, R> {
    /// At the head: the live row.
    Live(&'a [u8]),
    /// At a historical target: the key's last change.
    At {
        tx: &'a R,
        target: u64,
        last: &'a Last,
    },
}

impl<R: ReadTransaction> Row<'_, R> {
    /// `inspect` the key's container bytes at the scan's target, `None` when
    /// it was absent then. At a historical target this resolves the key,
    /// without authorizing its reads one by one.
    pub(crate) fn resolve<T>(&self, inspect: impl FnOnce(Option<&[u8]>) -> Result<T>) -> Result<T> {
        match self.stored {
            Stored::Live(bytes) => inspect(Some(row::value(bytes)?)),
            Stored::At { tx, target, last } => history::resolve(
                tx,
                self.key,
                last.clone(),
                target,
                &mut (),
                |_, _| Ok(()),
                |_, bytes| inspect(bytes),
            ),
        }
    }
}

/// Whether `key` lies below the range's `upper` bound.
fn within(key: &[u8], upper: &Bound<Vec<u8>>) -> bool {
    match upper {
        Bound::Unbounded => true,
        Bound::Included(end) => key <= end.as_slice(),
        Bound::Excluded(end) => key < end.as_slice(),
    }
}

/// One side's next row below `upper`: a live row, or with `grave` a grave,
/// with its live key and last change.
fn read_ahead<C, E: From<IndexError>>(
    cursor: &mut impl ReadCursor,
    upper: &Bound<Vec<u8>>,
    grave: bool,
    context: &mut C,
    before: &mut impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
) -> std::result::Result<Ahead, E> {
    before(context, ReadOperation::Advance(tables::INDEX))?;
    let ahead = cursor
        .with_next(|row| -> Result<_> {
            let Some((key, bytes)) = row.filter(|(key, _)| within(key, upper)) else {
                return Ok(Ahead::End);
            };
            Ok(match grave {
                false => Ahead::Row(key.to_vec(), Box::new(Last::Stamp(row::split(bytes)?.1))),
                true => {
                    let node = row::grave_node(bytes)?;
                    Ahead::Row(key::live_key(key).to_vec(), Box::new(Last::Grave(node)))
                }
            })
        })
        .map_err(IndexError::from)??;
    Ok(ahead)
}

/// Shared live/historical term assembly. Materializes one term's bitmap and
/// retains at most one resolved candidate from the following term as lookahead.
/// A single term may require many candidate reads; use [`ContainerScan`] for
/// finer work control. Errors terminate iteration without emitting a partial term.
pub struct TermScan<'tx, R: ReadTransaction> {
    rows: ContainerScan<'tx, R>,
    pending: Option<(IndexKey, Option<BitmapContainer>)>,
    done: bool,
}

impl<'tx, R: ReadTransaction> TermScan<'tx, R> {
    pub(crate) fn new(rows: ContainerScan<'tx, R>) -> Self {
        Self {
            rows,
            pending: None,
            done: false,
        }
    }

    /// Authorize each physical operation through `before`, as
    /// [`ContainerScan::next_with`] does, and each selected container
    /// through `before_container` before decoding it. Query pricing policy
    /// belongs to the caller. One resolved candidate of the following term
    /// can be retained as lookahead.
    pub fn next_with<C, E: From<IndexError> + From<HistoryError>>(
        &mut self,
        context: &mut C,
        mut before: impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
        mut before_container: impl FnMut(&mut C, &IndexKey, &[u8]) -> std::result::Result<(), E>,
    ) -> std::result::Result<Option<(IndexTerm, Bitmap)>, E> {
        if self.done {
            return Ok(None);
        }
        let result = self.step(context, &mut before, &mut before_container);
        if !matches!(result, Ok(Some(_))) {
            self.done = true;
        }
        result
    }

    fn step<C, E: From<IndexError> + From<HistoryError>>(
        &mut self,
        context: &mut C,
        before: &mut impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
        before_container: &mut impl FnMut(&mut C, &IndexKey, &[u8]) -> std::result::Result<(), E>,
    ) -> std::result::Result<Option<(IndexTerm, Bitmap)>, E> {
        loop {
            let Some((key, container)) = self.candidate(context, before, before_container)? else {
                return Ok(None);
            };
            let term = key.term;
            let mut containers: Vec<_> = container.into_iter().collect();
            // Even an absent candidate marks a term boundary. A failure before
            // that boundary could hide another container, so discard the term.
            while let Some((key, container)) = self.candidate(context, before, before_container)? {
                if key.term != term {
                    self.pending = Some((key, container));
                    break;
                }
                containers.extend(container);
            }
            if !containers.is_empty() {
                return Ok(Some((
                    term,
                    Bitmap::from_containers(containers).map_err(IndexError::from)?,
                )));
            }
        }
    }

    fn candidate<C, E: From<IndexError> + From<HistoryError>>(
        &mut self,
        context: &mut C,
        before: &mut impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
        before_container: &mut impl FnMut(&mut C, &IndexKey, &[u8]) -> std::result::Result<(), E>,
    ) -> std::result::Result<Option<(IndexKey, Option<BitmapContainer>)>, E> {
        if self.pending.is_some() {
            return Ok(self.pending.take());
        }
        self.rows
            .next_candidate_with(context, before, |context, key, raw| {
                let container = raw
                    .map(|raw| {
                        before_container(context, &key, raw)?;
                        BitmapContainer::decode(key.container_id, raw)
                            .map_err(IndexError::from)
                            .map_err(E::from)
                    })
                    .transpose()?;
                Ok((key, container))
            })
    }
}

impl<R: ReadTransaction> Iterator for TermScan<'_, R> {
    type Item = Result<(IndexTerm, Bitmap)>;
    fn next(&mut self) -> Option<Self::Item> {
        self.next_with(&mut (), |_, _| Ok(()), |_, _, _| Ok(()))
            .transpose()
    }
}
impl<R: ReadTransaction> FusedIterator for TermScan<'_, R> {}
