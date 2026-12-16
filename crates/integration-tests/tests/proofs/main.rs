//! Every statement the design promises a proof for, proven by the prototype
//! in `proof.rs` at every retained root of random workloads with a small
//! pruning window, in memory and in MDBX, and every tampered proof refused.

mod proof;

use std::collections::{BTreeMap, BTreeSet};

use golemdb_api::*;
use golemdb_branch::{Branches, read_head_state, read_roots};
use golemdb_cells::{CellKey, CellKind, CellNameRef, CellReader, reserved, system};
use golemdb_index::{BitmapContainer, ContainerId, IndexTerm};
use golemdb_merkle::{HashProvider, Keccak256Hasher};
use golemdb_storage::{MemoryStore, Store};
use golemdb_storage_mdbx::MdbxStore;
use proof::*;

const BUDGET: Budget = Budget::Limited(u64::MAX);
const WINDOW: u64 = 6;
const COMMITS: u64 = 120;
/// Commits between checks of every retained root; the last commit is checked.
const CHECK_EVERY: u64 = 5;
/// About this many terms are proven at each root, and one proof in
/// `TAMPER_ONE_IN` is tampered with.
const TERMS: usize = 60;
const TAMPER_ONE_IN: u64 = 3;
const MAX_CELLS: u64 = 16;
const KEYS: u8 = 48;
const NAMES: [&str; 8] = ["a", "b", "color", "n", "price", "tag", "note", "w"];
const COLORS: [&str; 3] = ["red", "blue", "green"];
const MISSING: [&[u8]; 2] = [b"zz", b"never"];

fn config() -> OpenConfig {
    OpenConfig::new(Genesis::new(
        HashAlgorithm::Keccak256,
        CellLimits {
            max_cell_name_len: 32,
            max_str_len: 64,
            max_bytes_len: 128,
        },
        RecordLimits {
            max_cells: MAX_CELLS,
            max_indexed_cells: MAX_CELLS,
        },
        0,
        None,
        PricingConfig::zero(),
    ))
    .with_pruning(PruningConfig::new(WINDOW).with_roll_age(WINDOW))
}

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.next(items.len() as u64) as usize]
    }
}

/// A random value: an attribute (indexed) or a field.
fn value(rng: &mut Rng) -> CellValue {
    let attribute = |v: CellValue| v.with_kind(CellKind::Attribute).unwrap();
    match rng.next(4) {
        0 => attribute(CellValue::from_str(rng.pick(&COLORS))),
        1 => attribute(CellValue::from_u64(rng.next(4))),
        2 => CellValue::from_str(&format!("f{}", rng.next(1000))),
        _ => CellValue::from_bytes(&[rng.next(256) as u8; 5]),
    }
}

/// Three names whose cell paths in `record` share their first three digest
/// nibbles, so the record's subtrie nests branches.
fn colliding(record: u64) -> Vec<String> {
    let mut buckets: BTreeMap<u16, Vec<String>> = BTreeMap::new();
    for i in 0.. {
        let name = format!("x{i}");
        let digest = Keccak256Hasher.hash_parts(&[&record.to_be_bytes(), name.as_bytes()]);
        let bucket = buckets
            .entry(u16::from_be_bytes([digest[0], digest[1]]) >> 4)
            .or_default();
        bucket.push(name);
        if bucket.len() == 3 {
            return bucket.clone();
        }
    }
    unreachable!()
}

/// The user cells each record holds at a commit, and each key's record.
#[derive(Clone, Default)]
struct State {
    records: BTreeMap<u64, BTreeMap<Vec<u8>, CellValue>>,
    bindings: BTreeMap<[u8; 32], u64>,
}

impl State {
    /// Each term's record IDs.
    fn postings(&self) -> BTreeMap<IndexTerm, BTreeSet<u64>> {
        let mut postings: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
        for (record, cells) in &self.records {
            for (name, value) in cells {
                let name = std::str::from_utf8(name).unwrap();
                if let Some(term) = IndexTerm::from_cell(name, value.as_view()).unwrap() {
                    postings.entry(term).or_default().insert(*record);
                }
            }
        }
        postings
    }
}

