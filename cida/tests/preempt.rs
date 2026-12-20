//! The preemption decision of the dispatcher (`cida::order::preempt`): the vectors, the head of
//! class 3 for the cancelled runs, and the replay of a full pool.

use cida::order::preempt::{preempt, Running, Waiting};
use cida::order::{order, order_requeued, replay, Job, Policy, Scope};
use serde_json::Value;
use std::collections::HashMap;

/// The preemption vectors. The file is the source of truth: a case added to it is run here.
const VECTORS: &str = include_str!("fixtures/preemption-vectors.json");
const POOL: &str = include_str!("fixtures/order-preempt.jsonl");

fn waiting_of(case: &Value) -> Vec<Waiting> {
    case["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| Waiting {
            handle: w["handle"].as_str().unwrap().to_string(),
            class: w["class"].as_u64().unwrap() as u8,
        })
        .collect()
}

fn running_of(case: &Value) -> Vec<Running> {
    let flag = |r: &Value, key: &str| r[key].as_bool().unwrap_or(false);
    case["running"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| Running {
            handle: r["handle"].as_str().unwrap().to_string(),
            class: r["class"].as_u64().unwrap() as u8,
            started: r["started"].as_f64().unwrap(),
            release: flag(r, "release"),
            preempted: flag(r, "preempted"),
            cancelling: flag(r, "cancelling"),
        })
        .collect()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn every_vector_case_gets_its_cancellations() {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    let cases = vectors["cases"].as_array().unwrap();
    assert!(cases.len() >= 8, "the vectors hold {} cases", cases.len());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let free = case["free_slots"].as_u64().unwrap() as usize;
        let got = preempt(&waiting_of(case), &running_of(case), free);
        assert_eq!(got.cancel, strings(&case["want_cancel"]), "cancel: {name}");
        assert_eq!(
            got.requeue,
            strings(&case["want_requeue"]),
            "requeue: {name}"
        );
    }
}

fn waiting(handle: &str, class: u8) -> Waiting {
    Waiting {
        handle: handle.to_string(),
        class,
    }
}

fn run(handle: &str, class: u8, started: f64) -> Running {
    Running {
        handle: handle.to_string(),
        class,
        started,
        release: false,
        preempted: false,
        cancelling: false,
    }
}

#[test]
fn the_input_order_within_a_class_does_not_change_the_count() {
    let runs = [run("a", 3, 1.0), run("b", 3, 2.0)];
    let a = preempt(&[waiting("x", 2), waiting("y", 1)], &runs, 1);
    let b = preempt(&[waiting("y", 1), waiting("x", 2)], &runs, 1);
    assert_eq!(a, b);
    assert_eq!(a.cancel, ["b"]);
}

#[test]
fn a_full_pool_of_class_three_runs_gives_way_once_per_better_job() {
    let runs: Vec<Running> = (0..6)
        .map(|n| run(&format!("r{n}"), 3, f64::from(n)))
        .collect();
    let mut queue: Vec<Waiting> = (0..60).map(|n| waiting(&format!("w{n}"), 3)).collect();
    // Class-3 jobs alone cancel nothing: the pool stays full of them.
    assert!(preempt(&queue, &runs, 0).cancel.is_empty());
    queue.push(waiting("landing", 1));
    let got = preempt(&queue, &runs, 0);
    assert_eq!(got.cancel, ["r5"]);
    assert_eq!(got.requeue, ["r5"]);
}

// ---- the head of class 3 ----

fn job(handle: &str, org: &str, id: u64, event: &str, git_ref: &str) -> Job {
    Job {
        handle: handle.to_string(),
        scope: Scope::new("organization", org),
        owner: org.to_string(),
        repo: "repo".to_string(),
        job_id: id,
        event: event.to_string(),
        git_ref: git_ref.to_string(),
        workflow: "ci.yml".to_string(),
        head_sha: "a".repeat(40),
        waited: 0,
        default_branch: "main".to_string(),
    }
}

fn prio() -> Policy {
    Policy {
        priority_organisations: ["org-prio".to_string()].into_iter().collect(),
        ..Policy::default()
    }
}

