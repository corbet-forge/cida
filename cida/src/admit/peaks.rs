//! The recorded peaks of finished workers: one small JSON file in the state directory.
//!
//! `peaks.json` holds, per class, the last [`crate::admit::Settings::peak_window`] recorded peaks
//! (KiB) and when they were updated. A corrupt file is moved aside to `peaks.json.bad` and
//! replaced, never a panic; writes are atomic (a temp file beside the target, then a rename).

use crate::admit::Settings;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Classes whose work the nix daemon does. What a run measures, its scope or its process tree, is the client alone, so
/// no such figure is taken as the class's peak, and one already on record is not used.
fn daemon_built(class: &str) -> bool {
    matches!(class, "nix" | "nix-flake-check")
}

/// One class's recorded peaks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassPeaks {
    /// The most recent peaks in KiB, oldest first, at most `peak_window` of them.
    pub peaks_kib: Vec<u64>,
    /// When this class was last updated, UTC ISO-8601 (empty when unknown).
    pub updated: String,
}

/// The whole peaks state file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Peaks {
    pub classes: std::collections::BTreeMap<String, ClassPeaks>,
    /// Per-repository peaks: `repo -> class -> ClassPeaks`. Optional in the file;
    /// absent (older files) means empty.
    pub repo_classes:
        std::collections::BTreeMap<String, std::collections::BTreeMap<String, ClassPeaks>>,
}

/// The current time as a UTC ISO-8601 string (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn utc_now_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_iso8601_utc(secs)
}

