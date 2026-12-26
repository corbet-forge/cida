//! The factory's gauges beside the stall: held work, plans owed, repeating failures, a pass owed
//! and nothing landing. Each value is the unix second a rule counts an age from. All are read off
//! the ledger and what the dispatcher wrote; nothing is remembered between two readings.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::dispatch::holds::EngineFaultEvent;
use crate::ledger::model::{HoldCause, ItemDetails, ItemKind, ItemState, Outcome, WorkItem};
use crate::ledger::store::LedgerState;

/// The fault code whose lines are of the class `unstarted`.
const UNSTARTED: &str = "ready_item_fitting_unstarted";

/// The exposition text of the five gauges. `events` are the lines of `events.jsonl`;
/// `last_pass` is when `holds.json` was written, if it ever was.
pub fn gauges(state: &LedgerState, events: &[EngineFaultEvent], last_pass: Option<i64>) -> String {
    let mut text = String::new();
    by_order(
        &mut text,
        "cida_order_held_since_timestamp_seconds",
        "Since when the engine holds the order, or something of it, for a person.",
        &held_since(state),
    );
    by_order(
        &mut text,
        "cida_order_replan_since_timestamp_seconds",
        "Since when a replan order waits for its slices.",
        &replan_since(state),
    );
    let repeating = repeating_since(state, events);
    if !repeating.is_empty() {
        let name = "cida_failure_repeating_since_timestamp_seconds";
        heading(&mut text, name, "Since when one class of failure repeats.");
        for (class, since) in repeating {
            let _ = writeln!(text, "{name}{{class=\"{}\"}} {since}", escaped(&class));
        }
    }
    if let Some(last_pass) = last_pass {
        let owed = if something_to_see_to(state) {
            last_pass
        } else {
            0
        };
        one(
            &mut text,
            "cida_pass_owed_since_timestamp_seconds",
            "The last finished dispatch pass while there is something to see to; 0 else.",
            owed,
        );
    }
    one(
        &mut text,
        "cida_landing_owed_since_timestamp_seconds",
        "Since when a slice could land and none did; 0 when none could.",
        landing_owed_since(state),
    );
    text
}

fn heading(text: &mut String, name: &str, help: &str) {
    let _ = writeln!(text, "# HELP {name} {help}\n# TYPE {name} gauge");
}

fn one(text: &mut String, name: &str, help: &str, value: i64) {
    heading(text, name, help);
    let _ = writeln!(text, "{name} {value}");
}

fn by_order(text: &mut String, name: &str, help: &str, series: &BTreeMap<(String, String), i64>) {
    if series.is_empty() {
        return;
    }
    heading(text, name, help);
    for ((repo, order), since) in series {
        let (repo, order) = (escaped(repo), escaped(order));
        let _ = writeln!(text, "{name}{{repo=\"{repo}\",order=\"{order}\"}} {since}");
    }
}

