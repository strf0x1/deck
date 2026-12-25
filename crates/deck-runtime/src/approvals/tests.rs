//! Queue behaviour: deduplication, expiry, decision scopes, leases and the
//! bounded hold, with shortened timings.

use super::*;
use std::process::Command;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("deck-approvals-{name}-{}-{}", std::process::id(), now_ms()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A checkout with one commit, for rules whose project id must resolve.
fn repo(name: &str) -> PathBuf {
    let dir = scratch(name);
    let git = |args: &[&str]| {
        let status = Command::new("git").arg("-C").arg(&dir).args(args).status().unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "--quiet", "-b", "main"]);
    git(&["config", "user.name", "Ada Lovelace"]);
    git(&["config", "user.email", "ada@example.com"]);
    fs::write(dir.join("README.md"), format!("{name}\n")).unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "--quiet", "-m", name]);
    dir
}

fn project_rule(id: &str, project: &str, destination: &str) -> Grant {
    Grant {
        id: id.into(),
        task: None,
        project: Some(project.into()),
        gateway: "web".into(),
        operation: "connect".into(),
        destination: destination.into(),
        credential: None,
        scope: Scope::Project,
        expires_ms: None,
        reviewed: None,
    }
}

fn incoming(task: &str, project: &str, destination: &str) -> Incoming {
    Incoming {
        task: task.into(),
        project: project.into(),
        session: None,
        gateway: "model".into(),
        operation: "chat_completions".into(),
        destination: destination.into(),
        credential: Some("OPENAI_API_KEY".into()),
        details: Details {
            method: Some("POST".into()),
            path: Some("/v1/chat/completions".into()),
            size: Some(0),
            identity: None,
            summary: None,
        },
        reason: None,
        coverage: None,
        approvals: None,
    }
}

#[test]
fn a_publish_summary_rides_in_the_details() {
    let details: Details = serde_json::from_value(serde_json::json!({
        "summary": { "subject": "Add the gateway", "count": 2 }
    }))
    .unwrap();
    assert_eq!(details.summary, Some(Summary { subject: "Add the gateway".into(), count: 2 }));
}

fn fast() -> Settings {
    Settings {
        hold: Duration::from_secs(2),
        pending: Duration::from_millis(80),
        keep: Duration::from_millis(80),
        once: Duration::from_millis(200),
        timed: super::TIMED,
        task: super::TASK,
    }
}

/// Tests that are not about expiry must not lose their item to a slow runner.
/// Production waits for the user; five seconds is plenty for a test, and the
/// 80 ms `fast` window stays reserved for the expiry test.
fn steady() -> Settings {
    Settings {
        hold: Duration::from_secs(2),
        pending: Duration::from_secs(5),
        keep: Duration::from_secs(5),
        once: Duration::from_millis(200),
        timed: super::TIMED,
        task: super::TASK,
    }
}

#[test]
fn timed_decision_keeps_one_absolute_deadline_across_observations_and_reuse() {
    let dir = scratch("timed-deadline");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let request = incoming("t", "/w", "registry.example:443");
    let item = boundary.submit(request.clone()).unwrap();

    let decided = boundary.decide(&item.id, Decision::Timed).unwrap();
    let expires_at_ms = decided.grant_expires_ms.expect("timed decision has a deadline");
    assert_eq!(decided.state, State::Allowed(Scope::Timed));
    assert_eq!(boundary.status("t", &item.id).unwrap().unwrap().grant_expires_ms, Some(expires_at_ms));

    let reused = boundary.submit(request).unwrap();
    assert_eq!(reused.state, State::Allowed(Scope::Timed));
    assert_eq!(reused.grant_expires_ms, Some(expires_at_ms));

    assert_eq!(
        boundary.submit(incoming("other-task", "/w", "registry.example:443")).unwrap().state,
        State::Pending,
        "a timed grant is isolated to its task"
    );
    assert_eq!(
        boundary.submit(incoming("t", "/w", "other.example:443")).unwrap().state,
        State::Pending,
        "a timed grant is isolated to its reviewed authority"
    );

    drop(boundary);
    let reopened = Boundary::with_settings(&dir, steady()).unwrap();
    let reused = reopened.submit(incoming("t", "/w", "registry.example:443")).unwrap();
    assert_eq!(reused.grant_expires_ms, Some(expires_at_ms), "restart cannot renew the deadline");
    let grant = reopened.grants("t").unwrap().into_iter().find(|grant| grant.scope == Scope::Timed).unwrap();
    assert_eq!(grant.task.as_deref(), Some("t"), "gateways require the persisted timed grant's task identity");
    reopened.revoke("t", &grant.id).unwrap();
    assert_eq!(
        reopened.submit(incoming("t", "/w", "registry.example:443")).unwrap().state,
        State::Pending,
        "revocation removes reusable authority"
    );
}

