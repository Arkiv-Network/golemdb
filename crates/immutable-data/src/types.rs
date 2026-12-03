/// Segment-global append position. A staged position is provisional until
/// commit; truncating or discarding its batch allows that position to be reused.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ImmutableDataOrdinal(pub u64);

/// A segment's position in bytewise segment-name order, fixed at genesis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ImmutableDataSegmentId(pub u32);

/// Optional caller-assigned identity, scoped to one segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ImmutableDataKey(pub [u8; 32]);

/// Two ways to address the same committed row. Every row has an ordinal,
/// including rows appended without a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImmutableDataAddress {
    Ordinal(ImmutableDataOrdinal),
    Key(ImmutableDataKey),
}

/// Column selection in caller order. `None` selects the complete schema;
/// an explicit empty list is invalid. A schema validates names and duplicates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImmutableDataReadOptions {
    pub columns: Option<Vec<String>>,
}

impl ImmutableDataOrdinal {
    /// The position `rows` later, or `None` on overflow.
    pub fn checked_add(self, rows: u64) -> Option<Self> {
        self.0.checked_add(rows).map(Self)
    }
}

/// The position `rows` later.
impl std::ops::Add<u64> for ImmutableDataOrdinal {
    type Output = Self;

    fn add(self, rows: u64) -> Self {
        Self(self.0 + rows)
    }
}

/// The number of rows from `earlier` to `self`.
impl std::ops::Sub for ImmutableDataOrdinal {
    type Output = u64;

    fn sub(self, earlier: Self) -> u64 {
        self.0 - earlier.0
    }
}

/// A key from exactly 32 bytes.
impl TryFrom<&[u8]> for ImmutableDataKey {
    type Error = std::array::TryFromSliceError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Ok(Self(bytes.try_into()?))
    }
}

impl ImmutableDataReadOptions {
    pub const fn all() -> Self {
        Self { columns: None }
    }

    pub fn columns(names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            columns: Some(names.into_iter().map(Into::into).collect()),
        }
    }
}
