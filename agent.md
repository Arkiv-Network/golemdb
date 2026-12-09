# GolemDB technical context

GolemDB is an embedded Rust database with typed record cells, reversible write
branches, an ordered attribute index, and deterministic Merkle commitments.
The storage schema and canonical encodings are part of the commitment format.
Application protocols, fee collection, and transport serialization belong to hosts
and adapters.

## Core architecture

### Crate boundaries

| Crate | Responsibility |
| --- | --- |
| `api` | Public `Api` trait, `Database` handle, typed CRUD requests, opening, genesis initialization and validation. |
| `metering` | `Budget`, immutable named schedules, checked write pricing, `WriteMeter` and per-weight ledgers; persisted model loading and shared pricing snapshots over `cells`/`storage`. Calculations remain storage-independent. |
| `record` | Record identity, admission, metered CUD planning against the shared persisted provider, final approval and atomic plan application over branch cell views. |
| `branch` | Branch registry, overlays, undo frames, guarded reads and writes, sealing, and atomic publication. |
| `cells` | Cell names, keys, types, canonical values, deployment limits, reserved-record constants, `Cell` storage and its commitment. |
| `immutable-data` | Typed rows and genesis schemas using cell codecs, NippyJar/memory files, physical reads/recovery and transactional log metadata. |
| `index` | Ordered terms, bitmap containers, posting updates, index queries, and the index commitment. |
| `merkle` | Generic compressed hexary Patricia tries, branch codecs, traversal, immutable branch mutation, and hash providers. |
| `storage` | Transactional ordered KV traits, cursors, shared scans, and `MemoryStore`. |
| `storage-mdbx` | `MdbxStore`, native transactions and cursors, durability, and physical capacity settings. |
| `integration-tests` | Contracts spanning crates, backend persistence, and fault injection. |

`Database` delegates to an internal implementation parameterized by `S: Store`
and `H: HashProvider`. Record and branch operations share the same branch manager.
Cells and index use Merkle tries through caller-supplied storage transactions.
Merkle handles leaf references and branches; leaf payloads and hash domains belong
to cells and index. Storage interprets neither cell types nor trie nodes.

### Records and cells

- `RecordKey` is a caller-supplied 32-byte public identity. Internal record IDs are
  `u64`; user allocation starts at 64. IDs below 64 belong to the engine.
- A record's non-indexed `#key` cell contains its public key. The `#recordKeys`
  record maps raw 32-byte keys to internal IDs through non-indexed `u64` cells.
- Create stages the user cells, identity, binding, and allocator increment as one
  atomic branch operation. Delete removes every live cell and the binding, without
  reclaiming the ID. Recreating a deleted key allocates a new ID.
- Zero user cells is a valid record. Removing its last user cell preserves its
  identity. An empty patch and removing an absent cell are valid on an existing
  record. Identical changes do not advance its branch's undo-entry count.
- `CellKey` encodes `record_id:u64_be || cell_name`. `CellName` owns the name bytes;
  `CellNameRef` borrows them. Reserved records can use raw binary names.
- User names match `\$?[A-Za-z][A-Za-z0-9_.:-]*` and are case-sensitive. User
  mutations cannot write `#` or `@` names. Record CRUD rejects exact reserved
  record keys; a key's prefix alone does not make it reserved.
- A field is not indexed. An attribute is indexed. Patching a cell may change its
  type and kind. `CellValue` owns the canonical bytes; `CellValueRef` borrows them.
- `CellLimits` separates deployment admission policy from representation validity:
  maximum name, string, and variable-byte lengths come from genesis parameters.

### Reserved records

Reserved public keys are the ASCII names below, padded on the right to 32 bytes
with zeroes. Every listed record has its own `#key` and a binding in `#recordKeys`.

| ID | Record | Contents and role |
| --- | --- | --- |
| 0 | `#params` | `u32` fields `#maxCellNameLen`, `#maxStrLen`, `#maxBytesLen`; `u64` `#shardSpan` and bytes `#immutableDataSegments` only when immutable data is enabled. |
| 1 | `#alloc` | `u64` field `#nextRecordID`, initially 64. |
| 2 | `#roots` | Previous-commit roots, addressed by raw big-endian commit IDs. |
| 3 | `#recordKeys` | Public-key-to-record-ID bindings. |
| 4 | `#rootIndex` | Reserved identity for index-root-related schema. |
| 32 | `@meteringModel` | Model version (u64 BE) → bytes field of activation commit, GolemDB code, host code (three u64 BE). |
| 33 | `@modelWeight` | Model version (u64 BE) ‖ weight name → non-indexed u64, including host values. |

