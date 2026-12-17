//! Opening a database: genesis, config and open modes, stores, constructors, what
//! genesis writes, reopening and opening errors.
//!
//! Where the spec and the code disagree, so nothing here tests it:
//! - The shape of `Genesis`: the spec has `record_keys`, and the code has no key
//!   modes; the code also has fields the spec does not list (`record_limits`,
//!   `min_retention`, `metering`, `immutable_data`) and is `#[non_exhaustive]`, and
//!   `immutable_data` may be omitted. The spec's YAML example does not parse.
//! - `Genesis::DEV`: the code has none.
//! - The required key size: the code adds an 8-byte changeset prefix to the spec's
//!   formula, so only sizes far from the boundary are tested.
//! - `Config` and `HostCode`: the code has `OpenConfig`, which also holds
//!   `immutable_data_directory` and `pruning`, and `HostMeteringSchema`. Its
//!   `OpenMode` is not `#[non_exhaustive]`.
//! - Stores: the code has no `StoreConfig`, no store YAML and no `StoreYaml`;
//!   `Database::open` takes a path, and `open_with_options` takes `MdbxOptions`, which
//!   also has `page_size`, and whose default `max_map_size` is 1 TiB.
//! - `from_store` also requires `Clone`.
//! - The `internals` feature and `open_store`: the code has neither.
//!
//! Tested elsewhere:
//! - The `#key` cells, the `#recordKeys` bindings, `#nextRecordID` = 64 and the
//!   cells of `#roots` and `#rootIndex`: `data_model`, which also lists how
//!   `#params` differs.
//! - `genesis()` and `info()`: `api_shape`.
//! - Reopening after the database is dropped:
//!   `api_shape::only_commits_outlive_the_last_clone`.
//!
//! Not reachable through the public API:
//! - `from_store`: the `Store` trait is not exported.
//! - That `Genesis::from_yaml` and `Genesis::load` neither search for files nor read
//!   environment variables.
//! - The superblock rows, other than through `genesis_id`, and the `Unsupported*`
//!   errors.
//! - `CorruptState` and the reopening checks other than `GenesisMismatch`: they need
//!   a damaged store.
//! - "Reopening never writes": no call shows a write.
//! - One store writer for detection, validation and initialization, opening a
//!   directory at most once per process, and a second process on the same
//!   directory.
//! - When a new `max_map_size` takes effect: no call reports it.
//!
//! Not covered here:
//! - Model 1 and its weights in the two metering records, and host code
//!   (`with_host_schemas` in the code): they belong to a module for the metering
//!   administration calls, which no module tests yet.

use std::path::Path;

use golemdb_conformance::*;
use sha3::Digest;

/// `H` of the spec, computed independently of the database.
fn h(algorithm: HashAlgorithm, bytes: &[u8]) -> [u8; 32] {
    match algorithm {
        HashAlgorithm::Keccak256 => sha3::Keccak256::digest(bytes).into(),
        HashAlgorithm::Blake3 => blake3::hash(bytes).into(),
    }
}

/// The test genesis on `algorithm`.
fn genesis_on(algorithm: HashAlgorithm) -> Genesis {
    Genesis::new(
        algorithm,
        LIMITS,
        RECORD_LIMITS,
        0,
        None,
        PricingConfig::zero(),
    )
}

/// The test genesis with `limits`.
fn test_genesis_with(limits: CellLimits) -> Genesis {
    genesis(limits, PricingConfig::zero())
}

/// The test genesis: `genesis(LIMITS, PricingConfig::zero())`.
fn test_genesis() -> Genesis {
    test_genesis_with(LIMITS)
}

fn open(path: &Path, genesis: Genesis, mode: OpenMode) -> OpenResult<Database> {
    Database::open(path, &OpenConfig::new(genesis).with_mode(mode))
}

/// The info of a successful `open`.
fn info(path: &Path, genesis: Genesis, mode: OpenMode) -> OpenInfo {
    *open(path, genesis, mode).unwrap().info()
}

