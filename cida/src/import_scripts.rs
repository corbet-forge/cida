//! `cida import-scripts <directory>`: bridge from the stopgap scripts into the durable ledger.
//!
//! Reads the stopgap state directory (`waves/L/<order>/`, `waves/chains/SUMMARY.tsv`,
//! `waves/chains/<chain>/`, and `waves/BLOCKED`) and constructs ledger `Order`, `Slice`, and
//! active in-flight follow-up (`Attempt`, `Review`, `Check`, `Landing`) items with their true
//! state so that work in flight is taken over rather than restarted.
//!
//! Dry-run by default: nothing is written to the ledger unless `--apply` is passed.

use crate::admit::expand_equals;
use crate::admit::reservations::now_epoch;
use crate::ledger::model::{
    AttemptDetails, CheckDetails, HoldRecord, ItemDetails, ItemKind, ItemState, LandingDetails,
    OrderDetails, Outcome, ReviewDetails, SliceDetails, SourceTier, WorkItem,
};
use crate::ledger::{default_ledger_dir, Ledger};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const USAGE: &str = "\
usage: cida import-scripts <directory> [--apply] [--ledger-dir <dir>] [--json] [--verbose]
  <directory>          stopgap state directory (root containing waves/, or waves/ itself)
  --apply              write the imported items to the ledger (default: dry-run only)
  --ledger-dir <dir>   target ledger directory (default: $CIDA_LEDGER_DIR or ~/.local/state/cida/ledger)
  --json               print the import summary as JSON
  --verbose            list every item that would be created";

const KNOWN_ORGS: &[&str] = &[
    "corbet-infra",
    "corbet-forge",
    "corbet-nix",
    "corbet-telemetry",
    "corbet-knowledge",
    "corbet-ai",
];

/// Parsed summary outcome from the latest `SUMMARY.tsv` row for one chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummaryOutcome {
    Landed {
        ci_red: bool,
        reviewer: Option<String>,
    },
    ReadyForQueue {
        tip: Option<String>,
        reviewer: Option<String>,
    },
    LandingRefused {
        rc: i32,
        reviewer: Option<String>,
    },
    ReviewLand {
        reviewer: Option<String>,
    },
    ReviewFix {
        reviewer: Option<String>,
        detail: String,
    },
    ReviewMissing,
    BuildFailed {
        reason: String,
    },
    Blocked {
        reason: String,
    },
    Other {
        raw: String,
    },
}

impl SummaryOutcome {
    pub fn category(&self) -> &'static str {
        match self {
            SummaryOutcome::Landed { ci_red: false, .. } => "landed",
            SummaryOutcome::Landed { ci_red: true, .. } => "landed_ci_red",
            SummaryOutcome::ReadyForQueue { .. } => "ready_for_queue",
            SummaryOutcome::LandingRefused { rc: 124, .. } => "landing_timeout",
            SummaryOutcome::LandingRefused { .. } => "landing_refused",
            SummaryOutcome::ReviewLand { .. } => "review_land",
            SummaryOutcome::ReviewFix { .. } => "review_fix",
            SummaryOutcome::ReviewMissing => "review_missing",
            SummaryOutcome::BuildFailed { .. } => "build_failed",
            SummaryOutcome::Blocked { .. } => "blocked",
            SummaryOutcome::Other { .. } => "other",
        }
    }
}

/// One row parsed from `SUMMARY.tsv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryRow {
    pub chain: String,
    pub repo: String,
    pub raw: String,
    pub outcome: SummaryOutcome,
}

/// One parsed row from a planner `INDEX.md` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexRow {
    pub file: PathBuf,
    pub stem: String,
    pub repo: String,
    pub after: Option<String>,
    pub what: String,
}

/// Planned chain specification collected from `r<k>/chains.txt` or `p<k>/INDEX.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PlannedChain {
    chain_name: String,
    repo: String,
    order_name: Option<String>,
    slices: Vec<PlannedSlice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlannedSlice {
    stem: String,
    brief_path: Option<String>,
    title: String,
    after_stem: Option<String>,
}

/// Read-only on-disk inspection of one `waves/chains/<chain>` directory.
#[derive(Debug, Clone, Default)]
struct ChainDiskState {
    base_commit: Option<String>,
    seed_commit: Option<String>,
    tip_commit: Option<String>,
    review_verdict: Option<String>,
    review_by: Option<String>,
    review_tip: Option<String>,
    /// Map of `<slice-stem>` -> non-empty builder name from `<chain>/<slice>/BUILDER`.
    built_slices: BTreeMap<String, String>,
    /// Brief stems discovered from `ctx/*.md` (excluding `*.REPORT.md`).
    ctx_slice_stems: Vec<String>,
}

/// Aggregate counts describing what an import plans to create or applied.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImportSummary {
    pub mode: String,
    pub source_dir: String,
    pub summary_rows_read: usize,
    pub unique_summary_chains: usize,
    pub blocked_repos: usize,
    pub orders_total: usize,
    pub orders_done: usize,
    pub orders_open: usize,
    pub slices_total: usize,
    pub slices_landed: usize,
    pub slices_ready: usize,
    pub slices_waiting_in_flight: usize,
    pub slices_held: usize,
    pub followup_attempts: usize,
    pub followup_reviews: usize,
    pub followup_checks: usize,
    pub followup_landings: usize,
    pub total_items: usize,
    pub existing_skipped: usize,
    pub new_items: usize,
    pub by_category: BTreeMap<String, usize>,
}

/// Complete import plan ready for display (dry-run) or atomic application (`--apply`).
#[derive(Debug, Clone)]
pub struct ImportPlan {
    pub summary: ImportSummary,
    pub items: Vec<WorkItem>,
}

