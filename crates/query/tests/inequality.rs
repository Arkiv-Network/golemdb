//! Filter semantics against a real database: which records a `Neq` leaf
//! matches, for every indexable type, as records are created, patched and
//! deleted, and which `Neq` leaves admission rejects. A `Neq` is SQL's `<>`:
//! only records holding the attribute, in the leaf's type, with another
//! value. A `Not` of the `Eq` also keeps the records that do not.

mod support;

use std::collections::BTreeMap;

use golemdb_api::{
    Api, ApiError, Budget, CellNameRef, EqValue, Filter, RecordOp,
    marker::{Date32, Dec32, I32},
};
use golemdb_cells::{CellValue, CellValueParseError};
use golemdb_index::TermError;
use proptest::prelude::*;
use support::{
    TestDb, eq, key, neq, other_value_of_each_type, record, small_value, value_of_each_type,
};

fn i32(n: i32) -> CellValue {
    CellValue::from_i32(n)
}

fn str(value: &str) -> CellValue {
    CellValue::from_str(value)
}

fn not(filter: Filter) -> Filter {
    Filter::Not(Box::new(filter))
}

#[test]
fn neq_matches_another_value_of_its_type_in_every_type() {
    let (values, others) = (value_of_each_type(), other_value_of_each_type());
    let test = TestDb::default();
    test.create(
        values
            .iter()
            .zip(&others)
            .enumerate()
            .flat_map(|(n, (value, other))| {
                assert_ne!(value, other, "two values of one type");
                let n = n as u64;
                [
                    record(key(2 * n), &[("f", value.clone())]),
                    record(key(2 * n + 1), &[("f", other.clone())]),
                ]
            }),
    );
    // Each type's other value only: every other type's records are absent.
    for (n, (value, other)) in values.into_iter().zip(others).enumerate() {
        let n = n as u64;
        for (filter, expected) in [
            (neq("f", value.clone()), key(2 * n + 1)),
            (neq("f", other.clone()), key(2 * n)),
        ] {
            assert_eq!(test.keys(filter.clone()).unwrap(), [expected], "{filter:?}");
            assert_eq!(test.count(filter.clone()).unwrap(), 1, "{filter:?}");
        }
    }
}

#[test]
fn neq_needs_the_attribute_in_its_type_unlike_a_not_of_the_eq() {
    let test = TestDb::default();
    test.create([
        record(key(1), &[("f", i32(0))]),
        record(key(2), &[("f", i32(1))]),
        // No `f`; then `f` of another type; then `f` as a field, which is
        // never indexed; then names `f` is a prefix of, or `f` in another case.
        record(key(3), &[]),
        record(key(4), &[("f", CellValue::from_u32(1))]),
        record(key(5), &[("f", str("1"))]),
        RecordOp::create(key(6), Budget::Limited(u64::MAX)).field("f", i32(1)),
        record(key(7), &[("f-", i32(1)), ("fa", i32(1))]),
        record(key(8), &[("F", i32(1))]),
    ]);
    assert_eq!(test.keys(neq("f", i32(0))).unwrap(), [key(2)]);
    assert_eq!(test.count(neq("f", i32(0))).unwrap(), 1);
    // A value no record holds: every `i32` `f`.
    assert_eq!(test.keys(neq("f", i32(2))).unwrap(), [key(1), key(2)]);
    // A `Not` of the `Eq` keeps every record that is not an `i32` 0.
    let everyone_else: Vec<_> = (2..=8).map(key).collect();
    assert_eq!(test.keys(not(eq("f", i32(0)))).unwrap(), everyone_else);
    // So a `Not` of the `Neq` keeps the `i32` 0 and every record with no
    // `i32` `f`.
    let mut expected = vec![key(1)];
    expected.extend((3..=8).map(key));
    assert_eq!(test.keys(not(neq("f", i32(0)))).unwrap(), expected);
}

