use golemdb_cells::{
    CellNameRef, CellType, CellValueParseError, CellValueRef, FloatWidth, reserved,
};
use golemdb_merkle::{Hash, HashProvider};
use std::{error::Error, fmt};

/// The flag set on a term's type tag, above the 7-bit type id.
const TAG_FLAG: u8 = 0x80;

/// Canonical ordered index term:
/// `name || 0x00 || attribute_tag || ordered_value [|| 0x00]`.
///
/// Strings have no length prefix: a `str` value ends with `0x00`, which it
/// cannot hold, so no term is a prefix of another. Signed numbers flip the
/// sign bit; floats use the sortable IEEE transform after rejecting NaNs and
/// normalizing zero.
/// Ordering is meaningful within one name/type prefix. Name/value size policies
/// beyond the cell codec belong to the engine, which knows deployment limits.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IndexTerm(Vec<u8>);

impl IndexTerm {
    /// Construct from native value bytes: signed numbers are two's-complement
    /// BE and floats are IEEE BE. This encodes their order once. For an already
    /// encoded cell payload, use `from_cell` instead.
    pub fn new(name: &str, ty: CellType, value: &[u8]) -> Result<Self, TermError> {
        let bytes = Self::prefix(name, ty)?;
        // Guard indexing/conversion below without interpreting native float
        // bits as the stored ordered representation expected by validate().
        if let Some(expected) = ty.width()
            && value.len() != expected
        {
            return Err(TermError::Value(CellValueParseError::LengthMismatch {
                ty,
                expected,
                actual: value.len(),
            }));
        }
        let mut ordered = value.to_vec();
        match ty {
            CellType::Int(_) | CellType::Decimal(_) | CellType::Date32 | CellType::Timestamp64 => {
                ordered[0] ^= 0x80;
            }
            CellType::Float(width) => {
                validate_float(&mut ordered, width)?;
                if ordered[0] & 0x80 != 0 {
                    for byte in &mut ordered {
                        *byte = !*byte;
                    }
                } else {
                    ordered[0] ^= 0x80;
                }
            }
            _ => {} // Supported by prefix(): unsigned, bool, string, fixed bytes.
        }
        ty.validate(&ordered).map_err(TermError::Value)?;
        check_str(ty, &ordered)?;
        Ok(Self(terminated(bytes, ty, &ordered)))
    }

    /// Fields, including reserved-record cells, produce no index term. Validate
    /// attribute names and types only after this check; system field keys may
    /// use names that are not user identifiers. Cell values are already valid
    /// and order-encoded: copy their payload verbatim without transforming it.
    pub fn from_cell(name: &str, cell: CellValueRef<'_>) -> Result<Option<Self>, TermError> {
        if !cell.is_indexable() {
            return Ok(None);
        }
        Self::from_str_name(name, cell).map(Some)
    }

    /// The term `name = value` is indexed under, whatever the cell's kind:
    /// queries look a value up by name, type and value. The payload is already
    /// valid and order-encoded, so it is copied verbatim, as for `from_cell`.
    pub fn from_str_name(name: &str, value: CellValueRef<'_>) -> Result<Self, TermError> {
        let ty = value.cell_type();
        check_str(ty, value.value())?;
        Ok(Self(terminated(Self::prefix(name, ty)?, ty, value.value())))
    }

    /// [`Self::from_str_name`] for a stored cell name. Names are raw bytes; one
    /// that is not UTF-8 is [`TermError::InvalidName`], like any name outside
    /// the grammar. Seal and queries both build terms through here.
    pub fn from_cell_name(
        name: CellNameRef<'_>,
        value: CellValueRef<'_>,
    ) -> Result<Self, TermError> {
        Self::from_str_name(name_str(name)?, value)
    }

    /// The term every live user record is indexed under: `#is_live = true`,
    /// its [`reserved::IS_LIVE`] cell. Its postings are the set of all live
    /// user records.
    pub fn live() -> Self {
        Self::from_cell_name(reserved::IS_LIVE, CellValueRef::LIVE)
            .expect("`#is_live` is an indexed engine name, and a bool has a term")
    }

    /// Check a stored cell name as [`Self::from_cell_name`] does, for a leaf
    /// with no value to build a term from.
    pub fn check_cell_name(name: CellNameRef<'_>) -> Result<(), TermError> {
        validate_name(name_str(name)?)
    }