Genesis initializes the catalogue, identities, bindings, limits, and allocator.
Root records start with identity cells only. Metering installs model 1 at commit 0 and the explicit genesis weights. Reserved cells are
fields and do not produce attribute index terms.

### Canonical cell and term encoding

```text
cell_value = type_tag:u8 || payload
type_tag   = (attribute ? 0x80 : 0x00) | type_id
index_term = cell_name || 0x00 || attribute_type_tag || payload [|| 0x00 for str]
```

One storage row contains one complete cell. Fixed-width types require their exact
width. Strings and variable bytes consume the remaining row; no cell payload has
a length prefix. Type ID zero is an absent marker, not a cell type. Overlay
tombstones use `None` rather than a persisted zero-tagged cell.

| Value family | Canonical payload |
| --- | --- |
| Boolean | One byte, `00` or `01`. |
| String | Raw UTF-8, including valid embedded NUL characters. |
| Fixed bytes | Exact-width bytes; supported sizes include 4, 8, 16, 20, and 32. |
| Unsigned integer | Fixed-width big-endian bytes, widths 32 through 256 bits. |
| Signed integer, decimal, date, timestamp | Big-endian signed representation with the first byte XOR `0x80`. |
| Float | Sortable IEEE encoding: complement negative input bits, otherwise flip the sign bit. NaNs are rejected; construction normalizes negative zero to positive zero. |
| Variable bytes | Raw bytes; field kind only. |

Stored cells and index terms share the same ordered payload. Parsing stored bytes
is strict, including rejecting noncanonical float zero. `CellValue::from_*`
constructors accept natural values and perform encoding; they create fields.
Decimal constructors accept unscaled integers. Scales in `Width::decimal_scale`
are 4, 6, 18, and 18 for 32-, 64-, 128-, and 256-bit decimals. Dates use days and
timestamps microseconds since the Unix epoch.

`IndexTerm::from_cell` copies the already-encoded attribute payload without another
order transform; fields produce no term. `IndexTerm::new` instead accepts native
value bytes and applies the transform. Unsupported attribute types are errors.
Ordered comparisons and scans are meaningful within a single name/type prefix.

### Physical storage

| Table | Key | Value |
| --- | --- | --- |
| `Superblock` | Metadata name | Format identifiers, genesis identity, or head. |
| `Cell` | Encoded `CellKey` | Tagged canonical cell value. |
| `CellTrie` | Commit and route | Compact branch bytes for 40-byte paths. |
| `Index` | Term followed by the container's six-byte `hi48` | Canonical portable Roaring bytes. |
| `IndexTrie` | Commit and route | Compact branch bytes for 38-byte paths. |

`Superblock/head` is `commit_id:u64_be || state_root:[u8;32] || index_root:[u8;32]`.
Other metadata keys are `format` (`u32_be`, value 1), `hash_fn` (`u16_be`, 1 for
Keccak-256 or 2 for BLAKE3), `roaring` (`u16_be`, format ID 1), and `genesis_id`
(32 bytes).

The `Store` contract supplies snapshot readers and one serialized writer. All
tables publish atomically. Writers read their own changes; dropping an uncommitted
writer aborts. Independent reader snapshots and cursors remain valid across writes
and commits. Nested writers on the same store are not supported.

Tables are created transactionally by their first `put` or `insert`. An absent
table reads as empty; reads and deletes do not create it. Table names are nonempty
and NUL-free. Keys use unsigned lexicographic byte ordering. `put` replaces;
`insert` preserves an existing row and returns `AlreadyExists`.

A cursor starts at a supplied key. Its first `next` returns the smallest key at
least that key; its first `prev` returns the largest key at most that key.
Subsequent movement is strict. Reversing after reaching an end returns the boundary
row. Shared bounded and prefix scans are lazy and end after their first error.

`MemoryStore` retains committed snapshots through shared state and copies state
for a writer. `MdbxStore` uses native named tables, snapshot-aware catalogue checks,
lazy cursors, durable synchronization, and copy-on-write pages. Clone an open MDBX
handle to share its environment; close all handles before independently reopening
the same path. Defaults are 128 table handles, a 1 GiB map ceiling, and 16 MiB growth.
Physical limits come from the backend. Map exhaustion maps to `StorageError::Full`
and `ApiError::StoreFull`.

### Hashing and Merkle commitments

`Hash` is 32 bytes. Genesis selects Keccak-256 (not SHA3-256) or standard unkeyed
BLAKE3. The API chooses a concrete provider once; inner hash calls use static
dispatch. The same provider supplies routing, leaf, and branch hashes.
`hash_parts` concatenates its arguments without implicit framing.

