//! Uncommitted-to-the-root metadata. Callers own publication and must abort their
//! transaction on mutation errors. These helpers never inspect the database head.
use crate::{
    ImmutableDataKey, ImmutableDataOrdinal as Ordinal, ImmutableDataSegmentId as SegmentId,
    ImmutableDataStorageError as Error, StorageResult,
};
use golemdb_storage::{ReadCursor, ReadTransaction, Table, WriteTransaction, scan};
use std::ops::{Bound, Range};

pub const KEYS: Table = Table("ImmutableDataKeys");
pub const COMMIT_RANGES: Table = Table("ImmutableDataCommitRanges");
pub const FLOORS: Table = Table("ImmutableDataFloors");

const SEGMENT_ID_LEN: usize = size_of::<u32>();
/// Commit range keys encode segment:u32_be || commit:u64_be (4 + 8 bytes).
const COMMIT_RANGE_KEY_LEN: usize = SEGMENT_ID_LEN + size_of::<u64>();

fn forward(segment: SegmentId, key: ImmutableDataKey) -> Vec<u8> {
    let mut bytes = vec![0];
    bytes.extend(segment.0.to_be_bytes());
    bytes.extend(key.0);
    bytes
}
fn reverse(segment: SegmentId, ordinal: Ordinal) -> Vec<u8> {
    let mut bytes = vec![1];
    bytes.extend(segment.0.to_be_bytes());
    bytes.extend(ordinal.0.to_be_bytes());
    bytes
}
pub(crate) fn range_key(segment: SegmentId, commit: u64) -> Vec<u8> {
    let mut bytes = segment.0.to_be_bytes().to_vec();
    bytes.extend(commit.to_be_bytes());
    bytes
}

/// A segment's floor in a snapshot whose head is `head`: rows of commits before
/// it may be pruned. 0 until raised; it never decreases or exceeds the head.
pub fn floor(tx: &impl ReadTransaction, segment: SegmentId, head: u64) -> StorageResult<u64> {
    let floor = stored_floor(tx, segment)?;
    if floor > head {
        return Err(Error::Corrupt("segment floor exceeds published head"));
    }
    Ok(floor)
}

fn stored_floor(tx: &impl ReadTransaction, segment: SegmentId) -> StorageResult<u64> {
    let Some(bytes) = tx.get(FLOORS, &segment.0.to_be_bytes())? else {
        return Ok(0);
    };
    Ok(u64::from_be_bytes(
        bytes
            .try_into()
            .map_err(|_| Error::Corrupt("invalid segment floor"))?,
    ))
}

/// Raise a segment's floor to `to`, never lowering it; `to` must not exceed the
/// head being published. Returns the floor.
pub fn raise_floor(
    tx: &mut impl WriteTransaction,
    segment: SegmentId,
    to: u64,
) -> StorageResult<u64> {
    let current = stored_floor(tx, segment)?;
    if to > current {
        tx.put(FLOORS, &segment.0.to_be_bytes(), &to.to_be_bytes())?;
    }
    Ok(current.max(to))
}

/// Validate both directions of an existing key binding.
pub fn ordinal_for_key(
    tx: &impl ReadTransaction,
    segment: SegmentId,
    key: ImmutableDataKey,
) -> StorageResult<Option<Ordinal>> {
    let Some(bytes) = tx.get(KEYS, &forward(segment, key))? else {
        return Ok(None);
    };
    let ordinal = Ordinal(u64::from_be_bytes(
        bytes
            .try_into()
            .map_err(|_| Error::Corrupt("invalid key binding"))?,
    ));
    if tx.get(KEYS, &reverse(segment, ordinal))?.as_deref() != Some(key.0.as_slice()) {
        return Err(Error::Corrupt("key binding has no matching reverse entry"));
    }
    Ok(Some(ordinal))
}
pub fn key_for_ordinal(
    tx: &impl ReadTransaction,
    segment: SegmentId,
    ordinal: Ordinal,
) -> StorageResult<Option<ImmutableDataKey>> {
    let Some(bytes) = tx.get(KEYS, &reverse(segment, ordinal))? else {
        return Ok(None);
    };
    let key = ImmutableDataKey::try_from(bytes.as_slice())
        .map_err(|_| Error::Corrupt("invalid reverse binding"))?;
    if ordinal_for_key(tx, segment, key)? != Some(ordinal) {
        return Err(Error::Corrupt("reverse binding has no matching key"));
    }
    Ok(Some(key))
}

