//! Ledger defects found by an independent read of the engine's core. Each test states the wanted
//! behaviour and failed before its repair.

use cida::ledger::store::load_store;
use cida::ledger::Ledger;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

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

#[test]
fn reader_beside_compaction_sees_every_write() {
    let d = dir("reader-beside-compaction");
    let l = Ledger::open(&d).with_compact_threshold(2);
    for _ in 0..200 {
        l.add_order("o/r", "t", None, 1).unwrap();
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (stopped, watched) = (stop.clone(), d.clone());
    let reader = std::thread::spawn(move || {
        let (mut reads, mut back, mut errors, mut last) = (0u64, 0u64, 0u64, 0u64);
        let mut message = String::new();
        while !stopped.load(Ordering::Relaxed) {
            reads += 1;
            match load_store(&watched) {
                Ok(s) => {
                    back += u64::from(s.state.seq < last);
                    last = last.max(s.state.seq);
                }
                Err(e) => {
                    errors += 1;
                    message = e.to_string();
                }
            }
        }
        (reads, back, errors, message)
    });
    for _ in 0..600 {
        l.add_order("o/r", "t", None, 1).unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let (reads, back, errors, message) = reader.join().unwrap();
    assert_eq!(
        (back, errors),
        (0, 0),
        "of {reads} reads, last error: {message}"
    );
}

#[test]
fn concurrent_writers_lose_no_update() {
    let d = dir("concurrent-writers");
    let writers: Vec<_> = (0..4)
        .map(|_| {
            let d = d.clone();
            std::thread::spawn(move || {
                let l = Ledger::open(d).with_compact_threshold(3);
                for _ in 0..50 {
                    l.add_order("o/r", "t", None, 1).unwrap();
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    assert_eq!(Ledger::open(&d).snapshot().unwrap().items.len(), 200);
}