```text
cell_path        = record_id_be || H(encoded_cell_key)
cell_leaf        = H(00 || cell_path || tagged_cell_value)
cell_branch      = H(01 || branch_payload)
container_path   = H(encoded_index_term) || hi48_be
container_leaf   = H(04 || container_path || canonical_roaring)
index_branch     = H(03 || branch_payload)
```

Domains are single bytes written above in hexadecimal. Tries are compressed
16-way Patricia trees, visiting each byte's high nibble first. Cell paths are
40 bytes and lead with the record ID, so a record's cells share one subtree;
index paths are 38 bytes. The generic trie supports 1–127-byte paths.

```text
branch_payload = prefix_len:u8
              || packed_relative_prefix[ceil(prefix_len / 2)]
              || state_mask:u16_be
              || tree_mask:u16_be
              || child_hashes[popcount(state_mask)][32]

stored_branch = branch_payload
             || full_leaf_paths[popcount(state_mask & ~tree_mask)][path_width]
```

Masks identify child slots; `tree_mask` is a subset of `state_mask`. Hashes and leaf
paths appear in ascending occupied slot order. Prefix length counts nibbles; odd
prefixes have zero low-nibble padding. Canonical branches have at least two children
and leave room for a child-selection nibble. Unary branches collapse.

Stored full leaf paths are routing metadata and are excluded from the branch
hash. Leaf hashes bind their complete paths. Validation checks canonical bytes,
hashes, depths, and routes on visited nodes; authenticating leaf payloads belongs
to the owning layer.

Empty roots are `H(empty bytes)`, singleton roots are their leaf hashes, and larger
roots are branch hashes. `RootRef` preserves this distinction and singleton paths.
A missing branch row does not establish a singleton. Cell and index singleton
reopening verifies the sole matching flat row. Corrupt or missing referenced data
is an error, not absence, in trie walks, root validation and checked writes.
Reads trust the flat tables, so a missing row reads as absent until a checked
write or a full check reaches it.

Branch rows are immutable. Hash-key reuse requires equality of the
complete stored bytes, including stored-only paths. Mutations rewrite affected
branches and retain old rows. Reading an old root requires its retained metadata
and payloads; supplying an old root with unrelated current flat state is invalid.

### Attribute index and bitmap containers

The flat `Index` table holds one live row per container, keyed by the term and
the container's `hi48`, so a term's containers are adjacent and terms are in
value order. A variable-width value in a term ends with `0x00`; attribute
strings cannot contain `0x00`. `IndexTrie` commits to every container at
the path `H(term) || hi48`; its leaves are recomputed from the `Index` rows.

```text
record_id:u64 = hi48:48 bits || offset:16 bits
index_key     = term || hi48:6-byte big-endian
index_value   = portable_roaring
```

A container holds offsets in `0..=65535`. `Bitmap` assembles containers in `hi48`
order into a `RoaringTreemap` for query set operations, rejecting duplicate or
out-of-order containers and omitting empty ones.

Canonical serialization strips run compression, then optimizes, then serializes.
For cardinality `N`, the base form is an array when `N <= 4096`, otherwise an
8192-byte bitmap. A run form is selected only when `2 + 4 * run_count` is strictly
smaller than the base payload cost. Ties retain the base form. Roaring's internal
portable fields are little-endian; `hi48` is big-endian.

`roaring = "=0.11.5"` is pinned because its representation and serialization rules
affect root hashes. Persisted decoding checks bounds, full consumption, nonempty
contents, and byte equality with canonical re-encoding. Empty working containers
remove their rows and leaves; a term with no containers is absent.

`Index::apply` coalesces posting changes by term, container, and offset; the last
input change to a term/record pair wins. Each affected container is loaded and
finalized once, its row is rewritten in place, and the trie is updated once. No-op
changes produce no writes. The result contains the new root and the changed terms,
with whether each had postings before and after. Queries materialize bitmaps or
scan ordered terms by bounds/prefix, reading each term's postings in one pass. Index operations use the caller's transaction and never commit it.

### Branch lifecycle and atomic publication

`BranchId` is a volatile handle scoped to its issuing manager and clones.
`CommitId` is a distinct numeric type; commit zero is genesis. Branches start at
head, and each guarded operation checks that the origin still matches head using
the same snapshot as its reads. Operations serialize per branch.

The overlay contains cell puts and tombstones over committed state. Each write
callback is atomic: errors restore its prior overlay, undo entries, and frames.
Unwinding callback panics restore branch state before propagating. Checkpoints
delimit undo frames; rollback undoes the latest frame. `BranchInfo::version` counts
undo entries and can decrease on rollback; it is not an OCC revision token.

