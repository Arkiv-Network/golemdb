# History designs

History layouts prototyped against the history PR stack (#133 → #172): what each
costs and why it was kept or dropped. Scratch prototypes only; nothing is
committed.

## Summary

All values are on churn, against the stack in the same run, as warm / cold
(cold = 768 MiB cap). Writes: median seal+commit change. Reads: geometric mean
of time ratios over the bench queries (head = live reads, historical = reads at
past commits; below 1 is faster).
Rows A–J: cold read times were taken with readahead on and are noisy.

| | Design | Writes | Head reads | Historical reads | Change | Status |
|---|---|---|---|---|---|---|
| B | Stack | baseline (history +72 / +290 ms) | 1 / 1 | 1 / 1 | — | baseline |
| A | Pre-flat index | +40 / +26 %¹ | 12.0 / 3.1 | 3.4 / 1.8 | — | dropped |
| C | IndexDelta | −1 / 0 % | 0.99 / 1.02 | 2.5 / 1.1 | index | dropped |
| D | Versions beside live rows | −5 / −9 % | 3.2 / 1.7 | 1.25 / 1.06 | `Index` | dropped |
| E | Embedded list, tombstones | −11 / −29 % | 1.46 / 0.70 | 0.50 / 0.54 | `Cell`+`Index` | blocked |
| F | Embedded list, side table | −15 / −22 % | 1.07 / 1.00 | 0.57 / 0.74 | `Cell`+`Index` | blocked |
| G | Per-record cell history | −11 / −23 % | 0.99 / 1.29 | 0.95 / 1.10² | cells history | dropped |
| H | Per-record, user records only | −7 / −16 % | 1.00 / 1.24 | 0.96 / 1.07 | cells history | part of a1 |
| I | Records as one row | −16 / −16 % | 1.09 / 1.29 | 0.94 / 1.15 | storage | parked |
| J | Creation flag | −5 / −6 % | 1.02 / 1.01 | 0.95 / 0.92 | history row | composes |
| a1 | Lean (H + J) | −8 / −14 % | 0.96 / 1.00 | 0.94 / 0.89 | history tables | safe step |
| a2 | Embedded, capped | −16 / −26 % | 1.01 / 0.94 | 0.52 / 0.67 | `Cell`+`Index` rows | **base** |
| a3 | Hybrid | −12 / −27 % | 0.97 / 0.93 | 0.63 / 0.70 | `Index` rows | close second |
| a3c8 | a3, cap 8 | −13 / −26 % | 1.02 / 0.93 | 0.61 / 0.70 | `Index` rows | no gain |
| a4 | a3, record lists in `Cell` | −12 / −22 % | 0.99 / 0.93 | 0.57 / 0.68 | `Cell`+`Index` rows | no gain |
| K | Keyed pre-images | −8 / −2 % | 0.99 / 1.00 | 1.28 / 0.91 | history tables | dropped |
| sl | Stored leaves | −27 / −42 % | 0.92 / 1.01 | 2.3 / 1.36 | trie leaf rows, ordered index trie | best writes |
| sl+ | Stored leaves + stamps | −27 / −42 % | 0.96 / 0.91 | 1.19 / 1.23 | sl + live-row stamp | **best trie-based** |
| P | sl + packed trie | +16 / −15 % | 0.97 / 0.98 | 2.1 / 1.06 | trie storage | rejected |
| sl+P | sl+ + packed trie | +17 / −17 % | 0.98 / 0.90 | 1.15 / 0.99 | both | rejected |
| ls | Log-structured state | −50 / −78 %³ | 7.6 / 2.5 | 1.8 / 0.95 | all storage, index root | rejected |
| BH | Buffered History | +12 / −12 % | 1.00 / 1.01 | 1.68 / 1.22 | history crate | dropped |
| RM | Rolling merge | +1 / −16 % | 1.02 / 0.98 | 2.1 / 1.64 | history crate | dropped |
| SC | Skip chains | −12 / −23 % | 1.01 / 0.92 | 0.63 / 0.74 | `Cell`+`Index` rows | part of scl |
| scl | Skip chains, links table | −13 / −21 % | 1.01 / 0.92 | 0.62 / 0.69 | `Cell`+`Index` rows | **≈ a2, simpler** |
| SCr | Skip chains + recent list | −14 / −20 % | 0.98 / 0.90 | 0.64 / 0.68 | `Cell`+`Index` rows | no gain |
| sls | sl+ with skip chains | −28 / −47 % | 1.03 / 0.91 | 1.19 / 1.18 | sl+ | part of slr |
| slr | Stored leaves, skip chains, graves | −20 / −26 % | 0.99 / 0.91 | 0.60 / 0.72 | sl + row node, links, graves | **best balance** |
| bt | Ordered Merkle B-trees | +25 / −33 % | 1.04 / 0.77 | 0.63 / 0.49 | protocol: a tree each for cells and index | writes regressed |
| lg | Commit log as commitment | −12 / −62 % | 1.12 / 1.08 | 0.70 / 1.03 | protocol: log + active bits | dropped |
| rc | Records as the unit | −26 / −47 % | 0.99 / 0.86 | 0.60 / 0.62 | protocol: record rows and leaves | rejected⁴ |

¹ The pre-flat base lacks #117 (cells check-and-update in one walk); at equal
cells code flat is only 2–10 % faster on writes.
² Excludes `#recordKeys`, up to 82× slower warm on G.
³ Seal+commit only; ls moves work into operations, so its whole block is
0 / −25 %.
⁴ On 10 KB records, sorted queries take about 9 s instead of 85 ms (see
[Query suite](#query-suite)).

The item-indexed designs (a2, scl) cut writes by about 15 % warm and 20–25 %
cold, and make historical reads about 35 % faster. sl+ writes as with no
history (−27 / −46 %) but reads history about 20 % slower. slr sits between:
writes −20 / −26 % with historical reads as fast as a2. On s300k (creates
only) all of them come within a few points of no history.

Of the protocol changes, rc (records as the unit) writes as with no history
(−26 / −47 %; no history is −30 / −47 % in the same run) and reads history as
fast as a2. It needs only 11 tables when it uses a2's lists, with no loss. But
a record is one row, so reading one cell loads the whole record. On 10 KB
records, sorted queries go from 85 ms to about 9 s, and one-cell patches take
1.7× as long. bt (ordered Merkle B-trees) gives the fastest historical ranges,
but its verified form writes +25 / −33 % and its DB is 50 % larger. lg writes
least only without next-key upkeep, which absence proofs need.

Direction: a2 is the base. On the full query suite it is the only design with
no regression anywhere: head reads level with the stack, historical reads
0.74 / 0.76, and the fastest one-cell patches on large records. Caches and
batched or merged structures are optimizations on top.

Open items: a2's writes (−13 / −20 % in the latest run, against −22 / −51 % for
rc), possibly from one trie leaf per record rather than per cell, which is a
trie change, not a row change; `Index` leaf fill in a2/a3 (head index pages
0.56–1.27×, not caused by the trailer length); grave writes for deleted
records; pruning and runs beyond 300 commits; metering of history reads.

## Query suite

The flat-index query suite (34 queries: equality, In, prefix, exists, ranges
over expiry and creation, And, Or, counts, sorted) on 1.5M records with
1 KiB-scale payloads after 250 churn commits. Every query runs at the head and
10/100/250 commits back. Each design answers `query` and `count` at past
commits through its own structures. Every result matches the stack's.
Geometric mean of time ratios against the stack, warm / cold.

| | Head reads | Historical reads | DB size |
|---|---|---|---|
| Stack | 1 / 1 | 1 / 1 | 26.2 GB |
| No history | 1.02 / 1.02 | — | 21.5 GB |
| a2 | 1.00 / 1.01 | 0.74 / 0.76 | 23.6 GB |
| scl | 1.04 / 1.01 | 0.80 / 0.81 | 23.9 GB |
| sl+ | 1.00 / 0.99 | 1.23 / 1.40 | 30.3 GB |
| slr | 1.01 / 1.01 | 0.82 / 1.01 | 30.5 GB |
| bt | 1.05 / 1.02 | 0.90 / 0.97 | 39.1 GB |
| rc | 1.07 / 1.04 | 0.77 / 0.74 | 22.6 GB |

- sl+ walks the index trie for every past posting: expiry ranges 1.8 / 3.7×,
  prefix and exists 2.5 / 2.3×.
- bt decodes a node per level for past points: lookups 1.5 / 1.7×.
- rc's head cost is in sorted queries (1.16 / 1.25×) and point lookups (warm
  1.13×).

Large records: 300k records of about 10 KB, then commits of 1,000 patches that
each change one small cell, then queries at the head and 100 commits back.

| | Patch commit | Growth over 200 commits | Sorted, warm | Other queries |
|---|---|---|---|---|
| Stack | 116 / 234 ms | 0.35 GB | 84 / 74 ms | 1 / 1 |
| No history | 112 / 200 ms | 0.30 GB | 85 / 74 ms | ≈ 1 |
| a2 | 107 / 215 ms | 0.42 GB | 87 / 75 ms | ≈ 1 |
| rc | 199 / 408 ms | 2.1 GB | 9.6 s / 78 ms | ≈ 1 warm, up to 6× cold |
| rc, 11 tables | 199 / 391 ms | 2.1 GB | 8.7 s / 75 ms | ≈ 1 |

Sorted = by `created` over 75k matches / by expiry over 10 %. rc rewrites the
whole record per patch and keeps it whole as the pre-image. A sort that reads
one cell per match reads every match's full row, about 750 MB, which no longer
fits the cache.

## Ground rules

- **Cost metric:** pages a commit or query touches, not bytes.
- **Read priorities:** head reads matter most, and head range queries above
  all. Historical queries matter about equally among themselves (ranges, points,
  cells), and less than head reads.
- **Must not break:** commit finality/atomicity (all history written in the
  commit's own transaction, no deferred batches), proofs (historical proofs need
  the exact canonical bytes at T and the versioned trie), deterministic metering,
  `#minRetention`.
- **Bench:** Linux, NVMe, 4 KiB MDBX pages, conformance harness, seal+commit per
  commit, median over commits ≥ 200, mean of 2 rounds (round 2 in reverse
  order). Warm = unrestricted page cache; cold =
  `systemd-run --user --scope -p MemoryMax=768M -p MemorySwapMax=0`.
  - churn: 6 attributes + 1 KiB payload; 100 × 1000 creates, then
    200 × 1000 ops at 35 % create / 30 % patch (one cell) / 35 % delete.
  - s300k: 300 × 1000 creates.
  - Reads (churn DB): ranges over a unique `created` attribute, busy and quiet
    container points, every cell of 200 records, 200 `#recordKeys` bindings; at
    head and 0/10/100/250 commits back; cold = first run after evicting the page
    cache (readahead off), warm = median of 5.
  - Query suite and large records: see [Query suite](#query-suite); same cold
    and warm rules.
- Every variant is checked for identical roots (unless its design changes them)
  and identical query results.

## Where the cost comes from

The stack's layout, per tracked item (a cell, or an index container
`term ‖ hi48`):

```
Live      Cell[key] / Index[key]           → value
History   *History[key]                    → Roaring CommitSet of modifying commits
ChangeSet *ChangeSet[commit ‖ key]         → value before that commit (empty = absent)
```

- `ChangeSet` is keyed by commit first, so a commit's rows are appended to
  adjacent pages: cheap.
- `History` is keyed by item, so every changed item costs a read-modify-write
  on a random page. This is almost all of history's write cost, and it grows
  when the data does not fit in memory.
- History writes keyed by item cost a random page per change; keyed by commit
  they are sequential but need an item index to be found. Each design below
  picks that index: a History table, the live row, the versioned trie, or a
  key-ordered value table.

## Designs

### B. Stack (baseline)

- `*History[key]` CommitSet plus `*ChangeSet[commit ‖ key]` pre-images, for
  cells and index.
- History costs +70 / +290 ms per commit on churn and 640 MiB of disk.
- Historical reads cost 1.7–7× the head read, even one commit back.

### A. Pre-flat index

- A bitmap trie per term; index history is the term's root locator plus a
  CommitSet.
- History adds only +22 / +77 ms, since the versioned bitmap tries already keep
  old containers.
- Flat is faster overall: writes 2–10 % at equal cells code; pre-flat head
  lookups are 1.0–1.6× and ranges 3–32× slower.

### C. IndexDelta

- `IndexDelta[key ‖ commit]` holds the flipped record IDs, with periodic full
  images; replaces `IndexHistory` and `IndexChangeSet`.
- Still one random page per change, so writes tie the stack.
- Busy containers replay deltas: historical reads up to 26× slower.

### D. Versions beside live rows

- `Index[key ‖ commit]` holds the pre-image next to the live row, on a page the
  commit already dirties.
- Index history cost about halves (+25 → +13 warm, +166 → +110 cold).
- Leaves fill with version rows: head ranges 3.2× warm, 1.7× cold.

### E. Embedded list, tombstones

- Live row = `value ‖ commit list ‖ u16 len` (only the value hashed); no History
  tables; deleted items stay as tombstones.
- History nearly free on churn; historical reads twice as fast.
- Blocked: lists grow without bound on hot rows (u16 overflow halts seal), and
  tombstones make scans and metering depend on retention.

### F. Embedded list, side table

- As E, but a deleted item's list moves to a side table, so live tables hold
  no tombstones.
- −15 / −22 %, head reads about equal, historical reads 0.57 / 0.74.
- Blocked by the same unbounded lists; a2 adds the cap.

### G. Per-record cell history

- `CellHistory[record]` lists the commits that changed any cell of the record;
  `CellChangeSet` rows only for changed cells.
- −11 / −23 %.
- `#recordKeys` changes on nearly every commit, so one binding read at T walks
  every commit since T: up to 82× slower.

### H. Per-record history, user records only

- G for user records (id ≥ 64); system records keep per-cell history.
- Fixes `#recordKeys`; −7 / −16 %.
- Untested: reading a rarely changed cell of a busy record walks every change to
  the record since T.

### I. Records as one row

- `Record[id]` holds all user cells, with whole-row history; system records
  keep `Cell`.
- −16 / −16 %; a historical read is one lookup.
- Costs: one-cell patches rewrite and copy the whole row, a byte cap per record,
  metering by row bytes; dropping `Cell` entirely needs a record-leaf trie.

### J. Creation flag

- The history row starts with a flag "the first listed commit created the item";
  creations write no empty pre-image.
- −5 / −6 % on the stack, disk −80 MiB; reads before creation skip a lookup.
- Composes with any item-indexed layout; pruning must clear the flag.

### a1. Lean (H + J)

```
CellHistory[r]         (r ≥ 64)  → flag ‖ CommitSet     per user record
CellHistory[r ‖ name]  (r < 64)  → flag ‖ CommitSet     per system cell
IndexHistory[key]                → flag ‖ CommitSet
*ChangeSet[c ‖ key]              → pre-image, only for changed items, none on creation
```

- Live rows and readers unchanged.
- −8 / −14 %; head reads unchanged; historical 0.94 / 0.89.
- Costs: H's busy-record walk.

### a2. Embedded, capped

```
Cell[key] / Index[key]    → value ‖ recent changes ‖ u16 len   (only value hashed)
CellOlder / IndexOlder    → older changes and deleted items' changes
*ChangeSet[c ‖ key]       → pre-image, none on creation
```

- The live row keeps its last ≤ 16 changes (`gap << 1 | created`); the oldest 8
  spill to `*Older`, and a deleted item's list moves there.
- −16 / −26 % (s300k −25 / −36 %, close to no history); historical 0.52 / 0.67.
- Costs: new `Cell` and `Index` row formats, stripped by every live-row reader;
  one random write per deleted item; head index pages 0.56–1.27×.

### a3. Hybrid

- a1's cells with a2's index: only `Index` rows change format, inside the index
  crate.
- −12 / −27 %; historical 0.63 / 0.70.
- Costs: a2's index costs plus H's busy-record walk.

### a3c8. a3 with a shorter trailer

- Index rows keep ≤ 8 changes and spill 4.
- Head index pages are unchanged (0.56–1.27×), so the trailer length does not
  drive leaf fill; writes within noise of a3.

### a4. a3 with record lists in `Cell`

- Each user record's list is a capped row `Cell[record ‖ ∅]`, kept as a small
  row when the record is deleted.
- −12 / −22 %: the extra row and kept rows cost what the separate history page
  did.

### K. Keyed pre-images

```
CellPast[key ‖ until] / IndexPast[key ‖ until] → value before `until` (empty = created then)
```

- A read at T is one seek; replaces History and ChangeSet; roots unchanged.
- Still one random page per change: −8 / −2 %.
- Historical ranges seek per key: up to 2.7× warm.

### sl. Stored leaves

```
Cell[key] / Index[key]                     → head value
CellTrie / IndexTrie [commit ‖ 0xFF ‖ path] → key ‖ value of a leaf the commit changed
```

- The trie stores each changed leaf under its commit, beside the branch rows
  that commit writes; parents record the leaf's commit outside the hash. Four
  tables, no history crate; pruning is trie GC.
- −27 / −42 % (the no-history cost); head pages identical; historical
  2.3 / 1.36, since every point read walks the trie (6–7 lookups).
- Costs: an ordered index trie (term padded to 99 bytes, then `hi48`) changes
  the index root and lets client terms shape its depth.

### sl+. Stored leaves with stamps

- Live rows carry their last-change commit (unhashed); leaf rows carry the
  previous change's commit.
- A read at T uses the live row if its stamp ≤ T, else at most two hops along
  leaf rows, else the trie walk.
- −27 / −42 %; historical 1.19 / 1.23: 0.4–0.75× at 0–10 back, up to 4.8×
  deep or on busy items.
- Costs: sl's, plus a live-row format change; head index pages 0.53–1.27×.

### P. Packed trie

- Two hex levels per trie row: a branch plus its child branches.
- Rows reach 17 nodes and spill into overflow pages: disk 2.2×, writes +16 %
  warm against the stack, historical reads barely change. Rejected, alone or
  with sl+.

### ls. Log-structured state

- No `Cell`, `Index` or History tables: an ordered trie whose leaves point into
  an append-only value log.
- Seal+commit −50 / −78 %, but every read descends the trie: whole block
  0 / −25 %, head reads 7.6 / 2.5×.

### BH. Buffered History

- Each change goes to a small key-ordered buffer, `*Pending[key ‖ commit]`;
  each commit sweeps the next key range of the buffer into `*History` in the
  same transaction, so a History page takes many changes at once (after
  Bε-trees and bLSM).
- Reads add one buffer seek; head reads unchanged.
- +12 / −12 % (−24 % cold with a larger cell buffer): each change now costs a
  buffer insert and delete besides the merged History write, and the buffer's
  own pages are dirtied every commit. Historical reads 1.3–1.7× warm.

### RM. Rolling merge

- No buffer: commit c merges slice `c mod W` (a key hash) of the last W
  commits' ChangeSet rows into `*History[slice ‖ key]`.
- History pages touched per commit drop to about 1/W, but a read checks up to
  W unmerged ChangeSet rows: historical reads 1.6–2.1× (W = 16), and writes
  gain only cold (+1 / −16 %).

### SC. Skip chains

```
Cell[key] / Index[key]   → value ‖ node ‖ u8 len            (only value hashed)
*ChangeSet[c ‖ key]      → pre-image ‖ links, none on creation
*Older[key]              → each deleted life's last node
```

- The node is the item's last change: its commit, the previous change, and
  per level the last change before the commit's aligned block of 4, 16, 64,
  256 commits. Each derives from the previous node alone, so a write reads
  nothing beyond the live row (after Bitcoin's `pskip`).
- A read at T walks back from the live row, jumping as far as stays after T:
  O(log changes) hops. A creation stores no row; a link records it.
- Costs: new row formats as a2; one random write per deleted item; busy items
  read deep pay one pre-image row per hop (up to 7× cold).

### scl. Skip chains, links table

- SC with each change's links in their own commit-keyed table,
  `*Links[c ‖ key]`; hops read small rows and only the selected change reads
  its pre-image.
- −13 / −21 % (s300k −32 / −36 %); historical 0.62 / 0.69, busy items deep
  2.5× cold, as a2.
- Against a2: no capped list, no spills, no `*Older` lists; the trailer is a
  fixed-size node.

### SCr. Skip chains with a recent list

- SC plus a2's last 8 changes in the row, so shallow reads need no hop.
- No gain: the chain already reaches shallow targets in one or two hops, and
  the longer trailer costs head pages.

### sls. sl+ with skip chains

- sl+'s live-row stamp and leaf `prev` become SC's node and links.
- Writes stay sl+'s (−28 / −47 %), but historical reads stay 1.2×: items
  created or deleted after T still walk the trie, and hops read whole leaf
  rows.

### slr. Stored leaves, skip chains, graves

- sls plus scl's links table and SC's graves; historical ranges merge live
  rows with graves and resolve each key along its chain. The trie walk is no
  longer used for reads.
- −20 / −26 % (s300k −34 / −53 %); historical 0.60 / 0.72, as a2.
- Costs: sl's ordered index trie (possibly no longer needed, since reads do
  not walk the trie), and one random grave write per deleted item, which is
  most of the gap to sl+.

### bt. Ordered Merkle B-tree

```
Tree[commit ‖ seq]         → node: one versioned tree over 0x00 ‖ CellKey and 0x01 ‖ term ‖ hi48
TreeValues[commit ‖ key]   → values over 48 B (smaller ones inline in the leaf)
TreeRoots[commit]          → root hash and locator
Cell[key] / Index[key]     → value ‖ last-change commit   (head cache)
```

- Replaces both hex tries and all history tables; one tree each for cells and
  index. Keys are unhashed; a node ends where a key's hash hits 1 in 24, or at
  1900 bytes, so the shape is a function of the keys alone (862-byte nodes,
  height 5). A commit writes only the nodes on its changed paths, appended in
  commit order, and checks the hash of every node it reads.
- A read at T uses the live row if unchanged since T, else descends root T.
  Ranges at T scan leaves in key order.
- +25 / −33 % (s300k +6 / −30 %); head reads unchanged; historical
  0.63 / 0.49, ranges 0.2–0.3×. Before the canonical shape, node checks and
  second tree it wrote −35 / −66 %.
- Costs: proofs about 6 KB (hex trie about 3 KB); client-chosen terms can
  remove natural cuts, so an insert rewrites leaves to the next cut; point
  reads far back decode a node per level (warm up to 4–6×, cold below the
  stack).

### lg. Commit log as commitment

```
CellLog / IndexLog [c ‖ key]   → post-image ‖ chain links ‖ next key
*LogMmr, *Active[chunk]        → MMR over commits; bitmap of current entries
Cell[key] / Index[key]         → value ‖ node ‖ ordinal      (head cache)
```

- The root commits the log and which entries are current; no trie. History is
  the log, read along SC chains.
- −12 / −62 %, but −41 / −74 % without next-key upkeep: re-appending each
  insert's or delete's predecessor for absence proofs costs about 30 points
  warm. Historical 0.70 / 1.03; head 1.12 / 1.08.

### rc. Records as the unit

```
Record[id]                 → the user record's cells ‖ SC node        (ids ≥ 64)
RecordChangeSet / RecordLinks / RecordOlder → scl at record level
CellTrie                   → one leaf per user record: Merkle over its cells
```

- System records keep per-cell rows; the index is scl's.
- −26 / −47 % (s300k −34 / −54 %); head 0.99 / 0.86; historical
  0.60 / 0.62.
- Proofs: MPT path to the record leaf plus the path inside the record, which
  binds each name and the cell count, so absence is provable (about 1.7 KB vs
  1.9 KB).
- Costs: a one-cell patch rewrites the record; a record must fit one value
  (checked at open); busy-container points far back stay 2–3×, as in scl.
- With a2's lists instead of chains, and system cells as `id ‖ name` rows in
  `Record`, it needs 11 tables instead of 17 (`Record`, `Index`, their
  `*ChangeSet` and `*Older`, the two tries, `Superblock`, `Roots`, `Stale`),
  and writes −22 / −51 % (s300k −37 / −55 %), as rc. System records as whole
  rows do not work: `#recordKeys` grows with the data.
- Rejected: on 10 KB records, sorted queries take about 9 s instead of 85 ms, and
  one-cell patches take 1.7× as long with 6× the history growth.

### Not built

- **History built in batches off the commit:** breaks commit atomicity.
- **ChangeSet only:** a point read at T seeks every commit since T.
- **Plain back-pointers:** reads walk every change since T (sl+ caps the walk).
- **Sharded History:** still one random page per change.
- **Tombstones expiring at `#minRetention`:** expiry is a later random write,
  and head scans pay within the window.
- **ChangeSet replay instead of a side table:** reads before a live item's
  first listed change replay every commit back to T.
- **Index posting flips:** container pre-images become flipped IDs; reads at T
  un-flip every change since T.
- **Retention ring:** ChangeSet slots keyed `commit mod #minRetention`,
  overwritten in place; archival beyond it needs a separate store.
- **Versions in the live table (`key ‖ !commit`):** head ranges step over every
  retained version.
- **Time-split / multiversion B-trees:** need page-split control MDBX lacks.
- **Immutable history files with an inverted index:** a merged structure, an
  optimization on top.
- **Delta-encoded trie pages:** need a custom page store.
- **History indexes in a second, LSM store:** cheap random writes, but two
  stores break the single-transaction commit.
- **Time-partitioned History** (`History[epoch ‖ key]`, as in partitioned
  B-trees and timeline indexes): writes stay in a small partition, but a read
  seeks every partition since T.
- **Checkpoints plus replay:** a read at T replays every change since the
  last checkpoint.
- **Pinned MDBX snapshots for shallow reads:** a cache only; pins do not
  survive a restart and hold back page reuse.
