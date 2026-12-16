use crate::{
    BranchNodeCompact, BranchRef, Hash, HashProvider, Keccak256Hasher, LeafRef, MerkleError,
    Result, RootRef, Trie, TrieTable,
};
use golemdb_storage::{MemoryStore, ReadTransaction, Store, Table, WriteTransaction};
use proptest::prelude::*;

// Test domains are fixture inputs, independent of application assignments.
const TEST_BRANCH_DOMAIN: u8 = 0x05;
const OTHER_BRANCH_DOMAIN: u8 = 0x03;

const HASH: Keccak256Hasher = Keccak256Hasher;
const TABLE: TrieTable = TrieTable::new(Table("Branches"), 0);

/// A branch whose leaves have no rows, with zero child commits and reaches.
fn compact(
    prefix: Vec<u8>,
    prefix_len: u8,
    state_mask: u16,
    tree_mask: u16,
    child_hashes: Vec<Hash>,
    leaf_paths: Vec<[u8; 6]>,
) -> Result<BranchNodeCompact<6>> {
    BranchNodeCompact::new(
        prefix,
        prefix_len,
        state_mask,
        tree_mask,
        child_hashes,
        leaf_paths,
        vec![(0, 0); tree_mask.count_ones() as usize],
    )
}

fn node() -> BranchNodeCompact<6> {
    compact(
        vec![0xab, 0xc0],
        3,
        0x6000,
        0,
        vec![[0x11; 32], [0x22; 32]],
        vec![[0xab, 0xcd, 0, 0, 0, 0], [0xab, 0xce, 0, 0, 0, 0]],
    )
    .unwrap()
}

#[test]
fn canonical_bytes_masks_and_domain_preimages() {
    let node = node();
    let mut payload = vec![3, 0xab, 0xc0, 0x60, 0, 0, 0];
    payload.extend([0x11; 32]);
    payload.extend([0x22; 32]);
    let preimage = [&[TEST_BRANCH_DOMAIN][..], &payload];
    assert_eq!(
        node.hash(TEST_BRANCH_DOMAIN, &HASH),
        HASH.hash_parts(&preimage)
    );
    let blake3 = crate::Blake3Hasher;
    assert_eq!(
        node.hash(TEST_BRANCH_DOMAIN, &blake3),
        blake3.hash_parts(&preimage)
    );
    assert_eq!(
        node.hash(TEST_BRANCH_DOMAIN, &HASH),
        [
            0xc8, 0x16, 0x42, 0x41, 0x1b, 0x5e, 0x12, 0xef, 0x43, 0x5a, 0xbe, 0xdd, 0x4f, 0xb0,
            0x2d, 0xa8, 0x42, 0x6e, 0xc1, 0xaf, 0x8d, 0xb3, 0x1c, 0xb7, 0x12, 0x59, 0x15, 0xd1,
            0x06, 0x12, 0xa5, 0xb9,
        ]
    );
    // The route, prefix and slot give each leaf path's first two bytes.
    let mut encoded = payload.clone();
    encoded.extend([0; 8]);
    assert_eq!(node.encode(0, &[]).unwrap(), encoded);
    assert_eq!(
        BranchNodeCompact::<6>::decode(&encoded, 0, &[]).unwrap(),
        node
    );
    for domain in u8::MIN..=u8::MAX {
        assert_eq!(
            node.hash(domain, &HASH),
            HASH.hash_parts(&[&[domain], &payload])
        );
    }
    assert_ne!(
        node.hash(OTHER_BRANCH_DOMAIN, &HASH),
        node.hash(TEST_BRANCH_DOMAIN, &HASH)
    );
    assert_eq!(
        node.child(13),
        Some(RootRef::Leaf(LeafRef::new(
            [0xab, 0xcd, 0, 0, 0, 0],
            [0x11; 32]
        )))
    );
    assert_eq!(
        node.child(14),
        Some(RootRef::Leaf(LeafRef::new(
            [0xab, 0xce, 0, 0, 0, 0],
            [0x22; 32]
        )))
    );
    assert_eq!(node.child(12), None);
    assert_eq!(node.child(16), None);
    assert_eq!(node.child(255), None);
    assert_eq!(RootRef::<6>::Empty.hash(&HASH), HASH.hash(b""));
    assert_eq!(
        RootRef::Leaf(LeafRef::new([0; 6], [42; 32])).hash(&HASH),
        [42; 32]
    );
    // Changing a suffix changes physical metadata only. Authentication of the
    // complete path requires the owner's leaf preimage, unavailable to Merkle.
    let mut modified = encoded;
    *modified.last_mut().unwrap() = 1;
    let other = BranchNodeCompact::<6>::decode(&modified, 0, &[]).unwrap();
    assert_eq!(
        other.hash(TEST_BRANCH_DOMAIN, &HASH),
        node.hash(TEST_BRANCH_DOMAIN, &HASH)
    );
    assert_eq!(other.leaf_paths()[1], [0xab, 0xce, 0, 0, 0, 1]);
}

