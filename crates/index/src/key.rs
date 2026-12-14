//! `Index` keys. Live containers are rows `term ‖ hi48`, in term order. After
//! every live row, the graves hold a row `GRAVE ‖ term ‖ hi48` per container a
//! term no longer holds, with the node of the container's deletion, until
//! pruning sweeps it (see [`crate::tables::INDEX`]). The graves of a range of
//! terms are the same range behind [`GRAVE`].

use std::ops::Bound;

use golemdb_cells::Width;

use crate::{ContainerId, IndexError, IndexTerm, TermError, TermRange, term_range::past};

/// The first byte of every grave's key; `[GRAVE]` starts the graves. No live
/// key starts with it: a term starts with its name, which starts with an
/// ASCII letter, `$` or `#`; raw-name cells are never indexed.
pub(crate) const GRAVE: u8 = 0xFF;

/// The widest fixed-width attribute value: 256-bit numbers and 32-byte fixed
/// bytes.
const MAX_FIXED_WIDTH: usize = Width::W32.bytes();

/// A container's `Index` key, decoded: its term and its `container_id`, the
/// `hi48` its record IDs share. Encoded, it is the term's bytes, then `hi48`.
/// No term is a prefix of another, so keys are in term order and a term's
/// containers are contiguous.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexKey {
    pub term: IndexTerm,
    pub container_id: ContainerId,
}

impl IndexKey {
    /// `term ‖ hi48`.
    pub fn encode(&self) -> Vec<u8> {
        encode(&self.term, self.container_id)
    }

    /// Decode a stored key: a canonical term followed by its container's
    /// `hi48`.
    pub fn decode(key: &[u8]) -> crate::Result<Self> {
        let (term, hi48) = key
            .split_last_chunk::<{ ContainerId::BYTES }>()
            .ok_or(TermError::InvalidEncoding)?;
        Ok(Self {
            term: IndexTerm::decode(term)?,
            container_id: container_id(hi48)?,
        })
    }

    /// The longest key of a term whose name has `name_len` bytes and whose
    /// value has at most `value_len` bytes, or the widest fixed width:
    /// `name ‖ 0x00 ‖ tag ‖ value [‖ 0x00] ‖ hi48`.
    pub const fn max_len(name_len: u64, value_len: u64) -> u64 {
        let string = value_len + 1;
        let fixed = MAX_FIXED_WIDTH as u64;
        let value = if string > fixed { string } else { fixed };
        name_len + 2 + value + ContainerId::BYTES as u64
    }
}

/// The `Index` key of `term`'s container `container_id`: `term ‖ hi48`.
pub(crate) fn encode(term: &IndexTerm, container_id: ContainerId) -> Vec<u8> {
    [term.as_bytes(), &container_id.to_bytes()].concat()
}

/// Where a scan of `Index` keys starts and stops: bounds on terms, converted
/// to bounds on the live keys of their containers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScanBounds {
    /// The first key the scan may read; empty when unbounded below.
    pub(crate) start_key: Vec<u8>,
    /// The bound every key read must stay within: `Excluded`, at most the
    /// graves' start.
    pub(crate) upper: Bound<Vec<u8>>,
}

impl ScanBounds {
    /// The keys of the containers of the terms within `range`.
    pub(crate) fn from_term_range(range: &TermRange) -> Self {
        let (lower, upper) = range.bounds();
        let start_key = match lower {
            Bound::Included(term) => term.to_vec(),
            Bound::Excluded(term) => after(term),
            Bound::Unbounded => Vec::new(),
        };
        let upper = match upper {
            Bound::Included(term) => past(term.to_vec()),
            Bound::Excluded(term) => Bound::Excluded(term.to_vec()),
            Bound::Unbounded => Bound::Excluded(vec![GRAVE]),
        };
        Self { start_key, upper }
    }

    /// The keys of `term`'s containers alone.
    pub(crate) fn for_term(term: &IndexTerm) -> Self {
        Self {
            start_key: term.as_bytes().to_vec(),
            upper: past(term.as_bytes().to_vec()),
        }
    }

    /// The graves of the same terms: the same bounds behind [`GRAVE`]. An
    /// upper bound at the graves' start becomes `GRAVE ‖ GRAVE`, past every
    /// grave's key.
    pub(crate) fn graves(&self) -> Self {
        Self {
            start_key: grave_key(&self.start_key),
            upper: self.upper.as_ref().map(|end| grave_key(end)),
        }
    }
}

/// The first key past every key that starts with `term`.
pub(crate) fn after(term: &[u8]) -> Vec<u8> {
    match past(term.to_vec()) {
        Bound::Excluded(next) => next,
        // Only an all-0xff prefix has no key after it, and every term
        // holds the 0x00 after its name.
        _ => unreachable!("a term holds a 0x00 byte"),
    }
}