#[test]
fn after_an_ands_first_child_neq_keeps_only_the_other_values() {
    // The decision brief's fixture: `status`, an `i32` `amount`, some
    // records with no `amount`, one with a `str` `amount`.
    let test = TestDb::default();
    let active = str("active");
    test.create([
        record(
            key(100),
            &[("status", active.clone()), ("amount", i32(100))],
        ),
        record(key(101), &[("status", active.clone()), ("amount", i32(50))]),
        record(key(102), &[("status", active.clone())]),
        record(
            key(103),
            &[("status", active.clone()), ("amount", str("100"))],
        ),
        record(key(104), &[("status", str("closed")), ("amount", i32(50))]),
        record(
            key(105),
            &[("status", active.clone()), ("amount", i32(200))],
        ),
    ]);
    let status = || eq("status", active.clone());
    let filter = Filter::And(vec![status(), neq("amount", i32(100))]);
    assert_eq!(test.keys(filter.clone()).unwrap(), [key(101), key(105)]);
    assert_eq!(test.count(filter).unwrap(), 2);
    // With a `Not` of the `Eq`: the record with no `amount` and the one
    // with a `str` `amount` too.
    let filter = Filter::And(vec![status(), not(eq("amount", i32(100)))]);
    assert_eq!(
        test.keys(filter).unwrap(),
        [key(101), key(102), key(103), key(105)]
    );
}

#[test]
fn patched_and_deleted_records_follow_their_cells() {
    let test = TestDb::default();
    let (blue, red) = (str("blue"), str("red"));
    test.create(
        std::iter::once(record(key(1), &[("color", blue.clone())]))
            .chain((2..=6).map(|n| record(key(n), &[("color", red.clone())]))),
    );
    let filter = || neq("color", blue.clone());
    assert_eq!(
        test.keys(filter()).unwrap(),
        (2..=6).map(key).collect::<Vec<_>>()
    );

    let budget = Budget::Limited(u64::MAX);
    let branch = test.db.begin().unwrap();
    for patch in [
        // Another value: starts matching.
        RecordOp::patch(key(1), budget).attribute("color", str("green")),
        // The value: stops.
        RecordOp::patch(key(2), budget).attribute("color", blue.clone()),
        // No cell, another type, a field: each stops.
        RecordOp::patch(key(3), budget).remove("color"),
        RecordOp::patch(key(4), budget).attribute("color", CellValue::from_u32(7)),
        RecordOp::patch(key(5), budget).field("color", red.clone()),
    ] {
        test.db.patch(branch, patch).into_result().unwrap();
    }
    test.db
        .delete(branch, RecordOp::delete(key(6), budget))
        .into_result()
        .unwrap();
    test.db.commit(branch).unwrap();

    assert_eq!(test.keys(filter()).unwrap(), [key(1)]);
    assert_eq!(test.count(filter()).unwrap(), 1);
}

#[test]
fn neq_leaves_out_only_its_own_string() {
    // A `str` term ends in 0x00, so a value's term sorts before every longer
    // string the value starts: those lie above it, and match.
    let values = ["", "a", "a\u{1}", "ab", "b", "é"];
    let test = TestDb::default();
    test.create(
        values
            .iter()
            .enumerate()
            .map(|(n, value)| record(key(n as u64), &[("s", str(value))])),
    );
    for (left_out, value) in values.iter().enumerate() {
        let expected: Vec<_> = (0..values.len())
            .filter(|&n| n != left_out)
            .map(|n| key(n as u64))
            .collect();
        assert_eq!(
            test.keys(neq("s", str(value))).unwrap(),
            expected,
            "{value:?}"
        );
    }
}

#[test]
fn negative_zero_is_zero() {
    let float = |value: f64| CellValue::from_f64(value).expect("not NaN");
    let test = TestDb::default();
    test.create([
        record(key(1), &[("x", float(-0.0))]),
        record(key(2), &[("x", float(-1.0))]),
        record(key(3), &[("x", float(f64::INFINITY))]),
    ]);
    for zero in [0.0, -0.0] {
        assert_eq!(
            test.keys(neq("x", float(zero))).unwrap(),
            [key(2), key(3)],
            "{zero}"
        );
    }
    assert_eq!(
        test.keys(neq("x", float(f64::INFINITY))).unwrap(),
        [key(1), key(2)]
    );
}

