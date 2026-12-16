//! Skip chains: per-item change chains through commit-keyed rows.
//!
//! The live row carries the item's last change as a [`Node`], or only as its
//! stamp, a [`Link`]. Each change has one row in a log table, keyed
//! `commit ‖ kind ‖ item`: the change's links, then its pre-image. The links
//! are the previous change, and per level the last change before the start
//! of the commit's aligned block of `2^bits` commits.
//! A node's links derive from the previous node alone, so a write reads
//! nothing beyond the live row, or, after a stamp, the stamped change's row
//! (see [`Chains::node`]). A read at T walks back from the live row, jumping
//! as far as stays after T, never to a change at or before T. Within a block
//! of one level a walk crosses at most all but one of the next level's
//! blocks: at most 3 hops per level, 36 whatever the depth up to `2^24`
//! commits, plus one per `2^24` commits beyond. Hops
//! parse only the links; [`Chains::resolve`] inspects the selected change's
//! pre-image in place, in the read that selects it.
//! Creations store no row; a link records whether its target created the
//! item. A deletion's node stays with the item, in a grave the caller keeps
//! (see [`Node::grave`]), so a re-creation is the next change of the same
//! chain (its pre-image empty: absent).

use std::ops::ControlFlow;

use golemdb_storage::{ReadTransaction, StorageError, Table, WriteTransaction, log_key};

use crate::{HistoryError, ReadOperation, Result};

/// Where one kind of item keeps its chains: the change rows
/// `commit ‖ kind ‖ item` of a table (see [`golemdb_storage::log_key`]). The
/// caller keeps each item's last change, in its live row or its grave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chains {
    table: Table,
    kind: u8,
}

impl Chains {
    /// Chains whose change rows are the `kind` rows of `table`.
    pub const fn new(table: Table, kind: u8) -> Self {
        Self { table, kind }
    }

    /// The physical table, for reading or writing its rows directly.
    pub const fn table(self) -> Table {
        self.table
    }

    /// The byte after the commit in each change row's key.
    pub const fn kind(self) -> u8 {
        self.kind
    }

    /// The node of the change of `item` that `stamp` names: a creation's has
    /// no links, and neither has a change before the history floor `floor`,
    /// whose row is not read: it may be pruned, and reads at or after the
    /// floor never follow links to changes before it. Another's links are in
    /// its change row; a missing row is [`HistoryError::MissingChange`].
    pub fn node(
        &self,
        tx: &impl ReadTransaction,
        item: &[u8],
        stamp: Link,
        floor: u64,
    ) -> Result<Node> {
        if stamp.created || stamp.commit < floor {
            return Ok(Node {
                created: stamp.created,
                ..Node::created(stamp.commit)
            });
        }
        tx.with_value(
            self.table,
            &log_key(stamp.commit, self.kind, item),
            |row| match row {
                Some(row) => parse_change(stamp.commit, row)
                    .map(|(node, _)| node)
                    .ok_or_else(|| corrupt(self.table, item)),
                None => Err(HistoryError::MissingChange {
                    table: self.table,
                    key: item.to_vec(),
                    commit: stamp.commit,
                }),
            },
        )?
    }

    /// Append a change of `item` at `commit` after its last change `last`
    /// (`None`: the change creates it), and return the change's node for the
    /// caller to keep. A change with a pre-image `before` stores its change
    /// row, never over an existing one; a creation has none, and a deletion
    /// always does. A commit not after `last`'s is refused: its row would
    /// overwrite or misorder the chain.
    pub fn append(
        &self,
        tx: &mut impl WriteTransaction,
        item: &[u8],
        last: Option<&Node>,
        commit: u64,
        before: Option<&[u8]>,
    ) -> Result<Node> {
        let node = match last {
            None => Node::created(commit),
            Some(last) if last.commit < commit => last.next(commit),
            Some(last) => {
                return Err(HistoryError::NonIncreasingCommit {
                    table: self.table,
                    key: item.to_vec(),
                    previous: last.commit,
                    commit,
                });
            }
        };
        if let Some(before) = before {
            let mut row = Vec::new();
            node.encode_links(&mut row);
            row.extend_from_slice(before);
            tx.insert(self.table, &log_key(commit, self.kind, item), &row)
                .map_err(|error| match error {
                    StorageError::AlreadyExists => HistoryError::ExistingChange {
                        table: self.table,
                        key: item.to_vec(),
                        commit,
                    },
                    error => error.into(),
                })?;
        }
        Ok(node)
    }

