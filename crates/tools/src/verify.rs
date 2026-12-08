//! Offline check of a database's head: its tries are rehashed and the `Cell`
//! and `Index` tables must match them row for row. Tries and tables only, not
//! every check opening the database makes.
//!
//! ```
//! use golemdb_storage::MemoryStore;
//! use golemdb_tools::verify::verify;
//!
//! // A store without a genesis is refused.
//! assert!(verify(&MemoryStore::new()).is_err());
//! ```

use golemdb_branch::{BranchError, head_roots, read_head_state};
use golemdb_cells::{CellError, Cells};
use golemdb_index::{Index, IndexError};
use golemdb_merkle::{Blake3Hasher, HashAlgorithm, HashProvider, Keccak256Hasher};
use golemdb_storage::{ReadTransaction, StorageError, Store};

use crate::superblock::{SuperblockError, hash_algorithm};

/// Why [`verify`] failed.
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    /// The store failed to read.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The store is not one this build reads.
    #[error(transparent)]
    Superblock(#[from] SuperblockError),
    /// The head or its roots are unreadable.
    #[error(transparent)]
    Branch(#[from] BranchError),
    /// The cells do not match the head's state root.
    #[error(transparent)]
    Cells(#[from] CellError),
    /// The index does not match the head's index root.
    #[error(transparent)]
    Index(#[from] IndexError),
}

/// Verify the head of `store`, returning its commit.
pub fn verify(store: &impl Store) -> Result<u64, VerifyError> {
    let read = store.begin_read()?;
    match hash_algorithm::<VerifyError>(&read)? {
        HashAlgorithm::Keccak256 => verify_with(&read, &Keccak256Hasher),
        HashAlgorithm::Blake3 => verify_with(&read, &Blake3Hasher),
    }
}

fn verify_with<H: HashProvider>(
    read: &impl ReadTransaction,
    hasher: &H,
) -> Result<u64, VerifyError> {
    let head = read_head_state(read)?;
    let roots = head_roots(read, &head, hasher)?;
    Cells::new(hasher).verify(read, roots.state)?;
    Index::new(hasher).verify(read, roots.index)?;
    Ok(head.commit_id.get())
}
