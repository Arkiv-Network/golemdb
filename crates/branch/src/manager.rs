use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use golemdb_immutable_data::{ImmutableDataKey, ImmutableDataRow, ImmutableDataStorage};
use golemdb_merkle::HashProvider;
use golemdb_pruning::{Pruner, PruningConfig};
use golemdb_storage::{ReadTransaction, Store};

use crate::{
    BranchError, BranchId, BranchInfo, CellRead, CellWrite, CommitId, OperationError, Result,
    SealedCommit,
    head::read_head,
    immutable::{ImmutableSegments, ImmutableStaging},
    overlay::CellOverlay,
};

// A process-wide counter prevents handle aliasing between independent managers,
// including a manager reopened over the same head after the old one was dropped.
static NEXT_BRANCH_ID: AtomicU64 = AtomicU64::new(0);

struct BranchState {
    commit_id: CommitId,
    overlay: CellOverlay,
    immutable_data: ImmutableStaging,
    sealed: Option<Arc<SealedCommit>>,
}

impl BranchState {
    fn require_open(&self) -> Result<()> {
        if self.sealed.is_some() {
            Err(BranchError::Sealed)
        } else {
            Ok(())
        }
    }

    fn seal(
        &mut self,
        origin: &impl ReadTransaction,
        hasher: &impl HashProvider,
    ) -> Result<Arc<SealedCommit>> {
        if let Some(sealed) = &self.sealed {
            return Ok(Arc::clone(sealed));
        }
        let started = Instant::now();
        let sealed = Arc::new(crate::seal::compute(origin, &self.overlay, hasher)?);
        self.sealed = Some(Arc::clone(&sealed));
        tracing::info!(
            commit_id = sealed.commit_id.get(),
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "seal completed"
        );
        Ok(sealed)
    }
}

type Entry = Arc<Mutex<Option<BranchState>>>;

/// Persistent immutable storage, locked through commit and any file recovery.
pub(crate) struct ImmutableWriter {
    pub storage: ImmutableDataStorage,
    // Set before file changes; cleared only on a resolved outcome and cleanup.
    pub recovery_required: bool,
}

struct Inner<S, H> {
    hasher: H,
    store: S,
    pruner: Option<Pruner>,
    branches: Mutex<BTreeMap<BranchId, Entry>>,
    immutable_segments: ImmutableSegments,
    immutable_writer: Option<Mutex<ImmutableWriter>>,
}

/// Head-only lifecycle with guarded cell state and independent immutable batches.
///
/// Clones share the registry and store. Each branch has its own lock, held
/// for an entire operation; independent branches can execute concurrently when
/// the store supports sharing between threads. No storage snapshot is kept
/// between calls. Every call on a branch ID checks the head in a fresh snapshot
/// acquired *after* locking the branch, then uses that snapshot for cell reads.
/// An in-flight operation may finish over its snapshot if head moves meanwhile;
/// the next call rejects the stale ID. Stale branches are reclaimed when
/// accessed; dropping the last manager clone releases all remaining branches.
///
/// Callbacks should use their supplied view, not re-enter branch operations:
/// the current branch lock is already held and nested calls can deadlock. They
/// can return owned results, but cannot retain views or borrowed scans.
///
/// This layer does not initialize genesis, validate format/hash settings,
/// or authenticate entire tries. The supplied hash
/// provider must match the deployment and is shared by all branch seals. External writers
/// must publish cells, the head's `Roots` row (optional for an empty head) and a strictly
/// increasing head atomically ([`crate::advance_head`] writes both); changing cells under an
/// unchanged head or rewinding it violates this manager's contract.
/// When physical immutable storage is attached, only this manager and its clones
/// may publish head or immutable metadata; independent publishers are unsupported.
///
/// # Callback panics
///
/// An unwinding panic escaping a [`read`](Self::read) or [`write`](Self::write)
/// callback is resumed with its original payload after releasing the branch
/// lock. It is not converted into an [`OperationError`] and does not poison
/// that lock. A write first restores its pre-call overlay, version, and checkpoint
/// state; earlier successful operations remain intact. A read leaves them untouched.
/// If the caller catches the panic, subsequent operations can use the branch,
/// subject to normal head validation.
///
/// This recovery requires unwinding and successful cleanup; it does not apply
/// to `panic = "abort"` or a second panic during unwinding. Only branch state is
/// restored, not side effects performed by the callback outside its cell view.
/// This is not a general guarantee for backend panics: storage snapshot creation
/// and head validation happen before the callback's panic guard, so a panic there
/// can poison the branch lock. See [`commit`](Self::commit) for publication limits.
pub struct Branches<S, H> {
    inner: Arc<Inner<S, H>>,
}

