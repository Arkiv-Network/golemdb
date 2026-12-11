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
fn open_config_query_limits_cap_queries() {
    let limits = QueryLimits {
        max_query_depth: 2,
        max_query_limit: 3,
        max_sort_keys: 1,
    };
    let db = Database::from_store(MemoryStore::new(), &config().with_query_limits(limits)).unwrap();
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
}

#[test]
fn query_limits_may_change_between_openings() {
    let store = MemoryStore::new();
    let query = || QueryOp::from_filter(red(), BUDGET).limit(4);
    let db = Database::from_store(store.clone(), &config()).unwrap();
    assert!(db.query(None, query()).result.is_ok());
    drop(db);

    let limits = QueryLimits {
        max_query_limit: 3,
        ..QueryLimits::DEFAULT
    };
    let reopened = Database::from_store(store, &config().with_query_limits(limits)).unwrap();
    assert_eq!(exceeded(&reopened, query()), ("query limit", 3));
}

#[test]
fn opening_rejects_a_depth_above_the_ceiling_or_a_query_limit_of_zero() {
    let deep = QueryLimits {
        max_query_depth: QueryLimits::DEPTH_CEILING + 1,
        ..QueryLimits::DEFAULT
    };
    let empty = QueryLimits {
        max_query_limit: 0,
        ..QueryLimits::DEFAULT
    };
    for limits in [deep, empty] {
        let opened = Database::from_store(MemoryStore::new(), &config().with_query_limits(limits));
        assert!(
            matches!(opened, Err(OpenError::InvalidConfig(_))),
            "{limits:?}"
        );
    }
}