#[test]
fn malformed_node_encodings_are_rejected() {
    let good = node().encode(0, &[]).unwrap();
    let decode = |bytes: &[u8]| BranchNodeCompact::<6>::decode(bytes, 0, &[]);
    for len in 0..good.len() {
        assert!(decode(&good[..len]).is_err());
    }
    let mut trailing = good.clone();
    trailing.push(0);
    assert!(decode(&trailing).is_err());
    let mut padding = good.clone();
    padding[2] |= 1;
    assert!(decode(&padding).is_err());
    // A route that leaves no room for the prefix and a leaf nibble.
    assert!(BranchNodeCompact::<6>::decode(&good, 0, &[0; 9]).is_err());
    assert!(node().encode(0, &[0; 9]).is_err());
    // A tree-mask bit outside the state mask.
    let mut mask = good;
    mask[6] = 1;
    assert!(decode(&mask).is_err());
    for state in [0, 1, 0x8000] {
        assert!(compact(vec![], 0, state, 0, vec![], vec![]).is_err());
    }
    assert!(compact(vec![0; 6], 12, 3, 0, vec![[0; 32]; 2], vec![[0; 6]; 2]).is_err());
    assert!(compact(vec![], 0, 3, 0, vec![[0; 32]], vec![[0; 6]; 2]).is_err());
    assert!(compact(vec![], 0, 3, 0, vec![[0; 32]; 2], vec![[0; 6]]).is_err());
}

proptest! {
    #[test]
    fn arbitrary_decoding_is_panic_free_and_canonical(
        bytes in prop::collection::vec(any::<u8>(), 0..1200),
        commit in any::<u64>(),
        route in prop::collection::vec(0..16u8, 0..4),
    ) {
        if let Ok(node) = BranchNodeCompact::<6>::decode(&bytes, commit, &route) {
            prop_assert_eq!(&node.encode(commit, &route).unwrap(), &bytes);
        }
        if let Ok(node) = BranchNodeCompact::<32>::decode(&bytes, commit, &route) {
            prop_assert_eq!(node.encode(commit, &route).unwrap(), bytes);
        }
    }
}

#[test]
fn corrupt_hash_and_leaf_routing_fail_on_reads_and_mutations() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let mut tx = db.begin_write().unwrap();
    // Leaves below an odd depth: each stored path starts with the slot nibble.
    let node = compact(
        vec![0xab],
        2,
        0x6000,
        0,
        vec![[0x11; 32], [0x22; 32]],
        vec![[0xab, 0xd0, 0, 0, 0, 0], [0xab, 0xe0, 0, 0, 0, 0]],
    )
    .unwrap();
    let hash = node.hash(TEST_BRANCH_DOMAIN, &HASH);
    let root = RootRef::Branch(BranchRef {
        hash,
        commit: 0,
        reach: 0,
    });
    let leaf = LeafRef::new(node.leaf_paths()[0], node.child_hashes()[0]);
    let key = trie.node_key(0, &[]);
    let mut bytes = node.encode(0, &[]).unwrap();
    bytes[7] ^= 1;
    tx.put(TABLE.table(), &key, &bytes).unwrap();
    assert!(matches!(
        trie.get(&tx, root, &leaf.path),
        Err(MerkleError::HashMismatch)
    ));
    assert!(matches!(
        trie.insert(&mut tx, 0, root, &leaf.path, leaf.hash),
        Err(MerkleError::HashMismatch)
    ));
    assert!(matches!(
        trie.remove(&mut tx, 0, root, &leaf.path),
        Err(MerkleError::HashMismatch)
    ));
    let mut bytes = node.encode(0, &[]).unwrap();
    bytes[70] ^= 0x10; // Unhashed first leaf path, inconsistent with its slot.
    tx.put(TABLE.table(), &key, &bytes).unwrap();
    assert!(matches!(
        trie.get(&tx, root, &leaf.path),
        Err(MerkleError::InvalidNode(_))
    ));
    assert!(matches!(
        trie.walk(&tx, root).next(),
        Some(Err(MerkleError::InvalidNode(_)))
    ));
}

