# History designs

History layouts prototyped against the history PR stack (#133 → #172): what each
costs and why it was kept or dropped. Scratch prototypes only; nothing is
committed. The chosen layout, scmtmg4, was ported onto current `main` as cm.
With the fixes in cmw1, it is described against `main` as Live/Log in
[live-log.md](live-log.md).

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
| a2e | a2, partitioned `*Older` | −19 / −36 % | 1.07 / 1.02⁵ | 0.83 / 0.83⁵ | `*Older` keys | dropped |
| a2r | a2, one cell leaf per record | −6 / −23 % | 1.01 / 0.99⁵ | 0.74 / 0.75⁵ | protocol: cell trie leaves | dropped |
| a2t | a2, path-keyed tries | +27 / +5 % | 1.01 / 1.00⁵ | 0.74 / 0.75⁵ | trie storage | dropped |
| a2c | a2 + upper trie cache | −13 / −42 % | 1.01 / 0.99⁵ | 0.74 / 0.75⁵ | none (cache) | **on top of a2** |
| a2g | a2, graves in `*ChangeSet` | −21 / −24 % | 1.02 / 1.06⁶ | 0.86 / 0.84⁶ | deleted cells' lists | small gain |
| a2k | a2, chunked `*Older` | −16 / −17 % | 1.05 / 1.00 | 0.77 / 0.77 | `*Older` keys | no gain |
| a2d | a2, `DUPSORT` `*Older` | −19 / −29 %⁶ | 0.99 / 1.07⁶ | 0.87 / 0.86⁶ | `*Older`, storage API | small gain |
| a2m | a2, merged `Log` | −21 / −50 %⁶ | 1.01 / 0.95⁶ | 0.84 / 0.75⁶ | commit-first tables | **best embedded** |
| a2p | a2 + history pruning | see [Pruning](#pruning) | 1.09 / 1.21⁶ | 0.89 / 0.90⁶ | `*ChangeSet` flag, list trims | pruning |
| sm | Stack, merged `Log` | −6 / −13 %⁶ | 0.98 / 0.90⁶ | 1.01 / 0.91⁶ | commit-first tables | step |
| smj | sm + creation flag | −12 / −18 %⁶ | 0.95 / 0.94⁶ | 0.98 / 0.92⁶ | history row | **best separate table** |
| sd | smj, `DUPSORT` history | −5 / −18 %⁶ | 0.94 / 0.86⁶ | 1.00 / 0.89⁶ | history tables, key limit | no gain |
| sp | smj, history + pre-images per item | −3 / +4 %⁶ | 0.94 / 0.87⁶ | 0.97 / 0.88⁶ | history tables, key limit | dropped |
| lgd | smj, `DUPSORT` `Log` by commit | −2 / +25 %⁶ | 1.02 / 0.91⁶ | 1.06 / 1.07⁶ | `Log` | dropped |
| rk | sd, history tables on RocksDB | +4 / −2 %⁶ | 0.95 / 0.85⁶ | 2.41 / 1.09⁶ | storage backend, 2PC | no gain |
| rkl | rk + `Log` on RocksDB | +27 / −7 %⁶ | 0.98 / 1.05⁶ | 2.55 / 1.16⁶ | storage backend, 2PC | dropped |
| sdx | sd + `APPENDDUP`, MDBX knobs, prune on write | +1 / +8 %⁶ | 0.97 / 0.85⁶ | 1.02 / 0.88⁶ | one `History`, pruning | no gain |
| rt | smj, tries keyed by route, prune on write | +44 / +62 %⁶ | 0.92 / 0.68⁶ | 0.95 / 0.74⁶ | trie storage, no `Stale` | dropped |
| scm | scl + merged `Log`, one `Graves` | −16 / −29 %⁶ | 0.97 / 0.89⁶ | 0.89 / 0.78⁶ | `Cell`+`Index` rows (fixed node) | **best without a split** |
| scm2 | scm rebuilt on sm (probe, all tests pass) | −14 / −34 %⁶ | 0.88 / 0.99⁶ | 0.79 / 0.91⁶ | as scm | same as scm |
| scmc | scm2 + upper trie cache | −12 / −47 %⁶ | – | – | branch manager cache | cold gain only |
| scmg | scm2 + generational commit-keyed tables | −14 / −40 %⁶ | 0.87 / 0.96⁶ | 0.78 / 0.92⁶ | `Log0..2`, `Old`, no `Stale` | **best with a window** |
| scmt | scm2, deleted cells as tombstones in `Cell` | −26 / −48 %⁶ | 0.92 / 1.01⁶ | 0.76 / 0.82⁶ | `Cell` row trailer, cell graves gone | gain |
| scmt1 | scmt, one `Log` row per change | −25 / −49 %⁶ | 0.90 / 1.01⁶ | 0.74 / 0.83⁶ | `Log` history rows | **best without a split** |
| scmtc | scmt + upper trie cache | −19 / −56 %⁶ | – | – | branch manager cache | cold gain only |
| scmts | scmt1, stamp-only `Index` rows | −27 / −49 %⁷ | 1.01 / 0.98 | 0.72 / 0.85 | `Index` row trailer | part of scmtk |
| scmtb | bare `Index` rows, nodes in `Graves` | −24 / −30 %⁷ | 1.01 / 1.00 | 0.76 / 0.95 | `Graves` | dropped |
| scmtn | narrow nodes, 2 skip levels | −28 / −48 %⁷ | 1.00 / 0.99 | 0.75 / 1.06 | chain nodes | dropped |
| scmtz | scmts, stamp-only `Cell` rows | −26 / −47 %⁷ | 1.01 / 0.97 | 0.71 / 0.84 | `Cell` row trailer | neutral |
| scmtw | scmts + per-epoch tables | −24 / −49 %⁷ | 1.00 / 0.98 | 0.73 / 0.86 | `Log0..2`, `Old`, no `Stale` | dropped |
| scmtk | scmts + compact trie rows | −29 / −53 %⁷ | 1.00 / 0.97 | 0.72 / 0.84 | trie row encoding | base until review |
| scmtzk | scmtz + compact trie rows | −23 / −43 %⁷ | 1.03 / 1.01 | 0.74 / 0.83 | as both | dropped |
| scmtr | scmtk + rolling trie, roll age 1 window | −24 / −48 %⁷ | 1.01 / 0.97 | 0.72 / 0.84 | `Dead`, `Rolled`, no `Stale` | → scmtr4 |
| scmta | scmtk, in-commit trie deletes | +22 / −15 %⁷ | 1.01 / 0.97 | 0.73 / 0.84 | trie rows | dropped |
| scmti | scmtk, id-major index trie | −27 / −51 %⁷ | 0.99 / 0.98 | 0.72 / 0.84 | protocol: index trie route | dropped |
| scmtv | scmtk + deletion vectors | −36 / −57 %⁷ | 1.32 / 1.21 | 0.86 / 1.07 | protocol: index root | dropped |
| scmtq | authenticated log, no tries | −4 / −64 %⁷ | 1.03 / 1.08 | 0.75 / 0.88 | protocol: roots | dropped |
| scmtf | scmtk + review fixes | −21 / −35 % | 1.00 / 0.99 | 0.73 / 0.84 | as scmtk | fixed base |
| scmtp | scmtf, route-keyed trie tables | +27 / +33 % | – | – | trie storage, no `Stale` | dropped |
| scmtd | scmtf, every deleted cell in `Graves` | −20 / −25 % | – | – | `Cell` holds live rows only | dropped |
| scmtr4 | scmtf + rolling trie, roll age 4 windows | −24 / −32 % | = scmtf | = scmtf | no `Stale` | → scmtl |
| scmtl | scmtr4 + dead cells in the record | −21 / −33 % | 1.00 / 0.85⁶ | 0.89 / 0.75⁶ | `Cell` dead region, no tombstones | → scmtl1 |
| scmtl0 | scmtl with `Stale` | = scmtl | = scmtl | = scmtl | `Stale` | dropped⁸ |
| scmtl1 | scmtl, roll age 1 window | = scmtl | 1.01 / 0.87⁶ | 0.81 / 0.75⁶ | – | base for scmtm/x/g |
| scmtm | scmtl1, reach-guided rolling | window only⁸ | = scmtl1 | = scmtl1 | trie child reach, no listings | part of scmtmg |
| scmtx | scmtl1, virtual record subtries | window only⁸ | = scmtl1 | = scmtl1 | trie storage, proofs 2× rows | in reserve |
| scmtg | scmtl1, dead containers in `Index` | window only⁸ | 1.01 / 0.79⁶ | 0.80 / 0.67⁶ | `Index` dead region, no `Graves` | part of scmtmg |
| scmtmg | scmtm + scmtg | window only⁸ | 1.01 / 0.78⁶ | 0.78–0.81 / 0.58–0.65⁶ | 5 tables | → scmtmg4 |
| scmtmgx | scmtmg + scmtx | window only⁸ | 1.05 / 0.81⁶ | 0.82–0.84 / 0.60–0.68⁶ | as both | in reserve |
| scmtmg4 | scmtmg, roots in `Log`, roll age in commits | −26 / −19 %⁹ | = scmtmg | = scmtmg | 4 tables | **chosen** |
| cm | scmtmg4 ported onto current `main` | −24 / −19 %¹⁰ | 1.05 / 0.83¹⁰ | 0.88–0.89 / 0.68–0.77¹⁰ | as scmtmg4; historical read charges | **port** |
| cmw1 | cm, graves at the end of each table, swept; roll fixes | −21 / −17 %¹¹ | 0.95 / 0.81¹¹ | 0.85 / 0.70–0.79¹¹ | as cm | **Live/Log** |

¹ The pre-flat base lacks #117 (cells check-and-update in one walk); at equal
cells code flat is only 2–10 % faster on writes.
² Excludes `#recordKeys`, up to 82× slower warm on G.
³ Seal+commit only; ls moves work into operations, so its whole block is
0 / −25 %.
⁴ On 10 KB records, sorted queries take about 9 s instead of 85 ms (see
[Query suite](#query-suite)).
⁵ From the query suite; in that run a2 is 1.01 / 1.00 head and 0.75 / 0.76
historical, and writes −18 / −20 %.
⁶ Fast bench: one round of churn; reads from a 300k-record suite (100 churn
commits, head and 0/10/100 back, 3–5 runs, noise about ±10 %). In those runs a2
is −16…−21 / −18…−25 % on writes; a2m's cold gain ranged −32 to −50 % over four
runs.
⁷ From the design's own section: writes against the stack in that run, reads
from the 1.5M-record suite.
⁸ Measured only under a window; see [Pruning](#pruning), steady state.
⁹ No window, standard churn, cold at a 384 MiB cap.
¹⁰ Against current `main` (105a5a9) in the same run, not the stack. Writes as
⁹; reads from the fast bench, at past commits through a bench-only query entry
point. See [cm](#cm-scmtmg4-on-current-main).
¹¹ Against `main` 5da985f in the same run. Writes as ⁹, one cold round; reads
from the fast bench without a window. See
[cmw1](#cmw1-graves-at-the-end-roll-fixes-and-the-grave-sweep).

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
batched or merged structures are optimizations on top. The first such layer is
a2c, a cache of the upper trie levels: cold writes −42 % against a2's −20 %,
same format, same reads.

Of the single changes to a2 (per-table pages in
[Where the cost comes from](#where-the-cost-comes-from)), none improves the
base: one leaf per record (a2r) makes bottom trie rows 3–7 KB and writes more
pages; path-keyed tries with a2 lists (a2t) drop `Stale` but write 2.3× the
pages; partitioned `*Older` (a2e) writes 8 % fewer pages but slows head
queries on large records (owner 8×).

Base, revisited: a2's cap splits an item's history between the live row and
`*Older`. Without such a split, a base is either fully embedded (E/F, blocked
by unbounded rows: a hot container's list grows every commit) or a separate
table. The best separate-table base is smj (stack + merged `Log` + creation
flag): 8 tables, live rows unchanged, no read regression, writes −12 / −18 %
(s300k −2 / −19 %). a2m (a2 + merged `Log`, also 8 tables) stays about twice as
cheap cold (−21 / −50 %, s300k −22 / −55 %) and could go on top as an
optimization. Merging the commit-first tables into one `Log` is free and helps
both. Sub-keys (MDBX `DUPSORT`) give no gain as history layouts (sd, sp, lgd):
an item's entries still land on its own leaf, and busy items get a nested tree
that adds cold reads; the only saving is disk.
An LSM for the history tables (rk: RocksDB beside MDBX, two-phase commit) gives
no gain either: MDBX writes drop by 3100 pages per commit, but commit time stays
at sd's (+4 / −2 %, s300k +21 / −11 %) and warm history reads are 2.4× slower.

Skip chains without a split, revisited: scm (scl's chains, one merged `Log`, one
`Graves`) is the simplest base with no split, 7 tables. Two changes make it the
cheapest design so far: a deleted cell becomes a tombstone in its `Cell` row
(scmt), so one chain spans all of an item's lives and cell graves cost no page,
and each change writes one `Log` row (scmt1). scmt1 writes −25 / −49 % (a2m
−18 / −42 % in the same run) with the fewest pages (5547 vs 7914), head reads
level with the stack and historical reads 0.74 / 0.83. The upper trie cache
still helps cold only (scmtc −56 % cold, warm worse). Under a window, keeping
commit-keyed rows in per-epoch tables and dropping each expired table after
copying its few live trie rows out (scmg) removes the trie GC cost: −3 / −2 %
against the stack without a window, which a window makes +4 / +78 %.

Stamp-only `Index` rows (scmts) bring head ranges back to the stack's level,
and compact trie rows (scmtk) cut `Log` pages at no read cost. A review of
scmtk led to scmtf: bounded deep reads and scan steps, and pruning capped per
commit. It costs cold writes (−35 against −48 %), and the cause was not found.
Generational tables (scmtw) lose once drains reach steady state.

Rolling, at steady state: 700-commit runs show what 300-commit runs missed.
Under a 100-commit window the stack commits 2.5× slower cold than without one,
nearly all of it trie GC through `Stale`. A rolling trie copies still-reached
trie rows forward and drops old commits' trie rows as ranges. With a roll age
of one window (scmtl1) it is −28 / −56 % against the stack with the same
window (cold at 768 MiB), and −41 % cold at 384 MiB. Under the same window
`Stale` (scmtl0) is −40 % warm but +16 % cold at 384 MiB. Three changes each
remove a mechanism:
- dead cells kept in their record's key range (scmtl): one deletion rule, at
  no cost;
- each trie child's reach (scmtm): no rolling bookkeeping, −18 % cold;
- dead containers kept in their term's key range (scmtg): no `Graves`, −5 %
  cold, but wide head range scans +4–10 % warm.

Rebuilding record subtries from cells (scmtx) gives a further −18…−22 %
cold, but doubles cell proof cost.

Direction: scmtmg4 (scmtm + scmtg, roots in `Log`), 4 tables: `Cell`,
`Index`, `Log`, `Superblock`. Against the stack:
- writes −26 / −19 % without a window; with a 100-commit window −13 / −55 %
  and disk −33 % (scmtmg, same run);
- historical reads 0.78–0.81 / 0.58–0.65;
- head reads 1.01 / 0.78;
- the same roots, proofs and results.

The roll age is a number of commits, not a multiple of the window: 50 by
default; 200 was faster at a 50-commit window. scmtx is kept in reserve.

Open items:
- a skewed workload (oldest-first deletes, recent records patched more); so far
  patches and deletes pick records uniformly;
- windows of thousands of commits;
- dead-row build-up without a window;
- hot containers read at a past commit (`#is_live` behind `NOT`);
- metering of historical reads by chain hop;
- the first, uncached sorted head query on 10 KB records (4.0 s against 2.2 s
  on scmtk);
- scmtf's cold gap to scmtk.

### Pruning

100-commit window (`PruningConfig`), churn, against the stack without a window
in the same run (f1):

| | Writes | Pages written / cold reads | Disk |
|---|---|---|---|
| Stack | baseline | 7914 / 5917 | 2096 MiB |
| Stack, window | +12 / +71 % | 12860 / 10194 | 1680 MiB |
| a2 | −16 / −25 % | 6159 / 4420 | 1840 MiB |
| a2, window | −14 / +15 % | 11106 / 7639 | 1408 MiB |
| a2p, window | +6 / +22 % | 11891 / 7349 | 1232 MiB |

- The window's cost is trie GC: `Stale` deletes hit scattered old trie pages,
  and the tries write 5861 pages per commit instead of 989. It hits the stack
  and a2 alike; with a window a2 still beats the stack by 23 / 33 %.
- History pruning itself (a2p) adds +23 % warm and +6 % cold on top and about
  800 pages, mostly trimming `*Older` lists, for 176 MiB less disk. On s300k
  a2p is −32 / −34 % with 880 instead of 1216 MiB.
- Pruned databases read cold head queries about 0.17 slower in two runs (warm
  level), with no change to the read path; likely page reuse scattering live
  pages, not verified.

Window designs (100-commit window, against the stack without a window in
the same run; all prune history except the stack and smj, which prune tries
only):

| | Writes | Pages written / cold reads | Disk |
|---|---|---|---|
| Stack, window | +2 / +59 % | 12860 / 10296 | 1680 MiB |
| a2p, window | −10 / −3 % | 11891 / 7526 | 1232 MiB |
| smj, window | −1 / +56 % | 12787 / 9437 | 1600 MiB |
| sdx, window | +18 / +35 % | 14275 / 10868 | 1408 MiB |
| rt, window | +54 / +211 % | 23143 / 18685 | 1760 MiB |
| scm, window | −2 / +9 % | no probe | 1296 MiB |

- Pruning where the commit already writes does not pay for the tries (rt): a
  route's versions do not share pages with its neighbours' writes, so `Trie`
  writes 11130 pages per commit without a window (vs 989) and 14917 with one.
- History pruning by `Log` commit range is cheap (scm, a2p); trimming each
  touched item's list (sdx: `History` 20094 row writes per commit) is not.

Window designs, second run (same setup, beside the no-window run):

| | Writes | Pages written / cold reads | Disk |
|---|---|---|---|
| Stack, no window | 0 / 0 % | 7914 / 5954 | 2096 MiB |
| Stack, window | +4 / +78 % | 12860 / 10579 | 1680 MiB |
| a2p, window | −6 / +33 % | 11891 / 7571 | 1232 MiB |
| scm2, window | −0 / +48 % | 12217 / 8078 | 1296 MiB |
| scmc, window | +7 / +50 % | 12217 / 7210 | 1296 MiB |
| scmg, window | −3 / −2 % | 7577 / 5343 | 2112 MiB |

- Generational trie storage (scmg) removes the window's trie GC cost: no `Stale`
  rows, no scattered deletes; an expired epoch's few live trie rows are copied
  to `Old` and its table is emptied in one drop. Pages written fall below the
  stack's without a window.
- Survivor check behind it (smj, churn): 13.3 % of trie rows (8.2 % of bytes)
  written by churn commits are still live 100 commits later; index trie depths
  0–3 die within 50 commits; survivors are mostly cell trie rows at depths
  16–17 and 20–21.
- Caveat: with a 100-commit epoch, a 300-commit run sees only the first drain.
  Superseded `Old` rows and dropped tables' pages are not yet reused (disk
  2112 MiB vs scm2's 1296 MiB); steady state is unmeasured.

Steady state (700-commit churn runs, measured on commits 550–699, window 100),
against the stack with the same window, warm / cold. Each block is one run;
details in the designs' sections from scmtf on:

| | Warm | Cold 768 MiB | Cold 384 MiB | Disk |
|---|---|---|---|---|
| Stack | 395 ms | 1822 ms | – | 2832 MiB |
| scmtf (`Stale`) | −36 % | −20 % | – | 1472 MiB |
| scmtr4 (rolling, 4 windows) | −28 % | −51 % | – | 2784 MiB |
| Stack | 435 ms | 1818 ms | 1772 ms | 2832 MiB |
| scmtl0 (`Stale`) | −40 % | −22 % | +16 % | 1440 MiB |
| scmtl (rolling, 4 windows) | −34 % | −56 % | −36 % | 2752 MiB |
| scmtl1 (rolling, 1 window) | −28 % | −56 % | −41 % | 2032 MiB |
| Stack | 316 ms | – | 1912–2132 ms | 2832 MiB |
| scmtl1 | −1 % | – | −42 % | 2032 MiB |
| scmtmg | −13 % | – | −55 % | 1904 MiB |
| scmtmgx | −12 % | – | −63 % | 1536 MiB |

- The 300-commit runs had barely reached steady state: `Stale` GC costs scmtf
  1453 ms cold at commit 550 on, against 655 ms there.
- Without a window rolling does nothing; with one it trades rolling work (warm)
  for range drops (cold). `Stale` deletes land on uncached pages as memory
  shrinks.
- The stack's warm time varies between runs (316–435 ms): its GC spikes
  (mean 381 against median 316 in the last run). The rolling designs' means
  equal their medians.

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
| a2e | 1.07 / 1.02 | 0.83 / 0.83 | 23.6 GB |
| a2r | 1.01 / 0.99 | 0.74 / 0.75 | 24.4 GB |
| a2t | 1.01 / 1.00 | 0.74 / 0.75 | 24.8 GB |
| a2c | 1.01 / 0.99 | 0.74 / 0.75 | 23.6 GB |

a2e–a2c ran later; a2 in that run: 1.01 / 1.00 head, 0.75 / 0.76 historical.

- sl+ walks the index trie for every past posting: expiry ranges 1.8 / 3.7×,
  prefix and exists 2.5 / 2.3×.
- bt decodes a node per level for past points: lookups 1.5 / 1.7×.
- rc's head cost is in sorted queries (1.16 / 1.25×) and point lookups (warm
  1.13×).
- a2e seeks one `*Older` partition per epoch since T: historical point lookups
  1.03 / 1.22×.

Large records: 300k records of about 10 KB, then commits of 1,000 patches that
each change one small cell, then queries at the head and 100 commits back.

| | Patch commit | Growth over 200 commits | Sorted, warm | Other queries |
|---|---|---|---|---|
| Stack | 116 / 234 ms | 0.35 GB | 84 / 74 ms | 1 / 1 |
| No history | 112 / 200 ms | 0.30 GB | 85 / 74 ms | ≈ 1 |
| a2 | 107 / 215 ms | 0.42 GB | 87 / 75 ms | ≈ 1 |
| rc | 199 / 408 ms | 2.1 GB | 9.6 s / 78 ms | ≈ 1 warm, up to 6× cold |
| rc, 11 tables | 199 / 391 ms | 2.1 GB | 8.7 s / 75 ms | ≈ 1 |
| a2e | 107 / 247 ms | 0.42 GB | 94 / 85 ms | owner 8×, others 1.05–1.2× |
| a2r | 153 / 268 ms | 1.9 GB | 89 / 76 ms | ≈ 1 |
| a2t | 150 / 234 ms | 0.38 GB | 88 / 75 ms | ≈ 1 |
| a2c | 96 / 208 ms | 0.42 GB | 89 / 75 ms | ≈ 1 |
| a2m | 108 / 224 ms | 0.42 GB | 87 / 79 ms | ≈ 1 warm; cold sorted head 1.5–1.7× |
| sm | 118 / 237 ms | 0.35 GB | 86 / 73 ms | ≈ 1 |

In the later run the stack is 117 / 234 ms and 85 / 75 ms, a2 104 / 217 ms and
89 / 75 ms. 100 commits back, sorted by expiry takes 121 ms on the stack and
77–78 ms on a2, a2c, a2r and a2t.

a2m and sm ran later (4 runs per query); the stack there is 119 / 226 ms and
86 / 75 ms. The first, uncached sorted head query takes 3.9 / 2.2 s on a2m
against 2.2 / 1.5 s on the stack and sm (a2 in the earlier run: 3.6 / 2.1 s),
so embedded lists cost cold sorted scans on large records. 100 commits back,
a2m sorts in 90 / 81 ms warm against 176 / 119 ms on the stack and sm.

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

Pages per churn commit, from a probe of MDBX's dirty list and major faults per
table (written / cold reads):

| Table | No history | Stack | a2 |
|---|---|---|---|
| `Cell` | 1876 / 391 | 1876 / 504 | 1910 / 501 |
| `Index` | 1426 / 224 | 1426 / 755 | 1464 / 572 |
| `CellTrie` | 461 / 603 | 461 / 1473 | 461 / 1125 |
| `IndexTrie` | 528 / 1275 | 528 / 895 | 528 / 1525 |
| `*History` | — | 3177 / 2327 | — |
| `*ChangeSet` | — | 442 / 2 | 399 / 3 |
| `*Older` | — | — | 1392 / 718 |
| Total | 4295 / 2494 | 7914 / 5958 | 6159 / 4445 |

- The live tables are the floor (about 3300 pages written per commit).
- The tries write little (about 1000 pages) but read the most when cold: old
  nodes are read to rebuild each changed path.
- a2's own cost is `*Older`; the stack's is `*History`.

Later designs, same probe (written / cold reads per churn commit; f1 and m3
runs, stack 7914 / 5917–6125):

| Design | Pages | Note |
|---|---|---|
| a2 | 6159 / 4420 | |
| a2g | 5974 / 4171 | `CellOlder` gone; `CellGraves` 518 / 190 |
| a2k | 6277 / 4481 | `*Older` slightly more |
| a2d | 6236 / 4323 | `*Older` cold reads up (1110 vs 757) |
| a2m | 6153 / 3046 | `Log` 1383 / 1943 vs 1388 / 2555 for the four tables |
| sm | 7908 / 5248 | `Log` 1426 / 2830; `Cell` and `*History` reads drop |
| smj | 7805 / 4706 | `Log` 13.4 K rows instead of 17.7 K |
| sd | 7809 / 5573 | `*History` cold reads 2253 vs 1368 |
| sp | 8587 / 6620 | `IndexPast` 2198 / 1757 (inline container pre-images) |
| lgd | 8024 / 8178 | `Log` cold reads 4566 |
| rk | 4688 / 4107 | MDBX only; process reads incl. RocksDB 4690; `Log` cold reads 3150 |
| rkl | 3305 / 695 | MDBX only; process reads incl. RocksDB 6644 |
| sdx | 8137 / 6075 | `History` 3450 / 2455 vs sd's two tables 3121 / 2269 |
| rt | 17950 / 11335 | `Trie` 11130 / 6616 |
| scm2 | 6348 / 3585 | `Log` 1490 / 2454, `Graves` 1408 / 378 |
| scmc | 6348 / 2261 | `Log` cold reads 1161 (cache) |
| scmg | 6348 / 3527 | `Log0` 1490 / 2440 (no window: one table) |
| scmt | 5648 / 2767 | `Graves` 672 / 195 (index only), `Log` 1490 / 1764 |
| scmt1 | 5547 / 2754 | `Log` 1388 / 1811, 13373 rows (scmt 22853) |
| scmtc | 5648 / 1782 | `Log` cold reads 1007 (cache) |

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

### a2e. Partitioned `*Older`

- `*Older` keyed `commit/64 ‖ key`: spills and deleted lists land in the
  current partition, which stays small and hot.
- `*Older` pages 891 / 290 instead of 1392 / 718; writes −19 / −36 %.
- Costs: a read at T seeks one partition per epoch since T (historical point
  lookups 1.22× cold); head queries on 10 KB records 5–15 % slower and owner 8×,
  cause not found. Dropped.

### a2r. One cell-trie leaf per record

- The cell trie gets one leaf per record; its cells' hashes live in the leaf's
  parent branch row, so a patch rewrites one row instead of a leaf and a branch.
- `CellTrie` writes 1320 pages instead of 461: bottom branch rows grow to
  3–7 KB. Writes −6 / −23 %; 10 KB-record patches 1.5× slower with 4.6× the
  growth. Changes roots and proofs. Dropped.

### a2t. Path-keyed tries with a2 lists

- Trie nodes keyed by route with a2's capped lists, like cells: no `Stale` and
  no trie GC, one history mechanism (14 tables).
- Every node change also writes a `*ChangeSet` and maybe an `*Older` row:
  14046 pages per commit against 6159. Writes +27 / +5 %; `*TrieOlder` needs
  its own pruning. Dropped.

### a2c. a2 with an upper trie cache

- Keeps the trie's upper levels (index routes ≤ 4, cell routes ≤ 15, ≤ 64 MiB)
  in memory, filled at seal; same format, roots and proofs.
- Trie cold reads 1093 instead of 2650 per commit; writes −13 / −42 %
  (s300k −24 / −42 %); queries as a2.
- Must keep metering independent of hits and drop a rolled-back commit's nodes.

### a2g. Graves in `*ChangeSet`

- A deleted cell's list goes into its `CellChangeSet[d ‖ key]` row
  (`pre-image ‖ list`), and `CellGraves[id]` (user records) or `[id ‖ name]`
  finds d; `IndexOlder` unchanged.
- Writes −21 / −24 % against a2's −18 / −18 %; about 700 grave rows per
  commit. Small gain, one more table.

### a2k. Chunked `*Older`

- `*Older[item ‖ newest]` chunks, insert-only instead of rewriting one growing
  row.
- No gain: an insert descends to the same page; head warm 1.05.

### a2d. `DUPSORT` `*Older`

- `*Older` as MDBX `DUPSORT`, duplicates `newest ‖ chunk` (≤ about 178 B; the
  cap is 2022 B with 4 KiB pages). Adds `put_dup`, `get_both_range`,
  `next_nodup` to the storage API.
- Pages and writes as a2g (−19 / −29 % against a2's −16 / −25 %).

### a2m. a2 with a merged `Log`

- `CellChangeSet`, `CellTrie`, `IndexChangeSet` and `IndexTrie` become one
  `Log[c ‖ kind ‖ rest]`; `Stale` keys `commit ‖ Log key`. 8 tables: `Cell`,
  `CellOlder`, `Index`, `IndexOlder`, `Log`, `Roots`, `Stale`, `Superblock`.
- A commit's pre-images and trie nodes share adjacent pages: cold reads −31 %
  (3046–3094 vs 4420–4478), writes −21 / −32…−50 %, s300k −22…−32 / −47…−55 %.
- Queries as a2; on 10 KB records the first cold sorted head query is 1.5–1.7×
  the stack, as in a2.

### a2p. a2 with history pruning

- In the commit's own transaction, floor = max(stored, head − W): range-delete
  `*ChangeSet` rows below it; a flag on the row marks deletions, whose
  `*Older` row goes too; lists are trimmed below the floor when rewritten.
- History pruning costs +23 / +6 % on top of trie GC; see
  [Pruning](#pruning).

### sm. Stack with a merged `Log`

- The stack with a2m's `Log`: 8 tables, `*History` and live rows unchanged.
- −6 / −13 % (s300k +10 / −14 %); reads as the stack, including 10 KB records.
  The stack's empty creation pre-images make `Log` a third larger than a2m's,
  and its trie reads do not drop.

### smj. sm with the creation flag

- sm plus J: no pre-image row on creation; the history row's flag marks it.
- −12 / −18 % (s300k −2 / −19 %), disk −80 MiB; reads as the stack.
- The best base without a split of one item's history.

### sd. smj with `DUPSORT` history

- `*History` as `DUPSORT|DUPFIXED`, key = item, one 8-byte
  `commit << 1 | created` per change: insert-only, no growing row.
- −5 / −18 % (s300k +4 / −18 %), disk −48 MiB, reads as smj; `*History` cold
  reads up from nested trees. `DUPSORT` lowers the key limit for every table
  (1980 vs 2022 B at 4 KiB pages). No gain.

### sp. History and pre-images per item

- `CellPast` / `IndexPast` as `DUPSORT`, one duplicate per change
  `c ‖ tag ‖ pre-image`, inline up to 1024 B, larger ones in `Log`; a read at
  T is one seek.
- −3 / +4 % (s300k −1 / −7 %): container pre-images bloat `IndexPast`; no
  per-commit list of changed items, so pruning becomes a sweep. Dropped.

### lgd. `DUPSORT` `Log` by commit

- `Log[c]` with duplicates `kind ‖ len ‖ rest ‖ tag ‖ value`, large values in
  `LogLarge`: the commit is stored once.
- −2 / +25 % (s300k +10 / −7 %): every trie write looks up and replaces a
  duplicate, and `Log` cold reads nearly double. Dropped.

### rk. History tables on RocksDB

- sd with `CellHistory` / `IndexHistory` in a RocksDB `TransactionDB` at
  `<db>/history`, live tables, `Log`, `Roots`, `Stale` on MDBX. Keys
  `item ‖ dup`, prefix Bloom per item, 8 MiB block cache, WAL synced.
- Atomic by two-phase commit: RocksDB prepare (synced), MDBX commit, RocksDB
  commit; on open, prepared transactions resolve by MDBX's last commit. Three
  fsyncs per commit (the Rust crate can't skip the second RocksDB sync).
- +4 / −2 % (s300k +21 / −11 %): MDBX pages written fall 7809 → 4688, but the
  extra fsyncs, existence reads per put, and RocksDB CPU eat the saving; cold
  `Log` reads rise (less page cache under the 768 MiB cgroup). Head reads
  0.95 / 0.85, history reads 2.41 / 1.09 (warm seeks through the LSM levels).
  No gain.

### rkl. rk with `Log` on RocksDB

- Pre-images and tries on RocksDB too; trie GC deletes become tombstones.
- +27 / −7 % (s300k +39 / −6 %): trie reads during seal go through the LSM.
  History reads 2.55 / 1.16. Dropped.

### sdx. sd done right

- sd with one `History[kind ‖ item]` (`DUPSORT|DUPFIXED`), `MDBX_APPENDDUP`
  for new changes, `subpage_reserve_prereq = 0`, `prefer_waf_insteadof_balance`,
  and the `DUPSORT` key limit on that table only.
- Window: appending an item's change drops its changes ≤ floor on the same
  page; `Log` pre-images go by commit range; deleted items get a grave row in
  `Log` and lose their changes when it leaves the window.
- +1 / +8 % (window +18 / +35 %): `History` writes and cold reads stay at sd's
  two tables (3450 / 2455); the knobs do not lower cold reads, and trimming on
  every append doubles history row writes under a window. No gain.

### rt. Route-keyed versioned tries

- smj with both tries in `Trie[kind ‖ len ‖ route ‖ !c]` (newest first) and no
  `Stale`: a write drops the route's versions older than the newest ≤ floor;
  removed routes are listed in `Log` and dropped when their commit leaves the
  window. Node format, roots and proofs unchanged.
- +44 / +62 % (window +54 / +211 %), DB 5.9 GB vs 4.5 GB: each changed node
  lands on its own page (11130 pages vs 989 commit-keyed), and seal reads
  scatter the same way. Dropped; commit-keyed tries stay.

### scm. Skip chains with a merged `Log`

```
Cell[key] / Index[key]   → value ‖ chain node              (only value hashed)
Log[c ‖ kind ‖ rest]     → pre-images, links, deletions, cell trie, index trie
Graves[kind ‖ key]       → each deleted life's last node
Roots, Stale, Superblock
```

- scl plus a2m's `Log` merge: 7 tables, a fixed-size node in the live row, no
  lists, caps or spills.
- Window: history rows below the floor go by `Log` commit range; chain walks
  stop at the floor; a grave is trimmed when its deletion row leaves the window.
- −16 / −29 % (a2m −23 / −38 % in the same run); window −2 / +9 % (a2p
  −10 / −3 %) with the smallest disk (1296 MiB). Head 0.97 / 0.89, historical
  0.89 / 0.78. Built on sclq, which has no page probe and 71 failing tests
  (scm fixes one).

### scm2. scm on the current base

- The same design rebuilt on sm: tables Cell, Index, Log, Graves, Roots, Stale,
  Superblock; all tests pass; has the page probe.
- −14 / −34 % (a2m −18 / −35 % in the same run); window −0 / +48 % (a2p
  −6 / +33 %). Head 0.88 / 0.99, historical 0.79 / 0.91, 0 mismatches.

### scmc. scm2 with an upper trie cache

- a2c's cache in the branch manager: index routes ≤ 4, cell routes ≤ 15,
  ≤ 64 MiB. A commit's nodes enter the cache only after it commits; superseded
  rows leave it then. Metering does not use cache hits.
- Cold −47 % (`Log` cold reads 2454 → 1161) but warm −12 % (scm2 −14 %), and no
  gain under a window (+7 / +50 %): the window's cost is GC deletes, not seal
  reads.

### scmd. Trie rows grouped by depth

- Not built: trie keys are already `c ‖ kind ‖ depth ‖ route`.

### scmg. Generational commit-keyed tables

```
Cell, Index, Graves          as scm2
Log0, Log1, Log2             Log rows of epoch e in Log{e mod 3}, epoch = c / E
Old[c ‖ kind ‖ route]        trie rows that outlived their epoch, keys unchanged
Roots, Superblock            (+ epoch length, drain progress)
```

- E = the window. `Stale` becomes a `Log` kind. A trie read for (c, route)
  goes to epoch(c)'s table while it exists, else to `Old`.
- When an epoch is wholly below the floor its table is drained over the next
  epoch, one commit's rows per commit, inside each commit: live trie rows are
  copied to `Old`, history and dead rows are skipped; then the table is emptied
  in one `mdbx_drop` (del = false). `Old` rows are GC'd one by one when
  superseded.
- No window: −14 / −40 % (same code path as scm2); window −3 / −2 %, pages
  written 7577 vs the stack's 12860 with a window and 7914 without. Head
  0.87 / 0.96, historical 0.78 / 0.92, 0 mismatches.
- Limits: about 12 % of copied rows die during their drain (liveness is fixed
  at drain start); `Old` garbage and old history stay up to about 2E; turning
  a window on for a large unpruned database makes the first drain heavy.

### scmt. Deleted cells as tombstones

- scm2, but deleting a cell overwrites its `Cell` row with a tombstone (no
  value, the deletion's node; a flag in the row's trailer) on the page the
  delete dirties anyway. The deletion is an ordinary chain change; a
  re-creation continues the same chain (empty pre-image = absent before), so
  one chain spans all lives. Index deletions keep `Graves`.
- Tombstones are invisible to head reads, the trie, proofs and metering (a test
  checks charges equal scm2's). Window: a tombstone goes when its deletion row
  leaves it.
- −26 / −48 % (scm2 −16 / −29 %, a2m −18 / −42 % in the same run): `Graves`
  1408 → 672 pages written. Head 0.92 / 1.01, historical 0.76 / 0.82,
  0 mismatches.
- Cost: without a window `Cell` keeps dead rows (about 0.7 tombstones per live
  row after the churn run); head scans step over them uncharged.

### scmt1. One `Log` row per change

- scmt with `c ‖ kind ‖ item → deleted ‖ links ‖ pre-image` instead of
  separate pre-image, links and deletion rows; four `Log` kinds in all.
- −25 / −49 %, the fewest pages written (5547; `Log` rows 22853 → 13373); head
  0.90 / 1.01, historical 0.74 / 0.83. Equal to scmt within noise, slightly
  shorter code. Hops now read whole change rows; deep walks over large index
  pre-images not measured separately.

Full comparison (after a feature review and fixes: format 3, commits must
increase per item, full u64 commits, corrupt rows are errors, stack history
tests restored; 794 tests pass). Writes: mean of 2 rounds, against the stack
without a window, warm / cold:

| | churn | s300k | churn pages written / cold reads | Disk (churn) |
|---|---|---|---|---|
| Stack | 0 / 0 % | 0 / 0 % | 7914 / 6057 | 2096 MiB |
| No history | −30 / −49 % | −28 / −47 % | 4295 / 2566 | 1456 MiB |
| scmt1 | −27 / −47 % | −33 / −47 % | 5547 / 2699 | 1840 MiB |
| Stack, window 100 | +4 / +59 % | −3 / +6 % | 12860 / 10495 | 1680 MiB |
| scmt1, window 100 | −14 / +11 % | −33 / −46 % | 11728 / 7309 | 1232 MiB |

- scmt1 commits about as fast as no history; with a window it pays the stack's
  trie GC (`Stale` 16160 deletes per commit), now the only large cost left.
- Query suite (1.5M records, 250 churn commits; 0 mismatches over 170
  points): head 1.00 / 1.02, historical 0.81 / 0.75 (no history: head
  1.01 / 1.00). Head expiry ranges 1.10 / 1.09 (`count_exp_10pct` 233 vs
  203 ms warm), prefix/exists 1.06 / 1.06; created ranges 0.70 / 1.05.
  Historical sorted pages 0.61 / 0.11 (`sorted_exp_10pct` 10 back: 0.42 s
  against 23.6 s), counts cold 1.19 (first run only; warm 1.03). DB 23.7 GB
  (stack 26.2, no history 21.5).
- Large records: patch commits 102 / 220 ms (stack 120 / 235, no history
  114 / 216), growth over 200 commits 0.46 GB (stack 0.35); sorted head warm
  89 / 80 ms (stack 86 / 74); 100 back 93 / 81 ms (stack 178 / 120).

### Head index ranges on scmt1: scmts, scmtb, scmtn

scmt1's head expiry ranges ran 1.10 / 1.09 and prefix/exists 1.06 / 1.06: each
`Index` row carries its node and a length byte (expiry entries 53.4 B against
46.6 B on the stack), and `Index` leaves are only 59 % full (72 % with bare or
stamp rows), so a 300k-record DB has 23,984 `Index` leaf pages against 18,490
with bare rows.

- scmts: `Index` row = container ‖ stamp (last change's commit and created
  flag, a reversed varint, about 3 B, no length byte); links come from that
  change's `Log` row, so an index change reads it (one extra read).
- scmtb: `Index` rows hold the stack's bytes; each container's current node
  sits in its `Graves` row (one read and write per index change; `Graves`
  3 → 68 MiB).
- scmtn: every node narrower: `node ‖ value` with no length byte, 2 skip levels
  (8, 256) instead of 4.

Churn writes (1 round) and the query suite (1.5M records, head and 100 back;
0 mismatches), against the stack, cold / warm for reads:

| | Writes | Pages written / cold reads | Head, all | Head expiry | Head prefix/exists | Historical, all |
|---|---|---|---|---|---|---|
| scmt1 | −26 / −45 % | 5547 / 2624 | 1.02 / 1.04 | 1.09 / 1.13 | 1.08 / 1.08 | 0.84 / 0.75 |
| scmts | −26 / −40 % | 5484 / 2772 | 0.98 / 1.01 | 1.02 / 1.01 | 1.02 / 1.03 | 0.86 / 0.73 |
| scmtb | −24 / −30 % | 6004 / 3272 | 1.00 / 1.01 | 0.99 / 1.00 | 1.00 / 0.99 | 0.95 / 0.76 |
| scmtn | −28 / −48 % | 5301 / 2330 | 0.99 / 1.00 | 1.04 / 1.02 | 1.02 / 1.03 | 1.06 / 0.75 |

- Stamp rows (scmts) bring head ranges back to the stack's level for a few
  points of cold writes (`Log` cold reads 1707 → 1844). Bare rows (scmtb) match
  the stack exactly but give up a third of the cold write gain. Narrow nodes
  (scmtn) write best and nearly fix head ranges, but two skip levels make cold
  historical reads slower (common values 1.76, counts 1.97 cold).

### On scmts: scmtz, scmtw, scmtk

- scmtz: `Cell` rows also `value ‖ stamp` (one row format; a tombstone is a
  stamp with a deleted flag); a change to a cell that wasn't just created
  reads its last change's `Log` row. `Cell` entries shrink only 1.2 B: most
  cells are creations whose node was already about 2 B.
- scmtw: scmts with scmg's per-epoch `Log0..2` and `Old` (E = window), no
  `Stale`; 9 tables.
- scmtk: stored trie rows keep the hashed payload but write each branch
  child's commit as a varint of `row commit − child commit` and each leaf
  child's path without the bytes the route already gives. Trie rows 13–16 %
  smaller; roots unchanged (tested against scmts).

Churn writes, against the stack without a window (window 50 = 6 epochs in the
run, so drains reach steady state), and the query suite (1.5M records, head
and 100 back, 0 mismatches):

| | Writes | Pages written / cold reads | Head, all | Historical, all | Query DB |
|---|---|---|---|---|---|
| scmts | −27 / −49 % | 5484 / 2724 | 0.98 / 1.01 | 0.85 / 0.72 | 23.7 GB |
| scmtz | −26 / −47 % | 5369 / 2699 | 0.97 / 1.01 | 0.84 / 0.71 | 23.6 GB |
| scmtw | −24 / −49 % | 5484 / 2693 | 0.98 / 1.00 | 0.86 / 0.73 | 23.7 GB |
| **scmtk** | **−29 / −53 %** | **5341 / 2360** | 0.97 / 1.00 | 0.84 / 0.72 | **20.5 GB** |
| Stack, window 50 | +4 / +99 % | 12988 / 9203 | | | |
| scmts, window 50 | −14 / −21 % | 11602 / 4666 | | | |
| scmtw, window 50 | −3 / −7 % | 9287 / 5698 | | | |

- scmtk is a clear gain at no read cost: `Log` 1388 → 1246 pages written,
  1819 → 1517 cold reads, query DB −13 %. It does not depend on the history
  design (the stack's trie rows have the same layout).
- scmtz is neutral (within noise) but makes cells and index share one row
  format and shortens the code.
- scmtw loses to scmts under a window once drains reach steady state: `Old`
  takes 2750 pages written per commit (survivor copies plus their one-by-one
  GC), and cold reads rise; disk 1408 vs 976 MiB. scmg's earlier win (one
  drain in the run) does not hold. Dropped.

### New base: scmtk and scmtzk, full comparison

- scmtk = scmts + compact trie rows; scmtzk = scmtz (stamps for cells too) +
  compact trie rows, format marker 4. 800 tests pass, roots unchanged.
- Writes (mean of 2 rounds, against the stack without a window, warm / cold;
  window = 100 commits):

| | churn | s300k | churn, window | s300k, window |
|---|---|---|---|---|
| Stack | 0 / 0 % | 0 / 0 % | +5 / +37 % | −1 / +5 % |
| scmtk | −22 / −51 % | −29 / −57 % | −9 / +16 % | −30 / −56 % |
| scmtzk | −23 / −43 % | −29 / −56 % | −11 / −1 % | −28 / −55 % |

- scmtzk's cell stamps cost cold churn writes (−43 against −51 %): a change to
  an existing cell reads its last `Log` row. Cold window runs are noisy
  (rounds 805 / 638 ms for scmtk, 770 / 944 ms for the stack).
- Pages written / cold reads per churn commit: stack 7914 / 5888, scmtk
  5341 / 2348, scmtzk 5227 / 2445; with the window: stack 12860 / 10298,
  scmtk 11368 / 6360 (`Stale` and trie GC still the window's cost).
- Query suite (1.5M records, head and 0/10/100/250 back, 0 mismatches over 170
  points), against the stack, cold / warm:

| | Head, all | Head expiry | Head prefix/exists | Historical, all | DB |
|---|---|---|---|---|---|
| scmtk | 0.99 / 1.00 | 1.01 / 1.02 | 1.01 / 1.02 | 0.83 / 0.73 | 20.5 GB |
| scmtzk | 1.01 / 1.03 | 1.02 / 1.06 | 1.03 / 1.04 | 0.83 / 0.74 | 20.4 GB |

- Large records: patch commits scmtk 108 / 215 ms, scmtzk 104 / 203 ms (stack
  117 / 233); growth over 200 commits 0.42 / 0.30 GB (stack 0.35). Warm
  queries level; 100 back sorted 92 / 78 ms (stack 180 / 122). The first,
  uncached sorted head query is slower (scmtk 4.0 s, stack 2.2 s; no history
  3.2 s in m8), so cold head sorted 1.6× and counts 1.55× on the first run.
- scmtk is the base: head reads level, historical about 20–25 % faster,
  writes −22…−29 / −51…−57 %, DB −22 %.

### Ground-up designs on scmtk: scmtr, scmta, scmti, scmtv, scmtq

Five designs that change one mechanism of scmtk each.

- **scmtr. Rolling trie.** `Stale` and its sweep are gone. Each commit rewrites
  under itself the live trie rows of commit h − W (with their parents), so a
  commit's trie rows are dropped as one `Log` range once nothing retained
  reaches them. Superseded rows go to `Dead[c ‖ superseding ‖ kind ‖ route]`;
  `Rolled[h]` keeps pruning exact when the window changes. 8 tables. Every live
  row is rewritten once per W commits: fewer pages at W = 100, more at W = 10
  (29.5k against 21.8k), DB +60 % at W = 100. With no window, same as scmtk.
- **scmta. Authenticated chains.** Superseded trie rows are deleted in the
  commit that supersedes them, and proofs read O(1) rows. Tombstones and graves
  are never pruned.
- **scmti. Id-major index trie.** Index trie route keyed by record ID first.
  Index trie rows −29 % on create-only commits, DB −11 % (small runs);
  completeness proofs 4–5× larger; the state root changes (the `#roots` cell
  holds the index root).
- **scmtv. Deletion vectors.** A record delete writes its ID to one of two
  `Deleted` rows (by sweep parity) instead of every container that holds it.
  Reads subtract both rows. A sweep cleans 1024 containers per commit; a
  container written for another reason is cleaned too. A dead ID is gone
  after at most two sweeps (record IDs are never reused). State root unchanged;
  the index root differs once anything is deleted. Dead containers wait up to
  one sweep (about 640 commits at 650k containers).
- **scmtq. Authenticated log, no tries.** Every chain row in `Log` is a log
  entry holding a leaf, its key and the next live key. Each commit's entries
  form a binary tree whose root is one leaf of an MMR (`Mmr`); a bitmap of
  current bits marks the live entries. Root = `H(leaves ‖ MMR bag ‖ bitmap
  root)`. Absence is proven by the gap between a live key and its next key.
  With a window, a cursor re-appends the oldest live entries (`Moved`), and
  `Log` is dropped by range below it. `Stale` is gone; 8 tables. Roots depend
  on history (equal states reached differently differ) and on whether pruning
  is on. Writes no longer re-verify rows against the root; some proofs take
  O(commits) to build.

Churn writes (m12; N = 300k, cold / warm on one rerun each, ms and change
against the stack with no window):

| | Warm | Cold | Pages | Cold reads | Warm, W=100 | Cold, W=100 | Pages, W=100 | Cold reads, W=100 |
|---|---|---|---|---|---|---|---|---|
| Stack | 268 | 678 | 7914 | 5961 | 271 (+6 %) | 931 (+53 %) | 12860 | 10400 |
| scmtk | −24 % | −53 % | 5341 | 2424 | −7 % | −5 % | 11368 | 6451 |
| scmtr | −24 % | −48 % | 5341 | 2479 | +10 % | −5 % | 7522 | 5621 |
| scmta | +22 % | −15 % | 12226 | 3312 | +28 % | −28 % | 12226 | 1914 |
| scmti | −27 % | −51 % | 5325 | 2454 | +11 % | −7 % | 11176 | 6391 |
| scmtv | −36 % | −57 % | 3864 | 2318 | +16 % | −22 % | 9079 | 4725 |
| scmtq | −4 % | −64 % | 4972 | 90 | +44 % | −28 % | 9061 | 1854 |

- scmtv: Index 611 pages against 1400, Graves 100 against 672.
- scmtq: almost no cold reads (no trie walk); warm cost is hashing, and with a
  window `Moved` (3500 pages).
- scmtr: fewest pages with a window, but rolling costs CPU.
- scmta: deleting superseded rows in the commit more than doubles `Log`.
- Query suite (1.5M records, head and 100 back, 0 mismatches over 68 points),
  against the stack, cold / warm:

| | Head, all | Head prefix/exists | Head expiry | Head point | Historical, all | DB |
|---|---|---|---|---|---|---|
| scmtk | 0.97 / 0.99 | 1.01 / 1.03 | 1.00 / 1.02 | 1.01 / 0.97 | 0.84 / 0.73 | 20.5 GB |
| scmtr | 0.97 / 1.01 | 1.01 / 1.01 | 1.02 / 1.04 | 1.00 / 0.97 | 0.84 / 0.72 | 20.5 GB |
| scmta | 0.97 / 1.01 | 0.91 / 1.05 | 1.03 / 1.03 | 1.33 / 0.96 | 0.84 / 0.73 | 10.3 GB |
| scmti | 0.98 / 0.99 | 1.01 / 1.02 | 1.01 / 1.02 | 0.99 / 0.98 | 0.84 / 0.72 | 15.1 GB |
| scmtv | 1.21 / 1.32 | 1.31 / 1.83 | 1.38 / 1.87 | 1.23 / 1.12 | 1.07 / 0.86 | 19.0 GB |
| scmtq | 1.08 / 1.03 | 0.89 / 1.05 | 1.12 / 1.04 | 1.77 / 1.20 | 0.88 / 0.75 | 10.7 GB |

- scmtv: head ranges step over dead IDs and dead containers, up to 1.9× warm.
  Fails the first priority.
- scmtq: cold point reads 1.77×.
- scmta and scmtq halve the DB (no retained trie rows); scmti −26 %.
- scmtk stays the base. scmti matches it with a smaller DB but bigger
  completeness proofs; scmtr only pays off with a large window.

### scmtc. scmt with the upper trie cache

- −19 / −56 %: the cache cuts cold `Log` reads (1764 → 1007) but costs warm
  time again, as in scmc.

### scmtf. scmtk with the review fixes

A review of scmtk (differential reads, receipts and roots against the stack on
MDBX and memory) led to these fixes:
- **Deep reads:** skip levels stopped at 256-commit blocks, so a read D commits
  back took about D/256 hops (788 at 200k back). The levels are now 2^2, 2^4,
  2^6, 2^8, 2^12, 2^16, 2^20 and 2^24 commits. That is at most 3 hops per
  level up to 256 commits back, and about 75 hops in all up to 2^24.
- **Bounded scan steps:** cells removed from a live record go to `Graves`, so
  a live record's scans never step over tombstones. Every metered path reads
  the same rows on a record full of removed and deleted cells as on a clean
  one.
- **Pruning** is capped per commit. A window turned on over a long history
  catches up over several commits.
- Same-commit re-creation is refused, historical reads parse rows in place,
  and the weakened tests are repaired.

819 tests pass, the diff tests are byte-identical and smokes show
0 mismatches.

Writes against the stack without a window; window 100, 300-commit run:

| | churn | s300k | churn, window | s300k, window |
|---|---|---|---|---|
| Stack | 0 / 0 % | 0 / 0 % | +3 / +54 % | −7 / +5 % |
| No history | −31 / −44 % | −29 / −43 % | – | – |
| scmtk | −23 / −48 % | −33 / −58 % | −11 / +16 % | −34 / −57 % |
| scmtf | −21 / −35 % | −33 / −59 % | −9 / +6 % | −32 / −54 % |

- Query suite (1.5M records, 0 mismatches over 170 points), cold / warm: head
  0.99 / 1.00, historical 0.84 / 0.73; DB 20.5 GB (stack 26.2, no history
  21.5). Large records: patch commits 110 / 215 ms (stack 117 / 233).
- **Cold gap to scmtk:** scmtf takes about 700 more cold `Log` faults per
  commit with the same `Log` reads (13,897 per commit), and `Graves` reads go
  from 813 to 2011. Four suspects were ruled out:
  - the deeper levels: scmtf with scmtk's four levels is just as slow;
  - the new-record `Graves` check;
  - the per-container re-creation check;
  - `Graves` itself: scmtl keeps the gap.

  The cause is in one of the other fixes and wasn't found.

### Prototypes on scmtf: scmtp, scmtr4, scmtd

- scmtp: trie tables keyed by route, so a superseded version is deleted on the
  page its successor is written to; no `Stale`.
- scmtr4: scmtr's rolling trie on scmtf, with a roll age of 4 windows: each
  still-reached trie row is copied once per 4 windows instead of once per
  window.
- scmtd: every deleted cell goes to `Graves` (no tombstones), so `Cell` holds
  only live rows and scans are the stack's.

Window 100 at steady state (700-commit run, commits 550–699), ms per commit:

| | Warm | Cold 768 MiB | Cold pages read | Disk |
|---|---|---|---|---|
| Stack, no window | 280 | 735 | 7000 | 4672 MiB |
| Stack, window | 395 | 1822 | 14242 | 2832 MiB |
| scmtf | 253 | 1453 | 10514 | 1472 MiB |
| scmtd | 262 | 1425 | 10680 | 1456 MiB |
| scmtr4 | 285 | 900 | 9259 | 2784 MiB |
| scmtp | 453 | 1914 | 19357 | 1824 MiB |

- Without a window, against the stack: scmtf −23 / −37 %, scmtr4 −24 / −32 %
  (the same code there), scmtd −20 / −25 %, scmtp +27 / +33 %.
- scmtp: each of the ~16k trie rows a commit writes lands on its own page
  (+216 % pages without a window, +76 % with one). As with rt, commit-keyed
  trie rows are worth more than any GC saving.
- scmtr4: −38 % cold against scmtf, +13 % warm (rolling work), disk 1.9× (trie
  rows kept for 5 windows).
- scmtd: 7–13 points behind scmtf cold, from more cold `Graves` reads.

### scmtl. Dead cells inside the record

- scmtr4 with every deleted cell, whether its record was deleted or it was
  removed, kept as a dead row in its own record's key range:
  `Cell[record_id ‖ 0xFF ‖ name]`, holding the deletion's node.
- Raw names (record keys in `#recordKeys`) can start with `0xFF`. Stored names
  from `0xFE` up get a `0xFE` byte in front, which keeps their order.
- A scan of a live record stops before `0xFF`. A scan across records reseeks
  past a deleted record's dead rows in one step. Creating a record takes one
  more point read, for a dead `#key` row.
- This leaves one rule for deleted cells instead of tombstones plus cell
  graves. `Graves` keeps only index containers, so there are 6 tables.

No window, ms per commit:

| | Warm | Cold | Cold pages read | `Log` faults | `Graves` pages written |
|---|---|---|---|---|---|
| scmtk | 183 | 365 | 2438 | 1484 | 672 |
| scmtf | 206 | 410 | 3211 | 2191 | 1013 |
| scmtl | 213 | 417 | 3180 | 2190 | 687 |

- Window 100, steady state: scmtr4 283 / 862 ms, scmtl 288 / 846 ms; disk
  2784 / 2752 MiB.
- Queries (300k records, 0 mismatches), against the stack, cold / warm: head
  0.85 / 1.00, 100 back 0.75 / 0.89; DB 3.6 against 4.5 GB.
- `Graves` pages return to scmtk's level. Cell writes rise instead, because a
  record delete writes dead rows rather than tombstones in place.

### Memory pressure: stack against scmtl

Memory caps are a share of the stack's DB, the same for both: 2.1 GB for
writes, and 4.5 GB for the 300k query suite. scmtl's DBs are smaller (1.7 and
3.6 GB).
- **Writes:** no-window churn, commits 200–299.
- **Queries:** 34 queries at the head and 100 back, a warm-up pass then a
  measured pass, inside the cap.

Single runs:

| Memory | Stack | scmtl | Change | Cold pages read | Head | 100 back |
|---|---|---|---|---|---|---|
| all | 268 | 212 | −21 % | 0 / 0 | 1.05 | 0.93 |
| 50 % | 546 | 274 | −50 % | 4388 / 1314 | 1.03 | 0.83 |
| 25 % | 735 | 549 | −25 % | 7684 / 5223 | 0.83 | 0.74 |
| 10 % | 903 | 954 | +6 % | 10679 / 10533 | 1.06 | 0.66 |
| 5 % | 1120 | 1105 | −1 % | 15044 / 13106 | 1.02 | 0.63 |

- **Writes gain most when about half the DB fits.** scmtl's hot set (live
  tables plus recent `Log`) fits; the stack's scattered history bitmaps don't.
  At 10 % or less, both are dominated by random reads of live `Cell` and
  `Index` pages.
- **Historical reads gain more the less fits:** the whole suite takes 6.8 s
  against 13.3 s at 5 %.
- **Head reads are level,** except two sorted queries that read the `Cell` rows
  of tens of thousands of records:
  - `sorted_active_created` at 10 %: 76 → 522 ms;
  - `sorted_exp_10pct` at 5 %: 61 → 477 ms.

  `Cell` rows carry the node, so the working set leaves memory a little
  earlier.
- **Every earlier cold number** (768 MiB, about 37 % of the stack's DB) sits
  near the peak of the curve.

### scmtl0 and scmtl1. `Stale` or rolling, and the roll age

- scmtl0: scmtl with `Stale` trie GC instead of the rolling trie; 7 tables.
- scmtl1: scmtl with a roll age of 1 window.

Window 100, steady state, ms per commit, against the stack with the same window:

| | Warm | Cold 768 MiB | Cold 384 MiB | Disk |
|---|---|---|---|---|
| Stack | 435 | 1818 | 1772 | 2832 MiB |
| scmtl0 | 261 (−40 %) | 1426 (−22 %) | 2053 (+16 %) | 1440 MiB |
| scmtl, 4 windows | 288 (−34 %) | 806 (−56 %) | 1131 (−36 %) | 2752 MiB |
| scmtl1, 1 window | 312 (−28 %) | 793 (−56 %) | 1044 (−41 %) | 2032 MiB |

- Cold pages read per commit at 384 MiB: stack 18.9k, scmtl0 16.4k, scmtl
  13.0k, scmtl1 11.5k.
- Without rolling, `Stale` deletes land on old, uncached pages as memory
  shrinks.
- 1 window against 4: equal or better cold, 26 % less disk, 8 % slower warm.

### On scmtl1: scmtm, scmtx, scmtg

- **scmtm. Reach-guided rolling.** Each branch child stores its reach, the
  oldest commit of any row in its subtrie, as a varint of the child's commit
  minus it. Each root carries its reach too (`hash ‖ commit ‖ reach`).
  - The roll descends only into children whose reach is older than the roll
    bound, so it needs no `SUPERSEDED` listings and no scan of old commits.
  - `Log` loses 3.4M listing rows in the bench DB, which is 4 % smaller.
  - Reach is routing data, outside the hash.
- **scmtx. Virtual record subtries.** Branches inside a user record (below the
  record-ID levels) are not stored: the parent keeps the subtrie's hash.
  - A commit or proof that enters the record rebuilds the subtrie from the
    record's cells: from `Cell` at the head, from the cells at T otherwise.
  - System records stay stored.
  - Cell trie rows −74 % and DB −24 %, for about 200 more lines.
- **scmtg. Dead containers in `Index`.** A deleted container's dead row is
  `Index[termKey ‖ 0xFF ‖ hi48]`, after its term's live containers.
  - Scans reseek past a term's dead region.
  - `Graves` goes, leaving 5 tables.
  - No live `hi48` may start with `0xFF`, so record IDs from `0xFF·2^56` up
    can't be indexed. The allocator reaches them only after about 2^64
    creations.

Window 100, steady state, ms per commit against scmtl1 (cold: two rounds at
384 MiB):

| | Warm | Cold, rounds 1 / 2 | Faults per commit | Disk |
|---|---|---|---|---|
| scmtl1 | 307 | 1078 / 1265 | 12.3k | 2032 MiB |
| scmtm | 285 (−7 %) | 946 / 964 (−18 %) | 9.9k | 1920 MiB |
| scmtx | 294 (−4 %) | 900 / 930 (−22 %) | 9.5k | 1632 MiB |
| scmtg | 306 (0 %) | 1043 / 1191 (−5 %) | 11.1k | 2000 MiB |

- scmtm: `Log` writes 53k → 34k per commit (no listings), `Log` faults
  8.0k → 6.4k.
- scmtx: `Log` faults 8.0k → 5.6k, because a changed record's trie rows are no
  longer read from random `Log` pages. Warm gains little: rehashing records
  from their cells costs CPU.
- scmtg: `Graves`' 1.25k pages written become 0.7k more in `Index`.

**Proofs.** A prototype proof generator was checked by an independent verifier
that holds only the root. It covered every statement of D06 in
`decisions_for_architect.md`:
- cell present and absent, in every witness shape;
- whole-record completeness;
- `#recordKeys` bindings;
- index containers;
- a commit's roots via `#roots`.

It ran at every retained root, including the oldest, on memory and MDBX, and
rejected all of about 210k tampered proofs per tree. Rows read and time per
proof (warm, 300k records, window 100):

| | Cell present | Cell absent | Index container |
|---|---|---|---|
| scmtl1, scmtm, scmtg | 8.5–8.7 rows, 22 µs | 11.5–12.4 rows, 23 µs | 8–12 rows, 22–25 µs |
| scmtx | 19–21 rows, 47–49 µs | 22–25 rows, 48–50 µs | as the others |

- scmtx's cell proofs read the record's cells, so their cost grows with
  `#maxRecordCells`.
- Findings for D06 that hold for every tree, the stack included:
  - **Option C** (find a mismatching leaf's value by scanning) costs about
    12 rows for user cells, but 340k–660k rows (up to 0.65 s) for
    `#recordKeys` and the index trie.
  - **Option B** (the leaf value's hash in the parent) would change the index
    leaf's hashed formula, because the code hashes raw container bytes.
  - **Option A** (a reverse lookup) needs no history table, because the path →
    key mapping never changes.
  - D06's per-term bitmap trie doesn't exist in this code: containers are
    leaves of the index trie.

### scmtmg and scmtmgx

- scmtmg = scmtm + scmtg:
  - 5 tables: `Cell`, `Index`, `Log`, `Roots`, `Superblock`;
  - one rule for deleted items: dead rows after the live ones, cells in their
    record and containers in their term;
  - rolling without listings;
  - 63 fewer production lines than scmtl1.
- scmtmgx = scmtmg + scmtx: 202 more lines than scmtl1.
- Both pass their tests (826 and 834), the proof tests and the byte-identical
  diff tests, with 0 smoke mismatches.

Window 100, steady state, ms per commit, against the stack in the same run:

| | Warm | Cold 384 MiB, rounds 1 / 2 | Faults per commit | Disk |
|---|---|---|---|---|
| Stack | 316 (mean 381) | 1912 / 2132 | 19.0k | 2832 MiB |
| scmtl1 | 313 (−1 %) | 1150 / 1179 (−42 %) | 11.3k | 2032 MiB |
| scmtmg | 276 (−13 %) | 916 / 920 (−55 %) | 9.5k | 1904 MiB |
| scmtmgx | 279 (−12 %) | 773 / 729 (−63 %) | 7.6k | 1536 MiB |

Queries (300k records, no window, 34 queries, identical results), against the
stack, cold / warm:

| | Head | 10 back | 100 back |
|---|---|---|---|
| scmtmg | 0.78 / 1.01 | 0.58 / 0.78 | 0.65 / 0.81 |
| scmtmgx | 0.81 / 1.05 | 0.60 / 0.82 | 0.68 / 0.84 |

Head range scans across many terms are slower warm. A same-run check isolates
scmtg (warm, ms):

| | Stack | scmtl1 | scmtg |
|---|---|---|---|
| `exp_10pct` | 29.7 | 30.4 | 30.9 (+4 %) |
| `exp_50pct` | 66.5 | 68.2 | 73.1 (+10 %) |
| `created_10pct` | 71.6 | 71.7 | 77.7 (+8 %) |
| `prefix_id` | 43.5 | 42.7 | 45.7 (+5 %) |
| `prefix_ref` | 56.8 | 57.2 | 60.6 (+7 %) |
| `exists_expires` | 112.5 | 114.5 | 123.9 (+10 %) |

- Geometric means over the 34 queries, cold / warm:
  - scmtl1: head 0.87 / 1.01, 100 back 0.75 / 0.81;
  - scmtg: head 0.79 / 1.01, 100 back 0.67 / 0.80.
- The scan jumps over each term's dead region. Cold, the denser `Index` wins.
- The combined run's −14…−21 % on these scans was partly layout noise: the
  stack's DB is reused between runs, while the others are rebuilt.
- **Choice:** scmtmg over scmtm + scmtx, as the simplest design, at +4–10 % on
  wide warm scans. If that cost matters, putting dead containers in one region
  at the end of `Index` keeps scans clean and the table count, losing scmtg's
  small write gain.
- scmtx stays in reserve: −18 % more cold and −19 % disk, for 2× cell proof
  cost and a new concept.

### scmtmg4. Roots in `Log`, roll age in commits

- Each commit's roots row moves to `Log[c ‖ ROOTS]`. A commit's kinds are now
  0 cell changes, 1 container changes, 2 roots, 3 cell trie and 4 index trie.
  - History pruning drops the roots row with the commit's history. The oldest
    readable commit is the first roots row at or after the floor.
  - The per-commit `ROLLED` row goes, because the roots row carries the reach.
- 4 tables: `Cell`, `Index`, `Log`, `Superblock`. That is 3 more lines than
  scmtmg, and 825 tests pass.
- The roll age is a setting: `ROLL_AGE_COMMITS`, which `PruningConfig` can
  override.

Window 50, churn of 100 load and 300 churn commits, commits 300–399, ms per
commit:

| | Warm | Cold 384 MiB | Disk |
|---|---|---|---|
| scmtmg, roll age 1 window | 301 | 989 | 1360 MiB |
| scmtmg4, 1 window | 305 (+1 %) | 987 (0 %) | 1360 MiB |
| scmtmg4, 0.5 window | 314 (+4 %) | 1062 (+7 %) | 1504 MiB |
| scmtmg4, 2 windows | 258 (−14 %) | 854 (−14 %) | 1392 MiB |

Window 50, 700-commit churn, commits 550–699:

| Roll age | Warm | Cold 384 MiB, median (mean) | Disk |
|---|---|---|---|
| 100 commits | 286 | 935 (980) | 1504 MiB |
| 200 commits | 255 (−11 %) | 851 (929) | 1712 MiB |

No window, against the stack (nothing rolls):

| | Warm | Cold 384 MiB | Disk |
|---|---|---|---|
| Stack | 260 | 751 | 2096 MiB |
| scmtmg4 | 193 (−26 %) | 606 (−19 %) | 1696 MiB |

- **Roots in `Log`** is neutral and removes a table.
- **The roll age** trades copy work (about the still-reached trie rows divided
  by the age, per commit) against disk (about the age's worth of trie rows).
  - Neither depends on the window, so the age is a number of commits; as a
    multiple of a large window it would keep huge trie ranges.
  - Longer was faster up to 200 commits at window 50.
  - The default is 50, like the stack's `MAX_WAIT_COMMITS`.
  - Correctness doesn't depend on it: trie rows go only below the oldest
    retained root's reach.
- **Reads served while a shrunk window catches up:** reads between the floor
  and `head − window` are served. A fixed refusal below `head − window` keeps
  results independent of how far pruning has got.

### cm. scmtmg4 on current `main`

`main` moved on after the stack: merged lazy live/history scans (#138, #139),
historical-read metering (#159) and `NOT` (#186), which gives each user record
an indexed `#is_live` cell. `NOT` changes the write path, so scmtmg4 was ported
onto `main` 105a5a9 and benched against it.

- **Scans:** a historical record scan merges a record's live and dead rows with
  two lazy cursors on `Cell`. A historical term scan merges a term's live rows
  with its dead region. The scan and confined-read APIs are unchanged.
- **Metering:** a historical read reports `Lookup` and `Advance` steps only.
  Each `Log` row a chain walk reads costs one `read.cell`. There is no
  `CommitSet` step and no bitmap bytes.
  - Over the differential test's reads: scans 53.0M against 60.3M, and point
    reads 37.1M against 38.5M.
  - Historical term scans read 4.5× more change rows (110k `Log` lookups
    against 24k change-set lookups).
- **API:** as on `main`, the public API serves the head only. Historical reads
  are engine-level (`CellReader::at`, `IndexReader::at`).
  - `main` never advances its history floor, so it keeps all history.
  - cm drops history below `head − window`.
- **Checks:** 897 tests pass. Results and roots match `main` byte for byte,
  except historical-read charges. Those follow the schedule on every line.
  - The differential tests cover history, pruning, tries and scans.
  - The query smokes cover the head and past commits, with and without a
    window.
- **Code:** production lines 15,420 → 16,239 (+819, +5 %).
- **Limits:** record IDs from `0xFF·2^56` up can't be indexed. `Log` keys are 1
  byte longer than `main`'s commit-keyed keys. The largest cell value is a few
  bytes smaller, because the row carries its node.

The bench tree for both is `main` plus a page probe and a bench-only query
entry point. That entry point runs the normal query pipeline at a past commit
through the engine's historical readers. On `main` it gives the stack's results
at the head and at 2, 10 and 25 commits back.

No window, 300 commits, median over commits 200 onwards, cold the mean of two
rounds at 384 MiB:

| | Warm | Cold | Disk |
|---|---|---|---|
| `main`, churn | 272 | 765 | 2144 MiB |
| cm, churn | 208 (−24 %) | 623 (−19 %) | 1760 MiB |
| `main`, creates only | 204 | 382 | 1536 MiB |
| cm, creates only | 137 (−33 %) | 254 (−34 %) | 1136 MiB |

Window 100, 700-commit churn, commits 550–699, roll age 50 commits. Cold is two
rounds at 384 MiB, the second with the page probe:

| | Warm, median (mean) | Cold, median (mean) | Pages written / read | Disk |
|---|---|---|---|---|
| `main` | 306 (364) | 1361 (1848) / 1771 (1838) | 14.2k / 19.7k | 2944 MiB |
| cm | 335 (335) | 1165 (1172) / 1290 (1314) | 8.4k / 11.6k | 2096 MiB |

Queries: 300k records plus 100 churn commits, no window, 38 queries including 4
`NOT` queries. Results are identical. Geometric mean of cm / `main`, cold /
warm:

| | All | `NOT` |
|---|---|---|
| Head | 0.83 / 1.05 | 0.75 / 1.01 |
| 10 back | 0.68 / 0.88 | 0.73 / 0.96 |
| 100 back | 0.77 / 0.89 | 0.87 / 0.98 |

- **Without a window** the gains match scmtmg4 against the stack: −24 / −19 %
  here, −26 / −19 % there.
- **Under a window,** cold stays well ahead: −14 % and −27 % by median, with
  41 % fewer pages. Warm is now 9 % behind by median, though 8 % ahead by mean:
  `main`'s GC batches put its mean 19 % above its median, and cm's mean equals
  its median.
  - The stack run of scmtmg had warm −13 %. `main`'s warm median here is 306
    against the stack's 316, and cm copies trie rows every 50 commits.
  - Longer roll ages were faster at window 50 (see scmtmg4).
- **Historical queries** stay faster: 0.68–0.77 cold and 0.88–0.89 warm,
  against 0.58–0.65 and 0.78–0.81 on the stack. `main`'s lazy merged scans
  narrowed the gap.
- **Head queries:** 0.83 cold and 1.05 warm. Wide range scans are 5–14 % slower
  warm.
- **`NOT`** reads the `#is_live` term, whose containers change almost every
  commit. At 100 back it is still 0.87 cold and 0.98 warm.

### cmw1. Graves at the end, roll fixes and the grave sweep

cm moved onto `main` 5da985f, which serves `get` at past commits within the
window (#172). A review and larger benches then led to these steps:

- **Index graves out of the live range (cmi).** cm kept a deleted container's
  dead row after its term's live containers. Head range, prefix and exists
  scans stepped over them uncharged, and that work grew with retained deletes.
  Index graves move to `Index[0xFF ‖ termKey ‖ hi48]`. After 600 churn commits,
  head range scans run at 0.94 warm against `main`, against 1.11 in place. A
  deleted item's row is called a grave from here on.
- **The roll stalled on large states.** cm's roll walked each trie in key order
  with a 40k-row budget. Once the still-reached rows exceed roll age × budget
  (2M rows), each commit re-copies the same leftmost rows: the reach freezes
  and trie rows pile up. On 3M records under a 100-commit window, the database
  held 65.9 GB at commit 2,700 against `main`'s 12.6 GB, and filled the disk
  at 2,741. The roll now runs in passes, oldest first: each pass copies the
  rows of the oldest commit either trie reaches, from a shared budget, so the
  reach always advances.
- **The roll budget follows activity.** A fixed 40k-row budget copies 40k rows
  every commit: light commits on 3M records took 433 ms against `main`'s 120.
  The budget is now twice the commit's own trie rows, at most 40k: 115 ms.
- **Roll age and catch-up (cmr2w, with the two steps above).** Copies stay as
  long as the window keeps the commit that wrote them, so a fixed roll age
  below a large window multiplies trie disk. The roll age becomes at least the
  window. History pruning takes at least two commits per step while behind, so
  a window switched on late catches up even when commits hold more than 40k
  rows.

A page probe split by operation then showed where a cold commit under a
100-commit window goes, on cmr2w (pages per commit):

| | Written | Read |
|---|---|---|
| Writing the commit's own rows | 6.1k | 1.0k |
| Deleting expired graves at prune | 1.2k | 1.1k |
| Roll | 0.7k | 1.0k |
| Trie range drops | 0 | 1.5k |
| Trie paths at seal | – | 3.1k |
| Records read by patches and deletes | – | 2.1k |
| Containers reading their last change row | – | 0.2k |

- Turning grave deletes off: −18 % cold, −6 % warm. Turning the roll off: −19 %
  cold, −14 % warm, +56 % disk.
- A range delete reads every leaf page it frees. MDBX's whole-table clear reads
  only branch pages.

Two variants followed:
- **cmw1:**
  - cell graves move from `Cell[record_id ‖ 0xFF ‖ name]` to
    `Cell[0xFF ‖ record_id ‖ name]`, one region after every live cell, as in
    `Index`. The cell-name escape goes, and record allocation refuses IDs from
    `0xFF·2^56` up;
  - expired graves are swept in key order from a position in `Superblock`:
    twice the graves the commit wrote, per table, from 1,024 to 40k, with no
    `Log` reads. History pruning becomes plain range drops;
  - the roll age is the window.

  25 fewer lines than cmr2w; +538 against `main` (+3.4 %), not counting
  comments. 910 tests pass. Results, roots and head charges match `main`, and
  historical charges match cmr2w's.
- **cmw2 (dropped):** cmw1 with trie rows in a ring of 32 tables, one per epoch
  of max(64, window / 8) commits, each cleared whole once the trie floor passes
  it. 181 more lines. Each trie read first finds its epoch's table, and up to
  two epochs of extra rows stay on disk. scmg and scmtw lost the same way.

300k churn, 100-commit window, 700 commits, commits 550 onwards, one round,
cold at 384 MiB:

| | Warm, median (mean) | Cold, median (mean) | Pages read, cold | Disk |
|---|---|---|---|---|
| `main` | 310 (379) | 1988 (1883) | 19.6k | 2944 MiB |
| cmr2w | 291 (291) | 979 (1012) | 10.6k | 2016 MiB |
| cmw1 | 282 (283) | 910 (915) | 9.2k | 2080 MiB |
| cmw2 | 303 (299) | 926 (1032) | 11.5k | 2448 MiB |

No window, 300 commits, commits 200 onwards, one round:

| | Warm | Cold | Disk |
|---|---|---|---|
| `main` | 277 | 807 | 2144 MiB |
| cmr2w | 214 (−23 %) | 666 (−17 %) | 1776 MiB |
| cmw1 | 220 (−21 %) | 671 (−17 %) | 1824 MiB |

3M records (3,000 commits of 1,000 creates, then 400 of 100 operations), light
commits, warm, cmr2w:

| | Window 100 | Window 1000 | Disk, window 1000 |
|---|---|---|---|
| `main` | 120 | 328 | 19296 MiB |
| cmr2w | 114 (−5 %) | 170 (−48 %) | 27296 MiB (+41 %) |

`main` at window 100 is from an earlier run. Under window 100 the disk is about
16 GB against 14.2 GB.

Queries, 300k records plus 100 churn commits, 38 queries, identical results.
Geometric mean of cmw1 / `main`, cold / warm:

| | Window 100, all | Window 100, `NOT` | No window, all |
|---|---|---|---|
| Head | 0.94 / 0.99 | 0.93 / 1.08 | 0.81 / 0.95 |
| 10 back | 0.77 / 0.85 | 0.88 / 0.93 | 0.70 / 0.85 |
| 100 back | 0.90 / 0.89 | 1.03 / 0.91 | 0.79 / 0.85 |

- **Under a window,** cmw1 is −9 % warm and −54 % cold by median, and −25 % and
  −51 % by mean. Against cmr2w it is −3 % warm and −7 % cold, with 13 % fewer
  pages read.
- **Without a window** it costs +3 % warm and +1 % cold against cmr2w: cell
  graves land away from their records.
- **cmw2** is +7 % warm, +2 % cold and +18 % disk against cmw1.
- **Queries:** compared query by query with cmi, which reads as cmr2w does,
  cmw1's historical reads without a window are 3–5 % slower cold and 0–3 %
  warm, from the second cursor on the grave region. Head reads are level.
  - Under the window, the query database is larger than `main`'s (4097 against
    3457 MiB): after only 100 commits, the roll hasn't yet dropped the trie
    rows the initial load left.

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