/// Format epoch seconds as UTC ISO-8601. Pure, so tests can pin it.
pub fn format_iso8601_utc(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let tod = secs.rem_euclid(86400);
    let (hour, minute, second) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    // Civil-from-days (Howard Hinnant's algorithm), proleptic Gregorian.
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn parse_class_peaks_map(value: &Value) -> Option<std::collections::BTreeMap<String, ClassPeaks>> {
    let obj = value.as_object()?;
    let mut out = std::collections::BTreeMap::new();
    for (name, entry) in obj {
        let entry = entry.as_object()?;
        let arr = entry.get("peaks_kib")?.as_array()?;
        let mut peaks_kib = Vec::new();
        for v in arr {
            peaks_kib.push(v.as_u64()?);
        }
        let updated = entry
            .get("updated")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        out.insert(name.clone(), ClassPeaks { peaks_kib, updated });
    }
    Some(out)
}

fn class_peaks_map_value(map: &std::collections::BTreeMap<String, ClassPeaks>) -> Value {
    let mut classes = Map::new();
    for (name, peaks) in map {
        let arr: Vec<Value> = peaks.peaks_kib.iter().map(|k| Value::from(*k)).collect();
        let mut entry = Map::new();
        entry.insert("peaks_kib".to_string(), Value::Array(arr));
        entry.insert("updated".to_string(), Value::String(peaks.updated.clone()));
        classes.insert(name.clone(), Value::Object(entry));
    }
    Value::Object(classes)
}

impl Peaks {
    /// Parse `peaks.json` content; `None` when it is not the shape we write (corrupt).
    pub fn parse(content: &str) -> Option<Peaks> {
        let doc: Value = serde_json::from_str(content).ok()?;
        let obj = doc.as_object()?;
        let classes = obj.get("classes")?;
        let mut out = Peaks {
            classes: parse_class_peaks_map(classes)?,
            repo_classes: std::collections::BTreeMap::new(),
        };
        if let Some(repo_classes) = obj.get("repo_classes") {
            let repos = repo_classes.as_object()?;
            for (repo, entry) in repos {
                out.repo_classes
                    .insert(repo.clone(), parse_class_peaks_map(entry)?);
            }
        }
        Some(out)
    }

    /// The JSON document this state is written as.
    pub fn to_value(&self) -> Value {
        let mut root = Map::new();
        root.insert("classes".to_string(), class_peaks_map_value(&self.classes));
        if !self.repo_classes.is_empty() {
            let mut repos = Map::new();
            for (repo, map) in &self.repo_classes {
                repos.insert(repo.clone(), class_peaks_map_value(map));
            }
            root.insert("repo_classes".to_string(), Value::Object(repos));
        }
        Value::Object(root)
    }

    /// The measured peak of a class: the largest of its last `peak_window` recorded runs,
    /// multiplied by `peak_margin_percent`. Returns `(kib_with_margin, runs)` where `runs` is
    /// how many recorded peaks the largest was taken over (the kept window).
    fn measured_entry(entry: &ClassPeaks, settings: &Settings) -> Option<(u64, usize)> {
        if entry.peaks_kib.is_empty() {
            return None;
        }
        let window = settings.peak_window.max(1);
        let kept = &entry.peaks_kib[entry.peaks_kib.len().saturating_sub(window)..];
        let with_margin = |kib: u64| {
            (kib as u128 * settings.peak_margin_percent as u128 / 100).min(u64::MAX as u128) as u64
        };
        // A figure the machine cannot hold would refuse the class for good: it is no measurement.
        // A class with no other is treated as never measured, and is measured again.
        let possible: Vec<u64> = kept
            .iter()
            .map(|kib| with_margin(*kib))
            .filter(|kib| settings.mem_total_kib.is_none_or(|total| *kib <= total))
            .collect();
        let largest = *possible.iter().max()?;
        if largest == 0 {
            return None;
        }
        Some((largest, possible.len()))
    }

    /// The largest peak recorded for any class of any repository, without margin, that the
    /// machine can hold. `None` when the record holds none.
    pub fn largest_kib(&self, settings: &Settings) -> Option<u64> {
        self.classes
            .iter()
            .chain(self.repo_classes.values().flat_map(|m| m.iter()))
            .filter(|(class, _)| !daemon_built(class))
            .flat_map(|(_, entry)| entry.peaks_kib.iter().copied())
            .filter(|kib| *kib > 0 && settings.mem_total_kib.is_none_or(|total| *kib <= total))
            .max()
    }

    pub fn measured(&self, class: &str, settings: &Settings) -> Option<(u64, usize)> {
        if daemon_built(class) {
            return None;
        }
        let entry = self.classes.get(class)?;
        Self::measured_entry(entry, settings)
    }

    /// The measured peak for `(class, repo)`: the repository's own recorded peaks
    /// when the repository has any for the class, otherwise the class-wide peaks.
    pub fn measured_for(
        &self,
        class: &str,
        repo: Option<&str>,
        settings: &Settings,
    ) -> Option<(u64, usize)> {
        if daemon_built(class) {
            return None;
        }
        if let Some(repo) = repo.filter(|r| !r.is_empty()) {
            if let Some(entry) = self.repo_classes.get(repo).and_then(|m| m.get(class)) {
                if let Some(got) = Self::measured_entry(entry, settings) {
                    return Some(got);
                }
            }
        }
        self.measured(class, settings)
    }

    fn record_into(
        map: &mut std::collections::BTreeMap<String, ClassPeaks>,
        key: &str,
        peak_kib: u64,
        settings: &Settings,
        updated: &str,
    ) {
        let window = settings.peak_window.max(1);
        let entry = map.entry(key.to_string()).or_insert(ClassPeaks {
            peaks_kib: Vec::new(),
            updated: String::new(),
        });
        entry.peaks_kib.push(peak_kib);
        if entry.peaks_kib.len() > window {
            let drop = entry.peaks_kib.len() - window;
            entry.peaks_kib.drain(..drop);
        }
        entry.updated = updated.to_string();
    }

    /// Append one recorded peak for a class, keeping the last `peak_window`, and stamp it.
    pub fn record(&mut self, class: &str, peak_kib: u64, settings: &Settings, updated: String) {
        self.record_for(class, None, peak_kib, settings, updated);
    }

    /// Append one recorded peak for a class — always class-wide, and also under
    /// `repo` when one is given (non-empty) — keeping the last `peak_window`.
    pub fn record_for(
        &mut self,
        class: &str,
        repo: Option<&str>,
        peak_kib: u64,
        settings: &Settings,
        updated: String,
    ) {
        if daemon_built(class) {
            return;
        }
        Self::record_into(&mut self.classes, class, peak_kib, settings, &updated);
        if let Some(repo) = repo.filter(|r| !r.is_empty()) {
            let map = self.repo_classes.entry(repo.to_string()).or_default();
            Self::record_into(map, class, peak_kib, settings, &updated);
        }
    }
}

/// Load the state file in `state_dir`. A missing file is an empty state; a corrupt one is
/// moved aside to `peaks.json.bad` and replaced with an empty state.
pub fn load(state_dir: &Path) -> Peaks {
    let path = state_path(state_dir);
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => return Peaks::default(),
    };
    match Peaks::parse(&content) {
        Some(peaks) => peaks,
        None => {
            let bad = state_dir.join("peaks.json.bad");
            let _ = std::fs::rename(&path, &bad);
            Peaks::default()
        }
    }
}

