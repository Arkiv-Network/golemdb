//! Physical rows. A live cell's row is `value ‖ node ‖ node_len: u8`:
//! `value` is the encoding the trie commits to; `node` is the cell's last
//! change in its skip chain (see [`golemdb_history::Chains`]). Only `value` is
//! hashed. A deleted cell's live row goes; its grave (see
//! [`crate::grave_key`]) holds the deletion's node, as [`Node::grave`] encodes
//! it, so a later re-creation continues the same chain.

use golemdb_history::Node;

use crate::{CellError, Result};

const TRAILER: usize = 1;

/// The value and the encoded last change of a live row; a trailer that is
/// zero or overruns the row is corruption.
fn parts(row: &[u8]) -> Result<(&[u8], &[u8])> {
    let (body, &[len]) = row
        .split_last_chunk::<TRAILER>()
        .ok_or(CellError::Corruption("short row"))?;
    let at = (body.len().checked_sub(len as usize))
        .filter(|_| len > 0)
        .ok_or(CellError::Corruption("bad row trailer"))?;
    Ok(body.split_at(at))
}

/// Split a live row into its value and its last change.
pub fn split(row: &[u8]) -> Result<(&[u8], Node)> {
    let (value, node) = parts(row)?;
    match Node::decode(node) {
        Some((node, [])) => Ok((value, node)),
        _ => Err(CellError::Corruption("bad row node")),
    }
}

/// The value of a live row, without decoding its last change.
pub fn value(row: &[u8]) -> Result<&[u8]> {
    Ok(parts(row)?.0)
}

/// A live row holding `value` with `node` as its last change.
pub fn join(value: &[u8], node: &Node) -> Vec<u8> {
    let mut out = value.to_vec();
    node.encode(&mut out);
    out.push((out.len() - value.len()) as u8);
    out
}

/// The row of a cell created at `commit` holding `value`.
pub fn created(value: &[u8], commit: u64) -> Vec<u8> {
    join(value, &Node::created(commit))
}

/// The deletion's node a grave holds.
pub fn grave_node(row: &[u8]) -> Result<Node> {
    Node::from_grave(row).ok_or(CellError::Corruption("bad grave"))
}
