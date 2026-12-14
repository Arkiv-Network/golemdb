use golemdb_merkle::HashProvider;

use crate::index_trie::IndexTrie;

mod reader;
mod writer;

pub use reader::{IndexReader, term_exists};
pub use writer::{ContainerValueChange, IndexUpdate, PostingChange};

/// Index operations over caller-owned transactions. Use the same hash provider
/// and snapshot for the tables, the trie, and the supplied root. Errors during
/// `apply` require aborting the transaction. Publish roots only on commit.
pub struct Index<'h, H: HashProvider> {
    hasher: &'h H,
    trie: IndexTrie<'h, H>,
    history_floor: u64,
}

impl<'h, H: HashProvider> Index<'h, H> {
    /// Index operations over a store with complete history: `apply` refuses a
    /// container whose last change row is missing.
    pub fn new(hasher: &'h H) -> Self {
        Self {
            hasher,
            trie: IndexTrie::new(hasher),
            history_floor: 0,
        }
    }

    /// The same operations over a store whose history floor is `floor`: a
    /// container's last change before it is taken without links, its change
    /// row unread, as it may be pruned (see [`golemdb_history::Chains::node`]).
    pub fn with_history_floor(self, floor: u64) -> Self {
        Self {
            history_floor: floor,
            ..self
        }
    }
}
