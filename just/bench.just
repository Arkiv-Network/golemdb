# Runs integration benchmark suites (write, query, index)
[group('bench')]
[arg("args", long)]
bench suites="write query" args="":
  cargo bench -p golemdb-bench {{prepend("--bench ", suites)}} {{args}}

# Builds the load benchmarks (crates/bench/README.md)
[group('bench')]
load_bench_build:
  cargo build --release -q -p golemdb-bench

# Runs one load benchmark scenario: a name under crates/bench/load/scenarios, or a path to a .toml file
[group('bench')]
load_bench scenario out=("target/bench-out/" + file_stem(scenario)) db_dir="target/bench-db": load_bench_build
  #!/bin/sh
  set -eu
  scenario={{quote(scenario)}}
  [ -f "$scenario" ] || scenario=crates/bench/load/scenarios/$scenario.toml
  [ -f "$scenario" ] || { echo "no such scenario: $scenario" >&2; exit 2; }
  target/release/golemdb-bench "$scenario" --out {{quote(out)}} --db-dir {{quote(db_dir)}}

# Builds the Criterion suites
[group('bench')]
criterion_bench_build:
  cargo bench -q -p golemdb-bench --no-run

# Runs one Criterion suite for a benchmark runner: its times and storage counters go to <out>/summary.json,
# and Criterion's own files for the run are dropped
[group('bench')]
criterion_bench suite out db_dir="":
  mkdir -p {{quote(out)}}
  BENCH_SUMMARY_JSON={{quote(absolute_path(out) / "summary.json")}} CRITERION_HOME={{quote(absolute_path(out) / "criterion")}} cargo bench -q -p golemdb-bench --bench {{quote(suite)}}
  rm -rf {{quote(absolute_path(out) / "criterion")}}
