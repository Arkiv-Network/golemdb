//! Query: filtering, the `Neq` leaf.
//!
//! Tested here: the `Neq` rule, and the rules for every predicate as they apply to
//! a `Neq`: typed, and seeing attributes only.
//!
//! Not covered here:
//! - The section's other rules: written-order evaluation, the `And`'s early exit
//!   and region confinement, standalone `Not` over the live set, `Or` returning a
//!   record once, and `LimitExceeded` for depth.
//! - "A `Neq` steps through every term of its value's type under the name but the
//!   value's, so its cost grows with the number of distinct values": a query's
//!   cost is not visible, since budgets are accepted but not enforced, and its
//!   receipt carries no ledger.

use golemdb_conformance::*;

fn name(name: &str) -> CellName {
    let max_len = usize::try_from(LIMITS.max_cell_name_len).unwrap();
    CellNameRef::parse_user(name.as_bytes(), max_len)
        .unwrap()
        .into()
}

fn eq(field: &str, value: CellValue) -> Filter {
    Filter::Eq {
        field: name(field),
        value: EqValue::try_from(value).unwrap(),
    }
}

fn neq(field: &str, value: CellValue) -> Filter {
    Filter::Neq {
        field: name(field),
        value: EqValue::try_from(value).unwrap(),
    }
}

fn not(filter: Filter) -> Filter {
    Filter::Not(Box::new(filter))
}

fn str(value: &str) -> CellValue {
    CellValue::from_str(value)
}

/// The keys of the records `filter` matches at the head, in query order, after
/// checking that `count` agrees.
#[track_caller]
fn matches(db: &TestDb, filter: Filter) -> Vec<RecordKey> {
    let keys: Vec<_> = db
        .query(None, QueryOp::from_filter(filter.clone(), B))
        .result
        .unwrap()
        .records
        .into_iter()
        .map(|record| record.key)
        .collect();
    let count = db.count(None, CountOp::filter(filter, B)).result.unwrap();
    assert_eq!(count, keys.len() as u64);
    keys
}

/// Records 1–3 hold a `str` `color` attribute: red, blue, green. Record 4 has no
/// `color`, 5 a `u32` one, 6 a `str` `color` field of red, and 7 no cell at all.
/// Created in key order, so record ID order, the query order, is key order.
fn setup() -> TestDb {
    let db = TestDb::new();
    let branch = db.begin().unwrap();
    for record in [
        RecordOp::create(key(1), B).attribute("color", str("red")),
        RecordOp::create(key(2), B).attribute("color", str("blue")),
        RecordOp::create(key(3), B).attribute("color", str("green")),
        RecordOp::create(key(4), B).attribute("shape", str("square")),
        RecordOp::create(key(5), B).attribute("color", CellValue::from_u32(7)),
        RecordOp::create(key(6), B).field("color", str("red")),
        RecordOp::create(key(7), B),
    ] {
        db.create(branch, record).result.unwrap();
    }
    db.commit(branch).unwrap();
    db
}

/// "**`Neq` is SQL's `<>`, `Not` of an `Eq` MongoDB's `$ne`:** a `Neq` matches
/// only records holding an attribute of its name, in its value's type, with
/// another value; a `Not` of the `Eq` also matches records with no such
/// attribute, or one of another type."
#[test]
fn neq_matches_only_another_value_and_a_not_of_the_eq_also_the_rest() {
    let db = setup();
    assert_eq!(matches(&db, neq("color", str("red"))), [key(2), key(3)]);
    // Records 4 (no `color`), 5 (a `u32`), 6 (a field) and 7 (no cell) too.
    assert_eq!(
        matches(&db, not(eq("color", str("red")))),
        [key(2), key(3), key(4), key(5), key(6), key(7)]
    );
    // A value no record holds: every `str` `color` attribute.
    assert_eq!(
        matches(&db, neq("color", str("pink"))),
        [key(1), key(2), key(3)]
    );
}

/// "**Predicates are typed:** a cell of another type under the same name is
/// treated as absent."
#[test]
fn a_neq_reads_only_its_values_type() {
    let db = setup();
    // The `u32` `color` is another value of a `u32` `Neq`, and absent to a `str` one.
    assert_eq!(matches(&db, neq("color", CellValue::from_u32(1))), [key(5)]);
    assert!(matches(&db, neq("color", CellValue::from_u32(7))).is_empty());
    assert!(matches(&db, neq("color", CellValue::from_u64(1))).is_empty());
}

/// "**Predicates see attributes only:** fields are never indexed, so a leaf never
/// matches a field, and a `Not` of it matches a record holding the same name and
/// value as a field."
#[test]
fn a_neq_never_matches_a_field() {
    let db = setup();
    // Record 6's `color` field of red is another value than blue, but not seen.
    assert_eq!(matches(&db, neq("color", str("blue"))), [key(1), key(3)]);
    // Patched into an attribute, it is.
    let branch = db.begin().unwrap();
    db.patch(
        branch,
        RecordOp::patch(key(6), B).attribute("color", str("red")),
    )
    .result
    .unwrap();
    db.commit(branch).unwrap();
    assert_eq!(
        matches(&db, neq("color", str("blue"))),
        [key(1), key(3), key(6)]
    );
}
