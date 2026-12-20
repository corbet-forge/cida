//! The job order of the runner dispatcher (`cida::order`): the dispatch-class vectors, landing
//! checks first, fairness, promotion and the replay of a recorded queue.

use cida::order::replay;
use cida::order::{
    classify, effective_class, fair_order, order, promotion_age_from, Job, Policy, Scope,
    MIN_WINDOW_SECS,
};
use serde_json::Value;
use std::collections::HashMap;

/// The dispatch-class vectors. The file is the source of truth: a case added to it is run here.
const VECTORS: &str = include_str!("fixtures/dispatch-class-vectors.json");
const REPLAY: &str = include_str!("fixtures/order-replay.jsonl");

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn policy() -> Policy {
    let set = |items: &[&str]| items.iter().map(|s| s.to_string()).collect();
    Policy {
        infra_repositories: set(&["org-infra/deploy"]),
        priority_organisations: set(&["org-infra", "org-prio", "org-prio-b", "org-prio-c"]),
        promotion_age: None,
    }
}

/// The policy the vectors file declares for its cases.
fn vector_policy() -> Policy {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    let list = |key: &str| {
        vectors["policy"][key]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };
    Policy {
        infra_repositories: list("infra_repos"),
        priority_organisations: list("priority_orgs"),
        promotion_age: None,
    }
}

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
        head_sha: HEAD.to_string(),
        waited: 0,
        default_branch: "main".to_string(),
    }
}

/// A first run: a dispatch of an organisation that is not a priority organisation (class 3).
fn dispatch3(handle: &str, org: &str, id: u64) -> Job {
    job(handle, org, id, "workflow_dispatch", "refs/heads/main")
}

fn push_main(handle: &str, org: &str, id: u64) -> Job {
    job(handle, org, id, "push", "refs/heads/main")
}

fn no_served() -> HashMap<Scope, f64> {
    HashMap::new()
}

// ---- the vectors ----

/// The vectors keep the dispatcher's present rule for everything but a dispatch: there a schedule
/// and any other push are class 2. In this module only the other pushes of a priority organisation
/// are class 2; a schedule and the pushes of other organisations are class 3. Each case that
/// differs by design is named here with the class it ranks in. Every other case is checked
/// against its `want_class` as the file says.
const DIFFERS_BY_DESIGN: &[(&str, u8)] = &[
    ("push to another branch: unchanged", 3),
    ("schedule: unchanged", 3),
];

fn vector_job(case: &Value) -> Job {
    let run = &case["run"];
    let payload: Value = serde_json::from_str(run["event_payload"].as_str().unwrap()).unwrap();
    let repository = case["repo"].as_str().unwrap();
    let (owner, repo) = repository.split_once('/').unwrap();
    Job {
        handle: case["name"].as_str().unwrap().to_string(),
        scope: Scope::new("organization", owner),
        owner: owner.to_string(),
        repo: repo.to_string(),
        job_id: 1,
        event: run["event"].as_str().unwrap().to_string(),
        git_ref: payload["ref"].as_str().unwrap().to_string(),
        workflow: run["workflow_id"].as_str().unwrap().to_string(),
        head_sha: run["head_sha"].as_str().unwrap().to_string(),
        waited: 0,
        default_branch: payload["repository"]["default_branch"]
            .as_str()
            .unwrap()
            .to_string(),
    }
}

#[test]
fn every_vector_case_gets_its_class() {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    let cases = vectors["cases"].as_array().unwrap();
    assert!(cases.len() >= 13, "the vectors lost cases");
    let mut by_design = 0;
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let want = case["want_class"].as_u64().unwrap() as u8;
        let want = match DIFFERS_BY_DESIGN.iter().find(|(n, _)| name.starts_with(n)) {
            Some((_, class)) => {
                by_design += 1;
                assert_ne!(
                    *class, want,
                    "{name}: no longer differs, drop the exception"
                );
                *class
            }
            None => want,
        };
        let got = classify(&vector_job(case), &vector_policy());
        assert_eq!(got, want, "{name}");
    }
    assert_eq!(
        by_design,
        DIFFERS_BY_DESIGN.len(),
        "an exception names no case"
    );
}

// ---- the classes ----

