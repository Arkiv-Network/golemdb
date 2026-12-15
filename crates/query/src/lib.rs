//! Queries over committed state: [`Queries::query`] and [`Queries::count`].
//!
//! A [`QueryRequest`] describes a query; counting takes a [`Filter`] directly.
//! Both calls receive an explicit [`Budget`] separately. Leaves are typed:
//! `amount = EqValue::of(marker::I32, 100)` reads only the `i32` run of `amount`,
//! so a cell of another type under the same
//! name is treated as absent. Only attribute cells are indexed, so only they match.
//!
//! Queries select the committed head (`None`) or a named commit before admission.
//! The selected snapshot supplies the pricing head, index reads and materialized
//! records, including on failure. Non-head historical reads remain unsupported.
//! Report variants retain that context for API receipts. Explicit budgets are
//! accepted but not enforced yet. Filter evaluation uses a private index seam.
//!
//! Callers reach queries through `golemdb_api::Database`, which builds its
//! [`Queries`] over the store its branch manager writes through:
//!
//! ```
//! use golemdb_api::{
//!     Api, CellLimits, CellNameRef, CellValue, Database, EqValue, Filter, Genesis,
//!     HashAlgorithm, QueryLimits, QueryOp, ReadTarget, RecordKey, RecordOp, marker::Str,
//! };
//!
//! let limits = CellLimits { max_cell_name_len: 32, max_str_len: 64, max_bytes_len: 64 };
//! let db = Database::open_memory(&Genesis::new(
//!     HashAlgorithm::Keccak256,
//!     limits,
//!     golemdb_api::RecordLimits { max_cells: 100, max_indexed_cells: 100 },
//!     0,
//!     None,
//!     golemdb_api::PricingConfig::zero(),
//! ))?;
//!
//! let key = RecordKey([1; 32]);
//! let branch = db.begin()?;
//! db.create(
//!     branch,
//!     RecordOp::create(key, golemdb_api::Budget::Limited(u64::MAX)).attribute("color", CellValue::from_str("blue")),
//! ).into_result()?;
//! db.commit(branch)?;
//!
//! let filter = Filter::Eq {
//!     field: CellNameRef::parse_user(b"color", 32)?.into(),
//!     value: EqValue::of(Str, "blue"),
//! };
//! let query_limits = QueryLimits { max_query_depth: 8, max_query_limit: 100, max_sort_keys: 2 };
//! let page = db.query(None, QueryOp::from_filter(filter, query_limits, golemdb_api::Budget::Limited(u64::MAX))).into_result()?;
//! assert_eq!(page.records, [db.get(ReadTarget::Head, RecordOp::get(key, golemdb_api::Budget::Limited(u64::MAX))).into_result()?]);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod cell_source;
mod error;
mod eval;
#[cfg(test)]
mod fakes;
mod model;
mod plan;
mod posting_source;
mod queries;
mod sorting;

pub use cell_source::CellSource;
pub use error::{QueryError, Result};
pub use golemdb_metering::Budget;
pub use model::{
    Bounds, Direction, EqValue, ExistsType, Filter, InValues, QueryPage, QueryRequest, SortKey,
    ValuesError,
};
pub use posting_source::PostingSource;
pub use queries::{Queries, QueryLimits};
pub use sorting::{FetchAndSort, SortLevel, SortPlan, SortingStrategy, Window};
