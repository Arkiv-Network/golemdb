use golemdb_branch::CellRead;
use golemdb_cells::{
    CellKey, CellNameRef, CellValue, CellValueRef, RECORD_ID_END, reserved, system,
};
use golemdb_storage::ReadTransaction;

use crate::{RecordError, RecordKey, Result};

pub(crate) fn binding(key: RecordKey) -> CellKey {
    CellKey::new(system::RECORD_KEYS.id, CellNameRef::raw(&key.0))
}

/// Decode and validate the binding's record-level meaning after cell decoding.
pub(crate) fn record_id(key: RecordKey, binding_value: Option<CellValue>) -> Result<Option<u64>> {
    let Some(value) = binding_value else {
        // Reserved records must have been initialized, including their bindings.
        return if system::by_key(&key.0).is_some() {
            Err(RecordError::CorruptState("reserved record binding missing"))
        } else {
            Ok(None)
        };
    };
    let id = value
        .as_u64()
        .filter(|_| !value.is_indexable())
        .ok_or(RecordError::CorruptState("invalid record binding"))?;
    match system::by_key(&key.0) {
        Some(record) if id != record.id => {
            return Err(RecordError::CorruptState("reserved record ID mismatch"));
        }
        None if id < system::FIRST_USER_RECORD_ID => {
            return Err(RecordError::CorruptState("user key bound to reserved ID"));
        }
        _ => {}
    }
    Ok(Some(id))
}

pub(crate) fn check_identity(key: RecordKey, value: Option<CellValue>) -> Result<()> {
    let identity = value.ok_or(RecordError::CorruptState("bound record has no #key"))?;
    if identity_key(&identity) != Some(key) {
        return Err(RecordError::CorruptState("binding and #key disagree"));
    }
    Ok(())
}

/// The key a record's `#key` cell holds; `None` unless it is a `bytes32` field.
pub(crate) fn identity_key(identity: &CellValue) -> Option<RecordKey> {
    identity
        .as_bytes32()
        .filter(|_| !identity.is_indexable())
        .map(RecordKey)
}

/// The address of user record `id`'s `#is_live` marker.
pub(crate) fn live_key(id: u64) -> CellKey {
    CellKey::new(id, reserved::IS_LIVE)
}

/// A live user record's `#is_live` cell must hold exactly
/// [`CellValueRef::LIVE`]: otherwise the index's live set and the record
/// disagree.
pub(crate) fn check_live(value: Option<&CellValue>) -> Result<()> {
    match value {
        Some(value) if value.as_view() == CellValueRef::LIVE => Ok(()),
        Some(_) => Err(RecordError::CorruptState("invalid #is_live")),
        None => Err(RecordError::CorruptState("user record has no #is_live")),
    }
}

pub(crate) fn allocator_key() -> CellKey {
    CellKey::new(system::ALLOC.id, reserved::NEXT_RECORD_ID)
}

pub(crate) fn next_id<R: ReadTransaction>(cell_reader: &CellRead<'_, R>) -> Result<(u64, u64)> {
    let value = cell_reader
        .get(&allocator_key())?
        .ok_or(RecordError::CorruptState("allocator missing"))?;
    let id = value
        .as_u64()
        .filter(|_| !value.is_indexable())
        .ok_or(RecordError::CorruptState("invalid allocator"))?;
    if id < system::FIRST_USER_RECORD_ID {
        return Err(RecordError::CorruptState("allocator points to reserved ID"));
    }
    // Live cell keys start with their record ID, below the `Cell` graves.
    if id >= RECORD_ID_END {
        return Err(RecordError::RecordIdExhausted);
    }
    Ok((id, id + 1))
}