/// Everything statements are made about, and the state at each commit.
#[derive(Default)]
struct Model {
    states: Vec<State>,
    /// Records carry `#key` and `#meta`, and keys bind them.
    api: bool,
    names: BTreeMap<u64, BTreeSet<Vec<u8>>>,
    /// Records never written, beside those `missing_records` adds.
    missing: Vec<u64>,
    owners: BTreeMap<u64, [u8; 32]>,
    keys: BTreeSet<[u8; 32]>,
    terms: BTreeSet<IndexTerm>,
    containers: Vec<ContainerId>,
}

impl Model {
    fn record(&mut self, state: State) {
        for (record, cells) in &state.records {
            self.names
                .entry(*record)
                .or_default()
                .extend(cells.keys().cloned());
        }
        self.terms.extend(state.postings().into_keys());
        self.states.push(state);
    }

    /// Records never allocated, to prove absent.
    fn missing_records(&self) -> Vec<u64> {
        let last = *self.names.keys().last().unwrap_or(&64);
        let mut missing = vec![last + 1, last + 17, 0x1234_5678, 70_000];
        missing.extend(&self.missing);
        missing
    }
}

/// Which end each proven statement took.
#[derive(Debug, Default)]
struct Counts {
    /// Value, empty slot, divergence, other leaf.
    cells: [u64; 4],
    /// Cells, empty slot, divergence, other leaf.
    records: [u64; 4],
    containers: [u64; 4],
    bindings: [u64; 2],
    roots: u64,
    tampered: u64,
    /// The oldest retained root at the last check.
    oldest: u64,
}

fn shape<const N: usize>(end: &End<N>) -> usize {
    match end {
        End::Leaf(_) => 0,
        End::Empty => 1,
        End::Diverges => 2,
        End::Other(..) => 3,
    }
}

fn flip(bytes: &mut [u8], at: u64) {
    let len = bytes.len() as u64;
    bytes[(at % len) as usize] ^= 1 << (at % 8);
}

/// Copies of `proof` with one byte flipped: in a child hash, in a prefix,
/// in the leaf's value, in another leaf's path or value.
fn tampered<const N: usize>(proof: &Proof<N>, rng: &mut Rng) -> Vec<Proof<N>> {
    let mut out = Vec::new();
    if !proof.steps.is_empty() {
        let mut p = proof.clone();
        let step = rng.next(p.steps.len() as u64) as usize;
        let hash = rng.next(p.steps[step].hashes.len() as u64) as usize;
        flip(&mut p.steps[step].hashes[hash], rng.next(256));
        out.push(p);
        let mut p = proof.clone();
        if let Some(i) = p.steps.iter().position(|s| !s.prefix.is_empty()) {
            p.steps[i].prefix[0] ^= 1;
            out.push(p);
        }
    }
    match &proof.end {
        End::Leaf(value) => {
            let mut value = value.clone();
            flip(&mut value, rng.next(1 << 16));
            out.push(Proof {
                steps: proof.steps.clone(),
                end: End::Leaf(value),
            });
        }
        End::Other(path, value) => {
            let (mut path, mut tail) = (*path, value.clone());
            flip(&mut tail, rng.next(1 << 16));
            out.push(Proof {
                steps: proof.steps.clone(),
                end: End::Other(path, tail),
            });
            flip(&mut path[8..], rng.next(1 << 16));
            out.push(Proof {
                steps: proof.steps.clone(),
                end: End::Other(path, value.clone()),
            });
        }
        End::Empty | End::Diverges => {}
    }
    out
}

/// Copies of a record proof with one byte flipped, a cell dropped or one
/// added.
fn tampered_record(proof: &RecordProof, rng: &mut Rng) -> Vec<RecordProof> {
    let point = Proof {
        steps: proof.steps.clone(),
        end: match &proof.end {
            RecordEnd::Absent(end) => end.clone(),
            RecordEnd::Cells(_) => End::Empty,
        },
    };
    let mut out: Vec<_> = tampered(&point, rng)
        .into_iter()
        .map(|p| RecordProof {
            steps: p.steps,
            end: match &proof.end {
                RecordEnd::Absent(_) => RecordEnd::Absent(p.end),
                cells => cells.clone(),
            },
        })
        .collect();
    if let RecordEnd::Cells(cells) = &proof.end {
        let with = |cells: Vec<_>| RecordProof {
            steps: proof.steps.clone(),
            end: RecordEnd::Cells(cells),
        };
        let i = rng.next(cells.len() as u64) as usize;
        let mut value = cells.clone();
        flip(&mut value[i].1, rng.next(1 << 16));
        out.push(with(value));
        let mut name = cells.clone();
        flip(&mut name[i].0, rng.next(1 << 16));
        out.push(with(name));
        let mut fewer = cells.clone();
        fewer.remove(i);
        out.push(with(fewer));
        let mut more = cells.clone();
        more.push((
            b"zz".to_vec(),
            CellValue::from_u64(1).encoded_bytes().to_vec(),
        ));
        out.push(with(more));
    }
    out
}

