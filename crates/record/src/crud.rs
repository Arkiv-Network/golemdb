use std::sync::Arc;

use golemdb_branch::{BranchId, Branches, CellRead};
use golemdb_cells::CellName;
use golemdb_merkle::HashProvider;
use golemdb_metering::{Accounting, Budget, ReadMeter, WriteMeter};
use golemdb_storage::Store;

use crate::{
    CreateEntry, Effects, Outcome, PatchEntry, ReadTarget, Record, RecordError, RecordKey, Result,
    WritePricing, admission,
    committed::committed_snapshot,
    plan::{self, WritePlan},
    read,
};

/// Record semantics over guarded branch views. Every operation requires an
/// explicit budget and returns an outcome with the selected pricing commit.
/// Failed writes retain no effects. Every write uses the supplied pricing;
/// explicit zero weights preserve full accounting while keeping calls free.
pub struct Records<S, H> {
    branches: Branches<S, H>,
    pricing: Arc<WritePricing>,
}

impl<S, H> Clone for Records<S, H> {
    fn clone(&self) -> Self {
        Self {
            branches: self.branches.clone(),
            pricing: self.pricing.clone(),
        }
    }
}

impl<S: Store, H: HashProvider> Records<S, H> {
    pub fn new(branches: Branches<S, H>, pricing: WritePricing) -> Self {
        Self {
            branches,
            pricing: Arc::new(pricing),
        }
    }

    /// Read a full record or a projection from one validated snapshot.
    pub fn get(
        &self,
        target: ReadTarget,
        key: RecordKey,
        projection: Option<&[CellName]>,
        budget: Budget,
    ) -> Outcome<Record, RecordError> {
        let mut priced_at = None;
        let mut accounting = Accounting::default();
        // Lock before selecting storage, then release after capturing matching
        // prices. Publication may advance while this call uses its immutable view.
        let pricing = match self.pricing.provider.read() {
            Ok(pricing) => pricing,
            Err(error) => return Outcome::new(Err(error.into()), None, Effects::default()),
        };
        let read = |origin: golemdb_branch::CommitId, reader: &CellRead<'_, S::Read<'_>>| {
            let snapshot = pricing.snapshot(origin.get())?;
            drop(pricing);
            priced_at = Some(origin);
            let mut meter = ReadMeter::new(&snapshot.model.schedule, budget);
            let result = read::get(reader, key, projection, &mut meter);
            accounting = meter.into_accounting();
            result
        };
        let result = match target {
            ReadTarget::Branch(branch) => self
                .branches
                .read_with_origin(branch, read)
                .map_err(Into::into),
            target => {
                let commit = match target {
                    ReadTarget::Commit(c) => Some(c),
                    _ => None,
                };
                match committed_snapshot(self.branches.store(), commit) {
                    Ok((tx, head)) => read(head, &CellRead::committed(&tx)),
                    Err(error) => {
                        if let RecordError::CommitUnavailable { head, .. } = &error {
                            priced_at = Some(*head);
                        }
                        Err(error)
                    }
                }
            }
        };
        Outcome::new(result, priced_at, Effects::default()).with_accounting(accounting)
    }

    /// Admit and plan without writes, approve the complete cost, then apply.
    /// Zero and nonzero schedules use the same metered execution path.
    pub fn create(
        &self,
        branch: BranchId,
        key: RecordKey,
        entries: Vec<CreateEntry>,
        budget: Budget,
    ) -> Outcome<RecordKey, RecordError> {
        self.execute_write(branch, budget, |reader, pricing, meter| {
            admission::base(key, meter)?;
            let values = admission::create(&pricing.cell_limits, entries, meter)?;
            Ok((
                key,
                plan::create(reader, key, values, pricing.record_limits, meter)?,
            ))
        })
    }

    /// Explicit writes may change kind; set preserves kind and requires a cell.
    /// No-ops pay only for admission and reads, and do not advance the journal.
    pub fn patch(
        &self,
        branch: BranchId,
        key: RecordKey,
        entries: Vec<PatchEntry>,
        budget: Budget,
    ) -> Outcome<(), RecordError> {
        self.execute_write(branch, budget, |reader, pricing, meter| {
            admission::base(key, meter)?;
            let changes = admission::patch(&pricing.cell_limits, entries, meter)?;
            Ok((
                (),
                plan::patch(reader, key, changes, pricing.record_limits, meter)?,
            ))
        })
    }

    /// Delete live cells, identity and binding; never rewind the allocator.
    pub fn delete(
        &self,
        branch: BranchId,
        key: RecordKey,
        budget: Budget,
    ) -> Outcome<(), RecordError> {
        self.execute_write(branch, budget, |reader, _, meter| {
            admission::base(key, meter)?;
            Ok(((), plan::delete(reader, key, meter)?))
        })
    }

    fn execute_write<T>(
        &self,
        branch: BranchId,
        budget: Budget,
        operation: impl FnOnce(
            &CellRead<'_, S::Read<'_>>,
            &WritePricing,
            &mut WriteMeter<'_>,
        ) -> Result<(T, WritePlan)>,
    ) -> Outcome<T, RecordError> {
        let mut priced_at = None;
        let mut effects = Effects::default();
        let mut accounting = Accounting::default();
        let committed_pricing = match self.pricing.provider.read() {
            Ok(pricing) => pricing,
            Err(error) => return Outcome::new(Err(error.into()), None, effects),
        };
        let result = self
            .branches
            .write_with_origin(branch, |origin, writer| {
                let pricing = &self.pricing;
                // Pricing was locked before branch/storage selection. Keep the
                // captured immutable schedule and release the publication lock.
                let snapshot = committed_pricing.snapshot(origin.get())?;
                drop(committed_pricing);
                priced_at = Some(origin);
                let mut meter = WriteMeter::new(&snapshot.model.schedule, pricing.depths, budget);
                let (value, plan) = match operation(&writer.as_read(), pricing, &mut meter) {
                    Ok(planned) => planned,
                    Err(error) => {
                        accounting = meter.into_accounting();
                        return Err(error);
                    }
                };
                let approved = match meter.finish() {
                    Ok(accounting) => accounting,
                    Err(failure) => {
                        accounting = failure.accounting.clone();
                        return Err(failure.into());
                    }
                };
                // The immutable read view is gone. No other operation can change
                // this branch between planning and application under this guard.
                effects = plan.apply(writer);
                accounting = approved;
                Ok(value)
            })
            .map_err(Into::into);
        Outcome::new(result, priced_at, effects).with_accounting(accounting)
    }
}
