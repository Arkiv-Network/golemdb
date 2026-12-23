use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    time::Instant,
};

use golemdb_immutable_data::{
    ImmutableDataStorage, ImmutableDataStorageError as DataError, metadata,
};
use golemdb_merkle::HashProvider;
use golemdb_pruning::{MAX_BATCH_ROWS, Pruner};
use golemdb_storage::{Store, WriteTransaction};

use crate::{
    BranchError, CommitId, Result, SealedCommit,
    head::{Head, advance_head, read_head_state},
    immutable::{ImmutableSegments, ImmutableStaging},
    manager::ImmutableWriter,
    roots::Roots,
};

/// Stage and commit a sealed commit. With `writer`, held through outcome
/// resolution, also append and sync its immutable rows.
#[allow(clippy::too_many_arguments)]
pub(crate) fn publish(
    store: &impl Store,
    mut writer: Option<&mut ImmutableWriter>,
    origin: CommitId,
    sealed: &SealedCommit,
    staged: &ImmutableStaging,
    segments: &ImmutableSegments,
    hasher: &impl HashProvider,
    pruner: Option<&Pruner>,
) -> Result<CommitId> {
    if writer
        .as_ref()
        .is_some_and(|writer| writer.recovery_required)
    {
        return Err(BranchError::RecoveryRequired);
    }
    let mut tx = store.begin_write()?;
    // Set once files may change.
    let mut before = None;
    let staging = catch_unwind(AssertUnwindSafe(|| -> Result<()> {
        // Checked before replaying, so a lost race does no work; `advance_head`
        // checks again with the head it publishes.
        let head = read_head_state(&tx)?;
        if head.commit_id != origin {
            return Err(BranchError::Conflict);
        }
        stage(&mut tx, origin, sealed, hasher, pruner, segments)?;
        if let Some(writer) = writer.as_deref_mut() {
            before = Some(head);
            writer.recovery_required = true;
            append(
                &mut tx,
                &mut writer.storage,
                origin,
                sealed,
                staged,
                segments,
            )?;
        }
        Ok(())
    }));
    let attempted_commit = matches!(staging, Ok(Ok(())));
    let outcome = match staging {
        Ok(Ok(())) => tx.commit().map_err(Into::into),
        // Dropping the transaction releases the store writer `resolve` takes.
        Ok(Err(error)) => {
            drop(tx);
            Err(error)
        }
        // Drop it outside unwinding so backend mutexes are not poisoned;
        // `recovery_required` stays set until reopen.
        Err(panic) => {
            drop(tx);
            resume_unwind(panic);
        }
    };
    let (Some(writer), Some(before)) = (writer, before) else {
        return outcome.map(|()| sealed.commit_id);
    };
    let failure = match outcome {
        Ok(()) => {
            writer.recovery_required = false;
            if pruner.is_some() {
                delete_pruned_files(store, &mut writer.storage, sealed.commit_id);
            }
            return Ok(sealed.commit_id);
        }
        Err(failure) => failure,
    };
    match resolve(
        store,
        &mut writer.storage,
        &before,
        sealed,
        staged,
        attempted_commit,
    ) {
        Ok(committed) => {
            writer.recovery_required = false;
            if committed {
                Ok(sealed.commit_id)
            } else {
                Err(failure)
            }
        }
        Err(recovery) => Err(BranchError::PublicationRecovery {
            publication: Box::new(failure),
            recovery: Box::new(recovery),
        }),
    }
}

fn stage(
    tx: &mut impl WriteTransaction,
    origin: CommitId,
    sealed: &SealedCommit,
    hasher: &impl HashProvider,
    pruner: Option<&Pruner>,
    segments: &ImmutableSegments,
) -> Result<()> {
    for (table, rows) in &sealed.writes {
        // `rows` is in key order, and this commit's version keys sort last.
        let versioned = golemdb_cells::tables::VERSIONED.contains(table)
            || golemdb_index::tables::VERSIONED.contains(table);
        for (key, value) in rows {
            match value {
                Some(value) if versioned => tx.append(*table, key, value)?,
                Some(value) => tx.put(*table, key, value)?,
                None => {
                    tx.delete(*table, key)?;
                }
            }
        }
    }
    // Pre-images and history bitmaps were computed at seal. Replay them with
    // live state; a retry must not record the same changes a second time.
    let roots = Roots {
        state: sealed.cells.root,
        index: sealed.index.root,
    };
    if let Some(pruner) = pruner {
        let started = Instant::now();
        let commit = sealed.commit_id.get();
        let superseded = (sealed.cells.superseded.iter())
            .chain(&sealed.index.superseded)
            .map(|(table, key)| (*table, key.as_slice()));
        pruner.register_tries(tx, commit, superseded)?;
        pruner.sweep_tries(tx, commit)?;
        pruner.sweep_history(tx, commit)?;
        pruner.prune_commit_keyed_rows(tx, crate::ROOTS, commit)?;
        for (name, segment) in segments.names_and_ids() {
            let cutoff = pruner.config().segment_retention(name).cutoff(commit);
            let floor = metadata::raise_floor(tx, segment, cutoff)?;
            metadata::prune(tx, segment, floor, MAX_BATCH_ROWS)?;
        }
        tracing::info!(
            commit_id = commit,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "pruning staged"
        );
    }
    // Publishes `origin + 1`, the commit seal wrote these rows under.
    advance_head(tx, origin, &roots, hasher)?;
    Ok(())
}