/// The fields after `hash_function` and `cell_limits` in the test genesis's YAML.
fn rest_yaml() -> String {
    let metering = PricingConfig::zero();
    let mut yaml = format!(
        "record_limits: {{max_cells: 32, max_indexed_cells: 24}}\nmin_retention: 0\nmetering:\n  golemdb_code_version: {}\n  host_code_version: {}\n  weights:\n",
        metering.golemdb_code_version, metering.host_code_version
    );
    for (name, weight) in &metering.weights {
        yaml += &format!("    \"{name}\": {weight}\n");
    }
    yaml
}

/// The test genesis as YAML.
fn genesis_yaml() -> String {
    format!(
        "hash_function: keccak-256\ncell_limits:\n  max_cell_name_len: 32\n  max_str_len: 64\n  max_bytes_len: 128\n{}",
        rest_yaml()
    )
}

/// "As YAML, every field is required; missing, duplicate and unknown fields are
/// rejected"
#[test]
fn genesis_yaml_rejects_missing_duplicate_and_unknown_fields() {
    let base = genesis_yaml();
    assert_eq!(Genesis::from_yaml(&base).unwrap(), test_genesis());
    assert_eq!(
        Genesis::from_yaml(&base.replace("keccak-256", "blake3")).unwrap(),
        genesis_on(HashAlgorithm::Blake3)
    );
    for (case, yaml) in [
        (
            "missing hash_function",
            base.replace("hash_function: keccak-256\n", ""),
        ),
        (
            "missing cell_limits",
            base.replace(
                "cell_limits:\n  max_cell_name_len: 32\n  max_str_len: 64\n  max_bytes_len: 128\n",
                "",
            ),
        ),
        (
            "missing a limit",
            base.replace("  max_bytes_len: 128\n", ""),
        ),
        (
            "duplicate field",
            format!("{base}hash_function: keccak-256\n"),
        ),
        (
            "duplicate limit",
            base.replace("max_str_len: 64\n", "max_str_len: 64\n  max_str_len: 64\n"),
        ),
        ("unknown field", format!("{base}extra: 1\n")),
        (
            "unknown limit",
            base.replace("max_str_len: 64\n", "max_str_len: 64\n  max_foo: 1\n"),
        ),
        // The hash is `keccak-256` or `blake3`.
        ("unknown hash", base.replace("keccak-256", "sha-256")),
        (
            "hash spelled differently",
            base.replace("keccak-256", "keccak256"),
        ),
    ] {
        assert_err!(Genesis::from_yaml(&yaml), OpenError::Yaml(_), "{case}");
    }
}

/// "`Genesis::from_yaml(&str)` parses text; `Genesis::load(path)` reads that one
/// file."
/// "| `Io` | reading a configuration file or path failed |"
#[test]
fn genesis_load_reads_that_one_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("genesis.yaml");
    std::fs::write(&path, genesis_yaml()).unwrap();
    assert_eq!(Genesis::load(&path).unwrap(), test_genesis());
    assert_err!(
        Genesis::load(dir.path().join("missing.yaml")),
        OpenError::Io(_)
    );
}

/// "| `Io` | reading a configuration file or path failed |"
#[test]
#[ignore = "a path that cannot be opened is Internal, not Io (#235)"]
fn an_unusable_path_is_io() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"").unwrap();
    assert_err!(
        open(&file, test_genesis(), OpenMode::CreateIfMissing),
        OpenError::Io(_)
    );
}

/// "`max_cell_name_len` must be positive." "A failure is `OpenError::InvalidConfig`."
#[test]
fn a_zero_name_length_is_invalid_config() {
    let dir = tempfile::tempdir().unwrap();
    let limits = CellLimits {
        max_cell_name_len: 0,
        ..LIMITS
    };
    assert_err!(
        open(dir.path(), test_genesis_with(limits), OpenMode::CreateNew),
        OpenError::InvalidConfig(_)
    );
}

