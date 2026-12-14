use crate::{
    BranchRef, HASH_BYTES, Hash, HashProvider, LeafRef, MerkleError, Result, RootRef,
    path::{self, NIBBLE_MASK, NIBBLES_PER_BYTE},
};

/// Children of a branch: one slot per nibble value.
pub const BRANCH_SLOTS: usize = 16;

/// Fewer children would make the branch a leaf or empty.
const MIN_BRANCH_CHILDREN: u32 = 2;

/// The widest routing path a trie supports. Branch prefix and route lengths
/// count nibbles in one byte.
pub const MAX_PATH_BYTES: usize = u8::MAX as usize / NIBBLES_PER_BYTE;

/// Rejects path widths outside `1..=MAX_PATH_BYTES`. Call it inside `const { }`
/// so a bad width fails at compile time.
pub(crate) const fn check_path_width<const N: usize>() {
    assert!(
        N >= 1 && N <= MAX_PATH_BYTES,
        "Merkle paths must contain between 1 and MAX_PATH_BYTES bytes"
    );
}

/// Bytes of the leading prefix length in an encoded branch.
const PREFIX_LEN_BYTES: usize = 1;

/// Bytes of each of a branch's two child masks, one bit per slot.
const MASK_BYTES: usize = size_of::<u16>();
const _: () = assert!(u16::BITS as usize == BRANCH_SLOTS);

/// Canonical compact branch. Leaf paths and child rows are stored routing
/// metadata and are excluded from the hash; the owner must bind each full path
/// in its leaf hash. Each branch child's row is its commit, which locates the
/// row, and its reach, the oldest commit of any row in its subtrie.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchNodeCompact<const N: usize> {
    prefix: Vec<u8>,
    prefix_len: u8,
    state_mask: u16,
    tree_mask: u16,
    child_hashes: Vec<Hash>,
    leaf_paths: Vec<[u8; N]>,
    child_rows: Vec<(u64, u64)>,
}

impl<const N: usize> BranchNodeCompact<N> {
    /// `prefix` is packed high nibble first, relative to this branch's depth.
    /// Hashes, leaf paths and child rows follow ascending occupied slots in
    /// their masks; each branch child's row is its `(commit, reach)`, the
    /// reach at most the commit. Path widths outside 1..=[`MAX_PATH_BYTES`]
    /// bytes fail at compile time; malformed branch contents still return
    /// runtime errors.
    ///
    /// ```compile_fail,E0080
    /// use golemdb_merkle::{BranchNodeCompact, MAX_PATH_BYTES};
    /// type TooWide = BranchNodeCompact<{ MAX_PATH_BYTES + 1 }>;
    /// let _ = TooWide::new(vec![], 0, 3, 3, vec![[0; 32]; 2], vec![], vec![(0, 0); 2]);
    /// ```
    pub fn new(
        prefix: Vec<u8>,
        prefix_len: u8,
        state_mask: u16,
        tree_mask: u16,
        child_hashes: Vec<Hash>,
        leaf_paths: Vec<[u8; N]>,
        child_rows: Vec<(u64, u64)>,
    ) -> Result<Self> {
        const { check_path_width::<N>() };
        if prefix_len as usize >= NIBBLES_PER_BYTE * N
            || prefix.len() != (prefix_len as usize).div_ceil(NIBBLES_PER_BYTE)
        {
            return Err(MerkleError::InvalidNode("invalid prefix length"));
        }
        if !(prefix_len as usize).is_multiple_of(NIBBLES_PER_BYTE)
            && prefix.last().is_some_and(|byte| byte & NIBBLE_MASK != 0)
        {
            return Err(MerkleError::InvalidNode("nonzero prefix padding"));
        }
        if state_mask.count_ones() < MIN_BRANCH_CHILDREN
            || tree_mask & !state_mask != 0
            || child_hashes.len() != state_mask.count_ones() as usize
            || leaf_paths.len() != (state_mask & !tree_mask).count_ones() as usize
            || child_rows.len() != tree_mask.count_ones() as usize
        {
            return Err(MerkleError::InvalidNode("invalid child masks or counts"));
        }
        if child_rows.iter().any(|(commit, reach)| reach > commit) {
            return Err(MerkleError::InvalidNode("child reach after its commit"));
        }
        Ok(Self {
            prefix,
            prefix_len,
            state_mask,
            tree_mask,
            child_hashes,
            leaf_paths,
            child_rows,
        })
    }

    pub fn prefix(&self) -> &[u8] {
        &self.prefix
    }
    pub fn prefix_len(&self) -> u8 {
        self.prefix_len
    }
    pub fn state_mask(&self) -> u16 {
        self.state_mask
    }
    pub fn tree_mask(&self) -> u16 {
        self.tree_mask
    }
    pub fn child_hashes(&self) -> &[Hash] {
        &self.child_hashes
    }
    pub fn leaf_paths(&self) -> &[[u8; N]] {
        &self.leaf_paths
    }