/// Prove every statement about `model` at commit `at` against the head's
/// global root, check what each shows against the model, and check that no
/// tampered proof verifies.
fn check_at(store: &impl Store, model: &Model, at: u64, counts: &mut Counts, rng: &mut Rng) {
    let hasher = Keccak256Hasher;
    let h = &hasher;
    let tx = store.begin_read().unwrap();
    let head = read_head_state(&tx).unwrap();
    let global = global_root(h, &head.state_root, &head.index_root);
    let prover = Prover::new(&tx, h, at).unwrap();
    let anchor = prover.anchor(head.commit_id.get()).unwrap();
    let (state_root, index_root) =
        verify_anchor(h, global, head.commit_id.get(), at, &anchor).expect("anchor");
    let roots = read_roots(&tx, golemdb_branch::CommitId::new(at))
        .unwrap()
        .unwrap();
    assert_eq!(
        (state_root, index_root),
        (roots.state.hash(h), roots.index.hash(h))
    );
    if let Some(proof) = &anchor.roots {
        counts.roots += 1;
        for bad in tampered(proof, rng) {
            assert!(verify_roots(h, anchor.state, at, &bad).is_none());
            counts.tampered += 1;
        }
    }
    let state = &model.states[at as usize];
    // The reserved cells a record has, with the value expected, if checked.
    let reserved_cells = |record: &u64| -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        let live = state.records.contains_key(record);
        if !model.api || !live {
            return BTreeMap::new();
        }
        let key = CellValue::from_bytes32(model.owners[record]);
        let live = CellValue::live();
        [
            (
                reserved::KEY.as_bytes().to_vec(),
                Some(key.encoded_bytes().to_vec()),
            ),
            (reserved::META.as_bytes().to_vec(), None),
            (
                reserved::IS_LIVE.as_bytes().to_vec(),
                Some(live.encoded_bytes().to_vec()),
            ),
        ]
        .into()
    };

    let mut records: Vec<u64> = model.names.keys().copied().collect();
    records.extend(model.missing_records());
    for record in &records {
        let cells = state.records.get(record);
        let mut names: BTreeSet<Vec<u8>> = model.names.get(record).cloned().unwrap_or_default();
        names.extend(MISSING.iter().map(|n| n.to_vec()));
        if model.api {
            names.extend(
                [reserved::KEY, reserved::META, reserved::IS_LIVE].map(|n| n.as_bytes().to_vec()),
            );
        }
        let fixed = reserved_cells(record);
        for name in &names {
            let proof = prover
                .cell(&CellKey::new(*record, CellNameRef::raw(name)))
                .unwrap();
            let shown = verify_cell(h, state_root, *record, name, &proof).expect("cell proof");
            match fixed.get(name) {
                Some(Some(want)) => assert_eq!(shown.as_ref(), Some(want)),
                Some(None) => assert!(shown.is_some()),
                None if name.starts_with(b"#") => assert_eq!(shown, None),
                None => {
                    let want = cells
                        .and_then(|c| c.get(name))
                        .map(|v| v.encoded_bytes().to_vec());
                    assert_eq!(shown, want, "cell {record} {name:?} at {at}");
                }
            }
            counts.cells[shape(&proof.end)] += 1;
            if let End::Leaf(_) = proof.end {
                assert_eq!(verify_cell(h, state_root, *record, b"zz", &proof), None);
            }
            for bad in tamper(&proof, rng) {
                assert_eq!(verify_cell(h, state_root, *record, name, &bad), None);
                counts.tampered += 1;
            }
        }

        let proof = prover.record(*record).unwrap();
        let shown = verify_record(h, state_root, *record, &proof).expect("record proof");
        let (fixed_cells, mut user): (Vec<_>, Vec<_>) = shown
            .into_iter()
            .partition(|(name, _)| model.api && name.starts_with(b"#"));
        let want: Vec<_> = (cells.into_iter().flatten())
            .map(|(name, value)| (name.clone(), value.encoded_bytes().to_vec()))
            .collect();
        user.sort();
        assert_eq!(user, want, "record {record} at {at}");
        let mut fixed_names: Vec<_> = fixed_cells.into_iter().map(|(name, _)| name).collect();
        fixed_names.sort();
        assert_eq!(fixed_names, fixed.into_keys().collect::<Vec<_>>());
        counts.records[match &proof.end {
            RecordEnd::Cells(_) => 0,
            RecordEnd::Absent(end) => shape(end),
        }] += 1;
        let bad = match rng.next(TAMPER_ONE_IN) {
            0 => tampered_record(&proof, rng),
            _ => Vec::new(),
        };
        for bad in bad {
            assert_eq!(verify_record(h, state_root, *record, &bad), None);
            counts.tampered += 1;
        }
    }

    for key in &model.keys {
        let proof = prover.cell(&binding_key(key)).unwrap();
        let shown =
            verify_cell(h, state_root, system::RECORD_KEYS.id, key, &proof).expect("binding");
        let want = state
            .bindings
            .get(key)
            .map(|id| CellValue::from_u64(*id).encoded_bytes().to_vec());
        assert_eq!(shown, want, "binding at {at}");
        counts.bindings[usize::from(shown.is_none())] += 1;
        for bad in tamper(&proof, rng) {
            assert_eq!(
                verify_cell(h, state_root, system::RECORD_KEYS.id, key, &bad),
                None
            );
            counts.tampered += 1;
        }
    }

    let postings = state.postings();
    let one_in = model.terms.len().div_ceil(TERMS).max(1) as u64;
    let terms: Vec<_> = model
        .terms
        .iter()
        .filter(|_| rng.next(one_in) == 0)
        .collect();
    for term in terms {
        for id in &model.containers {
            let proof = prover.container(term, *id).unwrap();
            let shown = verify_container(h, index_root, term, *id, &proof).expect("container");
            let offsets: Vec<u16> = (postings.get(term).into_iter().flatten())
                .map(|record| ContainerId::split(*record))
                .filter(|(container, _)| container == id)
                .map(|(_, offset)| offset)
                .collect();
            let want = (!offsets.is_empty())
                .then(|| BitmapContainer::from_values(*id, offsets).encode().unwrap());
            assert_eq!(shown, want, "container {term:?} {id:?} at {at}");
            counts.containers[shape(&proof.end)] += 1;
            for bad in tamper(&proof, rng) {
                assert_eq!(verify_container(h, index_root, term, *id, &bad), None);
                counts.tampered += 1;
            }
        }
    }
}