/// Append `peak_kib` to `class` in the state file under `state_dir` and write it back
/// atomically. Creates the state directory when needed. An exclusive lock on
/// `peaks.lock` in the state directory is held around load + modify + save, so a
/// concurrent update is not lost; the lock is released by dropping the handle.
pub fn record_and_save(
    state_dir: &Path,
    class: &str,
    peak_kib: u64,
    settings: &Settings,
) -> Result<(), String> {
    record_and_save_for(state_dir, class, None, peak_kib, settings)
}

/// Append `peak_kib` to `class` (and to `repo` when given) in the state file.
pub fn record_and_save_for(
    state_dir: &Path,
    class: &str,
    repo: Option<&str>,
    peak_kib: u64,
    settings: &Settings,
) -> Result<(), String> {
    if daemon_built(class) {
        return Err(format!(
            "no peak is recorded for class {class}: the nix daemon builds outside what a run measures"
        ));
    }
    std::fs::create_dir_all(state_dir)
        .map_err(|e| format!("cannot create state directory {}: {e}", state_dir.display()))?;
    let lock_path = state_dir.join("peaks.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("cannot open {}: {e}", lock_path.display()))?;
    lock_file
        .lock()
        .map_err(|e| format!("cannot lock {}: {e}", lock_path.display()))?;
    let mut peaks = load(state_dir);
    peaks.record_for(class, repo, peak_kib, settings, utc_now_iso8601());
    let result = save(state_dir, &peaks);
    drop(lock_file);
    result
}

/// Write the state atomically: a temp file beside `peaks.json`, then a rename over it.
pub fn save(state_dir: &Path, peaks: &Peaks) -> Result<(), String> {
    std::fs::create_dir_all(state_dir)
        .map_err(|e| format!("cannot create state directory {}: {e}", state_dir.display()))?;
    let target = state_path(state_dir);
    let tmp = state_dir.join(format!(".peaks.json.tmp{}", std::process::id()));
    let text = format!("{}\n", peaks.to_value());
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &target).map_err(|e| {
        format!(
            "cannot rename {} to {}: {e}",
            tmp.display(),
            target.display()
        )
    })?;
    Ok(())
}

pub fn state_path(state_dir: &Path) -> PathBuf {
    state_dir.join("peaks.json")
}