/// Parse one `SUMMARY.tsv` status column into a structured [`SummaryOutcome`].
pub fn classify_summary_line(status: &str) -> SummaryOutcome {
    let s = status.trim();
    let lower = s.to_ascii_lowercase();

    if lower.starts_with("blocked by")
        || lower.starts_with("stopped by")
        || lower.contains("held before landing")
    {
        return SummaryOutcome::Blocked {
            reason: s.to_string(),
        };
    }

    if lower.contains("land rc=0") {
        let ci_red = lower.contains("| ci ") && lower.contains("failure");
        return SummaryOutcome::Landed {
            ci_red,
            reviewer: extract_reviewer(s),
        };
    }

    if lower.contains("ready for the queue") {
        let tip = s
            .split("tip ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .map(str::to_string);
        return SummaryOutcome::ReadyForQueue {
            tip,
            reviewer: extract_reviewer(s),
        };
    }

    if let Some(rc) = extract_land_rc(s) {
        return SummaryOutcome::LandingRefused {
            rc,
            reviewer: extract_reviewer(s),
        };
    }

    if lower.contains("review fix") {
        return SummaryOutcome::ReviewFix {
            reviewer: extract_reviewer(s),
            detail: s.to_string(),
        };
    }

    if lower.contains("review none") {
        return SummaryOutcome::ReviewMissing;
    }

    if lower.contains("review land") {
        return SummaryOutcome::ReviewLand {
            reviewer: extract_reviewer(s),
        };
    }

    if lower.contains("clone-failed")
        || lower.contains("nothing to review")
        || lower.contains("rebase onto moved main failed")
        || lower.contains("repair failed")
    {
        return SummaryOutcome::BuildFailed {
            reason: s.to_string(),
        };
    }

    SummaryOutcome::Other { raw: s.to_string() }
}

fn extract_reviewer(status: &str) -> Option<String> {
    let idx = status.find("review ")?;
    let rest = &status[idx..];
    let by_idx = rest.find(" by ")?;
    let after = &rest[by_idx + 4..];
    let name = after.split_whitespace().next()?;
    if name.is_empty() || name == "nobody" || name == "|" {
        None
    } else {
        Some(name.to_string())
    }
}

fn extract_land_rc(status: &str) -> Option<i32> {
    let idx = status.find("land rc=")?;
    let rest = &status[idx + 8..];
    let token = rest.split_whitespace().next()?;
    token.parse::<i32>().ok()
}

/// Parse one planner `INDEX.md` markdown table into topologically ordered rows (mirroring
/// `mkchains.py`: backticks stripped, valid `.md` file cell, valid `org/repo` in one of the
/// house organisations, ordered by `after` without dropping cycles or dangling names).
pub fn parse_index_md(index_path: &Path) -> Vec<IndexRow> {
    let Ok(content) = fs::read_to_string(index_path) else {
        return Vec::new();
    };
    let dir = index_path.parent().unwrap_or_else(|| Path::new("."));
    let mut rows = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim().trim_matches('|');
        let cols: Vec<String> = trimmed
            .split('|')
            .map(|c| c.trim().trim_matches('`').trim().to_string())
            .collect();
        if cols.len() < 3 || !cols[0].ends_with(".md") {
            continue;
        }
        let repo = cols[1].as_str();
        if !is_valid_house_repo(repo) {
            continue;
        }
        let file = if cols[0].starts_with('/') {
            PathBuf::from(&cols[0])
        } else {
            dir.join(&cols[0])
        };
        let stem = Path::new(&cols[0])
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&cols[0])
            .to_string();
        let after_raw = Path::new(&cols[2])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&cols[2])
            .trim()
            .trim_matches('`')
            .trim_end_matches(".md")
            .to_string();
        let after = if after_raw.is_empty()
            || after_raw.eq_ignore_ascii_case("none")
            || after_raw == "-"
            || after_raw == "—"
        {
            None
        } else {
            Some(after_raw)
        };
        let what = cols.get(3).cloned().unwrap_or_default();
        rows.push(IndexRow {
            file,
            stem,
            repo: repo.to_string(),
            after,
            what,
        });
    }

    // Topological sort by `after` within the file (appending cycles/dangling in file order).
    let names: BTreeSet<String> = rows.iter().map(|r| r.stem.clone()).collect();
    let mut done: Vec<IndexRow> = Vec::with_capacity(rows.len());
    let mut pending = rows;
    while !pending.is_empty() {
        let mut moved = false;
        let mut i = 0;
        while i < pending.len() {
            let ready = match &pending[i].after {
                None => true,
                Some(a) if !names.contains(a) => true,
                Some(a) => done.iter().any(|d| &d.stem == a),
            };
            if ready {
                done.push(pending.remove(i));
                moved = true;
            } else {
                i += 1;
            }
        }
        if !moved {
            done.extend(pending);
            break;
        }
    }
    done
}

fn is_valid_house_repo(repo: &str) -> bool {
    let Some((org, name)) = repo.split_once('/') else {
        return false;
    };
    if name.contains('/') || org.is_empty() || name.is_empty() {
        return false;
    }
    if !KNOWN_ORGS.contains(&org) {
        return false;
    }
    name.bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
}

fn extract_repo_from_order_text(text: &str) -> Option<String> {
    let first_line = text.lines().next().unwrap_or("");
    for tok in first_line.split_whitespace() {
        let cleaned = tok.trim_matches(|c: char| {
            matches!(
                c,
                '.' | ',' | ':' | ';' | '(' | ')' | '`' | '\'' | '"' | '[' | ']'
            )
        });
        if is_valid_house_repo(cleaned) {
            return Some(cleaned.to_string());
        }
    }
    None
}

fn resolve_waves_dir(dir: &Path) -> Result<PathBuf, String> {
    if !dir.exists() {
        return Err(format!("directory does not exist: {}", dir.display()));
    }
    if !dir.is_dir() {
        return Err(format!("path is not a directory: {}", dir.display()));
    }
    let waves = dir.join("waves");
    if waves.is_dir()
        && (waves.join("L").is_dir()
            || waves.join("chains").is_dir()
            || waves.join("LETTERS.log").is_file())
    {
        return Ok(waves);
    }
    if dir.join("L").is_dir() || dir.join("chains").is_dir() || dir.join("SUMMARY.tsv").is_file() {
        return Ok(dir.to_path_buf());
    }
    Err(format!(
        "directory {} does not look like a stopgap state directory (expected waves/L or waves/chains)",
        dir.display()
    ))
}

fn sanitize_id_part(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

fn parse_round_num(name: &str, prefix: char) -> Option<u32> {
    let rest = name.strip_prefix(prefix)?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u32>().ok()
}

fn inspect_chain_dir(chain_dir: &Path) -> ChainDiskState {
    let mut disk = ChainDiskState::default();
    if !chain_dir.is_dir() {
        return disk;
    }
    let ctx = chain_dir.join("ctx");
    if let Ok(b) = fs::read_to_string(ctx.join("BASE")) {
        let t = b.trim();
        if !t.is_empty() {
            disk.base_commit = Some(t.to_string());
        }
    }
    if let Ok(s) = fs::read_to_string(ctx.join("SEED")) {
        let t = s.trim();
        if !t.is_empty() {
            disk.seed_commit = Some(t.to_string());
        }
    }
    if let Ok(t) = fs::read_to_string(ctx.join("TIP")) {
        let v = t.trim();
        if !v.is_empty() {
            disk.tip_commit = Some(v.to_string());
        }
    }
    if let Ok(entries) = fs::read_dir(&ctx) {
        let mut stems = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".md") && !name.ends_with(".REPORT.md") {
                if let Some(stem) = name.strip_suffix(".md") {
                    stems.push(stem.to_string());
                }
            }
        }
        stems.sort();
        disk.ctx_slice_stems = stems;
    }
    if let Ok(rev) = fs::read_to_string(chain_dir.join("review.txt")) {
        for line in rev.lines() {
            let trimmed = line.trim_start_matches(['*', '#', '>', ' ']);
            if let Some(word) = trimmed.split_whitespace().next() {
                if word == "LAND" || word == "FIX" {
                    disk.review_verdict = Some(word.to_string());
                    break;
                }
            }
        }
        if let Some(last) = rev.lines().rev().find(|l| !l.trim().is_empty()) {
            let tok = last.trim().trim_matches('`');
            if tok.len() >= 7 && tok.len() <= 40 && tok.bytes().all(|b| b.is_ascii_hexdigit()) {
                disk.review_tip = Some(tok.to_string());
            }
        }
    }
    if let Ok(by) = fs::read_to_string(chain_dir.join("review.txt.by")) {
        let t = by.trim();
        if !t.is_empty() {
            disk.review_by = Some(t.to_string());
        }
    }
    if let Ok(entries) = fs::read_dir(chain_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "ctx" || name.starts_with('.') {
                continue;
            }
            if let Ok(builder) = fs::read_to_string(p.join("BUILDER")) {
                let b = builder.trim();
                if !b.is_empty() {
                    disk.built_slices.insert(name, b.to_string());
                }
            }
        }
    }
    disk
}

