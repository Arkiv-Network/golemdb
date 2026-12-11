use std::path::{Path, PathBuf};

use golemdb_cells::CellLimits;
use golemdb_history::CHANGESET_PREFIX_LEN;
use golemdb_immutable_data::ImmutableDataConfig;
use golemdb_index::IndexKey;
use golemdb_merkle::HashAlgorithm;
use golemdb_metering::{HostMeteringSchema, PricingConfig};
use golemdb_pruning::PruningConfig;
use golemdb_query::QueryLimits;
use golemdb_record::RecordLimits;
use serde::{Deserialize, Serialize};

use crate::{OpenError, OpenResult};

/// Immutable startup values written at commit zero and validated on reopening.
/// Omitted or null `immutable_data` disables immutable storage. Other YAML fields
/// are required except a column's type (defaults to bytes).
/// No admission limit, shard span, compression or hash algorithm is silently
/// selected by the opener. Unknown fields are rejected so unsupported settings
/// cannot be silently ignored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Genesis {
    pub hash_function: HashAlgorithm,
    pub cell_limits: CellLimits,
    pub record_limits: RecordLimits,
    /// Initial model 1 and explicit weights; missing weights remain unpriced.
    pub metering: PricingConfig,
    /// None disables immutable storage. Some requires at least one segment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub immutable_data: Option<ImmutableDataConfig>,
}

impl Genesis {
    pub const fn new(
        hash_function: HashAlgorithm,
        cell_limits: CellLimits,
        record_limits: RecordLimits,
        immutable_data: Option<ImmutableDataConfig>,
        metering: PricingConfig,
    ) -> Self {
        Self {
            hash_function,
            cell_limits,
            record_limits,
            immutable_data,
            metering,
        }
    }

    pub fn from_yaml(yaml: &str) -> OpenResult<Self> {
        let genesis: Self = serde_saphyr::from_str(yaml).map_err(OpenError::Yaml)?;
        genesis.validate_immutable_data()?;
        Ok(genesis)
    }

    /// Read only this explicit path; no environment or implicit file search.
    pub fn load(path: impl AsRef<Path>) -> OpenResult<Self> {
        Self::from_yaml(&std::fs::read_to_string(path).map_err(OpenError::Io)?)
    }

    pub(crate) fn validate(&self, max_key: usize, max_value: usize) -> OpenResult<()> {
        self.validate_immutable_data()?;
        let limits = self.cell_limits;
        if limits.max_cell_name_len == 0 {
            return Err(OpenError::InvalidConfig(
                "max_cell_name_len must be positive".into(),
            ));
        }
        // The longest user key is an index key. Its changeset prepends the commit.
        let name = u64::from(limits.max_cell_name_len);
        let max_live_key_len = IndexKey::max_len(name, limits.max_str_len.into());
        let required_key_len = CHANGESET_PREFIX_LEN as u64 + max_live_key_len;
        // The format reserves 16 KiB for fixed engine values: trie nodes, metadata,
        // root pairs, and canonical single-u16-domain Roaring containers.
        let value = (1 + u64::from(limits.max_bytes_len.max(limits.max_str_len))).max(16 * 1024);
        if required_key_len > max_key as u64 {
            return Err(OpenError::InvalidConfig(format!(
                "configured cells/index changesets need {required_key_len}-byte keys; backend supports {max_key}"
            )));
        }
        if value > max_value as u64 {
            return Err(OpenError::InvalidConfig(format!(
                "configured cells and engine rows need {value}-byte values; backend supports {max_value}"
            )));
        }
        // Reserved pricing names are not subject to user-cell caps, but their
        // actual encodings must fit this backend (including long host names).
        for (key, value) in crate::genesis::pricing_cells(&self.metering) {
            if key
                .encode()
                .len()
                .checked_add(CHANGESET_PREFIX_LEN)
                .is_none_or(|len| len > max_key)
                || value.encoded_bytes().len() > max_value
            {
                return Err(OpenError::InvalidConfig(
                    "metering cells or their changesets exceed backend key/value limits".into(),
                ));
            }
        }
        Ok(())
    }

    fn validate_immutable_data(&self) -> OpenResult<()> {
        if let Some(config) = &self.immutable_data {
            config
                .validate()
                .map_err(|error| OpenError::InvalidConfig(error.to_string()))?;
            if config.segments.is_empty() {
                return Err(OpenError::InvalidConfig(
                    "immutable_data needs at least one segment; use None or omit it to disable"
                        .into(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OpenMode {
    /// Initialize storage with no tables or rows, otherwise validate and reopen.
    #[default]
    CreateIfMissing,
    /// Require a complete initialized database. Never write genesis.
    ExistingOnly,
    /// Require storage with no tables or rows. An existing empty directory is allowed.
    CreateNew,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpenConfig {
    pub genesis: Genesis,
    pub mode: OpenMode,
    /// Caps on what one query may ask for. Opening rejects a
    /// `max_query_depth` above [`QueryLimits::DEPTH_CEILING`] and a
    /// `max_query_limit` of 0.
    pub query_limits: QueryLimits,
    /// Local binary capabilities; names/versions, not persisted weight values.
    pub host_schemas: Vec<HostMeteringSchema>,
    /// Local immutable-file directory; does not affect genesis identity.
    /// `Database::open` defaults to `<database>/immutable-data`. `from_store`
    /// requires an explicit directory when genesis declares immutable segments.
    pub immutable_data_directory: Option<PathBuf>,
    /// Prune inside every commit with these settings; `None` turns pruning off.
    pub pruning: Option<PruningConfig>,
}

impl OpenConfig {
    pub const fn new(genesis: Genesis) -> Self {
        Self {
            genesis,
            mode: OpenMode::CreateIfMissing,
            query_limits: QueryLimits::DEFAULT,
            host_schemas: Vec::new(),
            immutable_data_directory: None,
            pruning: None,
        }
    }

    pub const fn with_mode(mut self, mode: OpenMode) -> Self {
        self.mode = mode;
        self
    }

    /// Admit queries under `query_limits`.
    pub const fn with_query_limits(mut self, query_limits: QueryLimits) -> Self {
        self.query_limits = query_limits;
        self
    }

    pub fn with_host_schemas(mut self, schemas: Vec<HostMeteringSchema>) -> Self {
        self.host_schemas = schemas;
        self
    }

    pub fn with_immutable_data_directory(mut self, directory: impl AsRef<Path>) -> Self {
        self.immutable_data_directory = Some(directory.as_ref().to_path_buf());
        self
    }

    /// Prune inside every commit with `pruning`.
    pub const fn with_pruning(mut self, pruning: PruningConfig) -> Self {
        self.pruning = Some(pruning);
        self
    }

    pub(crate) fn validate(&self, max_key: usize, max_value: usize) -> OpenResult<()> {
        self.genesis.validate(max_key, max_value)?;
        let QueryLimits {
            max_query_depth,
            max_query_limit,
            ..
        } = self.query_limits;
        if max_query_depth > QueryLimits::DEPTH_CEILING {
            return Err(OpenError::InvalidConfig(format!(
                "max_query_depth {max_query_depth} is above the ceiling {}",
                QueryLimits::DEPTH_CEILING
            )));
        }
        if max_query_limit == 0 {
            return Err(OpenError::InvalidConfig(
                "max_query_limit must be positive".into(),
            ));
        }
        Ok(())
    }
}
