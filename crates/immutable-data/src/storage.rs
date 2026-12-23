use crate::{
    ImmutableDataCompression, ImmutableDataConfig, ImmutableDataKey, ImmutableDataReadOptions,
    ImmutableDataRow, ImmutableDataSchema, ImmutableDataStorageError as Error, StorageResult,
    backend::{Backend, span_start},
    files::NippyJarStorage,
    memory::MemoryStorage,
    metadata,
};
use golemdb_storage::{ReadTransaction, WriteTransaction};
use std::{
    collections::BTreeMap,
    ops::Range,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex, MutexGuard, RwLock},
};

/// Validated genesis declaration shared with the private physical backends.
pub(crate) struct Segment {
    pub id: u32,
    pub schema: ImmutableDataSchema,
    pub compression: ImmutableDataCompression,
}

/// Physical row storage plus caller-owned metadata conveniences.
///
/// This handle has no branch or publication state. The caller must serialize the
/// entire append/sync/KV-publication/rollback sequence against other publishers.
/// Independent committed readers use `reader()`, never this handle's writer.
/// The internal mutex supports the low-level physical read conveniences, which
/// may flush a writer; mutable operations borrow it exclusively without locking.
/// Call `sync` before publishing metadata or closing storage. Drop does not
/// guarantee durable appends. File cleanup alone waits for independent readers.
/// After reopening, physical file access discards unfinished tails beyond the
/// configured row count; missing configured data remains an error.
pub struct ImmutableDataStorage {
    pub(crate) catalogue: Arc<Catalogue>,
    backend: Mutex<Backend>,
    reader: crate::backend::Reader,
}

pub(crate) struct Catalogue {
    pub config: ImmutableDataConfig,
    pub segments: Vec<Segment>,
    names: BTreeMap<String, usize>,
    pub recovery_required: AtomicBool,
}
impl Catalogue {
    pub(crate) fn segment(&self, name: &str) -> StorageResult<&Segment> {
        self.names
            .get(name)
            .map(|&i| &self.segments[i])
            .ok_or(Error::NotFound)
    }
}

impl ImmutableDataStorage {
    pub fn open(
        config: ImmutableDataConfig,
        genesis_id: [u8; 32],
        directory: impl AsRef<Path>,
    ) -> StorageResult<Self> {
        let span = config.shard_span;
        let mut storage = Self::in_memory(config, genesis_id)?;
        let backend = Backend::NippyJar(NippyJarStorage::open(directory, genesis_id, span)?);
        storage.reader = backend.reader();
        storage.backend = Mutex::new(backend);
        Ok(storage)
    }

    pub fn in_memory(config: ImmutableDataConfig, _genesis_id: [u8; 32]) -> StorageResult<Self> {
        let segments = config
            .segments_by_id()?
            .into_iter()
            .map(|(id, s)| {
                Ok(Segment {
                    id,
                    schema: s.schema()?,
                    compression: s.compression,
                })
            })
            .collect::<StorageResult<Vec<_>>>()?;
        let names = segments
            .iter()
            .enumerate()
            .map(|(i, s)| (s.schema.name().to_owned(), i))
            .collect();
        let backend = Backend::Memory(Arc::new(RwLock::new(MemoryStorage::new(config.shard_span))));
        Ok(Self {
            catalogue: Arc::new(Catalogue {
                config,
                segments,
                names,
                recovery_required: AtomicBool::new(false),
            }),
            reader: backend.reader(),
            backend: Mutex::new(backend),
        })
    }

    /// Independent committed reader. Clones keep directory ownership alive and
    /// never borrow, lock or flush the active writer.
    pub fn reader(&self) -> crate::ImmutableDataReader {
        crate::ImmutableDataReader {
            catalogue: self.catalogue.clone(),
            backend: self.reader.clone(),
        }
    }

    pub fn schema(&self, segment: &str) -> StorageResult<&ImmutableDataSchema> {
        Ok(&self.catalogue.segment(segment)?.schema)
    }

    /// Earliest commit still covered by every segment, including when
    /// pruning was disabled or a window was widened after an earlier sweep.
    pub fn rewind_floor(&self, tx: &impl ReadTransaction, head: u64) -> StorageResult<u64> {
        let mut floor = 0;
        for segment in &self.catalogue.segments {
            floor = floor.max(metadata::floor(tx, segment.id, head)?);
        }
        Ok(floor)
    }

    pub fn config(&self) -> &ImmutableDataConfig {
        &self.catalogue.config
    }

