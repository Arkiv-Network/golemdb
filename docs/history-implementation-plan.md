# Point in time history implementation plan

Status: iteration 1 implemented on 2026-11-12; iterations 2 and 3 implemented on
2026-11-13; iteration 4 implemented on 2026-11-16; iteration 5 implemented on
2026-11-17; iteration 6 implemented with the simplified pricing scope on
2026-11-18; iteration 7 implemented on 2026-11-19. Iteration 9 implemented on
2026-11-26. Iteration 8 keeps its number and waits for the remaining
query work and query metering to finish. Iteration 10 is the final release check.

The [ordered-list storage proposal](#proposed-ordered-u64-lists-for-history) describes
a prospective replacement for the per-item Roaring rows used by iterations 1–9.

Iteration 0 was merged into iteration 1. Its decision pass changed only this
plan; the subsequently authorized implementations add the shared history crate,
cell/index adapters, atomic history publication, format-2 genesis metadata and
historical cell/index enumeration. On 2026-11-17, the remaining iterations were
renumbered sequentially: index enumeration, record reads, queries, a single
retention/pruning iteration, and final validation.

On 2026-11-18, historical record reads were split into two iterations:
iteration 6 establishes historical-read pricing and charge checkpoints;
iteration 7 integrates those charges with target validation and logical record
reads. Queries/counts, the merged pruning work and final validation move to
iterations 8, 9 and 10 respectively. The clarified pricing decision keeps the
existing per-item history layout; see iteration 6.

Implement commit-addressed historical reads from the pre-image semantics in
[the design, section 7](golemdb-design.md#7-point-in-time-history). Reuse the
existing cell and index operations, with a small shared `golemdb-history` crate
for storage mechanics. Keep logical record operations in `record` and retention
policy in `pruning`.

Retention decision clarified on 2026-11-26. The host supplies the deployment-wide
[`#minRetention` genesis parameter](golemdb-design.md#params-recordid-0) in commits.
It must cover the deepest reorg allowed by host consensus. Opening validates
the node-local `PruningConfig::window()` against this minimum.
Historical reads and cleanup continue to use the node's local window.

This plan targets the flat index introduced by
[PR 108](https://github.com/Arkiv-Network/golemdb/pull/108), reviewed at commit
`c1d5fbb6a0c1c5c0be31c7793ced46d827a45661` on 2026-11-06. The local checkout
inspected on 2026-11-12 now contains the flat layout and its refined key API:
`IndexKey`, `ContainerId` and terminated `IndexTerm` bytes. The plan uses these
current local names rather than the preliminary PR API.

## Flat index baseline

The logical history unit on the index side is **one container identified by
`(term, hi48)`**, not an entire term. `Index` stores canonical Roaring container
bytes directly under `term_key ‖ hi48_be`, with a six-byte `hi48`. The value does
not repeat the path. A term's posting list is assembled from its adjacent
container rows; the term exists exactly when at least one container is present.

PR 108 removes the `BitmapTrie` and `BitmapContainer` tables and per-term root
locators. The `BitmapContainer` Rust type remains as the container codec and
in-memory representation. `IndexTrie` remains as the commitment to container
leaves, with paths formed from the term digest and `hi48`; ordinary reads use
the flat rows without traversing or authenticating against that trie.

Consequently, `IndexHistory` is keyed by the complete container key and
`IndexChangeSet` stores the old container bytes. A changed container is copied
once per commit, while unchanged containers need no history write. There is no
whole-posting-list snapshot, bitmap-root lookup or historical bitmap-node walk.
Historical reads need both container discovery and per-container resolution,
even for an exact term: a required container may have disappeared from `Index`.

This is history along one commit axis. Independent valid time, and therefore
temporal-database bitemporality, remains outside the engine's scope.

The first public milestone is historical `get`, including full records and
projections. The second is historical `query` and `count`, including ranges,
prefixes, existence filters, sorting and pagination. Both milestones require
target-availability validation and complete historical recording first.
Historical record reads already validate retention. Use them and the existing
cell and index readers to verify destructive cleanup before enabling historical queries.

## Agreed ownership

| Crate | Responsibility |
| --- | --- |
| `storage` | Caller-owned transactions, snapshot isolation, byte-ordered tables and cursors. No temporal semantics. |
| `history` | History table-pair descriptor, commit-set codec, successor lookup, changeset keys, opaque pre-image recording and coordinated history cleanup. No cell, record, index or Merkle dependency. |
| `cells` | Cell table declarations and codecs, historical cell reads, enumeration of cells under one record ID. A scan returns cell keys and values; it does not interpret record identity or construct a `Record`. |
| `index` | Container-key/table declarations and codecs, historical container resolution and discovery, grouping containers into term posting lists. Reuse canonical container decoding and bitmap assembly. |
| `branch` | Final net diff, history staging during seal, atomic publication and head-conflict checks. Branch overlays and checkpoints remain separate from committed history. |
| `record` | Record-key resolution, identity and existence rules, projection, metadata checks, logical record assembly, shared committed-read selection and record read accounting. |
| `metering` | Versioned weight names, read charge composition, checked budget enforcement and ledgers. No history traversal or record reconstruction. |
| `query` | Evaluate filters, sort and materialize using cell and posting sources bound to the same target commit. No independent history algorithm. |
| `pruning` | Retention policy, physical cutoffs, bounded cleanup scheduling, coordination across histories and versioned storage. Calls history's deletion mechanism. |
| `api` | Genesis/open configuration, public errors and receipts, facade wiring and format compatibility. |

`cells` and `index` depend on `history`; `history` depends on `storage`, the
workspace-pinned `roaring`, and error support. Existing dependencies remain:
for example `index` already uses cell types. Do not introduce `cell-history`,
`index-history`, or a second record/query implementation for historical data.

Keep domain modules such as `cells/src/history.rs` and `index/src/history.rs`.
These are adapters around the common mechanism, analogous to the existing
domain-specific Merkle wrappers.

## Implementation baseline and seams

Index key entries below reflect the local code inspected on 2026-11-12. Other
entries retain the implementation seams identified for the original plan.

| Code | Consequence for implementation |
| --- | --- |
| `cells/src/cells.rs`: `CellValueChange` contains complete before/after values; `Cells::apply` removes net no-ops. | Use these pre-images directly; do not reread overwritten live cells. |
| PR 108 `index/src/index/writer.rs`: `IndexUpdate.changed_terms` contains only `Vec<IndexTerm>`; `apply` reads each old container before rewriting/deleting its row. | Add net container changes carrying complete keys and before/after payloads. Capture the already-read old bytes; term names alone cannot supply history. |
| PR 108 `index/src/index/reader.rs`: `TermScan` groups flat rows into `(IndexTerm, Bitmap)`; `postings` reads an exact term. `bitmap_at` is removed. | Feed shared grouping/assembly with resolved container rows, including historical-only keys. |
| `key.rs`, `term.rs` and `term_range.rs`: `IndexKey::encode/decode`, `ContainerId` and `key::bounds` delimit terminated terms and six-byte suffixes. | Reuse these physical key and range codecs for history. `IndexTerm::as_bytes()` is the complete term prefix, but the container row also needs its suffix. |
| `branch/src/seal.rs`: `compute` derives cell and posting changes into `Buffered`. | Stage history there, once final net changes exist, before extracting the write set. |
| `branch/src/commit.rs`: publication replays sealed writes in one head-checked transaction. | History must be in those writes; no second transaction or post-publication history update. |
| `record/src/committed.rs`: committed snapshot selection originally accepted head only. | Replace the head-only check with explicit temporal selection and coverage validation. |
| `record/src/read.rs`: logical reads currently accept branch `CellRead`. | Introduce a small read abstraction so historical cells use the same record assembly logic. |
| `query/src/posting_source.rs` and `cell_source.rs`: existing evaluator/sort seams. | Bind the implementations to the selected view; leave evaluator and sorting semantics shared. |
| PR 108 `pruning/src/gc.rs`: only CellTrie and IndexTrie remain registered versioned tables; local-window/root cleanup already exists. | Prune historical container pre-images through history, independently of trie GC. Ordinary historical queries need no retained trie rows. |
| `api/src/config.rs`: `OpenConfig.pruning` already supplies `PruningConfig::window()`; the flat index exposes `IndexKey::max_len` for live container keys. | Reuse this retention setting and reserve the changeset's extra eight bytes beyond the complete container key. |
| `api/src/metered.rs`: receipts have `priced_at` but no `evaluated_at`. | Preserve pricing context in receipts; keep snapshot head H and historical target T separate internally. Adding `evaluated_at` is outside iterations 6 and 7. |
| `metering/src/read.rs` and `weight.rs`: `get` charges existing logical read steps; no commit-set weight exists. | Iteration 6 adds `read.commit_set`, extends `read.byte` to encoded history bytes and defines upfront checkpoints; iteration 7 integrates them into historical `get`. |
| Query budgets are currently accepted but not enforced. | History must not be represented as completing general query metering. Track that integration explicitly. |

## Semantics and invariants

### Resolution

For a snapshot whose head is `H`, a target `T` means state immediately after
commit `T`. For an item `k`, find:

```text
c = smallest member of History[k] strictly greater than T

no c: use the current item from the same storage snapshot
some c: use ChangeSet[c, k], the item immediately before c
```

Example: create `A` at 10, update to `B` at 20, delete at 30.

| Target | Successor | Result |
| --- | --- | --- |
| 9 | 10 | Absent pre-image |
| 10 or 19 | 20 | A |
| 20 or 29 | 30 | B |
| 30 or later, up to head | None | Current absence |

Never use `>= T`. Avoid implementing successor lookup with unchecked `T + 1`;
`u64::MAX` is a supported boundary for the lookup primitive.

The history layer distinguishes `ValueSource::Live`, `ValueSource::Preimage(None)`
for prior absence, and `ValueSource::Preimage(Some(bytes))` for a present value.
Domain decoders interpret present payloads. A missing
changeset selected by a history entry is corruption, not absence. A malformed
history bitmap, tagged value or container payload is also an error. No corruption path falls back to
current state.

For an index item, k includes `hi48`. Resolve every candidate container key in
the union of live and historical keys for the selected term/range, omit absent
containers, then group present containers by term. Do not select one successor
commit for the whole term: its containers can have different change histories.

Combining historical and live state is a choice per container ID, not a
complement of posting memberships. Merge the ordered live/history key streams
and process each ID once. If its history has a successor after T, use that
pre-image exclusively; an absent pre-image suppresses even a present live row.
If no successor exists, use the live row, if present. A live-only key follows
the same fallback under the validated coverage contract. This yields the
historically resolved containers plus live containers unchanged since T,
without materializing a separate set difference or first loading the entire
live posting list. The live cursor may encounter a row whose payload is not
needed, but its current contents must never be combined with its pre-image.

For example, one term has containers 0 and 1 at commit 10. Commit 20 updates
container 0, commit 30 deletes container 1, and commit 40 creates container 2.
Reading the term at T = 15 from head 40 requires:

| Container | Discovery at head 40 | Successor after 15 | Value at 15 |
| --- | --- | --- | --- |
| 0 | Live and history | 20 | Pre-image at 20 |
| 1 | History only | 30 | Pre-image at 30 |
| 2 | Live and history | 40 | Absent pre-image |

Assemble containers 0 and 1. A live-only scan loses container 1; selecting one
successor for the term cannot resolve this example correctly.

### Recording

Record exactly one pre-image per actual changed item per published commit.
The pre-image is relative to the branch's committed origin, not an intermediate
operation or checkpoint. Discarded branches, failed operations, rolled-back
changes, and values restored to their original state do not create history.

Record all committed cell changes, including `#key`, `#meta`, record-key
bindings, allocator cells, pricing cells and newly written `#roots` cells.
These use normal cell history. A user-record no-op can still accompany a commit
that writes an engine-owned `#roots` cell.

History rows change as commit numbers are appended or pruned. Changeset
pre-images are immutable until pruned. Correct the design's sentence implying
that history rows themselves are written only once.

### Snapshot and retention

One storage snapshot supplies head metadata, live fallback values, history,
changesets and live container rows. Do not open a new transaction inside a
cell lookup or while advancing an iterator.

Let M be the host's `#minRetention` and W the node's `PruningConfig::window()`.
With pruning enabled, require W ≥ M and use the inclusive configured interval
`[H.saturating_sub(W), H]` (W previous commits plus head). A zero window is
valid only when M is zero. Disabled pruning (`OpenConfig.pruning = None`) has
no configured cutoff and satisfies the window configuration rule.

Also check physical coverage: if the persisted history floor is `C`, the
earliest supported target is `max(H.saturating_sub(W), C)` when pruning is
enabled, or `C` when disabled. Increasing the window or turning pruning off
cannot restore removed data. Extra rows awaiting cleanup do not broaden an
enabled window. For a database initialized from genesis the physical floor must
remain at or below `H.saturating_sub(M)`. Nodes with different valid local
windows can answer differently for targets older than the common minimum.
Absence of a history row is meaningful only when the selected target is covered.

For an inclusive earliest physically retained target `F`, a changeset at `c`
is needed only for targets less than `c`. Therefore entries at `c <= F` can be
removed; entries at `c > F` must remain. In particular, preserve the first
change after F even if its pre-image originated long before F. The same rule
applies to trie rows indexed by the commit that superseded them, rather than
the commit that originally wrote them.

## Delivery sequence

Each iteration should be independently reviewable and keep existing head and
branch behavior working. Do not enable a public historical path before its
complete prerequisites. Proposed identifiers below describe contracts; exact
Rust signatures can be refined while preserving these boundaries.

| Iteration | Deliverable | Depends on | Public effect |
| --- | --- | --- | --- |
| 1 | Settle contracts in this plan, then implement the shared history mechanism | Flat-index schema baseline | None |
| 2 | Typed cell/index adapters and container pre-images | 1, PR 108 | Low-level history primitives only |
| 3 | Atomic history recording at seal and commit | 2 | Commits capture history |
| 4 | Historical cell enumeration | 2, 3 | Low-level enumeration |
| 5 | Historical container discovery and term assembly | 2, 3 | Low-level exact-term reads and term scans |
| 6 | Historical-read pricing, work counting and upfront charge checkpoints | 3, 4, 5 | Shared accounting mechanisms; public historical reads remain gated |
| 7 | Historical record reads, target validation and pricing integration | 3, 4, 6 | First public milestone: metered historical `get` |
| 9 | History retention integration and bounded atomic pruning | 3–7 | Reclaim obsolete pre-images while preserving historical `get`, cell scans and posting lists |
| 8 (deferred) | Historical queries, counts and sorting | 5–7, completed query work and query metering | Historical `query` and `count` with the established query meter |
| 10 | Cross-backend correctness, recovery and performance review | All | Release acceptance |

Iterations 4 and 5 are independent after recording exists. This dependency
structure permits separate changes without requiring parallel agent work.
Iteration 6 provides the pricing rules and reusable work checkpoints; it does
not enable historical `get` or complete query pricing. Iteration 7 introduces
the shared snapshot-bound target validation and integrates metering before
enabling historical `get`; iteration 8 reuses the context and readers for
query/count. Until iteration 9, cell and index histories remain physically intact
from genesis, while configured read-window limits still apply. Existing trie/root
pruning can continue: ordinary historical values do not depend on old trie nodes.
Iteration 9 verifies cleanup with public `get` and the cell and posting readers.
Iteration 8 later adds end-to-end query, count and pagination checks after cleanup.

## Iteration 1 Decisions and shared history storage mechanism

### Part A Decisions recorded only in this plan

The numbering below preserves the former iteration 0's points for discussion.
Part A does not change code, tests, the design document, the API document, the
metering document or `CHANGES.md`. Proposed choices remain identified as such;
the compatibility and pricing scope below incorporates the 2026-11-12 decisions.

1. Record the feature's contracts here. Synchronizing other documents belongs
   to later implementation/documentation work, not this decision pass. Do not
   mark D05 or D09 complete elsewhere. Proofs, immutable-shard boundary marks
   and future cursor behavior remain separate work.
2. Decision settled on 2026-11-12: retain history per container, keyed by
   `(term, containerId)`, rather than aggregate term-level history. This lets
   each container select its own first change after T without scanning all
   later changeset batches for the term. Reuse the complete encoded live cell or
   container key; prepend the mutating commit as eight big-endian bytes for a
   changeset. The index schema is:

   ```text
   Index          [term_key ‖ hi48_be]             -> canonical container bytes
   IndexHistory   [term_key ‖ hi48_be]             -> Roaring64 commits
   IndexChangeSet [commit_be ‖ term_key ‖ hi48_be] -> old container bytes or absent
   ```

   In the current flat-index code, `term_key` is `IndexTerm::as_bytes()`,
   including the string terminator. `IndexKey::encode()` appends the six-byte
   `ContainerId`; `IndexKey::decode()` validates the complete key. String
   attributes reject embedded NUL; fixed-width values have no terminator.
   Reuse these codecs and `key::bounds(TermRange::bounds())`, without creating
   a separate history encoding. Test bounds against complete container keys.
3. Adopted absent pre-image encoding: a present
   changeset row with zero value bytes means absence in both domains. A present
   cell pre-image is its existing nonempty tagged encoding; a present index
   pre-image is the existing canonical nonempty container encoding. `hi48`
   comes from the key, not the payload. Thus no wrapper byte or second
   container codec is needed. Storage `None` still means a missing row.
   The history API accepts `Option<&[u8]>`: `None` writes the absent marker,
   while `Some(empty)` is rejected. Owned and borrowed reads expose prior
   absence as `ValueSource::Preimage(None)`; `with_preimage` supplies `None`
   to its callback. Present payloads remain opaque to history.
   Reject serialized empty containers as malformed present values; absence is
   represented only by the agreed absent marker.
   Empty-value round trips are verified on MemoryStore and MDBX, including
   MDBX reopen. The
   branch's `0x00` tombstone is not a persisted historical cell value.
4. Implemented commit-set format: the pinned RoaringTreemap layout, with a
   little-endian u64 partition count, followed by ascending u32 high parts and
   portable Roaring bitmaps. Each bitmap removes run compression, then
   optimizes before serialization. Reads use Roaring's checked decoder, require
   full input consumption and reject empty sets. They do not re-encode or add
   partition validation beyond the library's checks. Alternative compression
   encodings are accepted; ordinary reads do not enforce canonical bytes.
   An empty set has no persisted history row; an in-memory empty `CommitSet`
   represents missing history. The singleton commit 42 vector is pinned in
   `crates/history/src/commits.rs`. This codec is separate from index containers.
5. Implemented duplicate recording behavior: recording is a
   once-per-net-item operation; reject a duplicate or non-increasing commit
   instead of overwriting its pre-image. This restriction applies to the
   low-level history writer for the same item, not to user changes within a
   branch. Different cells/containers naturally record the same commit number.

   Example: a cell contains A before commit 20. Within the branch it changes
   A → B → C. Seal produces one net A → C change and records A under
   `CellChangeSet[20, key]`. Recording again with B would replace the evidence
   needed to read commit 19 and incorrectly return B. The history writer
   rejects that second record call, even if the supplied bytes happen to be
   identical, so callers cannot accidentally use it per operation. A → B → A
   is a net no-op and records nothing. The same rule applies per container.

   An older commit number must not be inserted into an item's existing newer
   history by this append API. This is an invariant check for normal monotonic
   publication; rewind/backfill is outside scope. Publication retries replay
   the sealed transaction or resolve its outcome, rather than invoking the
   history writer again against an already-published item. Recomputing a seal
   against an unchanged origin in a fresh buffer is still valid.
6. Define genesis as the baseline at commit 0. No pre-genesis state is exposed,
   so genesis-created cells need no change events at 0. Their first later
   modification records their genesis value. Persist complete-history coverage
   from 0 when creating the database. This keeps the existing genesis path
   simple while making reads of commit 0 correct.
7. Compatibility decision: increment the storage format and reject existing
   old-format databases with an actionable format error. No migration,
   conversion, backfill or compatibility reader is required. Rejection must
   not mutate or erase the old database; callers need a new compatible database.
   Coordinate this with PR 108's breaking flat-index layout, trie path/hash
   changes and persisted stale-table codes. History must extend the final flat
   format identity, not accidentally accept a database in the earlier layout.
   Do not silently initialize empty histories on an existing database: old
   states cannot be reconstructed from current values.
8. Define errors: future target remains `CommitUnavailable`; outside the public
   history window becomes a structured `Pruned` error carrying target and
   earliest allowed commit; missing required coverage inside the promised
   interval is an unavailable-history/corrupt-state failure, not `NotFound`.
   `NotFound` describes logical absence at a valid, covered target.
9. Pricing-context decision for reads: a historical `get`, `query` or `count`
   uses the prices current when the call is admitted, not the prices at T.
   Capture them once for the call; a later head/price change does not reprice
   work in flight. For example, read data at commit 20 while admitting the
   call at head 100: historical target T is 20 and `priced_at = 100`.
   This defines context, not new query charges; query metering is deferred.
   Branch operations keep their existing origin-pricing semantics.
   Retain the actual execution snapshot head H separately from T in internal
   context. Preserve `priced_at` on success and failure without another snapshot
   lookup. Adding `evaluated_at` to receipts is outside iterations 6 and 7;
   it describes execution context, not the historical target T.
10. Query-pricing scope decision: defer complete query/count charging to the
    separate query-pricing implementation. Do not design query-specific counting
    rules or new query weights here. Iteration 6's shared commit-set processing
    weight and work hooks can serve both cells and index history. Iteration 8
    waits for the query meter and integrates historical execution with it.

    The former wording also covered `get`, which is already metered. Preserve
    its existing budget enforcement and current-pricing semantics. The additional
    history lookup/candidate-resolution charges are specified and implemented
    in iteration 6, then integrated into historical `get` in iteration 7.
    A full record's `#meta.cells` counts cells present at T, not every historical
    candidate examined; do not claim that
    the existing charge automatically bounds that additional work. No new
    historical `get` weights were settled during iteration 1's decision pass;
    the later 2026-11-18 pricing decision is recorded in iteration 6.
11. Engineering audit, not a request for a new pricing policy: check write
    pricing against per-container pre-image copies. PR 108 changes
    the bytes deferred to sealing: each changed container copies its old
    payload, including unchanged offsets in that container. Verify whether
    existing posting/container charges cover this work and storage; do not
    assume the earlier fixed root-locator cost still applies. Keep the
    prepaid-commit model and make any calibration/model-version adjustment
    explicit rather than adding an unplanned second data-plane charge at
    commit. Keep logical term creation/removal distinct from container
    creation/removal when reviewing weights and effect counters.

    Initial code review on 2026-11-12: `MutationCharge::IndexJoin` and
    `IndexLeave` charge fixed join/leave weights plus modeled trie depth;
    joins additionally charge logical index-entry bytes and possible term
    creation. `record::plan::indexes` supplies logical term size, not old
    container payload size. There is no separate old-container-byte charge.
    Existing cell byte charges are explicitly intended to prepay copying
    old cell values; index-container copies need their own calibration check.

    The existing join/leave weights are the first place to test coverage of
    deferred container work. One posting operation affects one container for
    that term, while sealing can coalesce several operations into one copy.
    Measure sparse/dense containers, both joins and leaves, history-bitmap
    updates and retained bytes during implementation. Code inspection alone
    does not establish that current numerical weights cover the cost. No new
    weight or charging rule is assumed necessary, and no user input is needed
    to perform this audit. If measurements require a change to the agreed
    pricing policy, present that specific choice with evidence separately.

### Part A Acceptance

- The example timeline above, boundary F/F-1 cases and error mapping are
  unambiguous enough to turn directly into tests.
- The absent encoding, history serialization, genesis convention and format
  compatibility policy have byte-level examples.
- Preserve the metering document's distinction between pricing and execution
  snapshots, including `priced_at <= evaluated_at`. Historical target T is
  separate from both; this plan does not redefine `evaluated_at` as T.
  Adding this receipt field is excluded from iterations 6 and 7.
- No query-pricing decision or completed write-price calibration blocks Part B.
- Part A changed only this plan. Part B was subsequently authorized and is
  implemented below; no other design/specification documents were changed.

### Part B Shared history storage implementation

Implemented in `crates/history`. Public exports are `HistoryTables`,
`ValueSource<B = Vec<u8>>`, `CommitSet`, `changeset_key` and typed errors.
`HistoryTables` provides `record`, owned `resolve`, borrowed `with_resolved`,
`read_commits` and `with_preimage`. A scan can decode an already-read history
row, select `CommitSet::first_after(T)`, and fetch its pre-image without a second
history read. Seeking uses Roaring's iterator advance with checked arithmetic.
`HistoryTables` has public `history` and `changeset` fields and a simple
`const fn new` helper. Owners supply distinct, complete table names;
history adds no prefixes or table-pair validation. Table-name syntax remains
the storage layer's responsibility.

Recording validates per-item ordering, inserts the pre-image without replacing
an existing row, then writes the updated commit set in the caller's transaction.
An error requires aborting that transaction. Domain/head/retention validation
and global commit ordering remain caller responsibilities. A missing selected
pre-image fails; zero-length stored bytes represent prior absence and are
exposed as `None`. Present pre-images must be nonempty. No domain crate
depends on history yet.

Validation covers canonical vectors and array/bitmap/run representations,
strict successor selection through `u64::MAX`, invalid encodings, a randomized
saved-state model, borrowed reads and scan reuse, duplicate/orphan protection,
injected write failures on both backends, snapshot isolation, empty pre-images
and MDBX reopen. Focused unit/integration tests and doctests, formatting and
Clippy are the iteration checks; the full-feature workspace suite remains
iteration 10.

### Files and API

Create `crates/history` and add it to workspace members and dependencies.
Suggested modules: `tables.rs`, `commits.rs`, `history.rs`, `error.rs`, and tests.

The minimal API should express:

```text
HistoryTables { history: Table, changeset: Table }
ValueSource = Live | Preimage(Option<encoded_bytes>)

resolve(tx, tables, encoded_item_key, target) -> ValueSource
record(tx, tables, encoded_item_key, commit, Option<encoded_preimage>) -> ()
changeset_key(commit, encoded_item_key) -> bytes
```

Provide borrowed inspection equivalent to `with_value` as well as an owned
convenience result. A record reader must be able to inspect the resolved bytes
and charge for copying them before allocation. The history crate neither
decodes cell values nor opens/commits transactions.

### Work

1. Implement checked commit-set serialization and successor selection. Use
   rank/select or an ordered seek supported by the pinned Roaring API; do not
   linearly walk every past commit to find the successor. Decoding the bitmap
   still has a size-dependent cost, which must remain documented.
2. Implement successor-based changeset lookup and an explicit missing-pre-image
   error. Return `ValueSource::Live` when no later change exists; the domain adapter then
   reads its live table from the same transaction.
3. Implement append plus changeset recording in the caller's write transaction.
   Validate ordering and duplicate constraints before writes where possible.
   A mutation failure requires aborting the enclosing transaction.
4. Keep error conversion independent of cells/index. Attach enough table/item
   context for debugging without embedding higher-level types.
5. Expose codec/commit-set helpers needed by history-table scans, so a history
   row already read by a cursor need not be fetched and decoded again.
6. Document physical backend value limits. A history bitmap is not limited to
   the 16 KiB allowance currently used for fixed engine rows. Do not silently
   truncate large histories; reject write failures atomically. Sharding large
   history sets is a later optimization with its own format change.

### Tests and exit criteria

- Table-driven predecessor/successor cases: no history, one event, exact
  equality, gaps, target 0, commits crossing `u32::MAX`, and `u64::MAX`.
- A property test compares resolution with an independent sequence of item
  states, including absent states and recreations.
- Missing changeset, truncated/trailing/malformed bitmap and invalid ordering
  fail explicitly; no fallback occurs.
- Duplicate records cannot replace the original pre-image.
- Transaction abort leaves both tables unchanged, including a failure between
  the two writes.
- Round-trip empty pre-images through MemoryStore and MDBX in the shared
  integration tests before declaring the format complete.
- The dependency graph contains no reference from history to domain crates.

## Iteration 2 Cell and index adapters

Implemented on 2026-11-13. `cells` and `index` now depend on `history`; their
`tables::HISTORY` descriptors pair `CELL_HISTORY`/`CELL_CHANGE_SET` and
`INDEX_HISTORY`/`INDEX_CHANGE_SET`. History tables remain outside `VERSIONED`.

Delivered interfaces:

- `CellReader::at(tx, commit)` selects historical point reads through existing
  `get` and `with_encoded_value` methods. `CellReader::new(tx)` keeps its existing
  live access path. Historical scans were deferred here and are now implemented
  in iteration 4.
- `IndexReader::{new, at}` provides owned `container(&IndexKey)` and borrowed
  `with_encoded_container` reads. Whole-term historical reads are completed in
  iteration 5 below.
- Both crates expose `history::record_changes(tx, commit, changes)`. Cells use
  existing `CellValueChange`; index uses `ContainerValueChange { key: IndexKey,
  before: Option<Vec<u8>>, after: Option<Vec<u8>> }` returned in
  `IndexUpdate::changed_containers`. The writer moves the canonical buffers it
  already read/encoded into this result, without extra payload clones or live
  reads. Existing `changed_terms` and trie integrity checks remain intact.

Typed reads reuse the existing cell/container parsers. Borrowed encoded methods
deliberately expose raw payloads before validation/allocation so callers can
charge or refuse further work first. Only empty changeset bytes mean absence;
empty live rows remain present and fail typed parsing. Missing selected
changesets and malformed commit sets propagate typed history errors.

The recording helpers take final origin-to-result changes, skip equal values,
and require aborting the caller's transaction on any error. Index payloads must
be the canonical bytes produced by `apply`; recording does not decode/re-encode
them. It rejects `Some(empty)` to prevent ambiguity with absent pre-images.
Target/head/coverage validation remains the caller's responsibility.

Validation includes six adapter integration tests (including a randomized
snapshot/control-store model), memory/MDBX timelines and reopen, boundary
container IDs, cell type/kind changes, deletion/recreation, corruption, borrowed
read access patterns and duplicate/no-op recording. Existing cell/index unit
tests and doctests, index/branch/record/API integration suites, formatting and
focused Clippy checks pass. Branch recording, format changes, retention policy,
record assembly and historical query wiring remain for later iterations.

### Cell work

1. Declare `CELL_HISTORY`, `CELL_CHANGE_SET` and their `HistoryTables` descriptor
   in `cells/src/tables.rs`.
2. Implement typed pre-image encode/decode and batch recording from
   `CellValueChange`. Preserve the entire tag, including the indexability bit.
3. Add a target-aware committed cell reader, preferably extending `CellReader`
   with a head/as-of mode while keeping `CellReader::new(tx)` as the head path.
   Its `get` and borrowed-value methods share the existing value parser.
4. Keep the low-level target contract explicit: the owner must validate the
   requested target and retention coverage. These storage helpers do not infer
   a public retention policy from missing rows.
5. Do not reuse current `validate_root` methods as historical proof validation:
   their singleton checks consult live flat tables. This iteration resolves
   values, not authenticated historical proofs.

### Index work

1. Declare `INDEX_HISTORY`, `INDEX_CHANGE_SET` and their descriptor.
2. Add a `ContainerValueChange`-style result containing the complete container
   identity and before/after `Option` payloads, and expose a `changed_containers`
   batch on `IndexUpdate`. Prefer owned canonical bytes already read/encoded by
   `apply`; do not reserialize old values or duplicate every payload in several
   result structures. Retain `changed_terms: Vec<IndexTerm>` for its existing
   consumers, derived from actual changed containers. Do not restore the
   removed `TermRootChange` or introduce root-locator fields.
3. Capture `stored` before each `Index` row is overwritten or deleted. Multiple
   changes to offsets within the same `(term, hi48)` produce one net container
   change. A term spanning several changed containers produces one entry per
   container, not one aggregate pre-image for the term.
4. Preserve net no-op behavior. Adding an existing posting, removing an absent
   posting, and restoring a posting to its origin membership produce no history
   for an unchanged container. Reuse PR 108's trie integrity checks for touched
   containers; a no-op must not bypass those write-time checks.
5. Encode the old canonical container bytes as the pre-image. Absence means the
   container did not exist before this commit. It does not imply that the whole
   term was absent: other containers may have remained. A present container
   must be nonempty and decode using the key's `hi48`.
6. Add a target-aware single-container resolver and an index read view. Share
   `BitmapContainer::decode(container_id, bytes)` and `Bitmap::from_containers` with live
   reads. Exact-term reads become complete in iteration 5, once discovery of
   containers no longer present in the live table is implemented.
7. Keep codec validation separate from authentication. Flat reads do not check
   payloads against IndexTrie, just as cell reads do not prove their values.
   Retain canonical decoding and explicit selected-changeset errors; do not
   claim these checks detect every omitted or semantically altered row.

### Tests and exit criteria

- Cell history preserves value, type and field/attribute kind across changes.
- Single-container reads cover absent, nonempty, last-offset deletion and
  recreation transitions, including `hi48 = 0` and its maximum value.
- A multi-container term changing just one container records only that
  container's pre-image; changing several offsets in it still records once.
- Equal content restored after intermediate commits resolves correctly from
  each container's own change history.
- Malformed present cell bytes or container payloads fail; absent is distinct from
  a missing changeset.
- Head readers retain their existing storage access pattern with no history
  lookup. Historical cells and individual containers match a snapshot model.
- Adding history leaves PR 108's live commitment hashes unchanged for the same
  state and net writes. Equality with pre-PR-108 roots is not expected.

## Iteration 3 History recording in seal and atomic publication

### Delivered

Implemented on 2026-11-13. Seal now passes the final cell and container changes
to the domain history writers in the same `Buffered` transaction as live state.
Commit replays that sealed batch without recomputing pre-images. History tables
remain outside the trie `VERSIONED` lists. Existing conflict, discard, retry and
immutable-data recovery behavior now includes all four history tables.

The database format is **2**. Opening a format-1 database rejects it without
migration or repair. Iteration 9 extends format 2 genesis with the host’s
minimum retention. The local pruning window can change on reopen with the
same genesis identity.

The private `pruning/src/history.rs` module owns `Superblock/history_floor`,
encoded as `u64_be` and initialized to zero in the genesis transaction.
Database opening uses `Pruner::initialize` and `Pruner::validate`; neither exposes
the floor value. Reopen rejects missing, malformed or future metadata. This is
a physical coverage promise for cells and index containers, independent of
trie retention and public policy. The module was renamed from `coverage.rs` and
made private on 2026-11-16 to group history pruning internals alongside `gc.rs`.
Genesis creates no history events: its reserved cells exist at the earliest supported
target, commit 0. Their first later modification records the genesis value;
reserved cells created after genesis still record an absent pre-image.

Open-time admission reserves the eight-byte commit prefix for cell and index
changeset keys, including reserved binary keys and actual pricing-cell names.
Pre-images use the live value codecs and need no extra value-size allowance.
Nested history storage-capacity errors preserve the public `StoreFull` mapping.

Verification covers Memory and MDBX publication/reopen, net changes, independent
containers, genesis/system cells, rollback/discard/conflicts, repeated seal,
retryable seal failures, atomic failures in each history table, and immutable
publication with an initially uncertain outcome. Format rejection, coverage
validation, reopening with different pruning windows without changing genesis
identity, and backend key boundaries are tested.
The full workspace tests and doctests with all features pass, as does workspace
Clippy for all targets and features with warnings denied. The public historical
facade remains gated; no new write charge or query pricing was introduced.

### Files

`branch/src/seal.rs`, `commit.rs`, `buffer.rs` as needed, branch tests,
`api/src/genesis.rs`, `api/src/config.rs`, `api/src/error.rs`,
`api/src/open_error.rs`, `pruning/src/history.rs`, API examples, and
opening/integration tests.

### Work

1. After `cells.apply` and `index.apply`, call their typed history writers using
   `changed_cells` and `changed_containers`. Stage all history rows in the same
   `Buffered` transaction before `into_writes()`.
   Extend branch/API error classification for the new domain `History` variants,
   including nested `HistoryError::Storage(StorageError::Full)`, so capacity
   failures retain their public `StoreFull` meaning when recording is enabled.
2. Keep publishing as replay of the already-computed write set. Remove the
   deferred-history comment. Do not recompute pre-images from live tables in
   `commit::stage`.
3. Keep history tables out of the existing trie `VERSIONED` append-only table
   lists. Item-keyed history rows are rewritten; changeset immutability is
   enforced by the history API. Ordinary sorted puts are adequate initially.
4. Preserve head-conflict and discard behavior. Two sealed siblings can use
   the same provisional commit; only the winner's history reaches storage.
5. Write format and coverage metadata during genesis initialization in its
   transaction. Baseline genesis cells do not get artificial creation events
   at commit 0. Low-level test stores must initialize or explicitly provide
   equivalent coverage before using validated historical reads.
   Through iteration 7 the local pruning window is the sole implemented
   history-retention setting. Iteration 7 adds read selection using that window
   and physical coverage; iteration 9 later adds cleanup with the
   same cutoff.
6. Extend open-time key limits to include `8 + encoded_cell_key_len` and
   `8 + encoded_index_container_key_len`. The latter includes the term's
   terminator/escaping and six-byte `hi48`; use the landed
   `IndexKey::max_len` rather than duplicating its formula. Include reserved
   binary keys and actual pricing names, not just user-name limits. Account for absent/present
   pre-image value sizes under the chosen codec.
7. Keep the existing immutable-data publication recovery protocol intact.
   History belongs to the MDBX publication outcome checked alongside head and
   other staged metadata; do not write it separately while resolving recovery.

### Tests and exit criteria

- Publish create/update/delete/retype/kind-change commits and inspect both
  history tables and corresponding pre-images.
- Several operations on one cell in one branch produce one origin pre-image.
- Several postings changed in one container produce one container pre-image;
  a second container under the same term has an independent entry. A removed
  last container retains the bytes needed to discover that term historically.
- Change then restore, create then delete, rollback and discard create no net
  history for those items. Allocator/system changes are checked independently.
- Repeated seal or retry after a recoverable publication failure does not append
  duplicate events. Losing a publication conflict changes no history rows.
- Fault injection during replay verifies all-or-nothing history, state and head.
- Reopen MDBX and read back recorded history, including after a publication whose
  outcome was initially uncertain.
- A maximally admitted key fits its changeset. A configuration that only fits
  live keys fails at open, rather than at a later unrelated commit.
- The historical facade remains disabled; recording itself is now complete.

## Iteration 4 Historical enumeration of a record ID's cells

### Delivered

Implemented on 2026-11-16. `CellReader::at(tx, T).scan_record(record_id)` now
returns historical cells in name-byte order. `scan_user_cells(record_id)` uses
the same range as branch user-cell scans, starting at `$`; `#key` and `#meta`
remain available through point reads. Unrestricted scans preserve raw reserved
and binary names without checking user-name grammar. The temporary
`HistoricalScanUnavailable` error is removed.

The iterator lives in `cells/src/scan.rs`. Its public type is now
`CellScan<'tx, R: ReadTransaction>` because historical resolution needs the
borrowed transaction as well as its cursors. It merges one pending live key and
one pending history row, deduplicates equal keys, decodes the scanned commit set
once and calls the shared `with_preimage` helper for the selected successor.
It never point-reads a history bitmap already supplied by the scan. A live
fallback borrows the current value through the same transaction. This extra
lookup avoids copying live payloads during historical lookahead. Live scans
use only their Cell cursor, without history access or extra point reads.

Ordinary iteration returns owned `(CellKey, CellValue)` rows. Iteration 6 unified
the callback API as `next_with(context, before, inspect)`: `before` authorizes
each actual cursor advance, commit-set package and selected-value lookup,
including work for absent candidates and terminal probes. The second callback
receives the selected raw value before domain parsing or copying and can return
a custom result/error. These callbacks introduce no pricing policy themselves.
Storage, codec and callback errors terminate iteration, as does exhaustion.

Construction opens cursors but fetches no rows. Historical work depends on
candidate count and encoded commit-set sizes, including candidates absent at T.
Lookahead copies keys and one encoded history row but no cell payloads; commit
set decoding has its own allocation cost. One `next()` can skip many absent
cells. The branch hidden-range optimization is unchanged.

`integration-tests/tests/historical_cell_scans.rs` compares enumeration against
independent saved states on MemoryStore and MDBX, including reopen and an
in-flight iterator held across publication. Random histories cover type/kind
changes, deletion and recreation. Other checks cover raw names, prefix ordering,
record bounds, maximum record IDs, user metadata exclusion, terminal corruption
and storage errors, bounded lookahead, callback cancellation and borrowed
payload inspection. The existing point-read adapter test no longer expects
historical enumeration to be rejected.

Verification: full workspace tests and doctests with all features pass; workspace
Clippy for all targets/features with warnings denied and formatting checks pass.

Target/head/retention validation remains the caller's responsibility. Public
record/query historical reads stay gated until their later iterations; this
change adds no record-key resolution, logical record assembly or cleanup.

### Work

1. Add a lazy cell iterator that merges the record-ID prefix in `Cell` and
   `CellHistory`, in complete encoded-key order. Deduplicate equal keys.
2. Resolve each candidate at T using an already-loaded history bitmap where
   available. A live-only key uses the current value under the coverage
   contract. A history-only key may recover a deleted cell or resolve absent.
3. Emit only present cells, once each, in the same name-byte order as the live
   iterator. Support raw reserved names and binary names; no user-name grammar
   validation belongs here.
4. Provide the user-cell enumeration needed by full user-record reads, while
   keeping `#key` and `#meta` available for separate point reads. Keep the
   branch-specific hidden-range optimization in `branch`; it is not a history
   index and should not be reused as one.
5. Preserve lazy errors and fused-iterator behavior. Provide accounting hooks
   before candidate resolution and payload copying. Do not load a full record
   or all candidates merely to construct the iterator.
6. Document complexity in candidate count and history-bitmap size. Historical
   `next()` may skip many candidates absent at T; it does not inherit the
   branch iterator's constant-work-per-live-cell guarantee.

### Tests and exit criteria

- A cell deleted after T appears; a cell created after T does not.
- Deleted/recreated names resolve their old type and value correctly.
- Live/history duplicate keys appear once, with byte ordering unchanged.
- Empty records, only reserved cells, raw binary names, names sharing prefixes,
  neighboring record IDs and the maximum record ID do not leak across bounds.
- Many candidates absent at T do not cause eager materialization; accounting
  hooks can stop work before another candidate is resolved.
- Compare enumeration against all cells in independently saved commit states.
- No record-key binding resolution or construction of `Record` enters `cells`.

## Iteration 5 Historical container discovery and term assembly

### Delivered

Implemented on 2026-11-17. `IndexReader::at(tx, T)` now supports `bitmap`,
`postings`, `term_exists` and `terms(TermRange)`. Exact-term reads discover
historical-only containers as well as live ones. Range scans reuse the existing
`TermRange` constructors and `key::bounds` conversion for inclusive/exclusive
endpoints, string prefixes, name/type runs and the whole index.

`index/src/scan.rs` owns `ContainerScan<'tx, R: ReadTransaction>` and the shared
`TermScan<'tx, R: ReadTransaction>`. The container stream merges complete
`(term, hi48)` keys from `Index` and `IndexHistory`, deduplicates equal keys,
decodes each scanned commit set once, and reads the pre-image at the first
modifying commit strictly after T. Without a successor it borrows the live
container from the same snapshot. Empty pre-images and missing live rows mean
absence; a missing selected pre-image or malformed selected encoding is an error.
Live scans borrow cursor payloads directly, with no history access or point reads.

`IndexReader::containers_for_term` and `containers_for_range(TermRange)` expose
the lower stream. Its `next_with(context, before, inspect)` hooks allow callers
to refuse individual operations or inspect borrowed bytes before decoding/copying.
The ordinary iterator returns `(IndexKey, BitmapContainer)`. These hooks introduce
no pricing policy. Iteration 6 replaced the candidate-only hook with these
per-operation checkpoints. Extra retained rows can increase charged work.

Term assembly groups resolved candidates, including their absent states, by
term before filtering. It uses `Bitmap::from_containers`, omits terms with no
present containers, and keeps one resolved candidate from the next term as
lookahead. Keeping absent candidates visible internally prevents a request for
one term from resolving arbitrarily many absent later terms merely to find its
boundary. Construction fetches no rows; storage, codec and callback errors stop
iteration, and a failing term is never emitted with only some of its containers.

The existing live `Index::{bitmap, postings, terms}` methods delegate to
`IndexReader::new`, sharing the same container decoding and term assembly.
`TermScan` now takes a transaction lifetime/type rather than a cursor type;
inferred callers retain the same iteration API. The existing free `term_exists`
helper keeps its live key-only behavior for write planning; the new reader method
checks for the first resolved-present container and validates its payload.

`integration-tests/tests/historical_index_scans.rs` compares results with
independent saved posting sets on MemoryStore and MDBX, including reopen and an
in-flight iterator across publication. Deterministic and random histories cover
deleted/future-only terms and containers, independent successor commits within
one term, type changes, no-ops, empty commits, maximum IDs, exact/range agreement
and string/name/type bounds. Instrumented reads verify one-pass discovery,
borrowed payload hooks, bounded term lookahead, no repeated history lookup,
terminal storage/corruption failures, and rejection of partial term results.

Verification: all 11 historical index scan tests pass, along with the existing
index/history adapter suites. Full workspace tests and doctests with all features
pass; workspace Clippy for all targets/features with warnings denied and
formatting checks pass.

Target/head/retention validation remains the caller's responsibility. Public
historical record/query wiring and query pricing remain in their later scopes.

### Work

1. Merge bounded scans of `Index` and `IndexHistory` in complete container-key
   order. For exact terms use `IndexTerm::as_bytes()` as the prefix; for ranges
   use `key::bounds(TermRange::bounds())`. Deduplicate `(term, hi48)` keys, not
   terms, and resolve each candidate independently at T.
2. Decode present container bytes using the key's `hi48`, skip absent
   containers, and group adjacent resolved containers by term. Produce
   `(IndexTerm, Bitmap)`, matching PR 108's live `TermScan`, using the existing
   `Bitmap::from_containers` assembly. Omit a term only if all its candidate
   containers resolve absent. Preserve hi48 order and reject malformed keys.
3. Complete temporal `bitmap`/`postings` for an exact term through this same
   discovery path; scanning only its live rows would miss deleted containers
   even if the term itself still exists. Define historical term existence by
   finding at least one present container, not any history row.
4. Cover ranges, string prefixes, name/type runs and whole-index scans through
   the landed `TermRange` API (`all` included). PR 108 removes
   `terms_with_prefix`; do not recreate it solely to match the older plan.
   Reuse the landed prefix-range constructor and physical bound conversion.
5. Factor row grouping/assembly from the live reader so both paths share it.
   Keep the merged container stream lazy, reusing loaded history bitmaps. Do
   not rescan the entire range once per term, copy a whole term into a
   changeset, traverse IndexTrie, or reconstruct postings from primary cells.
6. A term's bitmap is materialized when requested, as in PR 108. Expose a
   lower-level container stream/work hooks for future charge-before-container
   query metering; term-level laziness alone does not bound one large term's
   work. Account for historical candidates that resolve absent as well.
7. Keep bounds and type runs identical to live scans. A value retyped after T
   belongs to the historical type's run, not today's type's run. Apply the
   landed string/NUL rules rather than raw prefix concatenation.

### Tests and exit criteria

- Terms completely deleted since T remain discoverable; future-only terms do
  not become matches.
- A term still live in one container recovers a different container deleted
  since T. A container created after T is excluded even if older containers
  of the same term remain present.
- Different containers of one term select different successor commits; a
  single term-level change number cannot pass the reference-model tests.
- Exact equality and a one-value range agree at every tested target.
- Inclusive/exclusive endpoints, unbounded ranges, prefix endpoints, empty
  ranges and multiple types obey PR 108's live semantics. Include empty strings,
  strings sharing complete-value prefixes, maximum hi48, and NUL rejection or
  escaping according to the final codec.
- Missing selected container pre-images and malformed canonical container
  bytes yield errors, never an empty posting list. Ordinary reads are not
  completeness proofs and cannot detect an entirely missing discovery entry.
- Each term is yielded once with every present container; duplicate live/history
  keys do not duplicate memberships. A partially decoded term is never emitted
  when a later container in that term fails.
- Iteration stops on the first storage/codec failure and remains fused.
- The term sequence and bitmap contents match saved reference states.

## Iteration 6 Historical-read pricing and charge checkpoints

Status: implemented on 2026-11-18 with the simplified pricing scope below.

### Clarified pricing decision

The same pricing schedule supplies the same **unit prices**, regardless of the
node's retention settings. This does not require equal total receipts, ledgers or
budget stopping points across nodes retaining different amounts of history.
An archival node may traverse more historical names and process longer commit sets.
Those additional scan steps, selected lookups and encoded bytes are chargeable.

The user explicitly confirmed the commit-set package:

```text
read.commit_set + encoded_bitmap_length * read.byte
```

`read.commit_set` is one flat processing surcharge per processed commit set,
independent of its length, cardinality, target age and retention setting.
`read.byte` separately charges the encoded bitmap bytes. Thus the surcharge is
constant; the total bitmap charge can grow with encoded size. No charge per
modifying commit or measurement of decoded allocation size is introduced.

Keep the original storage/access design from iterations 1–5:

- One `CellHistory` row per cell and one `IndexHistory` row per container, holding
  that item's retained modifying-commit set in the existing Roaring encoding.
- Existing commit-prefixed `CellChangeSet` / `IndexChangeSet` pre-images.
- Existing live/history cursor merge for scans; reuse a scanned history row to
  resolve its candidate, without rereading that history row by key.
- No commit blocks, new directory tables, heap-based block merging, new key
  framing or block-aligned pruning floor. Storage format remains 2.

A history entry represents one net item change in a published commit; repeated
patches within one branch do not create separate history points. Write charges
already cover the agreed pre-image maintenance model. That makes normal workloads
plausibly manageable, but is not a proof of constant processing time: the current
codec still decodes the whole retained bitmap using Roaring's checked decoder. Preserve
this explicit pricing approximation and measure hot-item/archival cases later.
Do not redesign storage speculatively to make all read costs constant.

### Weights and checkpoints

Added one weight, `READ_COMMIT_SET` / `read.commit_set`. The supported metering
code version is now 2, with configuration examples and fixtures updated accordingly.
A metering code change alone does not require a storage-format change.
Existing live/branch read charges and write accounting remain unchanged.

| Operation | Charge | Checkpoint and counting rule |
| --- | --- | --- |
| Call admission | `read.admission.base` | Existing admission rule. |
| Each supplied projection name, including duplicates | `read.admission.entry + name_length * read.admission.byte` | Before normalization. |
| Fixed read setup | `read.base` | Existing setup checkpoint. Snapshot/target selection still precedes admission. |
| Selected public-key binding value | `read.key` | Before its selected lookup in `Cell` or `CellChangeSet`; no additional `read.cell` for that same lookup. |
| Point lookup in `CellHistory` | `read.cell` | Before the lookup, including missing history. Scans reuse their already-fetched history row. |
| Advance a `Cell` or `CellHistory` cursor | `read.cell_scan` | Before each actual advance attempt, including attempted terminal/out-of-prefix probes. Buffered rows are not charged again. |
| Process a commit set | `read.commit_set + encoded_bitmap_length * read.byte` | Atomic package before the first bitmap copy, checked decode or successor seek. Once per processed bitmap. |
| Fetch a selected ordinary cell value | `read.cell` | Before the point lookup in `CellChangeSet` or live `Cell`, including absence. Identity/meta are ordinary cells. |
| Materialize returned cells | `returned_cell_bytes * read.byte` | Before variable-size result parsing/copying. Missing cells return no bytes. |

Bitmap length excludes its storage key. Returned cell bytes retain D4's
`8 + name_length + tagged_value_length`. Internal bitmap bytes enter the read
ledger only, never `#meta`, user effects or query output-size limits. Bounded key
comparisons and merge bookkeeping are included in scan charges.

Missing history pays its lookup but no commit-set package. A present bitmap pays
processing even if it has no successor. An absent pre-image pays the selected
lookup but no result bytes. A selected missing changeset remains corruption.

### Implementation scope

1. In `metering`, add the weight and one combined `ReadStep` for flat-plus-byte
   processing. Reuse checked arithmetic, atomic budget admission and stopped-meter
   behavior. Update supported pricing code/configuration fixtures; missing prices
   remain errors and only explicitly configured zero prices are free.
2. In `history`, add pricing-agnostic hooks before point lookups, commit-set
   copying/processing and selected pre-image access. Preserve existing tables,
   keys, codec semantics and borrowed-value access.
3. In cells and index, propagate these hooks through their existing point readers
   and scans. Authorize each live/history cursor advance separately. Replace the
   `before_next` candidate hook because one candidate can advance both cursors.
   Authorize a history bitmap before the scan copies it
   into lookahead, and do not charge/copy it twice when later selected.
4. In `record`, map cell work to the existing meter, distinguishing the selected
   binding lookup from an ordinary cell lookup. Charge returned projected/reserved
   cells before copying. For full user records, prepay historical
   `#meta.cell_bytes + 45 + 46` once, then charge discovery/resolution incrementally;
   do not also prepay `#meta.cells * read.cell_scan` or charge returned bytes twice.
   Metadata counts present cells, not all historical candidate names.
5. Keep index hooks reusable for later query pricing. Do not assign cell prices
   to index work or implement complete query charging in this iteration.
6. Test the agreed charges and operation ordering with the existing storage
   layout. Keep public historical `get` gated until iteration 7, which supplies
   target validation, current-price selection and shared logical record assembly.
   Adding `evaluated_at` and implementing history pruning remain outside scope.

### Tests and exit criteria

- Hand-counted ledgers for historical binding/ordinary-cell point reads: missing
  history, successor/no successor, absent pre-image, missing changeset and malformed
  bitmap. Cover zero/max targets and strict successor selection.
- Exact-budget and one-unit-short checks before lookups, each cursor advance,
  atomic flat-plus-byte processing, and returned-value copying. Refused work
  contributes nothing to the ledger and performs no associated operation.
- Missing prices, explicit zero prices, cost/count overflow and sticky failure
  under limited and unlimited budgets. Earlier admitted work remains charged
  after absence, storage/codec failure or subsequent budget exhaustion.
- Overlapping live/history keys, history-only/live-only names, absent candidates,
  lookahead, early stop, terminal/out-of-prefix probes and buffered-row reuse.
  A failing scan is fused. Never process another record's boundary bitmap.
- Full-record byte prepayment occurs once; historical traversal is incremental.
  Preserve projection admission and existing head/branch/write accounting.
- Different retention settings return the same logical data at a jointly
  supported target, but may produce different charged counts and totals. Verify
  the same flat surcharge per processed set and the byte charge for its actual
  encoded size; do not require equal ledgers or budget stopping points.
- Exercise memory/MDBX and generic index hooks. No storage-format bump, extra
  history tables, block retention requirement or public historical API enabling.

### Delivered

- `metering/src/weight.rs` declares `read.commit_set`;
  `metering/src/read.rs` adds `ReadStep::CommitSet { encoded_bytes }`. The flat
  surcharge and encoded-byte charge form one atomic admission package using the
  existing checked arithmetic and sticky-failure behavior. Explicit zero prices
  remain valid; missing prices remain errors.
- `history/src/read.rs` defines pricing-independent `ReadOperation` values for
  callbacks reporting point lookups, cursor advances and commit-set processing. `HistoryTables`
  keeps each read implementation in `read_commits_with_callbacks`,
  `with_resolved_with_callbacks` and `with_preimage_with_callbacks`. The original
  `read_commits`, `with_resolved` and `with_preimage` signatures are thin wrappers
  supplying no-op work callbacks, with no duplicated resolution or storage logic.
- Cell and index readers likewise implement their reads in
  `with_encoded_value_with_callbacks` and `with_encoded_container_with_callbacks`,
  with `context`, `before` and `inspect` arguments. Original `with_encoded_value`
  and `with_encoded_container` signatures are thin wrappers supplying no-op work
  callbacks. Typed `get` and `container` use these short wrappers.
  The redundant private read adapters in each domain's `history.rs` are removed;
  those modules retain history recording. Owned `resolve` uses the short shared
  history wrapper; metered callers use `_with_callbacks`. Scans use one
  `next_with(context, before, inspect)` API, replacing the candidate-only hook.
  Each scan authorizes cursor advances and selected-value lookups separately. A scanned
  history bitmap is authorized before its first copy, then reused from lookahead
  without another processing charge or history-table point lookup. Scan errors
  remain terminal. Index term assembly forwards these callbacks and a callback
  before container decoding; it retains one resolved candidate across term
  boundaries. Index pricing remains the future query caller's responsibility.
- `record/src/read_metering.rs` maps cell work to `ReadMeter`, distinguishes binding
  lookups from ordinary cell lookups, and charges returned cell bytes before
  copying. `RecordPrepayment` prepays full-record returned bytes once and checks
  remaining metadata counters before each copy. Discovery and resolution remain
  incremental; no historical scan-step count is inferred from `#meta.cells`.
- `integration-tests/tests/history_pricing.rs` adds eight accounting and ordering
  tests covering exact/insufficient budgets, absence, malformed data, storage
  failure, lookahead, full-record prepayment, index callbacks and different
  retained histories. Memory and MDBX checks confirm that retention can change
  bytes, steps, totals and budget stopping points while preserving read results
  and the flat processing unit.

The commit-set codec, table layout, history writes, storage format 2 and pruning
remain unchanged. Iteration 6 left public historical `get` gated; iteration 7 supplies
target/coverage validation, current-price selection and logical record assembly.
Bitmap-size-dependent processing prices and chunking remain measurement items.

Validation: workspace/all-feature tests including doctests passed (817 passed,
2 ignored), as did the all-target build, Clippy with warnings denied, benchmark
compilation, formatting and diff checks. The test suite covers both the short
wrappers and the `_with_callbacks` implementations, including failure ordering
and metered lookahead reuse.

### Deferred measurement and optimization

Keep commit-set growth, checked-decode cost, compression patterns,
repeated reads of hot items and archival scan costs on iteration 10's measurement
list. Paid mutations help account for creating history; they do not establish a
hard bound on the work of each later read. Assess these workloads before changing
the model. Future options include processing charges that depend on bitmap size,
cardinality or representation (in addition to the encoded-byte charge), or splitting
commit sets into separately stored chunks/containers. These are assessment items,
not decisions or prerequisites for iteration 6. Keep the flat processing surcharge
and existing per-item bitmap layout for this implementation.

## Iteration 7 Historical logical record reads and pricing integration

Status: implemented on 2026-11-19.

Scope decision updated on 2026-11-18: consume iteration 6's pricing model and
checkpoints to enable historical `get`. Adding `evaluated_at` to `Outcome` or
`Receipt`, and its associated mapping/failure semantics, remains excluded.
Keep the existing receipt shape and `priced_at` behavior. Snapshot head H and
selected historical target T remain distinct in internal read context.

### Work

1. Define the shared committed-read context before enabling historical reads:
   one storage snapshot supplies head H, selected target T and all cell/history
   data. Omitted T selects head; a target after head is rejected. Keep pricing
   selection separate, and reuse this context for query/count in iteration 8.
   An explicit T equal to H uses the live path and incurs no history surcharge.
2. Add supported-target validation to pruning's public interface, interpreting
   its floor privately in `pruning/src/history.rs`. Use the existing pruning
   window W: earliest is `max(H.saturating_sub(W), floor)`, or just the floor
   when pruning is disabled. Iteration 7 shipped head-only reads for W=0.
   Iteration 9 adds the genesis minimum check at open. Validate before domain resolution, using head
   and metadata from the same transaction. Histories remain unpruned until
   iteration 9; do not infer availability from empty history or missing Roots.
3. Propagate structured target errors through `RecordError`, `QueryError` and
   `ApiError`: future commit, outside-supported-interval target, and missing or
   corrupt coverage are distinct from logical `NotFound`. Keep the internal
   floor hidden from record/query implementations. This validation is part of
   the public read milestone, independent of later destructive cleanup.
4. Keep record admission and assembly in `record/src/read.rs`, using a concrete
   `MeteredCellFetcher` adapter in `read_metering.rs` for point reads, borrowed-value
   inspection and enumeration. Its variants hold either a guarded branch
   `CellRead` or a committed head/as-of `CellReader`; source selection needs no
   extra trait. Do not move record semantics into `cells` or make `cells` depend
   on `branch`.
5. Resolve `#recordKeys[recordKey]` at T. Read `#key`, `#meta`, projected cells and
   full-record contents at that same T. Recreating the same external key with
   a new record ID must still return the old identity at older targets.
6. Keep existing projection rules, including empty projections and duplicate
   names. Logical existence comes from the historical binding; a projection
   that requests no values still checks existence.
7. Use historical `#meta` for logical count/byte checks. Do not stop scanning
   candidates after inspecting `meta.cells` raw keys: only resolved-present
   cells contribute to that count. Avoid adding an uncharged full corruption
   audit to normal reads; preserve the existing validation contract.
8. Capture the current pricing snapshot using the existing provider's
   synchronization contract, independently of selected T. Preserve branch
   pricing at the branch origin. Preserve `priced_at` in existing outcomes and
   receipts on success and failure without opening another snapshot for it.
9. Integrate iteration 6's metered adapter into binding resolution, projected
   reads and full/reserved-record scans. Preserve its exact charge order,
   actual-work counting, flat-plus-byte bitmap processing and failed-step
   accounting. Full user records prepay returned bytes from metadata while
   historical traversal/resolution is charged incrementally; do not reintroduce
   a scan charge based solely on the number of cells present at T.
10. Preserve existing live and branch accounting, read effects and receipt/error
    mapping. Reuse the new snapshot context without accidentally enabling query
    execution against historical T while its data sources still read head; keep
    query/count head-only until iteration 8 wires all temporal sources.
11. Enable `ReadTarget::Commit(T)` for valid retained targets only after the
    complete validation, read, receipt and accounting paths are tested. History
    cleanup is not a prerequisite; it follows in iteration 9. Pricing and the
    agreed charge checkpoints from iteration 6 are prerequisites.

### Tests and exit criteria

- Validate genesis, H-W, H-W-1, H, future T, head smaller than W and zero W;
  pruning disabled exposes all physically covered targets. Use metadata fixtures
  for nonzero/missing/malformed floors and ensure rejection precedes live fallback.
- Keep a read snapshot open across publication; selected target, head, coverage
  and returned data stay tied to that snapshot.
- Full and projected reads across creation, patch, deletion, recreation,
  retyping, kind changes and missing projected fields.
- Same external key assigned to different record IDs over time; queries by old
  ID and key-addressed gets agree on the selected identity.
- Reserved records and binary binding names resolve historically.
- Historical `#meta` and user-cell bytes/counts agree; malformed metadata or
  bindings fail rather than returning a partial record.
- Change prices after T: reading T uses current admission prices while the
  returned data reflects T. Preserve `priced_at` and charged work on failures
  under the existing receipt contract, without adding an `evaluated_at` field.
- Exact-budget and insufficient-budget tests stop before refused history or
  copy work. Include many candidates absent at T and nonzero prices.
- Nodes with different extra physical retention return the same logical data
  at a jointly supported target; actual work and resulting receipts may differ.
  Apply the same unit prices, including one flat surcharge per processed set.
- Explicit `Commit(H)` and `Head` use the same live path and ledger; neither
  performs history work or requires `read.commit_set` to be priced.
- Existing branch reads, live scan costs and write accounting regressions pass.
- Historical `get` is now a complete supported public feature.

### Delivered

- `record::CommittedRead` holds one transaction, its head H and the selected
  data target T. Historical selection validates availability before constructing
  the temporal cell reader. Head and explicit `Commit(H)` retain the live path,
  without history metadata reads or history-processing charges. Query/count open
  this context directly and keep their head-only check in `Queries::read_report`
  until temporal sources are wired; the old snapshot helper is removed.
- `Pruner::validate_target` owns the supported-interval check and reads its
  private history metadata in the supplied transaction. It applies the existing
  window and previous cleanup floor; no metadata is repaired or changed by reads.
  `Branches::pruning` exposes the same node-local configuration used by commits.
- `RecordError` and `QueryError` preserve structured target failures. API callers
  receive `CommitInFuture`, `CommitOutsideHistory` (with the supported interval)
  or `InvalidHistoryMetadata`, distinct from logical `NotFound`. Target rejection
  preserves the captured head in `priced_at` and remains before charged admission.
- `record/src/read.rs` shares identity resolution, projection normalization,
  metadata validation and record assembly through the concrete `MeteredCellFetcher`
  enum. `read_metering.rs` owns its `Branch` and `Committed` variants, operation
  charges and scan/prepayment helpers; it replaces the old `ReadCells` trait and
  `historical.rs` module. Every committed `get` uses `CommittedRead::cells()`.
  Full user-record scans select their charging strategy in the adapter using the
  reader's history mode; live head and branch reads share one prepaid scan helper.
  Live/branch scans retain their prior accounting. Historical point
  reads and scans use iteration 6's adapters, including binding lookup roles,
  atomic bitmap packages and byte prepayment. Full historical scans charge each
  operation through exhaustion, check prepaid allowances before copying, and
  verify the final counts against historical `#meta`; there is no extra unmetered
  audit pass. Reserved-record scans charge returned bytes per emitted cell.
- `Records::get` captures prices at H for committed reads, independently of T,
  and at the branch origin for branch reads. It uses the existing pricing-provider
  contract; committed weight changes are tested by reopening/reloading, without
  adding runtime admin refresh. Receipt fields and write accounting are unchanged.
- Eight API integration tests cover creation, retyping/kind changes, deletion,
  recreation, projections, empty records, binary bindings, reserved records,
  nonzero prices and budget boundaries, metadata/identity corruption, retained
  targets and snapshot consistency. Lifecycle, exact pricing and changed-price
  scenarios run on memory and MDBX. Pruning unit tests cover window/floor bounds
  and invalid metadata; API tests verify error conversion through record/query.
  Existing query/count, branch-read and write tests remain passing.

Validation: workspace/all-feature tests including doctests passed (828 passed,
2 ignored), as did the all-target build, Clippy with warnings denied, benchmark
compilation, formatting and diff checks.

Snapshot-helper cleanup validation on 2026-11-23: record/query tests including
doctests and API/record integration tests passed (319 tests). Clippy for the
affected crates and integration targets, formatting and diff checks also passed.

Committed-reader cleanup validation on 2026-11-23: cells/record tests including
doctests and API/record integration tests passed (179 tests). Existing budget
checks also cover explicit `Commit(H)`, including full/projection/reserved reads
on memory and MDBX. Clippy, formatting and diff checks passed.

`MeteredCellFetcher` refactor validation on 2026-11-24: record tests including doctests
and API/record/history-pricing integration tests passed (123 tests). Workspace
Clippy for all targets/features, formatting and diff checks passed.

## Iteration 8 Historical queries and counts

Deferred until the remaining query implementation and query metering are complete.
Resume here after history pruning, using the query meter's agreed operations and budgets.

### Work

1. Extend `IndexSource` to hold the selected head/as-of index view. Its
   `postings` method discovers and resolves all containers of the exact term;
   its `scan` method groups temporal container rows into term bitmaps. Keep
   PR 108's `PostingSource` interface and avoid restoring `bitmap_at`.
2. Supply the target-aware `CellReader` through `CellSource`, and use that same
   reader for record materialization. Filter membership, every sort key,
   projection, identity and metadata must agree on T.
3. Reuse `match_set`, existing filter planning and `SortingStrategy`. Preserve
   multi-key sorting, absent/other-type ordering, ID tie-breaks, offset, limits
   and `with_total` behavior.
4. Change the query read callback/context so it cannot confuse snapshot head H
   with historical target T. Keep the existing `QueryPage::evaluated_at` tied
   to execution snapshot head H; `priced_at` continues to describe admission
   pricing, including failed queries. This does not depend on adding a receipt
   field excluded from iterations 6 and 7.
5. Cover `count_report` as well as `query_report`; counting at T must not read
   today's posting lists. No record materialization should be added to count.
6. Preserve error propagation through lazy container resolution, canonical
   decoding and term grouping. A selected changeset that is missing or corrupt
   is an error, never a smaller match set. Keep the flat-read integrity contract:
   a successful query is not a proof against IndexRoot or a range-completeness
   check.
7. Wire the temporal sources into the completed query meter. Reuse iteration 6's
   commit-set checkpoints and iteration 7's target-aware cell and record readers.
   Follow the query meter's rules for index traversal, posting containers, set
   operations, sorting and pagination. Materializing by internal ID skips the
   public-key binding lookup that `get` requires.
8. Each offset/page call opens a new snapshot and revalidates T through the
   shared committed-read context introduced in iteration 7. A named target
   remains stable while retained, but holding a previous page does not lease
   retention. Do not introduce cursor or archival APIs as part of this work.

### Tests and exit criteria

- Run existing equality, membership, range, prefix, existence, Boolean and sort
  suites against historical targets as well as head fixtures.
- A term removed from the live index still matches at T. A new term after T
  does not match there. Retyped attributes stay in the appropriate old type run.
- Membership changes and sort-value changes after T do not affect historical
  results. Include an unindexed field used for sorting and missing sort values.
- Spread matching IDs across several hi48 regions, then delete one container,
  create another and leave a third unchanged. Historical equality, range and
  count results must include exactly the containers present at T.
- `count(T, filter)` equals `query(T, filter).total_matched`; paginated results
  concatenate to the same ordered records as an unpaginated query at T.
- Query materialization agrees with historical `get` for each returned key.
- Compare historical `query`, `count` and pagination with saved results before
  and after real partial sweeps. A fresh call for a target outside retention
  returns `CommitOutsideHistory`, including between pages.
- Concurrent head publication does not mix target versions within one query.
- Verify historical query and count receipts and budget failures under the
  completed query-metering contract.

## Iteration 9 History retention and pruning

Implemented on 2026-11-26. Both publication paths sweep cell and index history
in the transaction that advances head. The retained-state checks exercise
record reads, cell scans, exact-term postings and term ranges.

### Read validation and retention integration

1. Store the host's minimum as a `u64` in the genesis cell `#params.#minRetention`.
   It contributes to genesis identity. The operator's local W remains outside that
   identity. On create and reopen, reject a finite W below M before any mutation.
   Disabled pruning is valid. For a database initialized from genesis, reject a
   persisted floor above `head.saturating_sub(M)` on reopen. Increasing W cannot
   repair missing history. Keep storage format 2. It has not been deployed, so
   `#minRetention` is part of its genesis schema from the outset. Ordinary reads
   keep using iteration 7's local-window and physical-floor checks. To keep a reorg of D commits possible,
   the host chooses M ≥ D. Undoing to H−D needs the pre-images for changes in
   (H−D, H], all of which lie above the pruning cutoff when W ≥ M.
2. Connect destructive cleanup to the private history metadata introduced in
   iteration 3. The floor never moves backwards when the window grows or pruning
   is disabled. Preserve `max(H.saturating_sub(W), floor)` as the earliest
   supported target when pruning is enabled, and the floor alone when disabled.
   A future import/migration must explicitly establish its own baseline.
3. Exercise existing target validation against the floor advanced by real cleanup,
   including window shrink/growth, pruning disable/enable and reopen. Missing or
   malformed metadata remains an error before any live fallback.
4. Keep the same supported interval for cell and filtered reads. Retain all
   container histories and pre-images required by that interval. Ordinary
   historical filtered reads do not require retained IndexTrie nodes or Roots
   entries. Existing trie/root retention continues for commitment infrastructure
   and future proofs; do not use its row presence as the availability test for
   historical values. Separate archival read classes and reconstruction from
   cells remain outside scope.

### Coordinated history cleanup

1. Add a batch operation on `HistoryTables` in the `history` crate. Starting
   at the first changeset key, read its big-endian commit prefix and opaque item
   key. Stop at the first commit greater than cutoff F or the batch limit.
   Collect the selected keys with a borrowed cursor, skipping the pre-image
   payloads, then release the cursor before mutating the transaction.
2. Keep the changeset keys in cursor order and sort references to them by full
   item key. Process the groups in ascending item-key order. Load and decode
   each affected `CommitSet` once, check membership and remove the selected commits.
   Write the resulting bitmap once, or delete its history row if empty. Delete
   the selected changeset rows in their original commit and key order in the same
   writer. A batch can stop halfway through a commit or an item’s history. On the next publication the first
   remaining changeset is the restart point, so no persisted sweep cursor is needed.
3. Add a history sweep to `pruning/src/history.rs` and expose it through
   `Pruner`. It uses the existing `cutoff(new_head)` and passes both descriptors
   (`cells::tables::HISTORY` and `index::tables::HISTORY`) to the shared
   operation. Call it from `branch/src/commit.rs::stage` after replaying the
   sealed writes, alongside trie/Roots cleanup, before advancing head. The
   normal and immutable-data publication paths both use this transaction.
4. Keep live `Index` container rows outside stale-row GC: they are overwritten
   or removed only by normal index mutation, and have no version commit in
   their keys. Their old payloads are pruned from `IndexChangeSet` with matching
   `IndexHistory` updates. Only CellTrie and IndexTrie remain in PR 108's stale
   registry. Continue their superseding-commit cleanup independently: trie nodes
   needed by retained roots must remain under that existing policy, but they
   are not a dependency of ordinary historical queries. Preserve physical
   Roots entries at F and later; do not apply the changeset `<= F` predicate
   blindly to Roots, whose boundary is `< F`.
5. Each table pair reports the highest commit it actually
   removed. Persist the maximum of those reports and the previous floor in
   the same transaction. An empty sweep leaves the floor alone. Removing even
   one pre-image at commit C can make C-1 incomplete, but C itself is safe.
   The floor stays private to `pruning`.
6. Size each batch by eligible changeset rows. One row is one cell change or
   one index-container change at one commit. Apply the same thresholds independently
   to `CellChangeSet` and `IndexChangeSet`. Start a batch when the minimum row
   count is reached or the oldest eligible row has waited the maximum number
   of commits. Take the oldest rows up to the maximum row count for that table
   per publication. Initially reuse the trie GC constants: 10,000 eligible rows
   (`MIN_BATCH_ROWS`), at most 40,000 rows per table (`MAX_BATCH_ROWS`), and
   50 commits since the oldest row became eligible (`MAX_WAIT_COMMITS`).
   Defer a byte limit until measurements justify one.
7. Abort publication on an invalid commit prefix or bitmap, a selected
   changeset missing its bitmap membership, or a failed storage operation.
   Preserve the existing public `StoreFull` classification when propagating
   storage errors. The sweep checks the rows it touches. Detecting a missing
   changeset for an arbitrary untouched bitmap would require a separate audit.
8. Preserve the current limitation that trie rows superseded while stale-row
   registration was disabled are not automatically discovered later. Enabling
   pruning can clean commit-keyed histories, but does not imply a complete
   retrospective trie sweep. Such discovery is separate GC work.
9. Verify snapshot isolation protects in-flight MDBX and MemoryStore readers
   during deletion. This covers transactional tables only. Immutable-file GC
   has a separate reader-lifetime problem and is not enabled by these tests.

For example, at head 12 with a window of 4, F is 8. A cell created at 3,
updated at 8 and deleted at 10 has commit set `{3, 8, 10}`. If the batch
handles both due rows, the bitmap becomes `{10}`. Reading the cell at 8 or 9
still returns the value stored before deletion at 10. Reading at 10 returns
absence. If the batch only handles commit 3, commit 8 and its pre-image stay
paired until a later sweep.

### Tests and exit criteria

- Test head, future commits, genesis, both ends of the local window, and W=0
  with M=0. Reject W<M on creation and reopen. At H=1,000 and M=64, nodes with
  W=64 and W=256 must both serve commit 936. Only the second serves commit 900
  when it has retained that history. Verify disabled pruning and a head younger
  than M. Reject a genesis-initialized store whose floor breaks the common guarantee.
- Reads and cleanup derive their cutoff from the same pruning window. Different
  configurations expose their corresponding supported intervals.
- With pruning disabled from genesis, every committed target remains eligible;
  with pruning disabled after cleanup, the persisted floor still applies.
- Turning pruning off or widening local retention does not claim to recover
  removed history.
- A store with missing coverage is rejected before `ValueSource::Live` fallback can give
  a plausible but incorrect result.
- Reopen validates persisted coverage and allows changing the pruning window
  without changing genesis identity.
- Keep a read transaction open while another commit advances head; its context
  and all data reads remain tied to its original snapshot.
- At F, retain a pre-image recorded at F+1 even when its value was last written
  far before F. Remove changesets at F without changing the result at F.
- Resolve unchanged-old, updated, deleted and recreated items before and after
  each partial sweep; every retained result is identical.
- A live container written long before F remains readable without any recent
  history event. A container deleted at F+1 still resolves at F from its
  pre-image, while a deletion at F may have its pre-image pruned.
- Containers of one term with different modification/deletion timelines retain
  precisely their needed events; removing one container's history never removes
  another's. Cleanup never deletes live `Index` rows.
- In an isolated read-only fixture, remove historical IndexTrie rows/Roots
  while retaining the flat data and history, then verify historical postings and
  term scans. Extend this check to filtered queries in iteration 8. This is a dependency test, not a
  change to production trie-retention policy or permission to remove live
  commitment metadata needed for future writes.
- Interrupted/aborted cleanup changes neither paired tables nor coverage.
- Use small thresholds to test a backlog below the minimum, a batch triggered
  by age, and a split at the maximum within one commit. Cover a hot item spanning
  batches and simultaneous cell/index backlogs. Verify both pairs progress, an
  empty sweep preserves the floor, and retry after abort gives the same state.
- A reader opened before publication/pruning finishes using its old snapshot;
  a fresh reader observes the published head and coverage atomically and applies
  its configured pruning window.
- Roots and changesets use their distinct boundary predicates.
- Window changes, pruning disable/enable and many empty commits remain safe.
- No history cleanup code needs to decode a cell or a container payload.
- Compare historical `get`, cell scans, exact-term postings and term-range scans
  with saved states after each partial sweep. Use public `get` to check rejection
  before live fallback. Iteration 8 owns the equivalent query/count/page tests.
- Re-run iteration 6's accounting cases before and after partial cleanup:
  still-supported reads retain their logical results. Removing old names or
  shortening commit sets may reduce charged work/bytes and change budget stopping
  points; the per-operation prices and flat processing surcharge remain the same.

## Iteration 10 Cross backend validation and release checks

### Reference model

Build one independent test model that retains full logical snapshots after
each committed transition. Generate branch operations, checkpoints, rollback,
discard and publication; compare retained states through cell reads, cell
enumeration, posting lists, term ranges, record gets, query ordering and counts.
Do not implement the reference by calling the same history resolver.

Run the same core histories against MemoryStore and MDBX. Vary pruning windows
and batch sizes; preserve snapshots around concurrent publication and GC.
Use deterministic seeds/reproducible failure traces.

### Recovery and consistency

- Reopen after normal publication, aborted publication and uncertain-outcome
  recovery. Verify tagged cell and canonical container pre-images remain usable.
- Include immutable-data publication in fault-injection coverage to ensure the
  additional MDBX rows do not weaken cross-store outcome resolution.
- Inject missing selected changesets, malformed history bitmaps, invalid
  container-key suffixes and malformed container payloads; assert explicit
  errors and absence of silent fallback. Keep completeness/authentication
  outside these ordinary-read assertions.
- Check genesis, all public window boundaries, large commit numbers and empty
  user commits. Run with both supported hash algorithms.
- Verify unsupported older formats are rejected without mutation. Do not erase
  or migrate user data automatically in tests or opening code.

### Performance evidence

Measure rather than promise constant total cost. The number of table lookups
for one cell or known container resolution is bounded, but loading/decoding its
commit bitmap grows with retained changes. An exact-term lookup additionally
discovers and resolves all candidate containers; it is not one history lookup
per term. Old container bytes are now copied into changesets, so history has
payload write/storage cost that the previous root-locator design did not have.
Record at least:

| Workload | Evidence |
| --- | --- |
| Head cell/term lookup | No added history reads or history-bitmap decoding; retain PR 108's sequential container scan. |
| Cold and hot historical point reads | Per-cell/per-container lookup counts, encoded bitmap bytes, processing allocations and successor work; exact-term candidate counts separately. Compare actual costs with iteration 6's flat processing surcharge plus encoded-byte charge. |
| Many changed cells or containers in one commit | Sealing time, buffered bytes, copied pre-image bytes and publication time; compare one versus many changed containers of one term. |
| One repeatedly modified container | Commit-set growth, canonical payload size, changeset write amplification and pruning rewrite cost across sparse/dense/run encodings. |
| Many names/terms absent at T | Candidate count, lazy iteration behavior and logical accounting versus physical work. |
| Historical bitmap reads | Merge live/history keys, resolve old container bytes and group by term; no trie reads and no copying unchanged containers or whole posting lists into changesets. |
| Bounded pruning | Rows/bytes processed per batch, impact on commit latency and retained-read correctness. |

Use results to decide whether further history bitmap sharding or a better
discovery index deserves a later optimization. Do not add those structures
speculatively. Iteration 6 supplies upfront charging for performed operations;
a constant processing surcharge does not assert constant decode time or equal
total bills across retention settings.

### Repository verification

During each iteration run focused tests for touched crates and the relevant
integration targets. For the completed feature run the repository's CI tasks:

```text
just check_code
just build
just test_doc
just nextest
```

Update examples, docs and facade tests that currently assert all non-head
targets are unavailable. Preserve tests that assert future and genuinely
unsupported targets fail. Refresh fixture roots only when the intentional
genesis/format change explains them. Compare history-enabled commitments with
PR 108's flat-index baseline, not the earlier bitmap-trie roots; adding
uncommitted history rows alone must not change live commitment hashes.

## Completion criteria

- One new history crate contains the shared storage mechanics, with no domain
  dependency cycle and no duplicated historical record/query engine.
- Every published net cell and container change has an atomic, valid pre-image and
  corresponding commit-set entry.
- Historical gets, scans, filters, counts and sorts return the saved logical
  state at T, including objects that no longer exist at head.
- Logical records remain the responsibility of `record`; `cells` only returns
  cell-level results for an ID.
- Supported target validation precedes live fallback. Missing coverage,
  corruption and logical absence cannot be confused.
- Pruning preserves all data needed inside the supported window and cannot
  invalidate an already-open transactional snapshot.
- Internal read context keeps data target T separate from snapshot head H and
  pricing context; receipts preserve `priced_at` without adding `evaluated_at`
  in iterations 6 or 7. Historical record-read accounting uses upfront charge
  checkpoints and common unit prices; extra locally retained history may increase
  scan counts, encoded bytes and the final charge.
- Historical query and count use the query meter completed before iteration 8.
  Their integration tests cover receipts and budget exhaustion.
- Cross-backend tests, reference-model tests and repository checks pass.

## Proposed ordered u64 lists for History

Proposed 2026-12-07. Give storage transactions a table kind that maps a binary
item key to a sorted set of distinct `u64` values. Callers can insert values in
any order and iterate them in ascending numeric order. History
uses those values as modifying commits. MDBX stores each value as a native
duplicate. A backend that stores one value per key can encode the sequence
as a RoaringTreemap. Typing the elements as `u64` gives both representations
the same numeric ordering across the full domain, including 0 and `u64::MAX`.
Arbitrary byte-string elements would require a different portable encoding.

### What the experiment supports

The local full matrix compares three repetitions of the same 1,500-commit
workload. The figures below are medians across repetitions for the mixed phase.
Branch p95 includes mutation, seal and publication. This matters because the
prototype moves some History work from seal to publication.

| Pruning | Roaring ops/s | DupSort ops/s | Roaring branch p95 | DupSort branch p95 |
| --- | ---: | ---: | ---: | ---: |
| Off | 955 | 1,039 | 1,637 ms | 1,588 ms |
| On | 1,007 | 1,036 | 4,992 ms | 4,864 ms |

Read performance varies by probe. With pruning off, the median of each run’s
median hot-record scan rose from 9.4 to 11.4 μs and the rare-record scan fell
from 8.1 to 6.1 μs. The probes used a warmed database. The harness used an
80,000-row minimum and 120,000-row cap. The branch uses 10,000 and 40,000.
These results motivate testing the production interface under both policies.
[Experiment methodology](../history-evaluation/README.md) · [Full report](../history-evaluation/full/report.html)

### Tables and ownership

| Table | Storage kind | Key | Value |
| --- | --- | --- | --- |
| `CellHistory` | `U64ListTable` | Complete encoded cell key | One modifying commit per element |
| `IndexHistory` | `U64ListTable` | Complete encoded term and container ID | One modifying commit per element |
| `CellChangeSet`, `IndexChangeSet` | Existing scalar `Table` | `commit_be ‖ item` | Pre-image bytes, including empty for prior absence |

`storage` owns the descriptor, ordering, cursor contract, checked mutations,
and a reusable Roaring implementation for scalar backends. `storage-mdbx`
owns native flags, duplicate cursors, and error translation. `history` owns
the commit write-order check, the strict successor rule, and pairing a list edit
with its changeset. `cells` and `index` own item-key codecs, pre-images, and
the live/history merge. In particular, the live index posting bitmap has a
different purpose and keeps its existing codec. `pruning` owns the window,
batch triggers and physical floor.

### Storage contract

Introduce a typed `U64ListTable` alongside the existing scalar `Table`.
Validate the kind when opening an existing table. Opening a scalar descriptor
against a list with the same physical name, or vice versa, returns a storage
schema error. Support empty/missing tables under the existing snapshot rules.
The following signatures sketch additions to the existing traits.

```rust
// ReadTransaction
type ListCursor<'tx>: U64ListCursor where Self: 'tx;
fn list_cursor(&self, table: U64ListTable) -> Result<Self::ListCursor<'_>>;

// U64ListCursor
fn seek_key_exact(&mut self, key: &[u8]) -> Result<bool>;
fn seek_key_ge(&mut self, start: &[u8]) -> Result<Option<Vec<u8>>>;
fn next_key(&mut self) -> Result<Option<Vec<u8>>>;
// These three methods operate on the currently selected key.
fn seek_value(&mut self, from: Bound<u64>) -> Result<Option<u64>>;
fn next_value(&mut self) -> Result<Option<u64>>;
fn last_value(&mut self) -> Result<Option<u64>>;

// WriteTransaction
fn insert_list_value(&mut self, table: U64ListTable, key: &[u8], value: u64)
    -> Result<bool>;
fn remove_list_values(&mut self, table: U64ListTable, key: &[u8], values: &[u64])
    -> Result<()>;
```

- Key seeks select and return the first matching item according to the ordinary
  bytewise key order. Exact seek returns a presence flag. `next_key` visits each
  nonempty key once. A new cursor requires a key seek before value operations.
  An unsuccessful key seek clears the selection. Key exhaustion stays exhausted
  until repositioned.
- Value seeks and iteration stay inside the selected key. `Unbounded` returns
  the first value, `Included(n)` returns the first value ≥ n, and
  `Excluded(n)` returns the first value > n. A successful seek returns the
  selected value immediately. `next_value` then yields its successor.
  `last_value` positions at and returns the maximum value for the selected key.
  A value miss or exhaustion gives `None` and preserves the selected key for
  another seek or `next_key`. Seeking strictly after `u64::MAX` yields `None`.
- Insert returns `true` when it adds the pair and `false` when the same
  key/value pair already exists. Inserting 40, 10, 20, and 20 for one key
  returns true, true, true, and false. Scanning that key then yields 10, 20, 40.
- Removal accepts an increasing, duplicate-free slice of exact values for one
  item. An empty slice is a no-op. A missing requested value identifies the
  failed member. Removing the last value removes the logical key. The caller
  aborts the enclosing writer after any failed mutation, as with paired history
  writes today. Validate sorted input and membership according to the same
  contract on both backends.

For example, an unmetered point reader can use the same cursor as a caller that
wants to continue scanning commits. Here `None` selects the live value.

```rust
let mut cursor = tx.list_cursor(tables.history)?;
let successor = if cursor.seek_key_exact(item)? {
    cursor.seek_value(Bound::Excluded(target))?
} else {
    None
};
```

After a successful value seek, repeated `next_value()?` calls give the
remaining values of this item in ascending order. For a range such as
`20..=40` on key A, select A with `seek_key_exact`, call
`seek_value(Bound::Included(20))`, and consume values through 40, stopping
on the first larger value or exhaustion. A value belonging to key B is never
returned by that scan. A record scan starts with
`seek_key_ge(record_prefix)` and moves among items with `next_key()`.

### Backend implementations

**MDBX.** Create the two named databases with `DUP_SORT | DUP_FIXED`. Each
duplicate is exactly eight big-endian bytes under the default byte comparator.
Use the transaction’s native catalogue and verify the stored flags in its own
snapshot, including when the environment already caches a handle. For outer
scans use `set_range` and `next_nodup`. For a positioned item use
`get_both_range` and `next_dup`. An exclusive seek can use the checked numeric
successor as the inclusive lower bound. Preserve the outer item position across
an unsuccessful inner seek, for example with separate native cursors. Validate
element width when decoding. Implement insertion using `NO_DUP_DATA` and map
an already-present pair to `Ok(false)`. Map `last_value` to an exact-key
last-duplicate lookup. Remove
exact pairs with the data argument supplied, reusing a cursor for a group where
supported. Map capacity errors through the existing `StorageError::Full` path.
[Pinned MDBX cursor API](https://docs.rs/libmdbx/0.6.6/libmdbx/struct.Cursor.html)

**Portable backend.** Move the checked Roaring codec and its tests from
`history` into the storage implementation. For MemoryStore, use that adapter
as the second real implementation. A future RocksDB backend can use the same
codec over its transactional keyspace. Keep the logical table kind in the
catalogue or a private namespace. Load/decode at most once per positioned item
when scanning its values. Remove a group with one read/decode and one rewrite
or deletion, even when the group contains many commits. Preserve validation of
malformed, trailing, or empty persisted bitmaps. Writes and snapshots must span
list, scalar, and metadata operations atomically on every backend.

### Engine paths

1. **Seal and publish.** Today `branch::Buffered` stages one optional scalar
   value per table/key and `SealedCommit` replays that map. Extend it with
   typed per-key list edits. Serve list reads from the origin plus staged edits,
   including newly created keys, out-of-order insertions, removed members, and
   last-member deletion. In `HistoryTables::record`, select the item and read
   its maximum via `last_value` in the same transactional view as the insert.
   If the incoming commit is at or below that maximum, return the existing
   `NonIncreasingCommit` error. Other consumers can insert any new value.
   Freeze logical edits alongside scalar changeset
   inserts. Replay once after checking the branch origin, in the writer shared
   with live rows, pruning and head advancement. Preserve insert-only protection
   for duplicate pre-images, retry after abort, and immutable-data publication.
   A hot item stages its commit number rather than a re-encoded bitmap.
2. **Point reads.** Exact-seek the item. A missing key selects live. For a
   present key, `seek_value(Excluded(target))` returns the first later commit
   or selects live on exhaustion. For `[10, 20, 40]` at target 20, use the
   pre-image at 40. A missing selected changeset is an error. A present empty
   changeset represents historical absence. Replace production `read_commits`
   calls with cursor operations. Tests that compare full lists can iterate them.
3. **Cell and index scans.** Replace the scalar history cursor with a distinct
   list-key cursor. Keep the pending history key and seek its successor only
   while that key is selected. Merge with the existing live cursor in item-key
   order, honoring prefix/range bounds and consuming equal keys together.
   Preserve history-only names, absent index candidates at term boundaries and
   terminal callback failures. A history key with 10,000 commits takes one
   outer key step, one successor seek when resolved, and at most one pre-image
   lookup. Historical scans never collect all duplicate values.
4. **Pruning.** Scan eligible changesets in the original commit order. Sort
   references by `(item, commit)` so each group satisfies the checked bulk
   removal contract. Pass exactly the commits selected for that item to
   `remove_list_values`. Delete changesets in their original order. Keep the
   highest actually removed commit and `history_floor` in the same transaction.
   Splitting a batch halfway through a commit remains safe. This representation
   changes the History updates. The eligibility scan still repeats below the
   minimum batch size.

### Metering and opening decisions for review

**Metering proposal.** Today the surcharge is one `read.commit_set` plus
`read.byte × encoded_bitmap_length`. MDBX has no such bitmap. Charge one flat
`read.commit_set` before seeking within a present list, including a seek that
finds no successor. A missing list pays its key lookup only. Charge distinct-key
cursor steps before advancing, including the terminal probe. Check item bounds
before authorizing a successor seek. Keep live/pre-image lookup charges and
returned logical byte charges. The portable adapter may hold the encoded row
while positioning but must authorize before bitmap decoding or processing.
In code, give `ReadOperation` an explicit list-key lookup and successor seek so
`record::read_metering` can distinguish binding reads from history discovery
without casting a list descriptor to a scalar table. Exercise the cost boundary
where the existing scan precharges a pending bitmap and the new scan defers its
seek until that candidate is selected.
Charge counts then agree for the same retained logical data across backends.
Different retained key sets can still produce different scan counts. Flat
pricing leaves large portable bitmap decodes more expensive to serve. Measure
that case when choosing the weight. This changes the agreed encoded-byte price
and can change budget stopping points. Approve the pricing rule and version
the metering behavior before releasing the new read path. Pruning stays unmetered.

**Physical compatibility proposal.** The branch still uses storage format 2.
Under the existing unreleased-format assumption, keep 2 and recreate disposable
development databases. Add a backend-local History layout identifier written
at genesis and checked on reopen before using any History table, even when both
are empty. Include the two table-kind checks for databases that already contain
rows. Keep this physical identifier out of genesis identity, trie roots, and
the Roaring identifier used by live postings. An older format-2 executable can
ignore a new marker. If deployments require mixed-version access or existing
format-2 data must survive, select an incompatible format bump before rollout
and define an explicit offline rebuild/migration. A conversion must validate
both table pairs, preserve the floor, and switch readers only after verification.

### Implementation sequence

For independently buildable PRs, introduce the list methods as companion
storage traits in PR 1. Implement them for MDBX and the seal buffer in PRs 2
and 3. At cutover, require them on the read/write transaction interfaces shown
above and forward them in test wrappers, including fault injection. This lets
scalar-only call sites compile throughout the transition.

| PR | Deliverable | Review and acceptance |
| --- | --- | --- |
| 1. Storage contract and portable implementation | Add typed list tables, cursors, write operations, errors and Roaring-backed MemoryStore support. Keep the scalar History path buildable during the transition by reusing the existing codec through a temporary re-export. | Backend-neutral conformance tests cover out-of-order and duplicate insertions, interleaved keys, per-key range scans with overlapping values, bounds, 0/MAX, missing removal, last-value deletion, old readers and abort. Include a model using ordered sets. |
| 2. Native MDBX | Implement the same transactions with fixed-width duplicates and distinct-key scans. | Run the same suite. Inspect raw flags and eight-byte duplicates, test wrong-kind access, reopen, and a reader predating table creation. |
| 3. Branch buffering | Stage and replay logical list edits over the origin snapshot. | Exercise read-your-writes, combining scalar and list edits, conflict/discard, retry and failure after a partial replay. |
| 4. Switch History end to end | Convert both descriptors, publication, point reads, both scan implementations and pruning together. Apply the approved format and metering decisions in this cutover. | Compare roots, reads, errors, receipts, exact budgets and pruning floors across both stores. Exercise repeated/decreasing historical commits, partial groups, empty snapshots, immutable publication and corrupt pairs. Update affected specs and fixtures. |
| 5. Production-path evaluation | Run the existing matrix through the new storage traits and sealed writes. | Compare seal, publish and whole-branch tails, throughput, on-disk pages, point/record/term/range reads, and partial pruning. Include hot and sparse lists, first-open and warm runs, both retention modes, and production batch sizes. Verify every root and historical-result digest. |

## Deferred work

Independent valid-time semantics; historical proofs and proof construction;
separate archival APIs; rewind; importing snapshots with
partial coverage; old-format baseline migration; cursor leases; immutable
shard deletion and starting-mark retention; retrospective stale-trie discovery;
history bitmap sharding. The separate query-metering work gates iteration 8.

These exclusions do not permit partial answers inside the supported history
window. Historical filtered queries resolve container pre-images directly from
history and live Index rows, without requiring historical trie nodes or
substituting an unimplemented reconstruction from primary cells. Their ordinary
flat-read contract does not add authentication or completeness proofs.
