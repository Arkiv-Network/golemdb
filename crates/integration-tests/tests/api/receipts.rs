use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

use golemdb_api::*;
use golemdb_cells::{CellLimitError, CellNameError, CellValueParseError, system};
use golemdb_storage::{MemoryStore, StorageError, Store};
use std::error::Error;

use super::facade::each_backend;

const KEY: RecordKey = RecordKey([0x42; 32]);
// CRUD enforces this budget against explicit zero weights; query/count remain unmetered.
const BUDGET: Budget = Budget::Limited(0);

fn create() -> RecordOp<op::Create> {
    RecordOp::create(KEY, BUDGET)
        .field("age", CellValue::from_i32(30))
        .attribute("color", CellValue::from_str("red"))
}

fn filter(name: &str) -> Filter {
    Filter::Eq {
        field: CellNameRef::raw(name.as_bytes()).into(),
        value: EqValue::of(marker::Str, "red"),
    }
}

fn unchanged<T>(call: &Metered<T>, head: Option<CommitId>) {
    assert_eq!(call.receipt.cost, 0);
    if head.is_none() {
        assert!(call.receipt.ledger.is_empty());
    }
    assert_eq!(call.receipt.priced_at, head);
    assert_eq!(call.receipt.details, Details::default());
}

#[test]
fn effects_follow_actual_user_changes_and_failed_patches_are_atomic() {
    each_backend(|db| {
        let head = db.head().unwrap();
        let branch = db.begin().unwrap();
        let created = db.create(branch, create());
        assert_eq!(created.result.unwrap(), KEY);
        let details = created.receipt.details;
        assert_eq!(created.receipt.priced_at, Some(head));
        assert_eq!(created.receipt.evaluated_at, None);
        assert_eq!(created.receipt.cost, 0);
        assert_eq!(created.receipt.ledger.count("write.admission.entry"), 2);
        assert_eq!(created.receipt.ledger.count("write.admission.byte"), 15);
        // Two user cells, then #meta, #key, #is_live and the binding.
        assert_eq!(created.receipt.ledger.count("write.cell.create"), 6);
        assert_eq!(created.receipt.ledger.count("write.cell_trie_update"), 36);
        // `price`, then `#is_live`.
        assert_eq!(created.receipt.ledger.count("read.term"), 2);
        assert_eq!(details.cells_created, 2);
        assert_eq!(details.cell_bytes_written, 33);
        assert_eq!(details.index_joins, 1);
        assert_eq!(details.index_bytes_written, 10);
        assert_eq!(
            details.cells_updated + details.cells_deleted + details.index_leaves,
            0
        );
        assert_eq!(details.cell_bytes_deleted + details.index_bytes_deleted, 0);
        let version = db.branch_info(branch).unwrap().version;
        for patch in [
            RecordOp::patch(KEY, BUDGET),
            RecordOp::patch(KEY, BUDGET)
                .set("age", CellValue::from_i32(30))
                .set("color", CellValue::from_str("red"))
                .remove("missing"),
        ] {
            let call = db.patch(branch, patch);
            unchanged(&call, Some(head));
            call.result.unwrap();
            assert_eq!(call.receipt.ledger.count("write.admission.base"), 1);
            assert_eq!(call.receipt.ledger.count("write.cell.update"), 0);
            assert_eq!(db.branch_info(branch).unwrap().version, version);
        }
        let changed = db.patch(
            branch,
            RecordOp::patch(KEY, BUDGET).set("color", CellValue::from_str("blue")),
        );
        changed.result.unwrap();
        assert_eq!(changed.receipt.cost, 0);
        assert_eq!(changed.receipt.ledger.count("read.cell"), 3);
        assert_eq!(changed.receipt.ledger.count("read.term"), 2);
        assert_eq!(changed.receipt.ledger.count("write.cell.update"), 2);
        assert_eq!(changed.receipt.ledger.count("write.index.join"), 1);
        assert_eq!(changed.receipt.ledger.count("write.index.leave"), 1);
        let d = changed.receipt.details;
        assert_eq!(
            (d.cells_updated, d.cell_bytes_written, d.cell_bytes_deleted),
            (1, 18, 17)
        );
        assert_eq!(
            (
                d.index_joins,
                d.index_leaves,
                d.index_bytes_written,
                d.index_bytes_deleted
            ),
            (1, 1, 11, 10)
        );
        let before = db.get(ReadTarget::Branch(branch), RecordOp::get(KEY, BUDGET));
        unchanged(&before, Some(head));
        assert_eq!(before.receipt.evaluated_at, Some(head));
        assert_eq!(before.receipt.ledger.count("read.cell_scan"), 2);
        let before = before.result.unwrap();
        assert_eq!(
            before.cells[b"color".as_slice()].kind(),
            CellKind::Attribute
        );
        let version = db.branch_info(branch).unwrap().version;
        let failed = db.patch(
            branch,
            RecordOp::patch(KEY, BUDGET)
                .set("age", CellValue::from_i32(31))
                .set("zzz", CellValue::from_bool(true)),
        );
        unchanged(&failed, Some(head));
        assert_eq!(failed.receipt.ledger.count("read.cell"), 4);
        assert_eq!(failed.receipt.ledger.count("write.cell.update"), 0);
        assert!(
            matches!(failed.result, Err(ApiError::CellNotFound { name }) if name.as_bytes() == b"zzz")
        );
        assert_eq!(db.branch_info(branch).unwrap().version, version);
        assert_eq!(
            db.get(ReadTarget::Branch(branch), RecordOp::get(KEY, BUDGET))
                .result
                .unwrap(),
            before
        );
        let invalid_kind = db.patch(
            branch,
            RecordOp::patch(KEY, BUDGET).set("color", CellValue::from_bytes(b"blue")),
        );
        unchanged(&invalid_kind, Some(head));
        assert!(matches!(
            invalid_kind.result,
            Err(ApiError::InvalidArgument { .. })
        ));
        let kind_change = db.patch(
            branch,
            RecordOp::patch(KEY, BUDGET).field("color", CellValue::from_str("blue")),
        );
        kind_change.result.unwrap();
        let d = kind_change.receipt.details;
        assert_eq!((d.cells_updated, d.index_leaves, d.index_joins), (1, 1, 0));
        let type_change = db.patch(
            branch,
            RecordOp::patch(KEY, BUDGET).set("age", CellValue::from_u32(30)),
        );
        type_change.result.unwrap();
        assert_eq!(type_change.receipt.details.cells_updated, 1);
        let deleted = db.delete(branch, RecordOp::delete(KEY, BUDGET));
        deleted.result.unwrap();
        assert_eq!(deleted.receipt.cost, 0);
        // #meta, #key, #is_live and the two user cells.
        assert_eq!(deleted.receipt.ledger.count("read.cell"), 5);
        assert_eq!(deleted.receipt.ledger.count("write.cell.delete"), 6);
        let d = deleted.receipt.details;
        assert_eq!(
            (d.cells_deleted, d.cell_bytes_deleted, d.index_leaves),
            (2, 34, 0)
        );
        assert_eq!(d.cells_created + d.cells_updated + d.cell_bytes_written, 0);
        let missing = db.delete(branch, RecordOp::delete(KEY, BUDGET));
        unchanged(&missing, Some(head));
        assert!(matches!(missing.result, Err(ApiError::NotFound)));
    });
}