/// Scan a stopgap directory and build the complete [`ImportPlan`] without modifying disk.
pub fn scan_stopgap_dir(
    dir: &Path,
    existing_ids: &BTreeSet<String>,
    now: i64,
) -> Result<ImportPlan, String> {
    let waves_dir = resolve_waves_dir(dir)?;
    let chains_dir = if waves_dir.join("chains").is_dir() {
        waves_dir.join("chains")
    } else {
        waves_dir.clone()
    };

    // 1. Blocked repositories (`waves/BLOCKED`).
    let mut blocked_repos: BTreeSet<String> = BTreeSet::new();
    if let Ok(raw) = fs::read_to_string(waves_dir.join("BLOCKED")) {
        for line in raw.lines() {
            let t = line.trim();
            if !t.is_empty() && !t.starts_with('#') {
                blocked_repos.insert(t.to_string());
            }
        }
    }

    // 2. Summary file (`waves/chains/SUMMARY.tsv`): keep latest row per chain name.
    let mut summary_rows_read = 0usize;
    let mut summary_by_chain: BTreeMap<String, SummaryRow> = BTreeMap::new();
    let summary_path = chains_dir.join("SUMMARY.tsv");
    if let Ok(raw) = fs::read_to_string(&summary_path) {
        for line in raw.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let mut parts = line.splitn(3, '\t');
            let (Some(chain), Some(repo), Some(status)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let chain = chain.trim();
            let repo = repo.trim();
            if chain.is_empty() || repo.is_empty() {
                continue;
            }
            summary_rows_read += 1;
            let outcome = classify_summary_line(status);
            summary_by_chain.insert(
                chain.to_string(),
                SummaryRow {
                    chain: chain.to_string(),
                    repo: repo.to_string(),
                    raw: status.trim().to_string(),
                    outcome,
                },
            );
        }
    }

    // 3. Work-order directories (`waves/L/<order>/`).
    struct OrderRecord {
        id: String,
        repo: String,
        title: String,
        latest_plan_empty: bool,
        commissioned_slice_ids: Vec<String>,
        all_slices_resolved: bool,
    }

    let mut orders: BTreeMap<String, OrderRecord> = BTreeMap::new();
    let mut planned_chains: BTreeMap<String, PlannedChain> = BTreeMap::new();

    let l_dir = waves_dir.join("L");
    if l_dir.is_dir() {
        let mut order_dirs: Vec<(String, PathBuf)> = fs::read_dir(&l_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_dir() {
                    return None;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    return None;
                }
                Some((name, p))
            })
            .collect();
        order_dirs.sort_by(|a, b| a.0.cmp(&b.0));

        for (order_name, order_path) in order_dirs {
            let order_text = fs::read_to_string(order_path.join("ORDER")).unwrap_or_default();
            let first_line = order_text
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or(&order_name)
                .trim();
            let title: String = first_line.chars().take(180).collect();
            let mut order_repo = extract_repo_from_order_text(&order_text);

            // Find all planner rounds `p<k>` and runner rounds `r<k>`.
            let mut p_rounds: Vec<(u32, PathBuf)> = Vec::new();
            let mut r_rounds: Vec<(u32, PathBuf)> = Vec::new();
            if let Ok(entries) = fs::read_dir(&order_path) {
                for e in entries.flatten() {
                    let p = e.path();
                    if !p.is_dir() {
                        continue;
                    }
                    let nm = e.file_name().to_string_lossy().into_owned();
                    if let Some(k) = parse_round_num(&nm, 'p') {
                        p_rounds.push((k, p));
                    } else if let Some(k) = parse_round_num(&nm, 'r') {
                        r_rounds.push((k, p));
                    }
                }
            }
            p_rounds.sort_by_key(|(k, _)| *k);
            r_rounds.sort_by_key(|(k, _)| *k);

            // Read `INDEX.md` per planner round for titles and `after` links, and check whether
            // the latest round produced an empty plan.
            let mut index_meta_by_round: BTreeMap<u32, BTreeMap<String, IndexRow>> =
                BTreeMap::new();
            let mut latest_plan_empty = false;
            for (k, p_dir) in &p_rounds {
                let idx_path = p_dir.join("INDEX.md");
                if idx_path.is_file() {
                    let rows = parse_index_md(&idx_path);
                    latest_plan_empty = rows.is_empty();
                    let mut map = BTreeMap::new();
                    for row in rows {
                        if order_repo.is_none() {
                            order_repo = Some(row.repo.clone());
                        }
                        map.insert(row.stem.clone(), row);
                    }
                    index_meta_by_round.insert(*k, map);
                }
            }

            // Read `r<k>/chains.txt` to associate chains & slices with this order.
            for (k, r_dir) in &r_rounds {
                let chains_txt = r_dir.join("chains.txt");
                let Ok(raw) = fs::read_to_string(&chains_txt) else {
                    continue;
                };
                let idx_meta = index_meta_by_round.get(k);
                for line in raw.lines() {
                    let toks: Vec<&str> = line.split_whitespace().collect();
                    if toks.len() < 5 {
                        continue;
                    }
                    let chain_name = toks[0].to_string();
                    let repo = toks[1].to_string();
                    if order_repo.is_none() {
                        order_repo = Some(repo.clone());
                    }
                    let mut slices = Vec::new();
                    for brief in &toks[4..] {
                        let stem = Path::new(brief)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or(brief)
                            .to_string();
                        let (title, after_stem) = idx_meta
                            .and_then(|m| m.get(&stem))
                            .map(|row| {
                                let t = if row.what.trim().is_empty() {
                                    stem.clone()
                                } else {
                                    row.what.clone()
                                };
                                (t, row.after.clone())
                            })
                            .unwrap_or_else(|| (stem.clone(), None));
                        slices.push(PlannedSlice {
                            stem,
                            brief_path: Some((*brief).to_string()),
                            title,
                            after_stem,
                        });
                    }
                    planned_chains.insert(
                        chain_name.clone(),
                        PlannedChain {
                            chain_name,
                            repo,
                            order_name: Some(order_name.clone()),
                            slices,
                        },
                    );
                }
            }

            let ord_id = format!("imp-ord-{}", sanitize_id_part(&order_name));
            orders.insert(
                order_name.clone(),
                OrderRecord {
                    id: ord_id,
                    repo: order_repo.unwrap_or_else(|| format!("order/{order_name}")),
                    title: if title.is_empty() {
                        order_name.clone()
                    } else {
                        title
                    },
                    latest_plan_empty,
                    commissioned_slice_ids: Vec::new(),
                    all_slices_resolved: true,
                },
            );
        }
    }

    // 4. Add any chains present in `SUMMARY.tsv` that weren't listed in `waves/L/*/r*/chains.txt`.
    for (chain_name, row) in &summary_by_chain {
        if planned_chains.contains_key(chain_name) {
            continue;
        }
        let disk = inspect_chain_dir(&chains_dir.join(chain_name));
        let slices = if !disk.ctx_slice_stems.is_empty() {
            disk.ctx_slice_stems
                .iter()
                .map(|stem| PlannedSlice {
                    stem: stem.clone(),
                    brief_path: None,
                    title: stem.clone(),
                    after_stem: None,
                })
                .collect()
        } else {
            vec![PlannedSlice {
                stem: "chain".to_string(),
                brief_path: None,
                title: chain_name.clone(),
                after_stem: None,
            }]
        };
        planned_chains.insert(
            chain_name.clone(),
            PlannedChain {
                chain_name: chain_name.clone(),
                repo: row.repo.clone(),
                order_name: None,
                slices,
            },
        );
    }

    // 5. Also capture any non-hidden in-flight chain directory under `waves/chains/` not yet in
    //    `planned_chains` or `SUMMARY.tsv`.
    if chains_dir.is_dir() {
        let mut extra_dirs: Vec<(String, PathBuf)> = fs::read_dir(&chains_dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_dir() {
                    return None;
                }
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') || planned_chains.contains_key(&name) {
                    return None;
                }
                Some((name, p))
            })
            .collect();
        extra_dirs.sort_by(|a, b| a.0.cmp(&b.0));

        for (chain_name, cdir) in extra_dirs {
            let disk = inspect_chain_dir(&cdir);
            if disk.ctx_slice_stems.is_empty()
                && disk.built_slices.is_empty()
                && disk.base_commit.is_none()
            {
                continue;
            }
            let slices = if !disk.ctx_slice_stems.is_empty() {
                disk.ctx_slice_stems
                    .iter()
                    .map(|stem| PlannedSlice {
                        stem: stem.clone(),
                        brief_path: None,
                        title: stem.clone(),
                        after_stem: None,
                    })
                    .collect()
            } else {
                vec![PlannedSlice {
                    stem: "chain".to_string(),
                    brief_path: None,
                    title: chain_name.clone(),
                    after_stem: None,
                }]
            };
            planned_chains.insert(
                chain_name.clone(),
                PlannedChain {
                    chain_name: chain_name.clone(),
                    repo: format!("unknown/{chain_name}"),
                    order_name: None,
                    slices,
                },
            );
        }
    }

    // 6. Materialize slices and active follow-up items with their true state.
    let mut slice_and_followup_items: Vec<WorkItem> = Vec::new();
    let mut summary = ImportSummary {
        mode: "dry-run".to_string(),
        source_dir: dir.display().to_string(),
        summary_rows_read,
        unique_summary_chains: summary_by_chain.len(),
        blocked_repos: blocked_repos.len(),
        ..ImportSummary::default()
    };

    for chain in planned_chains.values() {
        let disk = inspect_chain_dir(&chains_dir.join(&chain.chain_name));
        let sum_row = summary_by_chain.get(&chain.chain_name);
        let order_id = chain
            .order_name
            .as_deref()
            .and_then(|o| orders.get(o))
            .map(|o| o.id.clone());
        let repo_blocked = blocked_repos.contains(&chain.repo);

        // Precompute deterministic slice IDs for intra-chain prerequisite wiring.
        let mut stem_to_id: BTreeMap<String, String> = BTreeMap::new();
        let mut slice_ids: Vec<String> = Vec::with_capacity(chain.slices.len());
        let mut used_ids: BTreeSet<String> = BTreeSet::new();
        for (idx, ps) in chain.slices.iter().enumerate() {
            let base = format!(
                "imp-slc-{}-{}",
                sanitize_id_part(&chain.chain_name),
                sanitize_id_part(&ps.stem)
            );
            let id = if used_ids.insert(base.clone()) {
                base
            } else {
                let alt = format!("{base}-{}", idx + 1);
                used_ids.insert(alt.clone());
                alt
            };
            stem_to_id.insert(ps.stem.clone(), id.clone());
            slice_ids.push(id);
        }

        let base_commit = disk
            .base_commit
            .clone()
            .or_else(|| disk.seed_commit.clone());
        let first_push = disk.seed_commit.is_some();

        for (idx, ps) in chain.slices.iter().enumerate() {
            let sid = slice_ids[idx].clone();
            let mut prereqs: Vec<String> = Vec::new();
            if let Some(after_stem) = &ps.after_stem {
                if let Some(pid) = stem_to_id.get(after_stem) {
                    if pid != &sid {
                        prereqs.push(pid.clone());
                    }
                }
            } else if idx > 0 {
                prereqs.push(slice_ids[idx - 1].clone());
            }

            let is_last_slice = idx + 1 == chain.slices.len();
            let slice_built_by = disk.built_slices.get(&ps.stem).cloned();

            // Determine true state for this slice (never restart already-landed or already-built work).
            enum SliceDisposition {
                Landed {
                    commit_id: String,
                    category: &'static str,
                },
                Held {
                    reason: String,
                    detail: String,
                    category: &'static str,
                },
                ActiveLanding {
                    commit_id: String,
                    category: &'static str,
                },
                ActiveCheck {
                    commit_id: String,
                    category: &'static str,
                },
                ActiveReview {
                    commit_id: String,
                    builder: Option<String>,
                    category: &'static str,
                },
                ActiveRepairAttempt {
                    attached_review: Option<String>,
                    attached_log: Option<String>,
                    category: &'static str,
                },
                ReadyToBuild {
                    category: &'static str,
                },
            }

            let disp = if let Some(row) = sum_row {
                match &row.outcome {
                    SummaryOutcome::Landed { ci_red: false, .. } => SliceDisposition::Landed {
                        commit_id: disk
                            .tip_commit
                            .clone()
                            .or_else(|| disk.review_tip.clone())
                            .unwrap_or_else(|| format!("imported-{}", chain.chain_name)),
                        category: row.outcome.category(),
                    },
                    SummaryOutcome::Landed { ci_red: true, .. } => {
                        if is_last_slice {
                            SliceDisposition::ActiveRepairAttempt {
                                attached_review: None,
                                attached_log: Some(format!("imported red CI: {}", row.raw)),
                                category: row.outcome.category(),
                            }
                        } else {
                            SliceDisposition::Landed {
                                commit_id: format!("imported-{}", chain.chain_name),
                                category: "landed",
                            }
                        }
                    }
                    SummaryOutcome::Blocked { reason } => SliceDisposition::Held {
                        reason: "blocked".to_string(),
                        detail: reason.clone(),
                        category: row.outcome.category(),
                    },
                    SummaryOutcome::ReadyForQueue { tip, .. } => {
                        if is_last_slice {
                            SliceDisposition::ActiveLanding {
                                commit_id: tip
                                    .clone()
                                    .or_else(|| disk.tip_commit.clone())
                                    .or_else(|| disk.review_tip.clone())
                                    .unwrap_or_else(|| format!("imported-{}", chain.chain_name)),
                                category: row.outcome.category(),
                            }
                        } else {
                            SliceDisposition::ActiveReview {
                                commit_id: tip
                                    .clone()
                                    .unwrap_or_else(|| format!("imported-{}", chain.chain_name)),
                                builder: slice_built_by.clone(),
                                category: "in_flight_built",
                            }
                        }
                    }
                    SummaryOutcome::LandingRefused { rc: 124, .. } => {
                        if is_last_slice {
                            SliceDisposition::ActiveLanding {
                                commit_id: disk
                                    .tip_commit
                                    .clone()
                                    .or_else(|| disk.review_tip.clone())
                                    .unwrap_or_else(|| format!("imported-{}", chain.chain_name)),
                                category: row.outcome.category(),
                            }
                        } else {
                            SliceDisposition::ActiveReview {
                                commit_id: format!("imported-{}", chain.chain_name),
                                builder: slice_built_by.clone(),
                                category: "in_flight_built",
                            }
                        }
                    }
                    SummaryOutcome::LandingRefused { .. } => {
                        if is_last_slice {
                            SliceDisposition::ActiveRepairAttempt {
                                attached_review: None,
                                attached_log: Some(format!(
                                    "imported refused landing: {}",
                                    row.raw
                                )),
                                category: row.outcome.category(),
                            }
                        } else {
                            SliceDisposition::ActiveReview {
                                commit_id: format!("imported-{}", chain.chain_name),
                                builder: slice_built_by.clone(),
                                category: "in_flight_built",
                            }
                        }
                    }
                    SummaryOutcome::ReviewLand { .. } => {
                        if is_last_slice {
                            SliceDisposition::ActiveCheck {
                                commit_id: disk
                                    .tip_commit
                                    .clone()
                                    .or_else(|| disk.review_tip.clone())
                                    .unwrap_or_else(|| format!("imported-{}", chain.chain_name)),
                                category: row.outcome.category(),
                            }
                        } else {
                            SliceDisposition::ActiveReview {
                                commit_id: format!("imported-{}", chain.chain_name),
                                builder: slice_built_by.clone(),
                                category: "in_flight_built",
                            }
                        }
                    }
                    SummaryOutcome::ReviewFix { detail, .. } => {
                        if is_last_slice {
                            SliceDisposition::ActiveRepairAttempt {
                                attached_review: Some(detail.clone()),
                                attached_log: None,
                                category: row.outcome.category(),
                            }
                        } else {
                            SliceDisposition::ActiveReview {
                                commit_id: format!("imported-{}", chain.chain_name),
                                builder: slice_built_by.clone(),
                                category: "in_flight_built",
                            }
                        }
                    }
                    SummaryOutcome::ReviewMissing => SliceDisposition::ActiveReview {
                        commit_id: disk
                            .tip_commit
                            .clone()
                            .or_else(|| disk.review_tip.clone())
                            .unwrap_or_else(|| format!("imported-{}", chain.chain_name)),
                        builder: slice_built_by.clone(),
                        category: row.outcome.category(),
                    },
                    SummaryOutcome::BuildFailed { .. } | SummaryOutcome::Other { .. } => {
                        if repo_blocked {
                            SliceDisposition::Held {
                                reason: "blocked".to_string(),
                                detail: format!("repo {} listed in waves/BLOCKED", chain.repo),
                                category: "blocked",
                            }
                        } else if slice_built_by.is_some() {
                            SliceDisposition::ActiveReview {
                                commit_id: disk
                                    .tip_commit
                                    .clone()
                                    .unwrap_or_else(|| format!("imported-{}", chain.chain_name)),
                                builder: slice_built_by.clone(),
                                category: "in_flight_built",
                            }
                        } else {
                            SliceDisposition::ReadyToBuild {
                                category: row.outcome.category(),
                            }
                        }
                    }
                }
            } else if repo_blocked {
                SliceDisposition::Held {
                    reason: "blocked".to_string(),
                    detail: format!("repo {} listed in waves/BLOCKED", chain.repo),
                    category: "blocked",
                }
            } else if disk.review_verdict.as_deref() == Some("LAND") && is_last_slice {
                SliceDisposition::ActiveCheck {
                    commit_id: disk
                        .review_tip
                        .clone()
                        .or_else(|| disk.tip_commit.clone())
                        .unwrap_or_else(|| format!("imported-{}", chain.chain_name)),
                    category: "in_flight_review_land",
                }
            } else if disk.review_verdict.as_deref() == Some("FIX") && is_last_slice {
                SliceDisposition::ActiveRepairAttempt {
                    attached_review: Some(format!("imported in-flight FIX ({})", chain.chain_name)),
                    attached_log: None,
                    category: "in_flight_review_fix",
                }
            } else if let Some(builder) = slice_built_by.clone() {
                SliceDisposition::ActiveReview {
                    commit_id: disk
                        .tip_commit
                        .clone()
                        .unwrap_or_else(|| format!("imported-{}", chain.chain_name)),
                    builder: Some(builder),
                    category: "in_flight_built",
                }
            } else {
                SliceDisposition::ReadyToBuild {
                    category: "in_flight_unbuilt",
                }
            };

            let mut slice_resolved = false;
            let mut followup: Option<WorkItem> = None;

            let (slice_state, slice_hold, slice_outcome, active_work_id, latest_commit, category) =
                match disp {
                    SliceDisposition::Landed {
                        commit_id,
                        category,
                    } => {
                        slice_resolved = true;
                        summary.slices_landed += 1;
                        (
                            ItemState::Terminal,
                            None,
                            Some(Outcome::Landed {
                                commit_id: commit_id.clone(),
                            }),
                            None,
                            Some(commit_id),
                            category,
                        )
                    }
                    SliceDisposition::Held {
                        reason,
                        detail,
                        category,
                    } => {
                        summary.slices_held += 1;
                        (
                            ItemState::Held,
                            Some(HoldRecord {
                                reason,
                                owner: Some("import-scripts".to_string()),
                                since: now,
                                detail: Some(detail),
                            }),
                            None,
                            None,
                            None,
                            category,
                        )
                    }
                    SliceDisposition::ActiveLanding {
                        commit_id,
                        category,
                    } => {
                        let lid = format!("imp-lnd-{}", sid.trim_start_matches("imp-slc-"));
                        summary.slices_waiting_in_flight += 1;
                        summary.followup_landings += 1;
                        followup = Some(WorkItem {
                            id: lid.clone(),
                            kind: ItemKind::Landing,
                            repo: chain.repo.clone(),
                            state: ItemState::Ready,
                            parent_id: Some(sid.clone()),
                            order_id: order_id.clone(),
                            slice_id: Some(sid.clone()),
                            prerequisites: Vec::new(),
                            lease: None,
                            hold: None,
                            outcome: None,
                            successor_ids: Vec::new(),
                            peak_kib: None,
                            created_at: now,
                            updated_at: now,
                            details: ItemDetails::Landing(LandingDetails {
                                commit_id: commit_id.clone(),
                                commit_ref: None,
                                base_commit: base_commit.clone(),
                                review_id: None,
                                check_id: None,
                                target_branch: "main".to_string(),
                                queue_ref: None,
                                first_push,
                            }),
                        });
                        (
                            ItemState::Waiting,
                            None,
                            None,
                            Some(lid),
                            Some(commit_id),
                            category,
                        )
                    }
                    SliceDisposition::ActiveCheck {
                        commit_id,
                        category,
                    } => {
                        let cid = format!("imp-chk-{}", sid.trim_start_matches("imp-slc-"));
                        summary.slices_waiting_in_flight += 1;
                        summary.followup_checks += 1;
                        followup = Some(WorkItem {
                            id: cid.clone(),
                            kind: ItemKind::Check,
                            repo: chain.repo.clone(),
                            state: ItemState::Ready,
                            parent_id: Some(sid.clone()),
                            order_id: order_id.clone(),
                            slice_id: Some(sid.clone()),
                            prerequisites: Vec::new(),
                            lease: None,
                            hold: None,
                            outcome: None,
                            successor_ids: Vec::new(),
                            peak_kib: None,
                            created_at: now,
                            updated_at: now,
                            details: ItemDetails::Check(CheckDetails {
                                commit_id: commit_id.clone(),
                                commit_ref: None,
                                base_commit: base_commit.clone(),
                                review_id: None,
                                suite: "default".to_string(),
                                first_push,
                            }),
                        });
                        (
                            ItemState::Waiting,
                            None,
                            None,
                            Some(cid),
                            Some(commit_id),
                            category,
                        )
                    }
                    SliceDisposition::ActiveReview {
                        commit_id,
                        builder,
                        category,
                    } => {
                        let rid = format!("imp-rev-{}", sid.trim_start_matches("imp-slc-"));
                        summary.slices_waiting_in_flight += 1;
                        summary.followup_reviews += 1;
                        followup = Some(WorkItem {
                            id: rid.clone(),
                            kind: ItemKind::Review,
                            repo: chain.repo.clone(),
                            state: ItemState::Ready,
                            parent_id: Some(sid.clone()),
                            order_id: order_id.clone(),
                            slice_id: Some(sid.clone()),
                            prerequisites: Vec::new(),
                            lease: None,
                            hold: None,
                            outcome: None,
                            successor_ids: Vec::new(),
                            peak_kib: None,
                            created_at: now,
                            updated_at: now,
                            details: ItemDetails::Review(ReviewDetails {
                                base_commit: base_commit
                                    .clone()
                                    .unwrap_or_else(|| "EMPTY".to_string()),
                                tip_commit: commit_id.clone(),
                                commit_ref: None,
                                builder_maker: builder,
                                builder_session: None,
                                reviewer: None,
                                reviewer_maker: None,
                                repair_round: 0,
                                first_push,
                            }),
                        });
                        (
                            ItemState::Waiting,
                            None,
                            None,
                            Some(rid),
                            Some(commit_id),
                            category,
                        )
                    }
                    SliceDisposition::ActiveRepairAttempt {
                        attached_review,
                        attached_log,
                        category,
                    } => {
                        let aid = format!("imp-att-{}", sid.trim_start_matches("imp-slc-"));
                        summary.slices_waiting_in_flight += 1;
                        summary.followup_attempts += 1;
                        followup = Some(WorkItem {
                            id: aid.clone(),
                            kind: ItemKind::Attempt,
                            repo: chain.repo.clone(),
                            state: ItemState::Ready,
                            parent_id: Some(sid.clone()),
                            order_id: order_id.clone(),
                            slice_id: Some(sid.clone()),
                            prerequisites: Vec::new(),
                            lease: None,
                            hold: None,
                            outcome: None,
                            successor_ids: Vec::new(),
                            peak_kib: None,
                            created_at: now,
                            updated_at: now,
                            details: ItemDetails::Attempt(AttemptDetails {
                                attempt_number: 1,
                                failure_streak: 0,
                                source_tier: SourceTier::Standard,
                                builder: None,
                                builder_maker: None,
                                base_commit: base_commit.clone(),
                                start_commit: None,
                                commit_id: None,
                                commit_ref: None,
                                attached_review,
                                attached_log,
                                seed_empty_repo: first_push,
                                peak_kib: None,
                            }),
                        });
                        (ItemState::Waiting, None, None, Some(aid), None, category)
                    }
                    SliceDisposition::ReadyToBuild { category } => {
                        // Respect sequential chain prerequisites when an earlier slice is not landed.
                        let has_unlanded_prereq = prereqs.iter().any(|pid| {
                            slice_and_followup_items.iter().any(|it| {
                                it.id == *pid && !matches!(it.outcome, Some(Outcome::Landed { .. }))
                            })
                        });
                        let st = if has_unlanded_prereq {
                            summary.slices_waiting_in_flight += 1;
                            ItemState::Waiting
                        } else {
                            summary.slices_ready += 1;
                            ItemState::Ready
                        };
                        (st, None, None, None, None, category)
                    }
                };

            summary.slices_total += 1;
            *summary.by_category.entry(category.to_string()).or_insert(0) += 1;

            if let Some(oname) = &chain.order_name {
                if let Some(ord) = orders.get_mut(oname) {
                    ord.commissioned_slice_ids.push(sid.clone());
                    if !slice_resolved {
                        ord.all_slices_resolved = false;
                    }
                }
            }

            slice_and_followup_items.push(WorkItem {
                id: sid.clone(),
                kind: ItemKind::Slice,
                repo: chain.repo.clone(),
                state: slice_state,
                parent_id: order_id.clone(),
                order_id: order_id.clone(),
                slice_id: Some(sid.clone()),
                prerequisites: prereqs,
                lease: None,
                hold: slice_hold,
                outcome: slice_outcome,
                successor_ids: Vec::new(),
                peak_kib: None,
                created_at: now,
                updated_at: now,
                details: ItemDetails::Slice(SliceDetails {
                    title: ps.title.clone(),
                    brief: ps.brief_path.clone(),
                    base_commit: base_commit.clone(),
                    latest_commit,
                    latest_ref: None,
                    active_work_id,
                    failure_streak: 0,
                    current_tier: SourceTier::Standard,
                    superseded_by: Vec::new(),
                }),
            });

            if let Some(child) = followup {
                slice_and_followup_items.push(child);
            }
        }
    }

    // 7. Materialize Orders with the true completion rule:
    //    Done ONLY when latest_plan_empty AND every commissioned slice is landed/abandoned!
    let mut items: Vec<WorkItem> =
        Vec::with_capacity(orders.len() + slice_and_followup_items.len());
    for ord in orders.into_values() {
        let is_done = ord.latest_plan_empty && ord.all_slices_resolved;
        summary.orders_total += 1;
        if is_done {
            summary.orders_done += 1;
        } else {
            summary.orders_open += 1;
        }
        items.push(WorkItem {
            id: ord.id.clone(),
            kind: ItemKind::Order,
            repo: ord.repo,
            state: if is_done {
                ItemState::Terminal
            } else {
                ItemState::Ready
            },
            parent_id: None,
            order_id: Some(ord.id),
            slice_id: None,
            prerequisites: Vec::new(),
            lease: None,
            hold: None,
            outcome: if is_done { Some(Outcome::Done) } else { None },
            successor_ids: Vec::new(),
            peak_kib: None,
            created_at: now,
            updated_at: now,
            details: ItemDetails::Order(OrderDetails {
                title: ord.title,
                plan_empty: ord.latest_plan_empty,
                commissioned_slices: ord.commissioned_slice_ids,
                replan_of: None,
                require_other_maker: false,
            }),
        });
    }
    items.extend(slice_and_followup_items);

    summary.total_items = items.len();
    for it in &items {
        if existing_ids.contains(&it.id) {
            summary.existing_skipped += 1;
        } else {
            summary.new_items += 1;
        }
    }

    Ok(ImportPlan { summary, items })
}

