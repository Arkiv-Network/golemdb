//! Spec conformance: one module per section of golem-db's `docs/golemdb-api.md`,
//! grouped in a directory per chapter where a chapter has several.
//! Each test quotes the statement it checks.

mod api_shape;
mod branches;
mod data_model;
mod errors;
mod query;
mod receipts;
mod records;
