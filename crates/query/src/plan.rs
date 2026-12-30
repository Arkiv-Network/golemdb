//! [`Plan`]: a filter after admission. Building it validates the whole filter,
//! its depth included, before index or record reads and resolves its leaves to the
//! index work they need. Pure; no storage access.

use std::{collections::BTreeSet, ops::Bound};

use golemdb_cells::{CellName, CellNameRef, CellType, CellValue, CellValueRef};
use golemdb_index::{IndexTerm, RangeError, TermError, TermRange};

use crate::{Bounds, ExistsType, Filter, InValues, QueryError, Result};

/// The written filter with its terms resolved: same shape, same order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Plan {
    /// One term read: the postings of one exact term.
    TermRead(IndexTerm),
    /// One term read per term, in the set's order (ascending term order, as
    /// the proposal requires; `IndexTerm` orders by its bytes), each term
    /// once: the union of their postings.
    TermReads(BTreeSet<IndexTerm>),
    /// A scan of the range's terms in ascending key order, one term read
    /// each: the union of their postings. `Range`, `Prefix` and `Exists`
    /// leaves.
    Scan(TermRange),
    /// A scan of each range in turn, in the order given, as [`Plan::Scan`]
    /// reads one: the union of every term's postings. The ranges are
    /// ascending and disjoint, so the terms are read once each, in
    /// ascending key order. A `Neq` leaf: the run of its value's type below
    /// the value, then above it.
    Scans(Vec<TermRange>),
    /// A leaf no record can match, an `In` with no value or a `Range` whose
    /// bounds admit none: nothing is read.
    Empty,
    /// A running set that starts as `first`'s match set, then has each of
    /// `rest` applied to it in the written order, until it is empty.
    And {
        first: Box<Plan>,
        rest: Vec<AndChild>,
    },
    /// The union of every child's match set, in the written order.
    Or { first: Box<Plan>, rest: Vec<Plan> },
    /// A standalone `Not`, one with no running set to subtract from: every
    /// live user record, the postings of [`IndexTerm::live`], less the
    /// child's match set.
    Not(Box<Plan>),
}

/// A child of an `And` after its first: there is a running set to apply its
/// match set to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AndChild {
    /// The running set keeps only the child's matches.
    Positive(Plan),
    /// A `Not` child: the running set loses the matches of its own child.
    Not(Plan),
}

impl Plan {
    /// Admission, depth-first and children left to right, so the first error
    /// in the written order is the one reported. Fails with
    /// [`QueryError::LimitExceeded`] on a node more than `max_depth` `And` /
    /// `Or` / `Not` levels deep (a leaf adds no level; `None` sets no cap),
    /// with [`QueryError::InvalidQuery`] on an `And` or `Or` with no child,
    /// and with [`QueryError::InvalidArgument`] on a leaf with a bad field
    /// name or a value no attribute can hold, such as a `str` with `0x00`.
    /// A `Not` after an `And`'s first child is [`AndChild::Not`], against
    /// the running set; any other is [`Plan::Not`], against the live set.
    /// A leaf that admits no value is [`Plan::Empty`]. `Eq` and `Neq`
    /// values, `In` values, `Range` bounds and `Exists` types are of one
    /// indexable type by construction.
    pub(crate) fn admit(filter: &Filter, max_depth: Option<u32>) -> Result<Self> {
        Admission { max_depth }.plan(filter, 0)
    }
}

/// One filter's admission, under its depth cap. Admission and evaluation
/// recurse once per `And` / `Or` / `Not` level, so the cap bounds their
/// stack too: a node over it fails before admission goes any deeper.
struct Admission {
    max_depth: Option<u32>,
}

impl Admission {
    /// The plan of `filter`, with `depth` `And` / `Or` / `Not` levels above
    /// it.
    fn plan(&self, filter: &Filter, depth: u32) -> Result<Plan> {
        match filter {
            Filter::Eq { field, value } => Ok(Plan::TermRead(term(field, value.as_cell())?)),
            Filter::Neq { field, value } => Ok(Plan::Scans(around(field, value.as_cell())?)),
            Filter::In { field, values } => {
                Ok(terms(field, values)?.map_or(Plan::Empty, Plan::TermReads))
            }
            Filter::Range { field, bounds } => {
                Ok(range(field, bounds)?.map_or(Plan::Empty, Plan::Scan))
            }
            Filter::Prefix { field, prefix } => TermRange::with_prefix(user_field(field)?, prefix)
                .map(Plan::Scan)
                .map_err(|source| invalid_argument(field, source)),
            Filter::Exists { field, ty } => {
                TermRange::of_name(user_field(field)?, ty.map(ExistsType::cell_type))
                    .map(Plan::Scan)
                    .map_err(|source| invalid_argument(field, source))
            }
            Filter::And(children) => {
                let (first, rest) = self.children(
                    children,
                    depth,
                    "`And` needs at least one child",
                    Self::and_child,
                )?;
                Ok(Plan::And { first, rest })
            }
            Filter::Or(children) => {
                let (first, rest) =
                    self.children(children, depth, "`Or` needs at least one child", Self::plan)?;
                Ok(Plan::Or { first, rest })
            }
            // A `Not` after an `And`'s first child is admitted by `and_child`,
            // against the running set; here there is none, so the live set.
            Filter::Not(child) => self
                .negated(child, depth)
                .map(|child| Plan::Not(Box::new(child))),
        }
    }

