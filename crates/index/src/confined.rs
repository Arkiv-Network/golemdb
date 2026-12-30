//! Term reads confined to [`Regions`]: only a term's containers in them are
//! read, at the head or at a historical target.
//!
//! A confined read walks index keys in order. At each key of a term it either
//! takes the container, when its region is wanted, or passes over it unread
//! and then seeks to the next wanted region. At the head the keys are the
//! live table's rows, read in place. At a historical target they are the live
//! and history tables' keys merged, each a container that may have existed
//! then, and resolved at the target only when taken.

use std::{iter::FusedIterator, ops::Bound};

use golemdb_storage::{ReadCursor, ReadTransaction};

use crate::{
    Bitmap, BitmapContainer, ContainerId, IndexKey, IndexTerm, Regions, Result, TermRange, history,
    key::{self, ScanBounds},
    scan, tables,
};

/// The postings of `term` in `regions` at `target` (`None` for the head),
/// ascending: a leapfrog over the term's keys, from its first wanted region.
/// A key of a region not wanted is passed over, its container neither
/// resolved nor decoded, and the read then seeks to the next wanted region,
/// skipping the keys below it unread. It ends past the last wanted region or
/// the term's last key. So it seeks at most once per wanted region and passes
/// over at most one key per wanted region, however many containers the term
/// has.
pub(crate) fn postings_within(
    tx: &impl ReadTransaction,
    target: Option<u64>,
    term: &IndexTerm,
    regions: &Regions,
) -> Result<Bitmap> {
    let mut read = ConfinedTermRead::new(regions.as_slice());
    let &[first, ..] = read.rest else {
        return Ok(Bitmap::default());
    };
    let mut rows = Rows::new(tx, target, &key::encode(term, first))?;
    while let &[want, ..] = read.rest {
        if read.behind {
            rows.seek(&key::encode(term, want))?;
            read.behind = false;
        }
        let of_term = rows.with_next(|row| {
            // No term is a prefix of another: a key it does not prefix is
            // past it.
            match row.and_then(|row| Some((row.key.strip_prefix(term.as_bytes())?, row))) {
                Some((hi48, row)) => read.read(key::container_id(hi48)?, &row).map(|()| true),
                None => Ok(false),
            }
        })?;
        if !of_term {
            break;
        }
    }
    Ok(Bitmap::from_containers(read.found)?)
}

/// Lazy term scan with each term's postings confined to a set of regions
/// ([`crate::IndexReader::terms_within`]): every term in the range with
/// postings in them, in order, with those postings. A term with none there
/// is stepped over, not yielded. The walk carries one position across the
/// range, seeking only to skip keys; the key that ends a term starts the
/// next. Any storage or decoding error ends iteration.
pub struct TermsWithin<'t, 'r, T: ReadTransaction> {
    rows: Rows<'t, T>,
    upper: Bound<Vec<u8>>,
    regions: &'r [ContainerId],
    /// The term being read, from its first key on.
    current: Option<(IndexTerm, ConfinedTermRead<'r>)>,
    /// Whether no key is left in the range past `current`'s.
    ended: bool,
}

impl<'t, 'r, T: ReadTransaction> TermsWithin<'t, 'r, T> {
    pub(crate) fn new(
        tx: &'t T,
        target: Option<u64>,
        range: TermRange,
        regions: &'r Regions,
    ) -> Result<Self> {
        let ScanBounds { start_key, upper } = ScanBounds::from_term_range(&range);
        Ok(Self {
            rows: Rows::new(tx, target, &start_key)?,
            upper,
            regions: regions.as_slice(),
            current: None,
            ended: false,
        })
    }

    fn step(&mut self) -> Result<Option<(IndexTerm, Bitmap)>> {
        while !self.ended {
            if let Some((term, read)) = &mut self.current
                && read.behind
            {
                let target = match read.rest {
                    &[want, ..] => key::encode(term, want),
                    [] => key::after(term.as_bytes()),
                };
                self.rows.seek(&target)?;
                read.behind = false;
            }
            let (current, upper, regions) = (&mut self.current, &self.upper, self.regions);
            let next = self
                .rows
                .with_next(|row| next_row(row, current.as_mut(), upper, regions))?;
            match next {
                Next::Same => {}
                Next::Term(term, read) => {
                    if let Some(done) = self.current.replace((term, read))
                        && let Some(found) = finish(done)?
                    {
                        return Ok(Some(found));
                    }
                }
                Next::End => self.ended = true,
            }
        }
        Ok(self.current.take().map(finish).transpose()?.flatten())
    }
}

impl<T: ReadTransaction> Iterator for TermsWithin<'_, '_, T> {
    type Item = Result<(IndexTerm, Bitmap)>;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.step();
        if item.is_err() {
            // An error may hide keys of the term being read: end the scan
            // rather than read on.
            self.ended = true;
            self.current = None;
        }
        item.transpose()
    }
}