    /// Resolve `item` at `target` from its last change, and `inspect` its
    /// value then: `None` when it was absent. `last` is a grave's deletion,
    /// absent at or after it, or a live row's change after `target`; a live
    /// row changed at or before `target` holds the value then, which the
    /// caller reads in place. `None` is an item without either: absent.
    /// `before` authorizes each change row the walk reads against `context`,
    /// as a [`ReadOperation::Lookup`] of the table, before reading it; then
    /// `inspect` gets `context` back. A pre-image is inspected in place, in
    /// the read that selects its change.
    pub fn resolve<C, T, E: From<HistoryError>>(
        &self,
        tx: &impl ReadTransaction,
        item: &[u8],
        last: Option<Last>,
        target: u64,
        (context, mut before): (
            &mut C,
            impl FnMut(&mut C, ReadOperation) -> std::result::Result<(), E>,
        ),
        inspect: impl FnOnce(&mut C, Option<&[u8]>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let mut hop = match last {
            Some(last) if last.commit() > target => match last {
                Last::Stamp(link) => link,
                Last::Node(node) | Last::Grave(node) => jump(&node, target).unwrap_or(node.link()),
            },
            _ => return inspect(context, None),
        };
        let mut inspect = Some(inspect);
        loop {
            // A walk reaching a creation after the target: absent then.
            if hop.created {
                return take(&mut inspect)(context, None);
            }
            before(context, ReadOperation::Lookup(self.table))?;
            let key = log_key(hop.commit, self.kind, item);
            let step = tx
                .with_value(self.table, &key, |row| -> std::result::Result<_, E> {
                    let row = row.ok_or_else(|| HistoryError::MissingChange {
                        table: self.table,
                        key: item.to_vec(),
                        commit: hop.commit,
                    })?;
                    let (node, preimage) =
                        parse_change(hop.commit, row).ok_or_else(|| corrupt(self.table, item))?;
                    Ok(match jump(&node, target) {
                        Some(next) => ControlFlow::Continue(next),
                        None => {
                            let value = (!preimage.is_empty()).then_some(preimage);
                            ControlFlow::Break(take(&mut inspect)(context, value)?)
                        }
                    })
                })
                .map_err(HistoryError::from)??;
            match step {
                ControlFlow::Break(value) => return Ok(value),
                ControlFlow::Continue(next) => hop = next,
            }
        }
    }
}

/// The node and pre-image of the change row `row` of a change at `commit`.
pub fn parse_change(commit: u64, row: &[u8]) -> Option<(Node, &[u8])> {
    Node::decode_links(commit, row)
}

/// Block sizes, as bits, of the skip levels: every power of 4 from 4 commits
/// to 16 Mi.
const LEVELS: [u32; 12] = [2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24];
const L: usize = LEVELS.len();
/// The longest varint: 65 bits (a commit or gap and a flag) in 7-bit groups.
const MAX_VARINT: usize = 10;
/// The most bytes [`Node::encode`] writes: its head and its links. A live
/// row carrying a node adds it and a trailer byte to its value; a change row
/// adds less, the links; a stamp takes at most ten bytes.
pub const MAX_NODE_LEN: usize = (2 + L) * MAX_VARINT;

/// A link to an earlier change: its commit and whether it created the item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    /// The change's commit.
    pub commit: u64,
    /// Whether the change created the item.
    pub created: bool,
}

impl Link {
    /// Append this link as a stamp: `commit << 1 | created` as a varint with
    /// its bytes reversed, so it parses back from the end of a row.
    pub fn encode_stamp(&self, out: &mut Vec<u8>) {
        let start = out.len();
        varint(out, tagged(self.commit, self.created));
        out[start..].reverse();
    }

    /// The length of the stamp that ends `bytes`, if one does: a varint's
    /// last byte, the stamp's first, is the only one without a continuation.
    pub fn stamp_len(bytes: &[u8]) -> Option<usize> {
        bytes
            .iter()
            .rev()
            .take(MAX_VARINT)
            .position(|b| b & 0x80 == 0)
            .map(|at| at + 1)
    }

    /// The link the stamp `bytes` encodes; `None` if it is not exactly one
    /// stamp or overflows.
    pub fn decode_stamp(bytes: &[u8]) -> Option<Self> {
        let mut buf = [0; MAX_VARINT];
        let buf = buf.get_mut(..bytes.len())?;
        buf.copy_from_slice(bytes);
        buf.reverse();
        let mut rest = &buf[..];
        let (commit, created) = untagged(read_varint(&mut rest)?)?;
        rest.is_empty().then_some(Self { commit, created })
    }
}

