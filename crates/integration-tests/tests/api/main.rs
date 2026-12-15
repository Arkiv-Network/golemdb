mod facade;
mod facade_errors;
mod historical_get;
mod immutable_data;
mod immutable_genesis;
mod metadata;
mod opening;
mod opening_failure;
mod pricing;
mod pruning;
mod query_limits;
mod read_metering;
mod receipts;
mod write_metering;

/// The limits every query of these tests runs under, unless it tests them.
const LIMITS: golemdb_api::QueryLimits = golemdb_api::QueryLimits {
    max_query_depth: golemdb_api::QueryLimits::DEPTH_CEILING,
    max_query_limit: 100,
    max_sort_keys: 4,
};
