# Live/Log

This document describes the live/log storage layout. It covers what changes from `main`, why, what it costs,
and what stays the same. `golemdb-design.md` still describes `main`'s layout.

## Summary

Storage is split in two:
- **Live rows** in `Cell` and `Index`: the current state, as on `main`. Each live row also carries the item's
  newest change: a cell row its chain node, a container row a stamp naming it. A deleted item leaves a grave,
  a row with its deletion's change and no data, in a region after every live row.
- **`Log`**, an ordinary table keyed by commit: everything else a commit writes, in one contiguous region per
  commit. That is the pre-image and links of each change, the commit's trie branches and its roots.

A commit writes its region once. Pruning deletes a region's rows in key order: its history once the floor has
passed it, its trie rows once no retained root reaches them. Expired graves are swept in key order.

This replaces 8 of `main`'s tables:
- the per-item history bitmaps (`CellHistory`, `IndexHistory`);
- the pre-image tables (`CellChangeSet`, `IndexChangeSet`);
- the trie tables (`CellTrie`, `IndexTrie`);
- `Stale` and `Roots`.

So the change reaches beyond history: tries, roots and pruning move into `Log` too.

Each item's changes form a skip chain. The newest change's node rides in the item's live row, and older changes
are `Log` rows that point back with skip links. A read at a past commit starts at the live row and follows the
chain into `Log`. Trie rows that newer commits still reach are rolled forward, so old regions can be dropped
whole instead of row by row through `Stale`.

The layout uses 4 tables instead of 11. It keeps the same tries, hashes, roots and proofs, and gives the same
results.

## Layout

### `main`

| Table | Key | Value |
|---|---|---|
| `Cell` | `record_id ‖ name` | value |
| `CellHistory` | `record_id ‖ name` | the commits that changed the cell (Roaring) |
| `CellChangeSet` | `commit ‖ record_id ‖ name` | pre-image (empty: absent) |
| `CellTrie` | `commit ‖ route` | branch |
| `Index` | `termKey ‖ hi48` | Roaring container |
| `IndexHistory` | `termKey ‖ hi48` | the commits that changed the container (Roaring) |
| `IndexChangeSet` | `commit ‖ termKey ‖ hi48` | pre-image (empty: absent) |
| `IndexTrie` | `commit ‖ route` | branch |
| `Stale` | `commit ‖ table ‖ key` | empty: a trie row superseded at `commit` |
| `Roots` | `commit` | the commit's two roots, `hash ‖ commit` each |
| `Superblock` | name | `head`, `history_floor` |

Reading an item at commit T takes two lookups:
1. Decode the item's history bitmap and find its first change after T.
2. Read that change's pre-image, or read the live row if nothing changed after T.

Writing a change rewrites the item's bitmap, which is one random page per changed item, and appends a
pre-image row.

Trie branches are appended under their commit and never overwritten. A branch stores its hash payload, then
each leaf child's full path, then each branch child's commit as 8 bytes. With a window, each commit lists the
trie rows it supersedes in `Stale`. Once the superseding commit leaves the window, those rows are deleted one
by one, in batches. `Roots` rows outside the window are dropped. Pre-images outside the window are deleted in
batches too, each also removed from its item's bitmap, and the history floor follows the newest one deleted.

The public API reads a record at a past commit with `get`, within `max(head − window, history floor)`. Queries
and counts serve the head. The engine's historical readers (`CellReader::at`, `IndexReader::at`) also scan at a
past commit: they merge live and history rows lazily and report each step for metering. Every user record also
has an indexed `#is_live` cell, whose term lists the live records for `NOT`.

### Live/Log

| Table | Key | Value |
|---|---|---|
| `Cell` | live: `record_id ‖ name` | `value ‖ node ‖ len` |
| | grave: `0xFF ‖ record_id ‖ name` | the deletion's node |
| `Index` | live: `termKey ‖ hi48` | `container ‖ stamp` |
| | grave: `0xFF ‖ termKey ‖ hi48` | the deletion's node |
| `Log` | `commit ‖ kind ‖ rest` | by kind, below |
| `Superblock` | name | `head`, `history_floor`, `history_drop`, `trie_floor`, `cell_sweep`, `index_sweep` |

`Log` kinds, in key order within a commit:

| Kind | Rest | Value |
|---|---|---|
| 0, cell change | `record_id ‖ name` | `links ‖ pre-image` |
| 1, container change | `termKey ‖ hi48` | `links ‖ pre-image` |
| 2, roots | — | the commit's two roots, `hash ‖ commit ‖ reach` each |
| 3, cell trie | route | compact branch |
| 4, index trie | route | compact branch |

