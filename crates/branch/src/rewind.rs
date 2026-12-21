//! Restore a previously published state in one writer. The target's own
//! changesets and root locators remain the basis for the next publication.

use golemdb_cells::Cells;
use golemdb_index::Index;
use golemdb_merkle::HashProvider;
use golemdb_pruning::Pruner;
use golemdb_storage::{ReadCursor, ReadTransaction, Store, WriteTransaction};

use crate::{
    BranchError, CommitId, Head, ROOTS, Result, Roots, head::put_head, head_roots,
    manager::ImmutableWriter, read_head_state, read_roots,
};

/// Returns whether publication moved the head. Dropping the writer on a
/// staging error rolls back every domain, including any completed batches.
/// Files are shortened only after the lower head and metadata are durable.
pub(super) fn publish(
    store: &impl Store,
    hasher: &impl HashProvider,
    pruner: Option<&Pruner>,
    mut immutable: Option<&mut ImmutableWriter>,
    to: CommitId,
) -> Result<bool> {
    let mut tx = store.begin_write()?;
    let head = read_head_state(&tx)?;
    if let Some(writer) = immutable.as_mut()
        && writer.recovery_required
    {
        // A same-target retry must finish interrupted cleanup before returning.
        recover(writer, &tx, &head, hasher)?;
    }
    if to == head.commit_id {
        return Ok(false);
    }
    let mut retained_from = oldest_root(&tx, head.commit_id)?;
    if let Some(writer) = &immutable {
        retained_from = retained_from.max(writer.storage.rewind_floor(&tx, head.commit_id.get())?);
    }
    Pruner::validate_rewind(
        &tx,
        head.commit_id.get(),
        to.get(),
        retained_from,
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
    let truncations = match &immutable {
        Some(writer) => writer.storage.rewind_metadata(&mut tx, to.get())?,
        None => Vec::new(),
    };

    if cells.get(&tx, &key)?.is_some() {
        return Err(BranchError::RootsCellExists);
    }
    cells.validate_root(&tx, roots.state)?;
    Index::new(hasher).validate_root(&tx, roots.index)?;
    put_head(&mut tx, &target)?;
    if let Some(writer) = immutable.as_mut() {
        writer.recovery_required = true;
        writer.storage.set_recovery_required(true);
    }
    let Err(error) = tx.commit() else {
        // The manager still holds exclusive publication rights. The staged
        // boundaries are durable, so only segments that lost rows need work.
        if let Some(writer) = immutable {
            truncate(writer, truncations).map_err(|source| BranchError::RewindRecovery {
                commit: to,
                source: Box::new(source),
            })?;
            writer.storage.set_recovery_required(false);
            writer.recovery_required = false;
        }
        return Ok(true);
    };

    // A commit error may still mean publication succeeded. Reacquire the store
    // writer, validate durable head/roots, and keep it through physical cleanup.
    let resolved = (|| {
        let tx = store.begin_write()?;
        let actual = read_head_state(&tx)?;
        head_roots(&tx, &actual, hasher)?;
        Ok::<_, BranchError>((tx, actual))
    })();
    let (tx, actual) = resolved.map_err(|_| BranchError::RecoveryRequired)?;
    if actual == target {
        if let Some(writer) = immutable {
            recover(writer, &tx, &actual, hasher)?;
        }
        return Ok(true);
    }
    if actual == head {
        // Confirmed abort: staging never touched the files, so they still match
        // the old head. Preserve existing branches and allow reads to resume.
        if let Some(writer) = immutable {
            writer.recovery_required = false;
            writer.storage.set_recovery_required(false);
        }
        return Err(error.into());
    }
    Err(BranchError::RecoveryRequired)
}

fn truncate(writer: &mut ImmutableWriter, truncations: Vec<(String, u64)>) -> Result<()> {
    if truncations.is_empty() {
        return Ok(());
    }
    for (segment, end) in truncations {
        writer.storage.truncate(&segment, end)?;
    }
    writer.storage.sync()?;
    Ok(())
}

fn recover(
    writer: &mut ImmutableWriter,
    tx: &impl ReadTransaction,
    head: &Head,
    hasher: &impl HashProvider,
) -> Result<()> {
    let result = (|| {
        head_roots(tx, head, hasher)?;
        writer.storage.recover(tx, head.commit_id.get())?;
        Ok::<_, BranchError>(())
    })();
    result.map_err(|source| BranchError::RewindRecovery {
        commit: head.commit_id,
        source: Box::new(source),
    })?;
    writer.recovery_required = false;
    Ok(())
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