#[test]
fn a_requeued_job_goes_to_the_head_of_class_three_and_no_higher() {
    let jobs = vec![
        job(
            "young-first-run",
            "org-a",
            50,
            "workflow_dispatch",
            "refs/heads/main",
        ),
        job(
            "old-first-run",
            "org-b",
            10,
            "workflow_dispatch",
            "refs/heads/main",
        ),
        // Preempted runs: their jobs are old, but only the head of class 3 is theirs.
        job(
            "back-1",
            "org-c",
            20,
            "workflow_dispatch",
            "refs/heads/main",
        ),
        job(
            "back-2",
            "org-d",
            30,
            "workflow_dispatch",
            "refs/heads/main",
        ),
        job("pr", "org-a", 5, "pull_request", "refs/pull/1/head"),
        job("two", "org-prio", 70, "push", "refs/heads/wip"),
        job("one", "org-e", 80, "push", "refs/heads/main"),
    ];
    let served = HashMap::new();
    let plain = order(&jobs, &prio(), &served);
    assert_eq!(plain[..2], ["one", "two"]);
    let requeued = ["back-2".to_string(), "back-1".to_string()];
    let got = order_requeued(&jobs, &prio(), &served, &requeued);
    // Class 1 and class 2 first, then the head of class 3 in the given order, then the rest of
    // class 3 as before, then the pull request at the bottom.
    assert_eq!(got[..4], ["one", "two", "back-2", "back-1"]);
    assert_eq!(got.last().unwrap(), "pr");
    assert_eq!(got.len(), jobs.len());
    let mut rest: Vec<&String> = got[4..got.len() - 1].iter().collect();
    rest.sort();
    assert_eq!(rest, ["old-first-run", "young-first-run"]);
    // No requeue list: the plain order.
    assert_eq!(order_requeued(&jobs, &prio(), &served, &[]), plain);
    // A requeued handle that does not wait changes nothing.
    assert_eq!(
        order_requeued(&jobs, &prio(), &served, &["gone".to_string()]),
        plain
    );
}

// ---- the replay of a full pool ----

fn replay_policy() -> Policy {
    prio()
}

#[test]
fn the_landing_push_starts_within_one_turn_on_a_full_pool() {
    let snapshots = replay::parse(POOL).unwrap();
    assert_eq!(snapshots.len(), 2);
    let pool = snapshots[0].pool.as_ref().unwrap();
    assert_eq!(pool.slots, 6);
    assert_eq!(pool.running.len(), 6, "every slot holds a first run");
    assert!(pool.running.iter().all(|r| r.class == 3));
    let cmp = replay::compare(&snapshots[0], &replay_policy());
    let turn = cmp.turn.unwrap();
    assert_eq!(turn.started, ["forge-landing-push"]);
    // The youngest run was cancelled, one run for one landing push.
    assert_eq!(turn.preemption.cancel, [pool.running[5].handle.clone()]);
    assert_eq!(turn.preemption.requeue, turn.preemption.cancel);
}

#[test]
fn a_probe_dispatch_of_a_priority_organisation_preempts_after_the_landing() {
    let snapshots = replay::parse(POOL).unwrap();
    let cmp = replay::compare(&snapshots[1], &replay_policy());
    let turn = cmp.turn.unwrap();
    // The landing push holds a slot now (class 1, never cancelled); the probe is class 2.
    assert_eq!(turn.started, ["forge-probe-verify"]);
    assert_eq!(turn.preemption.cancel.len(), 1);
    assert!(!turn
        .preemption
        .cancel
        .contains(&"forge-landing-push".to_string()));
}

#[test]
fn the_replay_report_counts_the_preempted_runs() {
    let text = replay::run(POOL, &replay_policy()).unwrap();
    assert!(
        text.contains("started this turn: forge-landing-push\n"),
        "{text}"
    );
    assert!(
        text.contains("preempted: fsl-first-06\n") || text.contains("preempted: libre-first-06\n")
    );
    assert!(text.contains("preempted runs: 2 (over 2 snapshots with a pool)"));
}

#[test]
fn a_line_without_a_pool_has_no_preemption_report() {
    let text = replay::run(
        include_str!("fixtures/order-replay.jsonl"),
        &replay_policy(),
    )
    .unwrap();
    assert!(!text.contains("preempted"));
    let snapshots = replay::parse(include_str!("fixtures/order-replay.jsonl")).unwrap();
    assert!(snapshots.iter().all(|s| s.pool.is_none()));
}

#[test]
fn the_replay_refuses_a_malformed_pool() {
    let line = |extra: &str| format!("{{\"jobs\": [], {extra}}}");
    assert!(replay::parse(&line("\"slots\": 2")).is_err());
    assert!(replay::parse(&line("\"running\": []")).is_err());
    assert!(replay::parse(&line("\"slots\": -1, \"running\": []")).is_err());
    assert!(replay::parse(&line("\"slots\": 2, \"running\": [{\"handle\": \"a\"}]")).is_err());
    let bad_class =
        "\"slots\": 2, \"running\": [{\"handle\": \"a\", \"class\": 4, \"started\": 1}]";
    assert!(replay::parse(&line(bad_class)).is_err());
    let bad_flag = "\"slots\": 2, \"running\": [{\"handle\": \"a\", \"class\": 3, \"started\": 1, \"release\": 1}]";
    assert!(replay::parse(&line(bad_flag)).is_err());
    let ok = "\"slots\": 2, \"running\": [{\"handle\": \"a\", \"class\": 3, \"started\": 1}]";
    assert!(replay::parse(&line(ok)).unwrap()[0].pool.is_some());
}