#[test]
fn handle_then_admission_then_record_state_and_failures_always_have_receipts() {
    each_backend(|db| {
        let head = db.head().unwrap();
        let branch = db.begin().unwrap();
        let invalid = || RecordOp::create(KEY, BUDGET).field("", CellValue::from_bool(true));
        let rejected = db.create(branch, invalid());
        unchanged(&rejected, Some(head));
        assert_eq!(rejected.receipt.ledger.count("write.admission.base"), 1);
        assert_eq!(rejected.receipt.ledger.count("write.admission.entry"), 1);
        assert_eq!(rejected.receipt.ledger.count("read.key"), 0);
        assert!(matches!(
            rejected.result,
            Err(ApiError::InvalidArgument { .. })
        ));
        assert_eq!(db.branch_info(branch).unwrap().version, 0);
        let bad_patch = db.patch(
            branch,
            RecordOp::patch(KEY, BUDGET).field(&"a".repeat(33), CellValue::from_bool(true)),
        );
        unchanged(&bad_patch, Some(head));
        assert_eq!(bad_patch.receipt.ledger.count("write.admission.entry"), 1);
        assert_eq!(bad_patch.receipt.ledger.count("write.admission.byte"), 0);
        assert!(matches!(
            bad_patch.result,
            Err(ApiError::InvalidArgument { .. })
        ));
        db.seal(branch).unwrap();
        let sealed = db.create(branch, invalid());
        unchanged(&sealed, None);
        assert!(matches!(sealed.result, Err(ApiError::Sealed)));
        let read = db.get(
            ReadTarget::Branch(branch),
            RecordOp::get(RecordKey(system::ALLOC.key), BUDGET),
        );
        unchanged(&read, Some(head));
        read.result.unwrap();
        db.discard(branch).unwrap();
        let dead = db.create(branch, invalid());
        unchanged(&dead, None);
        assert!(matches!(dead.result, Err(ApiError::HandleInvalid)));
        let dead_reserved = db.delete(
            branch,
            RecordOp::delete(RecordKey(system::ALLOC.key), BUDGET),
        );
        unchanged(&dead_reserved, None);
        assert!(matches!(dead_reserved.result, Err(ApiError::HandleInvalid)));
        let stale = db.begin().unwrap();
        let winner = db.begin().unwrap();
        db.commit(winner).unwrap();
        let rejected = db.create(stale, invalid());
        unchanged(&rejected, None);
        assert!(matches!(rejected.result, Err(ApiError::HandleInvalid)));
    });
}

