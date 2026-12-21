mod common;

use common::{ROUNDS, SUPERBLOCK, history};
use golemdb_api::ROARING;
use golemdb_cells::{CellError, CellType, CellValue, CellValueRef, tables::CELL};
use golemdb_index::{IndexError, tables::INDEX};
use golemdb_storage::{MemoryStore, ReadCursor, ReadTransaction, Store, Table, WriteTransaction};
use golemdb_storage_mdbx::MdbxStore;
use golemdb_tools::{
    SuperblockError,
    verify::{VerifyError, verify},
};

fn first_row(store: &impl Store, table: Table) -> (Vec<u8>, Vec<u8>) {
    let read = store.begin_read().unwrap();
    read.cursor(table, b"").unwrap().next().unwrap().unwrap()
}

#[test]
fn a_built_store_verifies() {
    let store = MemoryStore::new();
    history(&store, 1, |_| Some(3));
    assert_eq!(verify(&store).unwrap(), ROUNDS);
}

/// A different value for the store's first cell.
fn other_value() -> Vec<u8> {
    let value: CellValue = CellValueRef::new(CellType::Str, b"x", false)
        .unwrap()
        .into();
    value.encoded_bytes().to_vec()
}

type Row = (Vec<u8>, Option<Vec<u8>>);

#[test]
fn a_row_off_the_head_roots_is_refused() {
    // `edit` maps the table's first row to the row to write; `None` deletes it.
    let tamper = |table: Table, edit: &dyn Fn(Vec<u8>, Vec<u8>) -> Row| {
        let store = MemoryStore::new();
        history(&store, 2, |_| None);
        let (key, value) = first_row(&store, table);
        let mut tx = store.begin_write().unwrap();
        match edit(key, value) {
            (key, Some(value)) => tx.put(table, &key, &value).unwrap(),
            (key, None) => assert!(tx.delete(table, &key).unwrap()),
        }
        tx.commit().unwrap();
        verify(&store)
    };
    let changed = tamper(CELL, &|key, _| (key, Some(other_value())));
    assert!(matches!(
        changed,
        Err(VerifyError::Cells(CellError::RootMismatch))
    ));
    let stray = tamper(CELL, &|mut key, value| {
        key.push(b'x');
        (key, Some(value))
    });
    assert!(matches!(
        stray,
        Err(VerifyError::Cells(CellError::RootMismatch))
    ));
    let missing = tamper(INDEX, &|key, _| (key, None));
    assert!(matches!(
        missing,
        Err(VerifyError::Index(IndexError::RootMismatch))
    ));
}

#[test]
fn another_container_codec_is_refused() {
    let store = MemoryStore::new();
    history(&store, 4, |_| None);
    let mut tx = store.begin_write().unwrap();
    tx.put(SUPERBLOCK, b"roaring", &(ROARING + 1).to_be_bytes())
        .unwrap();
    tx.commit().unwrap();
    assert!(matches!(
        verify(&store),
        Err(VerifyError::Superblock(SuperblockError::Roaring(_)))
    ));
}

#[test]
fn the_binary_verifies_a_closed_store_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store");
    let store = MdbxStore::open(&path).unwrap();
    history(&store, 3, |_| None);
    let run = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_golemdb-tools"))
            .arg("verify")
            .arg(&path)
            .output()
            .unwrap()
    };
    assert!(!run().status.success(), "ran while the store was open");
    let (key, _) = first_row(&store, CELL);
    drop(store);

    let output = run();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), format!("head {ROUNDS} verified"));

    let store = MdbxStore::open(&path).unwrap();
    let mut tx = store.begin_write().unwrap();
    tx.put(CELL, &key, &other_value()).unwrap();
    tx.commit().unwrap();
    drop(store);
    let output = run();
    assert!(!output.status.success(), "a tampered store verified");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&CellError::RootMismatch.to_string()),
        "{stderr}"
    );
}