#[test]
fn a_dispatch_is_class_three_unless_a_priority_organisation_owns_it() {
    let p = policy();
    let first_run = job("f", "org-libre", 1, "workflow_dispatch", "refs/heads/main");
    assert_eq!(classify(&first_run, &p), 3);
    let probe = job(
        "p",
        "org-prio",
        1,
        "workflow_dispatch",
        "refs/heads/probe/x",
    );
    assert_eq!(classify(&probe, &p), 2);
    let mut release = job("r", "org-libre", 1, "workflow_dispatch", "refs/heads/main");
    release.workflow = "release.yml".to_string();
    assert_eq!(classify(&release, &p), 1);
}

#[test]
fn pushes_releases_and_the_bot() {
    let p = policy();
    let tag = job("t", "org-libre", 1, "push", "refs/tags/v1.0.0");
    assert_eq!(classify(&tag, &p), 1);
    let batch = job("b", "org-libre", 1, "push", "refs/heads/queue-batch/3");
    assert_eq!(classify(&batch, &p), 1);
    assert_eq!(classify(&push_main("m", "org-libre", 1), &p), 1);
    let mut other_default = push_main("o", "org-libre", 1);
    other_default.default_branch = "trunk".to_string();
    assert_eq!(classify(&other_default, &p), 3);
    let branch = job("p", "org-prio", 1, "push", "refs/heads/work");
    assert_eq!(classify(&branch, &p), 2);
    let foreign = job("q", "org-libre", 1, "push", "refs/heads/work");
    assert_eq!(classify(&foreign, &p), 3);
    let bot = job("r", "org-prio", 1, "push", "refs/heads/renovate/serde-1.x");
    assert_eq!(classify(&bot, &p), 3);
    for file in [
        "release.yml",
        "release.yaml",
        ".forgejo/workflows/release.yml",
    ] {
        let mut rel = job("w", "org-libre", 1, "schedule", "refs/heads/main");
        rel.workflow = file.to_string();
        assert_eq!(classify(&rel, &p), 1, "{file}");
    }
    let cron = job("s", "org-prio", 1, "schedule", "refs/heads/main");
    assert_eq!(classify(&cron, &p), 3);
    let mut infra = job("i", "org-infra", 1, "schedule", "refs/heads/main");
    infra.repo = "deploy".to_string();
    assert_eq!(classify(&infra, &p), 0);
}

#[test]
fn an_infra_repository_is_class_zero_only_for_delivery() {
    let p = policy();
    let infra = |handle: &str, event: &str, git_ref: &str| {
        let mut j = job(handle, "org-infra", 1, event, git_ref);
        j.repo = "deploy".to_string();
        j
    };
    // Delivery: class 0.
    for (event, git_ref) in [
        ("push", "refs/heads/main"),
        ("schedule", "refs/heads/main"),
        ("workflow_dispatch", "refs/heads/work"),
        ("push", "refs/heads/queue/7"),
        ("push", "refs/heads/queue-batch/7"),
        ("push", "refs/tags/v1.0.0"),
    ] {
        assert_eq!(
            classify(&infra("d", event, git_ref), &p),
            0,
            "{event} {git_ref}"
        );
    }
    let mut release = infra("r", "push", "refs/heads/work");
    release.workflow = "release.yaml".to_string();
    assert_eq!(classify(&release, &p), 0);
    // Not delivery: the normal rules, the organisation being a priority organisation.
    assert_eq!(classify(&infra("w", "push", "refs/heads/work"), &p), 2);
    assert_eq!(
        classify(&infra("pr", "pull_request", "refs/pull/3/head"), &p),
        3
    );
    assert_eq!(
        classify(&infra("bot", "push", "refs/heads/renovate/x"), &p),
        3
    );
    let mut outside = p.clone();
    outside.priority_organisations.clear();
    assert_eq!(
        classify(&infra("w", "push", "refs/heads/work"), &outside),
        3
    );
}

#[test]
fn an_unreadable_run_of_an_infra_repository_stays_class_zero() {
    let p = policy();
    let mut unreadable = job("u", "org-infra", 1, "", "");
    unreadable.repo = "deploy".to_string();
    assert_eq!(classify(&unreadable, &p), 0);
    // Elsewhere it is nothing special: class 3.
    let other = job("o", "org-libre", 1, "", "");
    assert_eq!(classify(&other, &p), 3);
}

// ---- the order ----

#[test]
fn a_landing_push_that_arrives_later_is_served_first() {
    let mut jobs: Vec<Job> = (0..60)
        .map(|i| dispatch3(&format!("d{i}"), "org-libre", 100 + i))
        .collect();
    jobs.push(push_main("landing", "org-prio", 1000));
    let got = order(&jobs, &policy(), &no_served());
    assert_eq!(got.len(), 61);
    assert_eq!(got[0], "landing");
}