#[test]
fn raw_admission_errors_preserve_input_order_causes_and_record_state() {
    each_backend(|db| {
        let branch = db.begin().unwrap();
        let head = db.head().unwrap();
        let allocator = || {
            db.get(
                ReadTarget::Branch(branch),
                RecordOp::get(RecordKey(system::ALLOC.key), BUDGET),
            )
            .result
            .unwrap()
        };
        let before_alloc = allocator();
        let before_info = db.branch_info(branch).unwrap();

        // An earlier deployment-limit error wins over a later syntax error.
        // This used to be impossible: the builder saved the later syntax error.
        let bad = RecordOp::create(KEY, BUDGET)
            .field("z", CellValue::from_str(&"x".repeat(65)))
            .field("", CellValue::from_bool(true));
        assert_eq!(bad.entries().len(), 2);
        let call = db.create(branch, bad);
        unchanged(&call, Some(head));
        let error = call.result.unwrap_err();
        assert!(error.to_string().contains("field(\"z\")"));
        assert!(error.source().unwrap().is::<CellLimitError>());

        let call = db.create(
            branch,
            RecordOp::create(KEY, BUDGET)
                .field("", CellValue::from_bool(true))
                .field("z", CellValue::from_str(&"x".repeat(65))),
        );
        unchanged(&call, Some(head));
        assert_eq!(
            call.result
                .unwrap_err()
                .source()
                .unwrap()
                .downcast_ref::<CellNameError>(),
            Some(&CellNameError::Empty)
        );

        let call = db.create(
            branch,
            RecordOp::create(KEY, BUDGET).attribute("payload", CellValue::from_bytes(b"x")),
        );
        unchanged(&call, Some(head));
        assert_eq!(
            call.result
                .unwrap_err()
                .source()
                .unwrap()
                .downcast_ref::<CellValueParseError>(),
            Some(&CellValueParseError::NotIndexable)
        );

        let call = db.create(
            branch,
            RecordOp::create(KEY, BUDGET)
                .field("age", CellValue::from_i32(1))
                .attribute("age", CellValue::from_i32(2)),
        );
        unchanged(&call, Some(head));
        assert!(
            call.result
                .unwrap_err()
                .to_string()
                .contains("already writes or removes")
        );
        assert_eq!(allocator(), before_alloc);
        assert_eq!(db.branch_info(branch).unwrap(), before_info);

        db.create(branch, create()).result.unwrap();
        let before = db
            .get(ReadTarget::Branch(branch), RecordOp::get(KEY, BUDGET))
            .result
            .unwrap();
        let version = db.branch_info(branch).unwrap().version;
        for patch in [
            RecordOp::patch(KEY, BUDGET)
                .field("age", CellValue::from_i32(99))
                .remove("age"),
            RecordOp::patch(KEY, BUDGET)
                .remove("age")
                .set("age", CellValue::from_i32(99)),
            RecordOp::patch(KEY, BUDGET)
                .field("age", CellValue::from_i32(99))
                .remove(""),
            RecordOp::patch(KEY, BUDGET)
                .field("age", CellValue::from_i32(99))
                .attribute("payload", CellValue::from_bytes(b"x")),
        ] {
            let call = db.patch(branch, patch);
            unchanged(&call, Some(head));
            assert!(matches!(call.result, Err(ApiError::InvalidArgument { .. })));
            assert_eq!(db.branch_info(branch).unwrap().version, version);
            assert_eq!(
                db.get(ReadTarget::Branch(branch), RecordOp::get(KEY, BUDGET))
                    .result
                    .unwrap(),
                before
            );
        }

        // Fixed target checks precede entry validation.
        let call = db.create(
            branch,
            RecordOp::create(RecordKey(system::ALLOC.key), BUDGET)
                .field("", CellValue::from_bool(true)),
        );
        unchanged(&call, Some(head));
        assert!(matches!(call.result, Err(ApiError::Reserved)));

        // A length failure's diagnostic is bounded even for a very large name.
        let call = db.patch(
            branch,
            RecordOp::patch(KEY, BUDGET).remove(&"a".repeat(100_000)),
        );
        unchanged(&call, Some(head));
        let error = call.result.unwrap_err();
        assert!(error.to_string().len() < 200);
        assert!(matches!(
            error.source().unwrap().downcast_ref::<CellNameError>(),
            Some(CellNameError::TooLong {
                actual: 100_000,
                ..
            })
        ));
    });
}