Seal computes a net cell diff and derives index posting changes from actual old
and new attribute values. It applies both to buffered storage, computes the roots,
and freezes live cell state without opening a durable writer. Repeated seal reuses
the result after checking head. Sealed branches allow reads but reject cell writes,
checkpoints, and rollback; independent immutable batches remain editable.

Sealing commit `n + 1` also adds `#roots[n] = state_root(n) || index_root(n)` as a
non-indexed bytes cell. Its name is `n:u64_be`. This avoids committing a root to
itself. The seal-added cell becomes visible through record reads after publication.

Commit seals if necessary, opens one storage writer, rechecks head, replays the
buffered rows, and updates head atomically. Success consumes the branch. A live
stale branch's commit returns `Conflict` and consumes its handle; unknown or
invalidated handles return `HandleInvalid`. A storage publication failure preserves
the sealed branch for retry or discard while leaving committed state unchanged.

Low-level cell/index/trie mutations may stage partial work before returning an
error; their enclosing transaction must be aborted. Record mutations use the
branch journal for operation-level rollback. Direct cell writes are trusted engine
operations and can bypass record invariants.

### Public API and opening

One synchronous, dyn-compatible `Api` trait covers CRUD, branch lifecycle, and
typed immutable-data operations. Consumers can use `&dyn Api` or
`Arc<dyn Api + Send + Sync>`. `Database` clones share the engine and branch registry.
Results own their data and expose no storage transactions or cell writers.

| Call | Request | Result |
| --- | --- | --- |
| `create(branch, operation)` | `RecordOp<op::Create>` | `Metered<RecordKey>` |
| `get(target, operation)` | `RecordOp<op::Get>` | `Metered<Record>` |
| `patch(branch, operation)` | `RecordOp<op::Patch>` | `Metered<()>` |
| `delete(branch, operation)` | `RecordOp<op::Delete>` | `Metered<()>` |
| `query(commit, operation)` | `QueryOp` | `Metered<QueryPage>` |
| `count(commit, operation)` | `CountOp` | `Metered<u64>` |

Record constructors require a key and explicit `Budget`: `RecordOp::create(key, budget)`,
`get(key, budget)`, `patch(key, budget)` and `delete(key, budget)`. Query/count constructors
likewise require a budget. Record builders only collect input, preserving caller order,
duplicates, names and original values. They provide no `validate()` or saved error.
The record-owned `CreateEntry` / `PatchEntry` slices are exposed by `entries()` and
passed with the budget to record execution. Requested kinds remain separate from
original value kinds until admission. The private record `admission` module checks
reserved keys, then each entry's lengths, name grammar, requested kind and duplicate
names before record lookup. Every write uses `WriteMeter` directly with the pricing
context supplied at construction. Meter checkpoints guard admission checks, with
genesis-configured lengths checked before byte traversal; resulting records obey
the configured cell-count caps. There are no
additional request-entry or total-input-byte caps. Input errors retain typed causes.
Patch `.set()` resolves the stored kind during execution and fails with `CellNotFound`
for a missing cell. Reads retain raw projections until target selection, then normalize.
There is no create `.insert()`. Patch also has `.remove()`. Operations implement
`Clone`, `PartialEq`, and `Eq`.

`Budget` is defined in `golemdb-metering` and re-exported by both `golemdb-api` and
`golemdb-query`. API owns `QueryOp` and `CountOp`, as it owns `RecordOp`.
`QueryOp` wraps a query-owned `QueryRequest` and a separate budget; `CountOp`
holds a filter and budget. API unwraps these into query execution arguments.
Query owns the filter and typed operands, sort keys, result pages, admission
and execution. Query projections keep their existing builder normalization.

`Metered<T>` holds a result and a receipt on every outcome. CRUD costs use the
committed pricing snapshot captured at the selected origin/head; query/count budgets
remain unenforced. User effects exclude system cells, failed writes and
no-ops. `priced_at` comes from the same validated branch origin or committed snapshot
as execution; unavailable history uses the captured head. Unknown/stale handles and
sealed writes have no pricing snapshot. `.into_result()` explicitly drops a receipt;
`map` and `map_err` preserve it. Write budget failures map to `OutOfBudget { required }`;
only explicit zero prices make charged work free. Missing prices never default to zero.

