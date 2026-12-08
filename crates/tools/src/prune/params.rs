use golemdb_api::FORMAT;
use golemdb_branch::read_head_state;
use golemdb_cells::{CellKey, CellNameRef, CellReader, CellValue, reserved, system};
use golemdb_immutable_data::ImmutableDataConfig;
use golemdb_merkle::HashAlgorithm;
use golemdb_pruning::{PruningConfig, SegmentRetention};
use golemdb_storage::{ReadTransaction, Store};

use super::{PruneError, Result, SUPERBLOCK};

/// What pruning needs from the store, read in one snapshot.
pub(crate) struct StoreParams {
    pub(crate) hash: HashAlgorithm,
    pub(crate) head: u64,
    pub(crate) genesis_id: [u8; 32],
    pub(crate) min_retention: u64,
    /// The declared segments, if immutable data is enabled.
    pub(crate) immutable: Option<ImmutableDataConfig>,
}

impl StoreParams {
    pub(crate) fn read(store: &impl Store) -> Result<Self> {
        let tx = store.begin_read()?;
        let format = tx.get(SUPERBLOCK, b"format")?;
        if format.as_deref() != Some(&FORMAT.to_be_bytes()[..]) {
            return Err(PruneError::Format(format));
        }
        let hash_fn = tx.get(SUPERBLOCK, b"hash_fn")?;
        let hash = (hash_fn.as_deref())
            .and_then(|id| id.try_into().ok())
            .and_then(|id| HashAlgorithm::from_id(u16::from_be_bytes(id)))
            .ok_or(PruneError::HashFunction(hash_fn))?;
        let genesis_id = (tx.get(SUPERBLOCK, b"genesis_id")?)
            .and_then(|id| id.try_into().ok())
            .ok_or(PruneError::Params("genesis_id"))?;
        let cells = CellReader::new(&tx);
        let param = |name: CellNameRef<'static>| cells.get(&CellKey::new(system::PARAMS.id, name));
        let min_retention = (param(reserved::MIN_RETENTION)?.as_ref())
            .and_then(CellValue::as_u64)
            .ok_or(PruneError::Params("#minRetention"))?;
        let immutable = match (
            param(reserved::SHARD_SPAN)?,
            param(reserved::IMMUTABLE_DATA_SEGMENTS)?,
        ) {
            (None, None) => None,
            (Some(span), Some(segments)) => Some(ImmutableDataConfig::decode_segments(
                span.as_u64().ok_or(PruneError::Params("#shardSpan"))?,
                (segments.as_bytes()).ok_or(PruneError::Params("#immutableDataSegments"))?,
            )?),
            _ => return Err(PruneError::Params("immutable-data")),
        };
        Ok(Self {
            hash,
            head: read_head_state(&tx)?.commit_id.get(),
            genesis_id,
            min_retention,
            immutable,
        })
    }

    /// Refuse `config` unless every window covers `#minRetention` and it sets
    /// the retention of exactly the declared segments.
    pub(crate) fn check(&self, config: &PruningConfig) -> Result<()> {
        let min = self.min_retention;
        if config.window() < min {
            return Err(PruneError::BelowMinRetention {
                window: config.window(),
                min,
            });
        }
        let declared: Vec<_> = (self.immutable.iter())
            .flat_map(|config| &config.segments)
            .map(|segment| segment.name.as_str())
            .collect();
        for (name, retention) in config.segment_retentions() {
            if !declared.contains(&name) {
                return Err(PruneError::UnknownSegment(name.into()));
            }
            if let SegmentRetention::Window(window) = retention
                && window < min
            {
                return Err(PruneError::SegmentBelowMinRetention {
                    segment: name.into(),
                    window,
                    min,
                });
            }
        }
        let missing: Vec<String> = (declared.into_iter())
            .filter(|name| config.segment_retentions().all(|(set, _)| set != *name))
            .map(Into::into)
            .collect();
        if !missing.is_empty() {
            return Err(PruneError::MissingSegmentRetention(missing));
        }
        Ok(())
    }
}
