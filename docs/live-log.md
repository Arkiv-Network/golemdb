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

A commit writes its region once. Pruning drops whole regions as ranges and sweeps expired graves in key order.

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
by one, in batches. `Roots` rows outside the window are dropped. History rows are kept: the history floor
exists, but nothing advances it.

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
  - **Skip links:** at levels of 2^2, 2^4, 2^6, 2^8, 2^12, 2^16, 2^20 and 2^24 commits, each links to the
    item's last change before the start of the node's aligned block at that level.
  - **Encoding:** links are varint gaps, and a link that repeats the one before costs 1 byte.
  - **Derivation:** a node's links derive from the previous node alone, so a write never searches.
  - **First creations** write no `Log` row: the next change's link records that its target created the item.
    A commit's creations can still be listed: a diff of its tries against its parent's, both retained, gives
    the cells it changed, and those without a change row are creations. The terms of every cell it changed
    lead to the containers it created.
  - **Walks never read at or below T:** each link carries its target's commit, so a read at T follows only links
    to changes after T. Rows below the history floor are never read, so a missing row at or above the floor
    is corruption, not pruning.
- **Live rows** keep the newest node with the data:
  - a cell row carries its whole node, with a length byte;
  - a container row carries only a stamp of about 3 bytes, the last change's commit and creation flag. That
    change's links are in its `Log` row, so an index change reads it. If that change is below the history
    floor, the row isn't read and the new node starts without links: no read at or after the floor follows a
    link below it.

  Only `value` and `container` are hashed.
- **Graves:** deleting an item removes its live row and writes a grave holding the deletion's node. The
  deletion's change row holds the last value. A later re-creation removes the grave and continues the same
  chain, with a change row whose pre-image is empty. Each table keeps its graves in one region after every live
  key, behind a `0xFF` byte that no live key starts with:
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

Production code grows by 584 lines (+3.7%), not counting comments: pruning +203, merkle +159, cells +110,
history +81, storage +22, the rest +9.

## Why

### Where `main` spends pages