#[test]
fn get_normalizes_raw_projections_during_branch_and_committed_execution() {
    each_backend(|db| {
        let branch = db.begin().unwrap();
        db.create(branch, create()).result.unwrap();
        let request = RecordOp::get(KEY, BUDGET).only([
            b"color".as_slice(),
            b"#key",
            b"age",
            b"color",
            &[0, 255],
            b"age",
        ]);
        assert_eq!(request.names().unwrap().len(), 6);
        let pending = db
            .get(ReadTarget::Branch(branch), request.clone())
            .result
            .unwrap();
        assert_eq!(pending.cells.len(), 3);
        db.commit(branch).unwrap();
        assert_eq!(db.get(ReadTarget::Head, request).result.unwrap(), pending);
    });
}

#[test]
fn query_count_and_unavailable_history_report_the_selected_head() {
    each_backend(|db| {
        let branch = db.begin().unwrap();
        db.create(branch, create()).result.unwrap();
        let head = db.commit(branch).unwrap();
        let query = db.query(None, QueryOp::from_filter(filter("color"), BUDGET));
        unchanged(&query, Some(head));
        assert!(query.receipt.ledger.is_empty());
        let page = query.result.unwrap();
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.evaluated_at, head);
        assert_eq!(query.receipt.evaluated_at, Some(page.evaluated_at));
        let count = db.count(None, CountOp::filter(filter("color"), BUDGET));
        unchanged(&count, Some(head));
        assert!(count.receipt.ledger.is_empty());
        assert_eq!(count.receipt.evaluated_at, Some(head));
        assert_eq!(count.result.unwrap(), 1);
        let invalid = db.query(None, QueryOp::from_filter(filter("bad name"), BUDGET));
        unchanged(&invalid, Some(head));
        assert_eq!(invalid.receipt.evaluated_at, Some(head));
        assert!(matches!(
            invalid.result,
            Err(ApiError::InvalidArgument { .. })
        ));
        let invalid = db.count(None, CountOp::filter(filter("bad name"), BUDGET));
        unchanged(&invalid, Some(head));
        assert_eq!(invalid.receipt.evaluated_at, Some(head));
        assert!(matches!(
            invalid.result,
            Err(ApiError::InvalidArgument { .. })
        ));
        // More sort keys than `Database`'s cap of four.
        let by_age_five_times = vec![SortKey::asc("age", marker::I32); 5];
        let over_cap = db.query(
            None,
            QueryOp::from_filter(filter("color"), BUDGET).sort(by_age_five_times),
        );
        unchanged(&over_cap, Some(head));
        assert!(matches!(
            over_cap.result,
            Err(ApiError::LimitExceeded { .. })
        ));
        for requested in [CommitId::GENESIS, CommitId::new(head.get() + 1)] {
            let get = db.get(ReadTarget::Commit(requested), RecordOp::get(KEY, BUDGET));
            unchanged(&get, Some(head));
            if requested == CommitId::GENESIS {
                assert!(matches!(get.result, Err(ApiError::NotFound)));
                assert_eq!(get.receipt.ledger.count("read.key"), 1);
            } else {
                assert!(matches!(get.result, Err(ApiError::CommitInFuture { .. })));
                assert!(get.receipt.ledger.is_empty());
            }
            let query = db.query(
                Some(requested),
                QueryOp::from_filter(filter("color"), BUDGET),
            );
            unchanged(&query, Some(head));
            assert_eq!(query.receipt.evaluated_at, None);
            assert!(matches!(
                query.result,
                Err(ApiError::CommitUnavailable { .. })
            ));
            let count = db.count(Some(requested), CountOp::filter(filter("color"), BUDGET));
            unchanged(&count, Some(head));
            assert_eq!(count.receipt.evaluated_at, None);
            assert!(matches!(
                count.result,
                Err(ApiError::CommitUnavailable { .. })
            ));
        }
    });
}