/// Bind `key` to `ordinal`, moving it off any row it was bound to: the last
/// binding wins, and commit binds in increasing order, so the newest row wins.
/// The ordinal itself must not be bound yet.
pub fn bind_key(
    tx: &mut impl WriteTransaction,
    segment: SegmentId,
    key: ImmutableDataKey,
    ordinal: Ordinal,
) -> StorageResult<()> {
    if tx.get(KEYS, &reverse(segment, ordinal))?.is_some() {
        return Err(Error::AlreadyExists);
    }
    if let Some(bound) = ordinal_for_key(tx, segment, key)? {
        tx.delete(KEYS, &reverse(segment, bound))?;
    }
    tx.put(KEYS, &forward(segment, key), &ordinal.0.to_be_bytes())?;
    tx.insert(KEYS, &reverse(segment, ordinal), &key.0)?;
    Ok(())
}

/// Delete a segment's key bindings below the first ordinal kept by `floor`
/// and its ranges before the last range before `floor`, oldest first, at most
/// `max_rows` rows, ranges first with at most half. The last range stays, as
/// recovery and reads start from it.
/// Returns the number of rows deleted.
pub fn prune(
    tx: &mut impl WriteTransaction,
    segment: SegmentId,
    floor: u64,
    max_rows: usize,
) -> StorageResult<usize> {
    let Some(before) = floor.checked_sub(1) else {
        return Ok(0);
    };
    let Some((last, kept)) = last_range_at(tx, segment, before)? else {
        return Ok(0);
    };
    let ranges = scan(
        tx,
        COMMIT_RANGES,
        Bound::Included(range_key(segment, 0)),
        Bound::Excluded(range_key(segment, last)),
    )?
    .take(max_rows / 2)
    .map(|row| row.map(|(key, _)| key))
    .collect::<golemdb_storage::Result<Vec<_>>>()?;
    let bindings = scan(
        tx,
        KEYS,
        Bound::Included(reverse(segment, Ordinal(0))),
        Bound::Excluded(reverse(segment, kept.end)),
    )?
    .take((max_rows - ranges.len()) / 2)
    .map(|row| {
        let (reverse_key, key) = row?;
        let key = ImmutableDataKey::try_from(key.as_slice())
            .map_err(|_| Error::Corrupt("invalid reverse binding"))?;
        Ok((forward(segment, key), reverse_key))
    })
    .collect::<StorageResult<Vec<_>>>()?;
    for (forward_key, reverse_key) in &bindings {
        tx.delete(KEYS, forward_key)?;
        tx.delete(KEYS, reverse_key)?;
    }
    for key in &ranges {
        tx.delete(COMMIT_RANGES, key)?;
    }
    Ok(2 * bindings.len() + ranges.len())
}

/// Insert one nonempty range; empty batches should not call this helper. File
/// bounds are checked by ImmutableDataStorage::record_commit_range, not here.
pub fn record_commit_range(
    tx: &mut impl WriteTransaction,
    segment: SegmentId,
    commit: u64,
    range: Range<Ordinal>,
) -> StorageResult<()> {
    if range.start >= range.end {
        return Err(Error::Invalid("commit range must be nonempty"));
    }
    let key = range_key(segment, commit);
    if tx.get(COMMIT_RANGES, &key)?.is_some() {
        return Err(Error::AlreadyExists);
    }
    let mut value = range.start.0.to_be_bytes().to_vec();
    value.extend(range.end.0.to_be_bytes());
    tx.insert(COMMIT_RANGES, &key, &value)?;
    Ok(())
}
pub fn commit_range(
    tx: &impl ReadTransaction,
    segment: SegmentId,
    commit: u64,
) -> StorageResult<Option<Range<Ordinal>>> {
    let Some(bytes) = tx.get(COMMIT_RANGES, &range_key(segment, commit))? else {
        return Ok(None);
    };
    decode_range(&bytes).map(Some)
}

