use crate::Metered;
use crate::open::OpenedStore;
use std::{
    ops::{Range, RangeInclusive},
    sync::Arc,
};

use golemdb_branch::{Branches, read_head};
use golemdb_immutable_data::{
    ImmutableDataReader, ImmutableDataStorage, ImmutableDataStorageError, StorageResult,
};
use golemdb_merkle::{Blake3Hasher, HashProvider, Keccak256Hasher};
use golemdb_metering::{PricingProvider, PricingSnapshot, PricingState};
use golemdb_pruning::PruningConfig;
use golemdb_query::{FetchAndSort, Queries};
use golemdb_record::{Records, WritePricing};
use golemdb_storage::Store;

use crate::{
    Api, ApiError, BranchId, BranchInfo, CommitId, CountOp, Genesis, HashAlgorithm,
    ImmutableDataAddress, ImmutableDataKey, ImmutableDataOrdinal, ImmutableDataReadOptions,
    ImmutableDataRow, ImmutableDataSchema, MeteringModelInfo, ModelInstallation, ModelWeights,
    OpenConfig, OpenInfo, OpenResult, QueryOp, QueryPage, ReadTarget, Record, RecordKey, RecordOp,
    Result, SealInfo, op,
};

/// Cloneable public database handle. Clones share one engine and branch registry;
/// a branch begun through one clone can be used through any other clone.
/// Dropping the last clone discards pending work; only commit publishes it.
///
/// Backend and hash-provider types stay inside the engine. Dispatch occurs once
/// per API operation; hashing within an operation uses a concrete provider.
/// No storage writer or unrestricted cell access is exposed by this handle.
#[derive(Clone)]
pub struct Database {
    inner: Arc<dyn Api + Send + Sync>,
    genesis: Genesis,
    info: OpenInfo,
}

impl Database {
    /// Initialize a fresh memory store. Clone the handle to share its branches.
    /// For host code declarations, use `from_store(MemoryStore::new(), config)`.
    pub fn open_memory(genesis: &Genesis) -> OpenResult<Self> {
        crate::open::open_store(
            golemdb_storage::MemoryStore::new(),
            &OpenConfig::new(genesis.clone()),
        )?
        .into_database(None)
    }

    /// Initialize or validate a caller-supplied store. Separate calls create
    /// separate branch registries, even over shared storage. The engine keeps
    /// clones of `store`, so its clones must share state, as the clones of
    /// `MemoryStore` and `MdbxStore` do. With immutable segments, supply
    /// `OpenConfig::with_immutable_data_directory` and use one engine (or its
    /// clones) for publication; the directory is exclusively owned.
    /// Runtime pricing publication also requires one engine (or its clones) per
    /// store. Independent engines do not share pricing caches/publication locks.
    pub fn from_store<S: Store + Clone + Send + Sync + 'static>(
        store: S,
        config: &OpenConfig,
    ) -> OpenResult<Self> {
        if config.genesis.immutable_data.is_some() && config.immutable_data_directory.is_none() {
            return Err(crate::OpenError::InvalidConfig(
                "from_store requires an immutable-data directory for declared segments".into(),
            ));
        }
        crate::open::open_store(store, config)?
            .into_database(config.immutable_data_directory.clone())
    }

    /// Open MDBX storage with default capacity settings. Clone a live handle to
    /// share its environment; close all handles before independently reopening
    /// the same path. Immutable files default to `<path>/immutable-data` unless
    /// `OpenConfig` supplies a different directory.
    pub fn open(path: impl AsRef<std::path::Path>, config: &OpenConfig) -> OpenResult<Self> {
        Self::open_with_options(path, config, crate::MdbxOptions::default())
    }

    /// Open MDBX with local capacity settings, which do not affect genesis identity.
    pub fn open_with_options(
        path: impl AsRef<std::path::Path>,
        config: &OpenConfig,
        options: crate::MdbxOptions,
    ) -> OpenResult<Self> {
        let directory = config
            .immutable_data_directory
            .clone()
            .unwrap_or_else(|| path.as_ref().join("immutable-data"));
        crate::open::open_mdbx(path, config, options)?.into_database(Some(directory))
    }

    /// Immutable deployment configuration validated at opening.
    pub fn genesis(&self) -> &Genesis {
        &self.genesis
    }

    /// Opening snapshot, shared in meaning by all clones. Use Api::head for the
    /// current head, or ReadTarget::Head for a consistent current record read.
    pub fn info(&self) -> &OpenInfo {
        &self.info
    }

    pub(crate) fn from_opened<S: Store + Clone + Send + Sync + 'static>(
        opened: OpenedStore<S>,
        immutable_data_directory: Option<std::path::PathBuf>,
    ) -> OpenResult<Self> {
        let genesis = opened.genesis().clone();
        let info = *opened.info();
        let pruning = opened.pruning().cloned();
        let (store, pricing_provider) = opened.into_parts();
        let immutable_data = genesis
            .immutable_data
            .as_ref()
            .map(|config| match immutable_data_directory {
                // Opening touches only the directory, so its I/O errors are path failures.
                Some(directory) => {
                    ImmutableDataStorage::open(config.clone(), info.genesis_id, directory).map_err(
                        |error| match error {
                            ImmutableDataStorageError::Io(error) => crate::OpenError::Io(error),
                            error => error.into(),
                        },
                    )
                }
                None => ImmutableDataStorage::in_memory(config.clone(), info.genesis_id)
                    .map_err(Into::into),
            })
            .transpose()?;
        let pricing = WritePricing::new(
            Arc::new(pricing_provider),
            genesis.cell_limits,
            genesis.record_limits,
        );
        let inner: Arc<dyn Api + Send + Sync> = match genesis.hash_function {
            HashAlgorithm::Keccak256 => Arc::new(Inner::new(
                store,
                Keccak256Hasher,
                immutable_data,
                pricing,
                pruning,
            )?),
            HashAlgorithm::Blake3 => Arc::new(Inner::new(
                store,
                Blake3Hasher,
                immutable_data,
                pricing,
                pruning,
            )?),
        };
        Ok(Self {
            inner,
            genesis,
            info,
        })
    }
}

