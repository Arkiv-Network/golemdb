# Immutable data implementation plan

Implement `golemdb-immutable-data` using NippyJar and expose it through `golemdb-api`.
Iterations 1–6 are complete. Physical storage and caller-owned metadata live in
`immutable-data`; independent staging and publication live in `branch`. The API facade is wired.
No migration support is needed.

## Agreed contract

- Genesis fixes segment names, ordered named columns, column types, compression and a global `shard_span` measured in **commits**, not rows. An omitted column type means `bytes`.
- Segment names match `[a-z][a-z0-9_]{0,63}`. Schema construction and genesis validation reject invalid names without normalization before file access. Column names keep the cell user-name grammar.
- Reuse cell types, payload codecs and named typed row access from iterations 1–2. Store payloads without cell tags or index flags; cell size limits do not apply.
- Ordinals and commit IDs are independent `u64` values. Each segment has contiguous row ordinals; a commit can append zero, one or many rows.
- The physical storage layer knows schemas, files and ordinals. Separate metadata helpers provide key mappings and commit-to-ordinal ranges through caller-owned KV transactions. Neither layer owns branches, branch overlays, database head or publication state. A commit number passed to append is only a file-routing input.
- The eventual branch API stages rows before or after seal. Seal freezes live state only. Immutable batches remain separate from live-state checkpoints/rollback. Branch truncate removes only a staged tail and releases its staged keys/ordinals.
- Keys are optional 32-byte values, unique within a segment's existing bindings and the branch's staged batch. Key expiry and retention/pruning remain deferred.
- Read by ordinal or key with named projection. Preserve caller column order; reject unknown, duplicate or explicitly empty projections. Rows own their values and schema/projection metadata.
- An independent reader exposes committed data using one caller-owned MDBX snapshot and its published commit. The physical writer's read conveniences expose physical rows. `rows_of(commit)` resolves an ordinal range from MDBX metadata. Log digests remain deferred.

## Iteration 3 interface

Keep concrete `ImmutableDataStorage::open(config, genesis_id, directory)` and
`::in_memory(config, genesis_id)` constructors, without a public generic backend.
The following signatures describe the operations, omitting receiver/borrow details:

```rust
schema(segment) -> ImmutableDataSchema
append(segment, commit: u64, row) -> u64
get(segment, ordinal: u64, options) -> ImmutableDataRow
end_ordinal(segment) -> u64
truncate(segment, from_ordinal: u64) -> ()
sync() -> ()

// Independent conveniences using caller-owned KV transactions.
bind_key(write_tx, segment, key, ordinal: u64) -> ()
get_by_key(read_tx, segment, key, options) -> ImmutableDataRow
record_commit_range(write_tx, segment, commit: u64, ordinal_range) -> ()
rows_of(read_tx, segment, commit: u64, options) -> Vec<ImmutableDataRow>
```

Physical append returns the assigned ordinal; it does not bind a key or commit a
transaction. The caller binds optional keys and records each segment batch's
range separately. Physical truncate does not change metadata. Aborting the
caller's transaction discards mappings and ranges for its rolled-back appends.
All operations return typed errors.

## Files and routing

`shard_span` retains its genesis meaning and encoding. For append's supplied commit:

```text
start_commit = commit / shard_span * shard_span
end_commit   = start_commit + shard_span          // exclusive, checked addition
```

Segments rotate independently on their first append in a newer span. Reject
appends targeting a span older than that segment's latest file. Exact commit
succession and branch-origin checks belong to the caller. Empty commits and spans
without segment rows create no files and require no calls.

Use stable names `segment-{name}-{start_commit}-{end_commit}.jar`, with unpadded decimal commit numbers and
`.conf` and `.off` companions. NippyJar replaces the `.jar` extension when locating
these companion files. The end is known at creation;
there is no active/closed rename. Filenames order files by commit span, not ordinal.

NippyJar supports an application-defined serializable header stored in `.conf`.
Our small header contains format, genesis identity, segment ID, first commit and
first ordinal. NippyJar supplies row count, column count and
compression. Validate identity/schema against configuration. Starting a new file
continues the segment's previous ending ordinal:

```text
file ordinal range = [first_ordinal, first_ordinal + physical_row_count)
local row          = ordinal - first_ordinal
```

For reads, check the active/latest file, then list older existing filenames and
inspect their configurations in descending numeric commit order until a range
contains the ordinal. Directory iteration order is not reliable. Load row data
only from the matching file. No system segment, coupled shard groups, global
historical index, or shared historical reader/configuration cache.

## Key mappings

