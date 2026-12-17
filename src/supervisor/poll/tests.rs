use super::*;
use super::super::wiring::{listen, pool_for, run_json};
use serde_json::{json, Value};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn run(id: u64, status: &str) -> Value {
    let mut run: Value = serde_json::from_str(&run_json(id, 1, false)).unwrap();
    run["status"] = status.into();
    run["updated_at"] = format!("2026-01-01T00:00:0{}Z", if status == "queued" { 1 } else { 2 }).into();
    run["conclusion"] = if status == "completed" { "success".into() } else { Value::Null };
    if id == 41 { run["head_sha"] = "f".repeat(40).into(); }
    run
}

#[test]
fn poll_checks_the_run_assigned_to_the_runner_even_when_another_job_prompted_its_start() {
    check_assigned("assigned", Timing::Completed);
}

#[test]
fn poll_binds_a_job_that_finished_between_polls_before_accepting_its_batch() {
    check_assigned("short", Timing::BetweenPolls);
}

#[test]
fn poll_settles_an_assigned_job_when_its_conclusion_arrives_after_slot_exit() {
    check_assigned("delayed", Timing::AfterExit);
}

enum Timing { Completed, BetweenPolls, AfterExit }

fn check_assigned(tag: &str, timing: Timing) {
    let completed = Arc::new(AtomicBool::new(!matches!(timing, Timing::AfterExit)));
    let done = completed.clone();
    let queued = Arc::new(AtomicBool::new(true));
    let waiting = queued.clone();
    let fake = listen(move |method, path, _| {
        let queued = waiting.load(Ordering::Relaxed);
        let status = if queued { "queued" } else { "in_progress" };
        let body = match (method, path) {
            ("GET", p) if p.starts_with("/repos/o/r/actions/runs?status=") => {
                let runs = if p.contains(&format!("status={status}&")) { vec![run(41, status), run(82, status)] } else { vec![] };
                json!({"total_count":runs.len(),"workflow_runs":runs})
            }
            ("GET", "/repos/o/r/actions/runs?per_page=100") => json!({"workflow_runs":[run(41, "completed"), run(82, "completed")]}),
            ("GET", p) if p.contains("/jobs?") => {
                let first = p.contains("/41/");
                let mut job = json!({"id":if first { 1001 } else { 1002 }, "name":"test", "status":"queued", "created_at":"2026-01-01T00:00:00Z", "labels":["self-hosted"]});
                if !queued {
                    let finished = done.load(Ordering::Relaxed);
                    job["status"] = if finished { "completed" } else { "in_progress" }.into();
                    job["runner_id"] = if first { 99 } else { 55 }.into();
                    job["runner_name"] = "slot".into();
                    job["conclusion"] = if finished { "success".into() } else { Value::Null };
                }
                json!({"jobs":[job]})
            }
            ("GET", "/repos/o/r/actions/jobs/1002") => json!({
                "id":1002, "name":"test", "runner_id":55, "runner_name":"slot", "status":"completed",
                "created_at":"2026-01-01T00:00:00Z", "conclusion":"success"
            }),
            ("GET", "/repos/o/r/actions/runs/82") => run(82, "completed"),
            ("GET", "/repos/o/r/actions/runs/41") => run(41, "completed"),
            ("GET", "/repos/o/r") => json!({"default_branch":"main"}),
            ("DELETE", "/repos/o/r/actions/runners/55") => return (204, String::new()),
            ("POST", "/repos/o/r/check-runs") => return (201, json!({"id":9}).to_string()),
            _ => return (404, "{}".into()),
        };
        (200, body.to_string())
    });
    let (mut pool, dir) = pool_for(tag, &fake);
    pool.cfg.host.discovery = "poll".into();
    pool.cfg.repos = vec!["o/r".into()];
    let results = pool.poll();
    pool.last_queue = pool.collect(results);
    assert_eq!(pool.last_queue.iter().map(|q| q.job_id).collect::<Vec<_>>(), [1001, 1002]);
    let mut job = Job::for_test("slot", 0, Arc::new(AtomicBool::new(true)));
    job.repo = pool.last_queue[0].repo.clone();
    job.runner_id = 55;
    pool.jobs.insert(1, job);
    pool.jobs.insert(999, Job::for_test("keeper", 0, Arc::new(AtomicBool::new(false))));
    queued.store(false, Ordering::Relaxed);
    if !matches!(timing, Timing::BetweenPolls) {
        let results = pool.poll();
        assert!(pool.collect(results).is_empty());
        assert_eq!(pool.reruns.runs.get("slot").map(|r| r.2), Some(82));
        assert_eq!(peaks::display_name(&pool.jobs[&1].size_key), "test");
    }
    let batch = crate::flaky::Batch { sha: SHA.into(), passed: vec![crate::flaky::short_hash("passed")], ..Default::default() };
    let end = End { exit: 0, busy: true, ws_mb: 0, peak_mb: 0, oom: 0, high: 0, secs: 30, busy_secs: 30, freed_mb: 0, cpu_ms: 0, ended: "exit".into() };
    pool.on_event(Event::Exit { id: 1, code: 0, end: Some(end), tail: Vec::new(), tests: Some(serde_json::to_string(&batch).unwrap()), refusal: None, failed: None });
    assert!(pool.reruns.tests.pending.contains(&("o/r".into(), 82)), "the slot's batch must be handed to run 82: {:?}", fake.calls());
    assert!(!pool.reruns.tests.pending.contains(&("o/r".into(), 41)));
    if matches!(timing, Timing::AfterExit) {
        assert!(pool.reruns.ends.contains_key("slot"));
        completed.store(true, Ordering::Relaxed);
        let results = pool.poll();
        assert!(pool.collect(results).is_empty());
        assert_eq!(fake.count("GET", "/repos/o/r/actions/jobs/1002"), 1);
    }
    assert!(!pool.reruns.ends.contains_key("slot"));
    pool.rerun_due();
    let checks = fake.bodies("POST", "/repos/o/r/check-runs");
    assert_eq!(checks.len(), 1, "{:?}", fake.calls());
    let check: Value = serde_json::from_str(&checks[0]).unwrap();
    assert_eq!(check["head_sha"], SHA);
    assert_eq!(check["conclusion"], "success", "{checks:?}");
    std::fs::remove_dir_all(dir).unwrap();
}
