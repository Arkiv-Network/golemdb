//! [`Queries`]: `query` and `count` over committed state.
//!
//! Checks run in this order:
//!
//! 1. Open one storage snapshot and select its head. A requested commit other
//!    than that head is rejected; historical queries are not implemented yet.
//! 2. `query` only: reject a `limit` of 0 or above `max_query_limit`.
//! 3. Admit the filter, then, for `query`, the sort: no more keys than
//!    `max_sort_keys`, then each key's name, in order. Evaluate the filter,
//!    order its matches with the sorting strategy when the query sorts, and
//!    materialize the page's records from the same snapshot: past the first
//!    `offset` matches, at most `limit`, or with no limit `max_query_limit`.
//!    Explicit budgets are not enforced yet.
//!
//! Report variants retain the selected snapshot's head even on failure,
//! including unavailable history and invalid requests. If snapshot/head
//! selection itself fails, there is no pricing commit to report.

use golemdb_branch::CommitId;
use golemdb_cells::CellReader;
use golemdb_index::Index;
use golemdb_merkle::HashProvider;
use golemdb_record::{CommittedRead, Effects, Outcome, RecordError, read_committed_by_id};
use golemdb_storage::Store;

use crate::{
    Budget, FetchAndSort, Filter, QueryError, QueryPage, QueryRequest, Result, SortPlan,
    SortingStrategy, Window, eval::match_set, plan::Plan, posting_source::IndexSource,
};

/// Query facade over the committed state of a store. Pending branch work is
/// never visible to a query. To see what a branch manager commits, pass a
/// clone of the store handle it writes, sharing its state, and its hasher.
/// Sorted queries are ordered by the [`SortingStrategy`] `O`.
#[derive(Clone)]
pub struct Queries<S, H, O = FetchAndSort> {
    store: S,
    hasher: H,
    sorting: O,
}

impl<S: Store, H: HashProvider, O: SortingStrategy> Queries<S, H, O> {
    /// `sorting` orders the matches of a query that sorts. Every strategy
    /// returns the same records; they differ in what they read.
    pub fn new(store: S, hasher: H, sorting: O) -> Self {
        Self {
            store,
            hasher,
            sorting,
        }
    }

    /// The records matching `request`'s filter at `commit` (`None` for the head),
    /// in query order, projected as `get` projects: past the first `offset`
    /// of them, the first `limit`, or with no limit the first
    /// `max_query_limit`, while `total_matched` counts every match. Query
    /// order is the first sort key's, as [`SortKey`](crate::SortKey)
    /// describes, records it ties in each next key's order, and record ID
    /// order after the last or with no sort. The next page's offset is this
    /// one plus the records returned; an offset past the last match gives an
    /// empty page. A `limit` of 0 fails as [`QueryError::InvalidQuery`]; one
    /// above `max_query_limit`, a filter deeper than `max_query_depth`, or
    /// more sort keys than `max_sort_keys`, as [`QueryError::LimitExceeded`],
    /// each cap from `limits`. The budget is not enforced yet. Use
    /// [`Self::query_report`] to retain the execution context on failure.
    pub fn query(
        &self,
        commit: Option<CommitId>,
        request: QueryRequest,
        limits: QueryLimits,
        budget: Budget,
    ) -> Result<QueryPage> {
        self.query_report(commit, request, limits, budget).result
    }

    /// Execute [`Self::query`] while retaining its pricing commit for receipts.
    pub fn query_report(
        &self,
        commit: Option<CommitId>,
        request: QueryRequest,
        limits: QueryLimits,
        _budget: Budget,
    ) -> Outcome<QueryPage, QueryError> {
        self.read_report(commit, |snapshot, head| {
            let page_size = page_size(request.limit, limits.max_query_limit)?;
            let plan = Plan::admit(&request.filter, limits.max_depth())?;
            let sort = SortPlan::admit(&request.sort, limits.max_sort_keys())?;
            let index = Index::new(&self.hasher);
            let postings = IndexSource::new(&index, snapshot);
            let matches = match_set(&postings, plan)?;
            let cells = CellReader::new(snapshot);
            let offset = request.offset.unwrap_or(0);
            let ids = match &sort {
                None => matches.iter_skipping(offset).take(page_size).collect(),
                Some(sort) => {
                    let window = Window { offset, page_size };
                    self.sorting
                        .sorted_page(&postings, &cells, &matches, sort, window)?
                }
            };
            let records = ids
                .into_iter()
                .map(|id| read_committed_by_id(&cells, id, request.projection.as_deref()))
                .collect::<golemdb_record::Result<_>>()?;
            Ok(QueryPage {
                records,
                total_matched: request.with_total.then(|| matches.treemap().len()),
                evaluated_at: head,
            })
        })
    }

    /// The size of the filter's match set at `commit` (`None` for the head),
    /// which `max_query_limit` does not cap. A filter deeper than the
    /// `max_query_depth` of `limits` fails as [`QueryError::LimitExceeded`].
    /// The budget is not enforced yet. Use [`Self::count_report`] to retain
    /// the execution context on failure.
    pub fn count(
        &self,
        commit: Option<CommitId>,
        filter: Filter,
        limits: QueryLimits,
        budget: Budget,
    ) -> Result<u64> {
        self.count_report(commit, filter, limits, budget).result
    }

    /// Execute [`Self::count`] while retaining its pricing commit for receipts.
    pub fn count_report(
        &self,
        commit: Option<CommitId>,
        filter: Filter,
        limits: QueryLimits,
        _budget: Budget,
    ) -> Outcome<u64, QueryError> {
        self.read_report(commit, |snapshot, _| {
            let plan = Plan::admit(&filter, limits.max_depth())?;
            let index = Index::new(&self.hasher);
            Ok(match_set(&IndexSource::new(&index, snapshot), plan)?
                .treemap()
                .len())
        })
    }

