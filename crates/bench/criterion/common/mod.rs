//! Setup shared by the benchmarks.

use std::path::Path;
use std::sync::Mutex;
use std::{env, fs};

use criterion::Criterion;
use golemdb_api::{
    Budget, CellLimits, Genesis, HashAlgorithm, OpenConfig, PricingConfig, PruningConfig,
    RecordKey, RecordLimits,
};
use serde_json::{Value, json};
use tempfile::TempDir;

/// Benchmarks measure the work itself, so operations are never cut short by gas.
pub const BUDGET: Budget = Budget::Unlimited;

/// On a real disk, unlike `/tmp`, which is often RAM-backed and hides writes.
const TMP: &str = env!("CARGO_TARGET_TMPDIR");

/// Commits kept readable in every benchmark database.
pub const RETENTION: PruningConfig = PruningConfig::new(100);

/// Keccak-256 with limits that fit every benchmark, pruning to [`RETENTION`].
pub fn config() -> OpenConfig {
    let cells = CellLimits {
        max_cell_name_len: 32,
        max_str_len: 128,
        max_bytes_len: 128 * 1024,
    };
    let records = RecordLimits {
        max_cells: 16,
        max_indexed_cells: 16,
    };
    let no_immutable_data = None;
    OpenConfig::new(Genesis::new(
        HashAlgorithm::Keccak256,
        cells,
        records,
        0,
        no_immutable_data,
        PricingConfig::zero(),
    ))
    .with_pruning(RETENTION)
}

/// A temporary directory under [`TMP`].
pub fn bench_dir() -> TempDir {
    tempfile::Builder::new()
        .prefix("golemdb-bench-")
        .tempdir_in(TMP)
        .unwrap()
}

/// Bit-reversed, so consecutive records get keys far apart, as hashes would.
pub fn key(n: u64) -> RecordKey {
    let mut key = [0; 32];
    key[..8].copy_from_slice(&n.reverse_bits().to_be_bytes());
    RecordKey(key)
}

/// Numbers a benchmark adds to its summary besides Criterion's times.
static RECORDED: Mutex<Vec<Value>> = Mutex::new(Vec::new());

fn metric(name: &str, value: f64, unit: &str) -> Value {
    json!({ "name": name, "value": value, "unit": unit })
}

/// Adds a number that is not a time to the summary [`finish`] writes.
#[allow(dead_code)] // Not every suite has such numbers.
pub fn record(name: &str, value: f64, unit: &str) {
    RECORDED.lock().unwrap().push(metric(name, value, unit));
}

/// Ends a suite, in place of `criterion_main!`. With `BENCH_SUMMARY_JSON` set,
/// writes there what a benchmark runner compares, in the format of the load
/// benchmarks' `summary.json`: the median time of every benchmark found in
/// `CRITERION_HOME`, which must then be a folder holding only this run, and
/// the [`record`]ed numbers.
pub fn finish(suite: &str) {
    Criterion::default().configure_from_args().final_summary();
    let Ok(path) = env::var("BENCH_SUMMARY_JSON") else {
        return;
    };
    let home = env::var("CRITERION_HOME").expect("BENCH_SUMMARY_JSON needs CRITERION_HOME");
    let mut metrics = Vec::new();
    times(Path::new(&home), &mut metrics);
    metrics.append(&mut RECORDED.lock().unwrap());
    let summary = json!({ "schema": 1, "scenario": suite, "metrics": metrics });
    fs::write(path, summary.to_string()).unwrap();
}

/// Criterion keeps each benchmark's latest result in `<benchmark>/new`.
fn times(dir: &Path, metrics: &mut Vec<Value>) {
    let read = |file: &str| -> Option<Value> {
        serde_json::from_slice(&fs::read(dir.join("new").join(file)).ok()?).ok()
    };
    if let (Some(benchmark), Some(estimates)) = (read("benchmark.json"), read("estimates.json")) {
        let name = benchmark["full_id"].as_str().unwrap();
        let median = estimates["median"]["point_estimate"].as_f64().unwrap();
        metrics.push(metric(name, median, "ns"));
        return;
    }
    // No folder at all when nothing was measured, as with `--test`.
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut folders: Vec<_> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    folders.sort();
    for folder in folders {
        times(&folder, metrics);
    }
}
