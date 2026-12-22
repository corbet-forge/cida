//! A builder or reviewer of ours that outgrew its declared size. Most of the time nothing is done:
//! it is noted, and its measured peak is what the next one reserves. Only while memory is really
//! short is the one furthest over its size stopped, one at a time. A check is watched only where
//! the declaration lists `check` in `stoppable_classes`.

use super::finish::event;
use super::Dispatcher;
use crate::admit::probe::SensorReading;
use crate::admit::reservations::{self, ResState};
use crate::ledger::model::ItemKind;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

impl Dispatcher {
    pub(super) fn watch_sizes(&mut self, reading: &SensorReading, now: i64) {
        let table = reservations::peek_reservations(&self.opts.state_dir, &self.boot_id);
        let mut furthest: Option<(u64, String, String)> = None;
        let mut noted = Vec::new();
        let mut stopping = false;
        let checks = self
            .opts
            .admit_settings
            .stoppable_classes
            .iter()
            .any(|class| class == ItemKind::Check.as_str());
        for (id, job) in &mut self.active_jobs {
            stopping |= job.stopped_for.is_some();
            let watched = matches!(job.kind, ItemKind::Attempt | ItemKind::Review)
                || (checks && job.kind == ItemKind::Check);
            if !watched {
                continue;
            }
            // Only a scope this engine started is armed under its own reservation.
            let Some(res) = table
                .items
                .iter()
                .find(|r| r.id == job.record.reservation_id && r.state == ResState::Armed)
            else {
                continue;
            };
            let Some(used) = res.cgroup.as_deref().and_then(|cgroup| {
                let dir = reservations::cgroup_dir(&self.opts.cgroup_root, cgroup);
                reservations::committed_kib(&dir)
            }) else {
                continue;
            };
            job.seen_kib = job.seen_kib.max(used);
            let Some(excess) = used.checked_sub(res.peak_kib).filter(|&e| e > 0) else {
                continue;
            };
            let what = format!(
                "used {} MiB of a declared {} MiB",
                used / 1024,
                res.peak_kib / 1024
            );
            if !std::mem::replace(&mut job.over_noted, true) {
                noted.push(event(
                    "over_declared_size",
                    id,
                    job.kind,
                    &job.repo,
                    &what,
                    now,
                ));
            }
            if furthest.as_ref().is_none_or(|(most, ..)| excess > *most) {
                furthest = Some((excess, id.clone(), what));
            }
        }
        for note in noted {
            self.emit_fault(&note);
        }

        // Short, not merely used: pages are being read back from swap and little is available.
        let short = reading
            .swapin_pages_per_s
            .is_some_and(|rate| rate >= self.opts.admit_settings.swapin_gate_per_s)
            && reading.headroom_kib < self.rule.headroom_floor_kib;
        if !short {
            self.short_since = None;
            return;
        }
        let since = *self.short_since.get_or_insert_with(Instant::now);
        let defaults = &self.opts.config.defaults;
        let long_enough = Duration::from_secs(
            defaults
                .pressure_window_secs
                .saturating_mul(defaults.pressure_windows as u64),
        );
        if stopping || since.elapsed() < long_enough {
            return;
        }
        if !self.opts.admit_settings.stop_over_reservation {
            return;
        }
        let Some((_, id, what)) = furthest else {
            return;
        };
        let Some(job) = self.active_jobs.get_mut(&id) else {
            return;
        };
        let why = format!("stopped while memory was short: it {what}");
        job.stopped_for = Some(why.clone());
        // The watcher stops the job's own scope, nothing else.
        job.kill_flag.store(true, Ordering::Release);
        let stop = event("stopped_over_size", &id, job.kind, &job.repo, &why, now);
        self.stats.faults += 1;
        self.emit_fault(&stop);
        // Look again before stopping another.
        self.short_since = None;
    }
}