#[test]
fn later_commits_never_overwrite_earlier_rows() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let node = node();
    let a = node.child(13).unwrap();
    let RootRef::Leaf(b) = node.child(14).unwrap() else {
        unreachable!()
    };
    let mut tx = db.begin_write().unwrap();
    let first = trie.insert(&mut tx, 1, a, &b.path, b.hash).unwrap();
    let row = tx.get(TABLE.table(), &trie_key(1)).unwrap();
    assert_eq!(
        first,
        RootRef::Branch(BranchRef {
            hash: node.hash(TEST_BRANCH_DOMAIN, &HASH),
            commit: 1,
            reach: 1,
        })
    );
    // The same branch written again at a later commit gets a row of its own.
    let second = trie.insert(&mut tx, 2, a, &b.path, b.hash).unwrap();
    assert_eq!(second.hash(&HASH), first.hash(&HASH));
    assert!(matches!(second, RootRef::Branch(b) if b.commit == 2));
    assert_eq!(tx.get(TABLE.table(), &trie_key(2)).unwrap(), row);
    assert_eq!(tx.get(TABLE.table(), &trie_key(1)).unwrap(), row);
}

fn trie_key(commit: u64) -> Vec<u8> {
    Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH).node_key(commit, &[])
}

#[test]
fn branch_depth_is_checked_in_context() {
    let db = MemoryStore::new();
    let trie = Trie::<_, 6>::new(TABLE, TEST_BRANCH_DOMAIN, &HASH);
    let mut tx = db.begin_write().unwrap();
    let child = compact(vec![0; 5], 10, 3, 3, vec![[0; 32], [1; 32]], vec![]).unwrap();
    let child_hash = child.hash(TEST_BRANCH_DOMAIN, &HASH);
    // Too deep to encode at its route; without leaf paths, its row is the one
    // at the root.
    assert!(child.encode(0, &[0, 0, 0]).is_err());
    let row = child.encode(0, &[]).unwrap();
    for slot in [0, 1] {
        tx.put(TABLE.table(), &trie.node_key(0, &[0, 0, slot]), &row)
            .unwrap();
    }
    let parent = compact(vec![0], 2, 3, 3, vec![child_hash, child_hash], vec![]).unwrap();
    let parent_hash = parent.hash(TEST_BRANCH_DOMAIN, &HASH);
    tx.put(
        TABLE.table(),
        &trie.node_key(0, &[]),
        &parent.encode(0, &[]).unwrap(),
    )
    .unwrap();
    let branch = |hash| {
        RootRef::Branch(BranchRef {
            hash,
            commit: 0,
            reach: 0,
        })
    };
    assert!(matches!(
        trie.get(&tx, branch(parent_hash), &[0; 6]),
        Err(MerkleError::InvalidNode(_))
    ));
    let terminal = compact(vec![0; 6], 11, 3, 3, vec![[0; 32], [1; 32]], vec![]).unwrap();
    let hash = terminal.hash(TEST_BRANCH_DOMAIN, &HASH);
    tx.put(
        TABLE.table(),
        &trie.node_key(0, &[]),
        &terminal.encode(0, &[]).unwrap(),
    )
    .unwrap();
    assert!(matches!(
        trie.get(&tx, branch(hash), &[0; 6]),
        Err(MerkleError::InvalidNode(_))
    ));
}