impl<T: ReadTransaction> FusedIterator for TermsWithin<'_, '_, T> {}

/// What the key a confined scan just read is.
enum Next<'r> {
    /// One more of the current term's keys, read into its read.
    Same,
    /// The first key of the next term, read into a read of it.
    Term(IndexTerm, ConfinedTermRead<'r>),
    /// No key, or one past the range: the scan is over.
    End,
}

/// Classify `row` for a confined scan, and read it into the term it belongs
/// to: `current`, or the next term, with `regions` wanted, while it is below
/// `upper`.
fn next_row<'r, T: ReadTransaction>(
    row: Option<Row<'_, T>>,
    current: Option<&mut (IndexTerm, ConfinedTermRead<'r>)>,
    upper: &Bound<Vec<u8>>,
    regions: &'r [ContainerId],
) -> Result<Next<'r>> {
    let Some(row) = row else {
        return Ok(Next::End);
    };
    // No term is a prefix of another: a key the term prefixes is its own.
    if let Some((term, read)) = current
        && let Some(hi48) = row.key.strip_prefix(term.as_bytes())
    {
        read.read(key::container_id(hi48)?, &row)?;
        return Ok(Next::Same);
    }
    if !scan::within(row.key, upper) {
        return Ok(Next::End);
    }
    let IndexKey { term, container_id } = IndexKey::decode(row.key)?;
    let read = ConfinedTermRead::starting_at(regions, container_id, &row)?;
    Ok(Next::Term(term, read))
}

/// A term whose confined read is done, with its postings; `None` when it has
/// none in the regions.
fn finish((term, read): (IndexTerm, ConfinedTermRead<'_>)) -> Result<Option<(IndexTerm, Bitmap)>> {
    if read.found.is_empty() {
        return Ok(None);
    }
    Ok(Some((term, Bitmap::from_containers(read.found)?)))
}

/// One term's read confined to some regions, partway through: the wanted
/// regions still ahead, the containers taken so far, and whether the read
/// must seek before reading on. A "confined term read" in the metering spec
/// (D6.2).
struct ConfinedTermRead<'r> {
    /// The wanted regions past the last key read, ascending.
    rest: &'r [ContainerId],
    found: Vec<BitmapContainer>,
    /// Whether the last key read was passed over, so the read seeks to the
    /// next wanted region before reading on.
    behind: bool,
}

impl<'r> ConfinedTermRead<'r> {
    fn new(regions: &'r [ContainerId]) -> Self {
        Self {
            rest: regions,
            found: Vec::new(),
            behind: false,
        }
    }

    /// A scanned term's read, begun at its first key, `row`, in `region`.
    /// Even passed over, that key does not make the read seek: a term of one
    /// container ends at the next key, which stepping on reaches without one.
    fn starting_at<T: ReadTransaction>(
        regions: &'r [ContainerId],
        region: ContainerId,
        row: &Row<'_, T>,
    ) -> Result<Self> {
        let mut read = Self::new(regions);
        read.read(region, row)?;
        read.behind = false;
        Ok(read)
    }

    /// Read the term's key `row`, in `region`: its container at the target
    /// is taken when the region is wanted, otherwise it is passed over
    /// unread. A wanted key absent at the target takes nothing.
    fn read<T: ReadTransaction>(&mut self, region: ContainerId, row: &Row<'_, T>) -> Result<()> {
        let rest: &'r [ContainerId] = self.rest;
        let (_, rest) = rest.split_at(rest.partition_point(|wanted| *wanted < region));
        match rest {
            [wanted, past @ ..] if *wanted == region => {
                self.found.extend(row.load(region)?);
                self.rest = past;
                self.behind = false;
            }
            _ => {
                self.rest = rest;
                self.behind = true;
            }
        }
        Ok(())
    }
}

/// Index keys in order from one snapshot, each read in place with where its
/// container at the walk's target lies. Seeks only move forward.
struct Rows<'t, T: ReadTransaction> {
    tx: &'t T,
    live: T::Cursor<'t>,
    /// At a historical target, the history table's side of the walk.
    history: Option<Merge<T::Cursor<'t>>>,
}

