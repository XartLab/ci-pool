use super::*;
use serde_json::{json, Value};

const Q: &str = "suite::Q";
const RERUN: &str = "/repos/o/r/actions/runs/77/rerun-failed-jobs";

fn quarantine_q(pool: &mut Pool) {
    pool.cfg.tests.rerun_new_tests = false;
    pool.cfg.tests.rerun_quarantined = true;
    let mut store = crate::quarantine::Store::default();
    store.add(crate::quarantine::Entry { repo: "o/r".into(), job: "k".into(), test: Q.into(), reason: "network".into(), by: "me".into(), ..Default::default() }).unwrap();
    store.save(&pool.cfg.state_dir).unwrap();
}

fn failed_job(id: u64, name: &str, runner: &str) -> Value {
    json!({"id":id, "name":name, "runner_name":runner, "conclusion":"failure",
        "steps":[{"name":"Run pytest", "number":1, "conclusion":"failure"}]})
}

fn failed_run(attempt: u64, head: Option<&str>, jobs: Vec<Value>) -> Fake {
    let ok = github(|id| run_json(id, 1, true));
    let mut run: Value = serde_json::from_str(&run_json(77, attempt, true)).unwrap();
    run["head_repository"] = head.map(|name| json!({"full_name":name})).into();
    let jobs = json!({"total_count":jobs.len(), "jobs":jobs}).to_string();
    let path = format!("/repos/o/r/actions/runs/77/attempts/{attempt}/jobs?per_page=100");
    let fork = fork_github("failure");
    listen(move |m, p, b| match (m, p) {
        ("GET", "/repos/o/r/actions/runs/76") => fork(m, p, b),
        ("GET", "/repos/o/r/actions/runs/77") => (200, run.to_string()),
        ("GET", q) if q == path || q == "/repos/o/r/actions/runs/77/jobs?filter=latest&per_page=100" => (200, jobs.clone()),
        _ => ok(m, p, b),
    })
}

// As in a_job_ends, with a measured duration and exit code from the slot.
fn slot_failed(pool: &mut Pool, run: u64, outside: bool, tests: Option<String>, end: End) {
    let mut job = job_named("one", Capture(Arc::new(Mutex::new(Vec::new()))));
    job.outside = outside;
    pool.jobs.insert(run, job);
    pool.jobs.entry(999).or_insert_with(|| job_named("keeper", Capture(Arc::new(Mutex::new(Vec::new())))));
    let ev = |result: &str| Event::Job { runner: "one".into(), repo: "o/r".into(), run_id: run, result: result.into(), size: String::new(), event: "pull_request".into() };
    pool.on_event(ev(""));
    pool.on_event(Event::Exit { id: run, code: 0, end: Some(end), tail: Vec::new(), tests, refusal: None, failed: None });
    pool.on_event(ev("failed"));
}

fn assert_failed(pool: &Pool, fake: &Fake) {
    assert_eq!(fake.count("POST", RERUN), 0, "{:?}", fake.calls());
    assert_eq!(pool.ledger.read(|l| l.spent_today("o/r", now())), 0);
    assert!(!pool.reruns.held.lock().unwrap().contains(&("o/r".into(), 77)));
    let checks = fake.bodies("POST", "/repos/o/r/check-runs");
    assert_eq!(checks.len(), 1, "{:?}", fake.calls());
    assert_eq!(serde_json::from_str::<Value>(&checks[0]).unwrap()["conclusion"], "failure", "{checks:?}");
}

