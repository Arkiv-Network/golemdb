use golemdb_merkle::{HashProvider, RootRef};
use golemdb_storage::WriteTransaction;

use super::Index;
use crate::{
    BitmapContainer, ContainerId, INDEX_TRIE_PATH_BYTES, IndexKey, IndexTerm, Result, history,
    index_trie::{ContainerEdit, IndexTriePath},
    key, row, tables,
};

/// Adds a record ID to a term's bitmap or removes it from that bitmap.
/// If a batch changes the same term and record ID more than once, the last change wins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostingChange {
    Add { term: IndexTerm, record_id: u64 },
    Remove { term: IndexTerm, record_id: u64 },
}

/// A [`PostingChange`] with its record ID split into its container ID and offset.
struct Posting {
    term: IndexTerm,
    container_id: ContainerId,
    offset: u16,
    present: bool,
}

impl Posting {
    /// What identifies a posting, without whether it is present.
    fn key(&self) -> (&IndexTerm, ContainerId, u16) {
        (&self.term, self.container_id, self.offset)
    }
}

impl From<PostingChange> for Posting {
    fn from(change: PostingChange) -> Self {
        let (term, record_id, present) = match change {
            PostingChange::Add { term, record_id } => (term, record_id, true),
            PostingChange::Remove { term, record_id } => (term, record_id, false),
        };
        let (container_id, offset) = ContainerId::split(record_id);
        Self {
            term,
            container_id,
            offset,
            present,
        }
    }
}

/// One net container change, as [`Index::apply`] reports it. Present payloads
/// are canonical nonempty Roaring bytes, without the container ID; `None`
/// means the container is absent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerValueChange {
    pub key: IndexKey,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
}

/// The result of applying a batch: the new root and actual term/container changes.
/// These changes become permanent only when the caller commits the transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexUpdate {
    pub root: RootRef<INDEX_TRIE_PATH_BYTES>,
    /// The terms whose postings changed, in term order.
    pub changed_terms: Vec<IndexTerm>,
    /// Actual changes only, ordered by complete IndexKey, once per container.
    pub changed_containers: Vec<ContainerValueChange>,
}

impl<H: HashProvider> Index<'_, H> {
    /// Apply postings with last-operation-wins semantics for each (term, ID).
    /// Coalesces containers, rewrites each changed container's row in place,
    /// and updates the trie once. The caller must supply the root matching this
    /// transaction's tables; each touched container is checked against it in
    /// that same trie update, but this is not a whole-index audit. New trie
    /// rows are stored under `commit`, the commit this batch publishes; a
    /// second batch at the same commit replaces rows, so only its root stays
    /// valid. A change to a container whose last change, its deletion
    /// included, is at `commit` or later fails with `NonIncreasingCommit`, and
    /// one whose last change row is missing from the history floor on (see
    /// [`Index::with_history_floor`]) with `MissingChange`.
    /// Each deleted container leaves a grave after every live row (see
    /// [`tables::INDEX`]).
    pub fn apply(
        &self,
        tx: &mut impl WriteTransaction,
        commit: u64,
        root: RootRef<INDEX_TRIE_PATH_BYTES>,
        changes: impl IntoIterator<Item = PostingChange>,
    ) -> Result<IndexUpdate> {
        let mut batch: Vec<_> = changes.into_iter().map(Posting::from).collect();
        // Stable sorting preserves input order for each posting. Do not include
        // `present` in the key: the final input operation determines membership.
        batch.sort_by(|a, b| a.key().cmp(&b.key()));
        batch.dedup_by(|later, earlier| {
            if later.key() == earlier.key() {
                // dedup_by keeps the earlier entry; copy the last operation into it.
                earlier.present = later.present;
                true
            } else {
                false
            }
        });
        let mut edits = Vec::new();
        let mut changed_terms = Vec::new();
        let mut changed_containers = Vec::new();
        for group in batch.chunk_by(|a, b| a.term == b.term) {
            let term = &group[0].term;
            let term_path = term.routing_path(self.hasher);
            let mut changed = false;
            for postings in group.chunk_by(|a, b| a.container_id == b.container_id) {
                let container_id = postings[0].container_id;
                let key = key::encode(term, container_id);
                let path = IndexTriePath::new(&term_path, container_id);
                // The row also stamps the container's last change.
                let (stored, stamp) = match tx.get(tables::INDEX, &key)? {
                    Some(value) => {
                        let (container, stamp) = row::split(&value)?;
                        (Some(container.to_vec()), Some(stamp))
                    }
                    None => (None, None),
                };
                let before = stored
                    .as_ref()
                    .map(|bytes| self.trie.leaf_hash(&path, bytes));
                let mut bitmap = match &stored {
                    Some(bytes) => BitmapContainer::decode(container_id, bytes)?,
                    None => BitmapContainer::empty(container_id),
                };
                let mut dirty = false;
                for posting in postings {
                    dirty |= if posting.present {
                        bitmap.insert(posting.offset)
                    } else {
                        bitmap.remove(posting.offset)
                    };
                }
                // Unchanged containers are still checked against the root.
                let mut after = before;
                if dirty {
                    changed = true;
                    let bytes = (!bitmap.is_empty()).then(|| bitmap.encode()).transpose()?;
                    after = bytes
                        .as_ref()
                        .map(|bytes| self.trie.leaf_hash(&path, bytes));
                    // The last change's links are in its `Log` row; a deleted
                    // container's node is in its grave. A container written
                    // again continues its chain, with an empty pre-image,
                    // and its grave goes.
                    let (last, grave) = match stamp {
                        Some(stamp) => {
                            let floor = self.history_floor;
                            let node = tables::INDEX_CHAINS.node(tx, &key, stamp, floor)?;
                            (Some(node), false)
                        }
                        None => {
                            let grave = history::grave(tx, &key)?;
                            let found = grave.is_some();
                            (grave, found)
                        }
                    };
                    let before = last.as_ref().map(|_| stored.as_deref().unwrap_or_default());
                    let node =
                        (tables::INDEX_CHAINS).append(tx, &key, last.as_ref(), commit, before)?;
                    match &bytes {
                        Some(bytes) => {
                            tx.put(tables::INDEX, &key, &row::join(bytes, node.link()))?;
                            if grave {
                                tx.delete(tables::INDEX, &key::grave_key(&key))?;
                            }
                        }
                        None => {
                            tx.delete(tables::INDEX, &key)?;
                            tx.put(tables::INDEX, &key::grave_key(&key), &node.grave())?;
                        }
                    }
                    changed_containers.push(ContainerValueChange {
                        key: IndexKey {
                            term: term.clone(),
                            container_id,
                        },
                        before: stored,
                        after: bytes,
                    });
                }
                edits.push(ContainerEdit {
                    path,
                    before,
                    after,
                });
            }
            if changed {
                changed_terms.push(term.clone());
            }
        }
        Ok(IndexUpdate {
            root: self.trie.set(tx, commit, root, edits)?,
            changed_terms,
            changed_containers,
        })
    }
}