impl Api for Database {
    fn create(&self, branch: BranchId, operation: RecordOp<op::Create>) -> Metered<RecordKey> {
        self.inner.create(branch, operation)
    }
    fn get(&self, target: ReadTarget, operation: RecordOp<op::Get>) -> Metered<Record> {
        self.inner.get(target, operation)
    }
    fn patch(&self, branch: BranchId, operation: RecordOp<op::Patch>) -> Metered<()> {
        self.inner.patch(branch, operation)
    }
    fn delete(&self, branch: BranchId, operation: RecordOp<op::Delete>) -> Metered<()> {
        self.inner.delete(branch, operation)
    }
    fn query(&self, commit_id: Option<CommitId>, operation: QueryOp) -> Metered<QueryPage> {
        self.inner.query(commit_id, operation)
    }
    fn count(&self, commit_id: Option<CommitId>, operation: CountOp) -> Metered<u64> {
        self.inner.count(commit_id, operation)
    }
    fn metering_model(&self, commit_id: Option<CommitId>) -> Result<MeteringModelInfo> {
        self.inner.metering_model(commit_id)
    }
    fn model_weights(
        &self,
        commit_id: Option<CommitId>,
        version: Option<u64>,
    ) -> Result<ModelWeights> {
        self.inner.model_weights(commit_id, version)
    }
    fn set_weight(&self, branch: BranchId, version: u64, name: &str, value: u64) -> Result<()> {
        self.inner.set_weight(branch, version, name, value)
    }
    fn install_model(&self, branch: BranchId, model: ModelInstallation) -> Result<()> {
        self.inner.install_model(branch, model)
    }
    fn head(&self) -> Result<CommitId> {
        self.inner.head()
    }
    fn begin(&self) -> Result<BranchId> {
        self.inner.begin()
    }
    fn branch_info(&self, branch: BranchId) -> Result<BranchInfo> {
        self.inner.branch_info(branch)
    }
    fn checkpoint(&self, branch: BranchId) -> Result<()> {
        self.inner.checkpoint(branch)
    }
    fn rollback(&self, branch: BranchId) -> Result<()> {
        self.inner.rollback(branch)
    }
    fn seal(&self, branch: BranchId) -> Result<SealInfo> {
        self.inner.seal(branch)
    }
    fn commit(&self, branch: BranchId) -> Result<CommitId> {
        self.inner.commit(branch)
    }
    fn discard(&self, branch: BranchId) -> Result<()> {
        self.inner.discard(branch)
    }

