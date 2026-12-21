//! Proof prototype. The generator reads storage: it descends from a commit's
//! root along a key's path and emits what a verifier needs of each branch
//! (prefix, masks, child hashes), then the leaf's preimage at the commit or a
//! non-inclusion witness: an empty slot, a prefix divergence, or another leaf
//! with its preimage. The verifier holds a root hash only and recomputes every
//! leaf and branch hash bottom-up; it never reads storage.
#![allow(dead_code)]

use std::{cell::Cell, error::Error};

use golemdb_branch::{CommitId, read_roots};
use golemdb_cells::{
    CELL_BRANCH_DOMAIN, CELL_LEAF_DOMAIN, CELL_TRIE_PATH_BYTES, CellKey, CellNameRef, CellReader,
    CellValue, system,
};
use golemdb_index::{
    CONTAINER_LEAF_DOMAIN, ContainerId, INDEX_BRANCH_DOMAIN, INDEX_TRIE_PATH_BYTES, IndexKey,
    IndexReader, IndexTerm, TermRange, tables as index_tables,
};
use golemdb_merkle::{BranchNodeCompact, Hash, HashProvider, LeafRef, RootRef, Trie};
use golemdb_storage::{ReadCursor, ReadTransaction, Table};

pub type Res<T> = Result<T, Box<dyn Error>>;
pub const C: usize = CELL_TRIE_PATH_BYTES;
pub const I: usize = INDEX_TRIE_PATH_BYTES;
/// The global root's domain, design §8: `H(0x06 ‖ StateRoot ‖ IndexRoot)`.
pub const GLOBAL_DOMAIN: u8 = 0x06;
/// Nibbles of the record ID that starts a cell path.
const RECORD_NIBBLES: usize = 16;

/// The cell trie's branches a descent from `root` toward `path` loads.
fn cell_nodes<T: ReadTransaction, H: HashProvider>(
    tx: &T,
    hasher: &H,
    root: RootRef<C>,
    path: &[u8; C],
) -> Res<Vec<BranchNodeCompact<C>>> {
    let trie = Trie::new(golemdb_cells::tables::CELL_TRIE, CELL_BRANCH_DOMAIN, hasher);
    Ok(trie.descend(tx, root, path)?)
}

/// A branch on a proof's path, as its hash commits it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// One nibble per byte.
    pub prefix: Vec<u8>,
    pub state_mask: u16,
    pub tree_mask: u16,
    pub hashes: Vec<Hash>,
}

impl Step {
    fn of<const N: usize>(node: &BranchNodeCompact<N>) -> Self {
        Self {
            prefix: node.unpack_prefix(),
            state_mask: node.state_mask(),
            tree_mask: node.tree_mask(),
            hashes: node.child_hashes().to_vec(),
        }
    }
}

/// How a descent ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End<const N: usize> {
    /// The key's leaf, with its value: a tagged cell value or Roaring bytes.
    Leaf(Vec<u8>),
    /// The last step's slot for the key is empty; with no step, the trie is.
    Empty,
    /// The key leaves the last step's prefix.
    Diverges,
    /// Another leaf holds the slot (with no step, the whole trie), with its
    /// path and value.
    Other([u8; N], Vec<u8>),
}

/// A point statement's proof: the branches from the root, then the end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proof<const N: usize> {
    pub steps: Vec<Step>,
    pub end: End<N>,
}

/// How a record's descent ends: its subtrie's cells (name, tagged value), or
/// a witness that it has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordEnd {
    Cells(Vec<(Vec<u8>, Vec<u8>)>),
    Absent(End<C>),
}

/// A whole record's proof: the branches above its subtrie, then the end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordProof {
    pub steps: Vec<Step>,
    pub end: RecordEnd,
}

/// What a verifier of commit `at` needs beside a statement's proof: the
/// head's two roots, which its global root commits, and below the head the
/// `#roots` cell of `at` proven in the head's cell trie.
#[derive(Clone, Debug)]
pub struct Anchor {
    pub state: Hash,
    pub index: Hash,
    pub roots: Option<Proof<C>>,
}

pub fn cell_path(hasher: &impl HashProvider, record: u64, name: &[u8]) -> [u8; C] {
    let id = record.to_be_bytes();
    let mut path = [0; C];
    path[..id.len()].copy_from_slice(&id);
    path[id.len()..].copy_from_slice(&hasher.hash_parts(&[&id, name]));
    path
}

