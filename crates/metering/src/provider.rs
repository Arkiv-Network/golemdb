use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use golemdb_cells::{CellKey, CellReader, CellValue, CellValueChange, system};
use golemdb_storage::ReadTransaction;

use crate::{
    HostMeteringSchema, ModelError, ModelMetadata, Schedule, WeightName,
    model::declared_names,
    persisted::{read_models, read_weights, weight_cell, weight_name},
};

/// Decoded active model, shared across calls and ordinary head advances.
#[derive(Debug)]
pub struct PricingModel {
    pub metadata: ModelMetadata,
    /// Only weights declared by this model's GolemDB and host code versions.
    pub schedule: Schedule,
}

/// Per-call pricing commit plus a reference to immutable model data. The caller
/// supplies a commit from its validated storage view, never an independent head read.
#[derive(Debug, Clone)]
pub struct PricingSnapshot {
    pub commit_id: u64,
    pub model: Arc<PricingModel>,
}

/// Decoded weight from a sealed diff. Names borrow the frozen cell keys; collecting
/// updates does not clone cells or consult the pricing cache. Schema validation
/// belongs to the host-facing weight setter, before staging these cells.
#[derive(Debug)]
pub struct WeightUpdate<'a> {
    version: u64,
    name: &'a str,
    value: u64,
}

/// Shared committed pricing cache. Clones share both state and publication lock.
///
/// Lock order: pricing, then branch, then storage writer. Readers acquire `read`
/// BEFORE selecting their data snapshot and release it after capturing prices.
/// Seal before choosing a pricing guard, with no branch lock held on acquisition.
/// Unchanged-pricing commits hold `read` through persistence; pricing changes hold
/// `publication` across cache preparation, durable commit and state swap.
/// All publishers of the same store must participate; independent engines or
/// external low-level mutations require reopening. Rewind also requires reloading.
#[derive(Debug, Clone)]
pub struct PricingProvider {
    state: Arc<RwLock<PricingState>>,
}

/// Committed cache contents. Replacements are prepared without changing this
/// state; publication swaps the complete value under the provider's write guard.
/// Captured models and weight maps remain immutable and usable by earlier calls.
#[derive(Debug, Clone)]
pub struct PricingState {
    loaded_at: u64,
    active: Arc<PricingModel>,
    pending: Option<ModelMetadata>,
    weights: BTreeMap<u64, Arc<BTreeMap<String, u64>>>,
    declared: Arc<BTreeSet<String>>,
}

impl PricingProvider {
    pub fn load<R: ReadTransaction>(
        reader: &CellReader<'_, R>,
        commit_id: u64,
        host_schemas: &[HostMeteringSchema],
    ) -> Result<Self, ModelError> {
        let models = read_models(reader)?;
        let active = models
            .values()
            .rev()
            .find(|model| model.activation_commit <= commit_id)
            .copied()
            .ok_or(ModelError::CorruptState("no active metering model"))?;
        let mut pending = models
            .values()
            .filter(|model| model.activation_commit > commit_id);
        let next = pending.next().copied();
        if pending.next().is_some() {
            return Err(ModelError::CorruptState("multiple pending metering models"));
        }
        let names = declared_names(
            active.golemdb_code_version,
            active.host_code_version,
            host_schemas,
        )?;
        let mut stored = read_weights(reader, &models)?;
        // A declared model with no weight cells is entirely unpriced, not missing.
        for version in models.keys() {
            stored.entry(*version).or_default();
        }
        let weights = &stored[&active.version];
        for name in names.iter().filter(|name| !weights.contains_key(**name)) {
            tracing::warn!(
                model_version = active.version,
                weight = *name,
                "missing metering weight"
            );
        }
        for name in weights.keys().filter(|name| !names.contains(name.as_str())) {
            tracing::warn!(
                model_version = active.version,
                weight = name.as_str(),
                "ignored undeclared metering weight"
            );
        }
        let declared = Arc::new(names.into_iter().map(str::to_owned).collect());
        let schedule = schedule(active, weights, &declared)?;
        Ok(Self {
            state: Arc::new(RwLock::new(PricingState {
                loaded_at: commit_id,
                active: Arc::new(PricingModel {
                    metadata: active,
                    schedule,
                }),
                pending: next,
                weights: stored
                    .into_iter()
                    .map(|(version, weights)| (version, Arc::new(weights)))
                    .collect(),
                declared,
            })),
        })
    }