    fn read_report<T>(
        &self,
        commit: Option<CommitId>,
        operation: impl FnOnce(&S::Read<'_>, CommitId) -> Result<T>,
    ) -> Outcome<T, QueryError> {
        let context = match self
            .store
            .begin_read()
            .map_err(RecordError::from)
            .and_then(CommittedRead::new)
        {
            Ok(context) => context,
            Err(error) => {
                return Outcome::new(Err(error.into()), None, Effects::default());
            }
        };
        let head = context.head();
        // Keep query/count head-only until their index and cell sources support history.
        if let Some(requested) = commit
            && requested != head
        {
            return Outcome::new(
                Err(QueryError::CommitUnavailable { requested, head }),
                Some(head),
                Effects::default(),
            );
        }
        Outcome::new(
            operation(context.transaction(), head),
            Some(head),
            Effects::default(),
        )
        .with_evaluated_at(head)
    }
}

/// Caps on what one query may ask for, each failing as
/// [`QueryError::LimitExceeded`], naming the cap. `None` sets no cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryLimits {
    /// How many `And` / `Or` / `Not` levels a filter nests (a leaf adds
    /// none): a deeper one fails at admission. No cap, or one above
    /// [`Self::DEPTH_CEILING`], holds as the ceiling.
    pub max_query_depth: Option<u32>,
    /// How many records a query returns, and so its `limit`: a larger limit
    /// fails. A query with no limit that matches more still runs, and returns
    /// the first `max_query_limit` matches in query order past its `offset`;
    /// the others are not read. With no cap, any limit holds, and a query
    /// with none returns every match past its offset.
    pub max_query_limit: Option<u32>,
    /// How many keys a query sorts by: more fail at admission.
    pub max_sort_keys: Option<u32>,
}

impl QueryLimits {
    /// The deepest filter any `max_query_depth` admits. Admission and
    /// evaluation recurse once per level, so a deep enough filter would
    /// overflow the stack, aborting the process; filters this deep are known
    /// to fit it.
    pub const DEPTH_CEILING: u32 = 64;

    /// [`Self::DEPTH_CEILING`] levels, 100 records and 4 sort keys.
    pub const STANDARD: Self = Self {
        max_query_depth: Some(Self::DEPTH_CEILING),
        max_query_limit: Some(100),
        max_sort_keys: Some(4),
    };

    /// Caps of `max_query_depth`, `max_query_limit` and `max_sort_keys`, each
    /// a number or `None` for no cap.
    pub fn new(
        max_query_depth: impl Into<Option<u32>>,
        max_query_limit: impl Into<Option<u32>>,
        max_sort_keys: impl Into<Option<u32>>,
    ) -> Self {
        Self {
            max_query_depth: max_query_depth.into(),
            max_query_limit: max_query_limit.into(),
            max_sort_keys: max_sort_keys.into(),
        }
    }

    /// The depth cap admission applies: `max_query_depth`, held to
    /// [`Self::DEPTH_CEILING`].
    fn max_depth(self) -> u32 {
        self.max_query_depth
            .map_or(Self::DEPTH_CEILING, |depth| depth.min(Self::DEPTH_CEILING))
    }

    /// The sort key cap admission applies.
    fn max_sort_keys(self) -> u32 {
        self.max_sort_keys.unwrap_or(u32::MAX)
    }
}

/// How many records a page holds at most: the query's `limit`, which must
/// be at least 1 and at most `max_query_limit`; with no limit,
/// `max_query_limit`, or every match with no cap.
fn page_size(limit: Option<u64>, max_query_limit: Option<u32>) -> Result<usize> {
    match (limit, max_query_limit) {
        (Some(0), _) => Err(QueryError::InvalidQuery {
            reason: "`limit` must be at least 1",
        }),
        (Some(limit), Some(max)) if limit > u64::from(max) => Err(QueryError::LimitExceeded {
            limit: "query limit",
            max,
        }),
        (Some(limit), _) => Ok(usize::try_from(limit).unwrap_or(usize::MAX)),
        (None, Some(max)) => Ok(max as usize),
        (None, None) => Ok(usize::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_no_limit_a_page_holds_up_to_the_page_size() {
        assert_eq!(page_size(None, Some(100)).unwrap(), 100);
    }

    #[test]
    fn a_limit_up_to_the_page_size_sizes_the_page() {
        for limit in [1, 99, 100] {
            assert_eq!(page_size(Some(limit), Some(100)).unwrap(), limit as usize);
        }
    }

    #[test]
    fn a_limit_above_the_page_size_exceeds_it() {
        for limit in [101, u64::from(u32::MAX) + 1, u64::MAX] {
            assert!(
                matches!(
                    page_size(Some(limit), Some(100)),
                    Err(QueryError::LimitExceeded {
                        limit: "query limit",
                        max: 100
                    })
                ),
                "{limit}"
            );
        }
    }

    #[test]
    fn a_limit_of_zero_is_an_invalid_query() {
        for max_query_limit in [Some(0), Some(100), None] {
            assert!(
                matches!(
                    page_size(Some(0), max_query_limit),
                    Err(QueryError::InvalidQuery { .. })
                ),
                "{max_query_limit:?}"
            );
        }
    }

    #[test]
    fn with_no_cap_any_limit_holds() {
        assert_eq!(page_size(None, None).unwrap(), usize::MAX);
        assert_eq!(page_size(Some(u64::MAX), None).unwrap(), usize::MAX);
    }
}