    /// The plans of a node's `children`, in the written order: the first, and
    /// the rest, each planned by `further`. The node adds one level to
    /// `depth`: over the cap, it fails before anything else; with no child,
    /// it is an invalid query, reported as `empty`.
    fn children<T>(
        &self,
        children: &[Filter],
        depth: u32,
        empty: &'static str,
        further: impl Fn(&Self, &Filter, u32) -> Result<T>,
    ) -> Result<(Box<Plan>, Vec<T>)> {
        let depth = self.level(depth)?;
        let [first, rest @ ..] = children else {
            return Err(QueryError::InvalidQuery { reason: empty });
        };
        let first = Box::new(self.plan(first, depth)?);
        let rest = rest
            .iter()
            .map(|child| further(self, child, depth))
            .collect::<Result<_>>()?;
        Ok((first, rest))
    }

    /// The plan of an `And`'s child after its first, with `depth` levels
    /// above it.
    fn and_child(&self, filter: &Filter, depth: u32) -> Result<AndChild> {
        match filter {
            Filter::Not(child) => self.negated(child, depth).map(AndChild::Not),
            Filter::Eq { .. }
            | Filter::Neq { .. }
            | Filter::In { .. }
            | Filter::Range { .. }
            | Filter::Prefix { .. }
            | Filter::Exists { .. }
            | Filter::And(_)
            | Filter::Or(_) => self.plan(filter, depth).map(AndChild::Positive),
        }
    }

    /// The plan of a `Not`'s `child`, with `depth` levels above the `Not`: a
    /// `Not` is a level of its own over its child.
    fn negated(&self, child: &Filter, depth: u32) -> Result<Plan> {
        let depth = self.level(depth)?;
        self.plan(child, depth)
    }

    /// The depth below a node with `depth` levels above it, one more: over
    /// the cap, the node fails as [`QueryError::LimitExceeded`].
    fn level(&self, depth: u32) -> Result<u32> {
        let depth = depth + 1;
        match self.max_depth.filter(|&max| depth > max) {
            Some(max) => Err(QueryError::LimitExceeded {
                limit: "filter depth",
                max,
            }),
            None => Ok(depth),
        }
    }
}

/// The terms of `field` between the bounds, in the run of their type, as
/// [`between`] builds them. Two unbounded sides are the whole run. `None`
/// when the bounds admit no value.
fn range(field: &CellName, bounds: &Bounds) -> Result<Option<TermRange>> {
    between(
        field,
        bounds.cell_type(),
        bounds.lower().map(CellValue::as_view),
        bounds.upper().map(CellValue::as_view),
    )
}

/// The terms of `field` in the run of `value`'s type but `value`'s own: the
/// range below it, then the range above it, as [`between`] builds them. A
/// record holds one cell per name, so these terms' postings are exactly the
/// records holding `field` of that type with another value.
fn around(field: &CellName, value: &CellValue) -> Result<Vec<TermRange>> {
    let (ty, value) = (value.cell_type(), value.as_view());
    let below = between(field, ty, Bound::Unbounded, Bound::Excluded(value))?;
    let above = between(field, ty, Bound::Excluded(value), Bound::Unbounded)?;
    Ok(below.into_iter().chain(above).collect())
}

/// The terms of `field` of type `ty` between `lower` and `upper`, as
/// [`TermRange::between`] builds them: a bad field name, or a bound no
/// attribute can hold, fails as an `Eq` leaf's would. `None` when the bounds
/// admit no value. The leaves' values are of one indexable type by
/// construction, so a type with no term cannot occur here, and a type
/// mismatch is a broken invariant, not the caller's error.
fn between(
    field: &CellName,
    ty: CellType,
    lower: Bound<CellValueRef<'_>>,
    upper: Bound<CellValueRef<'_>>,
) -> Result<Option<TermRange>> {
    TermRange::between(user_field(field)?, ty, lower, upper).map_err(|error| match error {
        RangeError::Term(source) => invalid_argument(field, source),
        error @ RangeError::TypeMismatch { .. } => QueryError::Internal(Box::new(error)),
    })
}