The metering core prices `PlanningStep` and `MutationCharge` against an immutable
`Schedule`. `WriteMeter::run_step` checks and records a complete charge before its
action, including failed validation; the record base combines `read.key` and
`write.record.{op}` atomically. Prospective mutations are separate until `finish`.
Missing weights and checked cost/count overflow stop the meter, even with Unlimited.
`INITIAL_DEPTHS` supplies temporary cell/index depth 6; fixtures may supply others.
Population counters/depth selection remain deferred; weights persist at genesis.
`Outcome.accounting` carries cost and `Ledger` through API conversion. Receipts
always have a ledger keyed by `WeightName`, re-exported by API; failed effects stay
zero while charged work survives. Database writes use the same `Arc<PricingProvider>`
as API inspection. Record captures a snapshot inside the branch guard before admission,
with no extra head read or model scan. Missing-weight failures log the weight name.
`get` uses `ReadStep`/`ReadMeter`; query and count remain unmetered.
Projected values are inspected through borrowed storage/cell callbacks before copying.
Full user scans are prepaid from #meta; reserved scans charge per traversal attempt,
including terminal probes and tombstones. Target selection remains before admission.
Read `evaluated_at` changes are deferred.

CUD executes one read-only `WritePlan` followed by approval and application under
the same branch guard. `Records::new(branches, WritePricing)` requires immutable
configuration containing the shared provider, depths and validated genesis limits.
Admission and planning use the metering crate's `WriteMeter` directly, with no
record-side meter adapter or unpriced path. Patch/delete read #meta
and then #key before user cells. Every indexed leave/join reads its term at the
committed origin, without loading postings. The term-creation surcharge uses that
origin even after earlier joins in the branch. Application has no storage reads.

`RecordScan` skips tombstones using a live-overlay-key set and coalesced intervals
of hidden origin rows. It is read-only. Branch `locate_cell` returns an opaque
`CellLocation` describing a key's committed position; it neither plans nor applies
a mutation. Record obtains it within the cell-read checkpoint and stores it in a
record-owned `PlannedDelete`. After budget approval, branch `delete_at` applies the
tombstone and maintains the scan indexes without storage reads. The undo journal
restores this auxiliary state. Each scan step reads at most two origin rows and
one overlay value, and location discovery at most two further rows; calibration
must cover this bounded bookkeeping. Raw user-cell tombstones are rejected by this
interface; the existing general `CellScan` is unchanged. Delete scans #meta's user-cell count,
then performs one bounded end probe covered by its record base.

Get reads all cells, including `#key`, unless `.only(names)` selects a projection.
Names may be text or raw bytes; selections are deduplicated and sorted. Missing
cells are omitted. An empty selection still verifies record existence and identity.
`ReadTarget::Head` reads one committed snapshot; `Branch(id)` reads working state;
`Commit(id)` requires that ID to match the snapshot's head and rejects other commits.

Branch methods are `head`, `begin`, `branch_info`, `checkpoint`, `rollback`, `seal`,
`commit`, and `discard`. `SealInfo` exposes the candidate commit ID and both roots.
`ApiError` separates domain failures, capacity exhaustion, invalid input, and internal
errors. Builder messages identify the method and cell; typed diagnostic causes remain
available through `Error::source()`.

`Database::open(path, &OpenConfig)` opens MDBX directly. `open_with_options` accepts
`MdbxOptions`; `open_memory(&Genesis)` creates a memory-backed database;
`from_store(store, &OpenConfig)` accepts a supplied store. `OpenConfig` contains
`Genesis`, `OpenMode::{CreateIfMissing, ExistingOnly, CreateNew}`, host code declarations and the optional immutable-data directory.

`Genesis` contains the hash algorithm, cell/record limits, required `PricingConfig`
(`metering` in YAML) and optional immutable-data configuration. `Genesis::new` takes
initial pricing as its fifth argument; `PricingConfig::zero()` is an explicit
development/test choice, never an implicit default. `None`, omitted YAML or `immutable_data: null` disables the feature.
An enabled configuration requires a positive shard span and at least one segment.
YAML loading uses an explicit path and rejects missing required, duplicate or
unknown fields; an omitted immutable column type resolves to bytes. Backend capacity and paths
are separate from genesis identity. The opener checks physical key/value ceilings,
including index keys and a 16 KiB engine-value requirement.

Opening runs detection and initialization/validation under one writer. Pristine
storage has no tables or rows; a pre-existing empty directory is allowed. Tables
without head are corrupt/incomplete state. Creation atomically persists reserved
cells, their state trie, format metadata, genesis identity, and commit-zero head;
the genesis index root is empty. Reopening validates metadata, required cells and
their commitments, allocator, roots, and the previous-commit roots entry without
rewriting genesis. It does not audit every user row or index descendant.

Genesis identity hashes a versioned domain, format/hash/Roaring identifiers, and
sorted length-framed genesis key/value pairs. YAML formatting and field order do not
affect it. Changed startup values cause `GenesisMismatch`. `Database::info()` is an
opening snapshot; `Api::head()` returns the live head.

## Extension contracts

These sections describe extension boundaries and design requirements. Exact public
interfaces and persistent encodings require verification against the owning code
and detailed specifications before implementation.

### Metering and record metadata