    pub fn child(&self, slot: u8) -> Option<RootRef<N>> {
        if usize::from(slot) >= BRANCH_SLOTS || self.state_mask & (1 << slot) == 0 {
            return None;
        }
        let before = (1u16 << slot) - 1;
        let hash = self.child_hashes[(self.state_mask & before).count_ones() as usize];
        Some(if self.tree_mask & (1 << slot) != 0 {
            let (commit, reach) = self.child_rows[(self.tree_mask & before).count_ones() as usize];
            RootRef::Branch(BranchRef {
                hash,
                commit,
                reach,
            })
        } else {
            let path =
                self.leaf_paths[(self.state_mask & !self.tree_mask & before).count_ones() as usize];
            RootRef::Leaf(LeafRef::new(path, hash))
        })
    }

    /// Length of the hash payload: the encoding without the domain byte or the
    /// stored-only leaf paths and child rows (commits and reaches).
    fn payload_len(&self) -> usize {
        PREFIX_LEN_BYTES + self.prefix.len() + 2 * MASK_BYTES + HASH_BYTES * self.child_hashes.len()
    }

    fn extend_payload(&self, bytes: &mut Vec<u8>) {
        bytes.push(self.prefix_len);
        bytes.extend_from_slice(&self.prefix);
        bytes.extend_from_slice(&self.state_mask.to_be_bytes());
        bytes.extend_from_slice(&self.tree_mask.to_be_bytes());
        for hash in &self.child_hashes {
            bytes.extend_from_slice(hash);
        }
    }

    /// Hash with the branch domain byte assigned by the owning crate.
    pub fn hash(&self, domain: u8, hasher: &impl HashProvider) -> Hash {
        let (state, tree) = (self.state_mask.to_be_bytes(), self.tree_mask.to_be_bytes());
        let head: [&[u8]; 5] = [&[domain], &[self.prefix_len], &self.prefix, &state, &tree];
        let children = self.child_hashes.iter().map(|hash| &hash[..]);
        hasher.hash_iter(head.into_iter().chain(children))
    }

    /// The oldest commit of any row in the subtrie of this branch stored by
    /// `commit`: `commit` or an older branch child's reach.
    pub(crate) fn reach(&self, commit: u64) -> u64 {
        (self.child_rows.iter()).fold(commit, |oldest, (_, reach)| oldest.min(*reach))
    }

    /// Row bytes of this branch at `route`, stored by `commit`: the hash
    /// payload, then each leaf child's path without the whole bytes that the
    /// route, prefix and slot give, then for each branch child its commit as a
    /// varint of `commit` minus it, followed by its reach as a varint of its
    /// commit minus the reach. Fails if a child is newer than `commit`.
    pub fn encode(&self, commit: u64, route: &[u8]) -> Result<Vec<u8>> {
        let known = known_path_bytes::<N>(route.len(), self.prefix_len)?;
        let stored =
            (N - known) * self.leaf_paths.len() + 2 * MAX_VARINT_BYTES * self.child_rows.len();
        let mut bytes = Vec::with_capacity(self.payload_len() + stored);
        self.extend_payload(&mut bytes);
        for path in &self.leaf_paths {
            bytes.extend_from_slice(&path[known..]);
        }
        for (child, reach) in &self.child_rows {
            let age = (commit.checked_sub(*child))
                .ok_or(MerkleError::InvalidNode("child commit after its row"))?;
            varint(&mut bytes, age);
            varint(&mut bytes, child - reach);
        }
        Ok(bytes)
    }

    /// Reverse [`Self::encode`] for the row of `commit` at `route`. Strict:
    /// rejects trailing bytes, bad masks, nonzero padding and non-minimal
    /// varints. Leaf routing beyond the rebuilt bytes is checked when the trie
    /// reads this branch.
    ///
    /// ```compile_fail,E0080
    /// use golemdb_merkle::BranchNodeCompact;
    /// let _ = BranchNodeCompact::<0>::decode(&[], 0, &[]);
    /// ```
    pub fn decode(bytes: &[u8], commit: u64, route: &[u8]) -> Result<Self> {
        const { check_path_width::<N>() };
        let bad = || MerkleError::InvalidNode("invalid encoded length");
        let prefix_len = *bytes.first().ok_or_else(bad)?;
        let end = PREFIX_LEN_BYTES + (prefix_len as usize).div_ceil(NIBBLES_PER_BYTE);
        let masks = bytes.get(end..).ok_or_else(bad)?;
        let (state_mask, masks) = masks.split_first_chunk::<MASK_BYTES>().ok_or_else(bad)?;
        let (tree_mask, children) = masks.split_first_chunk::<MASK_BYTES>().ok_or_else(bad)?;
        let (state_mask, tree_mask) = (
            u16::from_be_bytes(*state_mask),
            u16::from_be_bytes(*tree_mask),
        );
        let known = known_path_bytes::<N>(route.len(), prefix_len)?;
        let leaves = state_mask & !tree_mask;
        // Offsets within `children`: hashes, then leaf path tails, then commits.
        let hash_end = state_mask.count_ones() as usize * HASH_BYTES;
        let paths_end = hash_end + leaves.count_ones() as usize * (N - known);
        let mut commits = children.get(paths_end..).ok_or_else(bad)?;
        let child_hashes = children[..hash_end].as_chunks::<HASH_BYTES>().0.to_vec();
        let prefix = &bytes[PREFIX_LEN_BYTES..end];
        let mut head = route.to_vec();
        head.extend((0..prefix_len as usize).map(|i| path::nibble(prefix, i)));
        let tails = &children[hash_end..paths_end];
        let leaf_paths = (0..BRANCH_SLOTS as u8)
            .filter(|slot| leaves & (1 << slot) != 0)
            .enumerate()
            .map(|(i, slot)| {
                let mut path = [0; N];
                path[..known].copy_from_slice(&path::pack(&[&head[..], &[slot]].concat())[..known]);
                path[known..].copy_from_slice(&tails[i * (N - known)..][..N - known]);
                path
            })
            .collect();
        let mut child_rows = Vec::new();
        for _ in 0..tree_mask.count_ones() {
            let age = read_varint(&mut commits).ok_or_else(bad)?;
            let child = commit.checked_sub(age).ok_or_else(bad)?;
            let span = read_varint(&mut commits).ok_or_else(bad)?;
            child_rows.push((child, child.checked_sub(span).ok_or_else(bad)?));
        }
        if !commits.is_empty() {
            return Err(bad());
        }
        Self::new(
            prefix.to_vec(),
            prefix_len,
            state_mask,
            tree_mask,
            child_hashes,
            leaf_paths,
            child_rows,
        )
    }