pub fn container_path(hasher: &impl HashProvider, term: &IndexTerm, id: ContainerId) -> [u8; I] {
    let mut path = [0; I];
    path[..32].copy_from_slice(&term.routing_path(hasher));
    path[32..].copy_from_slice(&id.to_bytes());
    path
}

pub fn roots_key(commit: u64) -> CellKey {
    CellKey::new(system::ROOTS.id, CellNameRef::raw(&commit.to_be_bytes()))
}

pub fn binding_key(key: &[u8; 32]) -> CellKey {
    CellKey::new(system::RECORD_KEYS.id, CellNameRef::raw(key))
}

fn nibbles(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().flat_map(|b| [b >> 4, b & 0x0f]).collect()
}

/// Storage side: proofs against the roots of commit `at`, read in `tx`.
pub struct Prover<'a, T: ReadTransaction, H: HashProvider> {
    tx: &'a T,
    hasher: &'a H,
    at: u64,
    state: RootRef<C>,
    index: RootRef<I>,
}

impl<'a, T: ReadTransaction, H: HashProvider> Prover<'a, T, H> {
    /// Locate the roots of `at` as the trees do, by its roots row in `Log`.
    pub fn new(tx: &'a T, hasher: &'a H, at: u64) -> Res<Self> {
        let roots = read_roots(tx, CommitId::new(at))?.ok_or("no roots row")?;
        Ok(Self {
            tx,
            hasher,
            at,
            state: roots.state,
            index: roots.index,
        })
    }

    /// The hashes of the two roots.
    pub fn roots(&self) -> (Hash, Hash) {
        (self.state.hash(self.hasher), self.index.hash(self.hasher))
    }

    /// Cell `key` at `at`: its value, or a witness of its absence.
    pub fn cell(&self, key: &CellKey) -> Res<Proof<C>> {
        let path = cell_path(self.hasher, key.record_id(), key.name().as_bytes());
        let nodes = cell_nodes(self.tx, self.hasher, self.state, &path)?;
        point(&nodes, self.state, &path, |leaf| {
            self.cell_value(leaf, (*leaf == path).then_some(key))
        })
    }

    /// Container `id` of `term` at `at`: its bytes, or a witness of absence.
    pub fn container(&self, term: &IndexTerm, id: ContainerId) -> Res<Proof<I>> {
        let path = container_path(self.hasher, term, id);
        let trie = Trie::new(index_tables::INDEX_TRIE, INDEX_BRANCH_DOMAIN, self.hasher);
        let nodes = trie.descend(self.tx, self.index, &path)?;
        point(&nodes, self.index, &path, |leaf| {
            self.container_bytes(leaf, term)
        })
    }

