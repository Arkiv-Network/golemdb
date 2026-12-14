use golemdb_history::{HistoryError, Node, ReadOperation};
use golemdb_merkle::{HashProvider, RootRef};
use golemdb_storage::{ReadTransaction, WriteTransaction};

use crate::{
    CELL_TRIE_PATH_BYTES, CellKey, CellScan, CellValue, CellValueRef, Result, USER_CELL_SCAN_START,
    cell_trie::CellTrie, grave_key, history, row, tables,
};

/// Cell storage and commitment over caller-owned transactions.
///
/// Use one hash provider and a root matching the transaction's `Cell` table.
/// `apply` belongs at seal/commit, after the engine has formed a net batch. Seal
/// requires a staged transaction; this interface does not create an overlay.
/// Abort the transaction after any mutation error and publish roots only after
/// commit. `apply` records each change's history with its value (see
/// [`crate::history`]). This layer does not update the index or head, enforce
/// record lifecycle rules, or apply deployment limits: those belong to the
/// engine.
pub struct Cells<'h, H: HashProvider> {
    trie: CellTrie<'h, H>,
}

/// Final requested cell writes. Repeated keys in a batch use the last operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CellChange {
    Put { key: CellKey, value: CellValue },
    Delete { key: CellKey },
}

/// An actual change, retaining complete tagged values for index/history work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellValueChange {
    pub key: CellKey,
    pub before: Option<CellValue>,
    pub after: Option<CellValue>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellsUpdate {
    pub root: RootRef<CELL_TRIE_PATH_BYTES>,
    /// Actual changes only, ordered by complete key, spanning the input batch.
    pub changed_cells: Vec<CellValueChange>,
}

impl<'h, H: HashProvider> Cells<'h, H> {
    pub fn new(hasher: &'h H) -> Self {
        Self {
            trie: CellTrie::new(hasher),
        }
    }

    /// Read a value from the snapshot's `Cell` table. The owned result outlives the transaction.
    /// This is not a proof or an authenticated read against a supplied root.
    pub fn get(&self, tx: &impl ReadTransaction, key: &CellKey) -> Result<Option<CellValue>> {
        CellReader::new(tx).get(key)
    }

    /// Scan one record lazily in name-byte order, including raw reserved names.
    /// Every returned row is owned; only the iterator borrows the transaction.
    pub fn scan_record<'tx, T: ReadTransaction>(
        &self,
        tx: &'tx T,
        record_id: u64,
    ) -> Result<CellScan<'tx, T>> {
        CellReader::new(tx).scan_record(record_id)
    }

    /// Validate a stored root, such as one read from a roots row. Empty/singleton
    /// roots are checked against the `Cell` table from the same snapshot; a
    /// branch root's own row is validated, not its entire subtree or
    /// correspondence with all `Cell` rows.
    pub fn validate_root(
        &self,
        tx: &impl ReadTransaction,
        root: RootRef<CELL_TRIE_PATH_BYTES>,
    ) -> Result<()> {
        self.trie.validate_root(tx, root)
    }

    /// Apply each key's final value once, skipping no-ops and absent deletions.
    /// Affected commitments are checked against the original `Cell` values even
    /// for no-ops. This is not a whole-state audit; the caller must supply the
    /// matching root. New trie rows are stored under `commit`, the commit this
    /// batch publishes; a second batch at the same commit replaces rows, so
    /// only its root stays valid. A change to a cell whose last change (its
    /// removal included) is at `commit` or later fails with
    /// `NonIncreasingCommit`. Each deleted cell leaves a grave after every
    /// live cell (see [`crate::tables::CELL`]). Errors require
    /// aborting the enclosing transaction.
    pub fn apply(
        &self,
        tx: &mut impl WriteTransaction,
        commit: u64,
        root: RootRef<CELL_TRIE_PATH_BYTES>,
        changes: impl IntoIterator<Item = CellChange>,
    ) -> Result<CellsUpdate> {
        // Each live row carries the cell's last change, its chain node; a
        // deleted cell's node is in its grave until it is written again.
        let changes = normalize_changes(changes);
        let (changes, lasts): (Vec<_>, Vec<_>) = (changes.into_iter())
            .map(|(key, after)| {
                let encoded = key.encode();
                let (before, last) = match tx.get(tables::CELL, &encoded)? {
                    Some(stored) => {
                        let (value, node) = row::split(&stored)?;
                        (Some(parse(value)?), Some((node, false)))
                    }
                    None if after.is_some() => {
                        (None, history::grave(tx, &encoded)?.map(|node| (node, true)))
                    }
                    None => (None, None),
                };
                Ok((CellValueChange { key, before, after }, last))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .unzip();
        let root = self.trie.set(tx, commit, root, &changes)?;
        // No-ops were checked by the trie update but write nothing.
        let (changes, lasts): (Vec<_>, Vec<_>) = changes
            .into_iter()
            .zip(lasts)
            .filter(|(change, _)| change.before != change.after)
            .unzip();
        write_values(tx, commit, &changes, lasts)?;
        Ok(CellsUpdate {
            root,
            changed_cells: changes,
        })
    }
}

/// Keep the final operation for each key and return the net batch in key order.
fn normalize_changes(
    changes: impl IntoIterator<Item = CellChange>,
) -> Vec<(CellKey, Option<CellValue>)> {
    let mut changes: Vec<_> = changes
        .into_iter()
        .map(|change| match change {
            CellChange::Put { key, value } => (key, Some(value)),
            CellChange::Delete { key } => (key, None),
        })
        .collect();
    // Stable sorting preserves input order for each key. The value must
    // not affect ordering: the final input operation wins.
    changes.sort_by(|a, b| a.0.cmp(&b.0));
    changes.dedup_by(|later, earlier| {
        if later.0 == earlier.0 {
            // dedup_by keeps the earlier entry; move the last value into it.
            earlier.1 = later.1.take();
            true
        } else {
            false
        }
    });
    changes
}

/// Committed cell reads from a caller-owned snapshot, without a hash provider or
/// branch overlay. Read any associated head metadata from the same transaction.
pub struct CellReader<'tx, R: ReadTransaction> {
    tx: &'tx R,
    target: Option<u64>,
}

