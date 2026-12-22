//! Crash-safe file-backed store: CRC32-framed append-only WAL (`ledger.log`) + atomic
//! compacted snapshot (`ledger.snap.json`) under an advisory writer lock (`ledger.lock`).
//!
//! Readers are lock-free: they read `ledger.snap.json` (atomically replaced via temp-file +
//! `fsync` + `rename`) and replay trailing `ledger.log` records with `seq > snap.seq`, safely
//! ignoring a truncated partial trailing line left by a mid-write crash. A line that ends in a
//! newline was written whole: if it does not decode it is damage, which stops every read and
//! write, and a copy of it is kept as `ledger.damaged.<byte offset>`. A compaction between
//! those two reads is noticed by the snapshot having been replaced, and the read is repeated.
//!
//! `ledger.seq` holds the sequence number of the last durable record. Finding less than that in
//! snapshot and log means records were lost or cut off, which no crash of ours does.

use crate::ledger::model::{LedgerError, WorkItem};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

pub const SNAPSHOT_VERSION: u32 = 1;
pub const DEFAULT_COMPACT_THRESHOLD: usize = 256;

/// Reads repeated because a writer compacted meanwhile, before a reader waits for the writers.
const UNLOCKED_READS: u32 = 16;
/// Reads repeated after an error with an unchanged snapshot: a log truncated and refilled under
/// the reader looks damaged once, real damage stays.
const RETRIED_ERRORS: u32 = 3;

/// Full materialized state of the ledger at sequence number `seq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerState {
    pub version: u32,
    pub seq: u64,
    pub next_id: u64,
    pub items: BTreeMap<String, WorkItem>,
    /// The ledger's own random part of the ids it gives, set for writing only (see [`id_tag`]).
    #[serde(skip)]
    pub tag: String,
}

impl Default for LedgerState {
    fn default() -> Self {
        LedgerState {
            version: SNAPSHOT_VERSION,
            seq: 0,
            next_id: 1,
            items: BTreeMap::new(),
            tag: String::new(),
        }
    }
}

/// One atomic state mutation appended to `ledger.log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatePatch {
    pub next_id: u64,
    pub upserts: Vec<WorkItem>,
}

/// One framed WAL record on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub seq: u64,
    pub patch: StatePatch,
}

/// Result of loading the snapshot + replaying the WAL.
#[derive(Debug, Clone)]
pub struct LoadedStore {
    pub state: LedgerState,
    pub log_entries_applied: usize,
    /// When a truncated partial tail was ignored, the byte offset to truncate back to before
    /// the next append.
    pub repair_truncate_to: Option<u64>,
}

pub fn lock_path(dir: &Path) -> PathBuf {
    dir.join("ledger.lock")
}

pub fn snapshot_path(dir: &Path) -> PathBuf {
    dir.join("ledger.snap.json")
}

pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("ledger.log")
}

pub fn tag_path(dir: &Path) -> PathBuf {
    dir.join("ledger.tag")
}

/// Six random hex digits that are this ledger's own and go into every id it gives: a second or a
/// fresh ledger does not repeat the ids of another, which the runner of the jobs would answer with
/// the old job. Made at the first write; the caller holds the write lock.
pub(crate) fn id_tag(dir: &Path) -> Result<String, LedgerError> {
    let path = tag_path(dir);
    let failed =
        |what: &str, e: std::io::Error| LedgerError::Io(format!("{what} {}: {e}", path.display()));
    match fs::read_to_string(&path) {
        Ok(read) => {
            let tag = read.trim();
            if tag.len() == 6 && tag.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(tag.to_string());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(failed("cannot read", e)),
    }
    let mut random = [0u8; 3];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut random))
        .map_err(|e| failed("no random part for", e))?;
    let tag: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let aside = path.with_extension("tag.tmp");
    File::create(&aside)
        .and_then(|mut f| writeln!(f, "{tag}").and_then(|()| f.sync_all()))
        .and_then(|()| fs::rename(&aside, &path))
        .map_err(|e| failed("cannot write", e))?;
    Ok(tag)
}

pub fn seq_path(dir: &Path) -> PathBuf {
    dir.join("ledger.seq")
}