/// A label value as the exposition format writes it.
fn escaped(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Whether the engine holds the item for a person. A hold a person put is their decision, and a
/// hold taken over from a slice or an order is told where it was put.
fn held_for_a_person(item: &WorkItem) -> bool {
    item.state != ItemState::Terminal
        && item.hold.as_ref().is_some_and(|hold| match hold.cause {
            HoldCause::Manual => hold.owner.as_deref().is_some_and(|o| o.starts_with("cida")),
            HoldCause::Slice | HoldCause::Order => false,
            HoldCause::RepairBound | HoldCause::AbandonedPrerequisite | HoldCause::Unclassified => {
                true
            }
        })
}

/// A replan order whose planner has not given it a slice, and which nothing holds.
pub(super) fn plan_owed(item: &WorkItem) -> bool {
    matches!(&item.details, ItemDetails::Order(order)
        if order.replan_of.is_some() && order.commissioned_slices.is_empty())
        && !matches!(item.state, ItemState::Terminal | ItemState::Held)
        && item.hold.is_none()
}

/// The order an item is told under; a slice of no order stands for itself.
fn order_of(state: &LedgerState, item: &WorkItem) -> String {
    if item.kind == ItemKind::Order {
        return item.id.clone();
    }
    let slice = item.slice_id.as_ref().and_then(|id| state.items.get(id));
    let slice = slice.unwrap_or(item);
    let order = slice.order_id.as_ref().or(item.order_id.as_ref());
    order.unwrap_or(&slice.id).clone()
}

fn held_since(state: &LedgerState) -> BTreeMap<(String, String), i64> {
    let mut held = BTreeMap::new();
    for item in state.items.values().filter(|item| held_for_a_person(item)) {
        let since = item
            .hold
            .as_ref()
            .map_or(item.updated_at, |hold| hold.since);
        let key = (item.repo.clone(), order_of(state, item));
        let first = held.entry(key).or_insert(since);
        *first = since.min(*first);
    }
    held
}

fn replan_since(state: &LedgerState) -> BTreeMap<(String, String), i64> {
    let owed = state.items.values().filter(|item| plan_owed(item));
    owed.map(|item| ((item.repo.clone(), item.id.clone()), item.created_at))
        .collect()
}

/// The class a line of `events.jsonl` counts for, if it is a failure.
fn class_of(event: &EngineFaultEvent) -> Option<&str> {
    match event.code.as_str() {
        UNSTARTED => Some("unstarted"),
        "growing_failure_reason_class" => {
            event.reason_class.as_deref().filter(|c| *c != "review:fix")
        }
        _ => None,
    }
}

struct Episode<'a> {
    first: i64,
    last: i64,
    lines: Vec<&'a EngineFaultEvent>,
}

/// Per class, the first line of the episode that has not ended.
fn repeating_since(state: &LedgerState, events: &[EngineFaultEvent]) -> BTreeMap<String, i64> {
    let mut lines: Vec<&EngineFaultEvent> = events.iter().collect();
    lines.sort_by_key(|event| event.epoch);
    let mut episodes: BTreeMap<&str, Episode> = BTreeMap::new();
    for event in lines {
        let Some(class) = class_of(event) else {
            continue;
        };
        let episode = episodes.entry(class).or_insert(Episode {
            first: event.epoch,
            last: event.epoch,
            lines: Vec::new(),
        });
        if !episode.lines.is_empty() && ended(state, class, episode, Some(event.epoch)) {
            episode.first = event.epoch;
            episode.lines.clear();
        }
        episode.last = event.epoch;
        episode.lines.push(event);
    }
    episodes
        .into_iter()
        .filter(|(class, episode)| !ended(state, class, episode, None))
        .map(|(class, episode)| (class.to_string(), episode.first))
        .collect()
}

/// Whether every repository the episode names has moved, or had nothing left open, after its
/// last line and until `until` (now, without one).
fn ended(state: &LedgerState, class: &str, episode: &Episode, until: Option<i64>) -> bool {
    let repos: BTreeSet<&str> = episode.lines.iter().map(|e| e.repo.as_str()).collect();
    let within = |at: i64| at > episode.last && until.is_none_or(|until| at <= until);
    repos.into_iter().all(|repo| {
        let moved = if class == "unstarted" {
            started(state, repo, episode, &within)
        } else {
            state
                .items
                .values()
                .any(|item| item.repo == repo && landed(item) && within(item.updated_at))
        };
        moved || nothing_open(state, repo, episode.last, until)
    })
}

fn landed(item: &WorkItem) -> bool {
    item.kind == ItemKind::Slice && matches!(item.outcome, Some(Outcome::Landed { .. }))
}

/// Signs that something of `repo` started: a lease taken since, a job added and ended since, or
/// an item that was named as unstarted and moved on. The ledger keeps no start of an ended job.
fn started(
    state: &LedgerState,
    repo: &str,
    episode: &Episode,
    within: &dyn Fn(i64) -> bool,
) -> bool {
    let named = |id: &str| episode.lines.iter().any(|e| e.item == id);
    state.items.values().any(|item| {
        if item.repo != repo {
            return false;
        }
        match item.state {
            ItemState::Running => item.lease.as_ref().is_some_and(|l| within(l.acquired_at)),
            ItemState::Terminal => {
                item.kind != ItemKind::Slice
                    && (within(item.created_at) || named(&item.id) && within(item.updated_at))
            }
            _ => false,
        }
    })
}