fn held_card(boundary: &Boundary, count: usize) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let inner = boundary.lock();
        if let Some((id, _)) = inner
            .holds
            .iter()
            .find(|(id, held)| **held == count && inner.items.get(*id).is_some_and(|item| item.state.pending()))
        {
            return id.clone();
        }
        assert!(std::time::Instant::now() < deadline, "requests did not share a held card");
        drop(inner);
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn pending_requests_dedupe_and_expire() {
    let dir = scratch("pending");
    let boundary = Boundary::with_settings(&dir, fast()).unwrap();
    let first = boundary.submit(incoming("t", "/w", "m")).unwrap();
    let second = boundary.submit(incoming("t", "/w", "m")).unwrap();
    assert_eq!(first.id, second.id);
    assert_eq!(first.state, State::Pending);
    assert_eq!(boundary.pending("t").unwrap().len(), 1);
    std::thread::sleep(Duration::from_millis(120));
    // Decide before pruning: a slow runner may already be past the short
    // post-expiry retention window that `pending()` would enforce.
    assert_eq!(boundary.decide(&first.id, Decision::Task).unwrap().state, State::Expired);
    assert!(boundary.pending("t").unwrap().is_empty());
    fs::remove_dir_all(dir).unwrap();
}

/// A user who stepped away still finds the question, and what they answered is
/// forgotten soon after rather than kept as long as a question would be.
#[test]
fn a_question_waits_for_the_user_but_a_settled_one_is_forgotten() {
    let dir = scratch("patient");
    let settings = Settings { keep: Duration::from_millis(80), once: Duration::from_millis(1), ..Settings::default() };
    let boundary = Boundary::with_settings(&dir, settings).unwrap();
    let [allowed, denied, withdrawn, open] =
        ["a", "b", "c", "d"].map(|model| boundary.submit(incoming("t", "/w", model)).unwrap());
    let day = 24 * 60 * 60 * 1000;
    assert!(open.expires_ms > now_ms() + 30 * day, "nobody has to answer within minutes");
    boundary.decide(&allowed.id, Decision::Once).unwrap();
    boundary.decide(&denied.id, Decision::Deny).unwrap();
    boundary.withdraw("t", &withdrawn.id).unwrap();
    assert_eq!(boundary.status("t", &denied.id).unwrap().unwrap().state, State::Denied, "a late reader is answered");
    std::thread::sleep(Duration::from_millis(120));
    for settled in [&allowed, &denied, &withdrawn] {
        assert!(boundary.status("t", &settled.id).unwrap().is_none(), "{:?}", settled.destination);
    }
    assert_eq!(boundary.pending("t").unwrap().iter().map(|item| &item.id).collect::<Vec<_>>(), [&open.id]);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_allow_once_is_consumed_exactly_once() {
    let dir = scratch("once");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    assert_eq!(boundary.decide(&item.id, Decision::Once).unwrap().state, State::Allowed(Scope::Once));
    assert_eq!(boundary.submit(incoming("t", "/w", "m")).unwrap().state, State::Allowed(Scope::Once));
    assert_eq!(boundary.submit(incoming("t", "/w", "m")).unwrap().state, State::Pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_changed_credential_cannot_share_or_consume_a_once_approval() {
    let dir = scratch("once-credential");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let original = incoming("t", "/w", "m");
    let changed = Incoming { credential: Some("OTHER_API_KEY".into()), ..original.clone() };
    let first = boundary.submit(original.clone()).unwrap();
    let second = boundary.submit(changed.clone()).unwrap();
    assert_ne!(first.id, second.id);
    boundary.decide(&first.id, Decision::Once).unwrap();
    assert_eq!(boundary.submit(changed).unwrap().state, State::Pending);
    assert_eq!(boundary.submit(original).unwrap().state, State::Allowed(Scope::Once));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_changed_write_needs_its_own_once_decision() {
    let dir = scratch("once-write");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let mut original = github("t", "publish", "o/r#deck/t");
    original.details.identity = Some("sha256:original-write".into());
    let mut changed = original.clone();
    changed.details.identity = Some("sha256:changed-write".into());
    let first = boundary.submit(original.clone()).unwrap();
    let second = boundary.submit(changed.clone()).unwrap();
    assert_ne!(first.id, second.id);
    boundary.decide(&first.id, Decision::Once).unwrap();
    assert_eq!(boundary.submit(changed).unwrap().state, State::Pending);
    assert_eq!(boundary.submit(original).unwrap().state, State::Allowed(Scope::Once));
    let legacy = boundary.submit(github("t", "publish", "o/r#other")).unwrap();
    assert!(boundary.decide(&legacy.id, Decision::Once).is_err(), "an old gateway cannot bypass write matching");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_deduplicated_once_decision_admits_only_one_held_request() {
    let dir = scratch("concurrent-once");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let (lease, _rx) = boundary.watch("t");
    let requests: Vec<_> = (0..4)
        .map(|_| {
            let boundary = boundary.clone();
            std::thread::spawn(move || boundary.submit(incoming("t", "/w", "m")).unwrap())
        })
        .collect();
    let id = held_card(&boundary, requests.len());
    boundary.decide(&id, Decision::Once).unwrap();
    let outcomes: Vec<_> = requests.into_iter().map(|request| request.join().unwrap()).collect();
    assert_eq!(outcomes.iter().filter(|item| item.state == State::Allowed(Scope::Once)).count(), 1);
    let pending: Vec<_> = outcomes.iter().filter(|item| item.state == State::Pending).collect();
    assert_eq!(pending.len(), 3);
    assert_ne!(pending[0].id, id, "unadmitted requests need a new decision");
    assert!(pending.iter().all(|item| item.id == pending[0].id));
    assert_eq!(boundary.status("t", &id).unwrap().unwrap().state, State::Allowed(Scope::Once));
    assert!(boundary.grants("t").unwrap().is_empty());
    drop(lease);
    // Repeating a decision or reading its status never replenishes it.
    boundary.decide(&id, Decision::Once).unwrap();
    assert_eq!(boundary.submit(incoming("t", "/w", "m")).unwrap().state, State::Pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn remaining_held_requests_can_use_their_new_card() {
    let dir = scratch("once-requeue");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let (_lease, _rx) = boundary.watch("t");
    let requests: Vec<_> = (0..3)
        .map(|_| {
            let boundary = boundary.clone();
            std::thread::spawn(move || boundary.submit(incoming("t", "/w", "m")).unwrap())
        })
        .collect();
    let first = held_card(&boundary, 3);
    boundary.decide(&first, Decision::Once).unwrap();
    let next = held_card(&boundary, 2);
    assert_ne!(first, next);
    boundary.decide(&next, Decision::Task).unwrap();
    let outcomes: Vec<_> = requests.into_iter().map(|request| request.join().unwrap()).collect();
    assert_eq!(outcomes.iter().filter(|item| item.state == State::Allowed(Scope::Once)).count(), 1);
    assert_eq!(outcomes.iter().filter(|item| item.state == State::Allowed(Scope::Task)).count(), 2);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn once_after_a_hold_timeout_still_admits_only_one_retry() {
    let dir = scratch("once-hold-timeout");
    let settings = Settings { hold: Duration::from_millis(10), ..steady() };
    let boundary = Boundary::with_settings(&dir, settings).unwrap();
    let (_lease, _rx) = boundary.watch("t");
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    assert_eq!(item.state, State::Pending);
    boundary.decide(&item.id, Decision::Once).unwrap();
    assert_eq!(boundary.submit(incoming("t", "/w", "m")).unwrap().state, State::Allowed(Scope::Once));
    assert_eq!(boundary.submit(incoming("t", "/w", "m")).unwrap().state, State::Pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_unclaimed_once_expires_without_being_replenished() {
    let dir = scratch("once-expiry");
    let settings = Settings { once: Duration::ZERO, ..steady() };
    let boundary = Boundary::with_settings(&dir, settings).unwrap();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    boundary.decide(&item.id, Decision::Once).unwrap();
    assert_eq!(boundary.submit(incoming("t", "/w", "m")).unwrap().state, State::Pending);
    boundary.decide(&item.id, Decision::Once).unwrap();
    assert_eq!(boundary.submit(incoming("t", "/w", "m")).unwrap().state, State::Pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn clearing_a_task_wakes_its_held_request_without_granting() {
    let dir = scratch("clear-held");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let (_lease, _rx) = boundary.watch("t");
    let asked = boundary.clone();
    let request = std::thread::spawn(move || asked.submit(incoming("t", "/w", "m")));
    held_card(&boundary, 1);
    boundary.clear_task("t").unwrap();
    assert!(request.join().unwrap().is_err());
    assert!(boundary.pending("t").unwrap().is_empty());
    assert!(boundary.grants("t").unwrap().is_empty());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn revoking_a_grant_does_not_persist_other_once_allowances() {
    let dir = scratch("once-revoke");
    let settings = Settings { once: Duration::from_secs(5), ..steady() };
    let boundary = Boundary::with_settings(&dir, settings).unwrap();
    for destination in ["first", "second"] {
        let item = boundary.submit(incoming("t", "/w", destination)).unwrap();
        boundary.decide(&item.id, Decision::Once).unwrap();
    }
    let first = boundary.grants("t").unwrap().into_iter().find(|grant| grant.destination == "first").unwrap();
    boundary.revoke("t", &first.id).unwrap();
    assert_eq!(boundary.grants("t").unwrap().len(), 1);
    assert!(!task_grants(&dir, "t").exists(), "once grants never reach the task's policy file");
    drop(boundary);
    let restarted = Boundary::with_settings(&dir, steady()).unwrap();
    assert_eq!(restarted.submit(incoming("t", "/w", "second")).unwrap().state, State::Pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_task_grant_applies_to_matching_requests_only() {
    let dir = scratch("task");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    boundary.decide(&item.id, Decision::Task).unwrap();
    assert_eq!(boundary.grants("t").unwrap().len(), 1);
    assert_eq!(boundary.submit(incoming("t", "/w", "m")).unwrap().state, State::Allowed(Scope::Task));
    assert_eq!(boundary.submit(incoming("t", "/w", "other")).unwrap().state, State::Pending);
    boundary.clear_task("t").unwrap();
    assert!(boundary.grants("t").unwrap().is_empty());
    assert_eq!(boundary.submit(incoming("t", "/w", "m")).unwrap().state, State::Pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn project_rules_survive_a_restart_and_stay_with_their_project() {
    let dir = scratch("project");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    boundary.decide(&item.id, Decision::Project).unwrap();
    drop(boundary);
    let reopened = Boundary::with_settings(&dir, steady()).unwrap();
    assert_eq!(reopened.submit(incoming("other", "/w", "m")).unwrap().state, State::Allowed(Scope::Project));
    assert_eq!(reopened.submit(incoming("other", "/elsewhere", "m")).unwrap().state, State::Pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_path_keyed_project_rule_moves_to_its_project_and_rewrites_the_file() {
    let data = scratch("migrate-path");
    let checkout = repo("migrate-path-repo");
    let id = crate::project::identify(&checkout).unwrap().id;
    let rule = project_rule("g1", &checkout.to_string_lossy(), "example.com:443");
    store::save_projects(&data, &[rule], 3).unwrap();

    let boundary = Boundary::with_settings(&data, steady()).unwrap();
    let rules = boundary.access_grants("t", &id).unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].project.as_deref(), Some(id.as_str()));
    let (saved, version) = store::load_projects(&data).unwrap();
    assert_eq!(saved[0].project.as_deref(), Some(id.as_str()), "the rewrite is durable");
    assert_eq!(version, 4, "one migration bump");
    drop(boundary);
    fs::remove_dir_all(data).unwrap();
}

#[test]
fn a_project_rule_whose_path_is_gone_stays() {
    let data = scratch("migrate-gone");
    let gone = data.join("checkout-that-never-existed");
    let rule = project_rule("g1", &gone.to_string_lossy(), "example.com:443");
    store::save_projects(&data, &[rule], 2).unwrap();

    let boundary = Boundary::open(&data).unwrap();
    let (saved, version) = store::load_projects(&data).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].project.as_deref(), Some(gone.to_str().unwrap()));
    assert_eq!(version, 2, "nothing resolved, so no write");
    drop(boundary);
    fs::remove_dir_all(data).unwrap();
}

#[test]
fn identical_rules_from_two_checkouts_collapse_into_one() {
    let data = scratch("migrate-duplicates");
    let checkout = repo("migrate-duplicates-repo");
    let id = crate::project::identify(&checkout).unwrap().id;
    let worktree = data.join("worktree");
    let status = Command::new("git")
        .arg("-C")
        .arg(&checkout)
        .args(["worktree", "add", worktree.to_str().unwrap(), "-b", "topic"])
        .status()
        .unwrap();
    assert!(status.success());
    let first = project_rule("g1", &checkout.to_string_lossy(), "example.com:443");
    let second = project_rule("g2", &worktree.to_string_lossy(), "example.com:443");
    store::save_projects(&data, &[first, second], 1).unwrap();

    let boundary = Boundary::open(&data).unwrap();
    let rules = boundary.access_grants("t", &id).unwrap();
    assert_eq!(rules.len(), 1, "a worktree is the same project");
    assert_eq!(rules[0].id, "g1", "the first rule keeps its id");
    drop(boundary);
    let (saved, version) = store::load_projects(&data).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(version, 2);
    fs::remove_dir_all(data).unwrap();
}

#[test]
fn a_second_load_does_not_rewrite_the_grant_file() {
    let data = scratch("migrate-idempotent");
    let checkout = repo("migrate-idempotent-repo");
    let rule = project_rule("g1", &checkout.to_string_lossy(), "example.com:443");
    store::save_projects(&data, &[rule], 1).unwrap();
    drop(Boundary::open(&data).unwrap());
    let path = data.join("approvals").join("projects.json");
    let after_first = fs::read(&path).unwrap();

    drop(Boundary::open(&data).unwrap());
    assert_eq!(fs::read(&path).unwrap(), after_first, "the migrated file is not rewritten");
    assert_eq!(store::load_projects(&data).unwrap().1, 2, "the version does not bump twice");
    fs::remove_dir_all(data).unwrap();
}

#[test]
fn a_failed_revocation_audit_reports_failure_but_keeps_the_policy_narrowed() {
    let dir = scratch("revoke-audit-failure");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let request = incoming("t", "/w", "m");
    let item = boundary.submit(request.clone()).unwrap();
    boundary.decide(&item.id, Decision::Task).unwrap();
    let grant = boundary.grants("t").unwrap().remove(0);
    fs::create_dir_all(dir.join("approvals/audit.jsonl")).unwrap();
    assert!(boundary.revoke("t", &grant.id).is_err(), "no successful reply without the audit");
    assert_eq!(boundary.submit(request.clone()).unwrap().state, State::Pending);
    drop(boundary);
    let reopened = Boundary::with_settings(&dir, steady()).unwrap();
    assert_eq!(reopened.submit(request).unwrap().state, State::Pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_lease_holds_the_request_until_the_decision() {
    let dir = scratch("hold");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let (lease, _rx) = boundary.watch("t");
    let asked = boundary.clone();
    let started = std::time::Instant::now();
    let thread = std::thread::spawn(move || asked.submit(incoming("t", "/w", "m")).unwrap());
    let id = loop {
        if let Some(item) = boundary.pending("t").unwrap().first() {
            break item.id.clone();
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(started.elapsed() < Duration::from_secs(1), "the request should still be waiting");
    boundary.decide(&id, Decision::Task).unwrap();
    let outcome = thread.join().unwrap();
    assert_eq!(outcome.state, State::Allowed(Scope::Task));
    assert!(started.elapsed() < Duration::from_secs(2));
    drop(lease);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn without_a_lease_the_request_is_answered_pending_at_once() {
    let dir = scratch("nolease");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let started = std::time::Instant::now();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    assert_eq!(item.state, State::Pending);
    assert!(started.elapsed() < Duration::from_millis(500));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_status_wait_is_visible_and_a_decision_wakes_it() {
    let dir = scratch("waiting");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    assert_eq!(item.waiters, 0);
    let asked = boundary.clone();
    let id = item.id.clone();
    let waiter = std::thread::spawn(move || asked.wait("t", &id, Duration::from_secs(2)).unwrap());
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    loop {
        if boundary.pending("t").unwrap()[0].waiters == 1 {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the wait was never visible");
        std::thread::sleep(Duration::from_millis(5));
    }
    let decided = boundary.decide(&item.id, Decision::Deny).unwrap();
    assert_eq!(decided.waiters, 1, "the decision knows a wait was open");
    let outcome = waiter.join().unwrap();
    assert_eq!(outcome.state, State::Denied);
    assert_eq!(outcome.waiters, 0);
    assert!(boundary.status("t", &item.id).unwrap().unwrap().state == State::Denied);
    assert!(boundary.status("other", &item.id).unwrap().is_none());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_wait_on_a_decided_item_returns_at_once_and_never_reopens_it() {
    let dir = scratch("wait-decided");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    boundary.decide(&item.id, Decision::Task).unwrap();
    let started = std::time::Instant::now();
    let outcome = boundary.wait("t", &item.id, Duration::from_secs(2)).unwrap();
    assert!(matches!(outcome.state, State::Allowed(Scope::Task)));
    assert!(started.elapsed() < Duration::from_millis(500));
    assert!(boundary.wait("t", "missing", Duration::from_secs(1)).is_err());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_wait_times_out_on_its_own_deadline_and_leaves_the_item_pending() {
    let dir = scratch("wait-timeout");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    let started = std::time::Instant::now();
    let outcome = boundary.wait("t", &item.id, Duration::from_millis(50)).unwrap();
    assert_eq!(outcome.state, State::Pending);
    assert_eq!(outcome.waiters, 0);
    assert!(started.elapsed() >= Duration::from_millis(50));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_wait_is_not_cut_short_by_unrelated_wakes() {
    let dir = scratch("wait-wakes");
    let boundary = std::sync::Arc::new(Boundary::with_settings(&dir, steady()).unwrap());
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let waker = {
        let boundary = std::sync::Arc::clone(&boundary);
        let stop = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                boundary.wake.notify_all();
                std::thread::sleep(Duration::from_micros(100));
            }
        })
    };
    for _ in 0..50 {
        let started = std::time::Instant::now();
        let outcome = boundary.wait("t", &item.id, Duration::from_millis(20)).unwrap();
        assert_eq!(outcome.state, State::Pending);
        assert!(started.elapsed() >= Duration::from_millis(20), "a wake ended the wait early");
    }
    assert_eq!(boundary.status("t", &item.id).unwrap().unwrap().state, State::Pending);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    waker.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn withdrawal_closes_a_pending_item_and_grants_nothing() {
    let dir = scratch("withdraw");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    let withdrawn = boundary.withdraw("t", &item.id).unwrap();
    assert_eq!(withdrawn.state, State::Withdrawn);
    assert!(boundary.pending("t").unwrap().is_empty());
    assert!(boundary.grants("t").unwrap().is_empty());
    assert_eq!(boundary.withdraw("t", &item.id).unwrap().state, State::Withdrawn);
    assert!(boundary.withdraw("other", &item.id).is_err());
    assert_eq!(boundary.submit(incoming("t", "/w", "m")).unwrap().state, State::Pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_new_watch_sees_items_that_were_already_pending() {
    let dir = scratch("watch-snapshot");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    let (_lease, mut rx) = boundary.watch("t");
    let snapshot = rx.try_recv().unwrap();
    assert_eq!(snapshot.id, item.id);
    assert_eq!(snapshot.state, State::Pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_first_decision_wins() {
    let dir = scratch("first");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    assert_eq!(boundary.decide(&item.id, Decision::Deny).unwrap().state, State::Denied);
    assert_eq!(boundary.decide(&item.id, Decision::Task).unwrap().state, State::Denied);
    assert!(boundary.grants("t").unwrap().is_empty());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_profile_decision_is_project_rules_the_gateway_can_read() {
    let dir = scratch("profile");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let destinations = vec!["deb.debian.org:443".to_string(), "security.debian.org:443".to_string()];
    assert_eq!(boundary.profile(Some("/w"), &destinations, false).unwrap(), 2);
    // A second approval replaces rather than duplicates.
    assert_eq!(boundary.profile(Some("/w"), &destinations, false).unwrap(), 0);
    let file = fs::read_to_string(dir.join("approvals/projects.json")).unwrap();
    let rules: Vec<Grant> = serde_json::from_str::<serde_json::Value>(&file)
        .map(|value| serde_json::from_value(value["rules"].clone()).unwrap())
        .unwrap();
    assert_eq!(rules.len(), 2, "one rule per destination, not per approval: {rules:?}");
    for rule in &rules {
        assert_eq!((rule.gateway.as_str(), rule.operation.as_str()), ("web", "connect"));
        assert_eq!(rule.project.as_deref(), Some("/w"));
        assert_eq!(rule.scope, Scope::Project);
    }
    // Another project's approval is a different set of rules.
    boundary.profile(Some("/other"), &destinations[..1], false).unwrap();
    assert_eq!(boundary.profile(Some("/w"), &destinations, true).unwrap(), 2);
    let left = Boundary::open(&dir).unwrap();
    assert!(left.profile(Some("/w"), &destinations, true).unwrap() == 0, "revoking twice changes nothing");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_profile_decision_needs_a_project_and_a_name() {
    let dir = scratch("profile-names");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    assert!(boundary.profile(None, &[], false).is_err(), "a rule belongs to a project");
    assert!(boundary.profile(Some(""), &[], false).is_err());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_allow_for_task_has_an_expiry_while_a_project_rule_does_not() {
    let dir = scratch("task-expiry");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let item = boundary.submit(incoming("t", "/w", "m")).unwrap();
    let allowed = boundary.decide(&item.id, Decision::Task).unwrap();
    assert_eq!(allowed.state, State::Allowed(Scope::Task));
    let grant = boundary.grants("t").unwrap().into_iter().next().unwrap();
    assert!(grant.expires_ms.is_some(), "a task grant is not unbounded (ADR 0004 §5)");
    let project = boundary.submit(incoming("t", "/w", "other")).unwrap();
    boundary.decide(&project.id, Decision::Project).unwrap();
    let file = fs::read_to_string(dir.join("approvals/projects.json")).unwrap();
    assert!(!file.contains("expires_ms"), "a project rule has no expiry: {file}");
    fs::remove_dir_all(dir).unwrap();
}

fn github(task: &str, operation: &str, destination: &str) -> Incoming {
    Incoming {
        gateway: "github".into(),
        operation: operation.into(),
        credential: Some("GITHUB_KEY".into()),
        details: Details::default(),
        ..incoming(task, "/w", destination)
    }
}

#[test]
fn a_github_profile_covers_every_branch_and_pull_request_of_its_repository() {
    let dir = scratch("github-profile");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let operations = vec!["publish".to_string(), "update_pr".to_string()];
    assert_eq!(boundary.github_profile(Some("/w"), "Strf0x1/Deck", &operations, "GITHUB_KEY", false).unwrap(), 2);
    let allowed = |task, operation, destination| boundary.submit(github(task, operation, destination)).unwrap().state;
    assert_eq!(allowed("t-1", "publish", "strf0x1/deck#deck/t-1"), State::Allowed(Scope::Project));
    assert_eq!(allowed("t-2", "update_pr", "strf0x1/deck#pr12"), State::Allowed(Scope::Project));
    let mut other_key = github("t-1", "publish", "strf0x1/deck#deck/t-1");
    other_key.credential = Some("OTHER_KEY".into());
    assert_eq!(boundary.submit(other_key).unwrap().state, State::Pending);
    assert_eq!(boundary.github_profile(Some("/w"), "strf0x1/deck", &operations, "GITHUB_KEY", false).unwrap(), 0);

    // Another operation, another repository, or a repository that merely
    // shares the prefix are not covered.
    assert_eq!(allowed("t-1", "create_pr", "strf0x1/deck#deck/t-1"), State::Pending);
    assert_eq!(allowed("t-1", "publish", "strf0x1/deck-other#deck/t-1"), State::Pending);
    assert_eq!(allowed("t-1", "publish", "other/deck#deck/t-1"), State::Pending);
    for invalid in ["deck", "https://github.com/o/r", "o/r#main", "o/../r"] {
        assert!(boundary.github_profile(Some("/w"), invalid, &operations, "GITHUB_KEY", false).is_err(), "{invalid}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn always_allow_on_a_github_card_trusts_the_repository() {
    let dir = scratch("github-always");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let item = boundary.submit(github("t-1", "publish", "o/r#deck/t-1")).unwrap();
    boundary.decide(&item.id, Decision::Project).unwrap();
    assert_eq!(
        boundary.submit(github("t-2", "publish", "o/r#deck/t-2")).unwrap().state,
        State::Allowed(Scope::Project)
    );
    // A task grant stays as narrow as the card it answered.
    let item = boundary.submit(github("t-1", "create_pr", "o/r#deck/t-1")).unwrap();
    boundary.decide(&item.id, Decision::Task).unwrap();
    assert_eq!(boundary.submit(github("t-1", "create_pr", "o/r#other")).unwrap().state, State::Pending);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn own_branch_admission_covers_exactly_the_documented_writes() {
    use crate::github::Approvals;
    let dir = scratch("github-default-admission");
    let boundary = Boundary::with_settings(&dir, steady()).unwrap();
    let request = |task: &str,
                   operation: &str,
                   destination: &str,
                   mode: Option<Approvals>,
                   own_branch: bool,
                   public: Option<bool>| {
        let mut request = github(task, operation, destination);
        request.coverage = Some(Coverage { own_branch, public });
        request.approvals = mode;
        request
    };
    // Admitted: the task's own branch, a draft pull request from it, and an
    // update of its own pull request that does not mark it ready.
    for (operation, destination) in
        [("publish", "o/r#deck/t-1"), ("create_pr", "o/r#deck/t-1"), ("update_pr", "o/r#pr7")]
    {
        let item = boundary
            .submit(request("t-1", operation, destination, Some(Approvals::OwnBranch), true, Some(false)))
            .unwrap();
        assert_eq!(item.state, State::Allowed(Scope::Default), "{operation}");
        assert_eq!(item.gateway, "github");
        assert_eq!(item.expires_ms, item.created_ms, "an admission is not a decidable card");
    }
    assert!(boundary.pending("t-1").unwrap().is_empty(), "no card is open");
    assert!(boundary.grants("t-1").unwrap().is_empty(), "an admission is not reusable authority");

    // Asked: a shared branch, a public or unreadable repository, `ask` mode,
    // and a task whose record names no mode. Each task uses its own branch as
    // the destination, so only the tested gate can keep the write from being
    // admitted.
    for (task, mode, own_branch, public) in [
        ("t-shared", Some(Approvals::OwnBranch), false, Some(false)),
        ("t-public", Some(Approvals::OwnBranch), true, Some(true)),
        ("t-unreadable", Some(Approvals::OwnBranch), true, None),
        ("t-ask", Some(Approvals::Ask), true, Some(false)),
        ("t-no-mode", None, true, Some(false)),
    ] {
        let destination = format!("o/r#deck/{task}");
        let item = boundary.submit(request(task, "publish", &destination, mode, own_branch, public)).unwrap();
        assert_eq!(item.state, State::Pending, "{task}");
    }

    // The explicit opt-in admits a public, or unreadable, repository.
    for public in [Some(true), None] {
        assert_eq!(
            boundary
                .submit(request("t-1", "publish", "o/r#deck/t-1", Some(Approvals::OwnBranchPublic), true, public))
                .unwrap()
                .state,
            State::Allowed(Scope::Default),
            "{public:?}"
        );
    }

    // Another gateway cannot use the GitHub classification.
    let mut other = request("t-1", "connect", "o/r#deck/t-1", Some(Approvals::OwnBranch), true, Some(false));
    other.gateway = "web".into();
    assert_eq!(boundary.submit(other).unwrap().state, State::Pending);

    assert_eq!(
        serde_json::to_value(State::Allowed(Scope::Default)).unwrap(),
        serde_json::json!({ "allowed": "default" })
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reusable_grants_bind_credential_names_across_restart_and_legacy_rules_fail_closed() {
    for decision in [Decision::Timed, Decision::Task, Decision::Project] {
        let dir = scratch(&format!("credential-{decision:?}"));
        let boundary = Boundary::with_settings(&dir, steady()).unwrap();
        let request = incoming("t", "/w", "m");
        let item = boundary.submit(request.clone()).unwrap();
        boundary.decide(&item.id, decision).unwrap();
        drop(boundary);
        let boundary = Boundary::with_settings(&dir, steady()).unwrap();
        // Values/fingerprints never enter this identity: rotating a value under
        // the same name preserves the approved authority.
        assert!(matches!(boundary.submit(request.clone()).unwrap().state, State::Allowed(_)));
        let mut changed = request.clone();
        changed.credential = Some("DIFFERENT_KEY".into());
        assert_eq!(boundary.submit(changed).unwrap().state, State::Pending);
        let mut no_key = request.clone();
        no_key.credential = None;
        assert_eq!(boundary.submit(no_key).unwrap().state, State::Pending);
        let grant = boundary.access_grants("t", "/w").unwrap().into_iter().next().unwrap();
        assert_eq!(grant.credential, request.credential);
        let mut legacy = serde_json::to_value(grant).unwrap();
        legacy.as_object_mut().unwrap().remove("credential");
        let legacy: Grant = serde_json::from_value(legacy).unwrap();
        assert!(!legacy.matches(&request), "an old rule cannot guess its credential binding");
        fs::remove_dir_all(dir).unwrap();
    }
}
