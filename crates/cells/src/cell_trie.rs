use golemdb_merkle::{CheckedEdit, HashProvider, LeafRef, MerkleError, RootRef, Trie};
use golemdb_storage::{ReadTransaction, WriteTransaction};

use crate::{
    CELL_BRANCH_DOMAIN, CELL_LEAF_DOMAIN, CELL_TRIE_PATH_BYTES, CellError, CellKey, CellValue,
    CellValueChange, LiveRows, Result, tables,
};

/// A cell's routing path, `recordID || H(recordID || name)`. Only
/// [`CellTrie::path`] builds one, so every trie access is routed from a `CellKey`.
#[derive(Clone, Copy)]
struct CellPath([u8; CELL_TRIE_PATH_BYTES]);

/// Cell-specific routing, leaf hashing and recovery over branch-only storage.
pub(crate) struct CellTrie<'h, H: HashProvider> {
    trie: Trie<'h, H, CELL_TRIE_PATH_BYTES>,
    hasher: &'h H,
}

impl<'h, H: HashProvider> CellTrie<'h, H> {
    /// Configure branch storage and the cell branch domain using the caller's
    /// hash provider. This does not open a transaction or load a root.
    pub(crate) fn new(hasher: &'h H) -> Self {
        Self {
            trie: Trie::new(tables::CELL_TRIE, CELL_BRANCH_DOMAIN, hasher),
            hasher,
        }
    }

    /// Route a cell by its record ID, then by the hash of its record ID and
    /// name, so each record's cells share one subtree.
    fn path(&self, key: &CellKey) -> CellPath {
        let record_id = key.record_id().to_be_bytes();
        let digest = self.hasher.hash_parts(&[&record_id, key.name().as_bytes()]);
        let mut path = [0; CELL_TRIE_PATH_BYTES];
        path[..record_id.len()].copy_from_slice(&record_id);
        path[record_id.len()..].copy_from_slice(&digest);
        CellPath(path)
    }

    /// Construct a virtual leaf binding the complete routing path to the tagged
    /// cell value: `H(CELL_LEAF_DOMAIN || path || typeTag || value)`.
    /// No leaf row is written.
    fn leaf(&self, CellPath(path): CellPath, value: &CellValue) -> LeafRef<CELL_TRIE_PATH_BYTES> {
        LeafRef::new(
            path,
            self.hasher
                .hash_parts(&[&[CELL_LEAF_DOMAIN], &path, value.encoded_bytes()]),
        )
    }

    /// Set each cell's leaf to its `after` (`None` for absent) in one
    /// batched trie update, checking on the same traversal that the old leaf is
    /// its `before`. Returns the updated root. A mismatch is `RootMismatch`;
    /// the caller must abort the transaction on any error.
    pub(crate) fn set(
        &self,
        tx: &mut impl WriteTransaction,
        commit: u64,
        root: RootRef<CELL_TRIE_PATH_BYTES>,
        changes: &[CellValueChange],
    ) -> Result<RootRef<CELL_TRIE_PATH_BYTES>> {
        let hash = |path, value: &Option<CellValue>| {
            value.as_ref().map(|value| self.leaf(path, value).hash)
        };
        let edits = changes.iter().map(|change| {
            let path = self.path(&change.key);
            CheckedEdit {
                path: path.0,
                before: hash(path, &change.before),
                after: hash(path, &change.after),
            }
        });
        match self.trie.apply_with_check(tx, commit, root, edits) {
            Err(MerkleError::LeafMismatch) => Err(CellError::RootMismatch),
            result => Ok(result?),
        }
    }

    /// Validate a stored root against the transaction's snapshot.
    /// An empty root requires no live `Cell` row. A branch is validated at its
    /// root row only, without auditing its subtree or the `Cell` table. A
    /// singleton needs exactly one valid live `Cell` row that reconstructs its
    /// leaf.
    /// Historical singletons need historical cell data.
    pub(crate) fn validate_root(
        &self,
        tx: &impl ReadTransaction,
        root: RootRef<CELL_TRIE_PATH_BYTES>,
    ) -> Result<()> {
        match root {
            RootRef::Branch(_) => self.trie.validate_root(tx, root)?,
            RootRef::Empty => {
                if LiveRows::new(tx, Vec::new())?.next().transpose()?.is_some() {
                    return Err(CellError::RootMismatch);
                }
            }
            RootRef::Leaf(leaf) => {
                let mut rows = LiveRows::new(tx, Vec::new())?;
                let (key, value) = rows.next().transpose()?.ok_or(CellError::RootMismatch)?;
                if rows.next().transpose()?.is_some() {
                    return Err(CellError::RootMismatch);
                }
                let key = CellKey::decode(&key)?;
                let value = CellValue::parse(value)?;
                if self.leaf(self.path(&key), &value) != leaf {
                    return Err(CellError::RootMismatch);
                }
            }
        }
        Ok(())
    }
}