#[test]
fn classes_are_served_in_turn() {
    let jobs = vec![
        dispatch3("c3", "org-libre", 1),
        job("c2", "org-prio", 2, "push", "refs/heads/work"),
        push_main("c1", "org-libre", 3),
        {
            let mut i = job("c0", "org-infra", 4, "push", "refs/heads/main");
            i.repo = "deploy".to_string();
            i
        },
    ];
    assert_eq!(
        order(&jobs, &policy(), &no_served()),
        ["c0", "c1", "c2", "c3"]
    );
}

#[test]
fn scopes_take_turns_within_a_class() {
    let mut jobs = Vec::new();
    for i in 0..3 {
        jobs.push(dispatch3(&format!("a{i}"), "org-a", 10 + i));
    }
    for i in 0..2 {
        jobs.push(dispatch3(&format!("b{i}"), "org-b", 20 + i));
    }
    // a's oldest job is older: a first, then b, and so on.
    let got = order(&jobs, &policy(), &no_served());
    assert_eq!(got, ["a0", "b0", "a1", "b1", "a2"]);
}

#[test]
fn each_scope_serves_oldest_first() {
    let jobs = vec![
        dispatch3("young", "org-a", 30),
        dispatch3("old", "org-a", 10),
        dispatch3("mid", "org-a", 20),
    ];
    assert_eq!(
        order(&jobs, &policy(), &no_served()),
        ["old", "mid", "young"]
    );
}

#[test]
fn the_scope_served_longest_ago_goes_first() {
    let jobs = vec![
        dispatch3("a0", "org-a", 10),
        dispatch3("b0", "org-b", 20),
        dispatch3("c0", "org-c", 30),
    ];
    let mut served = HashMap::new();
    served.insert(Scope::new("organization", "org-a"), 500.0);
    served.insert(Scope::new("organization", "org-b"), 100.0);
    // org-c was never served: first; then org-b (100), then org-a (500).
    assert_eq!(order(&jobs, &policy(), &served), ["c0", "b0", "a0"]);
    // The same scopes with equal times: the oldest job decides.
    served.insert(Scope::new("organization", "org-a"), 100.0);
    served.insert(Scope::new("organization", "org-c"), 100.0);
    assert_eq!(order(&jobs, &policy(), &served), ["a0", "b0", "c0"]);
}

#[test]
fn fair_order_alone_serves_what_it_is_given() {
    let a = dispatch3("a", "org-a", 2);
    let b = dispatch3("b", "org-b", 1);
    assert_eq!(fair_order(&[&a, &b], &no_served()), ["b", "a"]);
    assert!(fair_order(&[], &no_served()).is_empty());
}

#[test]
fn pull_requests_stay_at_the_bottom_of_class_three() {
    let pr = job("pr", "org-libre", 1, "pull_request", "refs/pull/3/head");
    let jobs = vec![
        pr,
        dispatch3("d", "org-libre", 2),
        job("bot", "org-libre", 3, "push", "refs/heads/renovate/x"),
        job("cron", "org-fsl", 4, "schedule", "refs/heads/main"),
    ];
    let got = order(&jobs, &policy(), &no_served());
    assert_eq!(got.last().map(String::as_str), Some("pr"));
    assert_eq!(got.len(), 4);
}

// ---- promotion ----

#[test]
fn a_class_three_job_past_the_promotion_age_ranks_as_class_two() {
    let mut p = policy();
    p.promotion_age = Some(3600);
    let mut old = dispatch3("old", "org-libre", 5);
    old.waited = 3601;
    let mut fresh = dispatch3("fresh", "org-libre", 1);
    fresh.waited = 3600; // not more than the age
    let class2 = job("c2", "org-prio", 100, "push", "refs/heads/work");
    let class1 = push_main("c1", "org-fsl", 200);
    assert_eq!(effective_class(&old, &p), 2);
    assert_eq!(effective_class(&fresh, &p), 3);
    // The promoted job is a member of class 2: behind class 1, served in turn with class 2.
    let jobs = vec![fresh, old, class2, class1];
    let got = order(&jobs, &p, &no_served());
    assert_eq!(got[0], "c1");
    assert_eq!(got.last().map(String::as_str), Some("fresh"));
    let mut middle = got[1..3].to_vec();
    middle.sort();
    assert_eq!(middle, ["c2", "old"]);
}

