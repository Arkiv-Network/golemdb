//! A store built through the engine, for the tools' tests.

// Each test file uses only some of these.
#![allow(dead_code)]

use golemdb_api::{
    CellLimits, Database, Genesis, HashAlgorithm, OpenConfig, PricingConfig, RecordLimits,
};
use golemdb_branch::Branches;
use golemdb_cells::{CellKey, CellNameRef, CellType, CellValue, CellValueRef};
use golemdb_immutable_data::ImmutableDataConfig;
use golemdb_merkle::Keccak256Hasher;
use golemdb_pruning::PruningConfig;
use golemdb_storage::{Store, Table};

pub const SUPERBLOCK: Table = Table("Superblock");
pub const ROUNDS: u64 = 80;

pub fn genesis_config(min_retention: u64, immutable: Option<ImmutableDataConfig>) -> Genesis {
    Genesis::new(
        HashAlgorithm::Keccak256,
        CellLimits {
            max_cell_name_len: 32,
            max_str_len: 16,
            max_bytes_len: 16,
        },
        RecordLimits {
            max_cells: 100,
            max_indexed_cells: 100,
        },
        min_retention,
        immutable,
        PricingConfig::zero(),
    )
}

pub fn genesis<S: Store + Clone + Send + Sync + 'static>(db: &S) {
    Database::from_store(db.clone(), &OpenConfig::new(genesis_config(0, None))).unwrap();
}

/// The record IDs [`history`] writes a `tag` to.
pub fn tags() -> impl Iterator<Item = CellKey> {
    let tag = CellNameRef::parse_user(b"tag", 64).unwrap();
    (0..24).map(move |record| CellKey::new((record % 3) << 16 | (64 + record), tag))
}

/// `ROUNDS` commits of random tag puts and deletes, each with the pruning
/// `phase` gives its round.
pub fn history<S: Store + Clone + Send + Sync + 'static>(
    db: &S,
    seed: u64,
    phase: impl Fn(u64) -> Option<u64>,
) {
    genesis(db);
    let mut state = seed;
    let mut random = move |bound: u64| {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) % bound
    };
    for round in 0..ROUNDS {
        let pruning = phase(round).map(PruningConfig::new);
        let branches = Branches::new(db.clone(), Keccak256Hasher, None, pruning).unwrap();
        let branch = branches.begin().unwrap();
        let ops: Vec<_> = (0..1 + random(12))
            .map(|_| (random(24), random(6)))
            .collect();
        branches
            .write(branch, |cells| {
                for (record, choice) in ops {
                    let key = tags().nth(record as usize).unwrap();
                    match choice {
                        0 => cells.delete(key),
                        _ => {
                            let text = format!("t{choice}");
                            let value = CellValueRef::new(CellType::Str, text.as_bytes(), true);
                            cells.put(key, CellValue::from(value.unwrap()))
                        }
                    }
                }
                Ok::<_, ()>(())
            })
            .unwrap();
        branches.commit(branch).unwrap();
    }
}