/// "Required key size: … It must fit the store's maximum key."
/// "Required value size: `max(1 + max(max_bytes_len, max_str_len), 16 KiB)`. … It
/// must fit the store's maximum value."
/// "A failure is `OpenError::InvalidConfig`."
#[test]
fn limits_that_do_not_fit_the_store_are_invalid_config() {
    // One directory throughout: a failed validation leaves the store pristine, as
    // the last open shows.
    let dir = tempfile::tempdir().unwrap();
    // The first two need longer keys than MDBX allows: a long `str` term ends up in
    // an index key, and so does a long name.
    for limits in [
        CellLimits {
            max_str_len: 1 << 20,
            ..LIMITS
        },
        CellLimits {
            max_cell_name_len: 1 << 20,
            ..LIMITS
        },
        // About 4 GiB; an MDBX value holds at most about 2 GiB.
        CellLimits {
            max_bytes_len: u32::MAX,
            ..LIMITS
        },
    ] {
        assert_err!(
            open(dir.path(), test_genesis_with(limits), OpenMode::CreateNew),
            OpenError::InvalidConfig(_),
            "{limits:?}"
        );
    }
    // A 1 MiB `bytes` value fits: it needs a long value, not a long key.
    let limits = CellLimits {
        max_bytes_len: 1 << 20,
        ..LIMITS
    };
    open(dir.path(), test_genesis_with(limits), OpenMode::CreateNew).unwrap();
}

/// "| `CreateIfMissing` | write genesis, commit 0 | validate and reopen |"
/// "Config::new(genesis) sets mode = CreateIfMissing and no host code"
/// "enum OpenMode { CreateIfMissing /* default */, ExistingOnly, CreateNew }"
#[test]
fn create_if_missing_creates_then_reopens() {
    assert_eq!(OpenMode::default(), OpenMode::CreateIfMissing);
    let dir = tempfile::tempdir().unwrap();
    // A directory that does not exist yet.
    let path = dir.path().join("db");
    let config = OpenConfig::new(test_genesis());
    assert!(config.host_schemas.is_empty());
    let first = *Database::open(&path, &config).unwrap().info();
    assert!(first.created);
    assert_eq!(first.commit_id, CommitId::GENESIS);
    let again = *Database::open(&path, &config).unwrap().info();
    assert_eq!(
        again,
        OpenInfo {
            created: false,
            ..first
        }
    );
}

/// "| `ExistingOnly` | `NotInitialized` | validate and reopen |"
/// "With `ExistingOnly`, a missing directory is `NotInitialized` and nothing is
/// created. An existing empty directory is also `NotInitialized`, but MDBX has
/// created its environment files in it by then."
/// "A store is **pristine** if it has no tables and no rows."
#[test]
fn existing_only_needs_an_initialized_store() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    assert_err!(
        open(&missing, test_genesis(), OpenMode::ExistingOnly),
        OpenError::NotInitialized
    );
    assert!(!missing.exists());

    let empty = dir.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert_err!(
        open(&empty, test_genesis(), OpenMode::ExistingOnly),
        OpenError::NotInitialized
    );
    assert!(std::fs::read_dir(&empty).unwrap().next().is_some());
    // The environment files leave the store pristine.
    let created = info(&empty, test_genesis(), OpenMode::CreateNew);
    assert!(created.created);
    let reopened = info(&empty, test_genesis(), OpenMode::ExistingOnly);
    assert_eq!(
        reopened,
        OpenInfo {
            created: false,
            ..created
        }
    );
}