pub fn format_human_summary(plan: &ImportPlan, verbose: bool) -> String {
    let s = &plan.summary;
    let mut out = String::new();
    out.push_str(&format!("mode: {}\n", s.mode));
    out.push_str(&format!("source: {}\n", s.source_dir));
    out.push_str(&format!(
        "summary_tsv: {} rows ({} unique chains), blocked_repos: {}\n",
        s.summary_rows_read, s.unique_summary_chains, s.blocked_repos
    ));
    out.push_str(&format!(
        "orders: {} total (done={}, open={})\n",
        s.orders_total, s.orders_done, s.orders_open
    ));
    out.push_str(&format!(
        "slices: {} total (landed={}, ready={}, waiting_in_flight={}, held={})\n",
        s.slices_total, s.slices_landed, s.slices_ready, s.slices_waiting_in_flight, s.slices_held
    ));
    out.push_str(&format!(
        "followups: attempt={}, review={}, check={}, landing={}\n",
        s.followup_attempts, s.followup_reviews, s.followup_checks, s.followup_landings
    ));
    out.push_str(&format!(
        "ledger_items: {} total (new={}, existing_skipped={})\n",
        s.total_items, s.new_items, s.existing_skipped
    ));
    if !s.by_category.is_empty() {
        out.push_str("by_category:\n");
        for (cat, cnt) in &s.by_category {
            out.push_str(&format!("  {cat}: {cnt}\n"));
        }
    }
    if verbose {
        out.push_str("items:\n");
        for it in &plan.items {
            out.push_str(&format!(
                "  {} {} {} {}\n",
                it.id,
                it.kind.as_str(),
                it.state.as_str(),
                it.repo
            ));
        }
    }
    out
}

