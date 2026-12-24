use golemdb_cells::CELL_TRIE_PATH_BYTES;
use golemdb_index::INDEX_TRIE_PATH_BYTES;
use golemdb_merkle::{BRANCH_ROOT_BYTES, HASH_BYTES, RootRef};
use golemdb_storage::{LOG, ReadTransaction, kind, log_key};

use crate::{PruningError, Result};

/// One commit's two roots, as locators: a branch's hash, commit and reach, or
/// a singleton's hash and path. Each commit stores them in its
/// `Log[commit ‖ ROOTS]` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Roots {
    /// The cell trie's root.
    pub state: RootRef<CELL_TRIE_PATH_BYTES>,
    /// The index trie's root.
    pub index: RootRef<INDEX_TRIE_PATH_BYTES>,
}

impl Roots {
    /// The `Log` key of `commit`'s roots row.
    pub fn key(commit: u64) -> Vec<u8> {
        log_key(commit, kind::ROOTS, &[])
    }

    /// The roots `commit` stored, if its row is there; a malformed row is
    /// invalid metadata.
    pub fn read(tx: &impl ReadTransaction, commit: u64) -> Result<Option<Self>> {
        (tx.get(LOG, &Self::key(commit))?)
            .map(|bytes| {
                Self::decode(&bytes).ok_or(PruningError::InvalidMetadata("malformed roots row"))
            })
            .transpose()
    }

    /// `len(state) ‖ state ‖ index`, each root as [`RootRef::encode`] writes it.
    pub fn encode(&self) -> Vec<u8> {
        // A state root is at most a leaf's `hash ‖ path` or a branch's
        // `hash ‖ commit ‖ reach`. Either fits the length byte.
        const { assert!(HASH_BYTES + CELL_TRIE_PATH_BYTES <= u8::MAX as usize) };
        const { assert!(BRANCH_ROOT_BYTES <= u8::MAX as usize) };
        let state = self.state.encode();
        [&[state.len() as u8][..], &state, &self.index.encode()].concat()
    }

    /// Reverse [`Roots::encode`]; `None` for malformed bytes.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (len, rest) = bytes.split_first()?;
        let (state, index) = rest.split_at_checked(*len as usize)?;
        Some(Self {
            state: RootRef::decode(state).ok()?,
            index: RootRef::decode(index).ok()?,
        })
    }

    /// The oldest commit of a row either trie reaches: `commit`, the roots'
    /// own, if neither has rows.
    pub fn reach(&self, commit: u64) -> u64 {
        (self.state.reach().into_iter().chain(self.index.reach()))
            .min()
            .unwrap_or(commit)
    }
}