/// Acquire the exclusive writer lock on `<dir>/ledger.lock`.
pub fn acquire_write_lock(dir: &Path) -> Result<File, LedgerError> {
    fs::create_dir_all(dir)
        .map_err(|e| LedgerError::Io(format!("create ledger dir {}: {e}", dir.display())))?;
    let path = lock_path(dir);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| LedgerError::Io(format!("open lock {}: {e}", path.display())))?;
    file.lock()
        .map_err(|e| LedgerError::Io(format!("lock {}: {e}", path.display())))?;
    Ok(file)
}

/// Encode a single [`LogEntry`] as `<crc32-hex>\t<json>\n`.
pub fn encode_log_line(entry: &LogEntry) -> Result<String, LedgerError> {
    let json = serde_json::to_string(entry)
        .map_err(|e| LedgerError::Io(format!("serialize log entry: {e}")))?;
    let crc = crc32fast::hash(json.as_bytes());
    Ok(format!("{crc:08x}\t{json}\n"))
}

/// Parse and verify one complete `<crc32-hex>\t<json>` line (without trailing newline).
fn decode_log_line(line: &str) -> Result<LogEntry, String> {
    let (crc_hex, json) = line
        .split_once('\t')
        .ok_or_else(|| "missing tab separator between checksum and JSON".to_string())?;
    if crc_hex.len() != 8 {
        return Err(format!("invalid checksum length: {}", crc_hex.len()));
    }
    let expected =
        u32::from_str_radix(crc_hex, 16).map_err(|e| format!("invalid hex checksum: {e}"))?;
    let actual = crc32fast::hash(json.as_bytes());
    if actual != expected {
        return Err(format!(
            "checksum mismatch: expected {expected:08x}, got {actual:08x}"
        ));
    }
    serde_json::from_str::<LogEntry>(json).map_err(|e| format!("invalid JSON payload: {e}"))
}

/// Load the snapshot (if present) and replay `ledger.log` lock-free.
pub fn load_store(dir: &Path) -> Result<LoadedStore, LedgerError> {
    let mut replaced = 0;
    let mut failed = 0;
    // Held only when compactions keep overtaking the read. A caller holding the write lock never
    // gets there: nobody else can compact meanwhile.
    let mut readers_lock = None;
    loop {
        // Read before the records it counts, so that it can only lag behind them.
        let recorded = read_recorded_seq(dir);
        // Kept open until the log has been read, so that its inode cannot be given to a new one.
        let snapshot = open_snapshot(dir)?;
        let result = recorded
            .and_then(|r| read_store(dir, snapshot.as_ref()).and_then(|s| nothing_lost(dir, r, s)));
        if !is_current_snapshot(dir, snapshot.as_ref()) {
            replaced += 1;
            if replaced >= UNLOCKED_READS && readers_lock.is_none() {
                readers_lock = acquire_read_lock(dir);
            }
            continue;
        }
        if result.is_err() && failed < RETRIED_ERRORS {
            failed += 1;
            continue;
        }
        if result.is_err() {
            keep_damaged_line(dir);
        }
        return result;
    }
}

/// Copy the first whole line of the log that does not decode beside it, so that it outlives
/// whatever is done to the log. Best effort: the read has failed either way.
fn keep_damaged_line(dir: &Path) {
    let Ok(raw) = fs::read(log_path(dir)) else {
        return;
    };
    let mut offset = 0;
    for line in raw.split_inclusive(|&b| b == b'\n') {
        let damaged = line.strip_suffix(b"\n").is_some_and(|body| {
            !body.is_empty()
                && std::str::from_utf8(body).map_or(true, |t| decode_log_line(t).is_err())
        });
        if damaged {
            let aside = damaged_path(dir, offset);
            if let Ok(mut file) = OpenOptions::new().write(true).create_new(true).open(aside) {
                let _ = file.write_all(line).and_then(|()| file.sync_all());
            }
            return;
        }
        offset += line.len();
    }
}

/// The one command that shows line `number` of a file.
fn show_line(number: usize, path: &Path) -> String {
    format!("sed -n {number}p '{}'", path.display())
}

fn damaged_path(dir: &Path, offset: usize) -> PathBuf {
    dir.join(format!("ledger.damaged.{offset}"))
}

fn read_recorded_seq(dir: &Path) -> Result<Option<u64>, LedgerError> {
    let path = seq_path(dir);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(LedgerError::Io(format!("read {}: {e}", path.display()))),
    };
    raw.trim()
        .parse()
        .map(Some)
        .map_err(|e| LedgerError::Corrupt(format!("parse {}: {e}", path.display())))
}

