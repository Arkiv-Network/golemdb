use crate::{
    ImmutableDataAddress, ImmutableDataKey, ImmutableDataOrdinal as Ordinal,
    ImmutableDataReadOptions, ImmutableDataRow, ImmutableDataSchema,
    ImmutableDataSegmentId as SegmentId, ImmutableDataStorageError as Error, StorageResult,
    backend::{Reader, raw},
    metadata,
    storage::Catalogue,
};
use golemdb_storage::ReadTransaction;
use std::{
    ops::{Range, RangeInclusive},
    sync::Arc,
};

/// Committed reads independent of the append writer. Supply one published KV
/// snapshot and its commit number for each call; this crate never reads head.
/// Values own their bytes and no file mappings escape a call. Clones keep the
/// directory owned until the last writer/reader is dropped. Rows of commits
/// before the caller's `earliest` are pruned: reads of them return `Pruned`, and
/// a key bound to one returns `NotFound`. `earliest` must be at least the
/// segment's floor in the snapshot; older snapshots may also get `Pruned` for
/// rows before the floor.
#[derive(Clone)]
pub struct ImmutableDataReader {
    pub(crate) catalogue: Arc<Catalogue>,
    pub(crate) backend: Reader,
}
impl ImmutableDataReader {
    pub fn schema(&self, segment: &str) -> StorageResult<&ImmutableDataSchema> {
        Ok(&self.catalogue.segment(segment)?.schema)
    }

    /// Segment `segment`'s floor in `tx`, whose head is `head`: rows of commits
    /// before it may be pruned.
    pub fn floor(&self, tx: &impl ReadTransaction, segment: &str, head: u64) -> StorageResult<u64> {
        metadata::floor(tx, self.catalogue.segment(segment)?.id, head)
    }

    /// Read a row visible in `tx`, whose published commit ends `visible_commits`.
    /// These must describe the same published snapshot, not an uncommitted writer
    /// or separately read head. Rows of commits before its start are pruned.
    pub fn get(
        &self,
        tx: &impl ReadTransaction,
        visible_commits: RangeInclusive<u64>,
        segment: &str,
        address: ImmutableDataAddress,
        options: &ImmutableDataReadOptions,
    ) -> StorageResult<ImmutableDataRow> {
        let segment = self.catalogue.segment(segment)?;
        let projection = segment.schema.projection(options)?;
        let ResolvedAddress {
            ordinal,
            latest_batch,
        } = resolve_address(tx, visible_commits, segment.id, address)?;
        let shard_start_commit = metadata::shard_start_for_ordinal(
            tx,
            segment.id,
            ordinal,
            latest_batch,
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

    /// Resolve the newest binding of `key` in this snapshot without reading a
    /// shard. Missing keys and keys bound to pruned rows return `NotFound`.
    pub fn ordinal_of(
        &self,
        tx: &impl ReadTransaction,
        visible_commits: RangeInclusive<u64>,
        segment: &str,
        key: ImmutableDataKey,
    ) -> StorageResult<Ordinal> {
        let segment = self.catalogue.segment(segment)?;
        let address = ImmutableDataAddress::Key(key);
        Ok(resolve_address(tx, visible_commits, segment.id, address)?.ordinal)
    }

    /// Half-open ordinal range appended at a visible commit. An empty batch
    /// starts and ends at the segment's next ordinal as of that commit.
    pub fn range_of(
        &self,
        tx: &impl ReadTransaction,
        visible_commits: RangeInclusive<u64>,
        segment: &str,
        commit: u64,
    ) -> StorageResult<Range<Ordinal>> {
        let segment = self.catalogue.segment(segment)?;
        check_commit(visible_commits, commit)?;
        // Pruning keeps the last nonempty range before the segment floor.
        Ok(match metadata::last_range_at(tx, segment.id, commit)? {
            Some((batch, range)) if batch == commit => range,
            Some((_, range)) => range.end..range.end,
            None => Ordinal(0)..Ordinal(0),
        })
    }

    /// Read a commit's nonempty batch, or an empty vector when it appended no
    /// rows. `visible_commits` must end at the published commit of the snapshot
    /// `tx`. Commits before its start are pruned.
    pub fn rows_of(
        &self,
        tx: &impl ReadTransaction,
        visible_commits: RangeInclusive<u64>,
        segment: &str,
        commit: u64,
        options: &ImmutableDataReadOptions,
    ) -> StorageResult<Vec<ImmutableDataRow>> {
        let segment = self.catalogue.segment(segment)?;
        let projection = segment.schema.projection(options)?;
        check_commit(visible_commits, commit)?;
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

fn check_commit(visible_commits: RangeInclusive<u64>, commit: u64) -> StorageResult<()> {
    if commit > *visible_commits.end() {
        return Err(Error::CommitUnavailable {
            requested: commit,
            published: *visible_commits.end(),
        });
    }
    if commit < *visible_commits.start() {
        return Err(Error::Pruned);
    }
    Ok(())
}

struct ResolvedAddress {
    ordinal: Ordinal,
    // Reuse the published end lookup when get needs to locate the shard.
    latest_batch: (u64, Range<Ordinal>),
}

fn resolve_address(
    tx: &impl ReadTransaction,
    visible_commits: RangeInclusive<u64>,
    segment: SegmentId,
    address: ImmutableDataAddress,
) -> StorageResult<ResolvedAddress> {
    let latest_batch = metadata::last_range_at(tx, segment, *visible_commits.end())?;
    let ordinal = match address {
        ImmutableDataAddress::Ordinal(ordinal) => ordinal,
        ImmutableDataAddress::Key(key) => {
            metadata::ordinal_for_key(tx, segment, key)?.ok_or(Error::NotFound)?
        }
    };
    let Some(latest_batch) = latest_batch.filter(|(_, range)| ordinal < range.end) else {
        return Err(match address {
            ImmutableDataAddress::Ordinal(_) => Error::NotFound,
            ImmutableDataAddress::Key(_) => Error::Corrupt("key exceeds published end"),
        });
    };
    let first_kept = match visible_commits.start().checked_sub(1) {
        Some(before) => metadata::end_ordinal_at(tx, segment, before)?,
        None => Ordinal(0),
    };
    if ordinal < first_kept {
        return Err(match address {
            ImmutableDataAddress::Ordinal(_) => Error::Pruned,
            ImmutableDataAddress::Key(_) => Error::NotFound,
        });
    }
    Ok(ResolvedAddress {
        ordinal,
        latest_batch,
    })
}

fn missing_row(error: Error) -> Error {
    match error {
        Error::NotFound | Error::Invalid(_) => Error::Corrupt("missing published immutable rows"),
        other => other,
    }
}