    /// Every cell of `record` at `at`, or a witness that it has none.
    pub fn record(&self, record: u64) -> Res<RecordProof> {
        let mut path = [0; C];
        path[..8].copy_from_slice(&record.to_be_bytes());
        let target = nibbles(&path[..8]);
        let nodes = cell_nodes(self.tx, self.hasher, self.state, &path)?;
        let (mut steps, mut depth, mut child) = (Vec::new(), 0, self.state);
        for node in &nodes {
            let prefix = node.unpack_prefix();
            let shared = (prefix.iter().zip(&target[depth..]))
                .take_while(|(a, b)| a == b)
                .count();
            if shared < prefix.len() && depth + shared < RECORD_NIBBLES {
                steps.push(Step::of(node));
                let end = RecordEnd::Absent(End::Diverges);
                return Ok(RecordProof { steps, end });
            }
            if depth + prefix.len() >= RECORD_NIBBLES {
                // The record's subtrie.
                break;
            }
            steps.push(Step::of(node));
            depth += prefix.len();
            child = node.child(target[depth]).unwrap_or(RootRef::Empty);
            depth += 1;
        }
        let end = match child {
            RootRef::Empty => RecordEnd::Absent(End::Empty),
            RootRef::Leaf(leaf) if leaf.path[..8] != path[..8] => {
                let value = self.cell_value(&leaf.path, None)?;
                RecordEnd::Absent(End::Other(leaf.path, value))
            }
            _ => {
                let cells = CellReader::at(self.tx, self.at).scan_record(record)?;
                let cells = cells
                    .map(|cell| {
                        cell.map(|(k, v)| {
                            (k.name().as_bytes().to_vec(), v.encoded_bytes().to_vec())
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                RecordEnd::Cells(cells)
            }
        };
        Ok(RecordProof { steps, end })
    }

    /// The anchor of a statement at this commit, read from the head `head`
    /// in the same transaction.
    pub fn anchor(&self, head: u64) -> Res<Anchor> {
        let head = Prover::new(self.tx, self.hasher, head)?;
        let (state, index) = head.roots();
        let roots = (head.at != self.at)
            .then(|| head.cell(&roots_key(self.at)))
            .transpose()?;
        Ok(Anchor {
            state,
            index,
            roots,
        })
    }

    /// The tagged value at cell path `path` at `at`. Unless `key` names it,
    /// the cell is found among its record's cells (D06 option C): the path
    /// starts with the record ID.
    fn cell_value(&self, path: &[u8; C], key: Option<&CellKey>) -> Res<Vec<u8>> {
        let reader = CellReader::at(self.tx, self.at);
        if let Some(key) = key {
            let value = reader.with_encoded_value(key, |value| value.map(<[u8]>::to_vec))?;
            return Ok(value.ok_or("a leaf without its cell")?);
        }
        let record = u64::from_be_bytes(path[..8].try_into()?);
        for cell in reader.scan_record(record)? {
            let (key, value) = cell?;
            if cell_path(self.hasher, record, key.name().as_bytes()) == *path {
                return Ok(value.encoded_bytes().to_vec());
            }
        }
        Err("no cell at a leaf's path".into())
    }

    /// The container bytes at trie path `path` at `at`. A container of
    /// `term` is read by its key; another term is not recoverable from its
    /// hash, so every term at `at` is scanned for it (D06 option C).
    fn container_bytes(&self, path: &[u8; I], term: &IndexTerm) -> Res<Vec<u8>> {
        let term = if term.routing_path(self.hasher)[..] == path[..32] {
            term.clone()
        } else {
            self.term_of(&path[..32])?
        };
        let container_id = ContainerId::from_slice(&path[32..]).ok_or("bad hi48")?;
        let key = IndexKey { term, container_id };
        let reader = IndexReader::at(self.tx, self.at);
        let bytes = reader.with_encoded_container(&key, |bytes| bytes.map(<[u8]>::to_vec))?;
        Ok(bytes.ok_or("a leaf without its container")?)
    }

    fn term_of(&self, hash: &[u8]) -> Res<IndexTerm> {
        for term in IndexReader::at(self.tx, self.at).terms(TermRange::all())? {
            let (term, _) = term?;
            if term.routing_path(self.hasher)[..] == *hash {
                return Ok(term);
            }
        }
        Err("no term hashes to a leaf's".into())
    }
}

/// The proof of `key` from the descent `nodes` from `root`; `value` reads a
/// leaf's value at the commit by its path.
fn point<const N: usize>(
    nodes: &[BranchNodeCompact<N>],
    root: RootRef<N>,
    key: &[u8; N],
    mut value: impl FnMut(&[u8; N]) -> Res<Vec<u8>>,
) -> Res<Proof<N>> {
    let mut leaf_end = |leaf: LeafRef<N>| -> Res<End<N>> {
        Ok(if leaf.path == *key {
            End::Leaf(value(key)?)
        } else {
            End::Other(leaf.path, value(&leaf.path)?)
        })
    };
    let end = match nodes.split_last() {
        None => match root {
            RootRef::Empty => End::Empty,
            RootRef::Leaf(leaf) => leaf_end(leaf)?,
            _ => return Err("a branch root without its branch".into()),
        },
        Some((last, above)) => {
            let target = nibbles(key);
            let depth: usize = above.iter().map(|n| n.prefix_len() as usize + 1).sum();
            let prefix = last.unpack_prefix();
            if !target[depth..].starts_with(&prefix) {
                End::Diverges
            } else {
                match last.child(target[depth + prefix.len()]) {
                    None => End::Empty,
                    Some(RootRef::Leaf(leaf)) => leaf_end(leaf)?,
                    Some(_) => return Err("a descent ending at a branch".into()),
                }
            }
        }
    };
    Ok(Proof {
        steps: nodes.iter().map(Step::of).collect(),
        end,
    })
}

// Verifier: hashes and the statement only.

pub fn global_root(hasher: &impl HashProvider, state: &Hash, index: &Hash) -> Hash {
    hasher.hash_parts(&[&[GLOBAL_DOMAIN], state, index])
}

pub fn cell_leaf(hasher: &impl HashProvider, path: &[u8], value: &[u8]) -> Hash {
    hasher.hash_parts(&[&[CELL_LEAF_DOMAIN], path, value])
}

pub fn container_leaf(hasher: &impl HashProvider, path: &[u8], roaring: &[u8]) -> Hash {
    hasher.hash_parts(&[&[CONTAINER_LEAF_DOMAIN], path, roaring])
}

/// `H(domain ‖ prefix_len ‖ prefix ‖ state_mask ‖ tree_mask ‖ child_hashes)`.
pub fn branch_hash(hasher: &impl HashProvider, domain: u8, step: &Step) -> Hash {
    let mut bytes = vec![domain, step.prefix.len() as u8];
    bytes.extend(
        step.prefix
            .chunks(2)
            .map(|p| p[0] << 4 | p.get(1).copied().unwrap_or(0)),
    );
    bytes.extend(step.state_mask.to_be_bytes());
    bytes.extend(step.tree_mask.to_be_bytes());
    for hash in &step.hashes {
        bytes.extend(hash);
    }
    hasher.hash(&bytes)
}

fn child_hash(step: &Step, slot: u8) -> Option<Hash> {
    let bit = 1u16 << slot;
    (step.state_mask & bit != 0)
        .then(|| step.hashes[(step.state_mask & (bit - 1)).count_ones() as usize])
}

fn well_formed(step: &Step, depth: usize, nibbles: usize) -> bool {
    step.state_mask.count_ones() >= 2
        && step.tree_mask & !step.state_mask == 0
        && step.hashes.len() == step.state_mask.count_ones() as usize
        && step.prefix.iter().all(|n| *n < 16)
        && depth + step.prefix.len() < nibbles
}

/// The root over `steps`, whose slots on the path are `slots`, given what
/// the last slot holds: `None` when the last step decides by its prefix,
/// `Some(None)` for an empty slot, else its hash and whether it is a branch.
fn fold(
    hasher: &impl HashProvider,
    domain: u8,
    steps: &[Step],
    slots: &[u8],
    bottom: Option<Option<(Hash, bool)>>,
) -> Option<Hash> {
    let mut below = None;
    for (i, step) in steps.iter().enumerate().rev() {
        if i + 1 == steps.len() {
            match bottom {
                None => {}
                Some(None) => child_hash(step, slots[i]).is_none().then_some(())?,
                Some(Some((hash, branch))) => (child_hash(step, slots[i]) == Some(hash)
                    && (step.tree_mask >> slots[i] & 1 == 1) == branch)
                    .then_some(())?,
            }
        } else {
            (step.tree_mask >> slots[i] & 1 == 1 && child_hash(step, slots[i]) == below)
                .then_some(())?;
        }
        below = Some(branch_hash(hasher, domain, step));
    }
    match (below, bottom) {
        (Some(top), _) => Some(top),
        (None, Some(None)) => Some(hasher.hash(&[])),
        (None, Some(Some((hash, _)))) => Some(hash),
        (None, None) => None,
    }
}

/// What a point proof shows against `root`: `Some(value)` or `None` (absent);
/// `None` overall if it does not verify.
fn verify_point<const N: usize>(
    hasher: &impl HashProvider,
    root: Hash,
    domain: u8,
    key: &[u8; N],
    proof: &Proof<N>,
    leaf: impl Fn(&[u8], &[u8]) -> Hash,
) -> Option<Option<Vec<u8>>> {
    let target = nibbles(key);
    let n = proof.steps.len();
    let (mut depth, mut slots) = (0, Vec::new());
    for (i, step) in proof.steps.iter().enumerate() {
        if !well_formed(step, depth, 2 * N) {
            return None;
        }
        let follows = target[depth..].starts_with(&step.prefix);
        if i + 1 == n && proof.end == End::Diverges {
            return (!follows)
                .then(|| fold(hasher, domain, &proof.steps, &slots, None))
                .flatten()
                .filter(|top| *top == root)
                .map(|_| None);
        }
        if !follows {
            return None;
        }
        depth += step.prefix.len();
        slots.push(target[depth]);
        depth += 1;
    }
    let (shown, bottom) = match &proof.end {
        End::Diverges => return None,
        End::Empty => (None, None),
        End::Leaf(value) => (
            Some(value.clone()),
            Some((leaf(&key[..], &value[..]), false)),
        ),
        End::Other(other, value) => {
            if other == key || nibbles(other)[..depth] != target[..depth] {
                return None;
            }
            (None, Some((leaf(&other[..], &value[..]), false)))
        }
    };
    let top = fold(hasher, domain, &proof.steps, &slots, Some(bottom))?;
    (top == root).then_some(shown)
}

/// The value of cell (`record`, `name`) a proof shows against the state root
/// `root`, `Some(None)` for absent; `None` if it does not verify.
pub fn verify_cell(
    hasher: &impl HashProvider,
    root: Hash,
    record: u64,
    name: &[u8],
    proof: &Proof<C>,
) -> Option<Option<Vec<u8>>> {
    let key = cell_path(hasher, record, name);
    verify_point(
        hasher,
        root,
        CELL_BRANCH_DOMAIN,
        &key,
        proof,
        |path, value| cell_leaf(hasher, path, value),
    )
}

/// The bytes of container `id` of `term` a proof shows against the index
/// root `root`, `Some(None)` for absent; `None` if it does not verify.
pub fn verify_container(
    hasher: &impl HashProvider,
    root: Hash,
    term: &IndexTerm,
    id: ContainerId,
    proof: &Proof<I>,
) -> Option<Option<Vec<u8>>> {
    let key = container_path(hasher, term, id);
    verify_point(
        hasher,
        root,
        INDEX_BRANCH_DOMAIN,
        &key,
        proof,
        |path, roaring| container_leaf(hasher, path, roaring),
    )
}

/// The hash of the canonical subtrie over `leaves` (path and leaf hash),
/// sorted and distinct, whose paths share their first `depth` nibbles.
fn subtrie<const N: usize>(
    hasher: &impl HashProvider,
    domain: u8,
    leaves: &[([u8; N], Hash)],
    depth: usize,
) -> Hash {
    if let [(_, hash)] = leaves {
        return *hash;
    }
    let first = nibbles(&leaves[0].0);
    let last = nibbles(&leaves[leaves.len() - 1].0);
    let split = (depth..).find(|&i| first[i] != last[i]).unwrap();
    let mut step = Step {
        prefix: first[depth..split].to_vec(),
        state_mask: 0,
        tree_mask: 0,
        hashes: Vec::new(),
    };
    for group in leaves.chunk_by(|a, b| nibbles(&a.0)[split] == nibbles(&b.0)[split]) {
        let slot = nibbles(&group[0].0)[split];
        step.state_mask |= 1 << slot;
        if group.len() > 1 {
            step.tree_mask |= 1 << slot;
        }
        step.hashes.push(subtrie(hasher, domain, group, split + 1));
    }
    branch_hash(hasher, domain, &step)
}

/// Every cell (name, tagged value) of `record` a proof shows against the
/// state root `root`: all of them and nothing else, none for a record
/// without cells; `None` if it does not verify.
pub fn verify_record(
    hasher: &impl HashProvider,
    root: Hash,
    record: u64,
    proof: &RecordProof,
) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
    let target = nibbles(&record.to_be_bytes());
    let n = proof.steps.len();
    let (mut depth, mut slots) = (0, Vec::new());
    for (i, step) in proof.steps.iter().enumerate() {
        if !well_formed(step, depth, 2 * C) {
            return None;
        }
        if i + 1 == n && proof.end == RecordEnd::Absent(End::Diverges) {
            let within = step.prefix.len().min(RECORD_NIBBLES.checked_sub(depth)?);
            if step.prefix[..within] == target[depth..depth + within] {
                return None;
            }
            let top = fold(hasher, CELL_BRANCH_DOMAIN, &proof.steps, &slots, None)?;
            return (top == root).then(Vec::new);
        }
        let end = depth + step.prefix.len();
        if end >= RECORD_NIBBLES || step.prefix[..] != target[depth..end] {
            return None;
        }
        slots.push(target[end]);
        depth = end + 1;
    }
    let (cells, bottom) = match &proof.end {
        RecordEnd::Absent(End::Empty) => (Vec::new(), None),
        RecordEnd::Absent(End::Other(other, value)) => {
            if other[..8] == record.to_be_bytes() || nibbles(other)[..depth] != target[..depth] {
                return None;
            }
            (Vec::new(), Some((cell_leaf(hasher, other, value), false)))
        }
        RecordEnd::Cells(cells) if !cells.is_empty() => {
            let mut leaves: Vec<_> = (cells.iter())
                .map(|(name, value)| {
                    let path = cell_path(hasher, record, name);
                    (path, cell_leaf(hasher, &path, value))
                })
                .collect();
            leaves.sort();
            if leaves.windows(2).any(|w| w[0].0 == w[1].0) {
                return None;
            }
            let hash = subtrie(hasher, CELL_BRANCH_DOMAIN, &leaves, depth);
            (cells.clone(), Some((hash, leaves.len() > 1)))
        }
        _ => return None,
    };
    let top = fold(
        hasher,
        CELL_BRANCH_DOMAIN,
        &proof.steps,
        &slots,
        Some(bottom),
    )?;
    (top == root).then_some(cells)
}

/// The roots of `commit` (state, index) its `#roots` cell holds, proven
/// against a later commit's state root `state`.
pub fn verify_roots(
    hasher: &impl HashProvider,
    state: Hash,
    commit: u64,
    proof: &Proof<C>,
) -> Option<(Hash, Hash)> {
    let value = verify_cell(
        hasher,
        state,
        system::ROOTS.id,
        &commit.to_be_bytes(),
        proof,
    )??;
    let tag = CellValue::from_bytes(&[]).encoded_bytes()[0];
    match value.split_first() {
        Some((first, roots)) if *first == tag && roots.len() == 64 => Some((
            roots[..32].try_into().unwrap(),
            roots[32..].try_into().unwrap(),
        )),
        _ => None,
    }
}

/// The roots of commit `at` given the global root `global` of the head
/// `head`: the head's own, or those its `#roots` cell for `at` holds.
pub fn verify_anchor(
    hasher: &impl HashProvider,
    global: Hash,
    head: u64,
    at: u64,
    anchor: &Anchor,
) -> Option<(Hash, Hash)> {
    if global_root(hasher, &anchor.state, &anchor.index) != global {
        return None;
    }
    match (&anchor.roots, at == head) {
        (None, true) => Some((anchor.state, anchor.index)),
        (Some(proof), false) => verify_roots(hasher, anchor.state, at, proof),
        _ => None,
    }
}

/// A read transaction counting the rows it reads: each point read and each
/// cursor step.
pub struct Counted<'a, T> {
    inner: &'a T,
    rows: Cell<u64>,
}

impl<'a, T> Counted<'a, T> {
    pub fn new(inner: &'a T) -> Self {
        Self {
            inner,
            rows: Cell::new(0),
        }
    }

    pub fn rows(&self) -> u64 {
        self.rows.get()
    }

    fn count(&self) {
        self.rows.set(self.rows.get() + 1);
    }
}

pub struct CountedCursor<'a, C> {
    inner: C,
    rows: &'a Cell<u64>,
}

impl<T: ReadTransaction> ReadTransaction for Counted<'_, T> {
    type Cursor<'tx>
        = CountedCursor<'tx, T::Cursor<'tx>>
    where
        Self: 'tx;