    /// Prefix that confines range/prefix scans to one attribute name and type.
    pub fn prefix(name: &str, ty: CellType) -> Result<Vec<u8>, TermError> {
        let mut out = name_prefix(name)?;
        supported(ty)?;
        out.push(TAG_FLAG | ty.id());
        Ok(out)
    }

    /// Decode exactly one term, rejecting noncanonical forms rather than
    /// normalizing persisted bytes. A string runs to its terminator, the last
    /// byte; fixed-width types must have exactly their declared width.
    pub fn decode(bytes: &[u8]) -> Result<Self, TermError> {
        let split = bytes
            .iter()
            .position(|&b| b == 0)
            .ok_or(TermError::InvalidEncoding)?;
        let name = std::str::from_utf8(&bytes[..split]).map_err(|_| TermError::InvalidName)?;
        validate_name(name)?;
        let (&tag, value) = bytes[split + 1..]
            .split_first()
            .ok_or(TermError::InvalidEncoding)?;
        if tag & TAG_FLAG == 0 {
            return Err(TermError::InvalidEncoding);
        }
        let ty = CellType::from_id(tag & !TAG_FLAG).map_err(TermError::Value)?;
        supported(ty)?;
        let value = match ty.width() {
            Some(_) => value,
            None => value.strip_suffix(&[0]).ok_or(TermError::InvalidEncoding)?,
        };
        // Stored terms and cells share the same canonical ordered payload.
        // Validate it directly, without decoding/re-encoding native numbers.
        ty.validate(value).map_err(TermError::Value)?;
        check_str(ty, value)?;
        Ok(Self(bytes.to_vec()))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    /// The term's hash, with no domain byte: the start of the index trie path
    /// of each of its containers.
    pub fn routing_path(&self, hasher: &impl HashProvider) -> Hash {
        hasher.hash(&self.0)
    }
}

/// A stored cell name as a term name: one that is not UTF-8 is
/// [`TermError::InvalidName`], like any name outside the grammar.
pub(crate) fn name_str(name: CellNameRef<'_>) -> Result<&str, TermError> {
    std::str::from_utf8(name.as_bytes()).map_err(|_| TermError::InvalidName)
}

/// The start of every term of `name`, whatever its type: the name, then the
/// `0x00` separator. A valid name holds no `0x00` byte, so no other name's
/// terms start with it, not even a longer name's (`ab` for `a`).
pub(crate) fn name_prefix(name: &str) -> Result<Vec<u8>, TermError> {
    validate_name(name)?;
    // Room for the type tag `prefix` appends.
    let mut out = Vec::with_capacity(name.len() + 2);
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    Ok(out)
}

/// A term name is a user name of the §3 grammar, or one of the few engine
/// names that are indexed ([`reserved::INDEXED`]: `#is_live`). Neither holds
/// `0x00`, so the separator after it is unambiguous. Any other engine name
/// is a field's, so an indexed one is a broken invariant that seal rejects.
/// Lengths are the engine's policy, not the codec's: no cap applies here.
/// Which names a query may name is the query's policy.
fn validate_name(name: &str) -> Result<(), TermError> {
    let name = name.as_bytes();
    if reserved::INDEXED
        .iter()
        .any(|indexed| indexed.as_bytes() == name)
    {
        return Ok(());
    }
    CellNameRef::parse_user(name, usize::MAX)
        .map(drop)
        .map_err(|_| TermError::InvalidName)
}

/// `prefix ‖ value`, then the `0x00` that ends a variable-width value.
fn terminated(mut prefix: Vec<u8>, ty: CellType, value: &[u8]) -> Vec<u8> {
    prefix.extend_from_slice(value);
    if ty.width().is_none() {
        prefix.push(0);
    }
    prefix
}

/// A `str` value holding `0x00`, which ends a string in a term, has no term.
fn check_str(ty: CellType, value: &[u8]) -> Result<(), TermError> {
    if ty == CellType::Str && value.contains(&0) {
        return Err(TermError::Value(
            CellValueParseError::NulInStrAttributeValue,
        ));
    }
    Ok(())
}

/// The index holds the types a cell can be an attribute of, decided once by
/// [`CellType::can_be_attribute`], so the query operands' markers and the
/// index cannot disagree.
fn supported(ty: CellType) -> Result<(), TermError> {
    if ty.can_be_attribute() {
        Ok(())
    } else {
        Err(TermError::UnsupportedType(ty))
    }
}

// Classify using bits, avoiding floating-point arithmetic and preserving all
// nonzero finite/infinite encodings exactly, including subnormals.
fn validate_float(bytes: &mut [u8], width: FloatWidth) -> Result<(), TermError> {
    let (bits, sign, exponent, fraction) = match width {
        FloatWidth::F32 => (
            u32::from_be_bytes(bytes.try_into().expect("validated width")) as u64,
            0x8000_0000,
            0x7f80_0000,
            0x007f_ffff,
        ),
        FloatWidth::F64 => (
            u64::from_be_bytes(bytes.try_into().expect("validated width")),
            0x8000_0000_0000_0000,
            0x7ff0_0000_0000_0000,
            0x000f_ffff_ffff_ffff,
        ),
    };
    if bits & exponent == exponent && bits & fraction != 0 {
        return Err(TermError::NaN);
    }
    if bits & !sign == 0 {
        bytes.fill(0);
    }
    Ok(())
}

/// Why a cell name or value cannot become an index term.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TermError {
    InvalidName,
    UnsupportedType(CellType),
    Value(CellValueParseError),
    NaN,
    InvalidEncoding,
}