impl<'tx, R: ReadTransaction> CellReader<'tx, R> {
    pub fn new(tx: &'tx R) -> Self {
        Self { tx, target: None }
    }

    /// Read state after `commit` using this transaction's history and live cells.
    /// The caller must validate the target against head and retention coverage
    /// in the same snapshot. Missing history alone cannot establish coverage.
    /// These are flat reads, not proofs against a historical root.
    pub fn at(tx: &'tx R, commit: u64) -> Self {
        Self {
            tx,
            target: Some(commit),
        }
    }

    /// Whether this reader resolves cells through history at a selected commit.
    pub fn uses_history(&self) -> bool {
        self.target.is_some()
    }

    pub fn get(&self, key: &CellKey) -> Result<Option<CellValue>> {
        self.with_encoded_value(key, |bytes| {
            bytes
                .map(|bytes| CellValueRef::parse(bytes).map(CellValue::from))
                .transpose()
                .map_err(Into::into)
        })?
    }

    /// Inspect selected borrowed bytes without work callbacks. See
    /// [`Self::with_encoded_value_with_callbacks`] for upfront work authorization.
    pub fn with_encoded_value<T>(
        &self,
        key: &CellKey,
        inspect: impl FnOnce(Option<&[u8]>) -> T,
    ) -> Result<T> {
        self.with_encoded_value_with_callbacks(
            key,
            &mut (),
            |_, _| Ok(()),
            |_, bytes| Ok(inspect(bytes)),
        )
    }

    /// Inspect borrowed bytes before domain parsing/copying. `before` authorizes
    /// each lookup: the live row, a deleted cell's grave, and each change row
    /// a historical read follows; a callback returning `Ok(())` permits
    /// internal reads without charging. Empty pre-images mean absence; missing
    /// selected change rows fail and empty live values remain visible to
    /// validation.
    pub fn with_encoded_value_with_callbacks<C, T, E>(
        &self,
        key: &CellKey,
        context: &mut C,
        mut before: impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
        inspect: impl FnOnce(&mut C, Option<&[u8]>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<crate::CellError> + From<HistoryError>,
    {
        let encoded = key.encode();
        let Some(target) = self.target else {
            before(context, ReadOperation::Lookup(tables::CELL))?;
            return self
                .tx
                .with_value(tables::CELL, &encoded, |raw| {
                    inspect(context, raw.map(row::value).transpose()?)
                })
                .map_err(crate::CellError::from)?;
        };
        history::with_encoded_value(self.tx, &encoded, target, context, before, inspect)
    }

    /// Scan one record in name-byte order. Rows are owned; the iterator borrows
    /// the snapshot and preserves raw reserved-record names. A head scan reads
    /// live cells only. At a historical target, merge the record's live cells
    /// with its graves and emit only cells present at that target. The
    /// caller validates target availability.
    pub fn scan_record(&self, record_id: u64) -> Result<CellScan<'tx, R>> {
        CellScan::new(self.tx, record_id, self.target, b"")
    }

    /// Scan the same name range as branch user-cell scans: names at or after
    /// `$`, excluding `#key` and `#meta`, which callers can point-read separately.
    /// This assumes an admitted user record; it does not validate name grammar.
    /// Use `scan_record` for unrestricted reserved/binary names.
    pub fn scan_user_cells(&self, record_id: u64) -> Result<CellScan<'tx, R>> {
        CellScan::new(self.tx, record_id, self.target, USER_CELL_SCAN_START)
    }
}

fn parse(bytes: &[u8]) -> Result<CellValue> {
    Ok(CellValueRef::parse(bytes).map(CellValue::from)?)
}

/// Write each change's final value under its encoded key, with the change
/// appended to the cell's skip chain: the live row holds the new last node, the
/// `Log` its pre-image and links. A deleted cell's live row goes and its grave
/// holds the deletion's node, after every live cell. A cell written again
/// continues its chain, with an empty pre-image, and its grave goes. Each
/// change's `last` is its last change's node, and whether that is in its
/// grave.
fn write_values(
    tx: &mut impl WriteTransaction,
    commit: u64,
    changes: &[CellValueChange],
    lasts: Vec<Option<(Node, bool)>>,
) -> Result<()> {
    for (change, last) in changes.iter().zip(lasts) {
        let key = change.key.encode();
        let before = last.as_ref().map(|_| {
            change
                .before
                .as_ref()
                .map_or(&[][..], CellValue::encoded_bytes)
        });
        let (last, grave) = last.map_or((None, false), |(node, grave)| (Some(node), grave));
        let node = tables::CELL_CHAINS.append(tx, &key, last.as_ref(), commit, before)?;
        match &change.after {
            Some(value) => {
                tx.put(tables::CELL, &key, &row::join(value.encoded_bytes(), &node))?;
                if grave {
                    tx.delete(tables::CELL, &grave_key(&key))?;
                }
            }
            None => {
                tx.delete(tables::CELL, &key)?;
                tx.put(tables::CELL, &grave_key(&key), &node.grave())?;
            }
        }
    }
    Ok(())
}