#[test]
fn promotion_never_reaches_class_one_or_zero() {
    let mut p = policy();
    p.promotion_age = Some(0);
    let mut waiting = dispatch3("w", "org-libre", 1);
    waiting.waited = 1_000_000;
    assert_eq!(effective_class(&waiting, &p), 2);
    // Class 1 and 0 are untouched whatever they waited.
    let mut c1 = push_main("c1", "org-libre", 2);
    c1.waited = 1_000_000;
    assert_eq!(effective_class(&c1, &p), 1);
    let mut c0 = job("c0", "org-infra", 3, "push", "refs/heads/main");
    c0.repo = "deploy".to_string();
    assert_eq!(effective_class(&c0, &p), 0);
    // A job never promoted stays where it is without an age.
    p.promotion_age = None;
    assert_eq!(effective_class(&waiting, &p), 3);
}

#[test]
fn a_promoted_job_beats_unpromoted_class_three_but_not_class_one() {
    let mut p = policy();
    p.promotion_age = Some(100);
    let mut jobs: Vec<Job> = (0..5)
        .map(|i| dispatch3(&format!("d{i}"), "org-libre", 10 + i))
        .collect();
    let mut late = dispatch3("late", "org-fsl", 900);
    late.waited = 101;
    jobs.push(late);
    jobs.push(push_main("landing", "org-prio", 1000));
    let got = order(&jobs, &p, &no_served());
    assert_eq!(&got[..2], ["landing", "late"]);
}

#[test]
fn the_promotion_age_is_the_longest_class_one_wait_of_a_window_of_six_hours() {
    let waits = [30, 600, 45];
    assert_eq!(promotion_age_from(&waits, MIN_WINDOW_SECS), Some(600));
    assert_eq!(promotion_age_from(&waits, 10 * 3600), Some(600));
    assert_eq!(promotion_age_from(&waits, MIN_WINDOW_SECS - 1), None);
    assert_eq!(promotion_age_from(&[], 24 * 3600), None);
}

// ---- the replay ----

fn replay_policy() -> Policy {
    let mut p = policy();
    p.infra_repositories.clear();
    p
}

#[test]
fn the_replay_fixture_serves_the_landing_check_first() {
    let snapshots = replay::parse(REPLAY).unwrap();
    assert_eq!(snapshots.len(), 2);
    for snapshot in &snapshots {
        let cmp = replay::compare(snapshot, &replay_policy());
        assert_eq!(cmp.new[0], "forge-landing-push", "{}", snapshot.label);
        // The old order served it behind the first runs of the two other scopes.
        assert!(cmp.old[0] != "forge-landing-push", "{}", snapshot.label);
        let moved = cmp
            .changes
            .iter()
            .find(|c| c.handle == "forge-landing-push")
            .unwrap();
        assert_eq!(
            (moved.new_position, moved.old_class, moved.new_class),
            (1, 1, 1)
        );
        assert!(moved.old_position > 1);
        // The probe dispatch of the same organisation is class 2 and follows it; every first
        // run is class 3 and waits behind both.
        assert_eq!(cmp.new[1], "forge-probe-verify", "{}", snapshot.label);
        assert!(cmp
            .changes
            .iter()
            .filter(|c| c.handle.contains("-first-"))
            .all(|c| c.old_class == 1 && c.new_class == 3 && c.new_position > c.old_position));
        assert!(cmp.longest_class3_new > 0);
    }
}

#[test]
fn the_replay_report_names_the_moves_and_the_longest_wait() {
    let text = replay::run(REPLAY, &replay_policy()).unwrap();
    assert!(text.contains("snapshot 1 (2026-12-20T12:31:40Z): 68 waiting"));
    assert!(text.contains("snapshot 2 (2026-12-20T12:31:50Z): 66 waiting"));
    assert!(text.contains("forge-landing-push: position 3 -> 1, class 1 -> 1"));
    assert!(text.contains("forge-probe-verify: position 6 -> 2, class 1 -> 2"));
    assert!(text.contains("longest class-3 wait seen, new classes: 81 s"));
    assert!(text.contains("longest class-3 wait seen, old classes: 0 s"));
}

#[test]
fn the_replay_refuses_a_malformed_line() {
    let err = replay::parse("{\"jobs\": [{\"handle\": \"x\"}]}").unwrap_err();
    assert!(err.starts_with("line 1: "), "{err}");
    assert!(replay::parse("not json").is_err());
    assert!(replay::parse("{\"time\": \"t\"}").is_err());
    assert!(replay::parse("\n\n").unwrap().is_empty());
}
