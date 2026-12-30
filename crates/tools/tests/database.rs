//! Prune and verify a store the engine created, then reopen it through the engine.

mod common;

use common::genesis_config;
use golemdb_api::{
    Api, Budget, CellValue, Database, OpenConfig, ReadTarget, Record, RecordKey, RecordOp,
};
use golemdb_pruning::PruningConfig;
use golemdb_storage::MemoryStore;
use golemdb_storage_mdbx::MdbxStore;
use golemdb_tools::{
    prune::{PruneOptions, prune},
    verify::verify,
};

const BUDGET: Budget = Budget::Limited(u64::MAX);

fn config() -> OpenConfig {
    OpenConfig::new(genesis_config(0, None))
}

fn records(db: &Database) -> Vec<Option<Record>> {
    (0..4)
        .map(|n| {
            db.get(ReadTarget::Head, RecordOp::get(RecordKey([n; 32]), BUDGET))
                .into_result()
                .ok()
        })
        .collect()
}

#[test]
fn a_database_store_prunes_verifies_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let db = Database::open(&path, &config()).unwrap();
    let branch = db.begin().unwrap();
    for n in 0..4 {
        let create = RecordOp::create(RecordKey([n; 32]), BUDGET)
            .attribute("status", CellValue::from_str("new"))
            .field("note", CellValue::from_str("first"));
        db.create(branch, create).into_result().unwrap();
    }
    db.commit(branch).unwrap();
    for round in 0..20u8 {
        let branch = db.begin().unwrap();
        let patch = RecordOp::patch(RecordKey([round % 4; 32]), BUDGET)
            .set("status", CellValue::from_str(&format!("s{round}")));
        db.patch(branch, patch).into_result().unwrap();
        db.commit(branch).unwrap();
    }
    let branch = db.begin().unwrap();
    let delete = RecordOp::delete(RecordKey([3; 32]), BUDGET);
    db.delete(branch, delete).into_result().unwrap();
    db.commit(branch).unwrap();
    let head = db.head().unwrap().get();
    let before = records(&db);
    assert!(before[..3].iter().all(Option::is_some) && before[3].is_none());
    drop(db);

    let store = MdbxStore::open(&path).unwrap();
    assert_eq!(verify(&store).unwrap(), head);
    let options = PruneOptions::new(PruningConfig::new(3));
    let report = prune(&store, &MemoryStore::new(), options).unwrap();
    assert!(report.tries.deleted > 0, "{report:?}");
    assert_eq!(verify(&store).unwrap(), head);
    drop(store);

    let db = Database::open(&path, &config()).unwrap();
    assert_eq!(db.head().unwrap().get(), head);
    assert_eq!(records(&db), before);
}