/// The `memory.peak` (bytes) of a finished cgroup directory, in KiB.
pub fn peak_from_cgroup(dir: &Path) -> Result<u64, String> {
    let path = dir.join("memory.peak");
    match std::fs::read_to_string(&path) {
        // cgroup v2 counts bytes; a peak is rounded UP to whole KiB
        Ok(c) => c
            .trim()
            .parse::<u64>()
            .map(|bytes| bytes.div_ceil(1024))
            .map_err(|_| format!("cannot parse {} as a byte count", path.display())),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> TempDir {
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "cida-admit-peaks-{}-{name}-{n}",
                std::process::id()
            ));
            crate::testsupport::gone_with_the_test(&dir);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn iso8601_known_instants() {
        assert_eq!(format_iso8601_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_iso8601_utc(1700000000), "2023-11-14T22:13:20Z");
        assert_eq!(format_iso8601_utc(951782400), "2000-02-29T00:00:00Z");
        assert_eq!(format_iso8601_utc(4102444800), "2100-01-01T00:00:00Z");
    }

    #[test]
    fn parse_round_trip_and_bad_shapes() {
        let text = r#"{"classes": {"builder": {"peaks_kib": [100, 200], "updated": "2026-01-01T00:00:00Z"}}}"#;
        let p = Peaks::parse(text).expect("parse");
        assert_eq!(p.classes["builder"].peaks_kib, vec![100, 200]);
        assert_eq!(p.classes["builder"].updated, "2026-01-01T00:00:00Z");
        // round trip through to_value
        let again = Peaks::parse(&p.to_value().to_string()).expect("reparse");
        assert_eq!(again, p);
        assert_eq!(Peaks::parse(""), None);
        assert_eq!(Peaks::parse("not json"), None);
        assert_eq!(Peaks::parse("{}"), None);
        assert_eq!(Peaks::parse("[]"), None);
        assert_eq!(Peaks::parse(r#"{"classes": []}"#), None);
        assert_eq!(
            Peaks::parse(r#"{"classes": {"b": {"peaks_kib": ["x"], "updated": ""}}}"#),
            None
        );
        assert_eq!(Peaks::parse(r#"{"classes": {"b": {}}}"#), None);
        // an entry without "updated" still parses (updated is just a stamp)
        let p = Peaks::parse(r#"{"classes": {"b": {"peaks_kib": [7]}}}"#).expect("ok");
        assert_eq!(p.classes["b"].updated, "");
    }

    #[test]
    fn measured_largest_of_window_times_margin() {
        let s = Settings::default();
        let mut p = Peaks::default();
        assert_eq!(p.measured("builder", &s), None);
        p.record("builder", 1000, &s, "t".into());
        p.record("builder", 3000, &s, "t".into());
        p.record("builder", 2000, &s, "t".into());
        // largest 3000 * 120% = 3600, over 3 runs
        assert_eq!(p.measured("builder", &s), Some((3600, 3)));
        assert_eq!(p.measured("other", &s), None);
    }

    #[test]
    fn measured_uses_only_last_window() {
        let s = Settings {
            peak_window: 3,
            ..Settings::default()
        };
        let mut p = Peaks::default();
        p.record("c", 99999, &s, "t".into());
        p.record("c", 10, &s, "t".into());
        p.record("c", 10, &s, "t".into());
        p.record("c", 10, &s, "t".into());
        p.record("c", 10, &s, "t".into());
        // the 99999 has scrolled out of the kept window
        assert_eq!(p.classes["c"].peaks_kib.len(), 3);
        assert_eq!(p.measured("c", &s), Some((12, 3)));
    }

    #[test]
    fn record_keeps_last_peak_window_and_stamps() {
        let s = Settings {
            peak_window: 2,
            ..Settings::default()
        };
        let mut p = Peaks::default();
        p.record("b", 1, &s, "t1".into());
        p.record("b", 2, &s, "t2".into());
        p.record("b", 3, &s, "t3".into());
        assert_eq!(p.classes["b"].peaks_kib, vec![2, 3]);
        assert_eq!(p.classes["b"].updated, "t3");
    }

    #[test]
    fn load_missing_is_empty_and_corrupt_is_moved_aside() {
        let t = TempDir::new("load");
        assert_eq!(load(t.path()), Peaks::default());
        std::fs::write(state_path(t.path()), "garbage").expect("w");
        assert_eq!(load(t.path()), Peaks::default());
        assert!(!state_path(t.path()).exists());
        assert_eq!(
            std::fs::read_to_string(t.path().join("peaks.json.bad")).expect("bad"),
            "garbage"
        );
    }

    #[test]
    fn record_and_save_round_trip() {
        let t = TempDir::new("save");
        let state = t.path().join("state");
        let s = Settings::default();
        record_and_save(&state, "builder", 2048, &s).expect("record");
        record_and_save(&state, "builder", 4096, &s).expect("record");
        let p = load(&state);
        assert_eq!(p.classes["builder"].peaks_kib, vec![2048, 4096]);
        assert!(p.classes["builder"].updated.ends_with('Z'));
        assert!(p.classes["builder"].updated.contains('T'));
        // no temp file left behind (the lock file stays)
        let mut names: Vec<String> = std::fs::read_dir(&state)
            .expect("dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["peaks.json".to_string(), "peaks.lock".to_string()]
        );
    }

    #[test]
    fn record_and_save_concurrent_threads_lose_nothing() {
        let t = TempDir::new("conc");
        let state = t.path().join("state");
        let settings = Settings {
            peak_window: 1000,
            ..Settings::default()
        };
        let mut handles = Vec::new();
        for thread in 0..8u64 {
            let state = state.clone();
            let settings = settings.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..10u64 {
                    record_and_save(&state, "builder", 1000 + thread * 100 + i, &settings)
                        .expect("record");
                }
            }));
        }
        for h in handles {
            h.join().expect("thread");
        }
        let p = load(&state);
        let peaks = &p.classes["builder"].peaks_kib;
        assert_eq!(peaks.len(), 80, "every sample present: {peaks:?}");
        let mut sorted = peaks.clone();
        sorted.sort_unstable();
        let mut expected: Vec<u64> = Vec::new();
        for thread in 0..8u64 {
            for i in 0..10u64 {
                expected.push(1000 + thread * 100 + i);
            }
        }
        expected.sort_unstable();
        assert_eq!(sorted, expected);
    }

    #[test]
    fn repo_classes_round_trip_and_bad_shapes() {
        let text = r#"{"classes": {"builder": {"peaks_kib": [100], "updated": "t0"}}, "repo_classes": {"example/repo": {"builder": {"peaks_kib": [200, 300], "updated": "t1"}}}}"#;
        let p = Peaks::parse(text).expect("parse");
        assert_eq!(
            p.repo_classes["example/repo"]["builder"].peaks_kib,
            vec![200, 300]
        );
        let again = Peaks::parse(&p.to_value().to_string()).expect("reparse");
        assert_eq!(again, p);
        // missing repo_classes is an empty map (old files)
        let old =
            Peaks::parse(r#"{"classes": {"b": {"peaks_kib": [1], "updated": ""}}}"#).expect("old");
        assert!(old.repo_classes.is_empty());
        assert_eq!(Peaks::parse(&old.to_value().to_string()).expect("rt"), old);
        // malformed repo_classes is corrupt
        assert_eq!(Peaks::parse(r#"{"classes": {}, "repo_classes": []}"#), None);
        assert_eq!(
            Peaks::parse(r#"{"classes": {}, "repo_classes": {"r": []}}"#),
            None
        );
        assert_eq!(
            Peaks::parse(r#"{"classes": {}, "repo_classes": {"r": {"b": {}}}}"#),
            None
        );
    }

    #[test]
    fn measured_for_prefers_repo_then_class() {
        let s = Settings::default();
        let mut p = Peaks::default();
        p.record("builder", 1000, &s, "t".into());
        p.record_for("builder", Some("example/repo"), 4000, &s, "t".into());
        // repo ran once at 4000 -> 4800 with margin; other repo falls back to class.
        assert_eq!(
            p.measured_for("builder", Some("example/repo"), &s),
            Some((4800, 1))
        );
        assert_eq!(
            p.measured_for("builder", Some("example/other"), &s),
            Some((4800, 2))
        );
        assert_eq!(p.measured_for("builder", None, &s), Some((4800, 2)));
        // record_for also recorded class-wide: two class runs (1000, 4000).
        assert_eq!(p.classes["builder"].peaks_kib, vec![1000, 4000]);
        assert_eq!(
            p.repo_classes["example/repo"]["builder"].peaks_kib,
            vec![4000]
        );
    }

    #[test]
    fn record_and_save_for_populates_both_scopes() {
        let t = TempDir::new("reposave");
        let state = t.path().join("state");
        let s = Settings::default();
        record_and_save_for(&state, "compile", Some("example/repo"), 2048, &s).expect("record");
        record_and_save(&state, "compile", 1024, &s).expect("record class");
        let p = load(&state);
        assert_eq!(p.classes["compile"].peaks_kib, vec![2048, 1024]);
        assert_eq!(
            p.repo_classes["example/repo"]["compile"].peaks_kib,
            vec![2048]
        );
        let text = std::fs::read_to_string(state_path(&state)).expect("file");
        assert!(text.contains("repo_classes"), "{text}");
        assert!(text.contains("example/repo"), "{text}");
    }

    #[test]
    fn peak_from_cgroup_dir() {
        let t = TempDir::new("cg");
        let dir = t.path().join("cgd");
        std::fs::create_dir_all(&dir).expect("m");
        std::fs::write(dir.join("memory.peak"), "3145728\n").expect("w");
        assert_eq!(peak_from_cgroup(&dir), Ok(3072));
        assert!(peak_from_cgroup(&t.path().join("absent")).is_err());
        std::fs::write(dir.join("memory.peak"), "max\n").expect("w");
        assert!(peak_from_cgroup(&dir).is_err());
    }
}