These are cold page-probe figures for one churn commit at a 384 MiB cap (see the
[appendix](#appendix-benchmarks)):

| | Pages written | Pages read | Trie tables (written / read) | History bitmaps (written / read) |
|---|---|---|---|---|
| `main`, no window | 8.0k | 9.1k | 1.0k / 3.8k | 3.2k / 2.7k |
| `main`, 100-commit window | 14.2k | 19.5k | 6.5k / 12.8k | 3.5k / 3.0k |

- **History:** about 3.2k pages written and 2.7k read per commit go to rewriting each changed item's bitmap.
  Bitmaps are keyed by item, so the changed items' pages are spread over the whole table. Pre-images, appended
  by commit, cost about 0.45k pages written and almost no reads.
- **Window:** trie tables go from 1.0k to 6.5k pages written and from 3.8k to 12.8k read. Almost all of that is
  deleting superseded trie rows one by one (about 17k a commit) from old pages.
- **Updating the trie** costs the same in both layouts: each commit reads and rewrites the branches on its
  changed paths.

### The fix, in four parts

1. **Skip chains (history):** recording a change appends one row to the commit's region instead of rewriting a
   per-item row. A read at T starts at the live row: it takes 0 hops if nothing changed since T, at most 3
   hops per level up to 256 commits back, and about 75 hops in all up to 2^24 commits back, plus one per 2^24
   commits beyond.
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

**Roll age.** The roll age trades copy work (about the still-reached trie rows divided by `A`, per commit)
against disk (about `A` commits of trie rows). Copies stay as long as the window keeps the commit that wrote
them, so the balance sits around the window, and the roll age is the window: one setting instead of two. A
shorter window would copy more rows per commit than the budget allows on a large state, so the roll age is at
least `MIN_ROLL_AGE` (100 commits). The tries then keep about the window plus `A` commits of trie rows, two
windows from 100 commits up, and each still-reached row is copied at most once per `A` commits. Correctness
doesn't depend on it.

**Budgets.** The roll, the history and trie drops and the grave sweep each take one budget: twice the rows of
that kind the commit wrote itself (for the trie drop, also those it rolled), at least `MIN_BATCH_ROWS` (1,024)
and at most `MAX_BATCH_ROWS` (40k). Work follows activity, and the minimum lets light commits catch up. The
budget is a cap: a commit copies or visits only what is due, so a caught-up roll costs nothing extra.
- **Roll:** it keeps up while the still-reached trie rows divided by the roll age fit the budget. Past it, about
  half the still-reached trie rows stay on disk as extra, and the commit path traces how far back the head's
  tries reach. Each pass takes the oldest rows first, so the reach always advances.
- **Catch-up:** after a bulk load, or when a window is switched on, no old trie region can be dropped until the
  roll has copied every row the head still reaches, which can be most of the trie. Until then those rows stay
  on disk.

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
| Read one item at T | one history lookup and bitmap decode, growing with the item's retained changes, plus one pre-image | the live row (or grave); 0 hops if unchanged since T; about 75 hops at most up to 2^24 commits back (under 50 for an item changed every commit); plus one pre-image |
| Record one change | rewrite the item's bitmap, growing with its retained changes, plus one pre-image row | one `Log` row (links and pre-image), appended; none for a creation |
| Deleted item at T | bitmap and pre-image | grave and chain |
| Head scan past deleted items | nothing to skip | nothing to skip: graves sort after every live key |
| Remove old trie rows | one delete per superseded row, on old pages | deletes in key order behind the reach, a budget per commit; rolling copies about the still-reached rows divided by the window per commit |
| Prune history | not done | deletes in key order behind the floor, a budget per commit; expired graves swept in key order |

## Trade-offs

### Pros

- **4 tables instead of 11,** and one storage pattern (append per commit, drop by range) instead of four
  (bitmaps, pre-image tables, versioned tries, `Stale`).
- **Faster commits without a window:** −21% warm and −17% cold on churn, −34% and −32% on creates only.
- **Faster commits under a 100-commit window:** −9% warm and −54% cold by median, −25% and −51% by mean, with
  46% fewer pages written and 55% fewer read cold. There are no periodic GC spikes: the live/log mean is
  within 1% of its median, while `main`'s is 22% above it warm.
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
- **More code:** +3.7% (584 lines), mostly in pruning, merkle, cells and history. It also has more invariants,
  all covered by tests:
  - the hop bound, which historical metering relies on;
  - exact child reaches, which the roll and the range drop rely on;
  - grave keys never colliding with live ones;
  - every readable commit keeping its roots row and every trie row its roots reach.
- **About two windows of trie rows:** under a window, the tries keep the still-reached trie rows `R`, the rows
  commits write over about the window plus the roll age (two windows from 100 commits up), and copies. `main`
  keeps `R` and one window of superseded rows. While the roll keeps up, the copies add little. On a large state
  with light commits, the roll budget caps it, and about `R / 2` extra rows stay, so the excess grows with the
  trie itself. With 3M records, the database is 12% larger than `main`'s under a 100-commit window. After a bulk
  load, the load's trie rows stay until the roll has caught up: 41% larger under a 1,000-commit window, in a run
  that ends within a window of the load.
- **Historical-read charges change.** `main` charges one `read.commit_set` plus the encoded bytes per history
  bitmap. Chains have no bitmap. Instead:
  - each `Log` row a chain walk reads costs one `read.cell`;
  - `Cell` lookups (the live row, then the grave) and cursor steps cost what they cost on `main`.

  Charges stay deterministic, and bounded by the hop bound: a point read's worst case follows from `head − T`
  alone, at most 12 hops up to 256 commits back, and no longer grows with retention. Historical scans still
  step over graves of recent deletions, and expired ones the sweep hasn't reached, so their charges still
  depend on retention. Over the differential test's reads, historical scans total 53.0M against 60.3M on
  `main`, and point reads 37.1M against 38.5M. Historical index term scans read 4.5× more change rows (110k
  `Log` lookups against 24k change-set lookups), but no bitmap bytes.

  The hop count becomes part of the charge schedule, so D6.2 in `golemdb-metering.md`, which describes `main`'s
  commit-set charges, needs a rewrite. It must define the skip levels and the walk (which link each step
  follows), and derive the hops from the item's change commits, so another implementation charges the same.
- **Record IDs from `0xFF·2^56` up are refused.** The allocator counts up from 64, so it would need about
  2^64 creations to get there.
- **Storage limits:** a `Log` key carries a 9-byte commit and kind prefix, against 8 on `main`. A `Cell` row
  carries its chain node, so the largest value on 16 KiB pages is a few bytes smaller. Genesis limits right at
  those edges are refused at open. A grave key is its live key plus 1 byte, within the `Log` key's limit.
- **Hot items read far back:** an item that changes almost every commit costs up to 12 `Log` reads at a past
  commit within 256 commits, and under 50 at 2^24 commits back, against 2 on `main`. One example is the
  `#is_live` term's containers behind `NOT`.
- **Larger `Cell` rows:** each carries its node. Sorted queries over tens of thousands of records fall out of
  memory a little earlier.
- **Index writes read a `Log` row:** a container's change reads its last change's row for the links, about 2%
  of a cold commit's page reads under a 100-commit window.
- **Graves:** without a window, every deleted cell and container keeps its grave, away from its record's or
  term's pages. Under a window, an expired grave stays until the sweep passes it, about two windows at most
  in steady state and longer after a bulk deletion.
- **Retention:** `main` keeps all history, since nothing advances its floor. Live/log drops history below
  `head − window`, so the engine's historical readers can't serve older commits under a window.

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

No window, 300 commits, median over commits 200 onwards. Churn is one round; creates only is the mean of two
cold rounds, with `main`'s from an earlier run:

| Scenario | Cache | `main` | Live/Log | Change | Disk, `main` → live/log |
|---|---|---|---|---|---|
| churn | warm | 277 ms | 220 ms | −21% | 2,144 → 1,824 MiB |
| churn | cold | 807 ms | 671 ms | −17% | 2,144 → 1,824 MiB |
| creates only | warm | 204 ms | 134 ms | −34% | 1,536 → 1,136 MiB |
| creates only | cold | 395 ms | 267 ms | −32% | 1,536 → 1,136 MiB |

100-commit window, steady state: 700 commits, measured on commits 550 onwards, one round each:

| Run | `main` | Live/Log | Change |
|---|---|---|---|
| warm, median | 310 ms | 282 ms | −9% |
| warm, mean | 379 ms | 283 ms | −25% |
| cold, median | 1,988 ms | 910 ms | −54% |
| cold, mean | 1,883 ms | 915 ms | −51% |

`main`'s commits are bimodal under a window: the ones that sweep `Stale` take much longer. Disk at the end:
2,944 → 2,080 MiB.

Pages per commit, cold, from the page probe (`main`'s from the same tooling in an earlier run):

| Table | `main` written / read | Live/Log written / read |
|---|---|---|
| `Cell` | 1,954 / 2,038 | 3,095 / 2,021 |
| `Index` | 1,679 / 1,611 | 2,466 / 1,273 |
| `CellHistory`, `IndexHistory` | 3,504 / 3,022 | – |
| `CellChangeSet`, `IndexChangeSet` | 480 / 6 | – |
| `CellTrie`, `IndexTrie` | 6,460 / 12,755 | – |
| `Log` | – | 2,059 / 5,522 |
| `Stale`, `Roots`, `Superblock` | 80 / 110 | 0 / 0 |
| Total | 14,156 / 19,543 | 7,620 / 8,817 |

Without a window the totals are 7,966 / 9,117 on `main` and 6,331 / 8,328 on live/log.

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