#[test]
fn child_commits_and_reaches_round_trip_unhashed_and_counts_are_strict() {
    let leaf_path = [0x10, 0, 0, 0, 0, 0];
    let mixed = |rows: Vec<(u64, u64)>| {
        BranchNodeCompact::<6>::new(
            vec![],
            0,
            0b11,
            0b01,
            vec![[1; 32], [2; 32]],
            vec![leaf_path],
            rows,
        )
    };
    let node = mixed(vec![(7, 4)]).unwrap();
    // Stored at commit 9: the child's commit is the varint age 2, its reach
    // the varint span 3 after it.
    let good = node.encode(9, &[]).unwrap();
    assert_eq!(good[good.len() - 2..], [2, 3]);
    let decode = |bytes: &[u8]| BranchNodeCompact::<6>::decode(bytes, 9, &[]);
    assert_eq!(decode(&good).unwrap(), node);
    assert!(node.encode(6, &[]).is_err());
    assert!(BranchNodeCompact::<6>::decode(&good, 1, &[]).is_err());
    // A span past commit zero.
    let past_zero = mixed(vec![(7, 0)]).unwrap().encode(9, &[]).unwrap();
    assert!(BranchNodeCompact::<6>::decode(&past_zero, 2, &[]).is_err());
    // Commits and reaches locate rows; they are stored but never hashed.
    assert_eq!(
        node.hash(TEST_BRANCH_DOMAIN, &HASH),
        mixed(vec![(8, 8)]).unwrap().hash(TEST_BRANCH_DOMAIN, &HASH)
    );
    assert_eq!(
        node.child(0),
        Some(RootRef::Branch(BranchRef {
            hash: [1; 32],
            commit: 7,
            reach: 4,
        }))
    );
    assert_eq!(
        node.child(1),
        Some(RootRef::Leaf(LeafRef::new(leaf_path, [2; 32])))
    );
    // The subtrie's reach: the row's commit or an older child's reach.
    assert_eq!(node.reach(9), 4);
    assert_eq!(node.reach(3), 3);
    // One row per branch child, exactly; no reach after its commit.
    for count in [0, 2] {
        assert!(mixed(vec![(0, 0); count]).is_err());
    }
    assert!(mixed(vec![(7, 8)]).is_err());
    for extra in [1, 4, 8] {
        let mut bytes = good.clone();
        bytes.extend(vec![0; extra]);
        assert!(decode(&bytes).is_err());
    }
    for missing in [1, 2, 4] {
        assert!(decode(&good[..good.len() - missing]).is_err());
    }
    // Non-minimal and over-long ages and spans.
    let (age, span) = (good.len() - 2, good.len() - 1);
    for tail in [
        &[0x82, 0][..],
        &[0xff; 11][..],
        &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02][..],
    ] {
        assert!(decode(&[&good[..age], tail, &[3]].concat()).is_err());
        assert!(decode(&[&good[..span], tail].concat()).is_err());
    }
}

#[test]
fn stored_rows_drop_routed_path_bytes_and_shorten_commits() {
    // At route 1 2 3 with prefix 4, leaf slots give a fifth nibble: two whole
    // path bytes are implied and the third byte starts with the slot.
    let paths = [[0x12, 0x34, 0x50, 9, 9, 9], [0x12, 0x34, 0x70, 8, 8, 8]];
    let node = BranchNodeCompact::<6>::new(
        vec![0x40],
        1,
        0b1010_0001,
        0b1,
        vec![[1; 32], [2; 32], [3; 32]],
        paths.to_vec(),
        vec![(1000, 990)],
    )
    .unwrap();
    let route = [1, 2, 3];
    let bytes = node.encode(1300, &route).unwrap();
    let mut expected = vec![1, 0x40, 0, 0xa1, 0, 1];
    expected.extend([[1; 32], [2; 32], [3; 32]].concat());
    expected.extend([0x50, 9, 9, 9, 0x70, 8, 8, 8, 0xac, 0x02, 10]);
    assert_eq!(bytes, expected);
    let decoded = BranchNodeCompact::<6>::decode(&bytes, 1300, &route).unwrap();
    assert_eq!(decoded, node);
    assert_eq!(decoded.leaf_paths(), paths);
}
