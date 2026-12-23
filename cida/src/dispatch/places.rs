//! The places of `cida run` in the machine's order (see `crate::admit::seats`): a ready item that
//! waits for memory holds a waiting seat, a started job a running one, like every other caller.

use std::collections::{BTreeMap, BTreeSet};

use crate::admit::seats::{self, Own, Room};
use crate::admit::{durations, never_fits, reservations, Settings};
use crate::ledger::model::ItemKind;

/// A landing and its check go first; `cida run` has no background work of its own.
fn priority(kind: ItemKind) -> u8 {
    match kind {
        ItemKind::Landing | ItemKind::Check => seats::PRIO_QUEUE,
        _ => seats::PRIO_NORMAL,
    }
}

/// One item asking to start.
pub(super) struct Ask<'a> {
    pub item: &'a str,
    pub kind: ItemKind,
    /// What it reserves when started.
    pub peak_kib: u64,
    /// What is free before anything reserved comes off (`admit::dispatch_free_kib`).
    pub free_kib: u64,
    pub floor_kib: u64,
}

#[derive(Default)]
pub(super) struct Places {
    waiting: BTreeMap<String, seats::Held>,
    running: BTreeMap<String, seats::Held>,
}

impl Places {
    /// The gate and the settings to decide `ask` with: it stands in the order, and the waiters
    /// ahead of it are counted. Keep the gate until the decision is recorded.
    pub(super) fn enter(
        &mut self,
        settings: &Settings,
        ask: &Ask,
        uid: u32,
    ) -> Result<(Option<seats::Gate>, Settings), String> {
        let mut settings = settings.clone();
        let Some(dir) = settings.seats.dir.clone() else {
            return Ok((None, settings));
        };
        // A directory of the dispatcher's own is made on first use; a shared one must exist.
        seats::prepare(&dir, settings.seats.shared)?;
        let gate = seats::gate(&dir)?;
        seats::sweep(&dir);
        let needs = ask.peak_kib.saturating_add(ask.floor_kib);
        // What can never start takes no place: others would wait for it for nothing.
        if never_fits(&settings, 0, needs, None) {
            self.waiting.remove(ask.item);
            return Ok((Some(gate), settings));
        }
        if !self.waiting.contains_key(ask.item) {
            let id = reservations::new_id();
            let held = seats::take(
                &dir,
                &id,
                priority(ask.kind),
                ask.kind.as_str(),
                ask.peak_kib,
                uid,
            )?;
            self.waiting.insert(ask.item.to_string(), held);
        }
        if let Some(held) = self.waiting.get_mut(ask.item) {
            held.asks(ask.peak_kib, needs)?;
            settings.seats.me = Some(held.seat.place.clone());
        }
        settings.seats.room = Some(Room {
            free_kib: ask.free_kib,
            want_kib: ask.peak_kib,
        });
        Ok((Some(gate), settings))
    }

    /// The id of the item's seat: its reservation takes the same one, so it is counted once.
    pub(super) fn id(&self, item: &str) -> Option<String> {
        self.waiting.get(item).map(|h| h.seat.place.id.clone())
    }

    /// The item is admitted: note whom it passed and let its seat run. Under the gate. Its job
    /// does not exist yet, so the seat covers no process tree until [`Places::covers`]: the other
    /// jobs of this dispatcher are below the same parent and are not inside this run.
    pub(super) fn admitted(
        &mut self,
        item: &str,
        settings: &Settings,
        recorded: &dyn Fn(&str) -> bool,
        own: Own,
        now: i64,
    ) -> Result<(), String> {
        let Some(mut held) = self.waiting.remove(item) else {
            return Ok(());
        };
        let noted = settings
            .seats
            .note_passes(recorded, own, now, settings.growth_window_s);
        held.seat.under = 0;
        let ran = held.run(now);
        // Kept whatever failed: a job that starts is counted by others through it.
        self.running.insert(item.to_string(), held);
        noted.and(ran)
    }

    /// The name of the item's running seat, for its job's environment.
    pub(super) fn running_id(&self, item: &str) -> Option<String> {
        self.running.get(item).map(|h| h.seat.place.id.clone())
    }

    /// The item's job runs as process `pid`: what is below it is inside the item's run.
    pub(super) fn covers(
        &mut self,
        item: &str,
        settings: &Settings,
        pid: u32,
    ) -> Result<(), String> {
        let (Some(dir), Some(held)) = (&settings.seats.dir, self.running.get_mut(item)) else {
            return Ok(());
        };
        let _gate = seats::gate(dir)?;
        held.covers(pid)
    }

    /// The item's job has ended with 0: how long it ran is part of what its class takes.
    pub(super) fn ran(&self, item: &str, settings: &Settings, now: i64) -> Result<(), String> {
        let (Some(dir), Some(held)) = (&settings.seats.dir, self.running.get(item)) else {
            return Ok(());
        };
        let Some(since) = held.seat.since else {
            return Ok(());
        };
        let seconds = u64::try_from(now.saturating_sub(since)).unwrap_or(0);
        durations::record(dir, &held.seat.class, seconds, settings.peak_window)
    }

    /// Give up the places of items that no longer wait and of jobs that no longer run.
    pub(super) fn keep(&mut self, waiting: &BTreeSet<String>, running: &dyn Fn(&str) -> bool) {
        self.waiting.retain(|item, _| waiting.contains(item));
        self.running.retain(|item, _| running(item));
    }
}