/// Exclusive end from the latest recorded range at or before `commit`, or zero
/// if this segment has no such range. The caller supplies a published snapshot
/// and verifies commit visibility. No files or database head are consulted.
/// Pruning keeps each segment's last range before its floor, so this boundary
/// survives for commits from just before the floor on; readers and recovery
/// depend on it. Older ranges may be pruned.
pub fn end_ordinal_at(
    tx: &impl ReadTransaction,
    segment: SegmentId,
    commit: u64,
) -> StorageResult<Ordinal> {
    Ok(last_range_at(tx, segment, commit)?.map_or(Ordinal(0), |(_, range)| range.end))
}

/// Latest nonempty batch at/before the supplied publication snapshot. Its
/// commit identifies the newest file span a committed reader may inspect.
pub(crate) fn last_range_at(
    tx: &impl ReadTransaction,
    segment: SegmentId,
    commit: u64,
) -> StorageResult<Option<(u64, Range<Ordinal>)>> {
    let mut cursor = tx.cursor(COMMIT_RANGES, &range_key(segment, commit))?;
    let Some((key, value)) = cursor.prev()? else {
        return Ok(None);
    };
    if !key.starts_with(&segment.0.to_be_bytes()) {
        return Ok(None);
    }
    if key.len() != COMMIT_RANGE_KEY_LEN {
        return Err(Error::Corrupt("invalid commit range key"));
    }
    let commit = u64::from_be_bytes(key[SEGMENT_ID_LEN..].try_into().expect("checked length"));
    Ok(Some((commit, decode_range(&value)?)))
}

/// Return the starting commit of the shard containing a visible ordinal.
/// `candidate_last_batch` is (commit ID, appended ordinal range), initially the
/// segment's last published batch from the caller's snapshot. Seek once per
/// populated shard, skipping individual commits and entirely empty spans.
pub(crate) fn shard_start_for_ordinal(
    tx: &impl ReadTransaction,
    segment: SegmentId,
    ordinal: Ordinal,
    mut candidate_last_batch: (u64, Range<Ordinal>),
    shard_span: u64,
) -> StorageResult<u64> {
    let published_end = candidate_last_batch.1.end;
    if ordinal >= published_end {
        return Err(Error::NotFound);
    }
    loop {
        let (candidate_commit, candidate_range) = &candidate_last_batch;
        let shard_start_commit = crate::backend::span_start(*candidate_commit, shard_span)?;
        let previous_last_batch = match shard_start_commit.checked_sub(1) {
            Some(before) => last_range_at(tx, segment, before)?,
            None => None,
        };
        // Ordinals are contiguous across shards. If pruning swept the previous
        // shard's ranges this falls back to 0; only refused ordinals lie below
        // the first kept one.
        let first_ordinal = previous_last_batch
            .as_ref()
            .map_or(Ordinal(0), |(_, range)| range.end);
        // Use the preceding shard's end rather than this batch's start: the
        // batch may start partway through the shard. This also keeps an intact
        // older prefix readable if a later batch's start was damaged.
        if first_ordinal > candidate_range.end {
            return Err(Error::Corrupt("decreasing published shard ends"));
        }
        if ordinal >= first_ordinal {
            return Ok(shard_start_commit);
        }
        candidate_last_batch =
            previous_last_batch.expect("ordinal precedes a nonzero shard boundary");
    }
}