fn nothing_lost(
    dir: &Path,
    recorded: Option<u64>,
    store: LoadedStore,
) -> Result<LoadedStore, LedgerError> {
    match recorded {
        Some(last) if store.state.seq < last => Err(LedgerError::Corrupt(format!(
            "records lost: {} says {last} were written, snapshot and log hold {} (restore them, or remove {} to accept the loss)",
            seq_path(dir).display(),
            store.state.seq,
            seq_path(dir).display()
        ))),
        _ => Ok(store),
    }
}

/// Note the last durable sequence number. Caller MUST hold `ledger.lock`.
fn record_seq(dir: &Path, seq: u64) -> std::io::Result<()> {
    let tmp = dir.join(format!("ledger.seq.tmp.{}", std::process::id()));
    let mut file = File::create(&tmp)?;
    writeln!(file, "{seq}")?;
    file.sync_all()?;
    fs::rename(&tmp, seq_path(dir))
}

fn open_snapshot(dir: &Path) -> Result<Option<File>, LedgerError> {
    let snap_p = snapshot_path(dir);
    match File::open(&snap_p) {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(LedgerError::Io(format!(
            "open snapshot {}: {e}",
            snap_p.display()
        ))),
    }
}

/// Whether the snapshot path still names the file that was read (or still no file).
fn is_current_snapshot(dir: &Path, read: Option<&File>) -> bool {
    let now = fs::metadata(snapshot_path(dir)).ok();
    match (read.and_then(|f| f.metadata().ok()), now) {
        (None, None) => true,
        (Some(a), Some(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

fn acquire_read_lock(dir: &Path) -> Option<File> {
    let file = File::open(lock_path(dir)).ok()?;
    file.lock_shared().ok()?;
    Some(file)
}

fn read_store(dir: &Path, snapshot: Option<&File>) -> Result<LoadedStore, LedgerError> {
    let snap_p = snapshot_path(dir);
    let mut state = if let Some(mut file) = snapshot {
        let mut raw = String::new();
        file.read_to_string(&mut raw)
            .map_err(|e| LedgerError::Io(format!("read snapshot {}: {e}", snap_p.display())))?;
        let snap: LedgerState = serde_json::from_str(&raw).map_err(|e| {
            LedgerError::Corrupt(format!("parse snapshot {}: {e}", snap_p.display()))
        })?;
        if snap.version != SNAPSHOT_VERSION {
            return Err(LedgerError::Corrupt(format!(
                "unsupported snapshot version {} (expected {})",
                snap.version, SNAPSHOT_VERSION
            )));
        }
        snap
    } else {
        LedgerState::default()
    };

    let log_p = log_path(dir);
    if !log_p.exists() {
        return Ok(LoadedStore {
            state,
            log_entries_applied: 0,
            repair_truncate_to: None,
        });
    }

    let mut raw = Vec::new();
    File::open(&log_p)
        .and_then(|mut f| f.read_to_end(&mut raw))
        .map_err(|e| LedgerError::Io(format!("read log {}: {e}", log_p.display())))?;

    let mut applied = 0usize;
    let mut number = 0usize;
    let mut offset = 0usize;
    let mut valid_end = 0usize;
    let mut repair_truncate_to = None;

    while offset < raw.len() {
        let rest = &raw[offset..];
        let newline_pos = rest.iter().position(|&b| b == b'\n');
        let (line_bytes, next_offset, has_newline) = match newline_pos {
            Some(pos) => (&rest[..pos], offset + pos + 1, true),
            None => (rest, raw.len(), false),
        };

        number += 1;

        // A line without a terminating newline is always an incomplete tail from a crash.
        if !has_newline {
            repair_truncate_to = Some(valid_end as u64);
            break;
        }

        if line_bytes.is_empty() {
            offset = next_offset;
            valid_end = offset;
            continue;
        }

        let entry = std::str::from_utf8(line_bytes)
            .map_err(|e| format!("not UTF-8: {e}"))
            .and_then(decode_log_line)
            .map_err(|e| {
                LedgerError::Corrupt(format!(
                    "damaged WAL record at line {number} (byte {offset}) of {}: {e}; copy in {}; see it with: {}; restore the line, or remove it and {} to accept the loss",
                    log_p.display(),
                    damaged_path(dir, offset).display(),
                    show_line(number, &log_p),
                    seq_path(dir).display()
                ))
            })?;

        if entry.seq > state.seq {
            if entry.seq != state.seq + 1 {
                return Err(LedgerError::Corrupt(format!(
                    "WAL sequence gap at line {number} (byte {offset}) of {}: expected {}, got {}; see it with: {}",
                    log_p.display(),
                    state.seq + 1,
                    entry.seq,
                    show_line(number, &log_p)
                )));
            }
            apply_patch(&mut state, &entry.patch);
            state.seq = entry.seq;
            applied += 1;
        }

        offset = next_offset;
        valid_end = offset;
    }

    Ok(LoadedStore {
        state,
        log_entries_applied: applied,
        repair_truncate_to,
    })
}

pub fn apply_patch(state: &mut LedgerState, patch: &StatePatch) {
    state.next_id = state.next_id.max(patch.next_id);
    for item in &patch.upserts {
        state.items.insert(item.id.clone(), item.clone());
    }
}

/// Append one atomic patch to `ledger.log` and `fsync` it. Caller MUST hold `ledger.lock`.
pub fn append_patch_locked(
    dir: &Path,
    seq: u64,
    patch: &StatePatch,
    repair_truncate_to: Option<u64>,
) -> Result<(), LedgerError> {
    let entry = LogEntry {
        seq,
        patch: patch.clone(),
    };
    let line = encode_log_line(&entry)?;
    let path = log_path(dir);
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| LedgerError::Io(format!("open log {}: {e}", path.display())))?;

    if let Some(pos) = repair_truncate_to {
        file.set_len(pos).map_err(|e| {
            LedgerError::Io(format!("truncate partial tail {}: {e}", path.display()))
        })?;
        file.seek(SeekFrom::Start(pos))
            .map_err(|e| LedgerError::Io(format!("seek {}: {e}", path.display())))?;
    } else {
        file.seek(SeekFrom::End(0))
            .map_err(|e| LedgerError::Io(format!("seek end {}: {e}", path.display())))?;
    }

    file.write_all(line.as_bytes())
        .map_err(|e| LedgerError::Io(format!("write log {}: {e}", path.display())))?;
    file.sync_all()
        .map_err(|e| LedgerError::Io(format!("fsync log {}: {e}", path.display())))?;
    // The record is durable from here on: a counter that cannot be written is not the write's
    // failure (it only lags, which the next write repairs).
    if let Err(e) = record_seq(dir, seq) {
        eprintln!("cida ledger: cannot write {}: {e}", seq_path(dir).display());
    }
    sync_dir(dir)?;
    Ok(())
}

/// Compact `state` into `ledger.snap.json` atomically, then truncate `ledger.log`.
/// Caller MUST hold `ledger.lock`.
pub fn compact_locked(dir: &Path, state: &LedgerState) -> Result<(), LedgerError> {
    let tmp_path = dir.join(format!("ledger.snap.json.tmp.{}", std::process::id()));
    let snap_p = snapshot_path(dir);

    let encoded = serde_json::to_vec_pretty(state)
        .map_err(|e| LedgerError::Io(format!("serialize snapshot: {e}")))?;

    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|e| {
                LedgerError::Io(format!("create temp snapshot {}: {e}", tmp_path.display()))
            })?;
        f.write_all(&encoded)
            .map_err(|e| LedgerError::Io(format!("write temp snapshot: {e}")))?;
        f.sync_all()
            .map_err(|e| LedgerError::Io(format!("fsync temp snapshot: {e}")))?;
    }

    fs::rename(&tmp_path, &snap_p).map_err(|e| {
        LedgerError::Io(format!(
            "rename {} -> {}: {e}",
            tmp_path.display(),
            snap_p.display()
        ))
    })?;
    sync_dir(dir)?;

    let log_p = log_path(dir);
    if log_p.exists() {
        let f = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&log_p)
            .map_err(|e| LedgerError::Io(format!("truncate log {}: {e}", log_p.display())))?;
        f.sync_all()
            .map_err(|e| LedgerError::Io(format!("fsync truncated log: {e}")))?;
    }
    Ok(())
}

fn sync_dir(dir: &Path) -> Result<(), LedgerError> {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}
