//! Committed reads, shared by `get` and by queries: one storage snapshot,
//! checked against its head, and records materialized from it.

use golemdb_branch::{CommitId, read_head};
use golemdb_cells::{CellKey, CellName, CellReader, reserved};
use golemdb_pruning::{Pruner, PruningConfig};
use golemdb_storage::ReadTransaction;

use crate::{Record, RecordCells, RecordError, Result, state};

/// One committed storage snapshot and its independently selected data target.
/// Pricing uses `head`, never the historical `target`.
pub struct CommittedRead<R> {
    tx: R,
    head: CommitId,
    target: CommitId,
}

impl<R: ReadTransaction> CommittedRead<R> {
    pub fn new(tx: R) -> Result<Self> {
        let head = read_head(&tx)?;
        Ok(Self {
            tx,
            head,
            target: head,
        })
    }

    pub fn head(&self) -> CommitId {
        self.head
    }

    pub fn target(&self) -> CommitId {
        self.target
    }

    pub fn transaction(&self) -> &R {
        &self.tx
    }

    /// Select data at a supported commit without opening another snapshot.
    /// Head reads do not depend on historical metadata or perform history work.
    /// A rejected selection leaves the previous target unchanged.
    pub fn select_target(
        &mut self,
        requested: Option<CommitId>,
        pruning: Option<&PruningConfig>,
    ) -> Result<()> {
        let target = requested.unwrap_or(self.head);
        if target != self.head {
            Pruner::validate_target(&self.tx, self.head.get(), target.get(), pruning)?;
        }
        self.target = target;
        Ok(())
    }

    pub fn cells(&self) -> CellReader<'_, R> {
        if self.target == self.head {
            CellReader::new(&self.tx)
        } else {
            CellReader::at(&self.tx, self.target.get())
        }
    }
}

/// The committed record `id`, as `get` returns it: every cell including
/// `#key`, `#meta` and `#is_live`, or only the projected cells, with missing user
/// cells omitted. The key comes from the record's own `#key` cell.
///
/// For engine readers that already know `id` names a live record, such as a
/// query taking IDs from the index. Unlike `get`, it does not check the key's
/// binding back to `id`. A record with no valid `#key` is
/// [`RecordError::CorruptState`].
pub fn read_committed_by_id<R: ReadTransaction>(
    cell_reader: &CellReader<'_, R>,
    id: u64,
    projection: Option<&[CellName]>,
) -> Result<Record> {
    let identity = cell_reader
        .get(&CellKey::new(id, reserved::KEY))?
        .ok_or(RecordError::CorruptState("record has no #key"))?;
    let key = state::identity_key(&identity).ok_or(RecordError::CorruptState("invalid #key"))?;
    let cells = read_cells(cell_reader, id, projection)?;
    Ok(Record { key, cells })
}

fn read_cells<R: ReadTransaction>(
    cell_reader: &CellReader<'_, R>,
    id: u64,
    projection: Option<&[CellName]>,
) -> Result<RecordCells> {
    let mut values = RecordCells::new();
    match projection {
        Some(names) => {
            for name in names {
                if let Some(value) = cell_reader.get(&CellKey::new(id, name.clone()))? {
                    values.insert(name.clone(), value);
                }
            }
        }
        None => {
            for row in cell_reader.scan_record(id)? {
                let (address, value) = row?;
                values.insert(address.name().into(), value);
            }
        }
    }
    Ok(values)
}
