# Pruning implementation plan

Pruning discards what only commits older than a database's retention window reach. It has three parts:

1. **Trie GC:** delete trie rows no root in the window reaches. **Done** ([#84](https://github.com/Arkiv-Network/golemdb/pull/84), [#85](https://github.com/Arkiv-Network/golemdb/pull/85), [#118](https://github.com/Arkiv-Network/golemdb/pull/118)).
2. **History pruning:** delete history older than the window.
3. **Immutable-data pruning:** delete immutable rows appended before the window, with their
   metadata.

**Pruning is not purging.** Removing records, as Arkiv's purging of expired entities does, is an
ordinary delete: it changes state and the root. Pruning frees what deletes and updates leave
behind, never changes state, and is not part of the commitment: the same commits give the same
roots whatever the window.

The previous plan, with the trie GC design and measurements, is
[pruning-implementation-plan.md](pruning-implementation-plan.md).

## Status

| # | Iteration | Status | Depends on |
| --- | --- | --- | --- |
| 1–2 | Pruning crate, trie GC | merged ([#84](https://github.com/Arkiv-Network/golemdb/pull/84), [#85](https://github.com/Arkiv-Network/golemdb/pull/85), [#118](https://github.com/Arkiv-Network/golemdb/pull/118)) | — |
| 3 | History pruning | in review ([#189](https://github.com/Arkiv-Network/golemdb/pull/189), stacked on [#172](https://github.com/Arkiv-Network/golemdb/pull/172); [#128](https://github.com/Arkiv-Network/golemdb/issues/128), [#170](https://github.com/Arkiv-Network/golemdb/issues/170)) | history stack ([#133](https://github.com/Arkiv-Network/golemdb/pull/133)–[#172](https://github.com/Arkiv-Network/golemdb/pull/172)) |
| 4 | Immutable-data pruning | not started ([#146](https://github.com/Arkiv-Network/golemdb/issues/146)) | 3 (its floor) |
| 5 | Retention configuration | window merged; minimum retention proposed in [#189](https://github.com/Arkiv-Network/golemdb/pull/189), [#154](https://github.com/Arkiv-Network/golemdb/issues/154) open | — |
| 6 | Offline `compact` tool | open, unreviewed ([#116](https://github.com/Arkiv-Network/golemdb/pull/116), [#144](https://github.com/Arkiv-Network/golemdb/issues/144)) | 3–5 |
| 7 | Gap detection (optional) | not started | 6 |
| 8 | Performance improvements (optional) | not started | benches ([#155](https://github.com/Arkiv-Network/golemdb/issues/155)) |

Related: [#131](https://github.com/Arkiv-Network/golemdb/issues/131) (pruning safety
validation), [#155](https://github.com/Arkiv-Network/golemdb/issues/155) (pruning benches).

## Principles

- **One crate.** The pruning crate owns the configuration, the floor and every sweep; the commit
  path calls it. The offline tool is a separate crate.
- **Inside the commit.** Sweeps run in the commit's transaction, paced and capped. Only deleting
  immutable-data files happens outside it.
- **One floor.** The highest commit actually pruned, written with the deletions. Reads before it
  are refused, so a grown window or disabled pruning serves exactly what remains. History and
  immutable data share it.
- **The window is local and runtime.** Each database picks its own; growing it cannot restore
  what is gone.
- **No committed state.** Pruning bookkeeping stays outside the commitment.
- **Only the trie needs listing.** History and immutable metadata are keyed by commit, so they
  catch up online after pruning was off; trie rows superseded meanwhile are found only by the
  offline tool.

## 3. History pruning (in review)

[#189](https://github.com/Arkiv-Network/golemdb/pull/189) implements it. In each commit, history
older than the window is deleted oldest first, in batches like trie GC's, and the floor advances
to the highest commit removed.

History is trimmed, not only left unread: every commit adds a history entry, so untrimmed history
grows forever. Trimming makes historical-read costs depend on retention, which
[#159](https://github.com/Arkiv-Network/golemdb/pull/159)'s metering spec already accepts.

## 4. Immutable-data pruning

Immutable rows are not old versions: a row stays readable at every later head, so pruning it
removes it from every read. It follows the history floor: everything appended at or before it is
pruned.

**Prerequisites**, as the code assumes nothing is ever deleted:

- **Newest key wins.** Today binding a key that is already bound fails, so once a binding is
  pruned, the same append would succeed on a pruned database and fail on an unpruned one. Binding
  again should replace the old binding instead, so a commit's outcome does not depend on pruning.
- **Ordinals from metadata.** Today the next ordinal comes from the segment's newest file, and is 0
  when there is none, so a quiet segment whose only file is pruned would reuse ordinals. It should
  come from metadata (the anchor).
- **Recovery from the floor.** Today opening checks ranges from ordinal 0, with a file for each,
  so a pruned database would fail to open as corrupt. It should start from the anchor.

**Design:**

- **Metadata sweep**, in the commit after the history sweep: delete each pruned commit's range
  and key bindings, found through the reverse index (reth's model). A key bound again keeps its
  newer binding. Per segment, the newest pruned range is kept as an anchor marking the first
  retained row.
- **Reads** below the floor are refused, whether by commit, ordinal or key, before touching any
  file.
- **Files** go whole once the floor passes their commit span: first at open, later online.

Key lookups stay one seek whatever the retention. The alternative, a key index grouped by shard,
deletes keys in bulk but changes the storage format and makes lookups probe every retained shard.

The shard span only sets how much data stays on disk past the floor, so a smaller span keeps disk
closer to the window.

**Order:** newest-wins; refused reads, deleting nothing; the metadata sweep; file deletion at open,
then online.

## 5. Retention configuration

The window is set when opening a database (merged).
[#189](https://github.com/Arkiv-Network/golemdb/pull/189) adds a minimum retention to genesis (0
allowed), and opening refuses a smaller window. Open in
[#154](https://github.com/Arkiv-Network/golemdb/issues/154): whether GolemDB holds the minimum at
all, or leaves it to the host.

## 6. Offline `compact` tool

Shrinking the database file needs it closed, and only the tool finds trie rows leaked while
pruning was off. [#116](https://github.com/Arkiv-Network/golemdb/pull/116) keeps rows reachable
from the retained roots, deletes the rest, and copies the store compacted. To land it: rebase on
`main`, open through the API's genesis validation, and run the history and immutable-data sweeps
to completion before compacting.

## 7. Gap detection (optional)

A marker records whether every commit since genesis ran with pruning. Opening with pruning after a
gap warns and points to the tool, which clears the gap after a full run.

## 8. Performance improvements (optional)

Mostly trie GC. The fastest design measured was dropped in review
([#84](https://github.com/Arkiv-Network/golemdb/pull/84)) for a simpler one, at the cost of higher
mean overhead and occasional slow commits. Revisit only if benches
([#155](https://github.com/Arkiv-Network/golemdb/issues/155)) at the target load show it matters;
candidates are in the
[previous plan's appendices](pruning-implementation-plan.md#appendix-potential-optimizations).

## Open questions

- A minimum window above 0, for readers that reopen an old commit across transactions?
- A separate, shorter proof window (D05 option B)? It would need a second floor.