    /// Finish staging a commit, including rotation of segments with no appends.
    /// Returns whether files need syncing even if no rows were staged.
    pub fn advance_shards(
        &mut self,
        tx: &impl ReadTransaction,
        origin: u64,
        commit: u64,
    ) -> StorageResult<bool> {
        let span = self.catalogue.config.shard_span;
        if origin / span == commit / span || self.catalogue.segments.is_empty() {
            return Ok(false);
        }
        let Backend::NippyJar(files) = self
            .backend
            .get_mut()
            .map_err(|_| Error::Invalid("physical storage lock poisoned"))?
        else {
            return Ok(false);
        };
        let start = span_start(commit, span)?;
        for segment in &self.catalogue.segments {
            let end = metadata::end_ordinal_at(tx, segment.id, commit)?;
            files.advance(segment, start, end)?;
        }
        Ok(true)
    }

    /// Stage range and binding removal for every declared segment. The caller
    /// must check the target against all segment floors before replay and
    /// apply the returned work only after publishing the new head.
    pub fn rewind_metadata(
        &self,
        tx: &mut impl WriteTransaction,
        head: u64,
        commit: u64,
    ) -> StorageResult<Vec<metadata::SegmentRewind>> {
        let span = self.catalogue.config.shard_span;
        let mut truncations = Vec::new();
        for segment in &self.catalogue.segments {
            let floor = metadata::floor(tx, segment.id, head)?;
            if let Some(target) = metadata::rewind(tx, segment.id, head, commit, span, floor)? {
                truncations.push(target);
            }
        }
        Ok(truncations)
    }

    /// Restore the published current shards and sync before resuming use.
    pub fn rewind_files(&mut self, targets: Vec<metadata::SegmentRewind>) -> StorageResult<()> {
        if targets.is_empty() {
            return Ok(());
        }
        let backend = self
            .backend
            .get_mut()
            .map_err(|_| Error::Invalid("physical storage lock poisoned"))?;
        for target in targets {
            let segment = self
                .catalogue
                .segments
                .get(target.segment as usize)
                .ok_or(Error::NotFound)?;
            match backend {
                Backend::NippyJar(files) => files.rewind(segment, &target)?,
                Backend::Memory(_) => backend.truncate(segment, target.end)?,
            }
        }
        backend.sync()
    }

    /// Block new committed reads while a destructive publication is unresolved.
    /// The caller excludes ongoing reads and publishers. Clear only when files
    /// agree with durable metadata; successful `recover` also clears this flag.
    pub fn set_recovery_required(&self, required: bool) {
        self.catalogue
            .recovery_required
            .store(required, Ordering::Release);
    }

    /// Restore physical tails to the supplied durable publication snapshot.
    /// The caller must exclude other publishers and supply the current published
    /// commit. Cleanup waits for active readers internally. Missing committed data
    /// is an error, never repaired away. Each segment keeps a current shard
    /// even when empty. Recovery drops shards wholly before that segment's
    /// floor. Pruning must preserve the last range before each floor so the
    /// next ordinal survives file deletion. Repeated recovery is safe,
    /// including after interrupted recovery. This method does not inspect or
    /// modify database head or metadata.
    pub fn recover(&mut self, tx: &impl ReadTransaction, commit: u64) -> StorageResult<()> {
        let span = self.catalogue.config.shard_span;
        let ranges = self
            .catalogue
            .segments
            .iter()
            .map(|segment| {
                metadata::recovery_ranges(
                    tx,
                    segment.id,
                    commit,
                    span,
                    metadata::floor(tx, segment.id, commit)?,
                )
            })
            .collect::<StorageResult<Vec<_>>>()?;
        let backend = self
            .backend
            .get_mut()
            .map_err(|_| Error::Invalid("physical storage lock poisoned"))?;
        for (segment, ranges) in self.catalogue.segments.iter().zip(&ranges) {
            backend.recover(segment, ranges)?;
        }
        backend.sync()?;
        self.set_recovery_required(false);
        Ok(())
    }

    /// Delete each segment's files wholly before its floor in the published
    /// snapshot `tx`, whose head is `head`, except its newest. Returns how many
    /// were deleted.
    pub fn delete_pruned_files(
        &mut self,
        tx: &impl ReadTransaction,
        head: u64,
    ) -> StorageResult<usize> {
        let backend = self
            .backend
            .get_mut()
            .map_err(|_| Error::Invalid("physical storage lock poisoned"))?;
        let mut deleted = 0;
        for segment in &self.catalogue.segments {
            let floor = metadata::floor(tx, segment.id, head)?;
            deleted += backend.delete_pruned_files(segment, floor)?;
        }
        Ok(deleted)
    }

    /// Append one complete typed row. `commit` selects the file's commit span;
    /// this does not publish a database commit or bind a key. Multiple appends
    /// reuse the active writer and are made durable together by `sync`.
    pub fn append(
        &mut self,
        segment: &str,
        commit: u64,
        row: &ImmutableDataRow,
    ) -> StorageResult<u64> {
        let segment = self.catalogue.segment(segment)?;
        segment.schema.validate_row(row)?;
        let payloads: Vec<_> = row.payloads().collect();
        payloads
            .iter()
            .try_fold(0usize, |n, v| n.checked_add(v.len()).ok_or(Error::Overflow))?;
        self.backend
            .get_mut()
            .map_err(|_| Error::Invalid("physical storage lock poisoned"))?
            .append(segment, commit, &payloads)
    }