    fn immutable_data_schema(&self, segment: &str) -> Result<ImmutableDataSchema> {
        self.inner.immutable_data_schema(segment)
    }
    fn immutable_data_append(
        &self,
        branch: BranchId,
        segment: &str,
        key: Option<ImmutableDataKey>,
        row: ImmutableDataRow,
    ) -> Result<ImmutableDataOrdinal> {
        self.inner.immutable_data_append(branch, segment, key, row)
    }
    fn immutable_data_truncate(
        &self,
        branch: BranchId,
        segment: &str,
        from_ordinal: ImmutableDataOrdinal,
    ) -> Result<()> {
        self.inner
            .immutable_data_truncate(branch, segment, from_ordinal)
    }
    fn immutable_data_get(
        &self,
        segment: &str,
        address: ImmutableDataAddress,
        options: &ImmutableDataReadOptions,
    ) -> Result<ImmutableDataRow> {
        self.inner.immutable_data_get(segment, address, options)
    }
    fn immutable_data_ordinal_of(
        &self,
        segment: &str,
        key: ImmutableDataKey,
    ) -> Result<ImmutableDataOrdinal> {
        self.inner.immutable_data_ordinal_of(segment, key)
    }
    fn immutable_data_range_of(
        &self,
        segment: &str,
        commit: CommitId,
    ) -> Result<Range<ImmutableDataOrdinal>> {
        self.inner.immutable_data_range_of(segment, commit)
    }
    fn immutable_data_rows_of(
        &self,
        segment: &str,
        commit: CommitId,
        options: &ImmutableDataReadOptions,
    ) -> Result<Vec<ImmutableDataRow>> {
        self.inner.immutable_data_rows_of(segment, commit, options)
    }
}

/// The most `And` / `Or` / `Not` levels a query's filter may nest. Hardcoded
/// for now: it will be read from genesis (`#maxQueryDepth`) in the scope of
/// issues #48 and #49.
const MAX_QUERY_DEPTH: u32 = 64;

/// The most records a query returns: a query with no limit that matches more
/// returns the first ones in query order, and a larger limit fails as
/// `LimitExceeded`. Hardcoded for now: it will be read from genesis
/// (`#maxQueryLimit`) in the scope of issues #48 and #49.
const MAX_QUERY_LIMIT: u32 = 100;

/// The most keys a query sorts by: more fail as `LimitExceeded`. Hardcoded
/// for now: it will be read from genesis (`#maxSortKeys`) in the scope of
/// issues #48 and #49.
const MAX_SORT_KEYS: u32 = 4;

/// All layers share one store, through clones of its handle, and record and
/// branch share one branch registry. Immutable reads use the store and reader
/// directly, with head and metadata taken from the same committed snapshot.
/// Branches own the immutable writer and coordinate publication and recovery.
struct Inner<S, H> {
    store: S,
    immutable_reader: Option<ImmutableDataReader>,
    branches: Branches<S, H>,
    records: Records<S, H>,
    queries: Queries<S, H>,
    pricing: Arc<PricingProvider>,
}

impl<S: Store + Clone, H: HashProvider + Clone> Inner<S, H> {
    fn new(
        store: S,
        hasher: H,
        immutable_data: Option<ImmutableDataStorage>,
        pricing: WritePricing,
        pruning: Option<PruningConfig>,
    ) -> OpenResult<Self> {
        let immutable_reader = immutable_data.as_ref().map(ImmutableDataStorage::reader);
        // Recover before exposing the reader through the completed database handle.
        let branches = Branches::new(store.clone(), hasher.clone(), immutable_data, pruning)?;
        let pricing_provider = pricing.provider.clone();
        let records = Records::new(branches.clone(), pricing);
        // Every node of a deployment must sort the same way, since the
        // strategy decides what a sorted query reads, and so its cost.
        // Hardcoded for now, as the caps are.
        let queries = Queries::new(
            store.clone(),
            hasher,
            Some(MAX_QUERY_DEPTH),
            Some(MAX_QUERY_LIMIT),
            Some(MAX_SORT_KEYS),
            FetchAndSort,
        );
        Ok(Self {
            store,
            immutable_reader,
            branches,
            records,
            queries,
            pricing: pricing_provider,
        })
    }
}