#[test]
fn leaving_a_fork_report_cannot_fund_a_ninety_second_retry() {
    for report in [None, Some(results_line(&["suite::R"], 1, 0))] {
        let fake = failed_run(1, Some("o/r"), vec![failed_job(1, "k", "one")]);
        let (mut pool, dir) = pool_for("fork-budget", &fake);
        quarantine_q(&mut pool);
        pool.cfg.tests.rerun_budget_percent = 10;
        pool.cfg.tests.rerun_budget_mins = 0;
        pool.ledger.edit(|l| l.job_time("o/r", 510, now()));
        slot_failed(&mut pool, 76, true, report, End { secs: 600, busy_secs: 600, ..end_of(1) });
        pool.rerun_due();
        slot_failed(&mut pool, 77, false, Some(results_line(&[Q], 0, 0)), End { secs: 90, busy_secs: 90, ..end_of(1) });
        pool.reruns.try_at = 0;
        pool.rerun_due();
        let budget = pool.ledger.read(|l| (l.typical_day_secs("o/r", now()), l.percent_cap_secs("o/r", 10, now()), l.spent_today("o/r", now())));
        assert_eq!((budget, fake.count("POST", RERUN)), ((Some(600), 60, 0), 0));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

fn disputed_head(head: Option<&str>, attempt: u64) {
    let fake = failed_run(attempt, head, vec![failed_job(1, "k", "one")]);
    let (mut pool, dir) = pool_for(&format!("head-{attempt}"), &fake);
    quarantine_q(&mut pool);
    let before = pool.ledger.read(|l| l.commit_total());
    a_job_ends(&mut pool, 1, "one", 77, false, Some(results_line(&[Q], 3, 2)), "failed");
    pool.rerun_due();
    assert_failed(&pool, &fake);
    assert!(fake.bodies("POST", "/repos/o/r/").iter().all(|b| !b.contains(Q)));
    assert_eq!(pool.ledger.read(|l| (l.commit_total(), l.pending_total(), l.typical_day_secs("o/r", now()))), (before, 0, None));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_fork_identified_at_settlement_cannot_trigger_a_retry() {
    disputed_head(Some("other/r"), 1);
}

#[test]
fn a_fork_identified_at_settlement_cannot_publish_a_quarantined_name_or_success() {
    disputed_head(Some("other/r"), 2);
}

#[test]
fn a_missing_pull_request_head_cannot_authorize_a_quarantine_verdict() {
    disputed_head(None, 2);
}

fn mixed_failures(attempt: u64) {
    let fake = failed_run(attempt, Some("o/r"), vec![failed_job(1, "k", "one"), failed_job(2, "other", "two")]);
    let (mut pool, dir) = pool_for(&format!("mixed-{attempt}"), &fake);
    quarantine_q(&mut pool);
    pool.cfg.tests.rerun_flaky = attempt == 1;
    a_job_ends(&mut pool, 1, "one", 77, false, Some(results_line(&[Q], 0, 0)), "failed");
    pool.rerun_due();
    assert_failed(&pool, &fake);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_failure_on_another_runner_prevents_retrying_all_failed_jobs() {
    mixed_failures(1);
}

#[test]
fn a_failure_on_another_runner_keeps_the_check_red_with_retries_off() {
    mixed_failures(2);
}

#[test]
fn a_crash_after_reporting_a_quarantined_failure_keeps_the_check_red() {
    let fake = failed_run(2, Some("o/r"), vec![failed_job(1, "k", "one")]);
    let (mut pool, dir) = pool_for("crash-q", &fake);
    quarantine_q(&mut pool);
    slot_failed(&mut pool, 77, false, Some(results_line(&[Q], 0, 0)), end_of(139));
    pool.rerun_due();
    assert_failed(&pool, &fake);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_failure_before_restart_is_not_excused_by_a_quarantined_job_after_restart() {
    let fake = failed_run(2, Some("o/r"), vec![failed_job(1, "k", "one"), failed_job(2, "other", "two")]);
    let (mut pool, dir) = pool_for("mixed-restart", &fake);
    a_job_named_ends(&mut pool, 2, "two", "other", 77, false, Some(results_line(&["suite::R"], 0, 0)), "failed");
    pool.ledger.flush(true);
    pool.reruns.tests.save(&pool.cfg.state_dir).unwrap();
    pool.save_carry();
    drop(pool);
    let path = dir.join("ci-pool.toml").to_string_lossy().into_owned();
    let mut pool = Pool::new(load_cfg(&path).unwrap(), path, Arc::new(Gh::with_base("t".into(), &fake.url)));
    pool.load_carry();
    quarantine_q(&mut pool);
    a_job_ends(&mut pool, 1, "one", 77, false, Some(results_line(&[Q], 0, 0)), "failed");
    pool.reruns.try_at = 0;
    pool.rerun_due();
    assert_failed(&pool, &fake);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_quarantined_test_does_not_excuse_another_failed_step_in_the_same_job() {
    let mut job = failed_job(1, "k", "one");
    job["steps"].as_array_mut().unwrap().push(json!({"name":"Upload coverage", "number":2, "conclusion":"failure"}));
    let fake = failed_run(2, Some("o/r"), vec![job]);
    let (mut pool, dir) = pool_for("step-q", &fake);
    quarantine_q(&mut pool);
    a_job_ends(&mut pool, 1, "one", 77, false, Some(results_line(&[Q], 0, 0)), "failed");
    pool.rerun_due();
    assert_failed(&pool, &fake);
    std::fs::remove_dir_all(dir).unwrap();
}

fn recover_default(restart: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let available = Arc::new(AtomicBool::new(false));
    let ready = available.clone();
    let ok = github(|id| run_json(id, 2, true));
    let fake = listen(move |m, p, b| {
        if m == "GET" && p == "/repos/o/r" && !ready.load(Ordering::SeqCst) {
            return (503, "{}".into());
        }
        ok(m, p, b)
    });
    let (mut pool, dir) = pool_for(&format!("default-{restart}"), &fake);
    let before = pool.ledger.read(|l| l.commit_total());
    a_job_ends(&mut pool, 1, "one", 77, false, Some(results_line(&["suite::R"], 0, 0)), "failed");
    pool.rerun_due();
    assert_eq!(pool.ledger.read(|l| l.pending_runs()), vec![("o/r".into(), 77)]);
    assert!(fake.calls().iter().any(|(m, p)| m == "GET" && p == "/repos/o/r"));
    let early = fake.count("POST", "/repos/o/r/check-runs");
    if restart {
        pool.ledger.flush(true);
        pool.reruns.tests.save(&pool.cfg.state_dir).unwrap();
        drop(pool);
        let path = dir.join("ci-pool.toml").to_string_lossy().into_owned();
        pool = Pool::new(load_cfg(&path).unwrap(), path, Arc::new(Gh::with_base("t".into(), &fake.url)));
        pool.load_carry();
    }
    available.store(true, Ordering::SeqCst);
    pool.reruns.try_at = 0;
    pool.rerun_due();
    assert_eq!(pool.ledger.read(|l| (l.pending_total(), l.commit_total())), (0, before + 1), "{:?}", fake.calls());
    assert_eq!(early, 0, "no final check until the branch is known");
    assert_failed(&pool, &fake);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_failed_default_branch_lookup_is_retried_without_another_job() {
    recover_default(false);
}

#[test]
fn a_pending_default_branch_lookup_recovers_after_restart() {
    recover_default(true);
}

#[test]
fn pending_run_keys_stop_at_the_remembered_run_limit() {
    let fake = listen(github(|id| run_json(id, 1, true)));
    let (mut pool, dir) = pool_for("pending-cap", &fake);
    for run in 1..=crate::flaky::HAD_MAX as u64 + 1 {
        pool.remember_results("o/r", run);
    }
    assert!(pool.reruns.tests.pending.len() <= crate::flaky::HAD_MAX, "{} pending runs", pool.reruns.tests.pending.len());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn evicting_a_canceled_jobs_report_also_releases_its_pending_key() {
    let fake = listen(github(|id| run_json(id, 1, true)));
    let (mut pool, dir) = pool_for("pending-evict", &fake);
    let report = results_line(&[], 100, 0);
    a_job_ends(&mut pool, 1, "one", 76, false, Some(report.clone()), "canceled");
    pool.cfg.tests.pending_bytes = pool.ledger.read(|l| l.pending_bytes());
    a_job_ends(&mut pool, 2, "one", 77, false, Some(report), "canceled");
    pool.rerun_due();
    assert_eq!(pool.ledger.read(|l| l.dropped().pr), 1);
    assert!(!pool.reruns.tests.pending.contains(&("o/r".into(), 76)));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_crash_in_the_test_step_is_not_an_assertion_exit() {
    let api = github(|id| run_json(id, 2, true));
    let fake = listen(move |m,p,b| match (m,p) {
        ("GET", q) if q.contains("/attempts/") => (200, failed_page("k", "one")),
        ("GET", "/repos/o/r/actions/jobs/1/logs") => (200, "##[group]Run pytest\n##[endgroup]\n##[error]Process completed with exit code 139.".into()),
        _ => api(m,p,b),
    });
    let (mut pool, dir) = pool_for("step-crash", &fake);
    quarantine_q(&mut pool);
    a_job_ends(&mut pool, 1, "one", 77, false, Some(results_line(&[Q], 0, 0)), "failed");
    pool.rerun_due();
    assert_failed(&pool, &fake);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn pending_runs_expire_at_the_time_limit_even_without_another_report() {
    let fake = listen(github(|id| run_json(id, 1, true)));
    let (mut pool, dir) = pool_for("pending-age", &fake);
    pool.ledger.edit(|l| l.add_pending("o/r", "k", 77, crate::flaky::Batch::default(), 10));
    let end = 10 + crate::flaky::PENDING_KEEP_SECS;
    pool.reruns.tests.expire(&pool.ledger, end - 1);
    assert!(pool.reruns.tests.pending.contains(&("o/r".into(), 77)));
    pool.reruns.tests.expire(&pool.ledger, end);
    assert!(pool.reruns.tests.pending.is_empty());
    assert_eq!(pool.ledger.read(|l| l.dropped().expired), 1);
    std::fs::remove_dir_all(dir).unwrap();
}
