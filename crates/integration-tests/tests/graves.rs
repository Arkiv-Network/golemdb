//! After every commit of a random workload (creates, cell writes, removes and
//! re-adds, record deletes and re-creations under the same key), with pruning
//! off, on, and switched, each record's live `Cell` rows are its live cells,
//! and its graves, after every live cell, exactly its deleted cells whose
//! deletion pruning has not passed. The history floor is what the windows
//! imply, and no grave it passes is left. Record keys beginning with
//! 0xFE or 0xFF put such names in `#recordKeys`.

use std::collections::{BTreeMap, BTreeSet};

use golemdb_api::*;
use golemdb_cells::{CellKey, is_grave, reserved, system, tables::CELL};
use golemdb_index::tables::INDEX;
use golemdb_storage::{MemoryStore, Store, scan_prefix};
use proptest::prelude::*;

const BUDGET: Budget = Budget::Limited(u64::MAX);
const KEYS: u8 = 9;
const NAMES: [&str; 5] = ["a", "b", "c", "d", "e"];

fn config(window: Option<u64>) -> OpenConfig {
    let config = OpenConfig::new(Genesis::new(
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
    ));
    match window {
        Some(window) => config.with_pruning(PruningConfig::new(window).with_roll_age(window)),
        None => config,
    }
}

fn key(i: u8) -> RecordKey {
    let mut key = [i; 32];
    key[0] = [0x10, 0xFE, 0xFF][usize::from(i % 3)];
    RecordKey(key)
}

/// A record's cells by name: live, and deleted with their deletion's commit.
#[derive(Default)]
struct Record {
    live: BTreeSet<Vec<u8>>,
    graves: BTreeMap<Vec<u8>, u64>,
}

impl Record {
    fn put(&mut self, name: &[u8]) {
        self.graves.remove(name);
        self.live.insert(name.to_vec());
    }

    fn delete(&mut self, name: &[u8], commit: u64) {
        assert!(self.live.remove(name));
        self.graves.insert(name.to_vec(), commit);
    }
}

/// Each record's live names, then the names of its graves, in `Cell` order.
type Stored = BTreeMap<u64, (Vec<Vec<u8>>, Vec<Vec<u8>>)>;

fn stored(store: &MemoryStore) -> Stored {
    let tx = store.begin_read().unwrap();
    let mut records = Stored::new();
    for row in scan_prefix(&tx, CELL, vec![]).unwrap() {
        let key = row.unwrap().0;
        let grave = is_grave(&key);
        let live = match grave {
            true => key[1..].to_vec(),
            false => key,
        };
        let key = CellKey::decode(&live).unwrap();
        let (live, graves) = records.entry(key.record_id()).or_default();
        let name = key.name().as_bytes().to_vec();
        match grave {
            true => graves.push(name),
            false => {
                assert!(graves.is_empty(), "live row after a grave");
                live.push(name)
            }
        }
    }
    records
}

/// No container grave of a deletion below `floor` is left in `Index`.
fn assert_no_graves_below(store: &MemoryStore, floor: u64) {
    let tx = store.begin_read().unwrap();
    for row in scan_prefix(&tx, INDEX, vec![]).unwrap() {
        let (key, row) = row.unwrap();
        if golemdb_index::is_grave(&key) {
            assert!(golemdb_index::row::grave_node(&row).unwrap().commit >= floor);
        }
    }
}

/// One touch of a record in a commit: which key, then dice for whether a
/// bound record is deleted (one in five), which names a create or patch
/// writes, and which of the written names a patch removes instead.
type Touch = (u8, u8, u8, u8);

/// The phases of the workload: each window, for so many commits.
const PHASES: [(Option<u64>, usize); 4] = [(None, 50), (Some(4), 50), (None, 20), (Some(2), 40)];

fn touches() -> impl Strategy<Value = Vec<Vec<Touch>>> {
    let touch = (0..KEYS, 0u8..5, any::<u8>(), any::<u8>());
    let commits: usize = PHASES.iter().map(|(_, commits)| commits).sum();
    prop::collection::vec(prop::collection::vec(touch, 1..=4), commits)
}

/// The names of `NAMES` whose bit is set in `mask`.
fn chosen(mask: u8) -> impl Iterator<Item = &'static str> {
    NAMES
        .into_iter()
        .enumerate()
        .filter(move |(i, _)| mask >> i & 1 == 1)
        .map(|(_, name)| name)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]
    #[test]
    fn graves_follow_live_rows_and_hold_exactly_the_deleted_cells(commits in touches()) {
        graves_follow_live_rows(commits);
    }
}