impl<S: Store, H: HashProvider> Inner<S, H> {
    fn pricing_snapshot(
        &self,
        pricing: &PricingState,
        commit_id: Option<CommitId>,
    ) -> Result<PricingSnapshot> {
        // The caller holds the pricing read guard before selecting storage, so
        // publication cannot separate this head from its cached weights.
        let tx = self.store.begin_read().map_err(ApiError::internal)?;
        let head = read_head(&tx)?;
        if let Some(requested) = commit_id
            && requested != head
        {
            return Err(ApiError::CommitUnavailable { requested, head });
        }
        pricing.snapshot(head.get()).map_err(Into::into)
    }
    fn immutable_reader(&self) -> Result<&ImmutableDataReader> {
        self.immutable_reader.as_ref().ok_or(ApiError::NotFound)
    }
    /// Keep head, segment visibility and immutable metadata in the same snapshot.
    fn read_immutable<T>(
        &self,
        segment: &str,
        read: impl FnOnce(&ImmutableDataReader, &S::Read<'_>, RangeInclusive<u64>) -> StorageResult<T>,
    ) -> Result<T> {
        let reader = self.immutable_reader()?;
        let tx = self.store.begin_read().map_err(ApiError::internal)?;
        let visible = self.immutable_visible_commits(reader, &tx, segment)?;
        read(reader, &tx, visible).map_err(Into::into)
    }
    /// Commits of `segment` readable in `tx`: from the later of its floor and
    /// window start to head.
    fn immutable_visible_commits(
        &self,
        reader: &ImmutableDataReader,
        tx: &S::Read<'_>,
        segment: &str,
    ) -> Result<RangeInclusive<u64>> {
        let head = read_head(tx)?.get();
        let cutoff = (self.branches.pruning())
            .map_or(0, |pruning| pruning.segment_retention(segment).cutoff(head));
        Ok(reader.floor(tx, segment, head)?.max(cutoff)..=head)
    }
}

impl<S: Store, H: HashProvider> Api for Inner<S, H> {
    fn create(&self, branch: BranchId, operation: RecordOp<op::Create>) -> Metered<RecordKey> {
        let (key, budget, entries) = operation.into_create();
        self.records.create(branch, key, entries, budget).into()
    }
    fn get(&self, target: ReadTarget, operation: RecordOp<op::Get>) -> Metered<Record> {
        self.records
            .get(
                target,
                operation.record_key(),
                operation.names(),
                operation.budget(),
            )
            .into()
    }
    fn patch(&self, branch: BranchId, operation: RecordOp<op::Patch>) -> Metered<()> {
        let (key, budget, entries) = operation.into_patch();
        self.records.patch(branch, key, entries, budget).into()
    }
    fn delete(&self, branch: BranchId, operation: RecordOp<op::Delete>) -> Metered<()> {
        self.records
            .delete(branch, operation.record_key(), operation.budget())
            .into()
    }
    fn query(&self, commit: Option<CommitId>, operation: QueryOp) -> Metered<QueryPage> {
        let (request, budget) = operation.into_parts();
        self.queries.query_report(commit, request, budget).into()
    }
    fn count(&self, commit: Option<CommitId>, operation: CountOp) -> Metered<u64> {
        let (filter, budget) = operation.into_parts();
        self.queries.count_report(commit, filter, budget).into()
    }
    fn metering_model(&self, commit_id: Option<CommitId>) -> Result<MeteringModelInfo> {
        let pricing = self.pricing.read()?;
        let snapshot = self.pricing_snapshot(&pricing, commit_id)?;
        Ok(MeteringModelInfo {
            commit_id: CommitId::new(snapshot.commit_id),
            active: snapshot.model.metadata.into(),
            pending: pricing.pending().map(Into::into),
        })
    }
    fn model_weights(
        &self,
        commit_id: Option<CommitId>,
        version: Option<u64>,
    ) -> Result<ModelWeights> {
        let pricing = self.pricing.read()?;
        let snapshot = self.pricing_snapshot(&pricing, commit_id)?;
        let version = version.unwrap_or(snapshot.model.metadata.version);
        Ok(ModelWeights {
            commit_id: CommitId::new(snapshot.commit_id),
            version,
            weights: pricing.model_weights(Some(version))?,
        })
    }
    fn set_weight(&self, branch: BranchId, version: u64, name: &str, value: u64) -> Result<()> {
        crate::metering_admin::set_weight(
            &self.branches,
            &self.pricing,
            branch,
            version,
            name,
            value,
        )
    }
    fn install_model(&self, _branch: BranchId, _model: ModelInstallation) -> Result<()> {
        Err(ApiError::NotImplemented {
            operation: "install_model",
        })
    }
    fn head(&self) -> Result<CommitId> {
        self.branches.head().map_err(Into::into)
    }
    fn begin(&self) -> Result<BranchId> {
        self.branches.begin().map_err(Into::into)
    }
    fn branch_info(&self, branch: BranchId) -> Result<BranchInfo> {
        self.branches.branch_info(branch).map_err(Into::into)
    }
    fn checkpoint(&self, branch: BranchId) -> Result<()> {
        self.branches.checkpoint(branch).map_err(Into::into)
    }
    fn rollback(&self, branch: BranchId) -> Result<()> {
        self.branches.rollback(branch).map_err(Into::into)
    }
    fn seal(&self, branch: BranchId) -> Result<SealInfo> {
        self.branches
            .seal(branch)
            .map(|sealed| SealInfo::from(sealed.as_ref()))
            .map_err(Into::into)
    }
    fn commit(&self, branch: BranchId) -> Result<CommitId> {
        // Freeze cells and release the branch lock before choosing a pricing guard.
        // Commit reuses this seal and rechecks head, rejecting a competing publication.
        let sealed = self.branches.prepare_commit(branch)?;
        let updates = PricingProvider::collect_weight_updates(&sealed.cells.changed_cells)?;
        if updates.is_empty() {
            // Same schedule at either head: readers can capture prices throughout
            // this commit. A pricing-changing publisher still requires exclusion.
            let _pricing = self.pricing.read()?;
            return self.branches.commit(branch).map_err(Into::into);
        }
        // Publication lock order: pricing -> branch -> store writer. Never acquire
        // this write guard inside a branch callback while readers wait for that branch.
        let mut pricing = self.pricing.publication()?;
        let (commit, replacement) = self.branches.commit_with(branch, |origin, sealed| {
            pricing
                .prepare_update(origin.get(), sealed.commit_id.get(), &updates)
                .map_err(ApiError::from)
        })?;
        *pricing = replacement;
        Ok(commit)
    }
    fn discard(&self, branch: BranchId) -> Result<()> {
        self.branches.discard(branch).map_err(Into::into)
    }

