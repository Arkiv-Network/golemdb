# Running the golemDB history differential fuzzer

The seed test and the `history_read_parity` fuzz target ask the same question. After publishing these commits, does golemDB return the same historical cell value as Lean at every height from genesis to head? Rust opens a fresh temporary MDBX database for each input, publishes writes through the public record API, and requests the field with `Api::get(ReadTarget::Commit(height), …)`. A compiled Lean worker serves multiple inputs and computes each answer from an initially absent cell. It imports the existing proof and calls its forward replay function. [Rust comparison](../crates/integration-tests/src/lean_differential/history_read.rs) · [Lean oracle](../proofs/History/ReadOracle.lean) · [Theorem](../proofs/History/Read.lean)

To replay the fixed seeds on the repository Rust toolchain, install elan so that `lake` is on your path. From the repository root run:

```sh
cargo test -p golemdb-integration-tests --test lean_differential
```

The test builds the pinned Lean oracle and reads the seed files directly. The ordinary workspace test suite also runs it. The remaining sections cover the optional exploration workflow.

## What survives a restart?

| Item | What to keep |
|---|---|
| Hand-written seeds | Keep the named byte files in [seeds/history_read_parity](seeds/history_read_parity/). The deterministic test reads every `.bin` file in this directory. |
| Working corpus | Keep the files in `fuzz/corpus/history_read_parity/` across runs. libFuzzer replays them at startup and mutates interesting inputs. New coverage or other instrumented features can earn an input a place in the corpus. |
| Failure artifacts | Keep the exact failing bytes and the build revision. Minimize the input and keep a readable regression case once its cause is understood. |
| Random seed | The optional numeric `-seed=42` selects mutation choices. Replaying a particular failure requires just its input file and the matching target, independent of the random seed. |

A new process starts its execution counter again and reconstructs its active corpus. It can select fewer active entries than there are files on disk. A persistent local folder suffices on a laptop. On an ephemeral CI runner, restore the previous corpus before launching and upload the updated corpus and any failure artifacts afterwards.

## 1. Decode a seed and mutate it

Each byte is one instruction, so inserting a single byte can change the writes within a commit. The commands below use the decoder’s 64-byte limit. The byte format and the decoded contents of every named seed are documented together. [History input format and seed cases](seeds/history_read_parity/README.md)

Start with `01 00 06 00`. It publishes `put(0)` at commit 1 and `put(2)` at commit 2. Now insert `02` before `06`. The new bytes are `01 00 02 06 00`.

| Height | Original writes | Mutated writes | Lean's expected read in both cases |
|---|---|---|---|
| 0 | Genesis | Genesis | absent |
| 1 | put 0 | put 0 | 0 |
| 2 | put 2 | put 1, put 2 | 2 |

The answer at height 1 is the revealing read. Rust receives both individual writes at height 2 and builds its own pre-image. If it saved the intermediate value 1, the comparison would report Rust returning 1 at height 1 while Lean expected 0. The comparison runs whether or not this particular mutation increases coverage.

## 2. Build the target and seed the corpus

Run these commands from the repository root. The fuzz package has its own Cargo workspace. It uses Rust nightly for cargo-fuzz instrumentation. Lake picks up the pinned Lean toolchain in `proofs/`. The Rust build needs the same native compiler and libclang as golemDB.

```sh
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz --locked
(cd proofs && lake build)
cargo +nightly fuzz list
python3 fuzz/history_seeds.py
```

The last command copies the versioned seeds into the working directory. Repeating it restores the named seeds and preserves other discoveries. To inspect the bytes, decoded operations, and expected results of the same seed, run:

```sh
input=fuzz/corpus/history_read_parity/overwrite-twice
od -An -tx1 "$input"
cargo run --quiet --manifest-path fuzz/Cargo.toml --example decode_history -- "$input"
cargo run --quiet --manifest-path fuzz/Cargo.toml --example decode_history -- "$input" \
  | proofs/.lake/build/bin/historyOracle
```

The three outputs are `01 00 02 06 00`, `[[0],[1,2]]`, and `[null,0,2]`. On the wire, an inner list holds the writes of one commit, `null` inside it means delete, and `null` in the answer means the cell is absent. The Rust target sends this same decoded input to Lean. The only shared logic is the byte decoder and wire format.

## 3. Run, stop, resume, replay

