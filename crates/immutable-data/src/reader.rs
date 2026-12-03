use crate::{
    ImmutableDataAddress, ImmutableDataOrdinal as Ordinal, ImmutableDataReadOptions,
    ImmutableDataRow, ImmutableDataSchema, ImmutableDataStorageError as Error, StorageResult,
    backend::{Reader, raw},
    metadata,
    storage::Catalogue,
};
use golemdb_storage::ReadTransaction;
use std::sync::Arc;

/// Committed reads independent of the append writer. Supply one published KV
/// snapshot and its commit number for each call; this crate never reads head.
/// Values own their bytes and no file mappings escape a call. Clones keep the
/// directory owned until the last writer/reader is dropped. Rows of commits
/// before the caller's `earliest` are pruned: reads of them return `Pruned`, and
/// a key bound to one returns `NotFound`. `earliest` must be at least the
/// snapshot's history floor; older snapshots also get `Pruned` for rows whose
/// files were deleted since.
#[derive(Clone)]
pub struct ImmutableDataReader {
    pub(crate) catalogue: Arc<Catalogue>,
    pub(crate) backend: Reader,
}
impl ImmutableDataReader {
    pub fn schema(&self, segment: &str) -> StorageResult<&ImmutableDataSchema> {
        Ok(&self.catalogue.segment(segment)?.schema)
    }

    /// Read a row visible in `tx` at `published_commit`. These must describe the
    /// same published snapshot, not an uncommitted writer or separately read head.
    /// Rows of commits before `earliest` are pruned.
    pub fn get(
        &self,
        tx: &impl ReadTransaction,
        published_commit: u64,
        earliest: u64,
        segment: &str,
        address: ImmutableDataAddress,
        options: &ImmutableDataReadOptions,
    ) -> StorageResult<ImmutableDataRow> {
        let segment = self.catalogue.segment(segment)?;
        let projection = segment.schema.projection(options)?;
        let latest_batch = metadata::last_range_at(tx, segment.id, published_commit)?;
        let end = latest_batch
            .as_ref()
            .map_or(Ordinal(0), |(_, range)| range.end);
        let ordinal = match address {
            ImmutableDataAddress::Ordinal(ordinal) => {
                if ordinal >= end {
                    return Err(Error::NotFound);
                }
                ordinal
            }
            ImmutableDataAddress::Key(key) => {
                let ordinal =
                    metadata::ordinal_for_key(tx, segment.id, key)?.ok_or(Error::NotFound)?;
                if ordinal >= end {
                    return Err(Error::Corrupt("key exceeds published end"));
                }
                ordinal
            }
        };
        let first_kept = match earliest.checked_sub(1) {
            Some(before) => metadata::end_ordinal_at(tx, segment.id, before)?,
            None => Ordinal(0),
        };
        if ordinal < first_kept {
            return Err(match address {
                ImmutableDataAddress::Ordinal(_) => Error::Pruned,
                ImmutableDataAddress::Key(_) => Error::NotFound,
            });
        }
        let shard_start_commit = metadata::shard_start_for_ordinal(
            tx,
            segment.id,
            ordinal,
            latest_batch.expect("nonempty published prefix"),
            self.catalogue.config.shard_span,
        )?;
        let mut rows = self
            .backend
            .read_range(
                segment,
                shard_start_commit,
                ordinal.0..ordinal.0 + 1,
                projection.indices(),
            )
            .map_err(|error| match (error, address) {
                // A snapshot from before the floor moved resolved the key.
                (Error::Pruned, ImmutableDataAddress::Key(_)) => Error::NotFound,
                (error, _) => missing_row(error),
            })?;
        let raw = rows
            .pop()
            .ok_or(Error::Corrupt("missing published immutable row"))?;
        Ok(projection.decode(&raw.iter().map(Vec::as_slice).collect::<Vec<_>>())?)
    }

    /// Read a commit's nonempty batch, or an empty vector when it appended no
    /// rows. `published_commit` must come from the same published snapshot `tx`.
    /// Commits before `earliest` are pruned.
    pub fn rows_of(
        &self,
        tx: &impl ReadTransaction,
        published_commit: u64,
        earliest: u64,
        segment: &str,
        commit: u64,
        options: &ImmutableDataReadOptions,
    ) -> StorageResult<Vec<ImmutableDataRow>> {
        let segment = self.catalogue.segment(segment)?;
        let projection = segment.schema.projection(options)?;
        if commit > published_commit {
            return Err(Error::CommitUnavailable {
                requested: commit,
                published: published_commit,
            });
        }
        if commit < earliest {
            return Err(Error::Pruned);
        }
        let Some(range) = metadata::commit_range(tx, segment.id, commit)? else {
            return Ok(vec![]);
        };
        self.backend
            .read_range(segment, commit, raw(range), projection.indices())
            .map_err(missing_row)?
            .into_iter()
            .map(|row| Ok(projection.decode(&row.iter().map(Vec::as_slice).collect::<Vec<_>>())?))
            .collect()
    }
}
fn missing_row(error: Error) -> Error {
    match error {
        Error::NotFound | Error::Invalid(_) => Error::Corrupt("missing published immutable rows"),
        other => other,
    }
}