impl fmt::Display for TermError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => f.write_str("invalid attribute name"),
            Self::UnsupportedType(ty) => write!(f, "no ordered index codec for {ty:?}"),
            Self::Value(error) => write!(f, "invalid index value: {error}"),
            Self::NaN => f.write_str("NaN cannot be indexed"),
            Self::InvalidEncoding => f.write_str("invalid or noncanonical index term"),
        }
    }
}

impl Error for TermError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Value(error) => Some(error),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use golemdb_cells::{CellKind, CellValue};

    use super::*;

    /// One value of every indexable type, with the native big-endian bytes
    /// `IndexTerm::new` takes for it.
    fn values() -> Vec<(CellValue, Vec<u8>)> {
        let mut i256 = [0xff; 32];
        i256[31] = 0xfe; // -2
        let float = |value: f64| CellValue::from_f64(value).expect("not NaN");
        vec![
            (CellValue::from_bool(true), vec![1]),
            (CellValue::from_str("blue"), b"blue".to_vec()),
            (CellValue::from_str(""), vec![]),
            (CellValue::from_bytes4([1, 2, 3, 4]), vec![1, 2, 3, 4]),
            (CellValue::from_bytes8([8; 8]), vec![8; 8]),
            (CellValue::from_bytes16([16; 16]), vec![16; 16]),
            (CellValue::from_bytes20([20; 20]), vec![20; 20]),
            (CellValue::from_bytes32([32; 32]), vec![32; 32]),
            (CellValue::from_u32(7), 7u32.to_be_bytes().to_vec()),
            (
                CellValue::from_u64(u64::MAX),
                u64::MAX.to_be_bytes().to_vec(),
            ),
            (CellValue::from_u128(1), 1u128.to_be_bytes().to_vec()),
            (CellValue::from_u256_be([0xff; 32]), vec![0xff; 32]),
            (CellValue::from_i32(-7), (-7i32).to_be_bytes().to_vec()),
            (
                CellValue::from_i64(i64::MIN),
                i64::MIN.to_be_bytes().to_vec(),
            ),
            (
                CellValue::from_i128(i128::MAX),
                i128::MAX.to_be_bytes().to_vec(),
            ),
            (CellValue::from_i256_be(i256), i256.to_vec()),
            (
                CellValue::from_dec32_unscaled(-12_345),
                (-12_345i32).to_be_bytes().to_vec(),
            ),
            (
                CellValue::from_dec64_unscaled(1),
                1i64.to_be_bytes().to_vec(),
            ),
            (
                CellValue::from_dec128_unscaled(-1),
                (-1i128).to_be_bytes().to_vec(),
            ),
            (CellValue::from_dec256_unscaled_be(i256), i256.to_vec()),
            (
                CellValue::from_f32(-1.5).expect("not NaN"),
                (-1.5f32).to_be_bytes().to_vec(),
            ),
            (float(f64::INFINITY), f64::INFINITY.to_be_bytes().to_vec()),
            // Both constructions normalize negative zero.
            (float(-0.0), (-0.0f64).to_be_bytes().to_vec()),
            (CellValue::from_date32(-1), (-1i32).to_be_bytes().to_vec()),
            (
                CellValue::from_timestamp64(i64::MIN),
                i64::MIN.to_be_bytes().to_vec(),
            ),
        ]
    }

    #[test]
    fn for_value_appends_the_stored_payload_to_the_prefix() {
        for (value, _) in values() {
            let term = IndexTerm::from_str_name("Price", value.as_view()).expect("indexable");
            let mut expected = IndexTerm::prefix("Price", value.cell_type()).expect("indexable");
            expected.extend_from_slice(value.value());
            if value.cell_type() == CellType::Str {
                expected.push(0);
            }
            assert_eq!(term.as_bytes(), expected, "{value:?}");
            assert_eq!(
                IndexTerm::decode(term.as_bytes()).expect("canonical"),
                term,
                "{value:?}"
            );
        }
    }

    #[test]
    fn for_value_agrees_with_native_construction() {
        for (value, native) in values() {
            let term = IndexTerm::from_str_name("Price", value.as_view()).expect("indexable");
            let from_native = IndexTerm::new("Price", value.cell_type(), &native).expect("valid");
            assert_eq!(term, from_native, "{value:?}");
        }
    }

    #[test]
    fn for_value_ignores_the_cell_kind() {
        for (field, _) in values() {
            let attribute = field
                .clone()
                .with_kind(CellKind::Attribute)
                .expect("indexable type");
            let term = IndexTerm::from_str_name("Price", field.as_view()).expect("indexable");
            assert_eq!(
                IndexTerm::from_str_name("Price", attribute.as_view()).expect("indexable"),
                term
            );
            // from_cell is for_value for attributes, and nothing for fields.
            assert_eq!(
                IndexTerm::from_cell("Price", attribute.as_view()).expect("indexable"),
                Some(term)
            );
            assert_eq!(
                IndexTerm::from_cell("Price", field.as_view()).expect("indexable"),
                None
            );
        }
    }

    #[test]
    fn for_value_keeps_names_and_types_apart() {
        let price = |name| IndexTerm::from_str_name(name, CellValue::from_u32(7).as_view());
        assert_ne!(price("Price"), price("Price2"));
        assert_ne!(
            price("Price"),
            IndexTerm::from_str_name("Price", CellValue::from_i32(7).as_view())
        );
        assert!(price("$owner").is_ok());
    }

    #[test]
    fn the_indexed_engine_names_are_term_names() {
        // The live set's term, as seal indexes it and decoding reads it back.
        let term =
            IndexTerm::from_cell_name(reserved::IS_LIVE, CellValueRef::LIVE).expect("indexed");
        assert_eq!(term.as_bytes(), b"#is_live\0\x81\x01");
        assert_eq!(IndexTerm::live(), term);
        assert_eq!(IndexTerm::decode(term.as_bytes()), Ok(term));
        // Every other engine name is a field's, never a term's.
        for name in reserved::ALL
            .iter()
            .filter(|name| !reserved::INDEXED.contains(name))
        {
            assert_eq!(
                IndexTerm::from_cell_name(*name, CellValueRef::LIVE),
                Err(TermError::InvalidName),
                "{name}"
            );
        }
    }

    #[test]
    fn for_value_rejects_invalid_names_and_variable_length_bytes() {
        let value = CellValue::from_u32(7);
        for name in [
            "",
            "$",
            "0bad",
            "#key",
            "@admin",
            "#is_live2",
            "$#is_live",
            "a b",
            "a\0b",
            "é",
        ] {
            assert_eq!(
                IndexTerm::from_str_name(name, value.as_view()),
                Err(TermError::InvalidName),
                "{name:?}"
            );
        }
        assert_eq!(
            IndexTerm::from_str_name("Price", CellValue::from_bytes(b"x").as_view()),
            Err(TermError::UnsupportedType(CellType::Bytes))
        );
    }

    #[test]
    fn for_cell_name_decodes_the_name_then_is_for_value() {
        let value = CellValue::from_u32(7);
        for name in ["Price", "$owner", "1bad", "#key"] {
            assert_eq!(
                IndexTerm::from_cell_name(CellNameRef::raw(name.as_bytes()), value.as_view()),
                IndexTerm::from_str_name(name, value.as_view()),
                "{name:?}"
            );
        }
        assert_eq!(
            IndexTerm::from_cell_name(CellNameRef::raw(&[0xff]), value.as_view()),
            Err(TermError::InvalidName)
        );
    }

    #[test]
    fn check_cell_name_agrees_with_for_cell_name() {
        let value = CellValue::from_u32(7);
        for name in [&b"Price"[..], b"$owner", b"1bad", b"#key", b"", &[0xff]] {
            let name = CellNameRef::raw(name);
            assert_eq!(
                IndexTerm::check_cell_name(name),
                IndexTerm::from_cell_name(name, value.as_view()).map(drop),
                "{name:?}"
            );
        }
    }
}