- **Skip chain node:** a change's commit, whether it created the item, a link to the item's previous change,
  and one skip link per level.
  - **Skip links:** at every power of 4 from 2^2 to 2^24 commits, 12 levels, each links to the item's last
    change before the start of the node's aligned block at that level.
  - **Encoding:** links are varint gaps, and a link that repeats the one before costs 1 byte.
  - **Derivation:** a node's links derive from the previous node alone, so a write never searches.
  - **First creations** write no `Log` row: the next change's link records that its target created the item.
    Rewind would need creation rows, added with it: a diff of the tries can't find new containers.
  - **Walks never read at or below T:** each link carries its target's commit, so a read at T follows only links
    to changes after T. Rows below the history floor are never read, so a missing row at or above the floor
    is corruption, not pruning.
- **Live rows** keep the newest node with the data:
  - a cell row carries its whole node, with a length byte;
  - a container row carries only a stamp, the last change's commit and creation flag: about 3 bytes, 4 past
    2^20 commits. That change's links are in its `Log` row, so an index change reads it. If that change is below
    the history floor, the row isn't read and the new node starts without links: no read at or after the floor
    follows a link below it. A snapshot importer that ships no `Log` regions rewrites live rows' nodes and
    stamps without links, since a stamp at any commit from the floor on needs that commit's row.

  Only `value` and `container` are hashed.
- **Graves:** deleting an item removes its live row and writes a grave holding the deletion's node. The
  deletion's change row holds the last value. A re-creation while the grave exists removes it and continues the
  same chain, with a change row whose pre-image is empty. Once the sweep has removed an expired grave, a
  re-creation is a first creation. Each table keeps its graves in one region after every live key, behind a
  `0xFF` byte that no live key starts with:
  - **In `Cell`:** `0xFF ‖ record_id ‖ name`. A live key starts with its record ID, and record allocation
    refuses IDs from `0xFF·2^56` up.
  - **In `Index`:** `0xFF ‖ termKey ‖ hi48`. No term key starts with `0xFF`: a term starts with its attribute
    name, names are valid UTF-8, which never contains `0xFF`, and raw-name cells are never indexed.

  The graves of a record, or of a range of terms, are the same key range behind `0xFF`, so historical reads
  merge two lazy cursors. A walk over every live row of a table stops at the first `0xFF` key.
- **Trie paths and leaves are unchanged:** the cell route is `record_id ‖ H(record_id ‖ name)` and the index
  route is `H(term) ‖ hi48`. Leaves are recomputed from live rows, as on `main`.
- **Compact branches:**
  - Each branch stores its hash payload.
  - Each leaf child's path drops the bytes that the route, prefix and slot already give.
  - Each branch child stores its commit as a varint of `row commit − child commit`, and its reach as a varint
    of `child commit − reach`. A child's reach is the oldest commit of any row in its subtrie.

  Only the hash payload is hashed.

#### A read at T, step by step

Take one cell changed at commits 3 (its creation), 9, 14, 21, 30 and 70. Each change but the creation has a
`Log` row keyed `commit ‖ 0 ‖ record_id ‖ name`, holding its links and its pre-image, the value before it. The
live row holds the value set at 70 and change 70's node. A node's skip at a level is the last change before the
start of its aligned block: 30's 16-commit block starts at 16, and the change before that is 14. The levels from
256 commits up are empty here:

| Change | Node in | Previous | 4-commit skip | 16-commit skip | 64-commit skip |
|---|---|---|---|---|---|
| 3, creation | no row: links to it carry the creation flag | — | — | — | — |
| 9 | `Log` row 9 | 3 | 3 | — | — |
| 14 | `Log` row 14 | 9 | 9 | — | — |
| 21 | `Log` row 21 | 14 | 14 | 14 | — |
| 30 | `Log` row 30 | 21 | 21 | 14 | — |
| 70 | `Log` row 70 and the live row | 30 | 30 | 30 | 30 |

A read at T = 10 looks for the first change after T, whose pre-image is the value at T:

1. The live row's change, 70, is after 10. Its node is in the live row, so this step reads nothing. Every link
   points to 30, which is after 10: go to 30.
2. Read `Log` row 30. Its links after 10 are 21 and 14: take the farthest, the 16-commit skip to 14.
3. Read `Log` row 14. Its previous change, 9, is at or before 10, so 14 is the first change after 10, and its
   pre-image, the value set at 9, is the value at 10. That's two `Log` reads, against three following only the
   previous links.

Other outcomes:

- **Unchanged since T:** the live row's change is at or before T, so it holds the value at T: no `Log` read.
- **Before the creation:** at T = 1 the walk reads rows 30, 14 and 9, and 9's previous link is the creation at
  3, after T: the cell was absent. The creation has no row to read.
- **An empty pre-image** means absent at T: that change re-created the item over its grave.
- **Deleted items** start from the grave's node the same way, and a deletion at or before T means absent.
- **Containers:** the live `Index` row holds only the stamp 70, so the walk first reads `Log` row 70 for its
  links: one read more.
- **Charges:** each `Log` read is one lookup, authorized before it happens. A T below the history floor is
  refused before the walk starts.

### Key changes

A row's physical key is where MDBX stores it. Its logical key is its trie path, which is what the roots
commit to. No logical key changes.

