//! A store built through the engine's branch layer, for the tools' tests.

use golemdb_api::{FORMAT, ROARING};
use golemdb_branch::{Branches, Roots, init_head};
use golemdb_cells::{CellKey, CellNameRef, CellType, CellValue, CellValueRef};
use golemdb_merkle::{HashAlgorithm, Keccak256Hasher, RootRef};
use golemdb_pruning::{Pruner, PruningConfig};
use golemdb_storage::{Store, Table, WriteTransaction};

pub const SUPERBLOCK: Table = Table("Superblock");
pub const ROUNDS: u64 = 80;

pub fn genesis(db: &impl Store) {
    let mut tx = db.begin_write().unwrap();
    tx.put(SUPERBLOCK, b"format", &FORMAT.to_be_bytes())
        .unwrap();
    tx.put(SUPERBLOCK, b"roaring", &ROARING.to_be_bytes())
        .unwrap();
    tx.put(
        SUPERBLOCK,
        b"hash_fn",
        &HashAlgorithm::Keccak256.id().to_be_bytes(),
    )
    .unwrap();
    let empty = Roots {
        state: RootRef::Empty,
        index: RootRef::Empty,
    };
    init_head(&mut tx, &empty, &Keccak256Hasher).unwrap();
    Pruner::initialize(&mut tx).unwrap();
    tx.commit().unwrap();
}

/// `ROUNDS` commits of random tag puts and deletes, each with the pruning
/// `phase` gives its round.
pub fn history<S: Store + Clone>(db: &S, seed: u64, phase: impl Fn(u64) -> Option<u64>) {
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
                    let id = (record % 3) << 16 | (64 + record);
                    let key = CellKey::new(id, CellNameRef::parse_user(b"tag", 64).unwrap());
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
