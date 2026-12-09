//! The storage seam: everything the evaluator and the sorting strategies
//! read of the index goes through [`PostingSource`], so query logic is
//! testable without a database.

use golemdb_index::{Bitmap, Index, IndexTerm, Regions, TermRange};
use golemdb_merkle::HashProvider;
use golemdb_storage::ReadTransaction;

/// Read access to the index's posting lists at one snapshot. Use the
/// snapshot the query's match set was evaluated at, so every read sees the
/// same state.
pub trait PostingSource {
    /// The record IDs indexed under `term`; empty when the term is absent.
    fn postings(&self, term: &IndexTerm) -> golemdb_index::Result<Bitmap>;

    /// The postings of every term in `range`, one bitmap per term, in
    /// ascending key order. Lazy: the range is read in one pass as the
    /// iterator advances.
    fn scan(
        &self,
        range: TermRange,
    ) -> golemdb_index::Result<impl Iterator<Item = golemdb_index::Result<Bitmap>>>;

    /// [`Self::postings`] confined to `regions`: the term's record IDs in
    /// them. Only the term's containers in those regions are read.
    fn postings_within(&self, term: &IndexTerm, regions: &Regions)
    -> golemdb_index::Result<Bitmap>;

    /// [`Self::scan`] with each term's postings confined to `regions`: one
    /// bitmap per term in `range`, in ascending key order, of its record IDs
    /// in them; a term with none there may be left out. Every term is still
    /// stepped; only its containers in those regions are read.
    fn scan_within(
        &self,
        range: TermRange,
        regions: &Regions,
    ) -> golemdb_index::Result<impl Iterator<Item = golemdb_index::Result<Bitmap>>>;
}

/// [`PostingSource`] over an [`Index`] at one read snapshot. Use one snapshot
/// for a whole query, so every leaf sees the same state.
pub(crate) struct IndexSource<'a, 'h, H: HashProvider, T: ReadTransaction> {
    index: &'a Index<'h, H>,
    tx: &'a T,
}

impl<'a, 'h, H: HashProvider, T: ReadTransaction> IndexSource<'a, 'h, H, T> {
    pub(crate) fn new(index: &'a Index<'h, H>, tx: &'a T) -> Self {
        Self { index, tx }
    }
}

impl<H: HashProvider, T: ReadTransaction> PostingSource for IndexSource<'_, '_, H, T> {
    fn postings(&self, term: &IndexTerm) -> golemdb_index::Result<Bitmap> {
        self.index.postings(self.tx, term)
    }

    fn scan(
        &self,
        range: TermRange,
    ) -> golemdb_index::Result<impl Iterator<Item = golemdb_index::Result<Bitmap>>> {
        let terms = self.index.terms(self.tx, range)?;
        Ok(terms.map(|entry| entry.map(|(_, bitmap)| bitmap)))
    }

    fn postings_within(
        &self,
        term: &IndexTerm,
        regions: &Regions,
    ) -> golemdb_index::Result<Bitmap> {
        self.index.postings_within(self.tx, term, regions)
    }

    fn scan_within(
        &self,
        range: TermRange,
        regions: &Regions,
    ) -> golemdb_index::Result<impl Iterator<Item = golemdb_index::Result<Bitmap>>> {
        let terms = self.index.terms_within(self.tx, range, regions)?;
        Ok(terms.map(|entry| entry.map(|(_, bitmap)| bitmap)))
    }
}