Metering associates a record operation with a budget, deterministic pricing context,
and a receipt for successful or failed work. Counts distinguish work performed from
effects applied: user cells, index joins/leaves, and cell/index bytes. Failed-call
charges and pricing snapshots belong to the operation's contract, including cases
where writes are rolled back. Budget enforcement and overflow behavior must agree
with receipt accounting.

`#meta` describes record shape through user-cell count, user-cell bytes, indexed-cell
count, and index bytes. Its encoding affects state roots. Updates belong in the same
atomic mutation and undo journal as the cells and bindings they describe. System
cells are separate from user-cell counters. The metering records provide schema
locations for models and weights.

Operation options fit on `RecordOp`; receipt/result wrappers, precise counts, and
metadata encoding require a single consistent contract across API, record, and
branch layers. Detailed formulas and schedule semantics belong in
`docs/golem-db-metering.md`.

`metering::PricingProvider` loads model/weight records directly through `CellReader`
in the same serialized view used by opening. It has no dependency on record/query/branch.
The loader receives the commit number from its caller. Models contain declared GolemDB
and host weights; absent values remain unpriced, while missing/ignored names produce
warning logs. Unsupported active GolemDB/host code versions or
malformed pricing fail opening. New genesis rejects undeclared weight names. Host
capabilities (`OpenConfig::with_host_schemas`) are local and do not alter genesis identity.
`HostMeteringSchema` declares a host code version's weight names; `PricingConfig`
contains selected code versions and actual values for both GolemDB and host weights.
API genesis chooses model 1/commit 0 and uses metering's shared `model_cells` codec.

`Api::metering_model(commit_id)` and `model_weights(commit_id, version)` are unmetered
inspection: absent commit means head; explicit non-head commits are unavailable. Results
carry the resolved commit; absent version means active, unknown versions return NotFound.
Active and pending models share API `MeteringModelMetadata`, converting the numeric
activation commit from metering's metadata into `CommitId`. No diagnostics list is exposed.
Weight maps and models are shared through Arc. Ordinary commits change the call's commit
context but do not reread schedules. Runtime admin writes and activation refresh remain
iteration 8; low-level price changes and any rewind require reopening/reloading. Public
CRUD enforces persisted prices and budgets; query metering remains deferred.

`Api::deletion_cost(commit_id, cells, indexed_cells)` is the D5 deletion bound: what a
successful delete of a user record with those `#meta` counts is charged at the selected
commit's weights and the modeled depths. The call itself is free. Prices are the head commit's: a
`commit_id` other than the head returns `CommitUnavailable`. Overflow or an unpriced weight
returns `OutOfBudget`.
More indexed cells than cells is `InvalidArgument`. `plan::delete_cost` prices it with the
charges `plan::delete` makes; record tests compare the two, ledger included.

### Generated record keys and typed input conversion

Deterministic key generation requires a specified hash domain, derivation inputs,
and allocation relationship. Genesis key policies and seeds affect deployment
identity; caller-assigned versus generated modes require explicit compatibility
rules. Public keys remain distinct from internal record IDs.

Native Rust input conversion belongs in cells. A conversion trait can encode values
such as `50_i32` while API helpers choose attribute or field kind. Explicit
`CellValue` inputs remain useful for encoded values and copying cells. Transport
parsing belongs to CLI, HTTP, and TCP adapters rather than record logic.

### Immutable data

The `immutable-data` crate defines validated named schemas with ordered, typed
columns (default `bytes`), owned `CellValue` rows, `u64` ordinals and optional
32-byte keys. It reuses cell payload codecs directly, normalizes values to fields,
and omits cell tags from storage payloads. Cell size limits do not apply. Projections
reject empty, duplicate or unknown selections and decode in caller order. Read rows
share owned layout metadata: `get::<T>(name)` checks exact logical types,
`value(name)` borrows a cell value, and `iter()` yields named values in projection
order. Unknown and unselected columns are distinct errors. Append rows remain
unnamed ordered values; named access on them returns an error.

Genesis accepts `Option<ImmutableDataConfig>`: `None` disables immutable data;
`Some` requires a positive u64 shard span and nonempty segment declarations.
Segments sort by name for stable zero-based u32 IDs; column order stays significant.
Segment names match `[a-z][a-z0-9_]{0,63}` and are validated without normalization
in schema construction and genesis configuration before file access. Column names
use the cell user-name grammar, independent of deployment cell limits.
The current format supports at most 64 user segments, 1–64 columns each, and a
16,383-byte encoded schema payload. Compression is explicitly none, LZ4 or Zstd.
When enabled, `#params.#shardSpan` and `#params.#immutableDataSegments` commit this
configuration; the opener compares their exact values and verifies their trie
paths on reopen. Both cells are absent when disabled, and enabling/disabling
changes genesis identity.
Formatting, segment order and omitted versus explicit bytes types do not change
identity. Genesis/OpenConfig now own declarations and are Clone, not Copy.