impl<'t, T: ReadTransaction> Rows<'t, T> {
    /// The keys at or past `start`, at `target` (`None` for the head).
    fn new(tx: &'t T, target: Option<u64>, start: &[u8]) -> Result<Self> {
        let history = target
            .map(|target| -> Result<_> {
                Ok(Merge {
                    target,
                    cursor: tx.cursor(tables::INDEX_HISTORY, start)?,
                    live: Ahead::Unread,
                    history: Ahead::Unread,
                })
            })
            .transpose()?;
        Ok(Self {
            tx,
            live: tx.cursor(tables::INDEX, start)?,
            history,
        })
    }

    /// Move on to the first key at or past `key`, which lies past every key
    /// walked so far. At a historical target, a table whose key read ahead
    /// already lies there, or that has none left, is not sought again.
    fn seek(&mut self, key: &[u8]) -> Result<()> {
        let Some(merge) = &mut self.history else {
            self.live = self.tx.cursor(tables::INDEX, key)?;
            return Ok(());
        };
        if merge.live.short_of(key, |live| live) {
            self.live = self.tx.cursor(tables::INDEX, key)?;
            merge.live = Ahead::Unread;
        }
        if merge.history.short_of(key, |(history, _)| history) {
            merge.cursor = self.tx.cursor(tables::INDEX_HISTORY, key)?;
            merge.history = Ahead::Unread;
        }
        Ok(())
    }

    /// Inspect the next key, `None` past the last, then move past it.
    fn with_next<O>(&mut self, inspect: impl FnOnce(Option<Row<'_, T>>) -> Result<O>) -> Result<O> {
        let tx = self.tx;
        let Some(merge) = &mut self.history else {
            return self.live.with_next(|row| {
                inspect(row.map(|(key, bytes)| Row {
                    key,
                    stored: Stored::Live(bytes),
                }))
            })?;
        };
        let Some(Candidate { key, commits }) = merge.next(&mut self.live)? else {
            return inspect(None);
        };
        inspect(Some(Row {
            key: &key,
            stored: Stored::At {
                tx,
                target: merge.target,
                commits: commits.as_deref(),
            },
        }))
    }
}

/// The merge of the live and history tables' keys at a historical target:
/// the history cursor, and each table's next key not yet walked.
struct Merge<C> {
    target: u64,
    cursor: C,
    /// The live table's next key.
    live: Ahead<Vec<u8>>,
    /// The history table's next key, with its encoded commits.
    history: Ahead<(Vec<u8>, Vec<u8>)>,
}

/// A key of the merge, copied out of its table, with its encoded commits
/// when history has it.
struct Candidate {
    key: Vec<u8>,
    commits: Option<Vec<u8>>,
}

impl<C: ReadCursor> Merge<C> {
    /// The next key of either table, with its commits when history has it,
    /// moving past it in both. Copies the key and commits it reads ahead,
    /// never a live container.
    fn next(&mut self, live: &mut C) -> Result<Option<Candidate>> {
        self.live
            .fill(|| live.with_next(|row| row.map(|(key, _)| key.to_vec())))?;
        self.history.fill(|| {
            self.cursor
                .with_next(|row| row.map(|(key, commits)| (key.to_vec(), commits.to_vec())))
        })?;
        let (take_live, take_history) = match (self.live.row(), self.history.row()) {
            (Some(live), Some((history, _))) => (live <= history, history <= live),
            (live, history) => (live.is_some(), history.is_some()),
        };
        let live = take_live.then(|| self.live.take()).flatten();
        let history = take_history.then(|| self.history.take()).flatten();
        Ok(match (live, history) {
            (_, Some((key, commits))) => Some(Candidate {
                key,
                commits: Some(commits),
            }),
            (key, None) => key.map(|key| Candidate { key, commits: None }),
        })
    }
}

/// A table's next row in a merge, read ahead of the walk.
enum Ahead<V> {
    /// Not read yet: the cursor is at it.
    Unread,
    /// Read, and not walked yet.
    Row(V),
    /// None is left.
    End,
}

impl<V> Ahead<V> {
    fn fill(&mut self, read: impl FnOnce() -> golemdb_storage::Result<Option<V>>) -> Result<()> {
        if let Ahead::Unread = self {
            *self = read()?.map_or(Ahead::End, Ahead::Row);
        }
        Ok(())
    }

