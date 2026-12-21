# GolemDB Design — Change Register

Single place where the three reviews of `golemdb-design.md` (revision `3748e29`, tag
`design-review-2026-09-24`) converge. The reviews are evidence and are not edited; this register
is the working record.

**Evidence** (outside this repository, in `warburg-workspace/`):

| Review | Lens | Path |
|---|---|---|
| Rubric (`R#`) | Structure vs. the best database design documents | `review/golem-db-design-vs-design-doc-rubric.md` |
| Fable (`F-…`) | Seven reader personas, comprehension | `personas/fable/persona-review-golem-db-design.md` |
| Astra (`A-D##`) | Six reader personas, conformance and correctness, checks C1–C7 | `personas/astra/astra_review_golem-db-design.md` |
| Programme | Consolidation and plan | `review/golem-db-design-change-programme.md` |

## How rows move

- **Kinds.** K1 fix (answer already implied by the doc; PR). K2 spec decision (`[D]` issue,
  decision-log entry, then spec PR). K3 structure (one shape decision, then mechanical moves).
  K4 product (product owner decides; decision-log entry tagged `product`).
- **Statuses.** `proposed → triaged → accepted | rejected | deferred → done`. K2 rows pass through
  `waiting_on_additional_input` between the write-up in `decisions_for_architect.md` and the
  architect's choice. A row is `done` when
  its acceptance check is satisfied, not when text has been edited.
- **Priority.** P1 blocks freezing the affected mechanism as a contract; P2 blocks integration or
  adoption decisions; P3 navigation and onboarding.
- One spec PR touches one row (K1 rows may be grouped, at most five per PR, one hunk per row).
  Interface changes carry `[API]` in the PR title. Bytes are agreed by fixture in
  `conformance/vectors/`, not by prose. Nobody writes "settled" until Phase 5 of the programme.
- K2 rows are worked in two rounds. Round 1 writes the decision up in
  [decisions_for_architect.md](decisions_for_architect.md) — question, alternatives,
  recommendation, rationale, closing fixture — for the architect and any external reviewer to judge
  from that file alone. Round 2, after the decision is recorded there, lands the spec text.
- **Layout.** Open rows are grouped by who acts next; each keeps its kind (K1–K4) and full
  columns. A row moves to **Closed** when it reaches `done`, `rejected` or `deferred`: `done`
  rows are kept compact (ID, kind, change, sources, how it closed, where it landed); `deferred`
  rows keep their full columns, since they come back. Priority and PR group of closed rows are in
  git history.

## Open

### Decisions for the architect

Kind K2.

Tracks: **Q** query · **L** lifecycle · **H** history, retention, proofs · **E** encoding · **M** metering and assumptions.

Dependencies on K4: the cross-store halves of D03 and D04 wait on P05; D05, D06 and D12 wait on P06;
D18 waits on P07. D09 closes only once the vector format (implementation plan issue 45) exists. If
P05 drops segments from v1, F03, F10 and D17 are deferred with §11.

Status **wai** means "waiting on additional input".