fn graves_follow_live_rows(commits: Vec<Vec<Touch>>) {
    let store = MemoryStore::new();
    let mut commits = commits.into_iter();
    let mut records: BTreeMap<u64, Record> = BTreeMap::new();
    let mut bound: BTreeMap<u8, u64> = BTreeMap::new();
    let mut next_id = system::FIRST_USER_RECORD_ID;
    let mut expected_floor = 0;
    let (mut deletes, mut removes, mut readds, mut pruned) = (0, 0, 0, 0);
    for (window, count) in PHASES {
        let db = Database::from_store(store.clone(), &config(window)).unwrap();
        // Genesis binds the system records.
        let bindings = records.entry(system::RECORD_KEYS.id).or_default();
        if bindings.live.is_empty() {
            bindings
                .live
                .extend(stored(&store)[&system::RECORD_KEYS.id].0.clone());
        }
        for touches in commits.by_ref().take(count) {
            let commit = db.head().unwrap().get() + 1;
            let branch = db.begin().unwrap();
            let mut touched = BTreeSet::new();
            for (i, delete, writes, removals) in touches {
                if !touched.insert(i) {
                    continue;
                }
                let binding = key(i).0.to_vec();
                match bound.get(&i).copied() {
                    None => {
                        let mut op = RecordOp::create(key(i), BUDGET);
                        let mut record = Record::default();
                        for name in chosen(writes) {
                            op = op.field(name, CellValue::from_u64(commit));
                            record.put(name.as_bytes());
                        }
                        db.create(branch, op).into_result().unwrap();
                        for name in [reserved::KEY, reserved::META, reserved::IS_LIVE] {
                            record.put(name.as_bytes());
                        }
                        records.insert(next_id, record);
                        records
                            .entry(system::RECORD_KEYS.id)
                            .or_default()
                            .put(&binding);
                        bound.insert(i, next_id);
                        next_id += 1;
                    }
                    Some(id) if delete == 0 => {
                        db.delete(branch, RecordOp::delete(key(i), BUDGET))
                            .into_result()
                            .unwrap();
                        let record = records.get_mut(&id).unwrap();
                        for name in record.live.clone() {
                            record.delete(&name, commit);
                        }
                        records
                            .get_mut(&system::RECORD_KEYS.id)
                            .unwrap()
                            .delete(&binding, commit);
                        bound.remove(&i);
                        deletes += 1;
                    }
                    Some(id) => {
                        let mut op = RecordOp::patch(key(i), BUDGET);
                        let record = records.get_mut(&id).unwrap();
                        for name in chosen(writes) {
                            let name_bytes = name.as_bytes();
                            if record.live.contains(name_bytes)
                                && chosen(removals).any(|n| n == name)
                            {
                                op = op.remove(name);
                                record.delete(name_bytes, commit);
                                removes += 1;
                            } else {
                                readds += usize::from(record.graves.contains_key(name_bytes));
                                op = op.field(name, CellValue::from_u64(commit));
                                record.put(name_bytes);
                            }
                        }
                        db.patch(branch, op).into_result().unwrap();
                    }
                }
            }
            db.commit(branch).unwrap();
            assert_eq!(db.head().unwrap().get(), commit);
            let floor =
                golemdb_pruning::Pruner::history_floor(&store.begin_read().unwrap()).unwrap();
            if let Some(window) = window {
                expected_floor = expected_floor.max(commit.saturating_sub(window));
            }
            assert_eq!(floor, expected_floor, "floor @{commit}");
            assert_no_graves_below(&store, floor);
            for record in records.values_mut() {
                let before = record.graves.len();
                record.graves.retain(|_, deleted| *deleted >= floor);
                pruned += before - record.graves.len();
            }
            let stored = stored(&store);
            for (id, (live, graves)) in &stored {
                match records.get(id) {
                    Some(record) => {
                        let want_live: Vec<_> = record.live.iter().cloned().collect();
                        let want_graves: Vec<_> = record.graves.keys().cloned().collect();
                        assert_eq!(live, &want_live, "live rows of {id} @{commit}");
                        assert_eq!(graves, &want_graves, "graves of {id} @{commit}");
                    }
                    None => assert!(graves.is_empty(), "graves of {id} @{commit}"),
                }
            }
            for (id, record) in &records {
                if !stored.contains_key(id) {
                    assert!(
                        record.live.is_empty() && record.graves.is_empty(),
                        "{id} @{commit}"
                    );
                }
            }
        }
    }
    assert!(deletes > 10 && removes > 30 && readds > 10 && pruned > 30);
}