#[test]
fn boolean_admission_failures_retain_the_selected_head() {
    each_backend(|db| {
        let head = db.commit(db.begin().unwrap()).unwrap();
        // Database currently caps And/Or/Not nesting at 64 levels.
        let too_deep = (0..65).fold(filter("color"), |child, _| Filter::And(vec![child]));
        // A standalone `Not` is admitted; an invalid tree under one is not.
        let invalid_under_not = Filter::Not(Box::new(Filter::Or(vec![])));
        for filter in [
            Filter::And(vec![]),
            Filter::Or(vec![]),
            too_deep,
            invalid_under_not,
        ] {
            let query = db.query(None, QueryOp::from_filter(filter.clone(), BUDGET));
            let count = db.count(None, CountOp::filter(filter, BUDGET));
            unchanged(&query, Some(head));
            unchanged(&count, Some(head));
            for error in [query.result.unwrap_err(), count.result.unwrap_err()] {
                assert!(matches!(
                    error,
                    ApiError::InvalidQuery { .. }
                        | ApiError::LimitExceeded {
                            limit: "filter depth",
                            max: 64
                        }
                ));
            }
        }
    });
}

#[test]
fn limit_failures_retain_the_selected_head() {
    each_backend(|db| {
        let head = db.commit(db.begin().unwrap()).unwrap();
        let query = |limit| {
            db.query(
                None,
                QueryOp::from_filter(filter("color"), BUDGET).limit(limit),
            )
        };
        let zero = query(0);
        unchanged(&zero, Some(head));
        assert!(matches!(zero.result, Err(ApiError::InvalidQuery { .. })));
        // Database currently caps a query's limit at its page size, 100.
        let over = query(101);
        unchanged(&over, Some(head));
        assert!(matches!(
            over.result,
            Err(ApiError::LimitExceeded {
                limit: "query limit",
                max: 100
            })
        ));
    });
}