    /// The prefix as one nibble per byte.
    pub fn unpack_prefix(&self) -> Vec<u8> {
        (0..self.prefix_len as usize)
            .map(|i| path::nibble(&self.prefix, i))
            .collect()
    }

    pub(crate) fn children(&self) -> [RootRef<N>; BRANCH_SLOTS] {
        std::array::from_fn(|slot| self.child(slot as u8).unwrap_or(RootRef::Empty))
    }

    pub(crate) fn from_children(
        prefix: &[u8],
        children: &[RootRef<N>; BRANCH_SLOTS],
    ) -> Result<Self> {
        let mut state = 0;
        let mut tree = 0;
        let mut hashes = Vec::new();
        let mut paths = Vec::new();
        let mut rows = Vec::new();
        for (slot, child) in children.iter().enumerate() {
            match child {
                RootRef::Empty => continue,
                RootRef::Leaf(leaf) => {
                    hashes.push(leaf.hash);
                    paths.push(leaf.path);
                }
                RootRef::Branch(branch) => {
                    tree |= 1 << slot;
                    hashes.push(branch.hash);
                    rows.push((branch.commit, branch.reach));
                }
            }
            state |= 1 << slot;
        }
        Self::new(
            path::pack(prefix),
            prefix.len() as u8,
            state,
            tree,
            hashes,
            paths,
            rows,
        )
    }

    pub(crate) fn validate_at(&self, ancestors: &[u8]) -> Result<()> {
        let mut route = ancestors.to_vec();
        route.extend(self.unpack_prefix());
        if route.len() >= N * NIBBLES_PER_BYTE {
            return Err(MerkleError::InvalidNode("branch exceeds path depth"));
        }
        if route.len() + 1 == N * NIBBLES_PER_BYTE && self.tree_mask != 0 {
            return Err(MerkleError::InvalidNode("branch child beyond final nibble"));
        }
        for slot in 0..BRANCH_SLOTS as u8 {
            if let Some(RootRef::Leaf(leaf)) = self.child(slot)
                && (route
                    .iter()
                    .enumerate()
                    .any(|(i, n)| path::nibble(&leaf.path, i) != *n)
                    || path::nibble(&leaf.path, route.len()) != slot)
            {
                return Err(MerkleError::InvalidNode(
                    "leaf path does not match branch route",
                ));
            }
        }
        Ok(())
    }
}

/// Whole bytes of a leaf child's path given by `depth` route nibbles, the
/// branch prefix and the child's slot.
fn known_path_bytes<const N: usize>(depth: usize, prefix_len: u8) -> Result<usize> {
    let nibbles = depth + prefix_len as usize + 1;
    if nibbles > N * NIBBLES_PER_BYTE {
        return Err(MerkleError::InvalidNode("branch exceeds path depth"));
    }
    Ok(nibbles / NIBBLES_PER_BYTE)
}

/// The longest [`varint`], of a full `u64`.
const MAX_VARINT_BYTES: usize = u64::BITS.div_ceil(7) as usize;

/// Seven bits per byte, low group first; the high bit marks a following byte.
fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Reverse [`varint`]; `None` if truncated, past 64 bits or not minimal.
fn read_varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..u64::BITS).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        let group = u64::from(byte & 0x7f);
        if (group << shift) >> shift != group {
            return None;
        }
        value |= group << shift;
        if byte & 0x80 == 0 {
            return (byte != 0 || shift == 0).then_some(value);
        }
    }
    None
}