    fn immutable_data_schema(&self, segment: &str) -> Result<ImmutableDataSchema> {
        self.immutable_reader()?
            .schema(segment)
            .cloned()
            .map_err(Into::into)
    }
    fn immutable_data_append(
        &self,
        branch: BranchId,
        segment: &str,
        key: Option<ImmutableDataKey>,
        row: ImmutableDataRow,
    ) -> Result<ImmutableDataOrdinal> {
        self.branches
            .immutable_data_append(branch, segment, key, row)
            .map_err(Into::into)
    }
    fn immutable_data_truncate(
        &self,
        branch: BranchId,
        segment: &str,
        from_ordinal: ImmutableDataOrdinal,
    ) -> Result<()> {
        self.branches
            .immutable_data_truncate(branch, segment, from_ordinal)
            .map_err(|error| {
                // This operation's bounds error is caller input. Invalid physical
                // writer state during publication must remain an internal error.
                match error {
                    golemdb_branch::BranchError::ImmutableData(
                        golemdb_immutable_data::ImmutableDataStorageError::Invalid(message),
                    ) => ApiError::invalid_argument(message),
                    error => error.into(),
                }
            })
    }
    fn immutable_data_get(
        &self,
        segment: &str,
        address: ImmutableDataAddress,
        options: &ImmutableDataReadOptions,
    ) -> Result<ImmutableDataRow> {
        self.read_immutable(segment, |reader, tx, visible| {
            reader.get(tx, visible, segment, address, options)
        })
    }
    fn immutable_data_ordinal_of(
        &self,
        segment: &str,
        key: ImmutableDataKey,
    ) -> Result<ImmutableDataOrdinal> {
        self.read_immutable(segment, |reader, tx, visible| {
            reader.ordinal_of(tx, visible, segment, key)
        })
    }
    fn immutable_data_range_of(
        &self,
        segment: &str,
        commit: CommitId,
    ) -> Result<Range<ImmutableDataOrdinal>> {
        self.read_immutable(segment, |reader, tx, visible| {
            reader.range_of(tx, visible, segment, commit.get())
        })
    }
    fn immutable_data_rows_of(
        &self,
        segment: &str,
        commit: CommitId,
        options: &ImmutableDataReadOptions,
    ) -> Result<Vec<ImmutableDataRow>> {
        self.read_immutable(segment, |reader, tx, visible| {
            reader.rows_of(tx, visible, segment, commit.get(), options)
        })
    }
}