/// The terms of `field IN values`, one per value, in the values' order
/// (in ascending term order); `None` when there is no value, once the field's
/// name is checked. The values are of one indexable type by construction,
/// so only the name can fail.
fn terms(field: &CellName, values: &InValues) -> Result<Option<BTreeSet<IndexTerm>>> {
    match values.as_slice() {
        [] => IndexTerm::check_cell_name(user_field(field)?)
            .map(|()| None)
            .map_err(|source| invalid_argument(field, source)),
        values => values
            .iter()
            .map(|value| term(field, value))
            .collect::<Result<_>>()
            .map(Some),
    }
}

/// The term `field = value` is indexed under, built as seal builds it, so
/// queries and writes share one encoding.
fn term(field: &CellName, value: &CellValue) -> Result<IndexTerm> {
    IndexTerm::from_cell_name(user_field(field)?, value.as_view())
        .map_err(|source| invalid_argument(field, source))
}

/// `field` as a query may name it: a user name. An engine name (`#…`,
/// `@…`) is the engine's, the indexed `#is_live` included, and fails as a name
/// outside the grammar does; the index checks the rest of the grammar.
pub(crate) fn user_field(field: &CellName) -> Result<CellNameRef<'_>> {
    match field.as_bytes() {
        [b'#' | b'@', ..] => Err(invalid_argument(field, TermError::InvalidName)),
        _ => Ok(field.as_view()),
    }
}

