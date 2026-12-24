use golemdb_merkle::{HashProvider, RootRef};
use golemdb_pruning::{PruningError, Roots};
use golemdb_storage::{LOG, ReadTransaction, WriteTransaction};

use crate::{BranchError, CommitId, Head, Result};

/// Stage a commit's roots with its head; a row already there is
/// [`golemdb_storage::StorageError::AlreadyExists`].
pub(crate) fn put_roots(
    tx: &mut impl WriteTransaction,
    commit: CommitId,
    roots: &Roots,
) -> Result<()> {
    tx.insert(LOG, &Roots::key(commit.get()), &roots.encode())?;
    Ok(())
}

/// The roots `commit` published, if this store has them.
pub fn read_roots(tx: &impl ReadTransaction, commit: CommitId) -> Result<Option<Roots>> {
    Roots::read(tx, commit.get()).map_err(|error| match error {
        PruningError::Storage(error) => error.into(),
        _ => BranchError::InvalidRoots(commit.get()),
    })
}

/// The head's roots, from its roots row, checked against the head's hashes.
/// Only a head whose tries are both empty may lack the row.
pub fn head_roots(
    tx: &impl ReadTransaction,
    head: &Head,
    hasher: &impl HashProvider,
) -> Result<Roots> {
    let commit = head.commit_id.get();
    let Some(roots) = read_roots(tx, head.commit_id)? else {
        let empty = hasher.hash(&[]);
        if head.state_root == empty && head.index_root == empty {
            return Ok(Roots {
                state: RootRef::Empty,
                index: RootRef::Empty,
            });
        }
        return Err(BranchError::MissingRoots(commit));
    };
    if roots.state.hash(hasher) != head.state_root || roots.index.hash(hasher) != head.index_root {
        return Err(BranchError::InvalidRoots(commit));
    }
    Ok(roots)
}