#### `Cell`

| | `main` | Live/Log | Why |
|---|---|---|---|
| Rows | live cells | live cells, then the graves of all records | Head reads never meet a grave. All graves share one region, so pruning sweeps them in key order instead of deleting each on its own page. |
| Physical key | `record_id ‖ name` | live: unchanged; grave: `0xFF ‖ record_id ‖ name` | A record's graves are its key range behind `0xFF`, so a historical record scan merges two lazy cursors, as index scans do. |
| Value | value | `value ‖ node ‖ len` | A read at T with no change since T stops at the live row. A write builds the next node without reading anything else. |

#### `Index`

| | `main` | Live/Log | Why |
|---|---|---|---|
| Rows | live containers | live containers, then the graves of all terms | Head index scans span terms, so graves sort after every live key. Range, prefix and exists scans stay within their attribute and never reach a grave, so their charges cover their work. |
| Physical key | `termKey ‖ hi48` | live: unchanged; grave: `0xFF ‖ termKey ‖ hi48` | The graves of a range of terms are the same range behind `0xFF`, so historical scans merge two lazy cursors. |
| Value | Roaring container | `container ‖ stamp` | The full node would make rows larger, and head range scans read many small containers: with nodes in the row, expiry ranges ran at 0.91×. The stamp keeps rows close to `main`'s size. |

#### `Log`

| | `main` | Live/Log | Why |
|---|---|---|---|
| Change history | `CellHistory[key]` bitmap rewritten per change, plus `CellChangeSet[commit ‖ key]` | `Log[commit ‖ 0 ‖ key]`: links and pre-image; nothing for first creations | Recording a change is an append into the commit's own region, with no per-item row to rewrite. The same applies to containers (kind 1). |
| Trie branches | `CellTrie[commit ‖ route]`, `IndexTrie[commit ‖ route]` | `Log[commit ‖ 3 or 4 ‖ route]`, compact | Still appended under their commit. Compact rows drop the path bytes the route gives and store commits as small gaps. The reach makes the roll and the range drop possible. |
| Roots | `Roots[commit]`, `hash ‖ commit` | `Log[commit ‖ 2]`, `hash ‖ commit ‖ reach` | A commit's roots go with its history. The reach says how far back the commit's tries go. |
| Superseded trie rows | `Stale[commit ‖ table ‖ key]` | none | Rolling makes old commits' trie rows droppable as ranges. |

Each commit writes one contiguous region of `Log`. Within it, each kind's rows are contiguous too, so pruning
deletes ranges.

### Code

The main changes, against `main`:

- `crates/history`: `chain.rs` (skip chains: nodes, stamps, append, walk, resolve) replaces `history.rs` and
  `commits.rs` (bitmaps and change sets). `read.rs`: a historical read reports `Lookup` and `Advance` steps
  only; there is no `CommitSet` step.
- `crates/storage`: `Log`, its kinds and its key codec (`commit ‖ kind ‖ rest`).
- `crates/cells`:
  - `row.rs`: live rows and graves;
  - `key.rs`: grave keys and `RECORD_ID_END`;
  - `cells.rs`, `history.rs`: writes with chains and graves, reads at T;
  - `scan.rs`: live-row scans, and a historical record scan that merges the record's live rows with its
    graves, two lazy cursors on `Cell`.
- `crates/record/src/state.rs`: record allocation refuses IDs from `RECORD_ID_END` up.
- `crates/index`:
  - `row.rs`: stamps;
  - `key.rs`: grave keys;
  - `index/reader.rs`, `index/writer.rs`: point reads at T, and writes with chains and graves;
  - `scan.rs`, `confined.rs`, `history.rs`: historical term scans and confined reads merge the live range with
    the same range of graves.
- `crates/merkle`:
  - `node.rs`: compact branches with child reaches;
  - `trie.rs`: roots with reach, and the roll;
  - `table.rs`: a trie table is a `Log` kind.
- `crates/pruning`:
  - `tries.rs`: the roll and the trie drop, which replace `Stale`;
  - `history.rs`: the history floor, and the history and roots drop;
  - `graves.rs`: the grave sweep;
  - `floor.rs`: the floor, the drops' positions, and the trailing delete the drops and the sweep use;
  - `roots.rs`: the roots row, moved from `branch`;
  - `lib.rs`: `MAX_BATCH_ROWS`, `MIN_BATCH_ROWS`, the budget every pruning job takes, and `MIN_ROLL_AGE`.
- `crates/branch`: the commit path rolls and sweeps graves instead of registering and sweeping `Stale`, and
  traces how far back the head's tries reach. Scans and overlays read live rows through `cells`.