pub(crate) fn invalid_argument(field: &CellName, source: TermError) -> QueryError {
    QueryError::InvalidArgument {
        field: field.clone(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Bound::{self, Excluded, Included, Unbounded};

    use golemdb_cells::{
        CellNameRef, CellType, CellValueParseError, NotNan64, Width,
        marker::{Dec256, F64, I32, I64, I256, Str, U32, U64},
    };

    use super::*;
    use crate::EqValue;

    /// Admission with no depth cap; the depth tests set one.
    fn admit(filter: &Filter) -> Result<Plan> {
        Plan::admit(filter, None)
    }

    #[test]
    fn valid_leaf_resolves_to_its_index_term() {
        let field: CellName = CellNameRef::raw(b"price").into();
        let value = CellValue::from_u32(7);
        let expected = IndexTerm::from_str_name("price", value.as_view()).expect("valid term");
        assert_eq!(term(&field, &value).expect("valid leaf"), expected);
    }

    #[test]
    fn a_leaf_cannot_name_an_engine_cell_not_even_the_indexed_live_marker() {
        use golemdb_cells::marker::Bool;
        for name in [&b"#is_live"[..], b"#key", b"@admin"] {
            let field: CellName = CellNameRef::raw(name).into();
            for filter in [
                Filter::Eq {
                    field: field.clone(),
                    value: EqValue::of(Bool, true),
                },
                Filter::Neq {
                    field: field.clone(),
                    value: EqValue::of(Bool, false),
                },
                Filter::In {
                    field: field.clone(),
                    values: InValues::of(Bool, [true]),
                },
                Filter::In {
                    field: field.clone(),
                    values: InValues::of(Bool, []),
                },
                Filter::Range {
                    field: field.clone(),
                    bounds: Bounds::new(I64, Included(1), Unbounded),
                },
                Filter::Prefix {
                    field: field.clone(),
                    prefix: "a".into(),
                },
                Filter::Exists {
                    field: field.clone(),
                    ty: None,
                },
            ] {
                assert!(
                    matches!(
                        admit(&filter),
                        Err(QueryError::InvalidArgument {
                            source: TermError::InvalidName,
                            ..
                        })
                    ),
                    "{filter:?}"
                );
            }
        }
    }

    #[test]
    fn non_utf8_name_is_invalid_name() {
        let field: CellName = CellNameRef::raw(&[0xff]).into();
        let result = term(&field, &CellValue::from_u32(7));
        assert!(matches!(
            result,
            Err(QueryError::InvalidArgument {
                source: TermError::InvalidName,
                ..
            })
        ));
    }

    #[test]
    fn term_errors_are_kept_as_the_cause() {
        let bad_name: CellName = CellNameRef::raw(b"1bad").into();
        let result = term(&bad_name, &CellValue::from_u32(7));
        assert!(matches!(
            result,
            Err(QueryError::InvalidArgument {
                source: TermError::InvalidName,
                ..
            })
        ));

        let field: CellName = CellNameRef::raw(b"price").into();
        let result = term(&field, &CellValue::from_bytes(b"x"));
        assert!(matches!(
            result,
            Err(QueryError::InvalidArgument {
                source: TermError::UnsupportedType(CellType::Bytes),
                ..
            })
        ));
    }

    /// The terms of a non-empty `In` on `f`.
    fn in_terms(values: &InValues) -> Result<BTreeSet<IndexTerm>> {
        terms(&CellNameRef::raw(b"f").into(), values).map(|terms| terms.expect("values given"))
    }

    fn term_of(value: &CellValue) -> IndexTerm {
        IndexTerm::from_str_name("f", value.as_view()).expect("valid term")
    }

    #[test]
    fn in_terms_are_sorted_by_key_and_deduplicated() {
        // The set iterates, and so is read, in term order, not native
        // order: -1 sorts before 1 once the sign bit is flipped, and "ab"
        // sorts before "b".
        let got = in_terms(&InValues::of(I32, [1, -1, 1])).expect("valid In");
        let expected = [-1, 1].map(|n| term_of(&CellValue::from_i32(n)));
        assert!(got.iter().eq(&expected), "{got:?}");

        let got = in_terms(&InValues::of(Str, ["b", "ab", "b", "ab"])).expect("valid In");
        let expected = ["ab", "b"].map(|s| term_of(&CellValue::from_str(s)));
        assert!(got.iter().eq(&expected), "{got:?}");
    }

    #[test]
    fn in_terms_follow_the_order_the_values_are_held_in() {
        // `InValues` holds its values in term order, one term each.
        let f64 = |value| NotNan64::new(value).expect("not NaN");
        for values in [
            InValues::of(I32, [1, -1, 0, i32::MIN, i32::MAX, 1]),
            InValues::of(U32, [7, 0, u32::MAX]),
            InValues::of(Str, ["b", "ab", "a", "", "é", "ab"]),
            InValues::of(I256, [[0xff; 32], [0; 32], [0x7f; 32], [0x80; 32]]),
            InValues::of(Dec256, [[0xff; 32], [0; 32]]),
            InValues::of(F64, [f64(1.0), f64(-1.0), f64(f64::INFINITY), f64(-0.0)]),
        ] {
            let got = in_terms(&values).expect("valid In");
            assert!(
                got.iter()
                    .eq(&values.as_slice().iter().map(term_of).collect::<Vec<_>>()),
                "{values:?}"
            );
        }
    }

    #[test]
    fn in_with_one_value_reads_the_eq_term() {
        assert_eq!(
            in_terms(&InValues::of(U64, [9])).expect("valid In"),
            BTreeSet::from([term_of(&CellValue::from_u64(9))])
        );
    }

    #[test]
    fn an_in_with_no_value_is_empty_once_its_name_is_checked() {
        let plan = |field: &[u8]| {
            admit(&Filter::In {
                field: CellNameRef::raw(field).into(),
                values: InValues::of(U32, []),
            })
        };
        assert_eq!(plan(b"f").expect("valid In"), Plan::Empty);
        for field in [&b"1bad"[..], &[0xff]] {
            assert!(
                matches!(
                    plan(field),
                    Err(QueryError::InvalidArgument {
                        source: TermError::InvalidName,
                        ..
                    })
                ),
                "{field:?}"
            );
        }
    }

    #[test]
    fn an_in_field_is_checked_as_an_eq_field() {
        let field: CellName = CellNameRef::raw(b"1bad").into();
        let result = terms(&field, &InValues::of(U32, [1]));
        assert!(matches!(
            result,
            Err(QueryError::InvalidArgument {
                source: TermError::InvalidName,
                ..
            })
        ));
    }

    /// Admission of a `Range` on `field`.
    fn range_plan(field: &[u8], bounds: &Bounds) -> Result<Plan> {
        admit(&Filter::Range {
            field: CellNameRef::raw(field).into(),
            bounds: bounds.clone(),
        })
    }

    #[test]
    fn range_resolves_to_a_scan_of_its_run_or_to_empty() {
        let field: CellName = CellNameRef::raw(b"f").into();
        for bounds in [
            Bounds::new(I64, Included(-5), Excluded(5)),
            Bounds::new(I64, Excluded(-5), Unbounded),
            Bounds::new(I64, Unbounded, Included(5)),
            Bounds::new(I64, Included(5), Included(5)),
        ] {
            let expected = TermRange::between(
                field.as_view(),
                bounds.cell_type(),
                bounds.lower().map(CellValue::as_view),
                bounds.upper().map(CellValue::as_view),
            )
            .expect("valid range")
            .expect("non-empty range");
            assert_eq!(
                range_plan(b"f", &bounds).expect("valid Range"),
                Plan::Scan(expected),
                "{bounds:?}"
            );
        }
        for bounds in [
            Bounds::new(I64, Included(5), Included(-5)),
            Bounds::new(I64, Excluded(5), Excluded(-5)),
            Bounds::new(I64, Included(5), Excluded(5)),
            Bounds::new(I64, Excluded(5), Excluded(5)),
        ] {
            assert_eq!(
                range_plan(b"f", &bounds).expect("valid Range"),
                Plan::Empty,
                "{bounds:?}"
            );
        }
    }

    #[test]
    fn two_unbounded_sides_scan_the_whole_run() {
        let bounds = Bounds::new(I64, Unbounded, Unbounded);
        let expected = TermRange::between(
            CellNameRef::raw(b"f"),
            CellType::Int(Width::W8),
            Unbounded,
            Unbounded,
        )
        .expect("valid range")
        .expect("non-empty range");
        assert_eq!(
            range_plan(b"f", &bounds).expect("valid Range"),
            Plan::Scan(expected)
        );
    }

    #[test]
    fn a_range_field_is_checked_as_an_eq_field() {
        let bounded = Bounds::new(I64, Bound::Included(1), Unbounded);
        let whole_run = Bounds::new(I64, Unbounded, Unbounded);
        for (field, bounds) in [
            (&b"1bad"[..], &bounded),
            (&[0xff], &bounded),
            (b"1bad", &whole_run),
            (&[0xff], &whole_run),
        ] {
            assert!(
                matches!(
                    range_plan(field, bounds),
                    Err(QueryError::InvalidArgument {
                        source: TermError::InvalidName,
                        ..
                    })
                ),
                "{field:?}"
            );
        }
    }

    /// Admission of a `Neq` on `field`. Raw, so tests can also pass names
    /// the grammar rejects.
    fn neq(field: &[u8], value: EqValue) -> Result<Plan> {
        admit(&Filter::Neq {
            field: CellNameRef::raw(field).into(),
            value,
        })
    }

    #[test]
    fn a_neq_scans_its_run_below_then_above_its_value() {
        fn side(lower: Bound<CellValueRef<'_>>, upper: Bound<CellValueRef<'_>>) -> TermRange {
            TermRange::between(
                CellNameRef::raw(b"f"),
                CellType::Int(Width::W8),
                lower,
                upper,
            )
            .expect("valid range")
            .expect("non-empty range")
        }
        // The least and the greatest value too: a side with no term in it
        // is still scanned, and reads nothing.
        for n in [i64::MIN, -1, 0, 5, i64::MAX] {
            let value = EqValue::of(I64, n);
            let view = value.as_cell().as_view();
            assert_eq!(
                neq(b"f", value.clone()).expect("valid Neq"),
                Plan::Scans(vec![
                    side(Unbounded, Excluded(view)),
                    side(Excluded(view), Unbounded),
                ]),
                "{n}"
            );
        }
    }

    #[test]
    fn a_neq_is_checked_as_an_eq_is() {
        for field in [&b"1bad"[..], &[0xff]] {
            assert!(
                matches!(
                    neq(field, EqValue::of(U32, 1)),
                    Err(QueryError::InvalidArgument {
                        source: TermError::InvalidName,
                        ..
                    })
                ),
                "{field:?}"
            );
        }
        // No attribute holds a `str` with 0x00.
        assert!(matches!(
            neq(b"f", EqValue::of(Str, "a\0")),
            Err(QueryError::InvalidArgument {
                source: TermError::Value(CellValueParseError::NulInStrAttributeValue),
                ..
            })
        ));
    }

    #[test]
    fn invalid_argument_names_the_field() {
        let field: CellName = CellNameRef::raw(b"1bad").into();
        let result = term(&field, &CellValue::from_u32(7));
        assert!(matches!(
            result,
            Err(QueryError::InvalidArgument { field: got, .. }) if got == field
        ));
    }

    /// Admission of `field` starting with `prefix`. Raw, so tests can also
    /// pass names the grammar rejects.
    fn prefix(field: &[u8], prefix: &str) -> Result<Plan> {
        admit(&Filter::Prefix {
            field: CellNameRef::raw(field).into(),
            prefix: prefix.to_owned(),
        })
    }

    #[test]
    fn a_prefix_resolves_to_a_scan_of_the_strings_starting_with_it() {
        for value in ["", "ab", "é"] {
            let expected =
                TermRange::with_prefix(CellNameRef::raw(b"f"), value).expect("valid prefix");
            assert_eq!(
                prefix(b"f", value).expect("valid Prefix"),
                Plan::Scan(expected),
                "{value:?}"
            );
        }
    }

    #[test]
    fn a_prefix_field_is_checked_like_any_leaf_field() {
        for field in [&b"1bad"[..], &[0xff]] {
            assert!(
                matches!(
                    prefix(field, "a"),
                    Err(QueryError::InvalidArgument {
                        source: TermError::InvalidName,
                        ..
                    })
                ),
                "{field:?}"
            );
        }
    }

    /// Admission of an `Exists` on `field`. Raw, so tests can also pass
    /// names the grammar rejects.
    fn exists(field: &[u8], ty: Option<ExistsType>) -> Result<Plan> {
        admit(&Filter::Exists {
            field: CellNameRef::raw(field).into(),
            ty,
        })
    }

    #[test]
    fn an_exists_of_one_type_scans_what_two_unbounded_sides_scan() {
        let whole_run = TermRange::between(
            CellNameRef::raw(b"f"),
            CellType::Int(Width::W8),
            Unbounded,
            Unbounded,
        )
        .expect("valid range")
        .expect("non-empty range");
        assert_eq!(
            exists(b"f", Some(ExistsType::of(I64))).expect("valid Exists"),
            Plan::Scan(whole_run)
        );
    }

    #[test]
    fn an_exists_of_no_type_scans_every_term_of_its_field() {
        let every_run = TermRange::of_name(CellNameRef::raw(b"f"), None).expect("valid name");
        assert_eq!(
            exists(b"f", None).expect("valid Exists"),
            Plan::Scan(every_run)
        );
    }

    #[test]
    fn an_exists_field_is_checked_like_any_leaf_field() {
        for ty in [None, Some(ExistsType::of(Str))] {
            for field in [&b"1bad"[..], &[0xff]] {
                assert!(
                    matches!(
                        exists(field, ty),
                        Err(QueryError::InvalidArgument {
                            source: TermError::InvalidName,
                            ..
                        })
                    ),
                    "{field:?}, {ty:?}"
                );
            }
        }
    }

    /// An `Eq` leaf on `field`, valid or not.
    fn eq_u32(field: &[u8], value: u32) -> Filter {
        Filter::Eq {
            field: CellNameRef::raw(field).into(),
            value: EqValue::of(U32, value),
        }
    }

    fn plan_of(filter: &Filter) -> Plan {
        admit(filter).expect("valid filter")
    }

    #[test]
    fn and_and_or_keep_their_children_in_the_written_order() {
        let (a, b, c) = (eq_u32(b"a", 1), eq_u32(b"b", 2), eq_u32(b"c", 3));
        let (plan_a, plan_b, plan_c) = (plan_of(&a), plan_of(&b), plan_of(&c));
        let and = Filter::And(vec![a.clone(), b.clone(), c.clone()]);
        assert_eq!(
            plan_of(&and),
            Plan::And {
                first: Box::new(plan_a.clone()),
                rest: vec![
                    AndChild::Positive(plan_b.clone()),
                    AndChild::Positive(plan_c.clone()),
                ],
            }
        );
        let or = Filter::Or(vec![c, a]);
        assert_eq!(
            plan_of(&or),
            Plan::Or {
                first: Box::new(plan_c),
                rest: vec![plan_a],
            }
        );
    }

    #[test]
    fn a_node_with_one_child_keeps_its_shape() {
        let leaf = eq_u32(b"a", 1);
        assert_eq!(
            plan_of(&Filter::And(vec![leaf.clone()])),
            Plan::And {
                first: Box::new(plan_of(&leaf)),
                rest: vec![],
            }
        );
    }

    #[test]
    fn nodes_nest() {
        let (a, b, c) = (eq_u32(b"a", 1), eq_u32(b"b", 2), eq_u32(b"c", 3));
        let filter = Filter::And(vec![Filter::Or(vec![a.clone(), b.clone()]), c.clone()]);
        assert_eq!(
            plan_of(&filter),
            Plan::And {
                first: Box::new(Plan::Or {
                    first: Box::new(plan_of(&a)),
                    rest: vec![plan_of(&b)],
                }),
                rest: vec![AndChild::Positive(plan_of(&c))],
            }
        );
    }

    fn not(filter: Filter) -> Filter {
        Filter::Not(Box::new(filter))
    }

    #[test]
    fn a_not_after_the_first_child_of_an_and_subtracts_its_child() {
        let (a, b, c) = (eq_u32(b"a", 1), eq_u32(b"b", 2), eq_u32(b"c", 3));
        let filter = Filter::And(vec![a.clone(), not(b.clone()), c.clone(), not(a.clone())]);
        assert_eq!(
            plan_of(&filter),
            Plan::And {
                first: Box::new(plan_of(&a)),
                rest: vec![
                    AndChild::Not(plan_of(&b)),
                    AndChild::Positive(plan_of(&c)),
                    AndChild::Not(plan_of(&a)),
                ],
            }
        );
        // The child of a `Not` is any filter with a plan of its own.
        let or = Filter::Or(vec![b.clone(), c.clone()]);
        let and = Filter::And(vec![b, not(c)]);
        let filter = Filter::And(vec![a.clone(), not(or.clone()), not(and.clone())]);
        assert_eq!(
            plan_of(&filter),
            Plan::And {
                first: Box::new(plan_of(&a)),
                rest: vec![AndChild::Not(plan_of(&or)), AndChild::Not(plan_of(&and))],
            }
        );
    }

    /// The plan of a standalone `Not` of `child`: the live set less it.
    fn not_plan(child: &Filter) -> Plan {
        Plan::Not(Box::new(plan_of(child)))
    }

    #[test]
    fn a_not_with_no_running_set_subtracts_from_the_live_set() {
        let (a, b) = (eq_u32(b"a", 1), eq_u32(b"b", 2));
        // The whole filter.
        assert_eq!(plan_of(&not(a.clone())), not_plan(&a));
        // Under an `Or`.
        assert_eq!(
            plan_of(&Filter::Or(vec![a.clone(), not(b.clone())])),
            Plan::Or {
                first: Box::new(plan_of(&a)),
                rest: vec![not_plan(&b)],
            }
        );
        // An `And`'s first child: no running set yet.
        assert_eq!(
            plan_of(&Filter::And(vec![not(a.clone()), b.clone()])),
            Plan::And {
                first: Box::new(not_plan(&a)),
                rest: vec![AndChild::Positive(plan_of(&b))],
            }
        );
        // Under another `Not`: the inner one has no running set, whatever
        // the outer one subtracts from.
        assert_eq!(
            plan_of(&Filter::And(vec![a.clone(), not(not(b.clone()))])),
            Plan::And {
                first: Box::new(plan_of(&a)),
                rest: vec![AndChild::Not(not_plan(&b))],
            }
        );
        assert_eq!(
            plan_of(&not(not(a.clone()))),
            Plan::Not(Box::new(not_plan(&a)))
        );
    }

    #[test]
    fn a_not_is_admitted_in_the_written_order() {
        let (a, bad_name) = (eq_u32(b"a", 1), eq_u32(b"1bad", 1));
        // A bad name under a `Not` is found as anywhere else, standalone or not.
        for filter in [
            Filter::And(vec![a.clone(), not(bad_name.clone())]),
            not(bad_name.clone()),
            Filter::Or(vec![a.clone(), not(not(bad_name.clone()))]),
        ] {
            assert!(
                matches!(admit(&filter), Err(QueryError::InvalidArgument { .. })),
                "{filter:?}"
            );
        }
        // Whichever error is written first is the one reported.
        let filter = Filter::And(vec![a.clone(), not(Filter::Or(vec![])), bad_name.clone()]);
        assert!(matches!(
            admit(&filter),
            Err(QueryError::InvalidQuery { .. })
        ));
        let filter = Filter::And(vec![a, bad_name, not(Filter::Or(vec![]))]);
        assert!(matches!(
            admit(&filter),
            Err(QueryError::InvalidArgument { .. })
        ));
    }

    #[test]
    fn an_and_or_an_or_with_no_child_is_an_invalid_query() {
        for filter in [
            Filter::And(vec![]),
            Filter::Or(vec![]),
            Filter::And(vec![eq_u32(b"a", 1), Filter::Or(vec![])]),
            Filter::Or(vec![Filter::And(vec![Filter::And(vec![])])]),
        ] {
            assert!(
                matches!(admit(&filter), Err(QueryError::InvalidQuery { .. })),
                "{filter:?}"
            );
        }
    }

    #[test]
    fn the_first_error_in_the_written_order_is_reported() {
        let bad_name = |field: &[u8]| eq_u32(field, 1);
        let filter = Filter::And(vec![
            eq_u32(b"a", 1),
            Filter::Or(vec![bad_name(b"1first"), Filter::And(vec![])]),
            bad_name(b"2second"),
        ]);
        assert!(matches!(
            admit(&filter),
            Err(QueryError::InvalidArgument { field, .. }) if field.as_bytes() == b"1first"
        ));
        let filter = Filter::Or(vec![Filter::And(vec![]), bad_name(b"1first")]);
        assert!(matches!(
            admit(&filter),
            Err(QueryError::InvalidQuery { .. })
        ));
    }

    /// `levels` `And` / `Or` levels over one leaf, alternating: the nested
    /// node is the last child of each `And` and the only one of each `Or`, so
    /// both ways a child is admitted are taken.
    fn nested(levels: u32) -> Filter {
        (0..levels).fold(eq_u32(b"a", 1), |filter, level| {
            if level % 2 == 0 {
                Filter::And(vec![eq_u32(b"b", 2), filter])
            } else {
                Filter::Or(vec![filter])
            }
        })
    }

    /// Whether `result` is the failure of a node over a depth cap of `cap`.
    fn over_the_cap(result: &Result<Plan>, cap: u32) -> bool {
        matches!(
            result,
            Err(QueryError::LimitExceeded { limit: "filter depth", max }) if *max == cap
        )
    }

    #[test]
    fn a_filter_nests_up_to_its_depth_cap() {
        for cap in [1, 2, 3, 64] {
            let at_the_cap = nested(cap);
            assert_eq!(
                Plan::admit(&at_the_cap, Some(cap)).expect("nests within the cap"),
                plan_of(&at_the_cap),
                "{cap}"
            );
            assert!(
                over_the_cap(&Plan::admit(&nested(cap + 1), Some(cap)), cap),
                "{cap}"
            );
        }
    }

    #[test]
    fn depth_counts_the_levels_of_the_longest_path() {
        // A leaf adds no level: it is admitted under a cap of 0, a node is not.
        let leaf = eq_u32(b"a", 1);
        Plan::admit(&leaf, Some(0)).expect("a leaf has no depth");
        assert!(over_the_cap(
            &Plan::admit(&Filter::Or(vec![leaf]), Some(0)),
            0
        ));
        // Siblings add no level, however many.
        let wide = Filter::Or((0..1000).map(|n| eq_u32(b"a", n)).collect());
        Plan::admit(&wide, Some(1)).expect("one level");
        // The deepest child sets the depth, wherever it is written.
        for uneven in [
            Filter::And(vec![nested(3), eq_u32(b"b", 1), nested(1)]),
            Filter::Or(vec![nested(1), nested(3)]),
        ] {
            Plan::admit(&uneven, Some(4)).expect("four levels");
            assert!(
                over_the_cap(&Plan::admit(&uneven, Some(3)), 3),
                "{uneven:?}"
            );
        }
    }

    #[test]
    fn a_not_is_a_level_of_its_own() {
        let (a, b) = (eq_u32(b"a", 1), eq_u32(b"b", 2));
        let filter = Filter::And(vec![a.clone(), not(b.clone())]);
        Plan::admit(&filter, Some(2)).expect("two levels");
        assert!(over_the_cap(&Plan::admit(&filter, Some(1)), 1));
        // A standalone `Not` is one too, over the cap or not.
        Plan::admit(&not(b.clone()), Some(1)).expect("one level");
        assert!(over_the_cap(&Plan::admit(&not(b.clone()), Some(0)), 0));
        let filter = Filter::Or(vec![not(not(b))]);
        Plan::admit(&filter, Some(3)).expect("three levels");
        assert!(over_the_cap(&Plan::admit(&filter, Some(2)), 2));
    }

    #[test]
    fn a_neq_is_a_leaf_a_positive_and_child_with_no_level_of_its_own() {
        let leaf = Filter::Neq {
            field: CellNameRef::raw(b"a").into(),
            value: EqValue::of(U32, 1),
        };
        Plan::admit(&leaf, Some(0)).expect("a leaf has no depth");
        // After an `And`'s first child, it narrows the running set.
        let first = eq_u32(b"b", 2);
        let and = Filter::And(vec![first.clone(), leaf.clone()]);
        assert_eq!(
            Plan::admit(&and, Some(1)).expect("one level"),
            Plan::And {
                first: Box::new(plan_of(&first)),
                rest: vec![AndChild::Positive(plan_of(&leaf))],
            }
        );
        assert!(over_the_cap(&Plan::admit(&and, Some(0)), 0));
    }

    #[test]
    fn with_no_cap_the_depth_is_not_checked() {
        Plan::admit(&nested(100), None).expect("no cap");
    }

    #[test]
    fn the_depth_is_checked_in_the_written_order() {
        let too_deep = nested(3);
        let bad_name = eq_u32(b"1bad", 1);
        // Whichever error is written first is the one reported.
        let filter = Filter::And(vec![bad_name.clone(), too_deep.clone()]);
        assert!(matches!(
            Plan::admit(&filter, Some(2)),
            Err(QueryError::InvalidArgument { .. })
        ));
        let filter = Filter::And(vec![too_deep, bad_name]);
        assert!(over_the_cap(&Plan::admit(&filter, Some(2)), 2));
        // A node over the cap fails before its children are looked at, so
        // before it is found to have none.
        let filter = Filter::And(vec![Filter::Or(vec![])]);
        assert!(over_the_cap(&Plan::admit(&filter, Some(1)), 1));
    }

    #[test]
    fn admission_stops_at_the_cap_however_deep_the_tree() {
        // Admitted in full, 5,000 levels would overflow a test thread's stack
        // in either build; under a cap, admission goes one level past it.
        let deep = nested(5_000);
        assert!(over_the_cap(&Plan::admit(&deep, Some(64)), 64));
    }
}
