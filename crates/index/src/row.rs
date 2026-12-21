//! Physical rows: `container ‖ stamp`. `container` is the encoding the trie
//! commits to; the stamp names the container's last change, its commit and
//! whether it created the container, and parses back from the row's end (see
//! [`Link::encode_stamp`]). That change's links are in its `Log` row. Only
//! `container` is hashed. A deleted container's grave (see
//! [`crate::grave_key`]) holds the deletion's node, as [`Node::grave`] encodes
//! it, so a later re-creation continues its chain.

use golemdb_history::{Link, Node};

use crate::{IndexError, Result};

/// The container and the encoded stamp of a live row; a row that does not end
/// in a stamp is corruption.
fn parts(row: &[u8]) -> Result<(&[u8], &[u8])> {
    let len = Link::stamp_len(row).ok_or(IndexError::Corruption("short row"))?;
    Ok(row.split_at(row.len() - len))
}

/// Split a live row into its container and its last change's stamp.
pub fn split(row: &[u8]) -> Result<(&[u8], Link)> {
    let (value, stamp) = parts(row)?;
    let stamp = Link::decode_stamp(stamp).ok_or(IndexError::Corruption("bad row stamp"))?;
    Ok((value, stamp))
}

/// The container of a live row, without decoding its stamp.
pub fn value(row: &[u8]) -> Result<&[u8]> {
    Ok(parts(row)?.0)
}

/// A live row holding `value` whose last change is `stamp`.
pub fn join(value: &[u8], stamp: Link) -> Vec<u8> {
    let mut out = value.to_vec();
    stamp.encode_stamp(&mut out);
    out
}

/// The row of a container created at `commit` holding `value`.
pub fn created(value: &[u8], commit: u64) -> Vec<u8> {
    join(
        value,
        Link {
            commit,
            created: true,
        },
    )
}

/// The deletion's node a grave holds.
pub fn grave_node(row: &[u8]) -> Result<Node> {
    Node::from_grave(row).ok_or(IndexError::Corruption("bad grave"))
}