The concrete `ImmutableDataStorage` exposes `in_memory(config, genesis_id)` and
`open(config, genesis_id, directory)`. It provides physical append, ordinal get,
end_ordinal, truncate and sync. Commit numbers supplied to append only route files;
there is no branch state, database head, system segment, shard group or stage_commit.
Memory/NippyJar dispatch is private. NippyJar remains pinned to Reth v2.1.0 commit
`d58c6e3d0723a28f655e89da83c3738e47dcc364`.

`shard_span` counts commits. Segments independently create files on their first
append in each nonempty span; ordinals remain contiguous across those files.
Filenames are `segment-{name}-{start_commit}-{end_commit}.jar`, with unpadded decimal
commit numbers sorted numerically during discovery, an
exclusive end, `.conf`/`.off` companions and no active/closed rename. Custom headers
store format, genesis identity, segment ID, first commit and first ordinal.
NippyJar supplies row count, arity and compression. Active writers are retained
across appends; explicit sync makes their changes durable. Physical reads may
flush a selected writer and inspect older configurations newest-first;
no historical reader/configuration cache is retained.

Caller-owned transaction helpers bind keys, get by key, record commit ranges and
read rows_of(commit). `ImmutableDataKeys` stores forward key-to-ordinal and reverse
ordinal-to-key entries, without commit IDs. `ImmutableDataCommitRanges` maps
`segment:u32 || commit:u64` to `first_ordinal:u64 || end_ordinal:u64`; integer
components are big endian. Only nonempty batches produce range entries. Metadata
is outside the commitment and publishes only when the caller commits its writer.
The caller checks whether a commit exists/is visible; the file layer validates
range bounds within its span, not exact per-commit provenance.

Physical truncate removes files/rows from a supplied global ordinal onward and
reuses those ordinals; it never changes metadata. Physical reads do not enforce
committed visibility. `recover(tx, commit)` restores physical tails to the supplied
durable commit ranges without accessing head or changing metadata. It rejects
missing committed data, trims unpublished tails and removes unpublished files.
Recovery trims/syncs offsets before data, then adjusts the native configuration;
it is repeatable after interruption. NippyJar atomically replaces configuration
after syncing data/offsets, so recovery needs no additional journal.
Directory ownership uses an OS lock, and file validation precedes NippyJar's
self-healing writer. Reads check basic file layout but do not scan interior column
offsets separately; malformed interior offsets may panic inside NippyJar.
See `crates/immutable-data/README.md` for details.

`Branches::new(store, hasher, None)` disables immutable data. Pass
`Some(storage)` to transfer ownership of an opened `ImmutableDataStorage` and
use its configuration for staging. The caller obtains `storage.reader()` before
transferring ownership and uses it only after construction succeeds. Missing or
invalid head metadata is rejected before recovery. The API validates the database
before opening immutable storage.
Append accepts an owned typed row and optional key; truncate
removes only the branch's pending suffix. Both work before/after seal, leave sealed
roots unchanged, and do not affect cell checkpoints, rollback or branch version.
Each batch’s `first_ordinal` is resolved lazily using `metadata::end_ordinal_at` from the
latest published range at/before origin in the same snapshot as the head check.
Key uniqueness covers committed bindings and that branch's own batch; competing
branches may reserve the same key/ordinal. Discard/stale invalidation release rows
and keys. Errors leave staging unchanged. No files or KV metadata are written.