#[derive(Clone, Default)]
struct PausingStore {
    inner: MemoryStore,
    pause: Arc<Mutex<Option<ReadPause>>>,
    fail: Arc<AtomicBool>,
}

struct ReadPause {
    captured: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

const READ_TIMEOUT: Duration = Duration::from_secs(10);

impl Store for PausingStore {
    type Read<'a> = <MemoryStore as Store>::Read<'a>;
    type Write<'a> = <MemoryStore as Store>::Write<'a>;
    fn max_key_size(&self) -> usize {
        self.inner.max_key_size()
    }
    fn max_value_size(&self) -> usize {
        self.inner.max_value_size()
    }
    fn begin_read(&self) -> golemdb_storage::Result<Self::Read<'_>> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(StorageError::Backend("injected head read failure".into()));
        }
        let snapshot = self.inner.begin_read()?;
        let pause = self.pause.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.captured.send(()).map_err(|error| {
                StorageError::Backend(format!("snapshot receiver disconnected: {error}").into())
            })?;
            pause.resume.recv_timeout(READ_TIMEOUT).map_err(|error| {
                StorageError::Backend(format!("snapshot was not resumed: {error}").into())
            })?;
        }
        Ok(snapshot)
    }
    fn begin_write(&self) -> golemdb_storage::Result<Self::Write<'_>> {
        self.inner.begin_write()
    }
}

fn paused_database() -> (Database, PausingStore) {
    let store = PausingStore::default();
    let config = OpenConfig::new(Genesis::new(
        HashAlgorithm::Blake3,
        CellLimits {
            max_cell_name_len: 32,
            max_str_len: 64,
            max_bytes_len: 128,
        },
        golemdb_api::RecordLimits {
            max_cells: 100,
            max_indexed_cells: 100,
        },
        0,
        None,
        golemdb_api::PricingConfig::zero(),
    ));
    let db = Database::from_store(store.clone(), &config).unwrap();
    (db, store)
}