/// Tampered copies of one proof in [`TAMPER_ONE_IN`].
fn tamper<const N: usize>(proof: &Proof<N>, rng: &mut Rng) -> Vec<Proof<N>> {
    match rng.next(TAMPER_ONE_IN) {
        0 => tampered(proof, rng),
        _ => Vec::new(),
    }
}

/// Check every retained root, the oldest included.
fn check(store: &impl Store, model: &Model, counts: &mut Counts, rng: &mut Rng) {
    let tx = store.begin_read().unwrap();
    let head = read_head_state(&tx).unwrap().commit_id.get();
    let oldest = golemdb_pruning::Pruner::history_floor(&tx).unwrap();
    drop(tx);
    assert!(oldest + 2 * WINDOW >= head, "oldest {oldest} head {head}");
    counts.oldest = oldest;
    for at in oldest..=head {
        check_at(store, model, at, counts, rng);
    }
}

/// Random record writes through the API: creates (at `#maxRecordCells`,
/// single-cell, with names colliding on digest nibbles), patches setting,
/// adding and removing cells, record deletes and re-creates.
fn run_api<S: Store + Clone + Send + Sync + 'static>(store: S) -> Counts {
    let api = Database::from_store(store.clone(), &config()).unwrap();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let keys: Vec<[u8; 32]> = (0..KEYS).map(|i| [i + 1; 32]).collect();
    let mut model = Model {
        api: true,
        keys: keys.iter().copied().chain([[0xee; 32]]).collect(),
        containers: vec![ContainerId::new(0).unwrap(), ContainerId::new(1).unwrap()],
        ..Model::default()
    };
    let mut state = State::default();
    assert_eq!(api.head().unwrap().get(), 0);
    model.record(state.clone());
    let mut counts = Counts::default();
    for commit in 1..=COMMITS {
        let branch = api.begin().unwrap();
        let mut next = {
            let tx = store.begin_read().unwrap();
            let alloc = CellKey::new(system::ALLOC.id, reserved::NEXT_RECORD_ID);
            CellReader::new(&tx)
                .get(&alloc)
                .unwrap()
                .unwrap()
                .as_u64()
                .unwrap()
        };
        let mut touched = BTreeSet::new();
        for _ in 0..1 + rng.next(6) {
            let key = *rng.pick(&keys);
            if !touched.insert(key) {
                continue;
            }
            match state.bindings.get(&key).copied() {
                None => {
                    let record = next;
                    next += 1;
                    let count = match rng.next(3) {
                        0 => MAX_CELLS as usize,
                        1 => 1,
                        _ => 2 + rng.next(8) as usize,
                    };
                    let mut names: Vec<String> = colliding(record);
                    names.extend(NAMES.iter().map(|n| n.to_string()));
                    names.extend((0..).map(|i| format!("m{i}")).take(MAX_CELLS as usize));
                    let mut cells = BTreeMap::new();
                    let mut op = RecordOp::create(RecordKey(key), BUDGET);
                    for name in names.iter().skip(if count < 4 { 3 } else { 0 }).take(count) {
                        let value = value(&mut rng);
                        op = match value.kind() {
                            CellKind::Attribute => op.attribute(name, value.clone()),
                            _ => op.field(name, value.clone()),
                        };
                        cells.insert(name.as_bytes().to_vec(), value);
                    }
                    api.create(branch, op).into_result().unwrap();
                    state.records.insert(record, cells);
                    state.bindings.insert(key, record);
                    model.owners.insert(record, key);
                }
                Some(record) if rng.next(4) == 0 => {
                    api.delete(branch, RecordOp::delete(RecordKey(key), BUDGET))
                        .into_result()
                        .unwrap();
                    state.records.remove(&record);
                    state.bindings.remove(&key);
                }
                Some(record) => {
                    let cells = state.records.get_mut(&record).unwrap();
                    let mut op = RecordOp::patch(RecordKey(key), BUDGET);
                    let mut used = BTreeSet::new();
                    for _ in 0..1 + rng.next(4) {
                        let present: Vec<_> = cells.keys().cloned().collect();
                        let fresh = format!("{}{}", rng.pick(&NAMES), rng.next(3));
                        let name = match rng.next(3) {
                            0 if cells.len() > 1 => {
                                let name = rng.pick(&present).clone();
                                if used.insert(name.clone()) {
                                    op = op.remove(std::str::from_utf8(&name).unwrap());
                                    cells.remove(&name);
                                }
                                continue;
                            }
                            1 => rng.pick(&present).clone(),
                            _ if cells.len() < MAX_CELLS as usize => fresh.into_bytes(),
                            _ => rng.pick(&present).clone(),
                        };
                        if !used.insert(name.clone()) {
                            continue;
                        }
                        let value = value(&mut rng);
                        let text = std::str::from_utf8(&name).unwrap();
                        op = match value.kind() {
                            CellKind::Attribute => op.attribute(text, value.clone()),
                            _ => op.field(text, value.clone()),
                        };
                        cells.insert(name, value);
                    }
                    if !used.is_empty() {
                        api.patch(branch, op).into_result().unwrap();
                    }
                }
            }
        }
        assert_eq!(api.commit(branch).unwrap().get(), commit);
        model.record(state.clone());
        {
            let tx = store.begin_read().unwrap();
            for (key, record) in &state.bindings {
                let bound = CellReader::new(&tx)
                    .get(&binding_key(key))
                    .unwrap()
                    .unwrap();
                assert_eq!(bound.as_u64(), Some(*record), "record ID allocation");
            }
        }
        if commit % CHECK_EVERY == 0 || commit == COMMITS {
            check(&store, &model, &mut counts, &mut rng);
        }
    }
    counts
}