```sh
# One exact input. This exercises the comparison with no new mutations.
cargo +nightly fuzz run history_read_parity "$input"

# A one-minute campaign including its initialization.
cargo +nightly fuzz run history_read_parity -- -max_total_time=60 -max_len=64

# Later, reuse the default corpus and explore it for 30 minutes.
cargo +nightly fuzz run history_read_parity -- -max_total_time=1800 -max_len=64

# Or bound the number of executions and choose the mutation seed.
cargo +nightly fuzz run history_read_parity -- -runs=1000 -seed=42 -max_len=64
```

Passing a directory enables exploration. Passing a single file replays that input. Existing corpus files are loaded automatically when using the default directory. Stop manually with Ctrl-C or let the budget expire. New discoveries are written as the campaign runs. Two campaigns with the same numeric seed can still differ if their starting corpora or builds differ.

## 4. Read the output

These two runs used the earlier in-memory cell reader and an instrumented Rust build linked directly against LLVM libFuzzer. The counts below describe that earlier target. The Rust nightly and cargo-fuzz launcher were unavailable on the machine used for these runs.

| Campaign | Files found at startup | Executions including initialization | Active entries at finish | Disagreements |
|---|---:|---:|---:|---:|
| First, mutation seed 42 | 8 | 100 | 46 | 0 |
| Second, same directory, mutation seed 43 | 46 | 200 | 64 | 0 |

From the first run:

```text
#9   INITED cov: 8800 ft: 18230 corp: 8/30b
#12  NEW    cov: 8804 ft: 18625 corp: 11/38b
#100 DONE   cov: 8816 ft: 19780 corp: 46/194b
```

`#100` is the run counter. `cov` counts instrumented coverage edges and `ft` counts feedback features. `corp: 46/194b` means 46 active inputs totaling 194 bytes. `exec/s` is throughput. These numbers depend on the build and can include code outside the history resolver. The corpus stores raw inputs. One actual saved mutation was `f8 24 ff fa`: two empty commits, then a delete and a put of 63 in the final commit. Its expected historical reads are `[null,null,null,63]`.

For source-level coverage, install the matching LLVM tools with `rustup component add --toolchain nightly llvm-tools-preview`, then run `cargo +nightly fuzz coverage history_read_parity`. This replays the saved corpus and generates a profile. Inspect coverage alongside behavior such as first creation, same-commit overwrite, an empty interval, returning a pre-image of absence, and live fallback. [Coverage reporting](https://rust-fuzz.github.io/book/cargo-fuzz/coverage.html)

## 5. How many inputs?

Start with the versioned seeds. They include minimal edge cases and longer timelines with sparse or frequent updates. Keep the 256 exhaustive four-commit pilot traces as a separate deterministic baseline if running that check. Give the first exploratory campaign a 30-minute budget. Track executions per second, total executions, features gained, and which history cases were exercised. An execution checks up to 65 target heights in this byte format. There is no required corpus size or meaningful universal target for total executions.

If a run produces thousands of inputs but seldom changes the same cell twice in one commit, improve the seeds or generator. If replaying the growing corpus slows CI, keep fixed regressions on every PR, and minimize a copy of the working corpus with `cargo fuzz cmin` for routine coverage replay. The versioned seed files and confirmed regressions should outlive corpus minimization.

## 6. Reproduce a disagreement

The target prints the first mismatching height, the bytes, the decoded commits, the Rust result (left), and the Lean result (right). Keep the path emitted by the fuzzer, usually under `fuzz/artifacts/history_read_parity/`. Use the real path in place of the placeholder below:

```sh
failure=fuzz/artifacts/history_read_parity/crash-REPLACE_WITH_PRINTED_HASH
cargo +nightly fuzz run history_read_parity "$failure"
cargo +nightly fuzz tmin history_read_parity "$failure"
cargo run --quiet --manifest-path fuzz/Cargo.toml --example decode_history -- "$failure"
```

Replay the minimized file reported by `tmin` and check that it produces the same disagreement. Save the original, the minimized trace, and the revision used to build both implementations. An oracle startup or protocol error, such as a missing executable, is a harness failure and should be diagnosed separately from a historical-value mismatch.

[cargo-fuzz commands](https://github.com/rust-fuzz/cargo-fuzz) · [libFuzzer corpus, options, and output](https://llvm.org/docs/LibFuzzer.html)
