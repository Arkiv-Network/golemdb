use golemdb_api::*;
use golemdb_storage::MemoryStore;

const BUDGET: Budget = Budget::Limited(u64::MAX);

fn config() -> OpenConfig {
    OpenConfig::new(Genesis::new(
        HashAlgorithm::Keccak256,
        CellLimits {
            max_cell_name_len: 32,
            max_str_len: 64,
            max_bytes_len: 128,
        },
        RecordLimits {
            max_cells: 100,
            max_indexed_cells: 100,
        },
        0,
        None,
        PricingConfig::zero(),
    ))
}

fn red() -> Filter {
    Filter::Eq {
        field: CellNameRef::raw(b"color").into(),
        value: EqValue::of(marker::Str, "red"),
    }
}

/// `red` under `depth` `Not` levels.
fn nested(depth: u32) -> Filter {
    (0..depth).fold(red(), |filter, _| Filter::Not(Box::new(filter)))
}

fn exceeded(db: &Database, op: QueryOp) -> (&'static str, u32) {
    match db.query(None, op).result {
        Err(ApiError::LimitExceeded { limit, max }) => (limit, max),
        other => panic!("expected LimitExceeded, got {other:?}"),
    }
}

#[test]
fn opening_query_limits_cap_a_query_and_a_count() {
    let limits = QueryLimits::new(2, 3, 1);
    let config = config().with_query_limits(limits);
    let db = Database::from_store(MemoryStore::new(), &config).unwrap();
    let query = |filter| QueryOp::from_filter(filter, BUDGET);

    assert!(db.query(None, query(nested(2)).limit(3)).result.is_ok());
    let by_age = SortKey::asc("age", marker::I32);
    assert!(
        db.query(None, query(red()).sort([by_age.clone()]))
            .result
            .is_ok()
    );

    assert_eq!(exceeded(&db, query(nested(3))), ("filter depth", 2));
    assert_eq!(exceeded(&db, query(red()).limit(4)), ("query limit", 3));
    let two_keys = query(red()).sort([by_age, SortKey::asc("color", marker::Str)]);
    assert_eq!(exceeded(&db, two_keys), ("sort key count", 1));

    let count = |filter| CountOp::filter(filter, BUDGET);
    assert!(db.count(None, count(nested(2))).result.is_ok());
    assert!(matches!(
        db.count(None, count(nested(3))).result,
        Err(ApiError::LimitExceeded {
            limit: "filter depth",
            max: 2
        })
    ));
}

#[test]
fn per_call_limits_replace_the_opening_ones() {
    let config = config().with_query_limits(QueryLimits::new(2, 3, 1));
    let db = Database::from_store(MemoryStore::new(), &config).unwrap();
    let own = QueryLimits::STANDARD;

    let query = QueryOp::from_filter(nested(3), BUDGET).limit(4);
    assert!(db.query(None, query.with_limits(own)).result.is_ok());
    let count = CountOp::filter(nested(3), BUDGET).with_limits(own);
    assert!(db.count(None, count).result.is_ok());

    let tighter = QueryOp::from_filter(red(), BUDGET).limit(2);
    let tighter = tighter.with_limits(QueryLimits::new(None, 1, None));
    assert_eq!(exceeded(&db, tighter), ("query limit", 1));
}

#[test]
fn no_depth_cap_or_one_above_the_ceiling_holds_as_the_ceiling() {
    let db = Database::from_store(MemoryStore::new(), &config()).unwrap();
    let ceiling = QueryLimits::DEPTH_CEILING;
    for max_query_depth in [None, Some(u32::MAX)] {
        let limits = QueryLimits::new(max_query_depth, None, None);
        let query = |depth| QueryOp::from_filter(nested(depth), BUDGET).with_limits(limits);
        assert!(db.query(None, query(ceiling)).result.is_ok());
        assert_eq!(exceeded(&db, query(ceiling + 1)), ("filter depth", ceiling));
    }
}
