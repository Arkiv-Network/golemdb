use crate::{Result, StorageError};

/// Logical table name, created on the first `put` or `insert`.
///
/// Backends may use native tables or isolated key prefixes. Names must be
/// nonempty and contain no NUL bytes. Constants need no registration.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Table(pub &'static str);

impl Table {
    /// Check the shared table-name contract before a backend accesses storage.
    pub fn validate(self) -> Result<()> {
        if self.0.is_empty() || self.0.contains('\0') {
            return Err(StorageError::InvalidTableName(self));
        }
        Ok(())
    }
}

/// The rows each commit writes, of every [`kind`], keyed by [`log_key`]: a
/// commit's rows sit in one region, so each commit appends to the table.
/// Rows are read by point gets; pruning deletes them in key order, by kind.
pub const LOG: Table = Table("Log");

/// Kinds of [`LOG`] rows, the byte after the commit in their key. Persisted:
/// never renumber.
pub mod kind {
    /// A cell's change. Key rest: the cell's `Cell` key. Value: the change's
    /// links, then the cell's pre-image (empty: absent).
    pub const CELL_CHANGE: u8 = 0;
    /// A container's change. Key rest: the container's `Index` key. Value: as
    /// for [`CELL_CHANGE`].
    pub const INDEX_CHANGE: u8 = 1;
    /// The commit's roots. Key rest: empty. Value: the two roots, as the
    /// pruning crate's `Roots` encodes them.
    pub const ROOTS: u8 = 2;
    /// A cell trie branch. Key rest: its route. Value: the branch.
    pub const CELL_TRIE: u8 = 3;
    /// An index trie branch. Key rest: its route. Value: the branch.
    pub const INDEX_TRIE: u8 = 4;
    /// Kinds below this are history: a commit's rows of them go after the
    /// history floor passes it, its trie rows after no retained root reaches
    /// them.
    pub const HISTORY_END: u8 = CELL_TRIE;
}

/// Bytes a [`log_key`] puts before `rest`: the big-endian commit and the kind.
pub const LOG_PREFIX_LEN: usize = size_of::<u64>() + 1;

/// Key of a [`LOG`] row: `commit ‖ kind ‖ rest`. A commit's rows are
/// contiguous, and within them each kind's rows.
pub fn log_key(commit: u64, kind: u8, rest: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(LOG_PREFIX_LEN + rest.len());
    key.extend_from_slice(&commit.to_be_bytes());
    key.push(kind);
    key.extend_from_slice(rest);
    key
}

/// The commit, kind and rest of a [`log_key`]; `None` for a key too short to
/// be one.
pub fn split_log_key(key: &[u8]) -> Option<(u64, u8, &[u8])> {
    let (commit, rest) = key.split_first_chunk::<8>()?;
    let (kind, rest) = rest.split_first()?;
    Some((u64::from_be_bytes(*commit), *kind, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The kinds are persisted: a commit's change rows sort before its roots
    /// row, and that before its trie rows.
    #[test]
    fn kinds_are_pinned() {
        assert_eq!(
            [
                kind::CELL_CHANGE,
                kind::INDEX_CHANGE,
                kind::ROOTS,
                kind::CELL_TRIE,
                kind::INDEX_TRIE,
            ],
            [0, 1, 2, 3, 4]
        );
        assert_eq!(kind::HISTORY_END, kind::CELL_TRIE);
    }

    #[test]
    fn log_keys_split_back() {
        let key = log_key(7, kind::ROOTS, b"rest");
        assert_eq!(key.len(), LOG_PREFIX_LEN + 4);
        assert_eq!(split_log_key(&key), Some((7, kind::ROOTS, &b"rest"[..])));
        assert_eq!(
            split_log_key(&key[..LOG_PREFIX_LEN]),
            Some((7, kind::ROOTS, &[][..]))
        );
        assert_eq!(split_log_key(&key[..LOG_PREFIX_LEN - 1]), None);
    }
}
