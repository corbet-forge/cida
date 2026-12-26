//! How long the successful runs of each class took, and which holders of a seat are past that.
//!
//! The record is `durations.json` in the seat directory, so that every account that admits adds to
//! it and any of them can read it; `peaks.json` belongs to one account. It holds, per class, the
//! seconds of the last `peak_window` runs that ended with 0. A run that took longer than its limit
//! counts as the limit, so that one hang that happened to end cannot lift the bar for good.
//!
//! [`look`] only reads.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write as _};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::admit::seats::{self, Seat};

const FILE: &str = "durations.json";
/// No limit is shorter than this: short classes vary by more than they take.
pub const FLOOR_S: u64 = 3600;
/// How long a caller may wait while nothing runs at all.
pub const ALONE_S: u64 = 120;
/// How long the gate may be busy before the seats count as unusable.
const GATE_WAIT: Duration = Duration::from_secs(10);
/// How long a run that has ended waits for the gate to record its time.
const RECORD_WAIT: Duration = Duration::from_secs(2);

type Record = BTreeMap<String, Vec<u64>>;

/// The record of `dir`; empty where there is none yet.
fn load(dir: &Path) -> Result<Record, String> {
    let path = dir.join(FILE);
    match std::fs::read(&path) {
        Ok(text) => serde_json::from_slice(&text)
            .map_err(|e| format!("{} is not a record of run times: {e}", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Record::new()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// The limit of a class with these successful runs; `None` without any.
fn limit(runs: Option<&Vec<u64>>) -> Option<(u64, u64)> {
    let longest = runs?.iter().copied().max()?;
    Some((longest.saturating_mul(2).max(FLOOR_S), longest))
}

/// A run of `class` has ended with 0 after `seconds`. A gate that stays busy loses the time, never
/// holds the caller.
pub fn record(dir: &Path, class: &str, seconds: u64, window: usize) -> Result<(), String> {
    let _gate = seats::gate_within(dir, RECORD_WAIT)?;
    // A damaged record starts again: it must not stop being written.
    let mut record = load(dir).unwrap_or_default();
    let bar = limit(record.get(class)).map_or(FLOOR_S, |(limit, _)| limit);
    let runs = record.entry(class.to_string()).or_default();
    runs.push(seconds.min(bar));
    let old = runs.len().saturating_sub(window.max(1));
    runs.drain(..old);
    let path = dir.join(FILE);
    let tmp = path.with_extension("tmp");
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
    let text = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&tmp);
    seats::create_for_all(&tmp)
        .and_then(|mut file: File| file.write_all(&text))
        .and_then(|()| std::fs::rename(&tmp, &path))
        .map_err(fail)
}

/// Whether the gate can be had. Held by a stuck process it stops every caller.
fn gate_is_free(dir: &Path) -> Result<(), String> {
    let path = dir.join("gate.lock");
    let file = match OpenOptions::new().read(true).open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
    };
    let end = Instant::now() + GATE_WAIT;
    loop {
        match file.try_lock_shared() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(format!("cannot have {}: {e}", path.display())),
        }
    }
}

/// A value of a line: what a caller named may hold anything, a line holds no path and no argument.
fn word(text: &str) -> String {
    text.chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._:-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The findings of a look at the seats.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Findings {
    pub lines: Vec<String>,
    pub overdue: bool,
}

/// The holders past their class's limit, the running ones of a class without history, and the
/// waiters of a machine on which nothing has run for them.
pub fn look(dir: &Path, now: i64) -> Result<Findings, String> {
    gate_is_free(dir)?;
    let record = load(dir)?;
    let seats = seats::scan(dir)?;
    let nothing_runs = seats.iter().all(|seat| seat.since.is_none());
    let mut found = Findings::default();
    let who = |seat: &Seat| {
        format!(
            "class={} pid={} uid={} host={}",
            word(&seat.class),
            seat.pid,
            seat.uid,
            word(&seat.host)
        )
    };
    let id = |seat: &Seat| word(&seat.place.id);
    for seat in &seats {
        let history = limit(record.get(&seat.class));
        let longest = history.map_or(0, |(_, longest)| longest);
        let (state, age, limit_s) = match seat.since {
            Some(since) => {
                let age = u64::try_from(now.saturating_sub(since)).unwrap_or(0);
                let Some((limit, _)) = history else {
                    found.lines.push(format!(
                        "no-history state=running {} age_s={age} id={}",
                        who(seat),
                        id(seat)
                    ));
                    continue;
                };
                ("running", age, limit)
            }
            None if nothing_runs => {
                let arrived = i64::try_from(seat.place.ticket / 1_000_000_000).unwrap_or(now);
                let age = u64::try_from(now.saturating_sub(arrived)).unwrap_or(0);
                ("waiting", age, ALONE_S)
            }
            None => continue,
        };
        if age > limit_s {
            found.overdue = true;
            found.lines.push(format!(
                "overdue state={state} {} age_s={age} limit_s={limit_s} longest_s={longest} id={}",
                who(seat),
                id(seat)
            ));
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let dir =
                std::env::temp_dir().join(format!("cida-durations-{}-{name}", std::process::id()));
            crate::testsupport::gone_with_the_test(&dir);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("dir");
            Dir(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_run_counts_at_most_as_its_limit_and_the_window_holds() {
        let dir = Dir::new("record");
        let runs = |class: &str| load(&dir.0).expect("load")[class].clone();
        // The first run has no limit of its own: the floor.
        record(&dir.0, "a", 90_000, 3).expect("record");
        assert_eq!(runs("a"), [FLOOR_S]);
        // A class that really grew gets there in a few runs.
        record(&dir.0, "a", 90_000, 3).expect("record");
        record(&dir.0, "a", 90_000, 3).expect("record");
        assert_eq!(runs("a"), [3600, 7200, 14_400]);
        record(&dir.0, "a", 5, 3).expect("record");
        assert_eq!(runs("a"), [7200, 14_400, 5]);
    }

    #[test]
    fn only_what_is_past_its_class_is_overdue() {
        let dir = Dir::new("look");
        let start = 1_000_000;
        record(&dir.0, "known", 2000, 5).expect("record");
        let mut known = seats::take(&dir.0, "k", 1, "known", 1, 7).expect("seat");
        known.run(start).expect("run");
        let mut new = seats::take(&dir.0, "n", 1, "x /etc/passwd\ny", 1, 7).expect("seat");
        new.run(start).expect("run");
        let _waiter = seats::take(&dir.0, "w", 1, "known", 1, 7).expect("seat");
        // At the limit of 4000 s nothing is overdue; a class without history never is.
        let found = look(&dir.0, start + 4000).expect("look");
        assert!(!found.overdue, "{found:?}");
        assert_eq!(found.lines.len(), 1, "{found:?}");
        assert!(
            found.lines[0].starts_with("no-history state=running class=x__etc_passwd_y pid="),
            "{found:?}"
        );
        let found = look(&dir.0, start + 4001).expect("look");
        assert!(found.overdue);
        let line = found
            .lines
            .iter()
            .find(|l| l.starts_with("overdue"))
            .expect("line");
        assert!(
            line.starts_with("overdue state=running class=known pid="),
            "{line}"
        );
        assert!(
            line.ends_with("age_s=4001 limit_s=4000 longest_s=2000 id=k"),
            "{line}"
        );
    }

    #[test]
    fn a_waiter_is_overdue_only_while_nothing_runs() {
        let dir = Dir::new("alone");
        let waiter = seats::take(&dir.0, "w", 1, "a", 1, 7).expect("seat");
        let arrived = i64::try_from(waiter.seat.place.ticket / 1_000_000_000).expect("time");
        assert!(!look(&dir.0, arrived + 120).expect("look").overdue);
        let found = look(&dir.0, arrived + 121).expect("look");
        assert!(found.overdue);
        assert!(
            found.lines[0].starts_with("overdue state=waiting class=a "),
            "{found:?}"
        );
        let mut running = seats::take(&dir.0, "r", 1, "a", 1, 7).expect("seat");
        running.run(arrived).expect("run");
        assert!(!look(&dir.0, arrived + 121).expect("look").overdue);
    }

    #[test]
    fn a_gate_that_cannot_be_had_and_a_damaged_record_are_errors() {
        let dir = Dir::new("errors");
        std::fs::write(dir.0.join(FILE), "junk").expect("write");
        assert!(look(&dir.0, 0).is_err());
        record(&dir.0, "a", 1, 3).expect("record");
        assert_eq!(look(&dir.0, 0), Ok(Findings::default()));
        let held = seats::gate(&dir.0).expect("gate");
        assert!(look(&dir.0, 0).expect_err("held").contains("cannot have"));
        assert!(record(&dir.0, "a", 1, 3)
            .expect_err("held")
            .contains("cannot lock"));
        drop(held);
    }
}