/// Random raw cell writes through the branch layer into records spread over
/// four containers: terms with several containers, containers emptied and
/// refilled, records of one cell and records emptied.
fn run_raw<S: Store + Clone + Send + Sync + 'static>(store: S) -> Counts {
    drop(Database::from_store(store.clone(), &config()).unwrap());
    let branches = Branches::new(
        store.clone(),
        Keccak256Hasher,
        None,
        Some(PruningConfig::new(WINDOW).with_roll_age(WINDOW)),
    )
    .unwrap();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let records: Vec<u64> = (0..4u64)
        .flat_map(|c| (0..8).map(move |k| 64 + (c << 16) + 3 * k))
        .collect();
    // The only record of its container, with one cell: a leaf where the
    // descent of an absent record of that container ends.
    let lonely = 64 + (4 << 16);
    let mut model = Model {
        containers: (0..5).map(|c| ContainerId::new(c).unwrap()).collect(),
        missing: vec![lonely + 1],
        ..Model::default()
    };
    let names: BTreeMap<u64, Vec<String>> = (records.iter())
        .map(|r| {
            let mut names = colliding(*r);
            names.extend(NAMES[..5].iter().map(|n| n.to_string()));
            (*r, names)
        })
        .collect();
    let mut state = State::default();
    model.record(state.clone());
    let mut counts = Counts::default();
    for commit in 1..=COMMITS {
        let branch = branches.begin().unwrap();
        let mut writes = Vec::new();
        if commit == 1 {
            let red = CellValue::from_str("red")
                .with_kind(CellKind::Attribute)
                .unwrap();
            writes.push((
                CellKey::new(lonely, CellNameRef::raw(b"a")),
                Some(red.clone()),
            ));
            state.records.insert(lonely, [(b"a".to_vec(), red)].into());
        }
        for _ in 0..1 + rng.next(6) {
            let record = *rng.pick(&records);
            let cells = state.records.entry(record).or_default();
            if rng.next(6) == 0 {
                writes.extend(
                    cells
                        .keys()
                        .map(|name| (CellKey::new(record, CellNameRef::raw(name)), None)),
                );
                cells.clear();
            } else {
                let name = rng.pick(&names[&record]).as_bytes().to_vec();
                let value = (rng.next(3) != 0).then(|| value(&mut rng));
                writes.push((CellKey::new(record, CellNameRef::raw(&name)), value.clone()));
                match value {
                    Some(value) => cells.insert(name, value),
                    None => cells.remove(&name),
                };
            }
            if cells.is_empty() {
                state.records.remove(&record);
            }
        }
        branches
            .write(branch, |w| {
                for (key, value) in writes {
                    match value {
                        Some(value) => w.put(key, value),
                        None => w.delete(key),
                    }
                }
                Ok::<_, std::convert::Infallible>(())
            })
            .unwrap();
        assert_eq!(branches.commit(branch).unwrap().get(), commit);
        model.record(state.clone());
        if commit % CHECK_EVERY == 0 || commit == COMMITS {
            check(&store, &model, &mut counts, &mut rng);
        }
    }
    counts
}