| ID | Status | Pri | Trk | Decision needed | Sources | Acceptance check | Link |
|---|---|---|---|---|---|---|---|
| D01 | wai | P1 | Q | Filter evaluation: predicate combination (conjunction only / ordered DNF / negation / match-all), bounds on groups, predicates, nesting; cost shape; whether a negated literal matches records where the cell is absent or of another type (1.5: MongoDB vs SQL semantics). New section between §5 and §12 | F-A1, F-Ariadne, R10 | Section exists; Epic 8 builds from it | decisions_for_architect.md D01 (API already fixes ordered DNF; recommends: caps in `#params`, flat DNF only — `[API]` strike "nesting", canonical cost with region pruning; negation and match-all via a live-set index term if P08 = yes (1.1-B/1.2-B), else ANDNOT within a group and no match-all; 1.5: MongoDB-style negation, unless the live DSL is SQL-style and P08 requires exact compatibility). **Partly (2026-12-18):** P08 decided: negation and match-all over the live-set term (1.1-B/1.2-B); a SQL-style `Neq` leaf beside the MongoDB-style `Not`; Arkiv's `!=` compiles to `Neq` |
| D02 | wai | P1 | L | `rewind(to)`: **2.1 decided: not in v1** (confirmed 2026-09-30; API and design updated, F30). Still to decide, so the feature can be enabled later without a contract change: what it undoes (cells, index, tries, history, `#roots`, segments); ordering across MDBX and segments; invalidation of handles, cursors, caches; commit identity after rewind | F-A4, A-D06, R12 | Trace: rewind to 99, commit new 100, no stale cache or handle survives | decisions_for_architect.md D04·D03·D02 (revised per requirements OQ4: semantics specified now, feature deployment-optional and not in v1; undo by change-set replay one txn per commit, MDBX then segments; root-based identity for cursors/`at`, new `Stale` error) |
| D03 | wai | P1 | L | Crash recovery: restart from `Superblock` head; segment truncation; behaviour on segment-fsync or MDBX-write failure; retry idempotence; issued receipts. **Partly (2026-10-10):** the API spec distinguishes environmental from deterministic errors via `StoreFull`; `Io` and the restart procedure open | A-D06, F-Argus6, R12, R22 | Failure table: crash point × detection × recovery | decisions_for_architect.md D04·D03·D02 (restart procedure; failure-point table; deterministic vs environmental errors, new `Io`) |
| D04 | wai | P1 | L | Concurrency contract: one MDBX read snapshot per branch and per query; guard critical section vs. segment appends; arbitration of two sealed candidates. **Partly (2026-10-10):** implemented and in the API spec for reads (handle checked against the head in the operation's own snapshot) and for the commit guard (head rechecked inside the store writer); the segment ordering waits for segments | A-D06, Epic 8 | Interleaving trace: no mixed states; losing candidate leaves no durable row | decisions_for_architect.md D04·D03·D02 (recommends: one read txn per operation with head check inside it; commit mutex covering guard → segment fsync → MDBX txn) |
| D05 | wai | P1 | H | Retention and historical discovery. **Decided with P06 (2026-10-01):** the minimum window is `#minRetention` (`u64`, commits) in `#params`, and the consensus path refuses beyond it on every node. Still open: retained structures per read class; earliest supported commit; reader/cursor protection from GC; `Pruned` vs `NotFound`; discovery of deleted terms and cell names at T; where a shard's starting mark `mark(S−1)` survives once the previous system-segment shard is pruned (from F03) | A-D07, F-A4/Hermes, R24 | Service matrix; trace across retention boundary yields correct or `Pruned`, never silent empty | decisions_for_architect.md #7 (revised per CS-5/DI-7: service matrix; `#minRetention` instance parameter, consensus path refuses beyond it on every node, longer retention via a separate archival surface; GC roots = `#roots` in window; discovery via history tables; no cursor lease; snapshot-synced node exempt for one window; `#minRetention` now also calibrates metering's byte weights, metering D4) |
| D06 | wai | P1 | H | Proof scope and non-inclusion witness: proven classes; how the server obtains a mismatching virtual leaf's tagged value at head and historically; cost | A-D04, R verifiability | Four traced proofs (missing slot, prefix mismatch, mismatching leaf, singleton root) plus historical deleted case | decisions_for_architect.md #8 (recommends nested leaf preimage + stored `leaf_value_hashes`; range completeness a non-goal; whole-record completeness now follows from `#meta`, design §3) |
| D07 | wai | P1 | L | Branch transitions: delete visibility over real overlay values; "net diff" with restored/no-op entries; history of cancelled changes; create-then-delete in one commit. **Partly (2026-10-10):** 7.1-A implemented on `feature/golem-db-api` (delete tombstones every live cell, no deleted-record set), 7.3 appears implemented; 7.2, 7.4 to verify; design §10 still describes the deleted-record set | A-D05 | State inventory per mutation; trace patch→delete→get, delete→rollback, write-back-to-original, seal, reopen | decisions_for_architect.md D07 (recommends: drop deleted-record set, tombstone every cell; three-valued pre-image; net diff = entries ≠ origin) |
| D09 | wai | P1 | E | Normative encoding profile: Roaring version, container selection and run-opt rule; odd-nibble padding; `EMPTY_ROOT`; `typeTag` for reserved layouts; absent pre-image encoding; `bool` byte forms; shipped type-id map; cross-table key caps; **added 2026-10-10:** `#meta` value, generated record key, `#keyMode`/`#keySeed` and the new `#params`/`#alloc` cells, genesis identity | A-D02, R26 | Vectors for each item; decoder rejects non-canonical forms | decisions_for_architect.md #9 (17 items pinned; 11 vector sets) |
| D11 | wai | P2 | M | Cursor contract: cursor in the receipt? `machineId` determinism; fingerprint scope (same-sequence vs same-query, expressed as an exclusion — from the §13 Open box); cursor + offset + `at` precedence | F-Argus2/Hermes, §13 open | API text; determinism statement | decisions_for_architect.md #13 (deterministic cursor, `machineId` out; same-sequence exclusion list; strict precedence) |
| D12 | wai | P2 | H | Live paging guarantee narrowed to position-shift anomalies; membership and projection may change; does a pinned cursor lease retention? | A-D10 | Text plus three-record counterexample | decisions_for_architect.md #14 (narrow the claim; no lease) |
| D13 | wai | P2 | M | Environment assumptions: MDBX durability/fsync model; who owns RAM caps (overlays, undo logs, sealed candidates, staged rows, warm sequences) | R3, A-D11/Elena | Assumptions section exists; every "bounded by RAM" cites it | decisions_for_architect.md #10 (`SYNC_DURABLE`; no node-local caps on the consensus path; memory formula) |
| D14 | wai | P2 | M | Cost qualifications: sort = N fetches + O(N log N) comparisons; warm cache holds keys or refetches; history-bitmap growth from architecture §10. **Partly (2026-10-10):** 14.1 decided, sorting charged as the canonical `⌈N log₂ N⌉ × S` (metering D6); 14.3 partly covered by metering D2; 14.2, 14.4 open | A-D11 | Table of quantities: stated vs. qualified | decisions_for_architect.md #12 |
| D17 | wai | P3 | E | Typed columns in segments? (full argument carried in design.md Open Questions, from the §11 Open box) | §11 open | Decision-log entry | decisions_for_architect.md #18 (recommends untyped) |
| D19 | wai | P2 | H | Per-commit log digest (SE-1): definition, and whether the host or the engine commits it | requirements SE-1, open question 8; surfaced by P05 | Digest vectors; `#logDigests` cell proof | decisions_for_architect.md #19 (recommends engine commits lag-one in `#logDigests`, id 5) |
| D20 | triaged | P2 | Q | Arkiv lookups by hash: Arkiv keeps no store of its own. **Largely answered (2026-10-10):** design §11 *Row keys* gives segments an optional per-segment key with an uncommitted index (newest wins, uniqueness the host's job), which serves block-by-hash, transaction-by-hash and receipt-by-transaction. Still open: log filtering, and which records and attributes Arkiv uses | Reconciliation 2026-09-30 (A4 sign-off) | Record/attribute layout per lookup, with its commitment and history cost | design.md §11 The Model; Row keys; What This Assumes of the Schema |
| D21 | proposed | P3 | E | Content addressing for large values: store a large `bytes` or `str` value once under its hash, the cell holding its length and hash; repeated values stored once, record scans can skip payloads | Read metering discussion 2026-10-16 | Measured share of large repeated values; cost of the extra row, reference counting and proof changes | design.md Open Questions |
| D22 | proposed | P1 | H | Range completeness and the committed index: does Arkiv need provably complete query results, and for which queries? Options: as today (equality completeness only); value-keyed `IndexTrie` (depth attacks); **indexed Merkle tree** — hash-keyed `IndexTrie` plus a successor link per term leaf, giving range completeness and proofs of absence; or the index outside the commitment | Read metering discussion 2026-10-17 | Product answer recorded; for C, range and absence proof vectors and the leaf encoding in D09 | decisions_for_architect.md #20 |

### Product decisions

Kind K4. The product owner decides.

Status **wai** means "waiting on additional input".

| ID | Status | Decision | Sources | Owner | Default if undecided | Link |
|---|---|---|---|---|---|---|
| P09 | wai | Glob `~`: general glob, prefix-only, or dropped? | `arkiv-live-product.md`; target draft "no glob" | Product | Prefix-only: literal + one trailing wildcard → §5 prefix scan; else `InvalidQuery` | same section; one sentence in D01 |
| P10 | wai | Product name: "Golem DB" or **GolemDB** (precedents RocksDB, FoundationDB, SurrealDB, LanceDB)? Decides doc prose, doc titles, and the repo name `golemdb` | implementation-review.md Part 0 (N1, N2), on `feat/record-ops` | Product | "GolemDB": packages and code already use `golemdb` | naming-migration.md section 8 (on `feat/record-ops`) |

### Structure

Kind K3.

| ID | Status | Pri | Change | Sources | Acceptance check | Link |
|---|---|---|---|---|---|---|
| S01 | triaged | P1 | Target shape: documentation set (recommended) vs. single file with status lines | R Part 4, A-D12, F-B7 | Decision-log entry |  |
| S05 | triaged | P1 | Normative-surface appendix: everything that changes the root if changed, and the explicit list of what is free | F-B10, F-Athena, R26 | One list; D09 vectors reference it | design.md Appendix A (started 2026-10-01 with the D18 statement) |
| S06 | triaged | P2 | Overview document: goals, non-goals, assumptions (D13), building blocks, component diagram, life of a write, life of a query, invariants | R1–R4, R20 | Rubric set-level checklist passes |  |
| S07 | triaged | P1 | Filter-evaluation section (output of D01) | F-A1 | Section exists |  |
| S08 | triaged | P1 | Recovery, reorg and failure document (output of D02–D04) with "things that can go wrong" table | R12, R22 | Table exists; each row has detection + handling |  |
| S09 | triaged | P2 | Host-surface box at head of branch and segment chapters | F-C11, F-Hermes | One screen |  |
| S10 | triaged | P2 | Per-operation semantics table: create/patch/delete/rewind × every structure | R10, A-Tomas | Table exists; agrees with D07 |  |
| S11 | triaged | P3 | One running example dataset with valid IDs; one end-to-end fixture | R7, A-R14 | Same records in every worked example |  |
| S13 | triaged | P2 | Testing and conformance strategy document. **Added 2026-10-16:** the shared vector file format, also for the metering vectors, whose content metering D6 *Conformance Vectors* fixes; precedent: Ethereum's test suites (YAML or code fillers, generated JSON fixtures) | R27, Epic 6 | Document exists; Epic 6 links it |  |
| S14 | triaged | P2 | Information model in one home; mechanism docs reference, not repeat | R6 | No normative duplication |  |
| S15 | triaged | P2 | Product-decisions list in the short document | F-C13 | List exists |  |

### Tasks

Filled by F17.

| ID | Status | Task | Origin | Link |
|---|---|---|---|---|
| T01 | open | Verify against reth's source that NippyJar is an append-only columnar container with per-column `zstd`/`zstd-dict`/`lz4` compression, an offset list for random access by row, and a side configuration file; and that it permits single-row decode | §11 On-Disk Form; standing caveat on reth claims in `arkiv-execution-client.md` | design.md §11 |
| T02 | open | Verify against reth's source that static files are appended and fsynced before the MDBX transaction commits, and truncated to the last committed mark on startup | §11 Rejected Alternatives; same caveat | design.md §11 |
| T03 | open | Regenerate `golemdb-design-short.md` from scratch off the final design text (after Phase 3 and the Phase 5 checks): same chapter structure, decisions only, plus the product-decisions list (S15). Until then the short document lags this one and must not be cited as current | Triage 2026-09-25; programme Phase 3 step 14 |  |

## Closed

### Done

PR groups: **G1** F01 F10 F17 S03 S02 · **G2** F02 F03 F04 F05 F06 · **G3** F07 F08 F18 F11 F14 ·
**G4** F09 F12 F13 F15 F16 · **G5** S04 S12 · **G6** F19–F30 (reconciliation of 2026-09-30, landed
with the v2 adoption; see the triage log).

| ID | Kind | Change | Sources | Closed by | Landed in |
|---|---|---|---|---|---|
| F01 | K1 | Repoint the three API links to `golemdb-api.md`; one-line precedence statement (design vs. API) | A-D01 | Links resolve; kind-bit, branch ops, sort tie-break agree between the two files | design.md §1 |
| F02 | K1 | Figure 5: remove unary branch `MID1`; third leaf attaches to root slot 1; root `tree_mask` = `0x0001`; fix Figure 6 | A-D03 | Fixture built from the three paths yields the drawn masks | design.md §6 Figures 5, 6 |
| F03 | K1 | Shard start ordinal = `mark(S−1)`, not `mark(S)`; marks are absolute high-water values | A-D08 | Nonempty boundary-commit example; Astra C3 passes | design.md §11 The Model, The System Segment |
| F04 | K1 | §4 prose: record 0's key is `#params`, not `#alloc` | A-D14 | Text matches catalogue | design.md §4 Common properties |
| F05 | K1 | Example `recordID`s 42/43 → ≥ 64 everywhere (§3, §8, §12), or mark abstract | A-D14 | grep finds no user example below 64 | design.md §3, §6, §8, §12: 42–47 → 100–105 |
| F06 | K1 | §10 overlay table: only change-set tables keyed by `commitNr`; history tables by item | A-D14 | Text matches dictionary | design.md §10 In-Memory Overlay, not-mirrored table |
| F07 | K1 | §7 historical example Phase 2: time-travel `#key` like every other cell | F-A3 | Example correct for a record deleted after T | design.md §7 Historical Query Execution Example, Phase 2 |
| F08 | K1 | Figure 10: failed op applies nothing (call-level atomicity); frame rollback undoes earlier successful ops | F-A2, A-D05.2 | Figure agrees with property 7 | design.md §10 Figure 10, caption, point 3 |
| F09 | K1 | Commit step 8: `#alloc` value already in the state hashed at step 6; step 8 persists it | F-Heph3, A-D05 | Nine steps consistent with §4 | design.md §10 Committing a Branch, steps 4, 7, 8 |
| F10 | K1 | §4 catalogue ↔ §11: add `#rootIndex` (id 4), `#shardSpan`, `#immutableDataSegments` with codecs, or mark §11 additions as proposed | F-A6, A-D12 | One catalogue, no orphan additions | design.md §4 catalogue, `#params` table |
| F11 | K1 | §11 cross-reference "[golemdb-design.md §4]" → in-document anchor | F-Ariadne | Link resolves | design.md §11 What This Assumes of the Schema |
| F12 | K1 | Rename "Bitemporality" → "Point-in-time history"; one sentence: one time axis (commit), no valid time | R8, A-D14, F-Sam | Term gone | design.md §7 title and first paragraph; 13 references |
| F13 | K1 | "Kind and type fixed per record" → "per record, per write" (retyping allowed, per API) | A-Maya/Sam | Agrees with API retyping rule | design.md §3 Cell Kinds and Types; §5; §12 |
| F14 | K1 | Label `WHERE …` / `FIND RECORDS …` as illustrative pseudo-syntax | F-D14, A-D14 | Label present | design.md §5 Notation callout; §7 example fence |
| F15 | K1 | Narrow overstated claims: §11 index page pollution, compression prohibition, blob pre-image; §8 "impossible" → "under collision resistance"; §8 "one container below 65 536 records" → allocation extent | A-D13, A-D11 | Each claim carries its assumption | design.md §8 Domain Separation; §8 Single-item tries; §11 Why Cells Are the Wrong Shape (2); §11 Rejected Alternatives, blob (2) |
| F16 | K1 | ABCI row: verify against CometBFT 0.38; expected `seal ↔ FinalizeBlock`, `commit ↔ Commit` | F-A5 | Citation to spec section | design.md §10 Why the Split Exists, table + note; spec v0.38 abci++_methods |
| F17 | K1 | Move the two "validate against reth source" hedges here as tasks; leave a footnote | F-D15 | Rows exist below | T01, T02 |
| F18 | K1 | §7 retention note lists `IndexHistory` / `IndexChangeSet` / historical bitmap nodes as query dependencies | A-D07 | Note matches example | design.md §7 retention note |
| F19 | K1 | Glossary: segments no longer "Proposed" (P05 adopted §11) | Reconciliation R1 | Glossary agrees with P05 | design.md Glossary, *segment / shard / row / ordinal* |
| F20 | K1 | Status by Chapter: drop P02 and "P05 (rows marked proposed)" from §4; mark P06 "decided, text not yet applied" in §1 and §7 | Reconciliation R2 | Status lines agree with K4 | design.md Status by Chapter |
| F21 | K1 | Open Questions: add the missing D19 row | Reconciliation R3 | Every D row cited in design.md has an Open Questions row | design.md Open Questions |
| F22 | K1 | Open Questions: remove the P01–P07 row (all decided or done); note that P06 and P07 are not yet applied to the text | Reconciliation R4 | Open Questions lists only open items | design.md Open Questions, note below the table |
| F23 | K1 | Stop citing `golem-db-design-short.md` as current: removed from both reading routes; intro link kept with a "lags, do not rely on it" caveat | Reconciliation R5; T03 | No reading route cites the short document | design.md intro; Who Should Read This |
| F24 | K1 | Name the source of requirement IDs (SE-1, CS-5, …): `arkiv-source-of-truth/golem-db.md`, outside this repository | Reconciliation R6 | Every requirement ID has a named source | design.md intro |
| F25 | K1 | Restore the §13 fingerprint argument dropped by S12; heading "(tracked as D11)", D11 row points to it | Reconciliation R7 | No v1 reasoning lost; D11 links to the argument | design.md §13 Open Question on Paging; Open Questions D11 |
| F26 | K1 | New Figure 11: a transaction that keeps its fee through `OutOfBudget` (fee op, checkpoint, user ops, one `rollback()`, settlement from `spent`). Figure 10 unchanged | Reconciliation R8 (A3 sign-off) | Figure agrees with the fee note and with property 7 | design.md §10 Figure 11 |
| F27 | K1 | §4: record 2 is touched at every commit, record 1 only at commits that create a record | Reconciliation R9 (A1 sign-off) | Text agrees with commit steps 4–8 | design.md §4 ordering of system records |
| F28 | K1 | §11 "Outside the commitment": rows never enter the state trie; whether a per-commit digest does, and who commits it, is open | Reconciliation R10 (A4 sign-off) | §11 agrees with the §4 catalogue (record 5) and D19 | design.md §11 Why Cells Are the Wrong Shape |
| F29 | K1 | Status by Chapter, §4: add D09 (`#immutableDataSegments` layout) and D19 (record 5), both cited in the §4 body | Spot check 2026-09-30 (S03 acceptance) | Every ID cited in a chapter body is on its status line | design.md Status by Chapter |
| F30 | K1 | `[API]` `rewind` is not in v1: API op table marks it so, and "Reorgs use `rewind`" becomes "a commit cannot be undone; a host commits only blocks it will not reorg". Design: §10 status line, §11 mechanism marked "not in v1", D02 row | Spot check 2026-09-30 (F01 acceptance: branch ops agree); D02 | Branch ops agree between API and design | golemdb-api.md Commits, Operations; design.md §10 status, §11 System Segment and Operations, Open Questions D02 |
| D18 | K2 | Second-engine contract: is the §4 reserved-record layout part of the commitment contract or a GolemDB choice? | F-Athena | Statement in normative appendix (S05), plus one sentence in design §1 or §8: met, the statement opens design Appendix A (2026-10-01). Decision: A, by requirement (DI-2, NF-8, via P07); B withdrawn. decisions_for_architect.md #15 (**normative, by requirement** DI-2/NF-8; alternative withdrawn) | design.md Appendix A Normative Surface; §8 Which Tables Are Under Commitment |
| D08 | K2 | `#recordKeys` on delete: binding survives (§4) or is removed (§10) | F-Heph | **A** (removed), 2026-10-10: implemented; §4 *Historised re-creation* now agrees with §10 | design.md §4 `#recordKeys`; API `delete`; metering Record Model |
| D10 | K2 | Metering shape and activation semantics at `A`; minimum install→activation window; incomplete weights | F-B9, A-D09, R16 | Decided 2026-10-10: 10.2-A (priced at branch base), 10.3 `#minActivationDelay`, 10.4 missing weights are unpriced with warn logs, names fixed per model version; timeline in the brief | metering D8, D9; design §4 `#params` and lifecycle rules; API *Administration* |
| D15 | K2 | Stale handle: `Conflict` on commit vs `HandleInvalid` elsewhere | F-Heph | **B**, 2026-10-10: `HandleInvalid` on every call, `commit` included; `Conflict` reserved for a version mismatch. Implementation to follow | API *Branches*, errors; design §10; metering D2, D8 |
| D16 | K2 | Refuse a second consecutive `rollback()`? | §10 open | **A**, 2026-10-10: rollback stays multi-frame, with `NoFrameToRollback` once every frame is undone; the three texts named in the row stand | API *Branches*; design §10 Figure 11 note |
| S16 | K3 | Vocabulary: database / store / reserved; "engine" dropped from the API and metering specs; `EngineAssigned` → `Generated`; `machineId` → `nodeId`; design line 3 and "MDBX database environment" fixed. Design-wide "engine" pass deferred | implementation-review.md Part 0 (N7, N8, N10) | naming-migration.md section 9 checks pass, 2026-10-10, except deliberate mentions: the API glossary explains why "engine" is gone, and the API's change table names `EngineAssigned` as the previous spec's term | API spec (whole); metering D8; design intro, §1 |
| F31 | K1 | `[API]` `StoreFull` in the shared error set: a full store surfaces at `commit`, writes nothing, and is environmental | implementation-review.md N16 | The API's error table lists `StoreFull`, 2026-10-10 | API *Errors*, *Branches* |
| T04 | task | Port the "Empty user records are legal" paragraph into design.md §3 | Reconciliation 2026-09-30 | Found already present, 2026-10-10 | design.md §3 Record Identity |
| T07 | task | Rename `docs/golem-db-*.md` → `docs/golemdb-*.md` and update every link to them; replace `golem-db` in READMEs. Done ahead of the repo rename; the `.devcontainer` part moved to T08 | P10; implementation-review.md N2 | No `golem-db-*.md` file or link left in `docs/`; no `golem-db` in READMEs, 2026-10-13 | `docs/golemdb-{api,design,metering}.md`; README.md |
| T08 | task | Repoint the `github.com/golemfactory/golem-db` links in `crates/index/src/lib.rs` to the renamed repo, which also moved to the Arkiv-Network org: `github.com/Arkiv-Network/golemdb`. Split from T07; the `.devcontainer` volumes were renamed to `golemdb-*` on 2026-10-13 | T07; P10; implementation-review.md N2 | No `golemfactory/golem-db` link left in `crates/`, 2026-10-13 | `crates/index/src/lib.rs`; `.devcontainer/devcontainer.json` |
| S02 | K3 | Reader statement and reading routes (G1) | F-Icarus, A-D12/Sam/Marcus | First screen of the overview | design.md "Who Should Read This, and How" |
| S03 | K3 | Status register per chapter: `settled / proposed / open / depends-on-metering`; §1 "settled" → "design record; status per chapter" (G1) | F-B7, A-D12, R33 | Every chapter has a line; every `Open —` box listed | design.md "Status by Chapter" |
| S04 | K3 | Glossary; de-overload: trie "branch node" → "interior node"; unqualified "node" = machine; "commit" vs "commitment" (G5) | F-B8, R31 | grep counts; glossary before §1 | design.md Glossary (before §1); 27 rename edits; "branch node" 11→1 (the glossary's own mention), "sub-branch" 3→0 |
| S12 | K3 | Consolidated open-questions list with owners; one-line pointers left in place (G5) | F-Prometheus, R33 | List exists | design.md "Open Questions" (end); pointer at the §11 typed-columns box; the §13 Open Question on Paging keeps its full argument (F25); owners/status by reference to this register |
| P01 | K4 | Segment set fixed at genesis vs. admin-activatable | F-Prometheus2 | decided: **by requirement CS-5** (declared log segments are instance parameters) — decisions_for_architect.md K4 table | design.md §11 Genesis Declaration |
| P02 | K4 | `#params` immutable with no admin path | F-Prometheus2 | done: **by requirement CS-5**; §4 "graduates to the admin class … not designed now" hedge struck, CS-5 cited | design.md §4 `#params` rules |
| P03 | K4 | Launch type subset chosen from Arkiv's vocabulary | F-Prometheus2 | decided: **by live-product target types** (`arkiv-live-product.md` §5): the §3 bold set matches; SDK owes the `numeric` mapping | design.md §3 type grid |
| P04 | K4 | Arkiv vocabulary inside a "generic" engine vs. the Arkiv-ignorance invariant | F-C12, F-Athena | done: **by requirement** (genericity as enforcement mechanism); §8 "committed in block headers" → "a host publishes — for a chain, in its block header"; §11 ¶1 "what a receipt is" → "what any row means" | design.md §8 GlobalRoot; §11 ¶1 |
| P05 | K4 | §11 segments: adopted or still a proposal | A-D12, F-Argus3 | done: **adopted, by requirement SE-1**. Edits landed: §11 status `recorded, open`; §11 ¶1 "proposes" → "gives … the immutable log of SE-1"; catalogue rows lose *proposed*, id 5 reserved for `#logDigests` (D19); genesis-rigidity sentence cites CS-5. Owed: D19 digest, D05 shard-mark survival | design.md §11; §4 catalogue |
| P06 | K4 | "Full history" promise (§1 property 5) vs. retention window with archival nodes | A-Elena, A-D07 | decided: **by requirement DI-7 / CS-5**: minimum window is an instance parameter; consensus path refuses beyond it on every node; archival surface separate. History's *tier* remains the requirements' own open question 2 (product). Text landed 2026-10-01 | design.md §1 property 5 (renamed "History within a retention window"); §4 `#params` `#minRetention` (u64, commits); §7 retention note |
| P07 | K4 | Is a second conformant engine a goal? (decides whether D18 is contract or choice) | F-Athena, A-Marcus | decided: **yes, by requirement** (swappability; NF-8 commitment vectors; DI-2 engine state under the root) — so the §4 layout is *normative*, the opposite of the programme's default. D18 = A. Text landed with D18, 2026-10-01 | design.md Appendix A Normative Surface |
| P08 | K4 | Must the live DSL's standalone `!=` / `!` (negation-only queries) survive into v0.1, and with which `!=` semantics (input to D01 1.5)? | `arkiv-live-product.md` query language; requirements OQ6; surfaced by D01 | decided 2026-12-18: **standalone `!` survives**, over the live-set term (D01 1.1-B/1.2-B), so the "≥ 1 positive literal" `[API]` change is dropped; **`!=` compiles to the SQL-style `Neq` leaf**, which needs no live set, and `!(a = v)` to `Not(Eq)`, MongoDB-style | design.md §3 *Record Shape: the `#is_live` Cell*; api.md *Filtering*; `golemdb-query` `Not` and `Neq` |

## Triage log

- **2026-12-18 (`Neq`; P08 closed).** The query crate gains a `Neq` leaf, SQL's `<>`: it matches
  only records holding the attribute in its value's type with another value, read as the two
  `Range` scans of that type's run below and above the value. `Not` of an `Eq` keeps its
  MongoDB-style meaning (D01 1.5-A). P08 is decided: standalone `!` survives, over the `#is_live`
  term already implemented (D01 1.1-B/1.2-B), and the "≥ 1 positive literal" `[API]` change is
  dropped; Arkiv's `!=` compiles to `Neq`, and `!(a = v)` to `Not(Eq)`. If the live DSL's `!=`
  includes entities without the attribute, the change is documented with the SDK. P08 moves to
  Closed.

- **2026-10-13 (repo rename).** The GitHub repository is renamed `golem-db` → `golemdb` and moved
  from `golemfactory` to the Arkiv-Network org: `github.com/Arkiv-Network/golemdb`. The four design
  links in `crates/index/src/lib.rs` point there; T08 closed.

- **2026-10-13 (doc rename).** `docs/golem-db-*.md` renamed to `docs/golemdb-*.md` with every link
  updated, ahead of the repo rename; T07 closed for that part and the READMEs. The `.devcontainer`
  volumes renamed to `golemdb-*` the same day; the repository URL in code waits for the repo
  rename: new row T08.

- **2026-10-10 (spec consolidation).** Spec work landed directly on
  `matthiaszimmermann/docs/refine-metering`, outside the one-row-per-PR rule, and is recorded here:
  the API spec was replaced by the Rust-level spec derived from the `feat/record-ops` experiment,
  with the earlier spec's unbuilt parts (query, proofs, introspection, metering admin API) carried
  over; `feature/golem-db-api` is the implementation that counts, its gaps tracked in
  `api-priorities.md`. Design §3 gains *Record Shape: the `#meta` Cell* (with the whole-record
  completeness argument); §4 gains record-key modes (`#keyMode`, `#keySeed`), the per-record caps,
  the global counters `#liveCells` / `#indexTerms` in `#alloc` and `#minActivationDelay`; §11 gains
  *Row keys*. Metering is revised accordingly (order of checks, `OutOfBudget` shape, `priced_at`,
  immutable-log metering, unpriced weights). Decided: D08, D10, D15, D16 (closed), D14 14.1;
  partly resolved: D03, D04, D07; new inputs to D05, D06, D09, D20. The naming migration's spec
  rows arrive closed (S16, F31); P10 and T07 are open.

- **2026-10-01 (D01 1.5).** New D01 sub-question 1.5: does a negated literal match records where the
  cell is absent or of another type? This is MongoDB-style `$ne` versus SQL-style `<>`, which
  excludes NULL. The brief had assumed MongoDB-style implicitly, in 1.1's semantics row and fixture
  Q3, without posing it as a choice. The question exists whatever P08 decides, since
  `a=1 AND NOT b=2` raises it too. Recommendation: MongoDB-style, which comes free from the
  posting-list mechanism, whereas SQL-style needs an unbounded union or per-name existence terms.
  The exception is a SQL-style live DSL combined with P08 requiring exact compatibility. P08's
  answer now also records the live DSL's `!=` semantics.
- **2026-10-01 (D18 applied).** D18's statement ("the commitment binds the engine's bookkeeping; a
  conformant engine reproduces the `GlobalRoot`, so §2–§4 and §8 are normative byte for byte") opens
  a new design **Appendix A — Normative Surface**, marked "being assembled (S05)", with a pointer
  sentence in §8. That meets D18's acceptance check as written; D18 and P07 are closed. S05 stays
  open to complete the list, which waits on D09. The "Decided, text not yet applied" section is empty
  and removed.
- **2026-10-01 (P06 applied).** P06's text landed: §1 property 5 is renamed "History within a
  retention window" and promises history only within the window, with a uniform consensus-path
  refusal beyond it and an archival surface for longer history. `#params` gains `#minRetention`
  (`u64`, **commits**), taking the minimum-window half of D05 5.2 ahead of the rest of D05. Because
  the reserved layout is normative (D18), this is a contract change. P06 is closed; D05 stays open
  for the archival surface, `retention()` and 5.3–5.7. The window's length is still the
  requirements' OQ2 (product).
- **2026-10-01 (briefs review).** `decisions_for_architect.md` added to this directory and checked
  against the register: all 19 D rows present in both with the same IDs, priorities and brief
  numbers; every design section the briefs cite resolves in the adopted design. Corrections:
  **D02** is back to `waiting_on_additional_input`. Only 2.1 is decided (not in v1); the brief's
  revised recommendation specifies 2.2 and 2.3 now, and D05 and D11 depend on them. This corrects
  the 2026-09-30 entry below, which marked all of D02 deferred. **D18** is `accepted` (A, by
  requirement via P07); text owed. The D01, D02 and D05 summaries now match the revised briefs.
  D16 now names the three texts its outcome changes, including F26's caption. Not tracked here
  yet: the briefs' product questions OQ2 (sets `#minRetention`, blocks D05) and OQ5; the product
  table's P02, P04 and P05 still read "decided" where this register has them done; D20 has no
  brief.
- **2026-09-30 (reconciliation).** The v2 text of design.md (all rows above marked done, through
  G5) was compared line by line with the previous design.md at `66e83d6`, and adopted as design.md.
  The six edits that change committed bytes or engine behaviour were signed off individually:
  **F09** (`#alloc` in the net diff, covered by the root; v1 contradicted its own §2, §4 and §10
  overlay table), **F13** (retyping per write, as the API already states), **F08** (a failed call
  applies nothing; frame rollback is the host's decision), **P05 / F10 / D19** (§11 adopted: the API
  already exposes `immutable_data_*`; id 4 and the `#params` fields were already specified in v1's
  §11; id 5 stays reserved for `#logDigests`), **P02 / P01** (no admin path for `#params` or the
  segment set) and **F16** (ABCI 2.0 mapping). All accepted. The comparison produced fix rows
  F19–F28, landed together as G6 in the adoption PR rather than in PRs of at most five, since
  they are one-hunk consistency fixes to the same text. **Arkiv stores all of its state and block
  data in GolemDB** (confirmed 2026-09-30), so §11 is on Arkiv's critical path: new row D20
  (lookups by hash), and a proposed priority raise for T01, T02, D03, D05, D17 and D19, not yet
  applied to their rows. The metering branch's §3 paragraph is outside both texts: T04.
  A spot check of the rows marked done found two gaps, now fixed: §4's status line missed D09 and
  D19 (F29), and the API still listed `rewind` as an operation (F30). **`rewind(to)` is confirmed
  not in v1**, so D02 is deferred; its semantics remain for a later version. F02 and F03 are done
  by text only: their fixture and Astra C3 checks need `conformance/vectors/`, which does not exist
  yet.
- **2026-09-25 (K4).** P01, P02, P04, P05, P06, P07 resolved against the requirements document
  (`arkiv-source-of-truth/golem-db.md`) rather than by a product meeting: each is answered by a
  cited requirement (CS-5, SE-1, DI-7, DI-2, NF-8, genericity principle). P03 stays defaulted.
  Consequences: §11 is adopted (SE-1) and owes a per-commit digest — new row D19; the reserved
  layout is normative (D18 = A, alternative withdrawn); D05 revised to a `#minRetention` instance
  parameter with a separate archival surface; D02 revised to "semantics specified, feature
  deployment-optional and not in v1" per the requirements' open question 4; D13 admits the one
  node-local cap DI-4 permits (open-branch count). Seven brief/requirement conflicts are tabulated
  in `decisions_for_architect.md`.
- **2026-09-25.** Kinds confirmed as registered; no row contested. K1 (F01–F18) and the Phase 1
  skeleton rows (S02, S03, S04, S12) accepted as a batch. F13 verified against the API: "a `set` may
  change kind and/or type". K4 rows stay with their stated defaults until an owner is named; a
  default applied in text is marked *defaulted, not decided*. S01 (target shape) deferred to the end
  of Phase 2: Phases 1–2 land in the current file under either shape, and the size of D01–D09
  output is the best evidence for the choice.