/// Append staged rows, bind their keys and record their ranges, then sync.
fn append(
    tx: &mut impl WriteTransaction,
    storage: &mut ImmutableDataStorage,
    origin: CommitId,
    sealed: &SealedCommit,
    staged: &ImmutableStaging,
    segments: &ImmutableSegments,
) -> Result<()> {
    let started = Instant::now();
    for (id, batch) in staged.batches() {
        let name = segments.by_id(id).schema.name();
        if metadata::end_ordinal_at(tx, id, origin.get())? != batch.first_ordinal
            || storage.end_ordinal(name)? != batch.first_ordinal
        {
            return Err(DataError::Corrupt(
                "staged ordinal disagrees with published or physical end",
            )
            .into());
        }
        for (offset, (key, row)) in batch.rows.iter().enumerate() {
            let ordinal = storage.append(name, sealed.commit_id.get(), row)?;
            if ordinal != batch.first_ordinal + offset as u64 {
                return Err(
                    DataError::Corrupt("physical ordinal changed during publication").into(),
                );
            }
            if let Some(key) = key {
                metadata::bind_key(tx, id, *key, ordinal)?;
            }
        }
        metadata::record_commit_range(
            tx,
            id,
            sealed.commit_id.get(),
            batch.first_ordinal..batch.end()?,
        )?;
    }
    let rotated = storage.advance_shards(tx, origin.get(), sealed.commit_id.get())?;
    if rotated || !staged.is_empty() {
        storage.sync()?;
        tracing::info!(
            commit_id = sealed.commit_id.get(),
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "immutable_data write and sync completed"
        );
    }
    Ok(())
}

/// Delete files before each segment's published floor. Failures are only
/// logged: files they leave wait at most for the next span or reopen.
fn delete_pruned_files(
    store: &impl Store,
    storage: &mut ImmutableDataStorage,
    commit_id: CommitId,
) {
    let started = Instant::now();
    let deleted = store
        .begin_read()
        .map_err(BranchError::from)
        .and_then(|tx| Ok(storage.delete_pruned_files(&tx, commit_id.get())?));
    match deleted {
        Ok(0) => {}
        Ok(files) => tracing::info!(
            commit_id = commit_id.get(),
            files,
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "pruned immutable files deleted"
        ),
        Err(error) => tracing::warn!(
            commit_id = commit_id.get(),
            %error,
            "deleting pruned immutable files failed"
        ),
    }
}

/// Whether a failed publication was committed after all; if not, recover files.
fn resolve(
    store: &impl Store,
    storage: &mut ImmutableDataStorage,
    before: &Head,
    sealed: &SealedCommit,
    staged: &ImmutableStaging,
    attempted_commit: bool,
) -> Result<bool> {
    // Dropping/consuming the first transaction released its writer.
    // Reacquire exclusivity before resolving an uncertain outcome.
    let tx = store.begin_write()?;
    let actual = read_head_state(&tx)?;
    let expected = Head {
        commit_id: sealed.commit_id,
        state_root: sealed.state_root,
        index_root: sealed.index_root,
    };
    if attempted_commit && actual == expected {
        for (id, batch) in staged.batches() {
            if metadata::commit_range(&tx, id, sealed.commit_id.get())?
                != Some(batch.first_ordinal..batch.end()?)
            {
                return Err(BranchError::RecoveryRequired);
            }
            // A key staged twice is bound to its last row.
            let bound: BTreeMap<_, _> = batch
                .rows
                .iter()
                .enumerate()
                .filter_map(|(offset, (key, _))| {
                    key.map(|key| (key, batch.first_ordinal + offset as u64))
                })
                .collect();
            for (key, ordinal) in bound {
                if metadata::ordinal_for_key(&tx, id, key)? != Some(ordinal) {
                    return Err(BranchError::RecoveryRequired);
                }
            }
        }
        Ok(true)
    } else if actual == *before {
        let head = before.commit_id.get();
        storage.recover(&tx, head)?;
        Ok(false)
    } else {
        Err(BranchError::RecoveryRequired)
    }
}