Keep `ImmutableDataKeys` outside the commitment, using IDs derived from genesis
segments sorted by name. Integer components are fixed-width big endian:

| Key | Value |
| --- | --- |
| `0x00 || segment_id:u32 || key:bytes32` | `ordinal:u64` |
| `0x01 || segment_id:u32 || ordinal:u64` | `key:bytes32` |

Remove the commit ID from the forward value. Retain duplicate detection and
forward/reverse consistency checks. Key reads resolve an ordinal and use the
same projected physical reader. Missing keys return `NotFound`; a binding to a
missing physical row is corruption. Caller-owned transactions publish both
mapping directions together; abort on mutation errors. The crate never reads or
writes `Superblock/head`.

## Commit-to-ordinal ranges

Use a separate ordinary MDBX/store table, `ImmutableDataCommitRanges`, outside
the commitment. Integer components are fixed-width big endian:

| Key | Value |
| --- | --- |
| `segment_id:u32 || commit_id:u64` | `first_ordinal:u64 || end_ordinal:u64` |

Record one nonempty half-open range per segment per commit. Empty segment batches
need no entry. The publisher knows the ending ordinal before/after appending
each segment's batch and supplies this range. Insert it in the same transaction
as key bindings and database publication; never publish metadata from file append
itself. Validate range encoding/bounds and reject duplicate entries.

`rows_of` looks up this range and uses an internal projected ordinal-range reader.
No entry means no rows, provided the caller has established that the commit is
valid and visible. Metadata pointing to missing data is corruption. This table
also provides commit/ordinal associations for future pruning, while reverse key
bindings identify keys in an ordinal range. Pruning policy and deletion remain
outside this iteration. No system segment or per-commit file header updates.

## Iteration 3 implementation steps — complete

1. **Remove publication-aware storage.** Delete `stage_commit`, system-file handling, `ShardGroup`, `current_marks`, the system-mark-based `rows_of`, `shard`, `truncate_shard`, head decoding and snapshot-derived `ShardHeader`/`ShardDescriptor`. Keep only the serialized file header and active append state per segment.
2. **Implement append and sync.** Validate complete typed rows before I/O. Discover the latest file lazily and retain its NippyJar writer. Append multiple rows without reopening or synchronizing per row. On rotation, synchronize the previous writer before creating the next file. `sync()` durably flushes pending data, offsets, configuration and required directory entries. Physical reads may flush a pending writer when necessary; that does not publish a database commit. Dropping storage is not a substitute for sync.
3. **Implement reads and metadata helpers.** Add backward configuration discovery, checked global-to-local ordinal conversion, and projected NippyJar reads. Reuse existing cell decoding and named access. Add transaction-based key binding/get conveniences and commit-range insert/lookup. Implement `rows_of` using the stored range and an internal range reader, without system files or head lookups.
4. **Implement physical truncate.** `end_ordinal` reports the physical exclusive end, including successful buffered appends; an empty segment ends at zero. `truncate(from)` removes `[from, end)`, deletes later files and trims the containing file, resetting active writer state. Support no-op, partial-file, exact-boundary and complete truncation with ordinal reuse. Reject `from > end` before mutation. Validate required files/offsets before NippyJar can heal them. I/O failures may leave partial work; callers must stop publication and recover before resuming. Automatic torn-file recovery is outside this iteration.
5. **Replace storage tests.** Exercise memory and files, all compression modes, keyed/unkeyed projected reads, projected commit-range reads, ordinals above `u32::MAX`, invalid rows/overflow, independent segments, several rows per commit, empty/skipped commit spans, reopen/append continuation, backward discovery, cross-file truncation and ordinal reuse. Retain corruption and directory-lock tests. MDBX tests cover atomic key/range metadata publication/abort, duplicate/malformed ranges and explicit physical rollback; do not expect physical storage to hide unpublished rows.
6. **Update docs and verify.** Replace obsolete storage documentation/tests; preserve iterations 1–2 schema, codec and genesis checks. Run workspace tests, doctests and Clippy. Keep the pinned NippyJar revision and private memory/file dispatch. Do not wire branches or change facade stubs yet.

## Iteration 4 — complete

Supplied immutable storage enables staging from its genesis declarations.
`Branches::new(store, hasher, None)` retains cell-only behavior.

```rust
immutable_data_append(branch, segment, optional_key, row) -> u64
immutable_data_truncate(branch, segment, from_ordinal) -> ()
```

