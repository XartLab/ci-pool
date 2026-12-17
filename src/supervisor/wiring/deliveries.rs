use super::*;
use serde_json::{json, Value};

const COMMENT: &str = "/repos/o/r/issues/5/comments";
const EDIT: &str = "/repos/o/r/issues/comments/3";
const CHECKS: &str = "/repos/o/r/check-runs";
const RERUN: &str = "/repos/o/r/actions/runs/77/rerun-failed-jobs";

fn round(pool: &mut Pool) {
    pool.reruns.try_at = 0;
    pool.rerun_due();
}

fn failed_pr(attempt: Arc<AtomicU64>, comment: Arc<Mutex<String>>) -> impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static {
    let answer = github_that_passes_on(u64::MAX, attempt.clone(), true, comment);
    move |m, p, b| {
        let n = attempt.load(Ordering::SeqCst);
        if m == "GET" && (p == "/repos/o/r/actions/runs/77/jobs?filter=latest&per_page=100" || p == format!("/repos/o/r/actions/runs/77/attempts/{n}/jobs?per_page=100")) {
            return (200, json!({"total_count":1, "jobs":[{
                "id":800+n, "name":"k", "runner_name":"one", "conclusion":"failure",
                "steps":[{"name":"Run pytest", "number":1, "conclusion":"failure"}]
            }]}).to_string());
        }
        if m == "GET" && p == format!("/repos/o/r/actions/jobs/{}/logs", 800 + n) {
            return (200, assertion_log(1));
        }
        answer(m, p, b)
    }
}

fn assert_failed_check(fake: &Fake, attempt: u64, test: &str) {
    let checks = fake.bodies("POST", CHECKS);
    assert_eq!(checks.len(), 1, "{:?}", fake.calls());
    let check: Value = serde_json::from_str(&checks[0]).unwrap();
    assert_eq!(check["head_sha"], SHA);
    assert_eq!(check["name"], "ci-pool tests");
    assert_eq!(check["conclusion"], "failure", "{check}");
    let summary = check["output"]["summary"].as_str().unwrap();
    assert!(summary.contains(&format!("Attempt {attempt} of this run")) && summary.contains(test), "{summary}");
}