fn decode_range(bytes: &[u8]) -> StorageResult<Range<Ordinal>> {
    if bytes.len() != 16 {
        return Err(Error::Corrupt("invalid commit range encoding"));
    }
    let start = u64::from_be_bytes(bytes[..8].try_into().expect("checked length"));
    let end = u64::from_be_bytes(bytes[8..].try_into().expect("checked length"));
    if start >= end {
        return Err(Error::Corrupt("invalid commit range bounds"));
    }
    Ok(Ordinal(start)..Ordinal(end))
}

/// Recovery inventory, grouped by file span. Reject gaps and future metadata
/// rather than guessing a truncation boundary. A first range before `floor` may
/// start above ordinal 0; spans wholly before it are left out, except the newest.
pub(crate) fn recovery_ranges(
    tx: &impl ReadTransaction,
    segment: SegmentId,
    commit: u64,
    span: u64,
    floor: u64,
) -> StorageResult<std::collections::BTreeMap<u64, Range<Ordinal>>> {
    let prefix = segment.0.to_be_bytes();
    let mut cursor = tx.cursor(COMMIT_RANGES, &prefix)?;
    let mut ranges = std::collections::BTreeMap::<u64, Range<Ordinal>>::new();
    let mut end = None;
    while let Some((key, value)) = cursor.next()? {
        if !key.starts_with(&prefix) {
            break;
        }
        if key.len() != COMMIT_RANGE_KEY_LEN {
            return Err(Error::Corrupt("invalid commit range key"));
        }
        let id = u64::from_be_bytes(
            key[SEGMENT_ID_LEN..]
                .try_into()
                .expect("checked key length"),
        );
        if id > commit {
            return Err(Error::Corrupt("commit range exceeds published head"));
        }
        let range = decode_range(&value)?;
        let contiguous = match end {
            Some(end) => range.start == end,
            None => range.start == Ordinal(0) || id < floor,
        };
        if !contiguous {
            return Err(Error::Corrupt("noncontiguous published ranges"));
        }
        end = Some(range.end);
        let start = crate::backend::span_start(id, span)?;
        ranges
            .entry(start)
            .and_modify(|r| r.end = range.end)
            .or_insert(range);
    }
    let newest = ranges.keys().next_back().copied();
    ranges.retain(|&start, _| Some(start) == newest || start + span > floor);
    Ok(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use golemdb_storage::{MemoryStore, Store};
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn ordinal_routing_matches_the_appending_commit(
            span in 1u64..100,
            batches in prop::collection::vec((0u64..200, 1u64..5), 1..30),
        ) {
            let store = MemoryStore::new();
            let mut tx = store.begin_write().unwrap();
            // A predecessor seek must not borrow another segment's boundary.
            record_commit_range(&mut tx, SegmentId(0), u64::MAX, Ordinal(0)..Ordinal(999)).unwrap();
            record_commit_range(&mut tx, SegmentId(2), 0, Ordinal(0)..Ordinal(999)).unwrap();
            let mut commit = 0;
            let mut end = 0;
            let mut expected = Vec::new();
            for (gap, count) in batches {
                commit += gap;
                let range = Ordinal(end)..Ordinal(end + count);
                record_commit_range(&mut tx, SegmentId(1), commit, range).unwrap();
                expected.extend(std::iter::repeat_n(commit / span * span, count as usize));
                end += count;
                // Exercise every publication prefix, including heads beyond the
                // last append, with empty commits and entirely skipped shards.
                let latest = last_range_at(&tx, SegmentId(1), commit + 200).unwrap().unwrap();
                for (ordinal, &shard) in expected.iter().enumerate() {
                    let ordinal = Ordinal(ordinal as u64);
                    prop_assert_eq!(
                        shard_start_for_ordinal(&tx, SegmentId(1), ordinal, latest.clone(), span).unwrap(),
                        shard,
                    );
                }
                commit += 1;
            }
        }
    }

    #[test]
    fn shard_zero_and_first_append_in_a_later_shard() {
        for first_commit in [0, 9] {
            let store = MemoryStore::new();
            let mut tx = store.begin_write().unwrap();
            record_commit_range(&mut tx, SegmentId(0), 100, Ordinal(0)..Ordinal(100)).unwrap();
            record_commit_range(&mut tx, SegmentId(1), first_commit, Ordinal(0)..Ordinal(2))
                .unwrap();
            record_commit_range(
                &mut tx,
                SegmentId(1),
                first_commit + 1,
                Ordinal(2)..Ordinal(3),
            )
            .unwrap();
            let latest = last_range_at(&tx, SegmentId(1), 100).unwrap().unwrap();
            assert_eq!(
                shard_start_for_ordinal(&tx, SegmentId(1), Ordinal(0), latest, 4).unwrap(),
                first_commit / 4 * 4,
            );
        }
    }

    #[test]
    fn routing_rejects_decreasing_shard_ends() {
        let store = MemoryStore::new();
        let mut tx = store.begin_write().unwrap();
        record_commit_range(&mut tx, SegmentId(1), 10, Ordinal(0)..Ordinal(20)).unwrap();
        // Each batch is individually valid, but the newer shard's end goes backward.
        record_commit_range(&mut tx, SegmentId(1), 110, Ordinal(10)..Ordinal(15)).unwrap();
        tx.commit().unwrap();
        let tx = store.begin_read().unwrap();
        let latest_batch = last_range_at(&tx, SegmentId(1), 110).unwrap().unwrap();
        assert!(matches!(
            shard_start_for_ordinal(&tx, SegmentId(1), Ordinal(12), latest_batch, 100),
            Err(Error::Corrupt("decreasing published shard ends")),
        ));
    }

    #[test]
    fn routing_seeks_by_shard_not_by_commit_or_empty_span() {
        struct CountSeeks<T> {
            inner: T,
            seeks: std::cell::Cell<usize>,
        }
        impl<T: ReadTransaction> ReadTransaction for CountSeeks<T> {
            type Cursor<'tx>
                = T::Cursor<'tx>
            where
                Self: 'tx;

            fn get(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Option<Vec<u8>>> {
                self.inner.get(table, key)
            }

            fn cursor(
                &self,
                table: Table,
                key: &[u8],
            ) -> golemdb_storage::Result<Self::Cursor<'_>> {
                self.seeks.set(self.seeks.get() + 1);
                self.inner.cursor(table, key)
            }

            fn with_value<Output>(
                &self,
                table: golemdb_storage::Table,
                key: &[u8],
                inspect: impl FnOnce(Option<&[u8]>) -> Output,
            ) -> golemdb_storage::Result<Output> {
                self.inner.with_value(table, key, inspect)
            }
        }
        let store = MemoryStore::new();
        let mut tx = store.begin_write().unwrap();
        record_commit_range(&mut tx, SegmentId(1), 10, Ordinal(0)..Ordinal(1)).unwrap();
        for i in 0..100 {
            record_commit_range(
                &mut tx,
                SegmentId(1),
                1000 + i,
                Ordinal(i + 1)..Ordinal(i + 2),
            )
            .unwrap();
        }
        record_commit_range(&mut tx, SegmentId(1), 1_000_050, Ordinal(101)..Ordinal(102)).unwrap();
        tx.commit().unwrap();
        let tx = CountSeeks {
            inner: store.begin_read().unwrap(),
            seeks: std::cell::Cell::new(0),
        };
        let latest = last_range_at(&tx, SegmentId(1), 2_000_000)
            .unwrap()
            .unwrap();
        for (ordinal, shard, seeks) in [(101, 1_000_000, 1), (50, 1000, 2), (0, 0, 2)] {
            tx.seeks.set(0);
            assert_eq!(
                shard_start_for_ordinal(&tx, SegmentId(1), Ordinal(ordinal), latest.clone(), 100)
                    .unwrap(),
                shard
            );
            assert_eq!(tx.seeks.get(), seeks);
        }
    }
}
