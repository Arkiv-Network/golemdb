#![no_main]

use golemdb_integration_tests::lean_differential::history_read::HistoryOracle;
use libfuzzer_sys::fuzz_target;
use std::cell::RefCell;

thread_local! {
    static ORACLE: RefCell<HistoryOracle> = RefCell::new(HistoryOracle::start());
}

fuzz_target!(|bytes: &[u8]| {
    ORACLE.with_borrow_mut(|oracle| oracle.compare(bytes));
});
