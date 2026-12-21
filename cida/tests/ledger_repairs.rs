//! Ledger defects found by an independent read of the engine's core. Each test states the wanted
//! behaviour and failed before its repair.

use cida::ledger::Ledger;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static DIRS: AtomicUsize = AtomicUsize::new(0);

fn dir(label: &str) -> PathBuf {
    let n = DIRS.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("cida-repairs-{}-{label}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).expect("temp dir");
    d
}

#[test]
fn compaction_failure_does_not_fail_a_durable_write() {
    let d = dir("compaction-failure");
    let l = Ledger::open(&d).with_compact_threshold(1);
    // A directory where the temporary snapshot goes: compaction cannot create its file.
    fs::create_dir_all(d.join(format!("ledger.snap.json.tmp.{}", std::process::id()))).unwrap();
    let written = l.add_order("o/r", "t", Some("ord-x"), 1);
    assert!(l.get("ord-x").unwrap().is_some(), "the write is durable");
    assert!(
        written.is_ok(),
        "so the caller is not told it failed: {written:?}"
    );
}