/// CLI entrypoint for `cida import-scripts <directory> [--apply] [--ledger-dir <dir>] [--json] [--verbose]`.
pub fn import_scripts_main(args: &[String]) -> i32 {
    let expanded = expand_equals(args);
    if expanded
        .first()
        .is_some_and(|a| a == "--help" || a == "-h" || a == "help")
    {
        println!("{USAGE}");
        return 0;
    }

    let mut dir: Option<PathBuf> = None;
    let mut apply = false;
    let mut ledger_dir: Option<PathBuf> = None;
    let mut json = false;
    let mut verbose = false;

    let mut i = 0usize;
    while i < expanded.len() {
        match expanded[i].as_str() {
            "--apply" => apply = true,
            "--dry-run" => apply = false,
            "--json" => json = true,
            "--verbose" => verbose = true,
            "--ledger-dir" => {
                i += 1;
                match expanded.get(i) {
                    Some(v) => ledger_dir = Some(PathBuf::from(v)),
                    None => {
                        eprintln!("cida import-scripts: --ledger-dir requires a value\n{USAGE}");
                        return 2;
                    }
                }
            }
            arg if arg.starts_with('-') => {
                eprintln!("cida import-scripts: unknown option '{arg}'\n{USAGE}");
                return 2;
            }
            positional => {
                if dir.is_some() {
                    eprintln!(
                        "cida import-scripts: unexpected extra argument '{positional}'\n{USAGE}"
                    );
                    return 2;
                }
                dir = Some(PathBuf::from(positional));
            }
        }
        i += 1;
    }

    let Some(dir) = dir else {
        eprintln!("cida import-scripts: <directory> is required\n{USAGE}");
        return 2;
    };

    let ledger_path = ledger_dir.unwrap_or_else(default_ledger_dir);
    let ledger = Ledger::open(&ledger_path);
    let existing_ids: BTreeSet<String> = ledger
        .snapshot()
        .map(|st| st.items.keys().cloned().collect())
        .unwrap_or_default();

    let mut plan = match scan_stopgap_dir(&dir, &existing_ids, now_epoch()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cida import-scripts: {e}");
            return 2;
        }
    };

    if apply {
        match ledger.import_items(plan.items.clone()) {
            Ok(report) => {
                plan.summary.mode = "apply".to_string();
                plan.summary.new_items = report.created;
                plan.summary.existing_skipped = report.skipped;
            }
            Err(e) => {
                eprintln!("cida import-scripts: failed to write ledger: {e}");
                return 1;
            }
        }
    }

    if json {
        match serde_json::to_string_pretty(&plan.summary) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                eprintln!("cida import-scripts: JSON serialization error: {e}");
                return 1;
            }
        }
    } else {
        print!("{}", format_human_summary(&plan, verbose));
    }

    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let d = std::env::temp_dir().join(format!(
            "cida-import-scripts-unit-{}-{name}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).expect("mkdir");
        d
    }

    #[test]
    fn classify_summary_patterns() {
        assert_eq!(
            classify_summary_line(
                "built 2/2 by go go | review LAND by neon-google-plan after 0 repair rounds | land rc=0 | ci 1 success"
            ),
            SummaryOutcome::Landed {
                ci_red: false,
                reviewer: Some("neon-google-plan".to_string())
            }
        );
        assert_eq!(
            classify_summary_line(
                "built 1/1 by go | review LAND by notebook-sonnet after 0 repair rounds | land rc=0 | ci 1 failure"
            ),
            SummaryOutcome::Landed {
                ci_red: true,
                reviewer: Some("notebook-sonnet".to_string())
            }
        );
        assert_eq!(
            classify_summary_line(
                "built 2/2 by go go | review LAND by neon-pilot | READY for the queue, tip deadbeef1234"
            ),
            SummaryOutcome::ReadyForQueue {
                tip: Some("deadbeef1234".to_string()),
                reviewer: Some("neon-pilot".to_string())
            }
        );
        assert_eq!(
            classify_summary_line(
                "built 1/1 by go | review LAND by neon-google-plan after 0 repair rounds | land rc=1 | ci -"
            ),
            SummaryOutcome::LandingRefused {
                rc: 1,
                reviewer: Some("neon-google-plan".to_string())
            }
        );
        assert_eq!(
            classify_summary_line("built 0/3 | nothing to review").category(),
            "build_failed"
        );
        assert_eq!(
            classify_summary_line("clone-failed").category(),
            "build_failed"
        );
        assert_eq!(
            classify_summary_line("blocked by the lead").category(),
            "blocked"
        );
    }

    #[test]
    fn import_dry_run_and_apply_preserves_true_states_and_is_idempotent() {
        let root = temp_dir("fixture");
        let waves = root.join("waves");
        let l_alpha = waves.join("L/alpha");
        let l_beta = waves.join("L/beta");
        let chains = waves.join("chains");
        fs::create_dir_all(l_alpha.join("p1")).unwrap();
        fs::create_dir_all(l_alpha.join("r1")).unwrap();
        fs::create_dir_all(l_beta.join("p1")).unwrap();
        fs::create_dir_all(l_beta.join("r1")).unwrap();
        fs::create_dir_all(chains.join("alpha-L1-alpha/ctx")).unwrap();
        fs::create_dir_all(chains.join("beta-L1-beta/01-init")).unwrap();
        fs::create_dir_all(chains.join("beta-L1-beta/ctx")).unwrap();

        fs::write(
            l_alpha.join("ORDER"),
            "work order: bring the repository corbet-forge/alpha to its goal state.\n",
        )
        .unwrap();
        fs::write(
            l_alpha.join("p1/INDEX.md"),
            "| file | repo | after | what | size |\n|---|---|---|---|---|\n",
        )
        .unwrap();
        fs::write(
            l_alpha.join("r1/chains.txt"),
            "alpha-L1-alpha corbet-forge/alpha 0 0 /tmp/01-done.md\n",
        )
        .unwrap();

        fs::write(
            l_beta.join("ORDER"),
            "work order: bring the repository corbet-forge/beta to its goal state.\n",
        )
        .unwrap();
        fs::write(
            l_beta.join("p1/INDEX.md"),
            "| file | repo | after | what | size |\n|---|---|---|---|---|\n\
             | 02-use.md | corbet-forge/beta | 01-init | Use init | S |\n\
             | 01-init.md | corbet-forge/beta | none | Init crate | S |\n",
        )
        .unwrap();
        fs::write(
            l_beta.join("r1/chains.txt"),
            "beta-L1-beta corbet-forge/beta 0 0 /tmp/01-init.md /tmp/02-use.md\n",
        )
        .unwrap();

        // beta slice 01 is already built on disk (BUILDER present), not in SUMMARY.tsv yet!
        fs::write(chains.join("beta-L1-beta/ctx/BASE"), "aaaa1111\n").unwrap();
        fs::write(chains.join("beta-L1-beta/01-init/BUILDER"), "go\n").unwrap();

        // alpha landed; gamma refused landing; delta blocked.
        fs::write(waves.join("BLOCKED"), "corbet-infra/delta\n").unwrap();
        fs::write(
            chains.join("SUMMARY.tsv"),
            "alpha-L1-alpha\tcorbet-forge/alpha\tbuilt 1/1 by go | review LAND by neon | land rc=0 | ci 1 success\n\
             gamma-w3\tcorbet-forge/gamma\tbuilt 1/1 by go | review LAND by neon after 0 repair rounds | land rc=1 | ci -\n\
             delta-w3\tcorbet-infra/delta\tblocked by the lead\n",
        )
        .unwrap();

        let ledger_dir = root.join("ledger");
        let plan = scan_stopgap_dir(&root, &BTreeSet::new(), 1_700_000_000).expect("scan");

        // alpha order has empty plan + all landed => done; beta order has open slices => open.
        assert_eq!(plan.summary.orders_total, 2);
        assert_eq!(plan.summary.orders_done, 1);
        assert_eq!(plan.summary.orders_open, 1);
        // beta/01-init is already built => waiting on Review (NOT restarted to Ready!)
        assert_eq!(plan.summary.followup_reviews, 1);
        // gamma refused landing => waiting on repair Attempt!
        assert_eq!(plan.summary.followup_attempts, 1);
        // delta blocked => Held!
        assert_eq!(plan.summary.slices_held, 1);
        // alpha landed => Terminal Landed!
        assert_eq!(plan.summary.slices_landed, 1);

        // Dry-run created no ledger files.
        assert!(!ledger_dir.exists());

        // Apply once, reconcile, and apply again (idempotent).
        let ledger = Ledger::open(&ledger_dir);
        let first = ledger.import_items(plan.items.clone()).expect("apply 1");
        assert_eq!(first.created, plan.items.len());
        assert_eq!(first.skipped, 0);

        let rec = ledger.reconcile(1_700_000_001).expect("reconcile");
        assert!(rec.created_missing_successors.is_empty());

        let second = ledger.import_items(plan.items).expect("apply 2");
        assert_eq!(second.created, 0);
        assert_eq!(second.skipped, first.created);

        let _ = fs::remove_dir_all(&root);
    }
}