/// Whether no slice or order of `repo` was open at some moment from `from` on: now, or before
/// `until` when one of them had just ended.
fn nothing_open(state: &LedgerState, repo: &str, from: i64, until: Option<i64>) -> bool {
    let work: Vec<&WorkItem> = state
        .items
        .values()
        .filter(|i| i.repo == repo && matches!(i.kind, ItemKind::Slice | ItemKind::Order))
        .collect();
    let open_at = |at: i64| {
        work.iter()
            .any(|i| i.created_at <= at && (i.state != ItemState::Terminal || i.updated_at > at))
    };
    if until.is_none() && work.iter().all(|i| i.state == ItemState::Terminal) {
        return true;
    }
    work.iter()
        .filter(|i| i.state == ItemState::Terminal)
        .map(|i| i.updated_at)
        .filter(|&at| at >= from && until.is_none_or(|until| at < until))
        .any(|at| !open_at(at))
}

fn something_to_see_to(state: &LedgerState) -> bool {
    state.items.values().any(|item| match &item.details {
        ItemDetails::Order(order) => {
            item.state == ItemState::Ready && order.commissioned_slices.is_empty()
        }
        _ => matches!(item.state, ItemState::Ready | ItemState::Running),
    })
}

/// The later of the last landing and the earliest opening among the slices that could land.
fn landing_owed_since(state: &LedgerState) -> i64 {
    let slices = || state.items.values().filter(|i| i.kind == ItemKind::Slice);
    let mut replaced: BTreeMap<&str, Vec<&WorkItem>> = BTreeMap::new();
    for slice in slices() {
        if let Some(Outcome::Superseded { by }) = &slice.outcome {
            for new in by {
                replaced.entry(new).or_default().push(slice);
            }
        }
    }
    let opened = |slice: &WorkItem| {
        let mut first = slice.created_at;
        let mut seen = BTreeSet::new();
        let mut left = vec![slice.id.as_str()];
        while let Some(id) = left.pop() {
            for old in replaced.get(id).into_iter().flatten() {
                if seen.insert(old.id.as_str()) {
                    first = first.min(old.created_at);
                    left.push(&old.id);
                }
            }
        }
        first
    };
    let open = slices()
        .filter(|s| s.state != ItemState::Terminal && !held_below(state, s))
        .map(opened)
        .min();
    let last = slices().filter(|s| landed(s)).map(|s| s.updated_at).max();
    open.map_or(0, |open| open.max(last.unwrap_or(0)))
}