    /// Read a physical row, regardless of database publication. A read may flush
    /// the active writer so NippyJar can access its offsets and configuration.
    pub fn get(
        &self,
        segment: &str,
        ordinal: u64,
        options: &ImmutableDataReadOptions,
    ) -> StorageResult<ImmutableDataRow> {
        let segment = self.catalogue.segment(segment)?;
        let projection = segment.schema.projection(options)?;
        let raw = self
            .backend()?
            .get(segment, ordinal, projection.indices())?;
        Ok(projection.decode(&raw.iter().map(Vec::as_slice).collect::<Vec<_>>())?)
    }

    /// Exclusive physical end, including successful buffered appends; zero for
    /// an empty segment. Publication checks it against the metadata boundary.
    pub fn end_ordinal(&self, segment: &str) -> StorageResult<u64> {
        self.backend()?
            .end_ordinal(self.catalogue.segment(segment)?)
    }

    /// Remove the physical tail [from_ordinal, end), including later files.
    /// Does not modify key/range metadata. The caller owns rollback and must not
    /// truncate data still referenced by published metadata.
    pub fn truncate(&mut self, segment: &str, from_ordinal: u64) -> StorageResult<()> {
        self.backend
            .get_mut()
            .map_err(|_| Error::Invalid("physical storage lock poisoned"))?
            .truncate(self.catalogue.segment(segment)?, from_ordinal)
    }

    /// Durably flush all pending file changes before the caller publishes KV.
    pub fn sync(&mut self) -> StorageResult<()> {
        self.backend
            .get_mut()
            .map_err(|_| Error::Invalid("physical storage lock poisoned"))?
            .sync()
    }

    /// Stage a segment-scoped key binding in the caller's transaction. The row
    /// must already exist physically. A key already bound moves to this row.
    /// Abort the transaction on any mutation error.
    pub fn bind_key(
        &self,
        tx: &mut impl WriteTransaction,
        segment: &str,
        key: ImmutableDataKey,
        ordinal: u64,
    ) -> StorageResult<()> {
        let segment = self.catalogue.segment(segment)?;
        self.backend()?.get(segment, ordinal, &[])?;
        metadata::bind_key(tx, segment.id, key, ordinal)
    }

    pub fn get_by_key(
        &self,
        tx: &impl ReadTransaction,
        segment: &str,
        key: ImmutableDataKey,
        options: &ImmutableDataReadOptions,
    ) -> StorageResult<ImmutableDataRow> {
        let id = self.catalogue.segment(segment)?.id;
        let ordinal = metadata::ordinal_for_key(tx, id, key)?.ok_or(Error::NotFound)?;
        self.get(segment, ordinal, options)
            .map_err(missing_metadata_row)
    }

    /// Record one nonempty batch's ordinal range. The caller establishes the
    /// commit's identity and publication; storage only validates physical bounds.
    pub fn record_commit_range(
        &self,
        tx: &mut impl WriteTransaction,
        segment: &str,
        commit: u64,
        range: Range<u64>,
    ) -> StorageResult<()> {
        if range.start >= range.end {
            return Err(Error::Invalid("commit range must be nonempty"));
        }
        let segment = self.catalogue.segment(segment)?;
        self.backend()?
            .read_range(segment, commit, range.clone(), &[])?;
        metadata::record_commit_range(tx, segment.id, commit, range)
    }

    /// Read a caller-published commit range with projection. No entry returns an
    /// empty vector; the caller checks whether the commit exists and is visible.
    pub fn rows_of(
        &self,
        tx: &impl ReadTransaction,
        segment: &str,
        commit: u64,
        options: &ImmutableDataReadOptions,
    ) -> StorageResult<Vec<ImmutableDataRow>> {
        let segment = self.catalogue.segment(segment)?;
        let projection = segment.schema.projection(options)?;
        let Some(range) = metadata::commit_range(tx, segment.id, commit)? else {
            return Ok(vec![]);
        };
        self.backend()?
            .read_range(segment, commit, range, projection.indices())
            .map_err(|err| match err {
                Error::NotFound | Error::Invalid(_) => {
                    Error::Corrupt("commit range refers to missing physical rows")
                }
                other => other,
            })?
            .into_iter()
            .map(|row| Ok(projection.decode(&row.iter().map(Vec::as_slice).collect::<Vec<_>>())?))
            .collect()
    }

    fn backend(&self) -> StorageResult<MutexGuard<'_, Backend>> {
        self.backend
            .lock()
            .map_err(|_| Error::Invalid("physical storage lock poisoned"))
    }
}

fn missing_metadata_row(err: Error) -> Error {
    match err {
        Error::NotFound => Error::Corrupt("key refers to a missing physical row"),
        other => other,
    }
}
