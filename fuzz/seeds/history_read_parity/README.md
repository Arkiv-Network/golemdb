# Historical cell read inputs

Each `.bin` file describes one sequence of commits to a single cell, initially absent at genesis. The seed test and the `history_read_parity` fuzz target share this format and its [Rust decoder](../../../crates/integration-tests/src/lean_differential/history_read.rs).

## Byte format

Read bytes from left to right. Each byte is one instruction. Its low two bits (`byte & 3`) select the operation.

| Low bits (binary) | Action | Example bytes (hex) |
|---|---|---|
| `00` | Publish the pending writes as one commit, even if the batch is empty. | `00`, `04` |
| `01` | Append a put of value zero to the pending batch. | `01`, `05` |
| `10` | Append a put of `1 + (byte >> 2)`. The upper six bits encode values from 1 through 64 after adding one. | `02` → 1, `06` → 2, `fe` → 64 |
| `11` | Append a delete to the pending batch. | `03`, `07` |

End of input publishes any pending writes. An empty file queries only genesis. A file containing one `00` publishes an empty commit and queries both genesis and height 1. The decoder uses the first 64 bytes of a fuzz input. The fixed seed test rejects files longer than 64 bytes.

## Minimal cases

The decoded column shows the JSON sent to Lean. Each inner list is one commit. A number means “put this value”, `null` means “delete”, and `[]` means “publish an empty commit”.

| File | Bytes (hex) | Decoded commits | What it exercises |
|---|---|---|---|
| `empty-commit.bin` | `00` | `[[]]` | An empty commit advances the height while the cell stays absent. |
| `absent-delete.bin` | `03 00` | `[[null]]` | Deleting a cell that was already absent. |
| `create-at-head.bin` | `01 00` | `[[0]]` | An absent cell becomes a present zero at the creation height. |
| `overwrite-twice.bin` | `01 00 02 06 00` | `[[0],[1,2]]` | After two puts in one commit, the previous height must still read zero. |
| `cancel-in-commit.bin` | `01 03 00` | `[[0,null]]` | A put followed by a delete leaves the cell absent. |
| `restore-in-commit.bin` | `01 00 02 01 00` | `[[0],[1,0]]` | A commit temporarily changes the value and then restores it. |
| `delete-recreate.bin` | `02 00 03 00 06 00` | `[[1],[null],[2]]` | The cell must read as absent between deletion and recreation. |
| `empty-gap.bin` | `01 00 00 00 02 00` | `[[0],[],[],[1]]` | Two empty commits preserve the earlier value between changes. |

The seed stores only the input bytes. For example, Lean computes `[null,0,2]` for `overwrite-twice.bin`. Here the output `null` means that the cell was absent at genesis. Rust publishes one MDBX commit per inner list and then reads the field through the public record API at each height. Before the first batch with writes, the record must return `NotFound`. Thereafter the record exists, and a delete removes only its field. Both kinds of field absence correspond to Lean’s `null`.

## Multi-commit scenarios

Each scenario follows one numeric field over its lifetime. In the table, `h` is the published commit height. The expected reads include genesis at height 0. The integration test asks Lean to compute them on every run.

| Seed | Writes by commit | Expected historical reads |
|---|---|---|
| [inventory-stockout.bin](inventory-stockout.bin) | `[[6],[2,0],[0],[null],[null],[],[6],[6,0,6],[1],[0]]`. The last put is published at end of input. | `[null,6,0,0,null,null,null,6,6,1,0]`. Stock is explicitly zero at h2–3, the field is missing at h4–6, and a temporary zero at h8 is never visible. |
| [batched-price-corrections.bin](batched-price-corrections.bin) | `[[40],[41,43,42],[44,null,42],[42],[39,40],[],[41,43],[null]]` | `[null,40,42,42,42,40,40,43,null]`. The temporary removal at h3 preserves the published price of 42. A later correction returns to 40 before the price is withdrawn at head. |
| [override-withdrawals.bin](override-withdrawals.bin) | `[[null],[],[7],[null],[9,null],[7],[null,11],[],[null],[],[7]]` | `[null,null,null,7,null,null,7,11,11,null,null,7]`. The override returns to 7 on three separate occasions. At h5, setting and withdrawing it within one commit preserves the gap. |
| [sparse-sensor-updates.bin](sparse-sensor-updates.bin) | 36 commits. h8 writes `[20]`, h24 writes `[21]`, and h32 writes `[20]`. Every other commit is empty. | Absent at h0–7, 20 at h8–23, 21 at h24–31, and 20 at h32–36. This checks both ends of each idle interval, including the commits after the final change. |
| [busy-counter.bin](busy-counter.bin) | For h1–16, commit `h` writes `[48 + h]`. | Absent at genesis, then 49 through 64 at successive heights. Each of the 16 adjacent commits has a different expected read. |

To add a case, save the raw bytes in a descriptively named `.bin` file here and document its decoded scenario above. The test discovers the file automatically. [Replay and fuzz commands](../../README.md)
