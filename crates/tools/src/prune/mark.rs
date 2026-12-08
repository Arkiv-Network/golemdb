use golemdb_branch::{CommitId, head_roots, read_head_state, read_roots};
use golemdb_cells::{CELL_BRANCH_DOMAIN, tables::CELL_TRIE};
use golemdb_index::{INDEX_BRANCH_DOMAIN, tables::INDEX_TRIE};
use golemdb_merkle::{
    BRANCH_SLOTS, BranchNodeCompact, HashProvider, MerkleError, RootRef, Trie, TrieTable,
};
use golemdb_pruning::Pruner;
use golemdb_storage::{ReadTransaction, Store, Table, WriteTransaction};

use super::{PruneError, Result, TrieReport, write::Writer};

/// Mark the rows the kept roots reach, listing in `Stale` those the head does not.
pub(crate) fn mark<H: HashProvider>(
    store: &impl Store,
    marks: &impl Store,
    pruner: &Pruner,
    batch_rows: usize,
    hasher: &H,
) -> Result<TrieReport> {
    let read = store.begin_read()?;
    let head = read_head_state(&read)?;
    head_roots(&read, &head, hasher)?;
    let head = head.commit_id.get();
    let mut out = Writer::new(marks, batch_rows)?;
    if !out.tx().is_empty()? {
        return Err(PruneError::MarksNotEmpty);
    }

    let cells = Marker::new(&read, CELL_TRIE, CELL_BRANCH_DOMAIN, hasher);
    let index = Marker::new(&read, INDEX_TRIE, INDEX_BRANCH_DOMAIN, hasher);
    let mut report = TrieReport {
        earliest: head,
        ..TrieReport::default()
    };
    // Newest first: the first root to reach a row is the last that did.
    let mut newer = head;
    for commit in (pruner.cutoff(head)..=head).rev() {
        let Some(roots) = read_roots(&read, CommitId::new(commit))? else {
            continue;
        };
        let superseded_at = (commit != head).then_some(newer);
        cells.mark(&mut out, pruner, roots.state, superseded_at, &mut report)?;
        index.mark(&mut out, pruner, roots.index, superseded_at, &mut report)?;
        report.earliest = commit;
        newer = commit;
    }
    out.finish()?;
    Ok(report)
}

struct Marker<'a, T, H: HashProvider, const N: usize> {
    tx: &'a T,
    table: Table,
    domain: u8,
    trie: Trie<'a, H, N>,
    hasher: &'a H,
}

impl<'a, T: ReadTransaction, H: HashProvider, const N: usize> Marker<'a, T, H, N> {
    fn new(tx: &'a T, table: TrieTable, domain: u8, hasher: &'a H) -> Self {
        Self {
            tx,
            table: table.table(),
            domain,
            trie: Trie::new(table, domain, hasher),
            hasher,
        }
    }

    /// Mark the rows `root` reaches, listing them at `superseded_at`.
    fn mark<S: Store>(
        &self,
        out: &mut Writer<'_, S>,
        pruner: &Pruner,
        root: RootRef<N>,
        superseded_at: Option<u64>,
        report: &mut TrieReport,
    ) -> Result<()> {
        let mut stack = vec![(root, Vec::new())];
        while let Some((root, route)) = stack.pop() {
            let RootRef::Branch(branch) = root else {
                continue;
            };
            let key = self.trie.node_key(branch.commit, &route);
            if out.tx().get(self.table, &key)?.is_some() {
                continue;
            }
            let node = self
                .tx
                .get(self.table, &key)?
                .ok_or(PruneError::MissingRow {
                    table: self.table.0,
                    commit: branch.commit,
                })?;
            let node = BranchNodeCompact::<N>::decode(&node)?;
            if node.hash(self.domain, self.hasher) != branch.hash {
                return Err(MerkleError::HashMismatch.into());
            }
            out.put(self.table, &key, &[])?;
            report.kept += 1;
            if let Some(commit) = superseded_at {
                pruner.register_tries(out.tx(), commit, [(self.table, &key[..])])?;
                out.wrote()?;
                report.listed += 1;
            }
            push_children(&mut stack, &route, &node);
        }
        Ok(())
    }
}

fn push_children<const N: usize>(
    stack: &mut Vec<(RootRef<N>, Vec<u8>)>,
    route: &[u8],
    node: &BranchNodeCompact<N>,
) {
    let base = [route, &node.unpack_prefix()].concat();
    for slot in 0..BRANCH_SLOTS as u8 {
        if let Some(child) = node.child(slot) {
            stack.push((child, [&base[..], &[slot]].concat()));
        }
    }
}
