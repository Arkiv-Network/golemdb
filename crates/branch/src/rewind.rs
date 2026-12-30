//! Restore a previously published state in one writer. The target's own
//! changesets and root locators remain the basis for the next publication.

use golemdb_cells::Cells;
use golemdb_index::Index;
use golemdb_merkle::HashProvider;
use golemdb_pruning::Pruner;
use golemdb_storage::{ReadCursor, ReadTransaction, Store, WriteTransaction};

use crate::{
    BranchError, CommitId, Head, ROOTS, Result, Roots, head::put_head, head_roots, read_head_state,
    read_roots,
};

/// Returns whether publication moved the head. Dropping the writer on a
/// staging error rolls back both domains, including any completed batches.
pub(super) fn publish(
    store: &impl Store,
    hasher: &impl HashProvider,
    pruner: Option<&Pruner>,
    to: CommitId,
) -> Result<bool> {
    let mut tx = store.begin_write()?;
    let head = read_head_state(&tx)?;
    if to == head.commit_id {
        return Ok(false);
    }
    Pruner::validate_rewind(
        &tx,
        head.commit_id.get(),
        to.get(),
        oldest_root(&tx, head.commit_id)?,
        pruner.map(Pruner::config),
    )?;
    head_roots(&tx, &head, hasher)?;
    let roots = read_roots(&tx, to)?.ok_or(BranchError::MissingRoots(to.get()))?;
    let target = Head {
        commit_id: to,
        state_root: roots.state.hash(hasher),
        index_root: roots.index.hash(hasher),
    };
    // The target's successor committed these hashes. Check them before
    // replay removes that successor's lagged #roots cell.
    let (key, hashes) = target.roots_cell();
    let cells = Cells::new(hasher);
    if cells.get(&tx, &key)? != Some(hashes) {
        return Err(BranchError::InvalidRoots(to.get()));
    }

    golemdb_cells::history::rewind(&mut tx, to.get(), head.commit_id.get())?;
    golemdb_index::history::rewind(&mut tx, to.get(), head.commit_id.get())?;
    Pruner::rewind_versions(&mut tx, ROOTS, to.get())?;

    if cells.get(&tx, &key)?.is_some() {
        return Err(BranchError::RootsCellExists);
    }
    cells.validate_root(&tx, roots.state)?;
    Index::new(hasher).validate_root(&tx, roots.index)?;
    put_head(&mut tx, &target)?;
    if let Err(error) = tx.commit() {
        // A backend can report an error after making the commit durable.
        // Resolve it under exclusive management before reusing branch IDs.
        let actual = store
            .begin_read()
            .map_err(BranchError::from)
            .and_then(|tx| read_head_state(&tx));
        match actual {
            Ok(actual) if actual == target => return Ok(true),
            Ok(actual) if actual == head => return Err(error.into()),
            _ => return Err(BranchError::RecoveryRequired),
        }
    }
    Ok(true)
}

fn oldest_root(tx: &impl ReadTransaction, head: CommitId) -> Result<u64> {
    let (key, value) = tx
        .cursor(ROOTS, b"")?
        .next()?
        .ok_or(BranchError::MissingRoots(head.get()))?;
    let commit = u64::from_be_bytes(key.try_into().map_err(BranchError::InvalidRootsKey)?);
    if commit > head.get() || Roots::decode(&value).is_none() {
        return Err(BranchError::InvalidRoots(commit));
    }
    Ok(commit)
}
