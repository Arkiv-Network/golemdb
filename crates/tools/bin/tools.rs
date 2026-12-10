//! Offline tools for a closed MDBX database.

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{Parser, Subcommand};
use golemdb_pruning::PruningConfig;
use golemdb_storage_mdbx::{MdbxOptions, MdbxStore};
use golemdb_tools::{
    prune::{PruneOptions, prune},
    verify::verify,
};

#[derive(Parser)]
#[command(name = "golemdb-tools")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Prune a closed MDBX database to `--retention-window`, then compact it.
    /// A killed run leaves a `prune-*` folder to delete.
    Prune(PruneArgs),
    /// Check a closed MDBX database's head: its tries, and its cells and index
    /// against them. Tries and tables only, not every check opening makes.
    Verify(VerifyArgs),
}

#[derive(clap::Args)]
struct PruneArgs {
    /// The store's directory.
    store: PathBuf,
    /// Commits before the head whose roots are kept.
    #[arg(long, value_name = "COMMITS")]
    retention_window: u64,
    /// Skip compacting, which needs free space for a copy of the data file.
    #[arg(long)]
    no_compact: bool,
}

#[derive(clap::Args)]
struct VerifyArgs {
    /// The store's directory.
    store: PathBuf,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let result = match args.command {
        Command::Prune(args) => run_prune(args),
        Command::Verify(args) => run_verify(args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("golemdb-tools: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_prune(args: PruneArgs) -> Result<(), Box<dyn Error>> {
    let path = args.store;
    let data = data_file(&path)?;
    let size = usize::try_from(std::fs::metadata(&data)?.len())?;
    // Room for the deletes' copy-on-write; only address space is reserved.
    let store = open_exclusive(&path, size.saturating_mul(2))?;
    // On the store's file system, for the rename.
    let scratch = tempfile::Builder::new()
        .prefix("prune-")
        .tempdir_in(&path)?;

    let options = PruneOptions::new(PruningConfig::new(args.retention_window));
    let marks = scratch.path().join("marks");
    let report = prune(&store, &MdbxStore::open(&marks)?, options)?;
    // Closed above; frees its space before the copy.
    std::fs::remove_dir_all(&marks)?;
    println!(
        "head {}, roots kept from {}: {} trie rows kept, {} listed as stale, {} deleted",
        report.head, report.earliest, report.kept, report.listed, report.deleted
    );
    if args.no_compact {
        return Ok(());
    }

    // Locked from copy to rename.
    let copy = scratch.path().join("mdbx.dat");
    let before = std::fs::metadata(&data)?.len();
    store.copy_compact(&copy)?;
    keep_access(&data, &copy)?;
    std::fs::rename(&copy, &data)?;
    let after = std::fs::metadata(&data)?.len();
    println!("data file compacted from {before} to {after} bytes");
    Ok(())
}

fn run_verify(args: VerifyArgs) -> Result<(), Box<dyn Error>> {
    let size = usize::try_from(std::fs::metadata(data_file(&args.store)?)?.len())?;
    let head = verify(&open_exclusive(&args.store, size)?)?;
    println!("head {head} verified");
    Ok(())
}

fn data_file(store: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let data = store.join("mdbx.dat");
    if !data.is_file() {
        return Err(format!("no store at {}", store.display()).into());
    }
    Ok(data)
}

/// Open the store at `path`, failing while anything else has it open.
fn open_exclusive(path: &Path, max_map_size: usize) -> Result<MdbxStore, Box<dyn Error>> {
    let defaults = MdbxOptions::default();
    let options = MdbxOptions {
        exclusive: true,
        max_map_size: defaults.max_map_size.max(max_map_size),
        ..defaults
    };
    Ok(MdbxStore::open_with_options(path, options)?)
}

fn keep_access(data: &Path, copy: &Path) -> std::io::Result<()> {
    let metadata = std::fs::metadata(data)?;
    std::fs::set_permissions(copy, metadata.permissions())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let current = std::fs::metadata(copy)?;
        if (current.uid(), current.gid()) != (metadata.uid(), metadata.gid()) {
            std::os::unix::fs::chown(copy, Some(metadata.uid()), Some(metadata.gid()))?;
        }
    }
    Ok(())
}