/// "| `CreateNew` | write genesis, commit 0 | validate, then `AlreadyInitialized` |"
#[test]
fn create_new_refuses_an_initialized_store() {
    let dir = tempfile::tempdir().unwrap();
    let created = info(dir.path(), test_genesis(), OpenMode::CreateNew);
    assert!(created.created);
    assert_eq!(created.commit_id, CommitId::GENESIS);
    assert_err!(
        open(dir.path(), test_genesis(), OpenMode::CreateNew),
        OpenError::AlreadyInitialized
    );
    // It validates first: another genesis is a mismatch.
    let other = genesis_on(HashAlgorithm::Blake3);
    assert_err!(
        open(dir.path(), other, OpenMode::CreateNew),
        OpenError::GenesisMismatch
    );
}

/// "Reopening never writes. It checks:" … "`hash_fn` and `genesis_id` against the
/// supplied genesis (`GenesisMismatch`);"
#[test]
fn reopening_with_another_genesis_is_genesis_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    open(dir.path(), test_genesis(), OpenMode::CreateNew).unwrap();
    let mut priced = PricingConfig::zero();
    *priced.weights.values_mut().next().unwrap() = 1;
    for other in [
        genesis_on(HashAlgorithm::Blake3),
        test_genesis_with(CellLimits {
            max_cell_name_len: 31,
            ..LIMITS
        }),
        test_genesis_with(CellLimits {
            max_str_len: 65,
            ..LIMITS
        }),
        test_genesis_with(CellLimits {
            max_bytes_len: 127,
            ..LIMITS
        }),
        Genesis::new(
            HashAlgorithm::Keccak256,
            LIMITS,
            RecordLimits {
                max_cells: 33,
                ..RECORD_LIMITS
            },
            0,
            None,
            PricingConfig::zero(),
        ),
        Genesis::new(
            HashAlgorithm::Keccak256,
            LIMITS,
            RECORD_LIMITS,
            1,
            None,
            PricingConfig::zero(),
        ),
        genesis(LIMITS, priced),
    ] {
        for mode in [OpenMode::CreateIfMissing, OpenMode::ExistingOnly] {
            assert_err!(
                open(dir.path(), other.clone(), mode),
                OpenError::GenesisMismatch,
                "{other:?} {mode:?}"
            );
        }
    }
    // The store is unharmed.
    open(dir.path(), test_genesis(), OpenMode::ExistingOnly).unwrap();
}

/// "| `Database::open_memory(&Genesis)` | A fresh in-memory database, for tests.
/// Takes no mode: every call starts empty. |"
#[test]
fn open_memory_starts_empty_every_time() {
    let first = Database::open_memory(&test_genesis()).unwrap();
    let branch = first.begin().unwrap();
    first
        .create(branch, RecordOp::create(key(1), B))
        .result
        .unwrap();
    first.commit(branch).unwrap();

    let fresh = Database::open_memory(&test_genesis()).unwrap();
    assert!(fresh.info().created);
    assert_eq!(fresh.head().unwrap(), CommitId::GENESIS);
    assert_err!(
        fresh.get(ReadTarget::Head, RecordOp::get(key(1), B)).result,
        ApiError::NotFound
    );
}

/// "`head = (0, StateRoot, IndexRoot)` with `IndexRoot = H("")`, the empty root,
/// since no genesis cell is indexed."
#[test]
fn the_genesis_index_root_is_the_empty_root() {
    for algorithm in [HashAlgorithm::Keccak256, HashAlgorithm::Blake3] {
        let dir = tempfile::tempdir().unwrap();
        let info = info(dir.path(), genesis_on(algorithm), OpenMode::CreateNew);
        assert_eq!(info.commit_id, CommitId::GENESIS, "{algorithm:?}");
        assert_eq!(info.index_root, h(algorithm, b""), "{algorithm:?}");
    }
}

