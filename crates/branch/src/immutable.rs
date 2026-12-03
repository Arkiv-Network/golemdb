//! Pending immutable rows are independent of cell overlays, seals and journals.
//! This module only reads metadata through the branch's validated snapshot.

use std::collections::BTreeMap;

use golemdb_immutable_data::{
    ImmutableDataConfig, ImmutableDataKey, ImmutableDataOrdinal as Ordinal, ImmutableDataRow,
    ImmutableDataSchema, ImmutableDataSegmentId as SegmentId, ImmutableDataStorageError as Error,
    StorageResult, metadata,
};
use golemdb_storage::ReadTransaction;

#[derive(Default)]
pub(crate) struct ImmutableSegments(BTreeMap<String, Segment>);

pub(crate) struct Segment {
    pub(crate) id: SegmentId,
    pub(crate) schema: ImmutableDataSchema,
}

impl ImmutableSegments {
    pub(crate) fn names_and_ids(&self) -> impl Iterator<Item = (&str, SegmentId)> {
        self.0
            .iter()
            .map(|(name, segment)| (name.as_str(), segment.id))
    }

    pub(crate) fn by_id(&self, id: SegmentId) -> &Segment {
        self.0
            .values()
            .find(|s| s.id == id)
            .expect("validated staged segment")
    }
    pub(crate) fn new(config: ImmutableDataConfig) -> StorageResult<Self> {
        let mut segments = BTreeMap::new();
        for (id, declaration) in config.segments_by_id()? {
            segments.insert(
                declaration.name.clone(),
                Segment {
                    id,
                    schema: declaration.schema()?,
                },
            );
        }
        Ok(Self(segments))
    }

    pub(crate) fn get(&self, name: &str) -> StorageResult<&Segment> {
        self.0.get(name).ok_or(Error::NotFound)
    }
}

/// All rows and reservations belong to one branch. Competing branches may stage
/// the same ordinal; ordinary head checks invalidate losing branches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ImmutableStaging {
    segments: BTreeMap<SegmentId, SegmentBatch>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SegmentBatch {
    // Published segment end at branch origin; the first ordinal available for staging.
    pub(crate) first_ordinal: Ordinal,
    pub(crate) rows: Vec<(Option<ImmutableDataKey>, ImmutableDataRow)>,
}

impl SegmentBatch {
    pub(crate) fn end(&self) -> StorageResult<Ordinal> {
        self.first_ordinal
            .checked_add(u64::try_from(self.rows.len()).map_err(|_| Error::Overflow)?)
            .ok_or(Error::Overflow)
    }
}

impl ImmutableStaging {
    pub(crate) fn batches(&self) -> impl Iterator<Item = (SegmentId, &SegmentBatch)> {
        self.segments
            .iter()
            .filter(|(_, b)| !b.rows.is_empty())
            .map(|(&id, b)| (id, b))
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.segments.values().all(|batch| batch.rows.is_empty())
    }

    pub(crate) fn append(
        &mut self,
        origin: &impl ReadTransaction,
        commit: u64,
        segment: &Segment,
        key: Option<ImmutableDataKey>,
        row: ImmutableDataRow,
    ) -> StorageResult<Ordinal> {
        segment.schema.validate_row(&row)?;
        let ordinal = match self.segments.get(&segment.id) {
            Some(batch) => batch.end()?,
            None => metadata::end_ordinal_at(origin, segment.id, commit)?,
        };
        ordinal.checked_add(1).ok_or(Error::Overflow)?;
        // All fallible validation and storage reads precede mutation.
        self.segments
            .entry(segment.id)
            .or_insert_with(|| SegmentBatch {
                first_ordinal: ordinal,
                rows: Vec::new(),
            })
            .rows
            .push((key, row));
        Ok(ordinal)
    }

    pub(crate) fn truncate(
        &mut self,
        origin: &impl ReadTransaction,
        commit: u64,
        segment: &Segment,
        from: Ordinal,
    ) -> StorageResult<()> {
        let Some(batch) = self.segments.get_mut(&segment.id) else {
            return if from == metadata::end_ordinal_at(origin, segment.id, commit)? {
                Ok(())
            } else {
                Err(Error::Invalid(
                    "truncate must stay within the branch's staged tail",
                ))
            };
        };
        if from < batch.first_ordinal || from > batch.end()? {
            return Err(Error::Invalid(
                "truncate must stay within the branch's staged tail",
            ));
        }
        let keep = usize::try_from(from - batch.first_ordinal).map_err(|_| Error::Overflow)?;
        batch.rows.truncate(keep);
        Ok(())
    }
}