    fn row(&self) -> Option<&V> {
        match self {
            Ahead::Row(row) => Some(row),
            Ahead::Unread | Ahead::End => None,
        }
    }

    /// The row read ahead, leaving the table to read on.
    fn take(&mut self) -> Option<V> {
        match std::mem::replace(self, Ahead::Unread) {
            Ahead::Row(row) => Some(row),
            ahead @ (Ahead::Unread | Ahead::End) => {
                *self = ahead;
                None
            }
        }
    }

    /// Whether the table must be sought to reach `key`: its next row may
    /// lie below it. A table with none left has none past it either.
    fn short_of(&self, key: &[u8], key_of: impl FnOnce(&V) -> &Vec<u8>) -> bool {
        match self {
            Ahead::Unread => true,
            Ahead::Row(row) => key_of(row).as_slice() < key,
            Ahead::End => false,
        }
    }
}

/// An index key read in place, and where its container at the walk's
/// target lies.
struct Row<'a, T> {
    key: &'a [u8],
    stored: Stored<'a, T>,
}

enum Stored<'a, T> {
    /// At the head: the live row's container bytes.
    Live(&'a [u8]),
    /// At a historical target: the key's commits, when history has any.
    At {
        tx: &'a T,
        target: u64,
        commits: Option<&'a [u8]>,
    },
}

