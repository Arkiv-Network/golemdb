//! Item history over caller-owned storage transactions: per-item skip chains
//! through commit-keyed rows (see [`Chains`]).
//!
//! A change at c records the value immediately before c. The caller publishes
//! history and live state atomically, validates head/retention coverage before
//! resolving, and must abort after a mutation error. No method opens or
//! commits a transaction.

mod chain;
mod error;
mod read;

pub use chain::{Chains, Last, Link, MAX_NODE_LEN, Node, parse_change};
pub use error::{HistoryError, Result};
pub use read::ReadOperation;
