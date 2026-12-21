//! Taking over what an earlier dispatcher left running.

use super::jobs::{self, JobRecord};
use super::{Dispatcher, JobCompletion, Watched};
use crate::admit::reservations::now_epoch;
use crate::ledger::model::{ItemDetails, ItemKind, ItemState, Outcome, WorkItem};
use crate::ledger::store::LedgerState;
use std::sync::mpsc;
use std::time::{Duration, Instant};

impl Dispatcher {
    /// Move the lease of every journalled job to this process and watch it; a job that cannot be
    /// taken over is stopped, so that nothing runs unowned.
    pub(super) fn adopt_jobs(&mut self, tx: &mpsc::Sender<JobCompletion>) {
        for record in jobs::load_all(&self.opts.ledger_dir) {
            self.adopt(record, tx);
        }
    }

    fn adopt(&mut self, mut record: JobRecord, tx: &mpsc::Sender<JobCompletion>) {
        let now = now_epoch();
        let id = record.item_id.clone();
        let item = match self.ledger.get(&id) {
            Ok(Some(item)) if item.state != ItemState::Terminal => item,
            Ok(_) => {
                record.stop(&self.opts.systemctl);
                jobs::remove(&self.opts.ledger_dir, &id);
                return;
            }
            Err(e) => {
                eprintln!("cida run: cannot read {id} to adopt its job: {e}");
                return;
            }
        };
        let alive = record.alive(&self.opts.systemctl);
        let ended = record.exit_code().is_some();
        if !alive && !ended {
            // The wrapper writes its pid first: without it the job never ran.
            if record.pid_file.exists() {
                if self.lose(&item, &record.holder).is_err() {
                    return;
                }
            } else {
                let _ = self.ledger.release_lease(&id, &record.holder, now);
            }
            jobs::remove(&self.opts.ledger_dir, &id);
            return;
        }
        let old_holder = record.holder.clone();
        self.run_seq += 1;
        record.holder = format!("{}:{}", self.opts.holder_prefix, self.run_seq);
        let ttl = self.opts.config.defaults.lease_ttl_secs.max(1);
        let leased = self
            .ledger
            .adopt_lease(
                &id,
                &old_holder,
                &record.holder,
                std::process::id(),
                ttl,
                now,
            )
            .map_err(|e| e.to_string())
            .and_then(|_| jobs::save(&self.opts.ledger_dir, &record));
        if let Err(e) = leased {
            eprintln!("cida run: stopping the job of {id}, it cannot be adopted: {e}");
            record.stop(&self.opts.systemctl);
            jobs::remove(&self.opts.ledger_dir, &id);
            return;
        }
        let timeout = self
            .opts
            .config
            .executor_for(item.kind)
            .filter(|e| e.timeout_secs > 0)
            .map(|e| Duration::from_secs(e.timeout_secs));
        let running_for =
            Duration::from_secs(now.saturating_sub(record.started_epoch).max(0) as u64);
        let watched = Watched::Adopted {
            record: record.clone(),
            systemctl: self.opts.systemctl.clone(),
        };
        self.track(
            &item,
            record,
            watched,
            timeout,
            Instant::now()
                .checked_sub(running_for)
                .unwrap_or_else(Instant::now),
            now,
            tx,
        );
    }
}

/// What a planner saw: which slices the order has and how each one ended.
pub(super) fn order_signature(state: &LedgerState, order: &WorkItem) -> String {
    let ItemDetails::Order(details) = &order.details else {
        return String::new();
    };
    let mut signature = format!("plan_empty={}", details.plan_empty);
    for item in state.items.values() {
        let belongs = item.kind == ItemKind::Slice
            && (item.order_id.as_deref() == Some(order.id.as_str())
                || details.commissioned_slices.contains(&item.id));
        if belongs {
            let end = item.outcome.as_ref().map_or("open", Outcome::label);
            signature.push_str(&format!(" {}={end}", item.id));
        }
    }
    signature
}