    fn get(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Option<Vec<u8>>> {
        self.count();
        self.inner.get(table, key)
    }

    fn with_value<V>(
        &self,
        table: Table,
        key: &[u8],
        inspect: impl FnOnce(Option<&[u8]>) -> V,
    ) -> golemdb_storage::Result<V> {
        self.count();
        self.inner.with_value(table, key, inspect)
    }

    fn cursor(&self, table: Table, key: &[u8]) -> golemdb_storage::Result<Self::Cursor<'_>> {
        Ok(CountedCursor {
            inner: self.inner.cursor(table, key)?,
            rows: &self.rows,
        })
    }
}

impl<C: ReadCursor> ReadCursor for CountedCursor<'_, C> {
    fn next(&mut self) -> golemdb_storage::Result<Option<golemdb_storage::Entry>> {
        self.rows.set(self.rows.get() + 1);
        self.inner.next()
    }

    fn prev(&mut self) -> golemdb_storage::Result<Option<golemdb_storage::Entry>> {
        self.rows.set(self.rows.get() + 1);
        self.inner.prev()
    }

    fn with_next<V>(
        &mut self,
        inspect: impl FnOnce(Option<(&[u8], &[u8])>) -> V,
    ) -> golemdb_storage::Result<V> {
        self.rows.set(self.rows.get() + 1);
        self.inner.with_next(inspect)
    }
}