/// "genesis_id = H( "golemdb/genesis/v1" ‖ 0x00 ‖ format: u32 ‖ hash_id: u16 ‖
/// roaring: u16 ‖ cell count: u32 ‖ for each genesis cell in key order: len(key):
/// u32 ‖ key ‖ len(value): u32 ‖ value )"
/// "All integers are big-endian. `key` is `recordID: u64 ‖ name`; `value` is the
/// encoded cell (type tag ‖ payload)."
/// "`format` = 2 (`u32` BE), `hash_fn` (`u16` BE: 1 Keccak-256, 2 Blake3),
/// `roaring` = 1 (`u16` BE)"
///
/// The genesis cells are those of the reserved records at commit 0, as read.
#[test]
fn genesis_id_follows_the_formula() {
    for (algorithm, hash_id) in [(HashAlgorithm::Keccak256, 1u16), (HashAlgorithm::Blake3, 2)] {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), genesis_on(algorithm), OpenMode::CreateNew).unwrap();
        let read = |k| {
            db.get(ReadTarget::Commit(CommitId::GENESIS), RecordOp::get(k, B))
                .result
                .unwrap()
        };
        // Every record `#recordKeys` binds, at its ID.
        let bindings = read(reserved_key("#recordKeys"));
        let mut genesis_cells = Vec::new();
        for (bound, id) in cells(&bindings) {
            if bound == b"#key" {
                continue;
            }
            let id = id.as_u64().unwrap();
            let record = read(RecordKey(bound.try_into().unwrap()));
            for (cell, value) in cells(&record) {
                let key = [&id.to_be_bytes()[..], cell].concat();
                genesis_cells.push((key, value.encoded_bytes().to_vec()));
            }
        }
        genesis_cells.sort();

        let mut bytes = b"golemdb/genesis/v1\0".to_vec();
        bytes.extend_from_slice(&2u32.to_be_bytes());
        bytes.extend_from_slice(&hash_id.to_be_bytes());
        bytes.extend_from_slice(&1u16.to_be_bytes());
        bytes.extend_from_slice(&(genesis_cells.len() as u32).to_be_bytes());
        let mut put = |part: &[u8]| {
            bytes.extend_from_slice(&(part.len() as u32).to_be_bytes());
            bytes.extend_from_slice(part);
        };
        for (key, value) in &genesis_cells {
            put(key);
            put(value);
        }
        assert_eq!(db.info().genesis_id, h(algorithm, &bytes), "{algorithm:?}");
    }
}

/// "YAML formatting and field order do not affect the identity."
#[test]
fn yaml_formatting_does_not_affect_the_identity() {
    // The identity is computed from a `Genesis`, so an equal one is enough.
    let rest = rest_yaml();
    let flow = format!(
        "cell_limits: {{max_bytes_len: 128, max_str_len: 64, max_cell_name_len: 32}}  # same\nhash_function: \"keccak-256\"\n{rest}"
    );
    assert_eq!(Genesis::from_yaml(&flow).unwrap(), test_genesis());
}

/// "Store settings are local to a node, may change between restarts, and are never
/// part of the genesis identity."
#[test]
fn genesis_is_the_same_on_every_store() {
    let memory = *Database::open_memory(&test_genesis()).unwrap().info();
    let dir = tempfile::tempdir().unwrap();
    let mdbx = info(dir.path(), test_genesis(), OpenMode::CreateNew);
    assert_eq!(mdbx, memory);
    let options = MdbxOptions {
        page_size: 16 * 1024,
        ..MdbxOptions::default()
    };
    let other = tempfile::tempdir().unwrap();
    let mdbx_options = *Database::open_with_options(
        other.path(),
        &OpenConfig::new(test_genesis()).with_mode(OpenMode::CreateNew),
        options,
    )
    .unwrap()
    .info();
    assert_eq!(mdbx_options, memory);
    // A restart with other settings reopens the same database.
    let options = MdbxOptions {
        max_map_size: 1 << 32,
        ..MdbxOptions::default()
    };
    let reopened = *Database::open_with_options(
        dir.path(),
        &OpenConfig::new(test_genesis()).with_mode(OpenMode::ExistingOnly),
        options,
    )
    .unwrap()
    .info();
    assert_eq!(
        reopened,
        OpenInfo {
            created: false,
            ..memory
        }
    );
}