impl<T: ReadTransaction> Row<'_, T> {
    /// The key's container, in `region`, at the walk's target; `None` when
    /// it was absent then. At a historical target this resolves the key: a
    /// pre-image lookup when it changed after the target, else a live one.
    fn load(&self, region: ContainerId) -> Result<Option<BitmapContainer>> {
        let decode = |bytes: Option<&[u8]>| -> Result<_> {
            Ok(bytes
                .map(|bytes| BitmapContainer::decode(region, bytes))
                .transpose()?)
        };
        match self.stored {
            Stored::Live(bytes) => decode(Some(bytes)),
            Stored::At {
                tx,
                target,
                commits,
            } => {
                let successor = commits
                    .map(|commits| history::successor(self.key, commits, target))
                    .transpose()?
                    .flatten();
                match successor {
                    Some(commit) => tables::HISTORY.with_preimage(tx, self.key, commit, decode)?,
                    None => tx.with_value(tables::INDEX, self.key, decode)?,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use proptest::prelude::*;

    use super::*;
    use crate::{Index, IndexReader, PostingChange, TermScan};
    use golemdb_cells::{CellNameRef, CellType, CellValue};
    use golemdb_merkle::{Keccak256Hasher, RootRef};
    use golemdb_storage::{Entry, MemoryStore, Store, Table, WriteTransaction};

    fn tag(value: u8) -> IndexTerm {
        IndexTerm::new("tag", CellType::Str, &[b'a' + value]).unwrap()
    }

    /// A term of `tagz`, a name whose terms all sort past every term of
    /// [`tag`]: a range over `tag` ends at one of its keys, not at the
    /// table's end.
    fn neighbour(value: u8) -> IndexTerm {
        IndexTerm::new("tagz", CellType::Str, &[b'a' + value]).unwrap()
    }

    /// The `str` terms of [`tag`] between the values `lower` and `upper`,
    /// `None` when the bounds admit none.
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

    /// The ranges the properties read: all terms, a range of [`tag`]'s
    /// values, those starting with `prefix`, and every term of the name.
    fn ranges(lower: Bound<u8>, upper: Bound<u8>, prefix: &str) -> Vec<TermRange> {
        [
            Some(TermRange::all()),
            tag_range(lower, upper),
            Some(TermRange::with_prefix(CellNameRef::raw(b"tag"), prefix).unwrap()),
            Some(TermRange::of_name(CellNameRef::raw(b"tag"), None).unwrap()),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// `postings` as changes: each term's IDs added, or removed when `add`
    /// is false.
    fn changes<'a>(
        postings: impl IntoIterator<Item = (IndexTerm, &'a [u64])>,
        add: bool,
    ) -> Vec<PostingChange> {
        postings
            .into_iter()
            .flat_map(|(term, ids)| {
                ids.iter().map(move |&record_id| match add {
                    true => PostingChange::Add {
                        term: term.clone(),
                        record_id,
                    },
                    false => PostingChange::Remove {
                        term: term.clone(),
                        record_id,
                    },
                })
            })
            .collect()
    }

    /// A store whose index applies `commits`, one per commit from 1, with
    /// the history of each.
    fn store_of_commits(commits: impl IntoIterator<Item = Vec<PostingChange>>) -> MemoryStore {
        let store = MemoryStore::new();
        let mut tx = store.begin_write().unwrap();
        let index = Index::new(&Keccak256Hasher);
        let mut root = RootRef::Empty;
        for (commit, changes) in (1..).zip(commits) {
            let update = index.apply(&mut tx, commit, root, changes).unwrap();
            crate::history::record_changes(&mut tx, commit, &update.changed_containers).unwrap();
            root = update.root;
        }
        tx.commit().unwrap();
        store
    }

    /// A store whose index holds `postings`, per [`tag`] value.
    fn store_of(postings: &[(u8, Vec<u64>)]) -> MemoryStore {
        store_of_commits([changes(tagged(postings), true)])
    }

    /// A store whose index held `postings`, per [`tag`] value, at commit 1,
    /// and none at commit 2, their history alone holding them.
    fn store_of_deleted(postings: &[(u8, Vec<u64>)]) -> MemoryStore {
        store_of_commits([
            changes(tagged(postings), true),
            changes(tagged(postings), false),
        ])
    }

    fn tagged(postings: &[(u8, Vec<u64>)]) -> impl Iterator<Item = (IndexTerm, &[u64])> {
        postings
            .iter()
            .map(|(value, ids)| (tag(*value), ids.as_slice()))
    }

    /// The regions of `ids`.
    fn regions_of(ids: impl IntoIterator<Item = u64>) -> Regions {
        let mut bitmap = Bitmap::default();
        for id in ids {
            let (region, offset) = ContainerId::split(id);
            bitmap |=
                Bitmap::from_containers([BitmapContainer::from_values(region, [offset])]).unwrap();
        }
        Regions::of(&bitmap)
    }

    /// A full scan's terms with their postings in `regions`, those with none
    /// left out, as a confined scan yields them.
    fn full_within<T: ReadTransaction>(
        terms: TermScan<'_, T>,
        regions: &Regions,
    ) -> Vec<(IndexTerm, Bitmap)> {
        terms
            .map(|entry| entry.map(|(term, bitmap)| (term, bitmap.within(regions))))
            .filter(|entry| {
                entry
                    .as_ref()
                    .map_or(true, |(_, bitmap)| !bitmap.treemap().is_empty())
            })
            .collect::<Result<_>>()
            .unwrap()
    }

    /// A transaction that counts its cursors, each a seek, and the rows they
    /// return.
    struct Counted<'a, T> {
        tx: &'a T,
        seeks: Cell<usize>,
        rows: &'a Cell<usize>,
    }

    struct CountedCursor<'a, C> {
        cursor: C,
        rows: &'a Cell<usize>,
    }

    impl<T: ReadTransaction> ReadTransaction for Counted<'_, T> {
        type Cursor<'c>
            = CountedCursor<'c, T::Cursor<'c>>
        where
            Self: 'c;

        fn get(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Option<Vec<u8>>> {
            self.tx.get(table, key)
        }

        fn with_value<O>(
            &self,
            table: Table,
            key: &[u8],
            inspect: impl FnOnce(Option<&[u8]>) -> O,
        ) -> golemdb_storage::Result<O> {
            self.tx.with_value(table, key, inspect)
        }

        fn cursor(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Self::Cursor<'_>> {
            self.seeks.set(self.seeks.get() + 1);
            Ok(CountedCursor {
                cursor: self.tx.cursor(table, key)?,
                rows: self.rows,
            })
        }
    }

    impl<C: ReadCursor> ReadCursor for CountedCursor<'_, C> {
        fn next(&mut self) -> golemdb_storage::Result<Option<Entry>> {
            let row = self.cursor.next()?;
            self.rows.set(self.rows.get() + usize::from(row.is_some()));
            Ok(row)
        }

        fn prev(&mut self) -> golemdb_storage::Result<Option<Entry>> {
            self.cursor.prev()
        }

        fn with_next<O>(
            &mut self,
            inspect: impl FnOnce(Option<(&[u8], &[u8])>) -> O,
        ) -> golemdb_storage::Result<O> {
            let rows = self.rows;
            self.cursor.with_next(|row| {
                rows.set(rows.get() + usize::from(row.is_some()));
                inspect(row)
            })
        }
    }

    /// Read `read` over a counting transaction: its result, seeks and rows.
    fn counted<T: ReadTransaction, O>(
        tx: &T,
        read: impl FnOnce(&Counted<'_, T>) -> O,
    ) -> (O, usize, usize) {
        let rows = Cell::new(0);
        let counted = Counted {
            tx,
            seeks: Cell::new(0),
            rows: &rows,
        };
        let out = read(&counted);
        (out, counted.seeks.get(), rows.get())
    }

    #[test]
    fn a_confined_read_seeks_only_to_the_wanted_regions() {
        // One container in each of 150 regions.
        let ids: Vec<u64> = (0..150).map(|region| region << 16).collect();
        let store = store_of(&[(0, ids.clone())]);
        let read = store.begin_read().unwrap();
        for (wanted, seeks, rows) in [
            // One region: one seek, one row, of 150.
            (vec![77 << 16], 1, 1),
            // Consecutive regions: one seek, then one row each.
            ((10..20).map(|region| region << 16).collect(), 1, 10),
            // Every other region: a seek to each, after the row passed over
            // below it.
            ((0..75).map(|region| region << 17).collect(), 75, 149),
            // Scattered regions, and one past the term's last container:
            // after each taken, one row passed over, then a seek to the next;
            // the term's end ends the read.
            (vec![0, 50 << 16, 100 << 16, 149 << 16, 500 << 16], 4, 7),
            (vec![], 0, 0),
        ] {
            let regions = regions_of(wanted.iter().copied());
            let (postings, counted_seeks, counted_rows) = counted(&read, |tx| {
                IndexReader::new(tx)
                    .postings_within(&tag(0), &regions)
                    .unwrap()
            });
            let expected: Vec<u64> = wanted
                .iter()
                .copied()
                .filter(|id| ids.contains(id))
                .collect();
            assert_eq!(postings.treemap().iter().collect::<Vec<_>>(), expected);
            assert_eq!(counted_seeks, seeks, "{wanted:?}: seeks");
            assert_eq!(counted_rows, rows, "{wanted:?}: rows");
        }
    }

    /// At a historical target the walk is the head's, over the history
    /// table's keys: the two tables' cursors open once each, and past that
    /// a table with no key left is not sought again.
    #[test]
    fn a_historical_confined_read_seeks_only_to_the_wanted_regions() {
        // One container in each of 150 regions at commit 1, none at commit 2:
        // only history holds them.
        let ids: Vec<u64> = (0..150).map(|region| region << 16).collect();
        let store = store_of_deleted(&[(0, ids.clone())]);
        let read = store.begin_read().unwrap();
        for (wanted, seeks, rows) in [
            (vec![77 << 16], 2, 1),
            ((10..20).map(|region| region << 16).collect(), 2, 10),
            ((0..75).map(|region| region << 17).collect(), 1 + 75, 149),
            (vec![0, 50 << 16, 100 << 16, 149 << 16, 500 << 16], 1 + 4, 7),
            (vec![], 0, 0),
        ] {
            let regions = regions_of(wanted.iter().copied());
            for (target, held) in [(1, true), (2, false)] {
                let (postings, counted_seeks, counted_rows) = counted(&read, |tx| {
                    IndexReader::at(tx, target)
                        .postings_within(&tag(0), &regions)
                        .unwrap()
                });
                let expected: Vec<u64> = wanted
                    .iter()
                    .copied()
                    .filter(|id| held && ids.contains(id))
                    .collect();
                assert_eq!(postings.treemap().iter().collect::<Vec<_>>(), expected);
                assert_eq!(counted_seeks, seeks, "{target}, {wanted:?}: seeks");
                assert_eq!(counted_rows, rows, "{target}, {wanted:?}: rows");
            }
        }
    }

    #[test]
    fn a_confined_scan_carries_one_cursor_across_its_terms() {
        let one_each: Vec<_> = (0..20)
            .map(|value| (value, vec![u64::from(value) << 16]))
            .collect();
        let regions: Vec<u64> = (0..150).map(|region| region << 16).collect();
        let dense: Vec<_> = (0..3).map(|value| (value, regions.clone())).collect();
        for (postings, wanted, seeks, rows) in [
            // One container per term: the scan's one seek, then one row per
            // term, wanted or not; a term's first row never seeks.
            (&one_each, 5 << 16, 1, 20),
            // Many containers per term, the first wanted: one row passed over
            // past it, then a seek past the term.
            (&dense, 0, 1 + 3, 3 * 2),
            // Many containers per term, the last wanted: the first row and
            // one more passed over below it, then a seek to it; its row past
            // the term starts the next.
            (&dense, 149 << 16, 1 + 3, 3 * 3),
        ] {
            let store = store_of(postings);
            let read = store.begin_read().unwrap();
            let regions = regions_of([wanted]);
            let (confined, counted_seeks, counted_rows) = counted(&read, |tx| {
                IndexReader::new(tx)
                    .terms_within(TermRange::all(), &regions)
                    .unwrap()
                    .collect::<Result<Vec<_>>>()
                    .unwrap()
            });
            let full = full_within(
                IndexReader::new(&read).terms(TermRange::all()).unwrap(),
                &regions,
            );
            assert_eq!(confined, full, "{wanted}");
            assert_eq!(counted_seeks, seeks, "{wanted}: seeks");
            assert_eq!(counted_rows, rows, "{wanted}: rows");
        }
    }

    /// A historical scan carries its position across terms as the head's
    /// does, here over the history table alone once the live one is spent.
    #[test]
    fn a_historical_confined_scan_carries_its_position_across_its_terms() {
        let regions: Vec<u64> = (0..150).map(|region| region << 16).collect();
        let dense: Vec<_> = (0..3).map(|value| (value, regions.clone())).collect();
        let store = store_of_deleted(&dense);
        let read = store.begin_read().unwrap();
        for (wanted, seeks, rows) in [(0, 2 + 3, 3 * 2), (149 << 16, 2 + 3, 3 * 3)] {
            let regions = regions_of([wanted]);
            let (confined, counted_seeks, counted_rows) = counted(&read, |tx| {
                IndexReader::at(tx, 1)
                    .terms_within(TermRange::all(), &regions)
                    .unwrap()
                    .collect::<Result<Vec<_>>>()
                    .unwrap()
            });
            let full = full_within(
                IndexReader::at(&read, 1).terms(TermRange::all()).unwrap(),
                &regions,
            );
            assert_eq!(confined.len(), 3, "{wanted}");
            assert_eq!(confined, full, "{wanted}");
            assert_eq!(counted_seeks, seeks, "{wanted}: seeks");
            assert_eq!(counted_rows, rows, "{wanted}: rows");
            // After the deletion, the same walk finds nothing.
            let deleted = IndexReader::at(&read, 2)
                .terms_within(TermRange::all(), &regions)
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap();
            assert_eq!(deleted, [], "{wanted}");
        }
    }

    #[test]
    fn a_confined_scan_ends_at_the_first_row_past_its_range() {
        // Terms `a`, `b` and `c`, each with one container in each of 150
        // regions. The range holds `a` and `b`, so `c`'s rows lie past it.
        let regions: Vec<u64> = (0..150).map(|region| region << 16).collect();
        let dense: Vec<_> = (0..3).map(|value| (value, regions.clone())).collect();
        let store = store_of(&dense);
        let read = store.begin_read().unwrap();
        for range in [
            tag_range(Bound::Included(0), Bound::Included(1)),
            tag_range(Bound::Unbounded, Bound::Excluded(2)),
        ] {
            let range = range.expect("the bounds admit `a` and `b`");
            for (wanted, seeks, rows) in [
                // Past `b`'s one wanted row, the seek past the term lands on
                // `c`'s first row, which ends the scan.
                (vec![0], 1 + 2, 2 * 2 + 1),
                // The seek to a region `b` lacks lands on `c`'s first row
                // likewise.
                (vec![0, 200 << 16], 1 + 2, 2 * 2 + 1),
                // `b`'s last row is wanted: the row after it, `c`'s first,
                // ends the scan without a seek.
                (vec![149 << 16], 1 + 2, 2 * 3 + 1),
            ] {
                let regions = regions_of(wanted.iter().copied());
                let (confined, counted_seeks, counted_rows) = counted(&read, |tx| {
                    IndexReader::new(tx)
                        .terms_within(range.clone(), &regions)
                        .unwrap()
                        .collect::<Result<Vec<_>>>()
                        .unwrap()
                });
                let found: Vec<_> = confined
                    .iter()
                    .map(|(term, bitmap)| (term.clone(), bitmap.treemap().iter().collect()))
                    .collect();
                // The wanted IDs the terms hold: every term holds each region's first.
                let held: Vec<u64> = wanted
                    .iter()
                    .copied()
                    .filter(|&id| id < 150 << 16)
                    .collect();
                assert_eq!(
                    found,
                    [(tag(0), held.clone()), (tag(1), held)],
                    "{range:?}, {wanted:?}"
                );
                assert_eq!(counted_seeks, seeks, "{range:?}, {wanted:?}: seeks");
                assert_eq!(counted_rows, rows, "{range:?}, {wanted:?}: rows");
            }
        }
    }

    /// IDs in a few regions and a few far ones, so terms and regions overlap
    /// often.
    fn id() -> impl Strategy<Value = u64> {
        prop_oneof![0..8u64 << 16, any::<u64>()]
    }

    /// Postings of up to four terms.
    fn postings() -> impl Strategy<Value = Vec<(u8, Vec<u64>)>> {
        prop::collection::btree_map(0..4u8, prop::collection::btree_set(id(), 1..40), 0..4)
            .prop_map(|terms| {
                terms
                    .into_iter()
                    .map(|(value, ids)| (value, ids.into_iter().collect()))
                    .collect()
            })
    }

    /// A bound on the values of [`tag`], all of them and one past.
    fn bound() -> impl Strategy<Value = Bound<u8>> {
        prop_oneof![
            Just(Bound::Unbounded),
            (0..5u8).prop_map(Bound::Included),
            (0..5u8).prop_map(Bound::Excluded),
        ]
    }

    fn prefix() -> impl Strategy<Value = String> {
        prop_oneof![
            Just(String::new()),
            (0..5u8).prop_map(|n| char::from(b'a' + n).to_string())
        ]
    }

    /// One commit's changes: postings added or removed, of [`tag`] terms and
    /// of their [`neighbour`]s, over few IDs so commits touch the same
    /// containers often.
    fn commit() -> impl Strategy<Value = Vec<PostingChange>> {
        let id = prop_oneof![
            (0..4u64).prop_map(|region| region << 16),
            (0..4u64).prop_map(|region| (region << 16) + 1),
            Just(u64::MAX),
        ];
        let change = (any::<bool>(), any::<bool>(), 0..4u8, id).prop_map(
            |(neighbouring, add, value, record_id)| {
                let term = if neighbouring {
                    neighbour(value)
                } else {
                    tag(value)
                };
                match add {
                    true => PostingChange::Add { term, record_id },
                    false => PostingChange::Remove { term, record_id },
                }
            },
        );
        prop::collection::vec(change, 0..24)
    }

    /// Confined reads by `reader` equal its full reads within the regions.
    fn check_reader<T: ReadTransaction>(
        reader: &IndexReader<'_, T>,
        regions: &Regions,
        ranges: &[TermRange],
    ) -> std::result::Result<(), TestCaseError> {
        for value in 0..5 {
            prop_assert_eq!(
                reader.postings_within(&tag(value), regions).unwrap(),
                reader.postings(&tag(value)).unwrap().within(regions)
            );
        }
        for range in ranges {
            let full = full_within(reader.terms(range.clone()).unwrap(), regions);
            let confined: Vec<_> = reader
                .terms_within(range.clone(), regions)
                .unwrap()
                .collect::<Result<_>>()
                .unwrap();
            prop_assert_eq!(confined, full, "{:?}", range);
        }
        Ok(())
    }

    proptest! {
        #[test]
        fn confined_reads_are_full_reads_within_the_regions(
            postings in postings(),
            neighbours in postings(),
            wanted in prop::collection::vec(id(), 0..12),
            lower in bound(),
            upper in bound(),
            prefix in prefix(),
        ) {
            let store = store_of_commits([changes(
                tagged(&postings).chain(
                    neighbours.iter().map(|(value, ids)| (neighbour(*value), ids.as_slice())),
                ),
                true,
            )]);
            let read = store.begin_read().unwrap();
            check_reader(&IndexReader::new(&read), &regions_of(wanted), &ranges(lower, upper, &prefix))?;
        }

        #[test]
        fn historical_confined_reads_are_full_reads_within_the_regions(
            commits in prop::collection::vec(commit(), 1..5),
            wanted in prop::collection::vec(id(), 0..12),
            lower in bound(),
            upper in bound(),
            prefix in prefix(),
        ) {
            let head = commits.len() as u64;
            let store = store_of_commits(commits);
            let read = store.begin_read().unwrap();
            let regions = regions_of(wanted);
            let ranges = ranges(lower, upper, &prefix);
            for target in 0..=head {
                check_reader(&IndexReader::at(&read, target), &regions, &ranges)?;
            }
            check_reader(&IndexReader::new(&read), &regions, &ranges)?;
        }
    }
}
