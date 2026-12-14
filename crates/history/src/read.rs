use golemdb_storage::Table;

/// Upcoming read operation. Callbacks can inspect or reject it before it runs.
/// A historical read reports each change row it follows as a `Lookup` of the
/// log table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOperation {
    Lookup(Table),
    /// Includes attempted exhaustion/out-of-range probes.
    Advance(Table),
}