/// One change of an item: its commit, whether it created the item, the
/// previous change, and per skip level the last change before the commit's
/// aligned block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// The change's commit.
    pub commit: u64,
    /// Whether the change created the item.
    pub created: bool,
    /// The item's previous change.
    pub prev: Option<Link>,
    /// Per skip level, the last change before the commit's aligned block of
    /// the level.
    pub skips: [Option<Link>; L],
}

impl Node {
    /// The node of a creation at `commit`: no links.
    pub fn created(commit: u64) -> Self {
        Self {
            commit,
            created: true,
            prev: None,
            skips: [None; L],
        }
    }

    /// This change as a link, which is also its stamp.
    pub fn link(&self) -> Link {
        Link {
            commit: self.commit,
            created: self.created,
        }
    }

    /// The node of a non-creating change at `commit`, after this one, which
    /// must be at an earlier commit (see [`Chains::append`]).
    pub fn next(&self, commit: u64) -> Self {
        debug_assert!(self.commit < commit, "a change follows the last one");
        let mut skips = self.skips;
        for (skip, bits) in skips.iter_mut().zip(LEVELS) {
            if self.commit < commit >> bits << bits {
                *skip = Some(self.link());
            }
        }
        Self {
            commit,
            created: false,
            prev: Some(self.link()),
            skips,
        }
    }

    /// `commit << 1 | created` (65 bits), then the links unless created.
    pub fn encode(&self, out: &mut Vec<u8>) {
        varint(out, tagged(self.commit, self.created));
        if !self.created {
            self.encode_links(out);
        }
    }

    /// Each link: 0 none, 1 the same as the link before it, else
    /// `gap << 1 | created` (at least 2).
    fn encode_links(&self, out: &mut Vec<u8>) {
        let mut last = None;
        for link in std::iter::once(&self.prev).chain(&self.skips) {
            varint(
                out,
                match link {
                    None => 0,
                    Some(_) if *link == last => 1,
                    Some(l) => tagged(self.commit - l.commit, l.created),
                },
            );
            last = *link;
        }
    }

    /// The node [`Self::encode`] wrote at the start of `bytes`, and the rest.
    pub fn decode(mut bytes: &[u8]) -> Option<(Self, &[u8])> {
        let (commit, created) = untagged(read_varint(&mut bytes)?)?;
        if created {
            return Some((Self::created(commit), bytes));
        }
        Self::decode_links(commit, bytes)
    }

    /// The value of the grave of an item this change deleted: the node alone.
    pub fn grave(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode(&mut out);
        out
    }

    /// The node a grave holds; `None` unless `bytes` is exactly one node.
    pub fn from_grave(bytes: &[u8]) -> Option<Self> {
        match Self::decode(bytes)? {
            (node, []) => Some(node),
            _ => None,
        }
    }

    fn decode_links(commit: u64, mut bytes: &[u8]) -> Option<(Self, &[u8])> {
        let mut last = None;
        let mut link = || -> Option<Option<Link>> {
            let v = read_varint(&mut bytes)?;
            last = match v {
                0 => None,
                1 => last,
                v => {
                    let (gap, created) = untagged(v)?;
                    Some(Link {
                        commit: commit.checked_sub(gap)?,
                        created,
                    })
                }
            };
            Some(last)
        };
        let prev = link()?;
        let mut skips = [None; L];
        for skip in &mut skips {
            *skip = link()?;
        }
        Some((
            Self {
                commit,
                created: false,
                prev,
                skips,
            },
            bytes,
        ))
    }
}

/// An item's last change, where the caller keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Last {
    /// In its live row, as the full node.
    Node(Node),
    /// In its live row, as the stamp alone: the links are in the change's row.
    Stamp(Link),
    /// In its grave: the deletion's node.
    Grave(Node),
}

impl Last {
    /// The commit of the last change.
    pub fn commit(&self) -> u64 {
        match self {
            Last::Node(node) | Last::Grave(node) => node.commit,
            Last::Stamp(link) => link.commit,
        }
    }

    /// Whether the item's live row holds its value at `target`: the last
    /// change is a live row's, at or before `target`.
    pub fn is_live_at(&self, target: u64) -> bool {
        !matches!(self, Last::Grave(_)) && self.commit() <= target
    }
}

