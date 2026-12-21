//! What the dispatcher remembers between restarts, beside the ledger: retry waits and the state of
//! each order at its last planner run.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Wait {
    pub not_before: i64,
    /// Consecutive failures behind this wait.
    pub streak: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Memory {
    #[serde(default)]
    pub waits: BTreeMap<String, Wait>,
    #[serde(default)]
    pub planned: BTreeMap<String, String>,
}

fn path(ledger_dir: &Path) -> PathBuf {
    ledger_dir.join("dispatch.json")
}

impl Memory {
    pub fn load(ledger_dir: &Path) -> Memory {
        fs::read(path(ledger_dir))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    /// Best effort: losing it costs one early retry or one extra planner run.
    pub fn save(&self, ledger_dir: &Path) {
        let tmp = ledger_dir.join(".dispatch.json.tmp");
        let written = serde_json::to_vec(self)
            .map_err(std::io::Error::from)
            .and_then(|raw| fs::write(&tmp, raw))
            .and_then(|()| fs::rename(&tmp, path(ledger_dir)));
        if let Err(e) = written {
            eprintln!("cida run: cannot save dispatch memory: {e}");
        }
    }

    /// The wait after one more failure: `base`, doubling, at most `max` seconds. The item that
    /// failed is `previous`; `next` is the one that must wait (the same or its successor).
    pub fn wait(&mut self, previous: &str, next: &str, base: i64, max: i64, now: i64) -> u32 {
        let streak = self.waits.remove(previous).map_or(0, |w| w.streak) + 1;
        let delay = base
            .saturating_mul(1i64 << (streak - 1).min(30))
            .min(max)
            .max(0);
        self.waits.insert(
            next.to_string(),
            Wait {
                not_before: now.saturating_add(delay),
                streak,
            },
        );
        streak
    }

    pub fn not_before(&self, item: &str) -> i64 {
        self.waits.get(item).map_or(0, |w| w.not_before)
    }
}
