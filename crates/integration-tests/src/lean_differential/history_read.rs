//! Single-cell historical read comparison shared by the seed test and the fuzzer.

use golemdb_api::{
    Api, ApiError, Budget, CellLimits, CellValue, CommitId, Database, Genesis, HashAlgorithm,
    OpenConfig, PricingConfig, ReadTarget, RecordKey, RecordLimits, RecordOp,
};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub const MAX_INPUT_BYTES: usize = 64;
const KEY: RecordKey = RecordKey([0x42; 32]);
const FIELD: &str = "cell";

/// One list per published commit. Some(value) is a put, None is a delete.
pub fn decode(bytes: &[u8]) -> Vec<Vec<Option<u8>>> {
    let mut commits = Vec::new();
    let mut pending = Vec::new();
    for &byte in bytes.iter().take(MAX_INPUT_BYTES) {
        match byte & 3 {
            0 => commits.push(std::mem::take(&mut pending)),
            1 => pending.push(Some(0)),
            2 => pending.push(Some(1 + (byte >> 2))),
            _ => pending.push(None),
        }
    }
    if !pending.is_empty() {
        commits.push(pending);
    }
    commits
}

pub struct HistoryOracle {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl HistoryOracle {
    fn proofs_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../proofs")
    }

    /// Check the proof and rebuild the executable if its sources changed.
    pub fn build_and_start() -> Self {
        let status = Command::new("lake")
            .args(["build", "historyOracle"])
            .current_dir(Self::proofs_dir())
            .status()
            .expect("install Lean's elan toolchain manager to run the history seed test");
        assert!(
            status.success(),
            "lake build historyOracle failed: {status}"
        );
        Self::start()
    }

    pub fn start() -> Self {
        let exe = Self::proofs_dir()
            .join(".lake/build/bin")
            .join(format!("historyOracle{}", std::env::consts::EXE_SUFFIX));
        let mut child = Command::new(exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("build the Lean oracle first: (cd proofs && lake build)");
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    pub fn compare(&mut self, bytes: &[u8]) {
        let trace = decode(bytes);
        serde_json::to_writer(&mut self.input, &trace).expect("write trace to Lean");
        self.input.write_all(b"\n").expect("terminate Lean request");
        self.input.flush().expect("flush Lean request");
        let mut line = String::new();
        self.output.read_line(&mut line).expect("read Lean result");
        let expected: Vec<Option<u8>> =
            serde_json::from_str(&line).expect("invalid or missing Lean result");
        assert_eq!(
            expected.len(),
            trace.len() + 1,
            "Lean returned the wrong number of targets"
        );

        let directory = tempfile::tempdir().expect("create temporary MDBX directory");
        let genesis = Genesis::new(
            HashAlgorithm::Keccak256,
            CellLimits {
                max_cell_name_len: 32,
                max_str_len: 64,
                max_bytes_len: 128,
            },
            RecordLimits {
                max_cells: 100,
                max_indexed_cells: 100,
            },
            None,
            PricingConfig::zero(),
        );
        let db = Database::open(directory.path(), &OpenConfig::new(genesis)).unwrap();
        let created_at = publish_trace(&db, &trace);
        for (height, value) in expected.into_iter().enumerate() {
            let target = CommitId::new(height as u64);
            let read = db.get(
                ReadTarget::Commit(target),
                RecordOp::get(KEY, Budget::Unlimited).only([FIELD]),
            );
            assert_eq!(
                read.receipt.evaluated_at,
                Some(target),
                "bytes {bytes:02x?}"
            );
            let record_exists = created_at.is_some_and(|first| first <= target);
            let actual = match (record_exists, read.result) {
                (true, Ok(record)) => record.cells.get(FIELD.as_bytes()).cloned(),
                (false, Err(ApiError::NotFound)) => None,
                (_, result) => {
                    panic!("unexpected get at height {height}: {result:?}, bytes {bytes:02x?}")
                }
            };
            let expected = value.map(|v| CellValue::from_u64(u64::from(v)));
            assert_eq!(
                actual, expected,
                "target {height}, commits {trace:?}, bytes {bytes:02x?}"
            );
        }
    }
}

/// Create the owning record in the first batch with writes so empty commits and
/// genesis keep their original heights. A delete removes only the modeled field.
fn publish_trace(db: &Database, trace: &[Vec<Option<u8>>]) -> Option<CommitId> {
    let mut created_at = None;
    for (i, writes) in trace.iter().enumerate() {
        let target = CommitId::new(i as u64 + 1);
        let branch = db.begin().unwrap();
        if created_at.is_none() && !writes.is_empty() {
            db.create(branch, RecordOp::create(KEY, Budget::Unlimited))
                .into_result()
                .unwrap();
            created_at = Some(target);
        }
        for value in writes {
            let patch = RecordOp::patch(KEY, Budget::Unlimited);
            let patch = match value {
                Some(v) => patch.field(FIELD, CellValue::from_u64(u64::from(*v))),
                None => patch.remove(FIELD),
            };
            db.patch(branch, patch).into_result().unwrap();
        }
        assert_eq!(db.commit(branch).unwrap(), target);
    }
    created_at
}

impl Drop for HistoryOracle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_INPUT_BYTES, decode};

    #[test]
    fn corpus_encoding_preserves_empty_commits_and_final_pending_writes() {
        assert!(decode(&[]).is_empty());
        assert_eq!(
            decode(&[0x01, 0x00, 0x00, 0x03, 0x06]),
            vec![vec![Some(0)], vec![], vec![None, Some(2)],]
        );
        assert_eq!(decode(&[0x02, 0x00]), vec![vec![Some(1)]]);
        assert_eq!(decode(&[0x00; MAX_INPUT_BYTES + 1]).len(), MAX_INPUT_BYTES);
    }
}