impl<S, H> Clone for Branches<S, H> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<S: Store, H: HashProvider> Branches<S, H> {
    /// Open a manager over an initialized head. `None` disables immutable data.
    /// Takes ownership of supplied immutable storage and recovers it to the durable
    /// head before returning. Its genesis declarations and identity must match the store.
    /// Obtain any independent reader with `storage.reader()` before transferring
    /// ownership, and use it only after this constructor succeeds.
    /// Only this manager and its clones may publish head or immutable metadata
    /// while it owns immutable storage. The store must provide durable commit
    /// and authoritative snapshots after commit errors.
    /// A missing, malformed or unreadable head, or a malformed segment floor with
    /// immutable storage, is rejected by recovery.
    /// `pruning` prunes inside every commit with these settings; `None` disables it.
    pub fn new(
        store: S,
        hasher: H,
        immutable_data: Option<ImmutableDataStorage>,
        pruning: Option<PruningConfig>,
    ) -> Result<Self> {
        let pruner = pruning.map(Pruner::new);
        {
            let tx = store.begin_read()?;
            read_head(&tx)?;
        }
        let mut inner = Inner {
            store,
            hasher,
            pruner,
            branches: Mutex::new(BTreeMap::new()),
            immutable_segments: ImmutableSegments::default(),
            immutable_writer: None,
        };
        if let Some(mut storage) = immutable_data {
            let segments = ImmutableSegments::new(storage.config().clone())?;
            // Exclude publishers while recovering against an authoritative snapshot.
            let tx = inner.store.begin_write()?;
            let head = read_head(&tx)?.get();
            storage.recover(&tx, head)?;
            drop(tx);
            inner.immutable_segments = segments;
            inner.immutable_writer = Some(Mutex::new(ImmutableWriter {
                storage,
                recovery_required: false,
            }));
        }
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    pub fn head(&self) -> Result<CommitId> {
        read_head(&self.inner.store.begin_read()?)
    }

    /// Restore retained state and immutable rows without sealing a successor. Requires exclusive
    /// ownership of the manager and publication rights over its store. Drop
    /// independent managers over the same store before calling this method.
    /// The caller must also exclude independent immutable readers during rewind.
    /// A successful move invalidates all open and sealed branch IDs.
    pub fn rewind(&mut self, to: CommitId) -> Result<CommitId> {
        let inner = Arc::get_mut(&mut self.inner).ok_or(BranchError::RewindUnavailable(
            "rewind requires exclusive access to the branch manager",
        ))?;
        let branches = inner
            .branches
            .get_mut()
            .map_err(|_| BranchError::Poisoned("registry"))?;
        let immutable = inner
            .immutable_writer
            .as_mut()
            .map(|writer| {
                writer
                    .get_mut()
                    .map_err(|_| BranchError::Poisoned("immutable writer"))
            })
            .transpose()?;
        if immutable
            .as_ref()
            .is_some_and(|writer| writer.recovery_required)
        {
            // Includes an earlier unwind whose publication outcome is unknown.
            branches.clear();
        }
        let outcome = crate::rewind::publish(
            &inner.store,
            &inner.hasher,
            inner.pruner.as_ref(),
            immutable,
            to,
        );
        // An unresolved commit may have moved the head. Old handles cannot
        // safely be used again, even if a replacement reaches their height.
        if matches!(
            outcome,
            Ok(true) | Err(BranchError::RecoveryRequired | BranchError::RewindRecovery { .. })
        ) {
            branches.clear();
        }
        outcome.map(|_| to)
    }

    /// The store shared by this manager. Committed readers can open a
    /// snapshot directly; no branch registration or overlay is needed.
    /// Direct writers must obey the publication contract documented on Branches.
    pub fn store(&self) -> &S {
        &self.inner.store
    }

    /// Node-local retention settings shared by publication and historical reads.
    pub fn pruning(&self) -> Option<&PruningConfig> {
        self.inner.pruner.as_ref().map(Pruner::config)
    }

    /// The hash provider shared by this manager. Committed readers use it to
    /// decode index roots in their own snapshot.
    pub fn hasher(&self) -> &H {
        &self.inner.hasher
    }

    /// Open a new independent overlay and its first frame over the current head.
    pub fn begin(&self) -> Result<BranchId> {
        let state = BranchState {
            commit_id: self.head()?,
            overlay: CellOverlay::new(),
            immutable_data: ImmutableStaging::default(),
            sealed: None,
        };
        let branch_id = allocate_branch_id(&NEXT_BRANCH_ID)?;
        self.inner
            .branches
            .lock()
            .map_err(|_| BranchError::Poisoned("registry"))?
            .insert(branch_id, Arc::new(Mutex::new(Some(state))));
        Ok(branch_id)
    }

    /// Read metadata under the branch lock and the usual head validation.
    /// Version counts retained undo entries; sealing does not add journal entries.
    pub fn branch_info(&self, branch_id: BranchId) -> Result<BranchInfo> {
        self.with_branch(branch_id, |state, _| BranchInfo {
            commit_id: state.commit_id,
            branch_id,
            version: state.overlay.version(),
            sealed: state.sealed.is_some(),
        })
    }

    /// Read cells from one validated branch snapshot. Callback errors are kept
    /// separate from errors admitting the operation (such as a stale ID).
    /// Sealed branches remain readable. The `#roots` cell added by sealing is
    /// part of publication and becomes visible only after commit.
    ///
    /// # Panics
    ///
    /// A panic escaping the callback leaves branch state unchanged and is resumed
    /// after releasing the branch lock without poisoning it. See [`Branches`]
    /// for the callback panic contract and its limits.
    pub fn read<T, E>(
        &self,
        branch_id: BranchId,
        operation: impl FnOnce(&CellRead<'_, S::Read<'_>>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, OperationError<E>> {
        self.read_with_origin(branch_id, |_, reader| operation(reader))
    }

    /// Read with the origin selected by the same branch validation.
    pub fn read_with_origin<T, E>(
        &self,
        branch_id: BranchId,
        operation: impl FnOnce(CommitId, &CellRead<'_, S::Read<'_>>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, OperationError<E>> {
        self.with_branch(branch_id, |state, origin| {
            operation(state.commit_id, &CellRead::new(&state.overlay, origin))
                .map_err(OperationError::Operation)
        })
        .map_err(OperationError::Branch)?
    }

    /// Atomically apply one cell operation group after validating its ID.
    /// Returning `Ok` retains all writes. Returning `Err` restores the overlay,
    /// version, and checkpoint state from before this call and returns
    /// [`OperationError::Operation`]. Earlier successful operations are preserved;
    /// no checkpoint is needed to make this callback atomic.
    ///
    /// # Panics
    ///
    /// A panic escaping the callback performs the same restoration as `Err`, then
    /// resumes the original panic after releasing the branch lock without poisoning
    /// it. It is not returned as an error. If the callback catches its own panic
    /// and returns `Ok`, its writes are retained. See [`Branches`] for recovery limits.
    pub fn write<T, E>(
        &self,
        branch_id: BranchId,
        operation: impl FnOnce(&mut CellWrite<'_, S::Read<'_>>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, OperationError<E>> {
        self.write_with_origin(branch_id, |_, writer| operation(writer))
    }

    /// Atomic write with its validated origin; rejected handles never run the callback.
    pub fn write_with_origin<T, E>(
        &self,
        branch_id: BranchId,
        operation: impl FnOnce(CommitId, &mut CellWrite<'_, S::Read<'_>>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, OperationError<E>> {
        self.with_branch(branch_id, |state, origin| {
            state.require_open().map_err(OperationError::Branch)?;
            state
                .overlay
                .write(origin, |writer| operation(state.commit_id, writer))
                .map_err(OperationError::Operation)
        })
        .map_err(OperationError::Branch)?
    }

    pub fn checkpoint(&self, branch_id: BranchId) -> Result<()> {
        self.with_branch(branch_id, |state, _| {
            state.require_open()?;
            state.overlay.checkpoint();
            Ok(())
        })?
    }

    /// Stage a complete row before or after seal, without writing files or KV.
    /// Ordinals start at the published segment end and remain provisional. A key
    /// already bound is rebound to the new row at commit: the newest row wins.
    /// This operation never changes cell checkpoints or BranchInfo::version.
    pub fn immutable_data_append(
        &self,
        branch_id: BranchId,
        segment: &str,
        key: Option<ImmutableDataKey>,
        row: ImmutableDataRow,
    ) -> Result<u64> {
        self.with_branch(branch_id, |state, origin| {
            let segment = self.inner.immutable_segments.get(segment)?;
            state
                .immutable_data
                .append(origin, state.commit_id.get(), segment, key, row)
                .map_err(BranchError::from)
        })?
    }

    /// Remove only this branch's pending tail [from_ordinal, staged_end), before
    /// or after seal. The bound must lie between the origin's published end and
    /// the staged end, inclusive. Removed ordinals become reusable in this
    /// branch. Live cells, their checkpoints and committed rows are untouched.
    pub fn immutable_data_truncate(
        &self,
        branch_id: BranchId,
        segment: &str,
        from_ordinal: u64,
    ) -> Result<()> {
        self.with_branch(branch_id, |state, origin| {
            let segment = self.inner.immutable_segments.get(segment)?;
            state
                .immutable_data
                .truncate(origin, state.commit_id.get(), segment, from_ordinal)
                .map_err(BranchError::from)
        })?
    }

    /// Validate the head, then undo one frame in memory. Only admission reads
    /// storage; the inverse replay itself performs no storage access.
    pub fn rollback(&self, branch_id: BranchId) -> Result<()> {
        self.with_branch(branch_id, |state, _| {
            state.require_open()?;
            state.overlay.rollback()
        })?
    }

    /// Compute cell/index updates and stage physical rows without opening a
    /// store writer. Failure leaves the overlay and checkpoints untouched.
    /// Success freezes cell access. Repeated sealing returns the cached result,
    /// after validating head again; it does not reserve a commit number.
    ///
    /// # Panics
    ///
    /// An unwinding panic during seal computation leaves the branch open, with
    /// its overlay, version, and checkpoints unchanged. The panic is resumed after
    /// releasing the branch lock. The recovery limits on [`Branches`] apply.
    pub fn seal(&self, branch_id: BranchId) -> Result<Arc<SealedCommit>> {
        self.with_branch(branch_id, |state, origin| {
            state.seal(origin, &self.inner.hasher)
        })?
    }

    /// Seal for publication, returning the frozen net changes after releasing
    /// the branch lock. The connection can then choose its publication guards.
    /// Unlike `seal`, a stale branch is consumed with `Conflict`, as in `commit`.
    /// No head is reserved: commit revalidates it and reuses the cached seal.
    pub fn prepare_commit(&self, branch_id: BranchId) -> Result<Arc<SealedCommit>> {
        self.with_slot(branch_id, BranchError::Conflict, |slot, origin| {
            slot.as_mut()
                .ok_or(BranchError::HandleInvalid)?
                .seal(origin, &self.inner.hasher)
        })?
    }

    /// Seal if necessary, then atomically persist the computed rows and head.
    /// Head is checked again inside the storage writer before any row is written.
    /// Success consumes the branch; competitors over the old head become stale.
    /// A failed seal leaves the branch open. A storage failure after sealing
    /// retains the sealed result for retry or discard, subject to head validation.
    /// A live branch whose origin lost the race returns Conflict and is consumed.
    /// Unknown or already invalidated/consumed handles return HandleInvalid.
    /// With physical immutable storage attached, publication appends and syncs
    /// files, then atomically publishes cells, index,
    /// keys, ranges and head. A failed transaction is resolved against durable
    /// metadata before removing unpublished tails. Unresolved outcomes or failed
    /// recovery block further publication until reopen and recovery. Independent
    /// readers can still read intact committed prefixes from published snapshots.
    ///
    /// # Panics
    ///
    /// A panic during seal computation has the same behavior as [`seal`](Self::seal).
    /// An unwinding panic while checking the writer's head or replaying rows drops
    /// the uncommitted transaction before resuming the panic; the sealed result is
    /// retained. If the backend panics inside its consuming transaction `commit`,
    /// the publication outcome and backend usability depend on that backend. The
    /// manager does not guarantee rollback or safe retry in that case. The recovery
    /// limits on [`Branches`] also apply.
    /// A panic during file/metadata publication blocks further publication;
    /// reopen to recover.
    pub fn commit(&self, branch_id: BranchId) -> Result<CommitId> {
        self.commit_with(branch_id, |_, _| Ok::<_, BranchError>(()))
            .map(|(commit, ())| commit)
    }

    /// Prepare connection-owned state from the validated origin and sealed net
    /// diff before persistence. The callback runs under the branch guard, including
    /// when commit seals implicitly. Its error retains the sealed branch for retry.
    /// Return the prepared value only after durable success; callers can then
    /// publish it without another fallible read. The caller must coordinate its
    /// readers with this entire call and the subsequent publication. Do not call
    /// back into this branch from `prepare`.
    pub fn commit_with<T, E: From<BranchError>>(
        &self,
        branch_id: BranchId,
        prepare: impl FnOnce(CommitId, &SealedCommit) -> std::result::Result<T, E>,
    ) -> std::result::Result<(CommitId, T), E> {
        let started = Instant::now();
        let (commit_id, prepared) = self.with_slot(
            branch_id,
            BranchError::Conflict,
            |slot, origin| -> std::result::Result<_, E> {
                let state = slot.as_mut().ok_or(BranchError::HandleInvalid)?;
                let sealed = state.seal(origin, &self.inner.hasher)?;
                let prepared = prepare(state.commit_id, &sealed)?;
                let mut writer = (self.inner.immutable_writer.as_ref())
                    .map(|writer| {
                        writer
                            .lock()
                            .map_err(|_| BranchError::Poisoned("immutable writer"))
                    })
                    .transpose()?;
                // Release the writer lock before propagating panics. File
                // publication remains blocked until reopen/recovery after a panic.
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    crate::commit::publish(
                        &self.inner.store,
                        writer.as_deref_mut(),
                        state.commit_id,
                        &sealed,
                        &state.immutable_data,
                        &self.inner.immutable_segments,
                        &self.inner.hasher,
                        self.inner.pruner.as_ref(),
                    )
                }));
                drop(writer);
                let outcome = match outcome {
                    Ok(result) => result,
                    Err(panic) => resume_unwind(panic),
                };
                match outcome {
                    Ok(commit_id) => {
                        *slot = None;
                        // Publication has succeeded. Registry housekeeping must not
                        // turn that durable success into an apparent commit failure.
                        // Queued callers already holding this entry see None.
                        let _ = self.remove(branch_id);
                        Ok((commit_id, prepared))
                    }
                    Err(BranchError::Conflict) => {
                        *slot = None;
                        self.remove(branch_id)?;
                        Err(BranchError::Conflict.into())
                    }
                    Err(error) => Err(error.into()),
                }
            },
        )??;
        tracing::info!(
            commit_id = commit_id.get(),
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            "commit completed"
        );
        Ok((commit_id, prepared))
    }

    /// Consume a live branch without reverse replay. A stale or already
    /// discarded ID returns `HandleInvalid`; stale state is still released.
    pub fn discard(&self, branch_id: BranchId) -> Result<()> {
        self.with_slot(branch_id, BranchError::HandleInvalid, |slot, _| {
            *slot = None;
        })?;
        self.remove(branch_id)
    }

    fn remove(&self, branch_id: BranchId) -> Result<()> {
        self.inner
            .branches
            .lock()
            .map_err(|_| BranchError::Poisoned("registry"))?
            .remove(&branch_id);
        Ok(())
    }

    /// Ordinary operations receive a live state, never its registry slot.
    fn with_branch<T>(
        &self,
        branch_id: BranchId,
        operation: impl FnOnce(&mut BranchState, &S::Read<'_>) -> T,
    ) -> Result<T> {
        self.with_slot(branch_id, BranchError::HandleInvalid, |slot, origin| {
            let state = slot.as_mut().ok_or(BranchError::HandleInvalid)?;
            Ok(operation(state, origin))
        })?
    }

    /// Keep slot removal, locking, head validation, and panic handling in one
    /// place. Only discard and commit need direct slot access; other operations use
    /// `with_branch` so they cannot remove or replace the state.
    fn with_slot<T>(
        &self,
        branch_id: BranchId,
        stale_error: BranchError,
        operation: impl FnOnce(&mut Option<BranchState>, &S::Read<'_>) -> T,
    ) -> Result<T> {
        let entry = self
            .inner
            .branches
            .lock()
            .map_err(|_| BranchError::Poisoned("registry"))?
            .get(&branch_id)
            .cloned()
            .ok_or(BranchError::HandleInvalid)?;
        // Never wait for a branch while holding the registry lock.
        #[cfg(not(test))]
        let mut slot = entry.lock().map_err(|_| BranchError::Poisoned("branch"))?;
        #[cfg(test)]
        let mut slot =
            crate::test_sync::lock(&entry).map_err(|_| BranchError::Poisoned("branch"))?;
        let commit_id = slot.as_ref().ok_or(BranchError::HandleInvalid)?.commit_id;
        let origin = self.inner.store.begin_read()?;
        if read_head(&origin)? != commit_id {
            *slot = None;
            self.remove(branch_id)?;
            return Err(stale_error);
        }
        // CellOverlay's write guard restores all partial mutations on unwind.
        // Unlock before resuming a callback panic so it cannot poison the lock.
        let result = catch_unwind(AssertUnwindSafe(|| operation(&mut slot, &origin)));
        drop(slot);
        match result {
            Ok(value) => Ok(value),
            Err(panic) => resume_unwind(panic),
        }
    }
}

fn allocate_branch_id(counter: &AtomicU64) -> Result<BranchId> {
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
            next.checked_add(1)
        })
        .map(BranchId::new)
        .map_err(|_| BranchError::BranchNumberExhausted)
}

#[cfg(test)]
#[path = "tests/immutable.rs"]
mod immutable_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausted_counter_never_wraps_or_reuses_numbers() {
        let counter = AtomicU64::new(u64::MAX - 1);
        assert_eq!(
            allocate_branch_id(&counter).unwrap(),
            crate::BranchId::new(u64::MAX - 1)
        );
        for _ in 0..2 {
            assert!(matches!(
                allocate_branch_id(&counter),
                Err(BranchError::BranchNumberExhausted)
            ));
        }
    }
}