#[test]
fn an_owed_retry_comment_does_not_swallow_the_next_failed_attempt() {
    let attempt = Arc::new(AtomicU64::new(1));
    let comment = Arc::new(Mutex::new(String::new()));
    let answer = failed_pr(attempt.clone(), comment.clone());
    let current = attempt.clone();
    let fake = listen(move |m, p, b| {
        if (m, p) == ("POST", COMMENT) && current.load(Ordering::SeqCst) == 1 {
            return (0, String::new());
        }
        answer(m, p, b)
    });
    let (mut pool, dir) = pool_for("owed-retry", &fake);
    a_job_ends(&mut pool, 1, "one", 77, false, Some(results_line_named(&["new::t"], &[])), "failed");
    round(&mut pool);
    assert_eq!(fake.count("POST", RERUN), 1, "{:?}", fake.calls());
    assert!(fake.bodies("POST", COMMENT).iter().any(|b| b.contains("running again")));
    assert!(comment.lock().unwrap().is_empty());
    assert_eq!(fake.count("POST", CHECKS), 0);

    // The next attempt fails on a test already on main before the comment can be delivered.
    attempt.store(2, Ordering::SeqCst);
    a_job_ends(&mut pool, 2, "one", 77, false, Some(results_line_named(&["seed::t"], &["new::t"])), "failed");
    round(&mut pool);
    round(&mut pool);
    assert_eq!(fake.count("POST", RERUN), 1);
    assert_failed_check(&fake, 2, "seed::t");
    let text = comment.lock().unwrap();
    assert!(text.contains(r#""state":"red""#) && text.contains("Run pytest"), "{text}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Interrupt the check just as GitHub accepts the comment. No second job event will arrive.
fn interrupted_check(tag: &str, interrupt: fn(&Gh, &Path)) -> (Pool, Fake, std::path::PathBuf) {
    let comment = Arc::new(Mutex::new(String::new()));
    let answer = failed_pr(Arc::new(AtomicU64::new(2)), comment.clone());
    let (send, receive) = mpsc::channel::<(Arc<Gh>, std::path::PathBuf)>();
    let fake = listen(move |m, p, b| {
        let response = answer(m, p, b);
        if (m, p) == ("POST", COMMENT) {
            let (gh, dir) = receive.try_recv().unwrap();
            interrupt(&gh, &dir);
        }
        response
    });
    let (mut pool, dir) = pool_for(tag, &fake);
    send.send((pool.gh.clone(), dir.clone())).unwrap();
    a_job_ends(&mut pool, 2, "one", 77, false, Some(results_line_named(&["seed::t"], &[])), "failed");
    round(&mut pool);
    assert!(comment.lock().unwrap().contains("Run pytest"), "{:?}", fake.calls());
    assert_eq!(fake.count("POST", CHECKS), 0);
    (pool, fake, dir)
}

fn finish_check(pool: &mut Pool, fake: &Fake) {
    round(pool);
    round(pool);
    assert_failed_check(fake, 2, "seed::t");
    assert_eq!(fake.count("POST", COMMENT), 1);
    assert_eq!(fake.count("PATCH", EDIT), 0, "the comment was already delivered");
}

#[test]
fn the_check_still_arrives_when_quarantine_reads_again_after_the_comment() {
    let (mut pool, fake, dir) = interrupted_check("owed-quarantine", |_, dir| {
        std::fs::create_dir(dir.join("quarantine.json")).unwrap();
    });
    std::fs::remove_dir(dir.join("quarantine.json")).unwrap();
    crate::quarantine::Store::default().save(&pool.cfg.state_dir).unwrap();
    finish_check(&mut pool, &fake);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_check_still_arrives_when_the_comment_used_the_last_request() {
    let (mut pool, fake, dir) = interrupted_check("owed-limit", |gh, _| gh.hold_rest_for_test(600));
    assert!(pool.gh.waiting().is_some());
    pool.gh = Arc::new(Gh::with_base("t".into(), &fake.url));
    finish_check(&mut pool, &fake);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_rerun_refused_with_422_gets_a_final_check_and_comment() {
    let comment = Arc::new(Mutex::new(String::new()));
    let answer = failed_pr(Arc::new(AtomicU64::new(1)), comment.clone());
    let fake = listen(move |m, p, b| match (m, p) {
        ("POST", RERUN) => (422, r#"{"message":"Cannot rerun this workflow"}"#.into()),
        _ => answer(m, p, b),
    });
    let (mut pool, dir) = pool_for("refused-retry", &fake);
    a_job_ends(&mut pool, 1, "one", 77, false, Some(results_line_named(&["new::t"], &[])), "failed");
    round(&mut pool);
    round(&mut pool);
    assert_eq!(fake.count("POST", RERUN), 1, "{:?}", fake.calls());
    assert_failed_check(&fake, 1, "new::t");
    let (events, _) = crate::flaky::events::read(&pool.cfg.state_dir).unwrap();
    assert!(!events.iter().any(|e| e.kind == "excuse"), "a refused request unblocked nothing");
    let text = comment.lock().unwrap();
    assert!(text.contains("Run pytest") && !text.contains("running again"), "{text}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// A created check is visible on the commit even if the creation response lost its id.
fn checks_api(created: &'static str) -> Fake {
    let answer = github(|id| run_json(id, 2, false));
    let checks = Mutex::new(Vec::<Value>::new());
    let list = format!("/repos/o/r/commits/{SHA}/check-runs");
    listen(move |m, p, b| match (m, p) {
        ("POST", CHECKS) => {
            let mut check: Value = serde_json::from_str(b).unwrap();
            check["id"] = 42.into();
            checks.lock().unwrap().push(check);
            (201, created.into())
        }
        ("GET", q) if q.starts_with(&list) => {
            let saved = checks.lock().unwrap();
            (200, json!({"total_count": saved.len(), "check_runs": *saved}).to_string())
        }
        ("PATCH", "/repos/o/r/check-runs/42") => (200, r#"{"id":42}"#.into()),
        _ => answer(m, p, b),
    })
}

fn revisit(pool: &mut Pool, fake: &Fake) {
    add_run(pool, 77);
    round(pool);
    assert_eq!((fake.count("POST", CHECKS), fake.count("PATCH", "/repos/o/r/check-runs/42")), (1, 1), "{:?}", fake.calls());
}

#[test]
fn a_full_check_cache_keeps_the_new_check_for_the_next_write() {
    let fake = checks_api(r#"{"id":42}"#);
    let (mut pool, dir) = pool_for("full-checks", &fake);
    let recent = now() - 60;
    for i in 0..crate::flaky::CHECKS_MAX as u64 {
        pool.reruns.tests.checks.insert(("o/r".into(), 5000 + i), (10000 + i, recent));
    }
    add_run(&mut pool, 77);
    round(&mut pool);
    assert_eq!(fake.count("POST", CHECKS), 1);
    revisit(&mut pool, &fake);
    assert!(pool.reruns.tests.checks.len() <= crate::flaky::CHECKS_MAX);
    assert_eq!(pool.reruns.tests.checks[&("o/r".into(), 77)].0, 42);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_created_check_without_an_id_is_reported_and_not_created_twice() {
    let fake = checks_api(r#"{"status":"completed"}"#);
    let (mut pool, dir) = pool_for("check-no-id", &fake);
    add_run(&mut pool, 77);
    round(&mut pool);
    assert_eq!(fake.count("POST", CHECKS), 1);
    let faults = pool.ledger.read(|l| l.faults(now(), 86_400));
    revisit(&mut pool, &fake);
    assert!(faults.iter().any(|(repo, kind, _)| repo == "o/r" && kind == "check-run"), "{faults:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn an_unreadable_check_cache_at_restart_is_reported_and_does_not_duplicate_the_check() {
    let fake = checks_api(r#"{"id":42}"#);
    let (mut pool, dir) = pool_for("check-restore", &fake);
    add_run(&mut pool, 77);
    round(&mut pool);
    assert_eq!(fake.count("POST", CHECKS), 1);
    drop(pool);
    let file = dir.join("test-runs.json");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let path = dir.join("ci-pool.toml").to_string_lossy().into_owned();
    let mut again = Pool::new(load_cfg(&path).unwrap(), path, Arc::new(Gh::with_base("t".into(), &fake.url)));
    let problems = statefiles::problems(&again.cfg.state_dir, now());
    std::fs::remove_dir(file).unwrap();
    revisit(&mut again, &fake);
    assert!(problems.iter().any(|(_, what, _)| what.contains("test-runs.json")), "{problems:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_completed_run_without_a_head_keeps_its_check_until_the_head_is_known() {
    let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let state = ready.clone();
    let answer = github(|id| run_json(id, 2, false));
    let fake = listen(move |m, p, b| {
        if m == "GET" && p == "/repos/o/r/actions/runs/77" && !state.load(Ordering::SeqCst) {
            let mut run: Value = serde_json::from_str(&run_json(77, 2, false)).unwrap();
            run.as_object_mut().unwrap().remove("head_sha");
            return (200, run.to_string());
        }
        answer(m, p, b)
    });
    let (mut pool, dir) = pool_for("no-head", &fake);
    add_run(&mut pool, 77);
    round(&mut pool);
    assert_eq!(fake.count("POST", CHECKS), 0);
    assert_eq!(fake.count("GET", "/repos/o/r/actions/runs/77/attempts/"), 0, "a partial run response cannot authorize a decision");
    ready.store(true, Ordering::SeqCst);
    round(&mut pool);
    assert_eq!(fake.count("POST", CHECKS), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_failed_check_cache_write_is_reported_and_repaired_by_updating_the_check() {
    let fake = checks_api(r#"{"id":42}"#);
    let (mut pool, dir) = pool_for("check-save", &fake);
    let path = dir.join("test-runs.json");
    std::fs::create_dir(&path).unwrap();
    add_run(&mut pool, 77);
    round(&mut pool);
    assert!(pool.ledger.read(|l| l.faults(now(), 86_400)).iter().any(|(_, k, _)| k == "check-run"));
    std::fs::remove_dir(path).unwrap();
    round(&mut pool);
    assert_eq!(fake.count("POST", CHECKS), 1);
    assert_eq!(fake.count("PATCH", "/repos/o/r/check-runs/42"), 1);
    let mut saved = crate::flaky::TestState::default();
    saved.restore(&pool.cfg.state_dir);
    assert_eq!(saved.checks[&("o/r".into(), 77)].0, 42);
    std::fs::remove_dir_all(dir).unwrap();
}