#[test]
fn advancing_head_cannot_change_the_context_of_an_inflight_read() {
    let cases: &[(&str, &[u64])] = &[
        ("get", &[]),
        ("branch get", &[]),
        ("get", &[3, 0]),
        ("branch get", &[3, 0]),
        ("get", &[3]),
        ("branch get", &[3]),
        ("query", &[3]),
        ("count", &[3]),
    ];
    for &(operation, weight_updates) in cases {
        let (db, store) = paused_database();
        let branch = db.begin().unwrap();
        db.create(branch, create()).result.unwrap();
        let old_head = db.commit(branch).unwrap();
        let reader_branch = db.begin().unwrap();
        let deleting = db.begin().unwrap();
        db.delete(deleting, RecordOp::delete(KEY, BUDGET))
            .result
            .unwrap();
        for &value in weight_updates {
            db.set_weight(deleting, 1, "read.cell", value).unwrap();
        }
        let (captured_tx, captured_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let (completed_tx, completed_rx) = mpsc::channel();
        *store.pause.lock().unwrap() = Some(ReadPause {
            captured: captured_tx,
            resume: resume_rx,
        });
        let reader = db.clone();
        let task = std::thread::spawn(move || {
            let outcome = match operation {
                "get" => reader
                    .get(ReadTarget::Head, RecordOp::get(KEY, BUDGET))
                    .map(|_| 1),
                "branch get" => reader
                    .get(
                        ReadTarget::Branch(reader_branch),
                        RecordOp::get(KEY, BUDGET),
                    )
                    .map(|_| 1),
                "query" => reader
                    .query(None, QueryOp::from_filter(filter("color"), BUDGET))
                    .map(|p| p.records.len() as u64),
                _ => reader.count(None, CountOp::filter(filter("color"), BUDGET)),
            };
            completed_tx.send(outcome).expect("receive read outcome");
        });
        captured_rx
            .recv_timeout(READ_TIMEOUT)
            .expect("reader captures its snapshot before the commit");
        let publisher = db.clone();
        let (committed_tx, committed_rx) = mpsc::channel();
        let commit = std::thread::spawn(move || {
            committed_tx.send(publisher.commit(deleting)).unwrap();
        });
        // CRUD holds the pricing guard while selecting its storage snapshot.
        // Only changed prices require exclusion. Data-only and net-zero price
        // commits must finish while CRUD still holds its pricing read guard.
        let price = weight_updates.last().copied().unwrap_or(0);
        let must_wait = price != 0 && matches!(operation, "get" | "branch get");
        let early = committed_rx.recv_timeout(if must_wait {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(2)
        });
        resume_tx.send(()).expect("resume snapshot/pricing capture");
        assert_eq!(
            early.is_ok(),
            !must_wait,
            "{operation}, updates {weight_updates:?}: {early:?}"
        );
        let new_head = match early {
            Ok(result) => result.unwrap(),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                committed_rx.recv_timeout(READ_TIMEOUT).unwrap().unwrap()
            }
            Err(error) => panic!("publication disconnected: {error}"),
        };
        let outcome = completed_rx
            .recv_timeout(READ_TIMEOUT)
            .expect("reader completes after resuming");
        task.join().unwrap();
        commit.join().unwrap();
        unchanged(&outcome, Some(old_head));
        assert_eq!(outcome.receipt.evaluated_at, Some(old_head));
        assert_eq!(outcome.result.unwrap(), 1);
        assert!(new_head > old_head);
        assert_eq!(
            db.model_weights(None, None).unwrap().weights["read.cell"],
            price
        );
    }
}

#[test]
fn inability_to_select_a_snapshot_has_no_pricing_commit() {
    let (db, store) = paused_database();
    let branch = db.begin().unwrap();
    store.fail.store(true, Ordering::SeqCst);
    let calls = [
        db.get(ReadTarget::Head, RecordOp::get(KEY, BUDGET))
            .map(|_| ()),
        db.create(branch, create()).map(|_| ()),
        db.query(None, QueryOp::from_filter(filter("color"), BUDGET))
            .map(|_| ()),
        db.count(None, CountOp::filter(filter("color"), BUDGET))
            .map(|_| ()),
    ];
    for call in calls {
        unchanged(&call, None);
        assert_eq!(call.receipt.evaluated_at, None);
        assert!(matches!(call.result, Err(ApiError::Internal { .. })));
    }
}

#[test]
fn result_and_error_mapping_preserve_the_receipt() {
    let mut receipt = Receipt::default();
    receipt.cost = 12;
    receipt.priced_at = Some(CommitId::new(3));
    let success = Metered::new(Ok(4), receipt.clone()).map(|n| n * 2);
    assert_eq!(success.receipt, receipt);
    assert_eq!(success.into_result().unwrap(), 8);
    let failure: Metered<()> = Metered::new(Err(ApiError::NotFound), receipt.clone());
    let mapped = failure.map_err(|_| ApiError::AlreadyExists);
    assert_eq!(mapped.receipt, receipt);
    assert!(matches!(mapped.into_result(), Err(ApiError::AlreadyExists)));
}
