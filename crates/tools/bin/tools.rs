//! Offline tools for a closed MDBX database.

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{Parser, Subcommand};
use golemdb_pruning::{PruningConfig, SegmentRetention};
use golemdb_storage_mdbx::{MdbxOptions, MdbxStore};
use golemdb_tools::prune::{PruneOptions, prune};

#[derive(Parser)]
#[command(name = "golemdb-tools")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Prune a closed MDBX database's tries and immutable data to their
    /// retention windows and its history as the node would, then compact it. A killed run leaves a `prune-*`
    /// folder to delete.
    Prune(PruneArgs),
}

#[derive(clap::Args)]
struct PruneArgs {
    /// The store's directory.
    store: PathBuf,
    /// Commits before the head whose roots and history are kept.
    #[arg(long, value_name = "COMMITS")]
    retention_window: u64,
    /// An immutable-data segment's retention: commits before the head, or
    /// `all`. Needed for every segment the store declares.
    #[arg(long, value_name = "NAME=COMMITS|all", value_parser = segment_retention)]
    segment_retention: Vec<(String, SegmentRetention)>,
    /// The immutable-data directory, if not the store's `immutable-data`.
    #[arg(long, value_name = "DIR")]
    immutable_data: Option<PathBuf>,
    /// Skip compacting, which needs free space for a copy of the data file.
    #[arg(long)]
    no_compact: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let result = match args.command {
        Command::Prune(args) => run_prune(args),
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
    let data = path.join("mdbx.dat");
    if !data.is_file() {
        return Err(format!("no store at {}", path.display()).into());
    }
    let mut config = PruningConfig::new(args.retention_window);
    for (name, retention) in args.segment_retention {
        if config.segment_retentions().any(|(set, _)| set == name) {
            return Err(format!("--segment-retention {name} is given twice").into());
        }
        config = config.with_segment_retention(name, retention);
    }
    let directory = (args.immutable_data).unwrap_or_else(|| path.join("immutable-data"));
    // On the store's file system, for the rename.
    let scratch = tempfile::Builder::new()
        .prefix("prune-")
        .tempdir_in(&path)?;
    // Room for the deletes' copy-on-write; only address space is reserved.
    let defaults = MdbxOptions::default();
    let size = usize::try_from(std::fs::metadata(&data)?.len())?;
    let options = MdbxOptions {
        exclusive: true,
        max_map_size: defaults.max_map_size.max(size.saturating_mul(2)),
        ..defaults
    };
    let store = MdbxStore::open_with_options(&path, options)?;

    let marks = scratch.path().join("marks");
    let options = PruneOptions::new(config).immutable_data(directory);
    let report = prune(&store, &MdbxStore::open(&marks)?, options)?;
    // Closed above; frees its space before the copy.
    std::fs::remove_dir_all(&marks)?;
    let tries = report.tries;
    println!(
        "head {}, roots kept from {}: {} trie rows kept, {} listed as stale, {} deleted",
        report.head, tries.earliest, tries.kept, tries.listed, tries.deleted
    );
    println!("history kept from {}", report.history_floor);
    for segment in &report.segments {
        println!(
            "segment {} kept from {}: {} key and range rows deleted",
            segment.name, segment.floor, segment.pruned
        );
    }
    if !report.segments.is_empty() {
        println!("{} immutable-data files deleted", report.files);
    }
    if args.no_compact {
        return Ok(());
    }

    // Locked from copy to rename.
    let copy = scratch.path().join("mdbx.dat");
    store.copy_compact(&copy)?;
    keep_access(&data, &copy)?;
    std::fs::rename(&copy, &data)?;
    let after = std::fs::metadata(&data)?.len();
    println!("data file compacted from {size} to {after} bytes");
    Ok(())
}

fn segment_retention(arg: &str) -> Result<(String, SegmentRetention), String> {
    let (name, retention) = (arg.split_once('=')).ok_or("expected NAME=COMMITS or NAME=all")?;
    let retention = match retention {
        "all" => SegmentRetention::All,
        commits => SegmentRetention::Window(
            commits
                .parse()
                .map_err(|error| format!("{commits}: {error}"))?,
        ),
    };
    Ok((name.to_owned(), retention))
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