#[test]
fn typed_values_match_as_their_runtime_form_does() {
    let test = TestDb::default();
    test.create([
        record(key(1), &[("f", CellValue::from_dec32_unscaled(5))]),
        record(key(2), &[("f", i32(5))]),
        record(key(3), &[("f", CellValue::from_date32(5))]),
        record(key(4), &[("f", i32(6))]),
    ]);
    let typed = |value| Filter::Neq {
        field: CellNameRef::parse_user(b"f", 32)
            .expect("valid name")
            .into(),
        value,
    };
    // One Rust value, three cell types: the marker decides the run read.
    assert_eq!(test.keys(typed(EqValue::of(I32, 5))).unwrap(), [key(4)]);
    assert!(test.keys(typed(EqValue::of(Dec32, 5))).unwrap().is_empty());
    assert_eq!(test.keys(typed(EqValue::of(Date32, 6))).unwrap(), [key(3)]);
    let runtime = neq("f", i32(5));
    assert_eq!(runtime, typed(EqValue::of(I32, 5)));
}

#[test]
fn invalid_arguments_are_errors_not_empty_results() {
    let test = TestDb::default();
    test.create([record(key(1), &[("f", i32(1))])]);
    for (filter, expected) in [
        (neq("not valid", i32(1)), TermError::InvalidName),
        // An engine name, the indexed live marker included.
        (
            neq("#is_live", CellValue::from_bool(false)),
            TermError::InvalidName,
        ),
        // No attribute holds a str with 0x00.
        (
            neq("f", str("a\0")),
            TermError::Value(CellValueParseError::NulInStrAttributeValue),
        ),
    ] {
        let result = test.keys(filter.clone());
        let Err(ApiError::InvalidArgument {
            source: Some(source),
            ..
        }) = &result
        else {
            panic!("{filter:?}: expected InvalidArgument, got {result:?}");
        };
        assert_eq!(
            source.downcast_ref::<TermError>(),
            Some(&expected),
            "{filter:?}"
        );
    }
}

const FIELDS: [&str; 3] = ["a", "ab", "b"];

fn field() -> impl Strategy<Value = &'static str> {
    prop::sample::select(&FIELDS[..])
}

proptest! {
    // Each case builds and commits a whole database.
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn inequality_matches_a_model(
        records in prop::collection::vec(
            prop::collection::btree_map(field(), small_value(), 0..4),
            0..24,
        ),
        filters in prop::collection::vec(
            (field(), small_value(), any::<Option<prop::sample::Index>>()),
            1..12,
        ),
    ) {
        let test = TestDb::default();
        test.create(records.iter().enumerate().map(|(n, cells)| {
            let cells: Vec<_> = cells.iter().map(|(field, value)| (*field, value.clone())).collect();
            record(key(n as u64), &cells)
        }));
        let stored: Vec<(&str, &CellValue)> = records
            .iter()
            .flat_map(|cells| cells.iter().map(|(field, value)| (*field, value)))
            .collect();
        for (field, value, pick) in filters {
            // Mostly ask for cells that exist, so a value is often left out.
            let (field, value) = match pick {
                Some(pick) if !stored.is_empty() => {
                    let (field, value) = stored[pick.index(stored.len())];
                    (field, value.clone())
                }
                Some(_) | None => (field, value),
            };
            // A record matches iff its cell under `field` has the leaf's type
            // and another value. Records are created in order, so record IDs,
            // and with them the query order, follow `n`.
            let expected: Vec<_> = records
                .iter()
                .enumerate()
                .filter(|(_, cells): &(usize, &BTreeMap<&str, CellValue>)| {
                    cells.get(field).is_some_and(|cell| {
                        cell.cell_type() == value.cell_type() && *cell != value
                    })
                })
                .map(|(n, _)| key(n as u64))
                .collect();
            prop_assert_eq!(test.count(neq(field, value.clone())).unwrap(), expected.len() as u64);
            prop_assert_eq!(test.keys(neq(field, value)).unwrap(), expected);
        }
    }
}