Each branch owns segment batches and key reservations separately from its cell
overlay and seal. Append and truncate work before/after seal. Cell checkpoints,
rollback, version and sealed roots are unaffected. Truncate accepts
`first_ordinal <= from <= first_ordinal + staged_count`, releases removed keys and reuses ordinals.
Invalid input, duplicate keys, overflow and metadata read errors retain staging.

The first valid append resolves `first_ordinal` from the latest recorded commit range at
or before branch origin using `metadata::end_ordinal_at` and caches it in the
batch. This uses the same KV snapshot as the branch head check and key lookup.
Empty commit gaps need no entries. Physical tails do not determine provisional
ordinals. Keys are checked against published bindings and that branch's own batch;
competing branches may stage the same key/ordinal until publication invalidates
the losers. Discard/stale invalidation release the batch with its branch state.

Staging writes no physical files or KV metadata. Enabled managers always include
publication support; there is no staging-only constructor.

Tests cover cell/immutable independence, seal behavior, concurrent append,
reservations, lifecycle cleanup, overflow, metadata failures, snapshot consistency,
and MDBX published boundaries independent of physical tails.

## Iteration 5 — complete

`Branches::new(store, hasher, Some(storage))` takes ownership of an opened
`ImmutableDataStorage` and recovers against durable head/ranges before returning.
The caller opens memory or file storage and retains `storage.reader()` before
transferring ownership. `None` disables immutable data. Configuration is fixed at
construction; no builders or configuration lifecycle flag are needed.
Missing or invalid head metadata is rejected before recovery.
Only the enabled manager and its clones may publish head or immutable metadata.

Commit holds the immutable writer lock across append, file sync, KV publication and outcome
resolution/rollback. Cells, index, keys, nonempty ranges and head share one KV
transaction. A known abort restores files to published ranges and preserves the
sealed branch for retry. An uncertain outcome is resolved from a fresh writer
snapshot; failed resolution/recovery blocks further publication until reopen.
The manager owns an optional locked immutable writer alongside the store, and
`commit.rs` implements the procedure; there is no separate coordinator type.
Without immutable storage, commits rely on the store's own writer serialization.

`ImmutableDataStorage::reader()` provides a cloneable `ImmutableDataReader`,
owned separately from the manager and used after its constructor succeeds.
Committed projected `get` and `rows_of` use one caller-owned snapshot and its published commit;
they never take the immutable writer lock or flush the writer. File discovery is
bounded by the segment's last published batch. Reads tolerate extra unpublished
tails and use native NippyJar offsets/codecs with stored terminal offsets, avoiding
the upstream cursor's EOF boundary for the final column. Only destructive cleanup
waits for read mappings. Reader handles retain directory ownership until dropped.

Recovery groups durable ranges by file span, validates required prefixes, trims
unpublished tails and removes unpublished files. NippyJar replaces configuration
atomically after syncing data/offsets, so no extra recovery journal is needed.
Recovery is repeatable after interruption and never repairs away missing committed
data. Tests cover memory/MDBX, failures, panics, concurrent reader visibility, cleanup
waiting for live mappings, partial tails, reader ownership and process exits
before/after MDBX commit, both within an existing file and across rotation.

## Iteration 6 — complete

The API facade re-exports the immutable-data schema, row, key/address, read options
and native value conversion types. It exposes schema discovery, branch append and
staged truncate, projected get by ordinal/key and projected rows_of(commit). The
separate range_of stub and opaque byte-row aliases are removed.

The API owns its store handle and independent reader directly. Reads use one
published store snapshot and its head; branch writes use the manager. Existing commits with no rows (including genesis)
return an empty vector; future commits are rejected. Domain errors map to public
API errors, while payload corruption remains internal.

`Database::open` uses `<database>/immutable-data` by default. Override using
`OpenConfig::with_immutable_data_directory`. `open_memory` uses memory storage;
`from_store` requires an explicit directory with nonempty segment declarations.
`Genesis::immutable_data` is `Option<ImmutableDataConfig>`: `None` (or omitted/null
YAML) disables the feature, without placeholder settings or immutable parameter
cells. `Some(config)` requires at least one segment and a positive shard span.
Enabling/disabling changes genesis identity. Paths stay outside genesis identity.
The API validates the database, opens immutable storage once, retains its reader
and transfers storage into the manager for recovery before exposing the database.

Tests cover both hash algorithms and storage modes, typed 32-byte columns,
projections, schema discovery, staging before/after seal, rollback independence,
truncate/discard/key reuse, competing branches, empty/future commits, rotation,
persistent reopen/recovery, error translation and snapshot consistency during commit.

Retention/pruning, key expiry and digests remain deferred.