/// Whether the item or a prerequisite of it, however far down, is held.
fn held_below(state: &LedgerState, item: &WorkItem) -> bool {
    let mut seen = BTreeSet::new();
    let mut left = vec![item];
    while let Some(item) = left.pop() {
        if item.state == ItemState::Held || item.hold.is_some() && item.state != ItemState::Terminal
        {
            return true;
        }
        for id in &item.prerequisites {
            if let Some(before) = state.items.get(id).filter(|_| seen.insert(id.as_str())) {
                left.push(before);
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::model::{HoldRecord, SliceClass, WorkKind, Zone};
    use crate::ledger::Ledger;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A ledger's state, changed by hand where a test needs a state that takes a long way to
    /// reach.
    struct Factory {
        ledger: Ledger,
        state: LedgerState,
    }

    impl Factory {
        fn new() -> Factory {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!("cida-gauges-{}-{n}", std::process::id()));
            crate::testsupport::gone_with_the_test(&dir);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            let ledger = Ledger::open(dir);
            let state = ledger.snapshot().expect("snapshot");
            Factory { ledger, state }
        }

        fn take(&mut self, item: WorkItem) -> String {
            let id = item.id.clone();
            self.state = self
                .ledger
                .snapshot()
                .expect("snapshot")
                .merged(&self.state);
            id
        }

        fn slice(&mut self, repo: &str, order: Option<&str>, now: i64) -> String {
            let class = SliceClass {
                zone: Zone::Public,
                work_kind: WorkKind::AgenticCoding,
            };
            let item = self
                .ledger
                .add_slice(repo, "s", order, None, &[], None, None, class, now)
                .expect("slice");
            self.take(item)
        }

        fn order(&mut self, now: i64) -> String {
            let item = self
                .ledger
                .add_order("o/r", "work", None, now)
                .expect("order");
            self.take(item)
        }

        fn item(&mut self, id: &str) -> &mut WorkItem {
            self.state.items.get_mut(id).expect("item")
        }

        fn hold(&mut self, id: &str, cause: HoldCause, owner: Option<&str>, since: i64) {
            let item = self.item(id);
            item.state = ItemState::Held;
            item.hold = Some(HoldRecord {
                reason: "r".to_string(),
                owner: owner.map(str::to_string),
                detail: None,
                since,
                cause,
            });
        }

        fn end(&mut self, id: &str, outcome: Outcome, at: i64) {
            let item = self.item(id);
            item.state = ItemState::Terminal;
            item.outcome = Some(outcome);
            item.updated_at = at;
        }

        fn land(&mut self, id: &str, at: i64) {
            self.end(
                id,
                Outcome::Landed {
                    commit_id: "c".to_string(),
                },
                at,
            );
        }

        fn text(&self, events: &[EngineFaultEvent], last_pass: Option<i64>) -> String {
            gauges(&self.state, events, last_pass)
        }

        /// The sample lines of one gauge.
        fn of(&self, name: &str, events: &[EngineFaultEvent]) -> Vec<String> {
            let name = format!("cida_{name}_since_timestamp_seconds");
            let text = self.text(events, None);
            let lines = text.lines().filter(|l| l.starts_with(&name));
            lines.map(|l| l[name.len()..].trim().to_string()).collect()
        }

        fn landing_owed(&self) -> i64 {
            self.of("landing_owed", &[])[0].parse().expect("number")
        }
    }

    trait Merged {
        fn merged(self, edited: &LedgerState) -> LedgerState;
    }

    /// The ledger's items, those changed by hand kept as they were changed.
    impl Merged for LedgerState {
        fn merged(mut self, edited: &LedgerState) -> LedgerState {
            for (id, item) in &edited.items {
                self.items.insert(id.clone(), item.clone());
            }
            self
        }
    }

    fn line(class: &str, item: &str, repo: &str, epoch: i64) -> EngineFaultEvent {
        let mut event = crate::dispatch::holds::EngineFaultEvent {
            ts: String::new(),
            epoch,
            event: "engine_fault".to_string(),
            code: "growing_failure_reason_class".to_string(),
            item: item.to_string(),
            kind: "check".to_string(),
            repo: repo.to_string(),
            unstarted_secs: 0,
            free_bytes: 0,
            reservations_bytes: 0,
            allowance_bytes: 0,
            detail: String::new(),
            reason_class: Some(class.to_string()),
            class_count: Some(3),
        };
        if class == "unstarted" {
            event.code = UNSTARTED.to_string();
            event.reason_class = None;
        }
        event
    }

    #[test]
    fn work_the_engine_holds_for_a_person_is_told_once_per_order() {
        let mut f = Factory::new();
        let order = f.order(10);
        let (one, two) = (
            f.slice("o/r", Some(&order), 20),
            f.slice("o/r", Some(&order), 20),
        );
        let alone = f.slice("o/r", None, 30);
        assert_eq!(f.of("order_held", &[]), [""; 0]);

        f.hold(&one, HoldCause::RepairBound, None, 50);
        f.hold(&two, HoldCause::Manual, Some("cida-run"), 40);
        f.hold(&alone, HoldCause::Unclassified, None, 60);
        assert_eq!(
            f.of("order_held", &[]),
            [
                format!("{{repo=\"o/r\",order=\"{order}\"}} 40"),
                format!("{{repo=\"o/r\",order=\"{alone}\"}} 60"),
            ]
        );

        // A person's own hold, and one taken over from above, say nothing.
        f.hold(&one, HoldCause::Manual, Some("ada"), 50);
        f.hold(&two, HoldCause::Order, None, 40);
        f.land(&alone, 70);
        assert_eq!(f.of("order_held", &[]), [""; 0]);
    }

    #[test]
    fn a_replan_order_without_a_slice_is_owed_a_plan() {
        let mut f = Factory::new();
        let order = f.order(100);
        assert_eq!(f.of("order_replan", &[]), [""; 0], "no replan");
        let ItemDetails::Order(details) = &mut f.item(&order).details else {
            panic!("order");
        };
        details.replan_of = Some("slc-x".to_string());
        f.item(&order).updated_at = 900;
        assert_eq!(
            f.of("order_replan", &[]),
            [format!("{{repo=\"o/r\",order=\"{order}\"}} 100")]
        );
        // It is not told as waiting work too.
        assert_eq!(crate::ledger::waiting_since(&f.state, 1000), 0);

        f.hold(&order, HoldCause::Manual, Some("ada"), 200);
        assert_eq!(f.of("order_replan", &[]), [""; 0], "held");
        f.item(&order).hold = None;
        f.item(&order).state = ItemState::Terminal;
        assert_eq!(f.of("order_replan", &[]), [""; 0], "closed");
        f.item(&order).state = ItemState::Ready;
        let ItemDetails::Order(details) = &mut f.item(&order).details else {
            panic!("order");
        };
        details.commissioned_slices = vec!["slc-y".to_string()];
        assert_eq!(f.of("order_replan", &[]), [""; 0], "planned");
    }

    #[test]
    fn a_class_of_failure_repeats_until_its_repositories_moved() {
        let mut f = Factory::new();
        let a = f.slice("o/a", None, 10);
        let b = f.slice("o/b", None, 10);
        let events = [
            line("check:red", "x", "o/a", 100),
            line("review:fix", "x", "o/a", 100),
            line("check:red", "y", "o/b", 200),
        ];
        let red = |since: i64| vec![format!("{{class=\"check:red\"}} {since}")];
        assert_eq!(f.of("failure_repeating", &events), red(100));

        // Both repositories have to land after the last line of the class.
        f.land(&b, 300);
        assert_eq!(f.of("failure_repeating", &events), red(100));
        f.land(&a, 250);
        assert_eq!(f.of("failure_repeating", &events), [""; 0]);

        // It stays ended, and a later line begins a new episode.
        f.slice("o/a", None, 400);
        assert_eq!(f.of("failure_repeating", &events), [""; 0]);
        let mut later = events.to_vec();
        later.push(line("check:red", "z", "o/a", 500));
        assert_eq!(f.of("failure_repeating", &later), red(500));
    }

    #[test]
    fn a_repository_with_nothing_open_ends_the_episode() {
        let mut f = Factory::new();
        let a = f.slice("o/a", None, 10);
        let events = [line("check:red", "x", "o/a", 100)];
        f.end(&a, Outcome::Done, 150);
        assert_eq!(f.of("failure_repeating", &events), [""; 0]);
        // Work added afterwards does not bring the old episode back.
        f.slice("o/a", None, 200);
        assert_eq!(f.of("failure_repeating", &events), [""; 0]);
    }

    #[test]
    fn unstarted_ends_when_something_started() {
        let mut f = Factory::new();
        let a = f.slice("o/a", None, 10);
        let attempt = f.ledger.commission_attempt(&a, 20).expect("attempt");
        let attempt = f.take(attempt);
        let events = [line("unstarted", &attempt, "o/a", 100)];
        let owed = vec!["{class=\"unstarted\"} 100".to_string()];
        assert_eq!(f.of("failure_repeating", &events), owed);
        // A landing from before the start of anything does not count as a start.
        f.item(&attempt).state = ItemState::Running;
        f.item(&attempt).lease = Some(crate::ledger::model::Lease {
            holder: "w".to_string(),
            pid: 0,
            boot_id: String::new(),
            pid_starttime: None,
            acquired_at: 90,
            renewed_at: 90,
            expires_at: 900,
        });
        assert_eq!(f.of("failure_repeating", &events), owed);
        f.item(&attempt).lease.as_mut().expect("lease").acquired_at = 110;
        assert_eq!(f.of("failure_repeating", &events), [""; 0]);
    }

    #[test]
    fn a_pass_is_owed_only_while_there_is_something_to_see_to() {
        let mut f = Factory::new();
        let name = "cida_pass_owed_since_timestamp_seconds";
        assert!(!f.text(&[], None).contains(name));
        assert!(f.text(&[], Some(70)).contains(&format!("\n{name} 0\n")));
        let order = f.order(10);
        assert!(f.text(&[], Some(70)).contains(&format!("\n{name} 70\n")));
        f.hold(&order, HoldCause::Manual, Some("ada"), 20);
        assert!(f.text(&[], Some(70)).contains(&format!("\n{name} 0\n")));
        f.slice("o/r", None, 30);
        assert!(f.text(&[], Some(70)).contains(&format!("\n{name} 70\n")));
    }

    #[test]
    fn a_landing_is_owed_since_the_later_of_the_last_one_and_the_first_opening() {
        let mut f = Factory::new();
        assert_eq!(f.landing_owed(), 0);
        let first = f.slice("o/r", None, 100);
        let second = f.slice("o/r", None, 200);
        assert_eq!(f.landing_owed(), 100);

        // A replaced slice counts from the first one, through every replacement.
        let third = f.slice("o/r", None, 300);
        let by = |id: &str| Outcome::Superseded {
            by: vec![id.to_string()],
        };
        f.end(&first, by(&second), 250);
        f.end(&second, by(&third), 350);
        assert_eq!(f.landing_owed(), 100);

        // Held itself or behind something held, it could not land.
        let other = f.slice("o/r", None, 400);
        f.item(&other).prerequisites = vec![third.clone()];
        f.hold(&third, HoldCause::Manual, Some("ada"), 420);
        assert_eq!(f.landing_owed(), 0);
        f.item(&third).state = ItemState::Ready;
        f.item(&third).hold = None;

        // Somebody else landed since: the clock starts again.
        let landed = f.slice("o/r", None, 450);
        f.land(&landed, 500);
        assert_eq!(f.landing_owed(), 500);
        f.land(&third, 600);
        f.land(&other, 600);
        assert_eq!(f.landing_owed(), 0);
    }

    /// The whole way through the ledger's own records: a landing is one, and nothing is owed.
    #[test]
    fn a_landing_recorded_by_the_ledger_counts() {
        let mut f = Factory::new();
        let slice = f.slice("o/r", None, 100);
        f.slice("o/r", None, 200);
        let attempt = f.ledger.commission_attempt(&slice, 110).expect("attempt");
        let next = |f: &Factory, id: &str, outcome: Outcome, now: i64| {
            let recorded = f.ledger.record_outcome(id, outcome, now).expect("outcome");
            recorded.created.first().map(|c| c.id.clone())
        };
        let passed = Outcome::Passed {
            commit_id: "c1".to_string(),
            commit_ref: String::new(),
            base_commit: Some("b0".to_string()),
            builder: Some("b".to_string()),
            builder_maker: Some("a".to_string()),
            builder_session: None,
            peak_kib: None,
        };
        let review = next(&f, &attempt.id, passed, 120).expect("review");
        let land = Outcome::Land {
            reviewer: "r".to_string(),
            reviewer_kind: Default::default(),
            reviewer_maker: "other".to_string(),
            reviewed_base: "b0".to_string(),
            reviewed_tip: "c1".to_string(),
            reviewer_session: None,
        };
        let check = next(&f, &review, land, 130).expect("check");
        let landing = next(&f, &check, Outcome::Green, 140).expect("landing");
        let landed = Outcome::Landed {
            commit_id: "c1".to_string(),
        };
        next(&f, &landing, landed, 900);
        f.state = f.ledger.snapshot().expect("snapshot");
        assert_eq!(f.landing_owed(), 900);
    }

    #[test]
    fn a_label_value_is_escaped() {
        assert_eq!(escaped("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }
}