fn take<F>(inspect: &mut Option<F>) -> F {
    inspect.take().expect("inspected once")
}

/// The farthest link of `node` still after `target`, or `None` when its
/// previous change is not: then `node` is the first change after `target`.
fn jump(node: &Node, target: u64) -> Option<Link> {
    let after = |link: &Link| link.commit > target;
    let prev = node.prev.filter(after)?;
    Some(
        node.skips
            .iter()
            .rev()
            .flatten()
            .find(|l| after(l))
            .copied()
            .unwrap_or(prev),
    )
}

fn corrupt(table: Table, item: &[u8]) -> HistoryError {
    HistoryError::InvalidChain {
        table,
        key: item.to_vec(),
    }
}

/// `value << 1 | flag`: one bit more than a `u64`.
fn tagged(value: u64, flag: bool) -> u128 {
    u128::from(value) << 1 | u128::from(flag)
}

/// The value and flag of [`tagged`]; `None` if the value overflows a `u64`.
fn untagged(tagged: u128) -> Option<(u64, bool)> {
    Some((u64::try_from(tagged >> 1).ok()?, tagged & 1 == 1))
}

fn varint(out: &mut Vec<u8>, mut value: u128) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// A varint of at most [`MAX_VARINT`] bytes; `None` if truncated or longer.
fn read_varint(bytes: &mut &[u8]) -> Option<u128> {
    let mut value = 0;
    for shift in (0..MAX_VARINT * 7).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u128::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_point_before_blocks() {
        let mut node = Node::created(1);
        let mut all = vec![node.clone()];
        for commit in 2..600 {
            node = node.next(commit);
            all.push(node.clone());
        }
        for n in &all {
            for (skip, bits) in n.skips.iter().zip(LEVELS) {
                let block = n.commit >> bits << bits;
                let want = all
                    .iter()
                    .rev()
                    .find(|m| m.commit < block)
                    .map(|m| m.link());
                assert_eq!(*skip, want, "{} level {bits}", n.commit);
            }
            let mut bytes = Vec::new();
            n.encode(&mut bytes);
            assert_eq!(Node::decode(&bytes).unwrap().0, *n);
        }
    }

    /// Commits and gaps use the full `u64` range, and the encoding of a
    /// normal commit is unchanged by it.
    #[test]
    fn nodes_round_trip_in_the_full_u64_range() {
        for commit in [1, 1 << 62, 1 << 63, u64::MAX] {
            let mut nodes = vec![Node::created(commit)];
            if commit > 1 {
                nodes.extend([
                    Node::created(commit - 1).next(commit),
                    Node::created(0).next(commit),
                ]);
            }
            for node in nodes {
                let mut bytes = Vec::new();
                node.encode(&mut bytes);
                assert!(bytes.len() <= MAX_NODE_LEN);
                assert_eq!(
                    Node::decode(&bytes),
                    Some((node, &[][..])),
                    "commit {commit}"
                );
            }
        }
        let mut bytes = Vec::new();
        Node::created(63).encode(&mut bytes);
        assert_eq!(bytes, [127]);
    }

    /// A stamp after any bytes splits off from the end and round-trips in
    /// the full `u64` range; a commit below 64 takes one byte.
    #[test]
    fn stamps_parse_back_from_the_end() {
        for commit in [0, 63, 64, 300_000, 1 << 63, u64::MAX] {
            for created in [false, true] {
                let link = Link { commit, created };
                for prefix in [&[][..], &[0x00], &[0xff, 0x80], &[0x12; 40]] {
                    let mut row = prefix.to_vec();
                    link.encode_stamp(&mut row);
                    let len = Link::stamp_len(&row).unwrap();
                    assert_eq!(len, row.len() - prefix.len());
                    assert_eq!(Link::decode_stamp(&row[row.len() - len..]), Some(link));
                }
            }
        }
        let mut row = Vec::new();
        Link {
            commit: 63,
            created: true,
        }
        .encode_stamp(&mut row);
        assert_eq!(row, [127]);
        let mut overflow = vec![0x7f];
        overflow.extend([0xff; MAX_VARINT - 1]);
        for bad in [&[][..], &[0x80], &[0xff; 11], &overflow, &[0, 0]] {
            assert_eq!(Link::decode_stamp(bad), None, "{bad:?}");
        }
        assert_eq!(Link::stamp_len(&[0x01, 0xff, 0x80]), Some(3));
        assert_eq!(Link::stamp_len(&[0x80; 4]), None);
        assert_eq!(Link::stamp_len(&[]), None);
    }

    /// Truncated, overlong, overflowing or underflowing encodings decode to
    /// `None`, never a panic.
    #[test]
    fn malformed_nodes_do_not_decode() {
        let mut overflow = vec![0xff; MAX_VARINT - 1];
        overflow.push(0x7f);
        for bytes in [
            vec![],
            vec![0x80],
            vec![0xff; 11],
            overflow,
            // Commit 1, its previous change 5 commits before it.
            vec![2, 10, 0, 0, 0, 0],
            vec![2, 0, 0, 0, 0],
        ] {
            assert_eq!(Node::decode(&bytes), None, "{bytes:?}");
        }
        assert_eq!(parse_change(3, &[2, 0xff]), None);
        let grave = Node::created(1).next(3).grave();
        assert_eq!(Node::from_grave(&grave), Some(Node::created(1).next(3)));
        assert_eq!(Node::from_grave(&[&grave[..], &[0]].concat()), None);
    }

    /// `Log` reads a resolve takes for an item changed at every `every`-th
    /// commit, `distance` commits back from its last change, checking each
    /// pre-image: the commit of the last change at or before the target.
    fn reads(every: u64, changes: u64, distances: &[u64]) -> Vec<(u64, usize)> {
        use golemdb_storage::{MemoryStore, Store};
        let chains = Chains::new(Table("Log"), 0);
        let db = MemoryStore::new();
        let mut tx = db.begin_write().unwrap();
        let mut last: Option<Node> = None;
        for i in 1..=changes {
            let before = last.as_ref().map(|l| l.commit.to_be_bytes());
            let before = before.as_ref().map(|b| &b[..]);
            let node = (chains.append(&mut tx, b"k", last.as_ref(), i * every, before)).unwrap();
            last = Some(node);
        }
        tx.commit().unwrap();
        let head = last.unwrap();
        let read = db.begin_read().unwrap();
        (distances.iter())
            .map(|&distance| {
                let target = head.commit - distance;
                let mut lookups = 0;
                let value = chains
                    .resolve(
                        &read,
                        b"k",
                        Some(Last::Node(head.clone())),
                        target,
                        (&mut lookups, |lookups, _| {
                            *lookups += 1;
                            Ok::<_, HistoryError>(())
                        }),
                        |_, value| Ok(value.expect("a pre-image").to_vec()),
                    )
                    .unwrap();
                assert_eq!(
                    value,
                    (target / every * every).to_be_bytes(),
                    "target {target}"
                );
                (distance, lookups)
            })
            .collect()
    }

    /// A read of a busy item takes a bounded number of `Log` reads at any
    /// depth: under 50 here, at most about 75 by construction.
    #[test]
    fn deep_reads_of_busy_items_stay_bounded() {
        let dense = reads(1, 200_000, &[10, 100, 1_000, 10_000, 100_000, 199_990]);
        let sparse = reads(10, 100_000, &[100, 10_000, 100_000, 999_000]);
        for (distance, n) in dense.iter().chain(&sparse) {
            assert!(*n <= 50, "{n} Log reads to resolve {distance} commits back");
        }
    }

    /// The same for an item changed at every commit since commit 1, read
    /// back to almost its creation.
    #[test]
    fn hot_item_read_cost_does_not_grow_with_age() {
        let reads = reads(1, 43_210, &[10, 100, 1_000, 7_200, 43_200]);
        assert!(reads.iter().all(|&(_, n)| n <= 50), "{reads:?}");
    }

    /// Hops from the last change to the first change after the target, for
    /// an item changed every commit: none grows with the distance.
    #[test]
    fn hops_by_distance_stay_bounded() {
        let mut nodes = std::collections::HashMap::new();
        let mut node = Node::created(1);
        for commit in 2..=200_001u64 {
            node = node.next(commit);
            nodes.insert(commit, node.clone());
        }
        for back in [10u64, 100, 1_000, 10_000, 100_000, 199_999] {
            let target = 200_001 - back;
            let mut hops = 0;
            let mut at = node.clone();
            while let Some(hop) = jump(&at, target) {
                hops += 1;
                at = nodes[&hop.commit].clone();
            }
            assert_eq!(at.commit, target + 1);
            assert!(hops <= 50, "{hops} hops for {back} back");
        }
    }
}
