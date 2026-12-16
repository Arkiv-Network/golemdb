//! Complete cell addresses: `record_id` (eight bytes BE) followed by the name.
//! After every live cell, the graves hold a row `GRAVE ‖ record_id ‖ name`
//! per deleted cell (see [`grave_key`]), until pruning sweeps it.

use core::fmt;

use crate::{CellName, CellNameRef};

/// The first byte of every grave's key; `[GRAVE]` starts the graves. No live
/// key starts with it: a live key starts with its record ID, and record IDs
/// stay below [`RECORD_ID_END`].
pub(crate) const GRAVE: u8 = 0xFF;

/// Record IDs are below this, the first ID whose leading byte is [`GRAVE`]:
/// record allocation refuses it, so the graves sort after every live cell.
pub const RECORD_ID_END: u64 = (GRAVE as u64) << 56;

/// A complete address in the Cell table. Ordering matches encoded byte order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CellKey {
    record_id: u64,
    name: CellName,
}

impl CellKey {
    pub fn new(record_id: u64, name: impl Into<CellName>) -> Self {
        Self {
            record_id,
            name: name.into(),
        }
    }

    pub const fn record_id(&self) -> u64 {
        self.record_id
    }

    pub fn name(&self) -> CellNameRef<'_> {
        self.name.as_view()
    }

    /// Decode a storage key, preserving raw names used by reserved records.
    /// Name admission and record authorization belong to the caller.
    pub fn decode(bytes: &[u8]) -> Result<Self, CellKeyError> {
        let (id, name) = bytes
            .split_first_chunk::<8>()
            .ok_or(CellKeyError::MissingRecordId {
                actual: bytes.len(),
            })?;
        Ok(Self::new(u64::from_be_bytes(*id), CellNameRef::raw(name)))
    }

    /// Append the storage key: the record ID, then the name.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.record_id.to_be_bytes());
        out.extend_from_slice(self.name.as_bytes());
    }

    /// The storage key, as [`Self::encode_into`] appends it.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.name.as_bytes().len());
        self.encode_into(&mut out);
        out
    }
}

/// The key of the grave of the cell whose storage key is `live`.
pub fn grave_key(live: &[u8]) -> Vec<u8> {
    [&[GRAVE], live].concat()
}

/// The storage key of the cell whose grave's key is `grave`.
pub(crate) fn live_key(grave: &[u8]) -> &[u8] {
    &grave[1..]
}

/// Whether a `Cell` key is a grave's.
pub fn is_grave(key: &[u8]) -> bool {
    key.first() == Some(&GRAVE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKeyError {
    MissingRecordId { actual: usize },
}

impl fmt::Display for CellKeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingRecordId { actual } => write!(
                f,
                "cell key requires an 8-byte record ID, got {actual} bytes"
            ),
        }
    }
}

impl core::error::Error for CellKeyError {}
