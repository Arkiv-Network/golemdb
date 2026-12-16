use golemdb_storage::Table;

/// Where one trie's branch rows live: a table and the kind byte their keys
/// carry after the writing commit, `commit ‖ kind ‖ route` (see
/// [`golemdb_storage::log_key`]), so the table can hold other kinds of rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrieTable {
    table: Table,
    kind: u8,
}

impl TrieTable {
    /// A trie whose rows are the `kind` rows of `table`.
    pub const fn new(table: Table, kind: u8) -> Self {
        Self { table, kind }
    }

    /// The physical table, for reading or writing its rows directly.
    pub const fn table(self) -> Table {
        self.table
    }

    /// The byte after the commit in each of this trie's row keys.
    pub const fn kind(self) -> u8 {
        self.kind
    }
}
