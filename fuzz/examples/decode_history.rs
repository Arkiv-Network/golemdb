use golemdb_integration_tests::lean_differential::history_read::decode;
use std::{env, fs, io};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = env::args_os().nth(1).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "expected a binary input file")
    })?;
    let trace = decode(&fs::read(path)?);
    println!("{}", serde_json::to_string(&trace)?);
    Ok(())
}