The constructor owns the supplied storage and recovers under a store writer
before use.
Only this manager and its clones may publish head or immutable metadata. A shared
lock covers file mutation, synchronization, KV publication and rollback. Cells,
index, keys, commit ranges and head publish in one transaction after syncing files.
On errors a fresh writer snapshot resolves the outcome: published means success;
a known abort restores files to durable ranges and retains the sealed branch for
retry. Unresolved outcomes, failed recovery and publication panics block further
publication until reopen and recovery. The manager owns an optional locked immutable
writer alongside the store, and `commit.rs` implements the procedure; there is no
separate coordinator layer. Without immutable storage, commits rely on the store's
own writer serialization.
The API owns an independent `ImmutableDataReader` and a shared store handle;
branches own only the immutable writer. The reader's projected `get` and `rows_of`
take one caller-owned published snapshot and the
commit number from that snapshot, enforcing key/range/ordinal visibility without
locking or flushing the writer. Ordinal/key reads route through commit-range
metadata, seeking before shard boundaries to skip older populated shards and
empty spans. Only the selected shard's
configuration is opened by path; committed reads do not list the directory.
NippyJar's cursor uses EOF for its last column, so committed
reads use native offsets/codecs with stored terminal offsets and tolerate extra
unpublished bytes. Only destructive cleanup waits for read mappings. Reader clones
retain directory ownership; close them before reopening files. Future commits are
rejected. Store commits must be durable and outcome snapshots
authoritative. There is no staging-only constructor.
The `Database` facade exposes schema discovery, branch append/staged truncate,
projected get by ordinal/key and projected rows_of(commit), re-exporting the typed
immutable-data rows, schemas, options and native value trait. The API opens immutable
storage once, keeps its reader and transfers storage into the branch manager.
Reads use the API's store handle directly and the head from that same snapshot. Existing empty
commits return no rows; future commits are unavailable. Input errors, duplicate
keys and absent rows map to public domain errors; corrupt payloads remain internal.
`Database::open` defaults immutable files to `<database>/immutable-data`, overridable
through `OpenConfig::with_immutable_data_directory`. `open_memory` uses memory.
`from_store` requires an explicit directory when segments are declared. Paths are
local settings outside genesis identity. `None` disables immutable storage. Close all database clones before reopening the immutable directory.
Retention/pruning, key expiry and digests remain deferred.

### History, proofs, and storage evolution

Historical record/index queries, forks, and rewind require matching historical
flat state and root metadata. Retaining immutable trie branch rows alone does not
reconstruct old cell values or containers, which are live rows overwritten in place. Changesets, reconstruction,
retention, and garbage collection must preserve the roots and leaf data needed by
readers and proofs.

Proofs authenticate leaf preimages and complete paths against domain-separated
roots; stored routing metadata is not a substitute for authenticated payloads.
Proof wire formats and completeness guarantees depend on the owning cell/index
schema and record metadata.

Alternative storage backends use `Store`; backend selection and configuration belong
at opening. A new bitmap format, changed hash algorithm, branching factor, domain,
or canonical encoding changes commitments and requires format compatibility rules.
Zero-copy reads, caching, parallel hashing, and physical-layout changes must preserve
snapshot isolation, canonical bytes, and atomic publication.

### Queries, concurrency checks, and administration

A record query layer combines attribute predicates through ordered term scans and
bitmap set operations, then materializes records with projection, sorting, and
paging. Query and count contracts must define snapshot selection, ordering,
pagination continuity, and metering together. The index crate's scans and bitmap
operations are building blocks; they are not record-query methods on `Api`.

Record versions for optimistic concurrency control require an explicit version
identity and an atomic expected-version check with the mutation. Branch undo-entry
counts do not supply this guarantee. Version creation, updates, deletion/recreation,
rollback, and persistence need consistent semantics.

Administration covers deployment and metering-model management through a separate
contract from ordinary record CRUD. Introspection and administrative changes need
defined visibility and publication rules. Adding required methods to `Api` changes
the contract for every concrete implementation and mock; operation-level additions
can use typed request options where appropriate.

## Source map and verification

- Public usage: `crates/api/README.md`; interface: `crates/api/src/lib.rs`.
- Cell wire format and system catalogue: `crates/cells/src/{lib,types,value,system}.rs`.
- Persistent initialization: `crates/api/src/genesis.rs`; head: `crates/branch/src/head.rs`.
- Trie encoding: `crates/merkle/src/node.rs`; term/container codecs: `crates/index/src/`.
- Domain design references: `docs/golem-db-design.md`, `docs/golem-db-api.md`,
  `docs/golem-db-metering.md`. Exact callable signatures and stored codecs are defined
  by their owning crates; broader design contracts must not be inferred as runtime
  behavior where the interface explicitly rejects an operation.

Rust edition is 2024; `rust-toolchain.toml` selects Rust 1.97 with rustfmt and Clippy.
MDBX's pinned bindings are `libmdbx = 0.6.6` and `mdbx-sys = 13.11.0`; native builds
require a C compiler and libclang. Unit tests live in the file they test, in an inline
`#[cfg(test)] mod tests`; some crates keep older ones under `src/tests`. Cross-component tests
live in `crates/integration-tests`, whole-database benchmarks in `crates/bench`.

```sh
cargo build --workspace --all-targets --all-features
cargo nextest run --workspace --all-features
cargo test --workspace --all-features --doc
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo bench --workspace --all-features --no-run
```

Canonical byte/hash vectors protect the commitment format. Randomized tests compare
incremental state with independent set/map and fresh-trie models. Integration tests
exercise memory/MDBX behavior, snapshots, root reopening, atomic failure, rollback,
and process restart. Storage-work tests check that small edits touch only affected
containers and trie branches.