- `crates/record/src/read_metering.rs`: historical reads charged per change row (see
  [Trade-offs](#trade-offs)).
- `crates/api`: the new on-disk format; open-time key and value limits for `Log` keys and chain nodes.

Production code grows by 588 lines (+3.7%), not counting comments: pruning +207, merkle +159, cells +110,
history +81, storage +22, the rest +9.

## Why

### Where `main` spends pages

These are cold page-probe figures for one churn commit at a 384 MiB cap (see the
[appendix](#appendix-benchmarks)):

| | Pages written | Pages read | Trie tables (written / read) | History bitmaps (written / read) |
|---|---|---|---|---|
| `main`, no window | 8.0k | 8.9k | 1.0k / 3.7k | 3.2k / 2.7k |
| `main`, 100-commit window | 14.2k | 19.4k | 6.5k / 12.7k | 3.5k / 3.0k |

- **History:** about 3.2k pages written and 2.7k read per commit go to rewriting each changed item's bitmap.
  Bitmaps are keyed by item, so the changed items' pages are spread over the whole table. Pre-images, appended
  by commit, cost about 0.45k pages written and almost no reads.
- **Window:** trie tables go from 1.0k to 6.5k pages written and from 3.7k to 12.7k read. Almost all of that is
  deleting superseded trie rows one by one (about 17k a commit) from old pages.
- **Updating the trie** costs the same in both layouts: each commit reads and rewrites the branches on its
  changed paths.

### The fix, in four parts

1. **Skip chains (history):** recording a change appends one row to the commit's region instead of rewriting a
   per-item row. A read at T starts at the live row: it takes 0 hops if nothing changed since T, at most 3
   hops per level: 12 up to 256 commits back and 36 up to 2^24 commits back, plus one per 2^24 commits beyond.
2. **One commit-keyed `Log`:** history, trie branches and roots of a commit share one region. Writes are
   appends, and pruning deletes ranges.
3. **Graves at the end of each table:** one rule for every deleted cell and container: its grave sorts after
   every live key. Head reads never meet one, historical reads merge them in, and pruning sweeps them in key
   order.
4. **Rolling trie (with a window):**
   - Commit h copies under itself every trie row older than `h − A + 1` that its tries still reach, with the
     branches above it, the oldest rows first. A copy keeps its hash payload and re-encodes its child commits
     against its new row commit. The roll age `A` is the window, at least 100 commits. Child reaches lead the
     walk straight to those rows.
   - Once the roll has caught up, the tries of a retained commit T reach nothing before `T − A + 1`. A
     commit's trie rows are deleted once no retained root reaches them, trailing in key order.
   - Hashes and roots don't change, only where rows are stored.
   - Without a window nothing rolls and no trie row is dropped, as on `main`.

**Roll age.** The roll age trades copy work against disk. A still-reached row no commit rewrites is copied
once per `A` commits, so the roll copies about the still-reached trie rows divided by `A` per commit. Each copy
stays about a window after the next one is made, so such a row has about `1 + window / A` copies on disk, and
the tries keep the rows commits write over about the window plus `A` commits. On a large state, the roll age
that minimises disk is above the window. The roll age is the window, at least `MIN_ROLL_AGE` (100 commits),
and the roll copies at most a quarter of its budget, about half the trie rows the commit wrote. The roll age in
effect is the larger of `A` and the still-reached trie rows divided by that: `A` under a long window, older on
a large trie under a short one. With the full budget, light commits on a large state copied twice the trie rows
they wrote and the roll still fell behind. A fixed older age, such as 8 windows, did about as well there, but
under a long window, where the roll is cheap anyway, it keeps 9 windows of trie rows instead of 2
([Writes](#writes)). Correctness doesn't depend on it.

**Budgets.** The roll, the history and trie drops and the grave sweep each take one budget: twice the rows of
that kind the commit wrote itself (for the trie drop, also those it rolled), at least `MIN_BATCH_ROWS` (1,024)
and at most `MAX_BATCH_ROWS` (40k); the roll takes a quarter of its own. Work follows activity, and the minimum
lets light commits catch up. The budget is a cap: a commit copies or visits only what is due, so a caught-up
roll costs nothing extra. A large or long-lived database doesn't stay caught up: `#roots` alone adds a cell
every commit and is never pruned, so the still-reached rows keep growing until the roll is capped. Its cost then
follows the state's size, where `main`'s `Stale` sweep follows activity.
- **Roll:** it keeps up while the still-reached trie rows divided by the roll age fit the budget. Past it, the
  roll is capped: every commit, even an empty one, copies up to its budget, up to about half the still-reached
  trie rows stay on disk as extra, and the commit path traces how far back the head's tries reach. Each pass
  takes the oldest rows first, so the reach always advances. On a large trie under a short window, this is the
  rule.
- **Catch-up:** after a bulk load, or when a window is switched on, no old trie region can be dropped until the
  roll has copied every row the head still reaches, which can be most of the trie, 256 rows per light commit.
  Until then those rows stay on disk.

**Pruning history and graves.** The history floor moves to `head − window` at once and never goes back. The
rows below it go after it: each commit deletes change and roots rows in key order from `history_drop`, and
trie rows below the reach of the roots at the floor from `trie_floor`, each within its budget, so a huge
commit's rows go over several commits. Nothing reads below the floor, so a half-deleted commit is harmless.
Each commit also sweeps each table's graves in key order from where its last sweep stopped, and deletes those
whose deletion is below the floor. A grave holds its deletion's commit, so the sweep reads no `Log` row. The
sweep runs about twice as fast as graves arrive, so in steady state an expired grave lives about two windows
at most. After a bulk deletion, light commits sweep 1,024 graves each until the sweep has passed them. An
expired grave is harmless: every readable commit sees its item as absent either way. Without a window nothing
expires, and the sweep doesn't run.

### Alternatives considered

- **`main` with its commit-keyed tables merged into one `Log`:** −12 / −18% writes. The bitmaps stay,
  and so does their random page per item.
- **Lists embedded in live rows:** bounded rows need a cap, which splits an item's history between
  its live row and a side table.
- **Skip chains with `Stale`:** fastest warm under a window, but 16% slower than `main` cold at
  384 MiB, because `Stale` deletes land on uncached pages.
- **Index graves after each term's live containers:** deletes land on pages the commit already
  touches, but head range, prefix and exists scans step over every grave in their range. No charge
  covers that work, and it grows with retained deletes.
- **Cell graves after each record's live cells:** a deletion's grave stays on its record's pages,
  but pruning then deletes each expired grave on its own page: about 1.2k pages written and 1.1k
  read per commit under a 100-commit window. Cell names that start at `0xFE` or above also need an
  escape byte. The region at the end runs 3% faster warm and 7% faster cold under that window, and
  3% slower warm and 1% slower cold without one.
- **Graves in their own tables (6 tables):** index graves in their own table bench level with the
  `0xFF` region, for one more table.
- **A fixed roll budget of 40k rows:** a commit copies the same rows whatever it wrote, so light
  commits on a 3M-record state ran 3.8× slower.
- **Trie rows in a ring of per-epoch tables, each cleared whole:** clearing a table reads only its
  branch pages, where a range delete reads every leaf it frees (about 1.5k pages per commit under
  a 100-commit window). But each trie read first finds its epoch's table, and up to two epochs of
  extra rows stay on disk: +7% warm, +2% cold and +18% disk.
- **Trie subtries inside records rebuilt from cells:** a further −18% cold and −19% disk, but it
  doubles cell proof cost (about 20 rows instead of 9) and adds a concept to the trie.
- **Route-keyed trie tables:** superseded rows sit next to their successors, but each commit's
  ~16k trie rows land on their own pages: +216% pages.
- **An authenticated log without tries:** roots depend on history. **Deletion vectors:** head
  ranges as slow as 0.53×.

## What stays the same

- **Roots:** byte-identical to `main`'s. Child commits, reaches and leaf paths are routing data outside the
  hash.
- **Proofs:** the same tries, walked from the requested commit's root. A proof generator and an independent
  verifier checked every required proof statement at every retained root, on memory and MDBX:
  - cells present and absent;
  - whole-record completeness;
  - `#recordKeys` bindings;
  - index containers;
  - a commit's roots via `#roots`.

  A cell proof reads about 9 rows.
- **Results:** byte-identical to `main`'s on MDBX and memory. That covers `get` at past commits, reads and
  scans at past commits through the engine's historical readers, queries (including `NOT`) at the head and at
  past commits, and receipts. The one exception is historical-read charges (see [Cons](#cons)).
- **API:** unchanged. `get` reads any commit in the supported interval, and queries and counts serve the head.
- **Readable commits:** a commit is readable within `max(head − window, history floor)`. Every commit in that
  interval keeps its roots row and every trie row its roots reach. Pruning drops a commit's roots row with its
  history, after the floor has passed it.
- **Atomicity:** history, trie rows, roots, rolling and pruning are all written in the commit's transaction.
- **Write and head-read metering:** unchanged.

| Concern | `main` | Live/Log |
|---|---|---|
| Read one item at T | one history lookup and bitmap decode, growing with the item's retained changes, plus one pre-image | the live row (or grave); 0 hops if unchanged since T; at most 36 hops up to 2^24 commits back; the last hop's row holds the pre-image |
| Record one change | rewrite the item's bitmap, growing with its retained changes, plus one pre-image row | one `Log` row (links and pre-image), appended; none for a creation |
| Deleted item at T | bitmap and pre-image | grave and chain |
| Head scan past deleted items | nothing to skip | nothing to skip: graves sort after every live key |
| Remove old trie rows | one delete per superseded row, on old pages | deletes in key order behind the reach, a budget per commit; rolling copies about the still-reached rows divided by the window per commit |
| Prune history | not done | deletes in key order behind the floor, a budget per commit; expired graves swept in key order |

## Trade-offs

### Pros

- **4 tables instead of 11,** and one storage pattern (append per commit, drop by range) instead of four
  (bitmaps, pre-image tables, versioned tries, `Stale`).
- **Faster commits without a window:** −18% warm and −23% cold on churn, −35% and −42% on creates only.
- **Faster commits under a 100-commit window:** −7% warm and −57% cold by median, −24% and −54% by mean, with
  46% fewer pages written and 55% fewer read cold. There are no periodic GC spikes: the live/log mean is
  within 1% of its median, while `main`'s is 22% above it warm. Under a 10-commit window, −34% warm by median,
  with half the disk.
- **Large state:** light commits on 3M records run level with `main` under a 100-commit window. Under a
  1,000-commit window they run 49% faster, in a run that ends within a window of the load.
- **Faster historical reads:** under a 100-commit window, 1.30× cold and 1.18× warm 10 commits back, 1.11× and
  1.12× 100 commits back. Without a window, 1.26–1.42× cold and 1.17–1.18× warm.
- **Head reads level warm, faster cold:** 1.01× warm and 1.06× cold under a window, 1.05× and 1.23× without.
- **Smaller database on churn:** −15% without a window, −29% with one. With 3M records it is larger (see
  [Cons](#cons)).
- **History pruning comes with it:** dropping a commit range removes its history and roots, and a sweep removes
  expired graves.

### Cons

- **New on-disk format.** Roots and proofs are unchanged.
- **More code:** +3.7% (588 lines), mostly in pruning, merkle, cells and history. It also has more invariants,
  all covered by tests:
  - the hop bound, which historical metering relies on;
  - child reaches never above the oldest row under them, which the trie drop relies on (a reach too low only
    keeps rows longer);
  - grave keys never colliding with live ones;
  - every readable commit keeping its roots row and every trie row its roots reach.
- **About two windows of trie rows:** under a window, the tries keep the still-reached trie rows `R`, the rows
  commits write over about the window plus the roll age (two windows from 100 commits up), and copies. `main`
  keeps `R` and one window of superseded rows. A row no commit rewrites has about `1 + window / A` copies (see
  [Roll age](#the-fix-in-four-parts)), two with the roll age at the window. On a large state with light commits,
  where most of the trie is such rows, that comes close to `R` extra while the roll keeps up. When the budget
  caps the roll, its age grows and about `R / 2` extra rows stay. Either way the excess grows with the trie
  itself. 20k light commits ending in 5k mixed ones leave the database 8% larger than `main`'s under a
  1,000-commit window. With the full budget, with 3M records, it was 12% larger under a 100-commit window. After
  a bulk load, the load's trie rows stay until the roll has caught up: with the full budget, 41% larger under a
  1,000-commit window, in a run that ends within a window of the load.
- **Historical-read charges change.** `main` charges one `read.commit_set` plus the encoded bytes per history
  bitmap. Chains have no bitmap. Instead:
  - each `Log` row a chain walk reads costs one `read.cell`;
  - `Cell` lookups (the live row, then the grave) and cursor steps cost what they cost on `main`.

  Point-read charges are bounded by the hop bound: a point read's worst case follows from `head − T` alone, at
  most 12 `Log` reads up to 256 commits back for a cell, and 13 for a container, whose live row holds only a
  stamp, so its walk first reads the newest change's row for the links. It no longer grows with retention. A
  re-creation over an expired grave the sweep hasn't reached continues its chain, so a read before it costs one
  `Log` read more than after the sweep. Historical scans, including a full-record `get` at a past commit, step
  over graves of recent deletions and expired ones the sweep hasn't reached, so their charges also depend on how
  far the sweep has got. D6.2 already lets retained rows change step counts, and an unswept grave is a retained
  row. Over the differential test's reads, historical scans total 53.0M against 60.3M on `main`, and point reads
  37.1M against 38.5M. Historical index term scans read 4.5× more change rows (110k `Log` lookups against 24k
  change-set lookups), but no bitmap bytes.

  The hop count becomes part of the charge schedule, so D6.2 in `golemdb-metering.md`, which describes `main`'s
  commit-set charges, needs a rewrite. It must define the skip levels and the walk (which link each step
  follows), and count hops over the item's changes after T only, so restarted chains, other windows and another
  implementation charge the same, and give the bound for each kind. A hop is a random read into an old region,
  so by D6's own rule (separate weights, equal starting values) it gets its own weight, such as `read.change`,
  rather than `read.cell`. Scans keep charging every grave they step over.
- **Other spec text describes `main`'s layout:** `golemdb-design.md` §2 (tables), §7 ("independent of how far
  back `T` lies") and §9 (`Stale` garbage collection); `golemdb-api.md`'s paging text, where pinning "does not
  grow with age" (a pinned read now takes up to about log(head − T) hops); D02's undo by change-set replay and
  D05's discovery by scanning the history tables in `decisions_for_architect.md`.
- **Record IDs from `0xFF·2^56` up are refused.** The allocator counts up from 64, so it would need about
  2^64 creations to get there.
- **Storage limits:** a `Log` key carries a 9-byte commit and kind prefix, against 8 on `main`. A `Cell` row
  carries its chain node, so the largest value on 16 KiB pages is 141 bytes smaller: a node's longest encoding
  and its length byte. Genesis limits right at those edges are refused at open. A grave key is its live key plus
  1 byte, within the `Log` key's limit.
- **Hot items read far back:** an item that changes almost every commit costs up to 12 `Log` reads at a past
  commit within 256 commits, 18 at 2^12, 24 at 2^16 and 36 at 2^24 commits back, one more for a container,
  against 2 on `main`. One example is the `#is_live` term's containers behind `NOT`.
- **More `Cell` and `Index` pages:** rows carry their node or stamp, and graves sit in their own region, so the
  two tables write about 50% more pages per commit on churn (1,872 → 2,889 and 1,480 → 2,144 without a window),
  plus the sweep's deletes under a window. Sorted queries over tens of thousands of records fall out of memory a
  little earlier.
- **Creations look up a grave:** a cell written without a live row checks for its grave, and so does a new
  container. For a new record the lookup lands at the end of the grave region, which stays cached; a cell added
  to an existing record or a new container reads a random page of it. The benchmarks include this cost.
- **Index writes read a `Log` row:** a container's change reads its last change's row for the links, about 2%
  of a cold commit's page reads under a 100-commit window.
- **Graves:** without a window, every deleted cell and container keeps its grave, away from its record's or
  term's pages. Under a window, an expired grave stays until the sweep passes it, about two windows at most
  in steady state and longer after a bulk deletion.

## Appendix: benchmarks

Both sides are built from the same `main` with the same bench tooling; live/log adds only this layout. The
tooling:
- a page probe;
- a hidden query entry point that runs the normal query pipeline at a past commit, through the engine's
  historical readers (`CellReader::at`, `IndexReader::at`).

Linux, NVMe. Conformance-harness churn:
- 1,000 operations per commit: 35% creates, 30% patches and 35% deletes;
- records with 6 indexed attributes and a 1 KB payload;
- patches and deletes pick live records uniformly at random, the worst case for a cold cache.

The creates-only scenario writes smaller records (3 indexed attributes, 256-byte payload). Times are seal plus
commit, in ms per commit. Cold runs cap the process's memory at 384 MiB.

### Writes

`main` and live/log run side by side. The skip levels became uniform after these runs; side by side, that
moved writes by about 1% either way and disk by +2% without a window. No window, 300 commits, median over
commits 200 onwards. Churn is one round; creates only is the mean of two rounds:

| Scenario | Cache | `main` | Live/Log | Change | Disk, `main` → live/log |
|---|---|---|---|---|---|
| churn | warm | 266 ms | 218 ms | −18% | 2,144 → 1,824 MiB |
| churn | cold | 928 ms | 717 ms | −23% | 2,144 → 1,824 MiB |
| creates only | warm | 196 ms | 128 ms | −35% | 1,536 → 1,136 MiB |
| creates only | cold | 438 ms | 256 ms | −42% | 1,536 → 1,136 MiB |

Windowed runs other than the roll table gave the roll its full budget, against `main` before it pruned
history. 100-commit window, steady state: 700 commits, measured on commits 550 onwards. Warm is the mean of
two rounds in alternating order, cold one round:

| Run | `main` | Live/Log | Change |
|---|---|---|---|
| warm, median | 312 ms | 290 ms | −7% |
| warm, mean | 381 ms | 290 ms | −24% |
| cold, median | 2,152 ms | 918 ms | −57% |
| cold, mean | 2,007 ms | 931 ms | −54% |

`main`'s commits are bimodal under a window: the ones that sweep `Stale` take much longer. Disk at the end:
2,944 → 2,080 MiB.

Under a 10-commit window, warm, one round, the tries still roll at 100 commits: median 425 → 280 ms (−34%),
mean 381 → 280 ms (−27%), disk 2,576 → 1,328 MiB.

Pages per commit, cold, from the page probe in the same runs:

| Table | `main` written / read | Live/Log written / read |
|---|---|---|
| `Cell` | 1,954 / 2,050 | 3,094 / 2,037 |
| `Index` | 1,679 / 1,579 | 2,466 / 1,338 |
| `CellHistory`, `IndexHistory` | 3,504 / 2,991 | – |
| `CellChangeSet`, `IndexChangeSet` | 480 / 6 | – |
| `CellTrie`, `IndexTrie` | 6,460 / 12,702 | – |
| `Log` | – | 2,059 / 5,454 |
| `Stale`, `Roots`, `Superblock` | 80 / 111 | 1 / 0 |
| Total | 14,156 / 19,440 | 7,620 / 8,829 |

Without a window the totals are 7,966 / 8,904 on `main` and 6,331 / 8,302 on live/log.

The roll, under a 1,000-commit window, against `main` with its history pruning: 20k commits of 17 creates,
then 5k commits of 26 operations (35% creates, 30% patches, 35% deletes), records with 8 indexed attributes
and 1–100 KB payloads, memory capped at 3 GiB. A block is the branch's operations, seal and commit; medians and
p99 are over the last 1,000 commits of each phase. One round each; at the window with the full budget, the
mean of two rounds 2–4% apart:

| Roll age, budget | Block median, creates | Block median, mixed | Block p99, mixed | All blocks | Disk |
|---|---|---|---|---|---|
| `main` | 75 ms | 189 ms | 1,627 ms | 2,872 s | 8,560 MiB |
| 1 window, full | 124 ms | 224 ms | 302 ms | 2,773 s | 8,240 MiB |
| 4 windows, full | 99 ms | 179 ms | 210 ms | 2,319 s | 8,896 MiB |
| 8 windows, full | 76 ms | 156 ms | 188 ms | 1,975 s | 9,776 MiB |
| 1 window, quarter | 78 ms | 162 ms | 203 ms | 2,080 s | 9,280 MiB |

Large state: 3M records loaded by 3,000 commits of 1,000 creates, then 400 commits of 100 operations at the
churn mix, warm, median over the last 150 commits (`main`'s from an earlier run):

| Window | `main` | Live/Log | Change | Disk, `main` → live/log |
|---|---|---|---|---|
| 100 commits | 120 ms | 119 ms | −1% | 14,224 → 15,968 MiB |
| 1,000 commits | 328 ms | 167 ms | −49% | 19,296 → 27,264 MiB |

Under the 1,000-commit window, the run ends 400 commits after the load, so the floor is still inside the load
and the figures mostly show the roll catching up.

### Queries

300k records plus 100 churn commits under a 100-commit window. The database is 3,457 MiB on `main` and
4,097 MiB on live/log: after only 100 commits, the roll hasn't yet dropped the trie rows the initial load left.
Results are identical at every point. The suite has 38 queries: equality, ranges, prefixes, sorted pages,
counts and `NOT`. Cold is the first run after evicting the page cache (768 MiB cap), and warm is the
median of the repeats. Each figure is the speedup, the geometric mean of `main` / live/log times (above 1,
live/log is faster):

| | Cold | Warm |
|---|---|---|
| Head | 1.06× | 1.01× |
| 10 commits back | 1.30× | 1.18× |
| 100 commits back | 1.11× | 1.12× |

Without a window (4,657 → 3,761 MiB), all queries run at 1.23× cold and 1.05× warm at the head, 1.42× and
1.17× 10 commits back, and 1.26× and 1.18× 100 commits back.

Selected queries, under the window:

| Query | `main` cold | Live/Log cold | Speedup | `main` warm | Live/Log warm | Speedup |
|---|---|---|---|---|---|---|
| **Head** | | | | | | |
| `NOT status = active` | 24.5 ms | 21.9 ms | 1.12× | 8.8 ms | 9.2 ms | 0.95× |
| `status = active AND NOT project = <biggest>` | 30.7 ms | 28.9 ms | 1.06× | 5.8 ms | 6.2 ms | 0.94× |
| expiry > top 10% | 84.3 ms | 90.7 ms | 0.93× | 34.3 ms | 31.1 ms | 1.10× |
| expiry > top 50% | 203.7 ms | 193.6 ms | 1.05× | 75.2 ms | 73.0 ms | 1.03× |
| created, 10% range | 163.6 ms | 150.6 ms | 1.09× | 74.7 ms | 72.6 ms | 1.03× |
| expiry exists | 324.3 ms | 355.6 ms | 0.91× | 122.9 ms | 125.2 ms | 0.98× |
| `ref` prefix | 202.7 ms | 131.1 ms | 1.55× | 64.0 ms | 63.0 ms | 1.02× |
| sorted, active by created | 5,792 ms | 5,837 ms | 0.99× | 73.2 ms | 72.9 ms | 1.00× |
| **100 commits back** | | | | | | |
| `NOT status = active` | 39.4 ms | 39.7 ms | 0.99× | 11.1 ms | 10.0 ms | 1.11× |
| `status = active AND NOT project = <biggest>` | 46.0 ms | 44.3 ms | 1.04× | 7.0 ms | 6.8 ms | 1.03× |
| expiry > top 10% | 175.1 ms | 137.1 ms | 1.28× | 51.3 ms | 43.9 ms | 1.17× |
| expiry > top 50% | 526.8 ms | 380.8 ms | 1.38× | 152.6 ms | 130.9 ms | 1.17× |
| created, 10% range | 416.5 ms | 185.3 ms | 2.2× | 111.2 ms | 65.1 ms | 1.71× |
| expiry exists | 892.7 ms | 701.1 ms | 1.27× | 275.9 ms | 240.0 ms | 1.15× |
| `ref` prefix | 536.6 ms | 419.2 ms | 1.28× | 120.9 ms | 110.2 ms | 1.10× |
| sorted, active by created | 9,784 ms | 6,768 ms | 1.45× | 169.4 ms | 92.4 ms | 1.83× |