    pub fn read(&self) -> Result<RwLockReadGuard<'_, PricingState>, ModelError> {
        self.state.read().map_err(|_| ModelError::Poisoned)
    }

    /// Scan the sealed diff once, decoding only weight updates. An empty result
    /// selects shared publication without rebuilding prices. No pricing lock or
    /// storage access is needed; model installation remains unsupported.
    pub fn collect_weight_updates(
        changes: &[CellValueChange],
    ) -> Result<Vec<WeightUpdate<'_>>, ModelError> {
        let mut updates = Vec::new();
        for change in changes {
            if change.key.record_id() == system::METERING_MODEL.id {
                return Err(ModelError::InvalidConfig(
                    "model installation is not implemented".into(),
                ));
            }
            if change.key.record_id() != system::MODEL_WEIGHT.id {
                continue;
            }
            let (version, name) = weight_name(&change.key)?;
            let value = change
                .after
                .as_ref()
                .filter(|value| !value.is_indexable())
                .and_then(CellValue::as_u64)
                .ok_or(ModelError::CorruptState(
                    "weight patch must be a non-indexed u64",
                ))?;
            updates.push(WeightUpdate {
                version,
                name,
                value,
            });
        }
        Ok(updates)
    }

    /// Hold until the prepared state is installed after confirmed durable success.
    /// A failed commit leaves the current state intact. Poisoning fails closed:
    /// an interrupted publication requires reopening against durable storage.
    pub fn publication(&self) -> Result<RwLockWriteGuard<'_, PricingState>, ModelError> {
        self.state.write().map_err(|_| ModelError::Poisoned)
    }

    /// Convenience for integrations without concurrent publication. Concurrent
    /// readers must instead hold `read()` while selecting data and capturing prices.
    pub fn snapshot(&self, commit_id: u64) -> Result<PricingSnapshot, ModelError> {
        self.read()?.snapshot(commit_id)
    }

    pub fn model_weights(
        &self,
        version: Option<u64>,
    ) -> Result<Arc<BTreeMap<String, u64>>, ModelError> {
        self.read()?.model_weights(version)
    }
}

impl PricingState {
    /// Caller must have selected this commit in the same database instance's
    /// committed state. This is cache access, not a historical storage lookup.
    pub fn snapshot(&self, commit_id: u64) -> Result<PricingSnapshot, ModelError> {
        if commit_id < self.loaded_at
            || self
                .pending
                .is_some_and(|next| commit_id >= next.activation_commit)
        {
            return Err(ModelError::ReloadRequired(commit_id));
        }
        Ok(PricingSnapshot {
            commit_id,
            model: self.active.clone(),
        })
    }

    pub fn pending(&self) -> Option<ModelMetadata> {
        self.pending
    }

    /// Stored weights, including undeclared names excluded from the active schedule.
    /// None selects the active model. Maps are shared, not copied per lookup;
    /// loading a schedule never removes stored weights or filters pending models.
    pub fn model_weights(
        &self,
        version: Option<u64>,
    ) -> Result<Arc<BTreeMap<String, u64>>, ModelError> {
        let version = version.unwrap_or(self.active.metadata.version);
        self.weights
            .get(&version)
            .cloned()
            .ok_or(ModelError::ModelNotFound(version))
    }

    /// Validate a host patch and encode its non-indexed cell. User record caps do
    /// not apply; the connection still checks backend live/changeset size limits.
    pub fn weight_cell(
        &self,
        version: u64,
        name: &str,
        value: u64,
    ) -> Result<(CellKey, CellValue), ModelError> {
        if !self.weights.contains_key(&version) {
            return Err(ModelError::ModelNotFound(version));
        }
        if version != self.active.metadata.version {
            return Err(ModelError::InvalidConfig(
                "only active weights can be changed".into(),
            ));
        }
        if !self.declared.contains(name) {
            return Err(ModelError::InvalidConfig(format!(
                "undeclared weight {name}"
            )));
        }
        Ok(weight_cell(version, name, value))
    }

    /// Build a replacement from the already collected updates before durable writes.
    /// The caller handles empty update lists before acquiring the publication lock.
    /// The setter validated names and versions; check the captured origin and active
    /// version here without revalidating the schema or re-encoding cells.
    pub fn prepare_update(
        &self,
        origin: u64,
        commit: u64,
        updates: &[WeightUpdate<'_>],
    ) -> Result<Self, ModelError> {
        self.snapshot(origin)?;
        let metadata = self.active.metadata;
        let mut weights = (*self.weights[&metadata.version]).clone();
        for update in updates {
            if update.version != metadata.version {
                return Err(ModelError::CorruptState(
                    "weight update is not for the active model",
                ));
            }
            weights.insert(update.name.to_owned(), update.value);
        }
        let active = Arc::new(PricingModel {
            metadata,
            schedule: schedule(metadata, &weights, &self.declared)?,
        });
        let mut next = self.clone();
        next.loaded_at = commit;
        next.active = active;
        next.weights.insert(metadata.version, Arc::new(weights));
        Ok(next)
    }
}

fn schedule(
    metadata: ModelMetadata,
    weights: &BTreeMap<String, u64>,
    declared: &BTreeSet<String>,
) -> Result<Schedule, ModelError> {
    Ok(Schedule::new(
        metadata.golemdb_code_version,
        weights
            .iter()
            .filter(|(name, _)| declared.contains(*name))
            .map(|(name, value)| (WeightName::from(name.clone()), *value)),
    )?)
}
