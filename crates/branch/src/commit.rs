use std::{
    collections::BTreeMap,
    ops::RangeInclusive,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    time::Instant,
};

use golemdb_immutable_data::{
    ImmutableDataStorage, ImmutableDataStorageError as DataError, metadata,
};
use golemdb_merkle::HashProvider;
use golemdb_pruning::{MAX_BATCH_ROWS, Pruner, Roots};
use golemdb_storage::{LOG, Store, Table, WriteTransaction, kind, split_log_key};

use crate::{
    BranchError, CommitId, Result, SealedCommit,
    head::{Head, advance_head, read_head_state},
    immutable::{ImmutableSegments, ImmutableStaging},
    manager::ImmutableWriter,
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
    // Change rows were computed at seal. Replay them with live state; a retry
    // must not record the same changes a second time.
    for (table, rows) in &sealed.writes {
        // `rows` is in key order, and this commit's `Log` keys sort last.
        let append = *table == LOG;
        for (key, value) in rows {
            match value {
                Some(value) if append => tx.append(*table, key, value)?,
                Some(value) => tx.put(*table, key, value)?,
                None => {
                    tx.delete(*table, key)?;
                }
            }
        }
    }
    let mut roots = Roots {
        state: sealed.cells.root,
        index: sealed.index.root,
    };
    if let Some(pruner) = pruner {
        let started = Instant::now();
        let commit = sealed.commit_id.get();
        let log_rows = |kinds: RangeInclusive<u8>| {
            written(sealed, LOG, |key| {
                split_log_key(key).is_some_and(|(_, kind, _)| kinds.contains(&kind))
            })
        };
        pruner.prune_history(tx, commit, log_rows(kind::CELL_CHANGE..=kind::ROOTS))?;
        let cell_graves = written(sealed, golemdb_cells::tables::CELL, golemdb_cells::is_grave);
        let index_graves = written(
            sealed,
            golemdb_index::tables::INDEX,
            golemdb_index::is_grave,
        );
        pruner.sweep_graves(tx, cell_graves, index_graves)?;
        // Rolling rewrites rows, not hashes: only the locators change.
        let trie_rows = log_rows(kind::CELL_TRIE..=kind::INDEX_TRIE);
        let rolled = pruner.prune_tries(tx, commit, roots, trie_rows, hasher)?;
        roots = rolled.roots;
        for (name, segment) in segments.names_and_ids() {
            let cutoff = pruner.config().segment_retention(name).cutoff(commit);
            let floor = metadata::raise_floor(tx, segment, cutoff)?;
            metadata::prune(tx, segment, floor, MAX_BATCH_ROWS)?;
        }
        tracing::info!(
            commit_id = commit,
            trie_rows,
            rolled_rows = rolled.rows,
            reach_lag = commit - roots.reach(commit),
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "pruning staged"
        );
    }
    // Publishes `origin + 1`, the commit seal wrote these rows under.
    advance_head(tx, origin, &roots, hasher)?;
    Ok(())
}

/// The rows `sealed` puts in `table` whose keys `of` selects.
fn written(sealed: &SealedCommit, table: Table, of: impl Fn(&[u8]) -> bool) -> usize {
    (sealed.writes.get(&table).into_iter().flatten())
        .filter(|(key, value)| value.is_some() && of(key))
        .count()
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
    if !staged.is_empty() {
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
