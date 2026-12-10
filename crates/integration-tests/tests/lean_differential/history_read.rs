use golemdb_integration_tests::lean_differential::history_read::{HistoryOracle, MAX_INPUT_BYTES};
use std::{fs, io, path::Path};

#[test]
fn history_read_parity_on_seed_corpus() -> io::Result<()> {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/history_read_parity");
    let mut seeds = fs::read_dir(corpus)?
        .map(|entry| entry.map(|file| file.path()))
        .collect::<io::Result<Vec<_>>>()?;
    seeds.retain(|path| path.extension().is_some_and(|ext| ext == "bin"));
    seeds.sort();
    assert!(
        !seeds.is_empty(),
        "the history seed corpus must contain inputs"
    );

    let mut oracle = HistoryOracle::build_and_start();
    for seed in seeds {
        eprintln!("Replaying {}", seed.display());
        let bytes = fs::read(seed)?;
        assert!(
            bytes.len() <= MAX_INPUT_BYTES,
            "seed exceeds the decoder limit"
        );
        oracle.compare(&bytes);
    }
    Ok(())
}