fn mdbx() -> (tempfile::TempDir, MdbxStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = MdbxStore::open(dir.path()).unwrap();
    (dir, store)
}

/// Every witness shape appears among the proofs checked.
fn covers(counts: &Counts, raw: bool) {
    eprintln!("{counts:?}");
    assert!(counts.cells.iter().all(|n| *n > 0));
    assert!(counts.containers[0] > 0 && counts.containers[1] + counts.containers[2] > 0);
    assert!(counts.containers[3] > 0);
    assert!(counts.records[0] > 0 && counts.records[1] + counts.records[2] > 0);
    if raw {
        assert!(counts.records[3] > 0);
    } else {
        assert!(counts.bindings.iter().all(|n| *n > 0));
    }
    assert!(counts.roots > 0 && counts.tampered > 0 && counts.oldest > 0);
}

#[test]
fn records_prove_at_every_retained_root_in_memory() {
    covers(&run_api(MemoryStore::new()), false);
}

#[test]
fn records_prove_at_every_retained_root_in_mdbx() {
    let (_dir, store) = mdbx();
    covers(&run_api(store), false);
}

#[test]
fn raw_cells_prove_at_every_retained_root_in_memory() {
    covers(&run_raw(MemoryStore::new()), true);
}

#[test]
fn raw_cells_prove_at_every_retained_root_in_mdbx() {
    let (_dir, store) = mdbx();
    covers(&run_raw(store), true);
}