/// The `container_id` stored as `hi48`, the bytes after a term; any other
/// length is a corrupt key.
pub(crate) fn container_id(hi48: &[u8]) -> crate::Result<ContainerId> {
    ContainerId::from_slice(hi48).ok_or(IndexError::Corruption("malformed Index key"))
}

/// The key of the grave of the container whose live key is `live`.
pub fn grave_key(live: &[u8]) -> Vec<u8> {
    [&[GRAVE], live].concat()
}

/// The live key of the container whose grave's key is `grave`.
pub(crate) fn live_key(grave: &[u8]) -> &[u8] {
    &grave[1..]
}

/// Whether an `Index` key is a grave's.
pub fn is_grave(key: &[u8]) -> bool {
    key.first() == Some(&GRAVE)
}

#[cfg(test)]
mod tests {
    use std::ops::{
        Bound::{self, Excluded, Included, Unbounded},
        RangeBounds,
    };

    use golemdb_cells::{CellNameRef, CellType, CellValue};

    use super::*;

    fn term(name: &str, ty: CellType, n: u32) -> IndexTerm {
        let value = match ty {
            CellType::Uint(Width::W8) => u64::from(n).to_be_bytes().to_vec(),
            _ => n.to_be_bytes().to_vec(),
        };
        IndexTerm::new(name, ty, &value).unwrap()
    }

    /// `a`, a `u32`, equal to `n`.
    fn a(n: u32) -> IndexTerm {
        term("a", CellType::Uint(Width::W4), n)
    }

    /// The first and the last key a term's containers can have.
    fn keys(term: &IndexTerm) -> [Vec<u8>; 2] {
        [ContainerId::new(0).unwrap(), ContainerId::MAX].map(|region| encode(term, region))
    }

    /// Whether a scan within `bounds` reads `key`.
    fn reads(bounds: &ScanBounds, key: &[u8]) -> bool {
        key >= bounds.start_key.as_slice()
            && match &bounds.upper {
                Excluded(end) => key < end.as_slice(),
                Unbounded => true,
                Included(_) => panic!("the upper side is never included"),
            }
    }

    #[test]
    fn a_range_s_bounds_hold_exactly_its_terms_keys() {
        let sides = [Included(3), Excluded(3), Unbounded];
        for (lower, upper) in sides.iter().flat_map(|lower| {
            [Included(6), Excluded(6), Unbounded].map(move |upper| (*lower, upper))
        }) {
            let value = |side: Bound<u32>| side.map(CellValue::from_u32);
            let (low, high) = (value(lower), value(upper));
            let range = TermRange::between(
                CellNameRef::raw(b"a"),
                CellType::Uint(Width::W4),
                low.as_ref().map(CellValue::as_view),
                high.as_ref().map(CellValue::as_view),
            )
            .unwrap()
            .expect("bounds that admit values");
            let bounds = ScanBounds::from_term_range(&range);
            let graves = bounds.graves();
            for n in 0..10 {
                let inside = (lower, upper).contains(&n);
                for key in keys(&a(n)) {
                    assert_eq!(reads(&bounds, &key), inside, "{lower:?}..{upper:?}: {n}");
                    assert_eq!(reads(&graves, &grave_key(&key)), inside, "grave {n}");
                    assert!(!reads(&bounds, &grave_key(&key)) && !reads(&graves, &key));
                }
            }
            // A term of another type or name is never read.
            for neighbour in [
                term("a", CellType::Uint(Width::W8), 4),
                term("b", CellType::Uint(Width::W4), 4),
            ] {
                for key in keys(&neighbour) {
                    assert!(!reads(&bounds, &key), "{lower:?}..{upper:?}: {neighbour:?}");
                    assert!(!reads(&graves, &grave_key(&key)), "grave {neighbour:?}");
                }
            }
        }
    }

    #[test]
    fn a_term_s_bounds_hold_exactly_its_keys() {
        let bounds = ScanBounds::for_term(&a(5));
        for n in 0..10 {
            for key in keys(&a(n)) {
                assert_eq!(reads(&bounds, &key), n == 5, "{n}");
            }
        }
    }

    /// Every live key sorts before the graves, whatever its name or value: a
    /// scan of all terms reads every live key and no grave, and its graves'
    /// side every grave and no live key.
    #[test]
    fn the_graves_follow_every_live_key() {
        let all = ScanBounds::from_term_range(&TermRange::all());
        let graves = all.graves();
        let terms = [
            IndexTerm::live(),
            term("$a", CellType::Uint(Width::W4), u32::MAX),
            IndexTerm::from_str_name("z", CellValue::from_u256_be([0xFF; 32]).as_view()).unwrap(),
        ];
        for key in terms.iter().flat_map(keys) {
            assert!(reads(&all, &key) && !reads(&graves, &key), "{key:?}");
            assert!(reads(&graves, &grave_key(&key)) && !reads(&all, &grave_key(&key)));
            assert!(is_grave(&grave_key(&key)) && !is_grave(&key));
            assert_eq!(live_key(&grave_key(&key)), key);
        }
    }
}
