//! The supervisor's calls to the outside for test results, driven through the real round
//! (`rerun_due`, `look_at_runs`, `on_event`) against a listener of the test's own that stands for
//! GitHub and records every request. Taking a call out of the supervisor turns one of these red.

use super::*;
use crate::quarantine::JobResult;
use std::net::TcpListener;
use std::sync::Mutex;

type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

pub(super) struct Fake {
    pub url: String,
    pub seen: Seen,
}

impl Fake {
    /// `(method, path)` of every request so far, in order.
    pub fn calls(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap().iter().map(|(m, p, _)| (m.clone(), p.clone())).collect()
    }
    pub fn count(&self, method: &str, prefix: &str) -> usize {
        self.calls().iter().filter(|(m, p)| m == method && p.starts_with(prefix)).count()
    }
    pub fn bodies(&self, method: &str, prefix: &str) -> Vec<String> {
        self.seen.lock().unwrap().iter().filter(|(m, p, _)| m == method && p.starts_with(prefix)).map(|(_, _, b)| b.clone()).collect()
    }
}

/// A listener on a free local port that answers every request with `answer(method, path, body)`
/// (a code of 0 drops the connection without an answer).
pub(super) fn listen(answer: impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static) -> Fake {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut s) = conn else { continue };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let head_end = loop {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break None;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(i + 4);
                }
            };
            let Some(he) = head_end else { continue };
            let head = String::from_utf8_lossy(&buf[..he]).to_string();
            let len: usize = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse().ok())).unwrap_or(0);
            while buf.len() < he + len {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let mut first = head.lines().next().unwrap_or("").split_whitespace();
            let (method, path) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
            let body = String::from_utf8_lossy(&buf[he..]).to_string();
            let (code, text) = answer(&method, &path, &body);
            log.lock().unwrap().push((method, path, body));
            // Code 0: the connection is dropped with no answer, as a network that fails does.
            if code == 0 {
                continue;
            }
            let _ = write!(s, "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
        }
    });
    Fake { url, seen }
}

/// A pool whose GitHub is `fake`, with its state in a folder of its own.
pub(super) fn pool_for(tag: &str, fake: &Fake) -> (Pool, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("cipool-wiring-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
    std::fs::create_dir_all(&dir).unwrap();
    let text = format!("owners = [\"o\"]\n{}", crate::config::SAMPLE.replace("state_dir = \"state\"", &format!("state_dir = '{}'", dir.display())));
    crate::util::write_atomic(dir.join("ci-pool.toml"), text.as_bytes()).unwrap();
    let path = dir.join("ci-pool.toml").to_string_lossy().into_owned();
    let mut pool = Pool::new(load_cfg(&path).unwrap(), path, Arc::new(Gh::with_base("t".into(), &fake.url)));
    pool.reruns.try_at = 0;
    seed_tracked_jobs(&mut pool, &["test", "k"]);
    (pool, dir)
}

/// Tracked runs of `jobs` of `ci.yml` on `main`, noted long ago: what a pull request's tests are
/// new against. A job no tracked run was noted for has nothing to be new against.
fn seed_tracked_jobs(pool: &mut Pool, jobs: &[&str]) {
    let info = crate::flaky::RunInfo { branch: "main".into(), head_sha: "a".repeat(40), tracked: true, workflow: "ci.yml".into(), ..Default::default() };
    pool.ledger.edit(|l| {
        for (i, job) in jobs.iter().enumerate() {
            let run = 9_000 + i as u64;
            l.add_pending("o/r", job, run, crate::flaky::Batch { sha: "a".repeat(40), passed: vec![crate::flaky::short_hash("seed::t")], ..Default::default() }, 1_000);
            l.settle_run("o/r", run, &info, 20);
        }
    });
}

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// What GitHub says of run `id` of `o/r`: failed, attempt `attempt`, on `main` (a push) or on pull request 5.
pub(super) fn run_json(id: u64, attempt: u64, pr: bool) -> String {
    serde_json::json!({
        "id": id, "status": "completed", "conclusion": "failure", "run_attempt": attempt, "head_sha": SHA,
        "head_branch": if pr { "feature" } else { "main" }, "event": if pr { "pull_request" } else { "push" },
        "path": ".github/workflows/ci.yml",
        "pull_requests": if pr { serde_json::json!([{"number": 5, "base": {"sha": "b".repeat(40)}}]) } else { serde_json::json!([]) },
        "head_repository": {"full_name": "o/r"}, "repository": {"full_name": "o/r"}
    })
    .to_string()
}

fn assertion_log(failed: usize) -> String {
    format!("##[group]Run pytest\n##[endgroup]\nAssertionError: unexpected result\n=== {failed} failed in 0.14s ===\n##[error]Process completed with exit code 1.")
}

fn github(runs: fn(u64) -> String) -> impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static {
    move |m, p, _| {
        if let Some(id) = p.strip_prefix("/repos/o/r/actions/runs/").and_then(|x| x.parse::<u64>().ok()).filter(|_| m == "GET") {
            return (200, runs(id));
        }
        match (m, p) {
            ("GET", q) if q.ends_with("/logs") => (200, assertion_log(1)),
            ("GET", q) if q.contains("/attempts/") && q.contains("/jobs?") => {
                let (name, runner) = if q.contains("/runs/700/") {
                    ("k", if q.contains("/attempts/1/") { "r0" } else { "r1" })
                } else if q.contains("/runs/40") || q.contains("/runs/500/") {
                    ("k", "r1")
                } else { ("test", "runner") };
                (200, failed_page(name, runner))
            }
            ("GET", "/repos/o/r") => (200, r#"{"default_branch":"main"}"#.into()),
            ("GET", q) if q.starts_with("/repos/o/r/contents/.ci-pool/tests.toml?ref=") => (404, "{}".into()),
            ("POST", q) if q.ends_with("/rerun-failed-jobs") => (201, "{}".into()),
            ("POST", "/repos/o/r/check-runs") => (201, r#"{"id":9}"#.into()),
            ("PATCH", q) if q.starts_with("/repos/o/r/check-runs/") => (200, r#"{"id":9}"#.into()),
            ("GET", q) if q.starts_with("/repos/o/r/pulls/5/files") => (200, r#"[{"filename":"tests/test_a.py"}]"#.into()),
            ("GET", _) => (200, "[]".into()),
            _ => (201, "{}".into()),
        }
    }
}

fn failed_page(name: &str, runner: &str) -> String {
    serde_json::json!({"total_count":1,"jobs":[{"id":1,"name":name,"runner_name":runner,"conclusion":"failure","steps":[{"name":"Run pytest","conclusion":"failure"}]}]}).to_string()
}

fn red(files: &str) -> Vec<Option<JobResult>> {
    vec![Some(JobResult { key: "test".into(), red: vec!["new::t".into()], complete: true, outside: false, secs: 60, files: vec![files.into()], ..Default::default() })]
}

fn add_run(pool: &mut Pool, id: u64) {
    pool.reruns.list.push(Rerun::new("o/r".into(), id, outcome::Next::Back(outcome::Why::Failed), 0));
    pool.reruns.tests.red.insert(("o/r".into(), id), red(""));
    pool.reruns.tests.failed_on.insert(("o/r".into(), id), vec![Some("runner".into())]);
    pool.reruns.tests.had.insert(("o/r".into(), id));
    pool.reruns.tests.default_branch.insert("o/r".into(), "main".into());
}

#[test]
fn github_names_the_job_and_commit_and_only_the_base_can_opt_a_pull_request_out() {
    for (rule, again) in [("none", true), ("admin", false), ("base", false), ("test", false), ("unreadable", false), ("pin", true)] {
        let ok = github(|id| run_json(id, 1, true));
        let path = format!("/repos/o/r/contents/.ci-pool/tests.toml?ref={}", "b".repeat(40));
        let expected = path.clone();
        let fake = listen(move |m, p, b| {
            if p == expected {
                let text = match rule {
                    "base" => "no_rerun_jobs = ['test']",
                    "test" => "no_rerun_tests = ['db::*']",
                    "pin" => "no_rerun_jobs = ['forged']",
                    "unreadable" => return (500, "{}".into()),
                    _ => "",
                };
                return (200, serde_json::json!({"encoding":"base64", "content":crate::onboard::base64_encode(text.as_bytes())}).to_string());
            }
            ok(m, p, b)
        });
        let (mut pool, dir) = pool_for("trusted", &fake);
        if rule == "admin" {
            pool.cfg.tests.no_rerun_jobs = vec!["o/r::test".into()];
        }
        let batch = crate::flaky::Batch { sha: "f".repeat(40), job: "forged".into(), failed: vec!["db::slow".into()], failed_hashes: vec![crate::flaky::short_hash("db::slow")], optout_tests: vec!["db::*".into()], ..Default::default() };
        let key = crate::peaks::job_key("o/r", ".github/workflows/ci.yml", "test");
        a_job_named_ends(&mut pool, 1, "runner", &key, 17, false, Some(serde_json::to_string(&batch).unwrap()), "failed");
        pool.reruns.tests.default_branch.insert("o/r".into(), "main".into());
        pool.rerun_due();
        assert_eq!(fake.count("GET", &path), if rule == "unreadable" { 2 } else { 1 });
        assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/17/rerun-failed-jobs"), usize::from(again), "{rule}: {:?}", fake.calls());
        assert_eq!(pool.ledger.read(|l| crate::flaky::history(l)[0].jobs.clone()), ["test"]);
        pool.ledger.flush(true);
        let data: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("tests.json")).unwrap()).unwrap();
        assert!(data["commits"].as_array().unwrap().iter().any(|c| c["run"] == 17 && c["sha"] == SHA && c["job"] == "test"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn manual_quarantine_matches_the_github_job_even_when_the_report_pins_another_name() {
    for (scope, covered) in [("test", true), ("forged", false)] {
        let fake = listen(github(|id| run_json(id, 1, true)));
        let (mut pool, dir) = pool_for("scope", &fake);
        let mut store = crate::quarantine::Store::default();
        store.add(crate::quarantine::Entry { repo: "o/r".into(), job: scope.into(), test: "db::slow".into(), reason: "network".into(), by: "me".into(), ..Default::default() }).unwrap();
        store.save(&pool.cfg.state_dir).unwrap();
        pool.cfg.tests.rerun_new_tests = false;
        pool.cfg.tests.rerun_quarantined = true;
        let b = crate::flaky::Batch { sha: SHA.into(), job: "forged".into(), failed: vec!["db::slow".into()], failed_hashes: vec![crate::flaky::short_hash("db::slow")], ..Default::default() };
        a_job_named_ends(&mut pool, 1, "runner", "test", 81, false, Some(serde_json::to_string(&b).unwrap()), "failed");
        pool.rerun_due();
        assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/81/rerun-failed-jobs"), usize::from(covered));
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn a_round_of_fifty_failed_runs_asks_github_to_run_only_as_many_again_as_the_budget_pays_for() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("budget", &fake);
    pool.cfg.tests.rerun_budget_mins = 3;
    for id in 100..150 {
        add_run(&mut pool, id);
    }
    pool.rerun_due();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/"), 3, "{:?}", fake.calls().len());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_pull_request_run_has_its_changed_files_read_once() {
    let fake = listen(github(|id| run_json(id, 1, true)));
    let (mut pool, dir) = pool_for("files", &fake);
    add_run(&mut pool, 77);
    pool.rerun_due();
    assert_eq!(fake.count("GET", "/repos/o/r/pulls/5/files"), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_run_let_through_by_an_excuse_is_one_line_in_the_event_log_and_a_note_for_the_new_attempt() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("excuse", &fake);
    add_run(&mut pool, 77);
    pool.rerun_due();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 1);
    let (events, _) = crate::flaky::events::read(&pool.cfg.state_dir).unwrap();
    assert!(events.iter().any(|e| e.kind == "excuse" && e.note.contains("run 77")), "{events:?}");
    assert!(pool.reruns.tests.notes.contains_key(&("o/r".to_string(), 77)), "the new attempt is to be told what for");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_change_of_a_tests_state_found_in_a_round_is_written_to_the_event_log() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("changes", &fake);
    let info = crate::flaky::RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, workflow: "ci.yml".into(), ..Default::default() };
    pool.ledger.edit(|l| {
        let b = |passed: bool| crate::flaky::Batch { sha: SHA.into(), failed: if passed { vec![] } else { vec!["t::x".into()] }, passed: if passed { vec![crate::flaky::short_hash("t::x")] } else { vec![] }, ..Default::default() };
        let t = now();
        l.add_pending("o/r", "test", 1, b(true), t - 100);
        l.settle_run("o/r", 1, &info, 20);
        l.add_pending("o/r", "test", 2, b(false), t - 50);
        l.settle_run("o/r", 2, &info, 20);
    });
    pool.rerun_due();
    let (events, _) = crate::flaky::events::read(&pool.cfg.state_dir).unwrap();
    assert!(events.iter().any(|e| e.kind == "state" && e.test == "t::x" && e.to == "flaky"), "{events:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_last_failure_of_a_run_with_results_gets_the_check_run_and_a_refused_one_the_commit_status() {
    let fake = listen(github(|id| run_json(id, 2, false)));
    let (mut pool, dir) = pool_for("check", &fake);
    add_run(&mut pool, 77);
    pool.rerun_due();
    let bodies = fake.bodies("POST", "/repos/o/r/check-runs");
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains("ci-pool tests") && bodies[0].contains(SHA) && bodies[0].contains("failure"), "{}", bodies[0]);
    assert!(bodies[0].contains("Attempt 2 of this run") && bodies[0].contains("Reruns for tests today"), "the attempt and the budget are in the summary: {}", bodies[0]);
    let _ = std::fs::remove_dir_all(&dir);

    let refused = listen(|m, p, b| {
        let ok = github(|id| run_json(id, 2, false));
        if p == "/repos/o/r/check-runs" { (403, "{}".into()) } else { ok(m, p, b) }
    });
    let (mut pool, dir) = pool_for("status", &refused);
    add_run(&mut pool, 77);
    pool.rerun_due();
    let st = refused.bodies("POST", &format!("/repos/o/r/statuses/{SHA}"));
    assert_eq!(st.len(), 1, "{:?}", refused.calls());
    assert!(st[0].contains("ci-pool tests") && st[0].contains("failure"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Clone)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn job_named(name: &str, w: Capture) -> Job {
    let mut job = Job::for_test(name, 0, Arc::new(std::sync::atomic::AtomicBool::new(false)));
    (job.repo, job.mem_mb, job.cpu_c, job.mem_max_mb, job.started) = ("o/r".into(), 1, 1, 1, 0);
    job.stdin = Some(Box::new(w));
    job
}

#[test]
fn a_job_that_starts_for_a_run_with_a_note_is_sent_the_note_once_per_failed_job_and_then_no_more() {
    let fake = listen(github(|id| run_json(id, 2, false)));
    let (mut pool, dir) = pool_for("note", &fake);
    let (w1, w2) = (Capture(Arc::new(Mutex::new(Vec::new()))), Capture(Arc::new(Mutex::new(Vec::new()))));
    pool.jobs.insert(1, job_named("r1", w1.clone()));
    pool.jobs.insert(2, job_named("r2", w2.clone()));
    pool.reruns.tests.notes.insert(("o/r".into(), 77), (now(), "new: a::t".into(), 1));
    let started = |runner: &str| Event::Job { runner: runner.into(), repo: "o/r".into(), run_id: 77, result: String::new(), size: String::new(), event: "push".into() };
    pool.on_event(started("r1"));
    assert_eq!(String::from_utf8(w1.0.lock().unwrap().clone()).unwrap(), "note new: a::t\n");
    pool.on_event(started("r2"));
    assert_eq!(String::from_utf8(w2.0.lock().unwrap().clone()).unwrap(), crate::sched::NO_NOTE, "the note was for one failed job: a later attempt does not get it");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_write_for_the_same_run_updates_its_check_run_instead_of_making_another() {
    let fake = listen(github(|id| run_json(id, 2, false)));
    let (mut pool, dir) = pool_for("update", &fake);
    add_run(&mut pool, 77);
    pool.rerun_due();
    assert_eq!(pool.reruns.tests.checks.get(&("o/r".to_string(), 77)).map(|c| c.0), Some(9));
    add_run(&mut pool, 77);
    pool.reruns.try_at = 0;
    pool.rerun_due();
    assert_eq!((fake.count("POST", "/repos/o/r/check-runs"), fake.count("PATCH", "/repos/o/r/check-runs/9")), (1, 1), "{:?}", fake.calls());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_run_with_no_results_gets_a_failing_check_never_a_neutral_one() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("noresults", &fake);
    let info = crate::flaky::RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, workflow: "ci.yml".into(), ..Default::default() };
    pool.ledger.edit(|l| {
        l.add_pending("o/r", "test", 1, crate::flaky::Batch { sha: SHA.into(), passed: vec![crate::flaky::short_hash("t::x")], ..Default::default() }, now());
        l.settle_run("o/r", 1, &info, 20);
    });
    pool.reruns.list.push(Rerun::new("o/r".into(), 88, outcome::Next::Back(outcome::Why::Failed), 0));
    pool.rerun_due();
    let b = fake.bodies("POST", "/repos/o/r/check-runs");
    assert_eq!(b.len(), 1, "{:?}", fake.calls());
    assert!(b[0].contains("failure") && b[0].contains("the run failed and left no test results"), "a failed run without results is not neutral: {}", b[0]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_repository_that_never_left_results_still_gets_the_check_from_the_runs_conclusion() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("never", &fake);
    pool.reruns.list.push(Rerun::new("o/r".into(), 88, outcome::Next::Back(outcome::Why::Failed), 0));
    pool.rerun_due();
    let b = fake.bodies("POST", "/repos/o/r/check-runs");
    assert!(b.len() == 1 && b[0].contains("failure"), "{b:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn two_runs_of_one_pull_request_head_read_the_changed_files_once() {
    let fake = listen(github(|id| run_json(id, 1, true)));
    let (mut pool, dir) = pool_for("onceper", &fake);
    add_run(&mut pool, 77);
    add_run(&mut pool, 78);
    pool.rerun_due();
    assert_eq!(fake.count("GET", "/repos/o/r/pulls/5/files"), 1, "both runs are of one head commit");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_read_of_the_changed_files_holds_the_run_and_the_real_round_asks_again() {
    let ok = github(|id| run_json(id, 1, true));
    let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let d2 = down.clone();
    let fake = listen(move |m, p, b| if p.contains("/pulls/5/files") && d2.load(std::sync::atomic::Ordering::Relaxed) { (500, "{}".into()) } else { ok(m, p, b) });
    let (mut pool, dir) = pool_for("failread", &fake);
    add_run(&mut pool, 77);
    pool.rerun_due();
    assert_eq!(pool.reruns.list.len(), 1, "the run is not decided blind: it stays on the list");
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 0);
    assert_eq!(pool.ledger.read(|l| l.faults(now(), 60)).iter().map(|f| (f.1.as_str(), f.2.n)).collect::<Vec<_>>(), vec![("changed-files", 1)]);
    down.store(false, std::sync::atomic::Ordering::Relaxed);
    pool.reruns.try_at = 0;
    pool.rerun_due();
    assert!(fake.count("GET", "/repos/o/r/pulls/5/files") >= 2, "asked again by the round itself");
    assert_eq!(pool.reruns.tests.changed.len(), 1);
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 1, "decided with the files");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_file_reads_rotate_behind_unserved_runs_and_fast_polls_do_not_age_the_hold() {
    let ok = github(|id| run_json(id, 1, true).replace(SHA, &format!("{id:040x}")).replace(r#""number":5"#, &format!(r#""number":{id}"#)));
    let fake = listen(move |m, p, b| if p.contains("/files?") { (500, "{}".into()) } else { ok(m, p, b) });
    let (mut pool, dir) = pool_for("rotate", &fake);
    for id in 1..=101 { add_run(&mut pool, id); }
    pool.rerun_due();
    assert_eq!(fake.count("GET", "/repos/o/r/pulls/101/files"), 0);
    pool.reruns.try_at = 0;
    pool.rerun_due();
    let reads: Vec<_> = fake.calls().into_iter().filter(|(_, p)| p.contains("/files?")).collect();
    assert_eq!(reads.len(), 200);
    assert!(reads[100].1.starts_with("/repos/o/r/pulls/101/files"));
    assert!(pool.reruns.list.iter().all(|r| r.waited.0 == 1));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_thousand_failing_pull_request_runs_are_read_a_hundred_a_round_oldest_first_and_none_is_decided_blind() {
    let fake = listen(move |m, p, _| {
        let sha = |id: u64| format!("{id:040x}");
        if m == "GET" {
            if p.ends_with("/logs") { return (200, assertion_log(1)); }
            if p.contains("/attempts/") { return (200, failed_page("test", "runner")); }
            if let Some(id) = p.strip_prefix("/repos/o/r/actions/runs/").and_then(|x| x.parse::<u64>().ok()) {
                let j = run_json(id, 1, true).replace(SHA, &sha(id)).replace(r#""number":5"#, &format!(r#""number":{id}"#));
                return (200, j);
            }
            if p.starts_with("/repos/o/r/pulls/") {
                return (200, r#"[{"filename":"x.py"}]"#.into());
            }
            if p.starts_with("/repos/o/r/contents/") {
                return (404, "{}".into());
            }
            if p == "/repos/o/r" {
                return (200, r#"{"default_branch":"main"}"#.into());
            }
            return (200, "[]".into());
        }
        (201, r#"{"id":1}"#.into())
    });
    let (mut pool, dir) = pool_for("thousand", &fake);
    pool.cfg.tests.rerun_budget_mins = 100_000;
    for id in 1000..2000u64 {
        pool.reruns.list.push(Rerun::new("o/r".into(), id, outcome::Next::Back(outcome::Why::Failed), 0));
        pool.reruns.tests.red.insert(("o/r".into(), id), red(""));
        pool.reruns.tests.failed_on.insert(("o/r".into(), id), vec![Some("runner".into())]);
        pool.reruns.tests.had.insert(("o/r".into(), id));
    }
    pool.reruns.tests.default_branch.insert("o/r".into(), "main".into());
    let files_read = |f: &Fake| -> Vec<String> { f.calls().into_iter().filter(|(m, p)| m == "GET" && p.contains("/pulls/") && p.contains("/files")).map(|c| c.1).collect() };
    for round in 1..=10usize {
        pool.reruns.try_at = 0;
        pool.rerun_due();
        let read = files_read(&fake);
        assert_eq!(read.len(), 100 * round, "a hundred reads a round (round {round})");
        let newest: Vec<&String> = read[100 * (round - 1)..].iter().collect();
        let expect: Vec<String> = (1000 + 100 * (round as u64 - 1)..1000 + 100 * round as u64).map(|n| format!("/repos/o/r/pulls/{n}/files?per_page=100&page=1")).collect();
        assert_eq!(newest.iter().map(|s| s.as_str()).collect::<Vec<_>>(), expect.iter().map(|s| s.as_str()).collect::<Vec<_>>(), "oldest first (round {round})");
        assert_eq!(pool.reruns.list.len(), 1000 - 100 * round, "the ones not read are held, not decided (round {round})");
    }
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/"), 1000, "every run was decided, with its files");
    assert!(fake.bodies("POST", "/repos/o/r/issues/").iter().all(|b| !b.contains("decided without the list of changed files")), "none was decided blind");
    assert!(pool.ledger.read(|l| l.faults(now(), 60)).iter().all(|f| f.1 != "changed-files-blind"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A run whose files cannot be read is held 15 rounds or 30 minutes; after that it is decided
/// and its comment says it was decided without them.
#[test]
fn a_run_decided_after_the_wait_for_its_changed_files_says_so_in_its_comment() {
    let ok = github(|id| run_json(id, 1, true));
    let fake = listen(move |m, p, b| if p.contains("/pulls/5/files") { (500, "{}".into()) } else { ok(m, p, b) });
    let (mut pool, dir) = pool_for("blind", &fake);
    add_run(&mut pool, 77);
    for round in 1..=15 {
        pool.reruns.try_at = 0;
        pool.rerun_due();
        assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 0, "held in round {round}");
        assert!(fake.bodies("POST", "/repos/o/r/issues/5/comments").is_empty(), "nothing said in round {round}");
        pool.reruns.list[0].last_wait -= 60;
    }
    pool.reruns.try_at = 0;
    pool.rerun_due();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 1, "decided in the sixteenth round");
    let said = fake.bodies("POST", "/repos/o/r/issues/5/comments");
    assert!(said.len() == 1 && said[0].contains("decided without the list of changed files"), "{said:?}");
    assert!(pool.ledger.read(|l| l.faults(now(), 60)).iter().any(|f| f.1 == "changed-files-blind"));
    let _ = std::fs::remove_dir_all(&dir);

    // The time bound: a run that has waited half an hour is decided at its next look, however few rounds that were.
    let ok = github(|id| run_json(id, 1, true));
    let fake = listen(move |m, p, b| if p.contains("/pulls/5/files") { (500, "{}".into()) } else { ok(m, p, b) });
    let (mut pool, dir) = pool_for("blindtime", &fake);
    add_run(&mut pool, 77);
    pool.rerun_due();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 0);
    pool.reruns.list[0].waited.1 = now() - 1800;
    pool.reruns.try_at = 0;
    pool.rerun_due();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 1);
    assert!(fake.bodies("POST", "/repos/o/r/issues/5/comments").iter().any(|b| b.contains("decided without the list of changed files")));
    let _ = std::fs::remove_dir_all(&dir);

    // A run decided with its files says nothing of the kind.
    let fake = listen(github(|id| run_json(id, 1, true)));
    let (mut pool, dir) = pool_for("notblind", &fake);
    add_run(&mut pool, 77);
    pool.rerun_due();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 1);
    assert!(fake.bodies("POST", "/repos/o/r/issues/5/comments").iter().all(|b| !b.contains("without the list")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_fork_run_that_lists_no_pull_request_finds_it_by_the_head_commit() {
    let ok = github(|id| {
        let mut run: serde_json::Value = serde_json::from_str(&run_json(id, 1, true)).unwrap();
        run["pull_requests"] = serde_json::json!([]);
        run.to_string()
    });
    let fake = listen(move |m, p, b| if p.starts_with("/repos/o/r/commits/") && p.ends_with("/pulls") { (200, r#"[{"number":5}]"#.into()) } else { ok(m, p, b) });
    let (mut pool, dir) = pool_for("fork", &fake);
    add_run(&mut pool, 77);
    pool.rerun_due();
    assert_eq!(fake.count("GET", "/repos/o/r/pulls/5/files"), 1, "{:?}", fake.calls());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_cache_of_pull_request_heads_drops_the_one_used_longest_ago_and_not_everything() {
    let fake = listen(github(|id| run_json(id, 1, true)));
    let (mut pool, dir) = pool_for("lru", &fake);
    for i in 0..crate::flaky::CHANGED_MAX {
        pool.reruns.tests.changed.insert(("o/r".into(), format!("head{i}")), (100 + i as u64, vec![]));
    }
    add_run(&mut pool, 77);
    pool.rerun_due();
    let c = &pool.reruns.tests.changed;
    assert_eq!(c.len(), crate::flaky::CHANGED_MAX);
    assert!(!c.contains_key(&("o/r".to_string(), "head0".to_string())) && c.contains_key(&("o/r".to_string(), "head1".to_string())) && c.contains_key(&("o/r".to_string(), SHA.to_string())));
    let _ = std::fs::remove_dir_all(&dir);
}

fn change_state(pool: &mut Pool) {
    let info = crate::flaky::RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, workflow: "ci.yml".into(), ..Default::default() };
    pool.ledger.edit(|l| {
        let b = |passed: bool| crate::flaky::Batch { sha: SHA.into(), failed: if passed { vec![] } else { vec!["t::x".into()] }, passed: if passed { vec![crate::flaky::short_hash("t::x")] } else { vec![] }, ..Default::default() };
        let t = now();
        l.add_pending("o/r", "test", 1, b(true), t - 100);
        l.settle_run("o/r", 1, &info, 20);
        l.add_pending("o/r", "test", 2, b(false), t - 50);
        l.settle_run("o/r", 2, &info, 20);
    });
}

#[test]
fn event_delivery_retries_a_transition_after_a_blocked_queue() {
    use crate::flaky::events;
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("blocked-queue", &fake);
    pool.cfg.tests.notify_url = format!("{}/hook", fake.url);
    let queue = dir.join(events::QUEUE_FILE);
    std::fs::create_dir(&queue).unwrap();
    change_state(&mut pool);
    pool.record_changes();
    let check = events::notify_check(&pool.cfg.tests, &pool.cfg.state_dir, now()).unwrap();
    assert_eq!(check.0, "FAIL", "{check:?}");
    assert!(check.1.contains(events::QUEUE_FILE), "{check:?}");
    assert!(pool.ledger.read(|l| !l.transitions(&pool.cfg.tests, now()).is_empty()));
    std::fs::remove_dir(queue).unwrap();
    pool.record_changes();
    pool.record_changes();
    events::pump(&pool.cfg.tests, &pool.cfg.state_dir, now()).unwrap();
    assert_eq!(fake.count("POST", "/hook"), 1);
    assert_eq!(events::read(&pool.cfg.state_dir).unwrap().0.len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn event_delivery_backs_off_after_success_then_failure_in_one_pass() {
    use crate::flaky::events;
    let replies = std::sync::atomic::AtomicUsize::new(0);
    let hook = listen(move |_, _, _| (if replies.fetch_add(1, Ordering::Relaxed) == 1 { 500 } else { 200 }, "{}".into()));
    let (mut pool, dir) = pool_for("mixed-notify", &hook);
    pool.cfg.tests.notify_url = format!("{}/hook", hook.url);
    let (cfg, sd) = (&pool.cfg.tests, &pool.cfg.state_dir);
    let e = events::Event { at: 100, kind: "state".into(), repo: "o/r".into(), ..Default::default() };
    events::record(cfg, sd, &[e.clone(), e], 100).unwrap();
    events::pump(cfg, sd, 100).unwrap();
    assert_eq!(hook.count("POST", "/hook"), 2);
    let check = events::notify_check(cfg, sd, 100).unwrap();
    assert_eq!(check.0, "FAIL", "{check:?}");
    events::pump(cfg, sd, 159).unwrap();
    assert_eq!(hook.count("POST", "/hook"), 2);
    events::pump(cfg, sd, 160).unwrap();
    assert_eq!(hook.count("POST", "/hook"), 3);
    assert_eq!(events::notify_check(cfg, sd, 160).unwrap().0, "PASS");
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(windows)]
#[test]
fn a_state_change_is_posted_to_the_notify_address_off_the_round_and_a_failure_stays_failed_until_a_send_works() {
    let hook = listen(|_, _, _| (500, "{}".into()));
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("notify", &fake);
    pool.cfg.tests.notify_url = format!("{}/hook", hook.url);
    change_state(&mut pool);
    pool.rerun_due();
    assert_eq!(hook.count("POST", "/hook"), 1, "one short request a pass and the first failure ends it");
    let sd = pool.cfg.state_dir.clone();
    let c = crate::flaky::events::notify_check(&pool.cfg.tests, &sd, now()).unwrap();
    assert_eq!(c.0, "FAIL", "{c:?}");
    // the address works again: the queued change goes out and the check passes
    let ok = listen(|_, _, _| (200, "{}".into()));
    pool.cfg.tests.notify_url = format!("{}/hook", ok.url);
    crate::flaky::events::pump(&pool.cfg.tests, &sd, now() + 120).unwrap();
    assert_eq!(ok.count("POST", "/hook"), 1);
    assert_eq!(crate::flaky::events::notify_check(&pool.cfg.tests, &sd, now() + 120).unwrap().0, "PASS");
    assert!(ok.bodies("POST", "/hook")[0].contains("ci-pool:"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_queue_past_its_bound_drops_the_oldest_and_counts_them() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("overflow", &fake);
    pool.cfg.tests.notify_url = "http://127.0.0.1:1/hook".into();
    let e = crate::flaky::events::Event { at: 1, kind: "state".into(), repo: "o/r".into(), ..Default::default() };
    let many: Vec<_> = (0..crate::flaky::events::QUEUE_MAX + 5).map(|_| e.clone()).collect();
    for batch in many.chunks(crate::flaky::events::MAX_PER_PASS) {
        crate::flaky::events::record(&pool.cfg.tests, &pool.cfg.state_dir, batch, 1).unwrap();
    }
    let c = crate::flaky::events::notify_check(&pool.cfg.tests, &pool.cfg.state_dir, now()).unwrap();
    assert_eq!(c.0, "WARN");
    assert!(c.1.contains("5 dropped"), "{c:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_repository_that_is_off_gets_its_check_from_the_runs_conclusion_and_no_notification() {
    let hook = listen(|_, _, _| (200, "{}".into()));
    let fake = listen(github(|id| run_json(id, 2, false)));
    let (mut pool, dir) = pool_for("off", &fake);
    pool.cfg.tests.off = vec!["o/r".into()];
    pool.cfg.tests.notify_url = format!("{}/hook", hook.url);
    change_state(&mut pool);
    add_run(&mut pool, 77);
    pool.rerun_due();
    let b = fake.bodies("POST", "/repos/o/r/check-runs");
    assert!(b.len() == 1 && b[0].contains("failure") && b[0].contains("no test results"), "{b:?}");
    assert_eq!(hook.count("POST", "/hook"), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_job_of_a_run_with_no_note_is_told_so_and_a_long_note_goes_in_one_write() {
    let fake = listen(github(|id| run_json(id, 2, false)));
    let (mut pool, dir) = pool_for("nonote", &fake);
    let w = Capture(Arc::new(Mutex::new(Vec::new())));
    pool.jobs.insert(1, job_named("r1", w.clone()));
    let started = |run_id: u64| Event::Job { runner: "r1".into(), repo: "o/r".into(), run_id, result: String::new(), size: String::new(), event: "push".into() };
    pool.on_event(started(9));
    assert_eq!(String::from_utf8(w.0.lock().unwrap().clone()).unwrap(), crate::sched::NO_NOTE);
    w.0.lock().unwrap().clear();
    pool.reruns.tests.notes.insert(("o/r".into(), 77), (now(), "y".repeat(900), 1));
    pool.on_event(started(77));
    let got = w.0.lock().unwrap().clone();
    assert!(got.len() > 256 && got.len() <= crate::sched::SUPERVISOR_READ, "{}", got.len());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_note_that_cannot_be_written_to_the_slot_is_counted_for_doctor() {
    let fake = listen(github(|id| run_json(id, 2, false)));
    let (mut pool, dir) = pool_for("notefail", &fake);
    let mut job = job_named("r1", Capture(Arc::new(Mutex::new(Vec::new()))));
    job.stdin = None;
    pool.jobs.insert(1, job);
    pool.reruns.tests.notes.insert(("o/r".into(), 77), (now(), "new: a::t".into(), 1));
    pool.on_event(Event::Job { runner: "r1".into(), repo: "o/r".into(), run_id: 77, result: String::new(), size: String::new(), event: "push".into() });
    let faults = pool.ledger.read(|l| l.faults(now(), 60));
    assert_eq!(faults.iter().map(|f| f.1.as_str()).collect::<Vec<_>>(), vec!["note"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_slot_that_could_not_read_its_settings_says_so_in_the_line_and_the_ledger_keeps_it_for_doctor() {
    let d = std::env::temp_dir().join(format!("cipool-slotcfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join(".git")).unwrap();
    crate::util::write_atomic(d.join(".git/HEAD"), SHA.as_bytes()).unwrap();
    let globs = crate::flaky::result_paths_of(&d.join("missing.toml").to_string_lossy());
    assert!(globs.problem.contains("result_paths not read"), "{}", globs.problem);
    let line = crate::flaky::batch_line(&d, &[], std::time::SystemTime::UNIX_EPOCH, &globs).expect("a line with nothing but the problem");
    let mut l = crate::flaky::Ledger::default();
    crate::flaky::hand_over(&mut l, "o/r", "test", 0, false, &line, now(), crate::flaky::Kind::Branch, 1 << 20).unwrap();
    assert_eq!(l.faults(now(), 60).iter().map(|f| f.1.as_str()).collect::<Vec<_>>(), vec!["slot-config"]);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn runs_past_the_cap_of_remembered_results_are_counted_for_doctor() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("hadcap", &fake);
    for i in 0..crate::flaky::HAD_MAX as u64 {
        pool.reruns.tests.had.insert(("o/x".into(), i));
    }
    pool.remember_results("o/r", 5);
    assert!(!pool.reruns.tests.had.contains(&("o/r".to_string(), 5)));
    assert_eq!(pool.ledger.read(|l| l.faults(now(), 60)).iter().map(|f| f.1.clone()).collect::<Vec<_>>(), vec!["had-cap".to_string()]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_runs_with_results_and_the_check_runs_written_survive_a_restart() {
    let fake = listen(github(|id| run_json(id, 2, false)));
    let (mut pool, dir) = pool_for("restart", &fake);
    add_run(&mut pool, 77);
    pool.rerun_due();
    assert!(pool.reruns.tests.checks.contains_key(&("o/r".to_string(), 77)));
    pool.reruns.tests.had.insert(("o/r".into(), 78));
    pool.reruns.tests.save(&pool.cfg.state_dir).unwrap();
    let path = dir.join("ci-pool.toml").to_string_lossy().into_owned();
    let again = Pool::new(load_cfg(&path).unwrap(), path, Arc::new(Gh::with_base("t".into(), &fake.url)));
    assert!(again.reruns.tests.had.contains(&("o/r".to_string(), 78)));
    assert_eq!(again.reruns.tests.checks.get(&("o/r".to_string(), 77)).map(|c| c.0), Some(9), "a restart updates the check run, it does not make another");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_run_remembered_across_a_restart_without_its_jobs_is_not_called_green() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("nojobs", &fake);
    pool.reruns.list.push(Rerun::new("o/r".into(), 90, outcome::Next::Back(outcome::Why::Failed), 0));
    pool.reruns.tests.had.insert(("o/r".into(), 90));
    pool.rerun_due();
    let b = fake.bodies("POST", "/repos/o/r/check-runs");
    assert!(b.len() == 1 && b[0].contains("failure") && !b[0].contains("\"success\""), "{b:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_fork_runs_failure_with_red_tests_never_in_had_gets_a_failing_check_without_test_names() {
    let fake = listen(github(|id| run_json(id, 1, true).replace(r#""head_repository":{"full_name":"o/r"}"#, r#""head_repository":{"full_name":"x/r"}"#)));
    let (mut pool, dir) = pool_for("forkcheck", &fake);
    pool.reruns.list.push(Rerun::new("o/r".into(), 91, outcome::Next::Back(outcome::Why::Failed), 0));
    pool.rerun_due();
    let b = fake.bodies("POST", "/repos/o/r/check-runs");
    assert!(b.len() == 1 && b[0].contains("failure") && !b[0].contains("new::t"), "{b:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn end_of(code: i32) -> End {
    End { exit: code, busy: true, ws_mb: 0, peak_mb: 0, oom: 0, high: 0, secs: 30, busy_secs: 30, freed_mb: 0, cpu_ms: 0, ended: "exit".into() }
}

/// The line a slot prints for a job's results: `red` names failed, `passed` and `skipped` hashes.
fn results_line(red: &[&str], passed: usize, skipped: usize) -> String {
    let h = |s: &str| crate::flaky::short_hash(s);
    let batch = crate::flaky::Batch {
        sha: SHA.into(),
        counts: Some(crate::flaky::Counts { passed, failed: red.len(), skipped }),
        failed: red.iter().map(|s| s.to_string()).collect(),
        failed_hashes: red.iter().map(|s| h(s)).collect(),
        passed: (0..passed).map(|i| h(&format!("p::{i}"))).collect(),
        skipped: (0..skipped).map(|i| h(&format!("s::{i}"))).collect(),
        ..Default::default()
    };
    serde_json::to_string(&batch).unwrap()
}

/// `results_line` with the green tests named (their names hashed as the slot does).
fn results_line_named(red: &[&str], green: &[&str]) -> String {
    let h = |s: &str| crate::flaky::short_hash(s);
    let batch = crate::flaky::Batch { sha: SHA.into(), failed: red.iter().map(|s| s.to_string()).collect(), failed_hashes: red.iter().map(|s| h(s)).collect(), passed: green.iter().map(|s| h(s)).collect(), ..Default::default() };
    serde_json::to_string(&batch).unwrap()
}

/// A job of run `run` starts on runner `name`, its slot ends with `line` as its results, and GitHub
/// reports `result`: the three things the supervisor hears of a job, through `on_event`. A second
/// job stays in the pool so that its ending does not start the distro's cleanup.
fn a_job_ends(pool: &mut Pool, id: u64, name: &str, run: u64, outside: bool, line: Option<String>, result: &str) {
    a_job_named_ends(pool, id, name, "k", run, outside, line, result);
}

/// `a_job_ends` for a job whose display name on GitHub (the key the pool knows it by) is `key`.
#[allow(clippy::too_many_arguments)]
fn a_job_named_ends(pool: &mut Pool, id: u64, name: &str, key: &str, run: u64, outside: bool, line: Option<String>, result: &str) {
    let mut job = job_named(name, Capture(Arc::new(Mutex::new(Vec::new()))));
    job.outside = outside;
    job.key = key.into();
    pool.jobs.insert(id, job);
    pool.jobs.entry(999).or_insert_with(|| job_named("keeper", Capture(Arc::new(Mutex::new(Vec::new())))));
    let ev = |result: &str| Event::Job { runner: name.into(), repo: "o/r".into(), run_id: run, result: result.into(), size: String::new(), event: "pull_request".into() };
    pool.on_event(ev(""));
    pool.on_event(Event::Exit { id, code: 0, end: Some(end_of(if result == "failed" { 1 } else { 0 })), tail: Vec::new(), tests: line, refusal: None, failed: None });
    pool.on_event(ev(result));
}

fn green_api(fork: bool, red_at: u64) -> (Fake, Arc<std::sync::atomic::AtomicU64>) {
    use std::sync::atomic::{AtomicU64, Ordering};
    let n = Arc::new(AtomicU64::new(1));
    let current = n.clone();
    let ok = github(|id| run_json(id, 1, true));
    let fake = listen(move |m, p, b| {
        let attempt = current.load(Ordering::SeqCst);
        let conclusion = if attempt == red_at { "failure" } else { "success" };
        if let Some(path) = p.strip_prefix("/repos/o/r/actions/runs/").filter(|_| m == "GET") {
            if let Ok(id) = path.parse::<u64>() {
                let mut run: serde_json::Value = serde_json::from_str(&run_json(id, attempt, true)).unwrap();
                run["conclusion"] = conclusion.into();
                if fork { run["head_repository"]["full_name"] = "other/r".into(); }
                return (200, run.to_string());
            }
            if path.ends_with(&format!("/attempts/{attempt}/jobs?per_page=100")) {
                return (200, serde_json::json!({"jobs":[
                    {"id":77,"name":"test","runner_name":"two","conclusion":"success"},
                    {"id":800+attempt,"name":"k","runner_name":"one","conclusion":conclusion}
                ]}).to_string());
            }
        }
        ok(m, p, b)
    });
    (fake, n)
}

fn green_round(pool: &mut Pool, run: u64, name: &str, test: &str, file: &str) {
    let b = crate::flaky::Batch { sha: "f".repeat(40), job: "forged".into(), passed: vec![crate::flaky::short_hash(test)], green: vec![(test.into(), file.into())], ..Default::default() };
    a_job_named_ends(pool, 42, "one", name, run, false, Some(serde_json::to_string(&b).unwrap()), "succeeded");
    pool.reruns.try_at = 0;
    pool.rerun_due();
}

#[test]
fn green_reruns_are_off_by_default_and_never_run_forks_or_learning_jobs() {
    for scenario in ["default", "fork", "learning", "unchanged", "admin", "test optout"] {
        let (fake, _) = green_api(scenario == "fork", 0);
        let (mut pool, dir) = pool_for("green-off", &fake);
        if scenario != "default" { pool.cfg.tests.rerun_new = 1; }
        if scenario == "admin" { pool.cfg.tests.no_rerun_jobs = vec!["o/r::k".into()]; }
        if scenario == "test optout" { pool.cfg.tests.no_rerun_tests = vec!["*::new::t".into()]; }
        match scenario {
            "learning" => green_round(&mut pool, 77, "unseen", "new::t", "tests/test_a.py"),
            "unchanged" => green_round(&mut pool, 77, "k", "seed::t", "other.py"),
            _ => green_round(&mut pool, 77, "k", "new::t", "tests/test_a.py"),
        }
        assert_eq!(fake.count("POST", "/repos/o/r/actions/jobs/"), 0, "{scenario}");
        assert_eq!(pool.ledger.read(|l| l.spent_today("o/r", now())), 0);
        assert_eq!(fake.count("GET", "/repos/o/r/actions/runs/77/attempts/"), 0, "{scenario}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn green_new_and_changed_jobs_run_once_per_head_and_job_and_spend_the_shared_budget() {
    let (fake, _) = green_api(false, 0);
    let (mut pool, dir) = pool_for("green-on", &fake);
    pool.cfg.tests.rerun_new = 1;
    let line = results_line_named(&[], &["new::t"]);
    a_job_named_ends(&mut pool, 43, "two", "test", 77, false, Some(line), "succeeded");
    green_round(&mut pool, 77, "k", "seed::t", "tests/test_a.py");
    green_round(&mut pool, 78, "k", "seed::t", "tests/test_a.py");
    assert_eq!(fake.count("POST", "/repos/o/r/actions/jobs/801/rerun"), 1, "{:?}", fake.calls());
    assert_eq!(fake.count("POST", "/repos/o/r/actions/jobs/77/rerun"), 1);
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/"), 0);
    assert_eq!(pool.ledger.read(|l| l.spent_today("o/r", now())), 60);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn green_job_with_no_budget_says_so_in_the_first_comment() {
    let (fake, _) = green_api(false, 0);
    let (mut pool, dir) = pool_for("green-budget", &fake);
    pool.cfg.tests.rerun_new = 1;
    pool.cfg.tests.rerun_budget_mins = 1;
    pool.ledger.edit(|l| l.spend("o/r", 60, now()));
    green_round(&mut pool, 77, "k", "new::t", "");
    assert_eq!(fake.count("POST", "/repos/o/r/actions/jobs/"), 0);
    assert!(fake.bodies("POST", "/repos/o/r/issues/5/comments").iter().any(|b| b.contains("budget exhausted for k")));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn green_job_requires_a_fresh_attempt_and_names_a_failure_on_its_own_rerun() {
    let (fake, attempt) = green_api(false, 3);
    let (mut pool, dir) = pool_for("green-red", &fake);
    pool.cfg.tests.rerun_new = 2;
    for n in [1, 1, 2, 2] {
        attempt.store(n, Ordering::SeqCst);
        green_round(&mut pool, 77, "k", "new::t", "");
    }
    attempt.store(3, Ordering::SeqCst);
    a_job_ends(&mut pool, 45, "one", 77, false, Some(results_line_named(&["new::t"], &[])), "failed");
    pool.reruns.try_at = 0;
    pool.rerun_due();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/jobs/801/rerun"), 1);
    assert_eq!(fake.count("POST", "/repos/o/r/actions/jobs/802/rerun"), 1);
    assert_eq!(pool.ledger.read(|l| l.spent_today("o/r", now())), 60);
    assert!(fake.bodies("POST", "/repos/o/r/issues/5/comments").iter().any(|b| b.contains("k failed on a rerun of the same commit")), "{:?}", fake.calls());
    std::fs::remove_dir_all(dir).unwrap();
}

fn fork_github(conclusion: &str) -> impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static {
    let conclusion = conclusion.to_string();
    let ok = github(|id| run_json(id, 1, true).replace(r#""head_repository":{"full_name":"o/r"}"#, r#""head_repository":{"full_name":"x/r"}"#));
    move |m, p, b| {
        let (code, text) = ok(m, p, b);
        (code, text.replace(r#""conclusion":"failure""#, &format!(r#""conclusion":"{conclusion}""#)))
    }
}

#[test]
fn a_fork_runs_check_carries_the_count_line_the_pool_read_and_no_test_name() {
    let fake = listen(fork_github("failure"));
    let (mut pool, dir) = pool_for("forkcounts", &fake);
    let line = results_line(&["secret::name"], 3, 2);
    a_job_ends(&mut pool, 1, "r1", 91, true, Some(line), "failed");
    pool.rerun_due();
    let b = fake.bodies("POST", "/repos/o/r/check-runs");
    assert_eq!(b.len(), 1, "{:?}", fake.calls());
    assert!(b[0].contains("failure"), "the conclusion is the run's: {}", b[0]);
    assert!(b[0].contains("3 passed, 1 failed, 2 skipped"), "the pool's own count of the results the fork's job left: {}", b[0]);
    assert!(!b[0].contains("secret::name") && !b[0].contains("p::0"), "no test name reaches the check: {}", b[0]);
    let _ = std::fs::remove_dir_all(&dir);

    // A green fork run: the same line, a neutral conclusion (a fork's own files are never a reason to say success).
    let fake = listen(fork_github("success"));
    let (mut pool, dir) = pool_for("forkgreen", &fake);
    a_job_ends(&mut pool, 1, "r1", 92, true, Some(results_line(&[], 7, 0)), "succeeded");
    pool.rerun_due();
    let b = fake.bodies("POST", "/repos/o/r/check-runs");
    assert!(b.len() == 1 && b[0].contains("neutral") && b[0].contains("7 passed, 0 failed, 0 skipped"), "{b:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_count_of_a_fork_runs_results_waits_for_the_run_across_a_round_and_a_restart() {
    let fake = listen(fork_github("failure"));
    let (mut pool, dir) = pool_for("forkwait", &fake);
    let mut job = job_named("r1", Capture(Arc::new(Mutex::new(Vec::new()))));
    job.outside = true;
    pool.jobs.insert(1, job);
    pool.jobs.insert(999, job_named("keeper", Capture(Arc::new(Mutex::new(Vec::new())))));
    let ev = |result: &str| Event::Job { runner: "r1".into(), repo: "o/r".into(), run_id: 93, result: result.into(), size: String::new(), event: "pull_request".into() };
    pool.on_event(ev(""));
    pool.on_event(Event::Exit { id: 1, code: 1, end: Some(end_of(1)), tail: Vec::new(), tests: Some(results_line(&["t::a"], 4, 0)), refusal: None, failed: None });
    // A round of the supervisor falls between the slot's end and GitHub's word about the job (the
    // clock of a test process is young: what ended now must not read as long ago).
    for e in pool.reruns.ends.values_mut() {
        e.0 += 100_000;
    }
    pool.reruns.try_at = 0;
    pool.rerun_due();
    pool.reruns.tests.save(&pool.cfg.state_dir).unwrap();
    let path = dir.join("ci-pool.toml").to_string_lossy().into_owned();
    let mut again = Pool::new(load_cfg(&path).unwrap(), path, Arc::new(Gh::with_base("t".into(), &fake.url)));
    again.reruns.try_at = 0;
    again.jobs.insert(999, job_named("keeper", Capture(Arc::new(Mutex::new(Vec::new())))));
    again.on_event(Event::Job { runner: "r1".into(), repo: "o/r".into(), run_id: 93, result: "failed".into(), size: String::new(), event: "pull_request".into() });
    again.reruns.ends.insert("r1".into(), (mono(), Some(outcome::Slot::default())));
    again.settle("r1", false);
    again.rerun_due();
    let b = fake.bodies("POST", "/repos/o/r/check-runs");
    assert!(b.len() == 1 && b[0].contains("4 passed, 1 failed, 0 skipped"), "{b:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_results_a_job_left_wait_for_its_run_across_a_round_between_the_slots_end_and_githubs_word() {
    let fake = listen(github(|id| run_json(id, 2, false)));
    let (mut pool, dir) = pool_for("hadwait", &fake);
    let mut job = job_named("r1", Capture(Arc::new(Mutex::new(Vec::new()))));
    job.outside = false;
    pool.jobs.insert(1, job);
    pool.jobs.insert(999, job_named("keeper", Capture(Arc::new(Mutex::new(Vec::new())))));
    let ev = |result: &str| Event::Job { runner: "r1".into(), repo: "o/r".into(), run_id: 94, result: result.into(), size: String::new(), event: "push".into() };
    pool.on_event(ev(""));
    pool.on_event(Event::Exit { id: 1, code: 1, end: Some(end_of(1)), tail: Vec::new(), tests: Some(results_line(&["old::failure"], 3, 0)), refusal: None, failed: None });
    for e in pool.reruns.ends.values_mut() {
        e.0 += 100_000;
    }
    pool.reruns.try_at = 0;
    pool.rerun_due();
    assert!(pool.reruns.tests.had.contains(&("o/r".to_string(), 94)), "a round before GitHub's word does not forget that the run has results");
    pool.on_event(ev("failed"));
    pool.reruns.try_at = 0;
    pool.rerun_due();
    let b = fake.bodies("POST", "/repos/o/r/check-runs");
    assert!(b.len() == 1 && b[0].contains("old::failure"), "the check names the red test: {b:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Tracked branch `main` ran 2000 distinct tests (4 jobs of 500) for a repository whose table may hold 1000:
/// it is full, and what it could not hold is unknown.
fn full_history(pool: &mut Pool) {
    let info = crate::flaky::RunInfo { branch: "main".into(), head_sha: "b".repeat(40), tracked: true, workflow: "ci.yml".into(), seen_cap: 1000, ..Default::default() };
    pool.ledger.edit(|l| {
        for run in 0..4u64 {
            let passed: Vec<String> = (0..500).map(|i| crate::flaky::short_hash(&format!("held::{run}::{i}"))).collect();
            l.add_pending("o/r", &format!("job{run}"), run + 1, crate::flaky::Batch { sha: "b".repeat(40), passed, ..Default::default() }, 10);
            l.settle_run("o/r", run + 1, &info, 20);
        }
    });
}

#[test]
fn a_red_test_the_full_history_could_not_hold_is_unknown_and_its_run_is_not_called_new_while_a_truly_new_one_is() {
    let fake = listen(github(|id| run_json(id, 1, true)));
    let (mut pool, dir) = pool_for("historyfull", &fake);
    full_history(&mut pool);
    assert_eq!(pool.ledger.read(|l| l.seen_full().len()), 1, "1000 entries of 2000 fit: the history says it is full");
    let sha = SHA.to_string();
    // A name the history never saw: new when it is below the hash the table holds up to, unknown above it.
    let kinds = |l: &crate::flaky::Ledger| -> (Option<String>, Option<String>) {
        let (mut new, mut unknown) = (None, None);
        for i in 0..100_000 {
            let n = format!("probe::t{i}");
            if l.new_among("o/r", "ci.yml", "", &sha, std::slice::from_ref(&n)).is_empty() {
                unknown.get_or_insert(n);
            } else {
                new.get_or_insert(n);
            }
            if new.is_some() && unknown.is_some() {
                break;
            }
        }
        (new, unknown)
    };
    let (new, unknown) = pool.ledger.read(kinds);
    let (new, unknown) = (new.expect("a name below the cut"), unknown.expect("a name above the cut"));
    for (id, name) in [(201u64, &new), (202, &unknown)] {
        pool.reruns.list.push(Rerun::new("o/r".into(), id, outcome::Next::Back(outcome::Why::Failed), 0));
        pool.reruns.tests.red.insert(("o/r".into(), id), vec![Some(JobResult { key: "test".into(), red: vec![name.clone()], complete: true, outside: false, secs: 60, files: vec![String::new()], ..Default::default() })]);
        pool.reruns.tests.failed_on.insert(("o/r".into(), id), vec![Some("runner".into())]);
        pool.reruns.tests.had.insert(("o/r".into(), id));
    }
    pool.reruns.tests.default_branch.insert("o/r".into(), "main".into());
    pool.rerun_due();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/201/rerun-failed-jobs"), 1, "a test no tracked branch ever ran is new: its run is run again: {:?}", fake.calls());
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/202/rerun-failed-jobs"), 0, "a test the table could not hold is not called new: its run is not run again for newness");
    let _ = std::fs::remove_dir_all(&dir);
}

/// GitHub as `github` answers, but a run says it is on attempt `n` (read at each question).
fn github_on_attempt(n: Arc<std::sync::atomic::AtomicU64>) -> impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static {
    let ok = github(|id| run_json(id, 1, false));
    move |m, p, b| {
        let (code, text) = ok(m, p, b);
        (code, text.replace(r#""run_attempt":1"#, &format!(r#""run_attempt":{}"#, n.load(std::sync::atomic::Ordering::SeqCst))))
    }
}

#[test]
fn a_run_failing_on_a_new_test_is_run_again_as_many_times_as_rerun_attempts_says_and_then_only_said() {
    for (attempts, runs_again) in [(1u64, 1usize), (3, 3), (crate::config::MAX_RERUN_ATTEMPTS, 20)] {
        let n = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let fake = listen(github_on_attempt(n.clone()));
        let (mut pool, dir) = pool_for("attempts", &fake);
        pool.cfg.tests.rerun_attempts = attempts;
        let mut posts = Vec::new();
        let last = 5.max(attempts + 1);
        for attempt in 1..=last {
            n.store(attempt, std::sync::atomic::Ordering::SeqCst);
            add_run(&mut pool, 301);
            pool.reruns.try_at = 0;
            pool.rerun_due();
            posts.push(fake.count("POST", "/repos/o/r/actions/runs/301/rerun-failed-jobs"));
        }
        let want: Vec<usize> = (1..=last as usize).map(|a| a.min(runs_again)).collect();
        assert_eq!(posts, want, "rerun_attempts = {attempts}: the failed run is asked to run again that many times, one for each failed attempt, and no more");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A call-out recorded for the pull request head `SHA` of `o/r`: `new::c` is new, and passed and failed on one commit.
fn a_call_out(pool: &mut Pool) {
    let info = crate::flaky::RunInfo { branch: "feature".into(), head_sha: SHA.into(), pr: 5, workflow: "ci.yml".into(), ..Default::default() };
    pool.ledger.edit(|l| {
        let h = crate::flaky::short_hash("new::c");
        l.add_pending("o/r", "test", 1, crate::flaky::Batch { sha: SHA.into(), failed: vec!["new::c".into()], failed_hashes: vec![h.clone()], passed: vec![h], ..Default::default() }, 10);
        l.settle_run("o/r", 1, &info, 20);
        assert_eq!(l.callouts_for("o/r", SHA), vec!["new::c".to_string()]);
    });
}

#[test]
fn a_repository_that_is_off_gets_no_call_out_in_the_comment_on_its_pull_request_and_one_that_is_not_gets_it() {
    for off in [false, true] {
        let fake = listen(github(|id| run_json(id, 1, true)));
        let (mut pool, dir) = pool_for("calloutoff", &fake);
        if off {
            pool.cfg.tests.off = vec!["O/R".into()];
        }
        a_call_out(&mut pool);
        add_run(&mut pool, 77);
        pool.rerun_due();
        let comments: Vec<String> = fake.bodies("POST", "/repos/o/r/issues/5/comments").into_iter().chain(fake.bodies("PATCH", "/repos/o/r/issues/comments/")).collect();
        if off {
            assert!(!comments.iter().any(|c| c.contains("new::c")), "an off repository's comment carries no call-out: {comments:?}");
        } else {
            assert!(comments.iter().any(|c| c.contains("new::c")), "the call-out is in the comment: {:?}", fake.calls());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_repository_in_prevent_off_has_its_pull_request_results_settled_without_a_call_out_and_the_others_with_one() {
    for off in [false, true] {
        let fake = listen(github(|id| run_json(id, 1, true)));
        let (mut pool, dir) = pool_for("preventoff", &fake);
        if off {
            pool.cfg.tests.prevent_off = vec!["O/R".into()];
        }
        let h = crate::flaky::short_hash("new::c");
        let batch = crate::flaky::Batch { sha: SHA.into(), failed: vec!["new::c".into()], failed_hashes: vec![h.clone()], passed: vec![h], ..Default::default() };
        a_job_ends(&mut pool, 1, "r1", 77, false, Some(serde_json::to_string(&batch).unwrap()), "succeeded");
        for e in pool.reruns.ends.values_mut() {
            e.0 += 100_000;
        }
        pool.reruns.tests.default_branch.insert("o/r".into(), "main".into());
        pool.reruns.try_at = 0;
        pool.rerun_due();
        let said = pool.ledger.read(|l| l.callouts_for("o/r", SHA));
        let comments: Vec<String> = fake.bodies("POST", "/repos/o/r/issues/5/comments").into_iter().chain(fake.bodies("PATCH", "/repos/o/r/issues/comments/")).collect();
        assert_eq!(said, if off { Vec::<String>::new() } else { vec!["new::c".to_string()] }, "prevent_off = {off}: what the round recorded for the pull request");
        assert_eq!(comments.iter().any(|c| c.contains("new::c")), !off, "prevent_off = {off}: {comments:?} {:?}", fake.calls());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn a_job_or_test_the_repository_names_in_its_own_file_is_not_run_again_for_whichever_way_it_writes_the_name() {
    // (opted-out jobs, opted-out tests, run again?): the file's two lists, exact or with a *.
    let cases: [(&[&str], &[&str], bool); 6] = [(&[], &[], true), (&["e2e"], &[], false), (&["e2*"], &[], false), (&[], &["db::slow"], false), (&[], &["db::*"], false), (&["other"], &["api::*"], true)];
    for (i, (jobs, tests, again)) in cases.into_iter().enumerate() {
        let fake = listen(github(|id| run_json(id, 1, false)));
        let (mut pool, dir) = pool_for("optout", &fake);
        let batch = crate::flaky::Batch {
            sha: SHA.into(),
            failed: vec!["db::slow".into()],
            failed_hashes: vec![crate::flaky::short_hash("db::slow")],
            job: "e2e".into(),
            optout_jobs: jobs.iter().map(|s| s.to_string()).collect(),
            optout_tests: tests.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let run = 400 + i as u64;
        a_job_ends(&mut pool, 1, "r1", run, false, Some(serde_json::to_string(&batch).unwrap()), "failed");
        for e in pool.reruns.ends.values_mut() {
            e.0 += 100_000;
        }
        pool.reruns.tests.default_branch.insert("o/r".into(), "main".into());
        pool.reruns.try_at = 0;
        pool.rerun_due();
        assert_eq!(fake.count("POST", &format!("/repos/o/r/actions/runs/{run}/rerun-failed-jobs")), usize::from(again), "jobs {jobs:?} tests {tests:?}: {:?}", fake.calls());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_failed_run_whose_only_red_test_is_quarantined_counts_as_let_through_by_quarantine_though_it_is_not_run_again() {
    for rerun_quarantined in [false, true] {
        let fake = listen(github(|id| run_json(id, 1, true)));
        let (mut pool, dir) = pool_for("qthrough", &fake);
        pool.cfg.tests.rerun_quarantined = rerun_quarantined;
        let mut store = crate::quarantine::Store::default();
        store.add(crate::quarantine::Entry { repo: "o/r".into(), test: "new::t".into(), reason: "network".into(), by: "me".into(), ..Default::default() }).unwrap();
        store.save(&pool.cfg.state_dir).unwrap();
        add_run(&mut pool, 77);
        pool.rerun_due();
        assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), usize::from(rerun_quarantined), "{:?}", fake.calls());
        let (events, _) = crate::flaky::events::read(&pool.cfg.state_dir).unwrap();
        let day = crate::flaky::events::trend(&events, 0, now());
        assert_eq!(day.iter().map(|d| d.runs_excused_by_quarantine).sum::<u32>(), 1, "one run let through by quarantine, rerun or not (rerun_quarantined = {rerun_quarantined}): {events:?}");
        assert_eq!(day.iter().map(|d| d.failures_blocked_by_quarantine).sum::<u32>(), 1, "its one red test was quarantined: {events:?}");
        assert_eq!(day.iter().map(|d| d.pull_requests_unblocked).sum::<u32>(), 1);
        let b = fake.bodies("POST", "/repos/o/r/check-runs");
        assert!(b.len() == 1 && b[0].contains("success") || rerun_quarantined, "the check of a run with only quarantined tests red is green: {b:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn the_prompt_for_fixing_a_test_carries_the_last_failure_message_the_run_left_and_a_link_to_the_run() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("failtext", &fake);
    let said = "AssertionError: expected 1, got 2\n  at db::slow line 40";
    let batch = crate::flaky::Batch { sha: SHA.into(), failed: vec!["db::slow".into()], failed_hashes: vec![crate::flaky::short_hash("db::slow")], failed_msgs: vec![said.into()], job: "e2e".into(), ..Default::default() };
    a_job_ends(&mut pool, 1, "r1", 500, false, Some(serde_json::to_string(&batch).unwrap()), "failed");
    for e in pool.reruns.ends.values_mut() {
        e.0 += 100_000;
    }
    pool.reruns.tests.default_branch.insert("o/r".into(), "main".into());
    pool.reruns.try_at = 0;
    pool.rerun_due();
    pool.ledger.flush(true);
    let v = crate::testscmd::show(&pool.cfg, None, "db::slow", now()).unwrap();
    let prompt = crate::testscmd::render_prompt(&v);
    assert!(prompt.contains("AssertionError: expected 1, got 2") && prompt.contains("at db::slow line 40"), "the prompt carries the failure text: {prompt}");
    assert!(prompt.contains("https://github.com/o/r/actions/runs/500"), "and the link to the run: {prompt}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn each_leg_of_a_matrix_keeps_a_history_of_its_own_under_the_name_the_repository_pins_and_a_renamed_job_keeps_it() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("matrixjob", &fake);
    let line = |test: &str| {
        let b = crate::flaky::Batch { sha: SHA.into(), failed: vec![test.into()], failed_hashes: vec![crate::flaky::short_hash(test)], job: "unit-{matrix}".into(), ..Default::default() };
        serde_json::to_string(&b).unwrap()
    };
    // Two legs of one job, then the same legs after the job was renamed in the workflow.
    for (i, (key, test)) in [("test (linux)", "t::one"), ("test (windows)", "t::one"), ("build and test (linux)", "t::two")].into_iter().enumerate() {
        a_job_named_ends(&mut pool, 1 + i as u64, &format!("r{i}"), key, 600 + i as u64, false, Some(line(test)), "failed");
    }
    assert!(pool.reruns.tests.red.values().flatten().all(Option::is_none), "names stay sealed until settlement");
    for e in pool.reruns.ends.values_mut() {
        e.0 += 100_000;
    }
    pool.reruns.tests.default_branch.insert("o/r".into(), "main".into());
    for i in 0..4 {
        super::testrun::settle_pending(&pool.gh, &pool.cfg.tests, &pool.ledger, &mut pool.reruns.tests, "o/r", 600 + i, &serde_json::from_str(&run_json(600 + i, 1, false)).unwrap());
    }
    let keys: std::collections::BTreeSet<String> = pool.reruns.tests.red.values().flatten().flatten().map(|j| j.key.clone()).collect();
    assert_eq!(keys.into_iter().collect::<Vec<_>>(), ["unit-linux", "unit-windows"], "the jobs the pool judges are known by the pinned names, not by their display names");
    pool.reruns.try_at = 0;
    pool.rerun_due();
    pool.ledger.flush(true);
    let ledger = crate::flaky::Ledger::load_checked(&pool.cfg.state_dir).unwrap();
    let jobs: Vec<Vec<String>> = crate::flaky::history(&ledger).into_iter().map(|h| h.jobs).collect();
    assert_eq!(jobs, vec![vec!["unit-linux".to_string(), "unit-windows".to_string()], vec!["unit-linux".to_string()]], "{jobs:?}: two legs are two histories, and the rename did not start a third");
    let _ = std::fs::remove_dir_all(&dir);
}

/// GitHub for a run `o/r` 700 of attempt `attempt` (a push to `main`, or a pull request 5 when `pr`): it
/// failed until attempt `passes_on`, which passed; the one comment of the pull request is kept between calls.
fn github_that_passes_on(passes_on: u64, attempt: Arc<std::sync::atomic::AtomicU64>, pr: bool, comment: Arc<Mutex<String>>) -> impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static {
    let ok: Box<dyn Fn(&str, &str, &str) -> (u16, String) + Send> = if pr { Box::new(github(|id| run_json(id, 1, true))) } else { Box::new(github(|id| run_json(id, 1, false))) };
    move |m, p, b| {
        if p.starts_with("/repos/o/r/issues/5/comments") && m == "GET" {
            let c = comment.lock().unwrap().clone();
            return (200, if c.is_empty() { "[]".into() } else { serde_json::json!([{"id": 3, "body": c}]).to_string() });
        }
        if (m == "POST" && p == "/repos/o/r/issues/5/comments") || (m == "PATCH" && p == "/repos/o/r/issues/comments/3") {
            *comment.lock().unwrap() = serde_json::from_str::<serde_json::Value>(b).unwrap()["body"].as_str().unwrap_or("").to_string();
            return (200, r#"{"id":3}"#.into());
        }
        let n = attempt.load(std::sync::atomic::Ordering::SeqCst);
        if p.ends_with("/logs") { return (200, assertion_log(if n == 1 { 2 } else { 1 })); }
        let (code, text) = ok(m, p, b);
        let text = text.replace(r#""run_attempt":1"#, &format!(r#""run_attempt":{n}"#));
        (code, if n >= passes_on { text.replace(r#""conclusion":"failure""#, r#""conclusion":"success""#) } else { text })
    }
}

#[test]
fn a_run_that_passes_on_a_later_attempt_names_the_tests_a_job_of_that_attempt_reported_green_and_the_attempt_and_no_other() {
    // One attempt: the red tests and the green ones its job reported (None: it failed with no results), and what GitHub says.
    type Attempt = (Option<(&'static [&'static str], &'static [&'static str])>, &'static str);
    // (pull request, the attempts, the attempt GitHub says passed (99: none), what must be said, what must not be, reruns asked)
    let scenarios: [(bool, Vec<Attempt>, u64, Vec<&str>, Vec<&str>, usize); 4] = [
        // Two new tests red; one is reported green on attempt 2 and the other on attempt 3.
        (true, vec![(Some((&["new::t", "new::u"], &[])), "failed"), (Some((&["new::u"], &["new::t"])), "failed"), (Some((&[], &["new::t", "new::u"])), "succeeded")], 3, vec!["new::t (attempt 2)", "new::u (attempt 3)"], vec![], 2),
        // A push to the default branch: both reported green on attempt 2 (a test red there is no longer new for the second attempt).
        (false, vec![(Some((&["new::t", "new::u"], &[])), "failed"), (Some((&[], &["new::t", "new::u"])), "succeeded")], 2, vec!["new::t (attempt 2)", "new::u (attempt 2)"], vec![], 1),
        // Attempt 2 fails with no results at all: nothing is claimed to have passed.
        (true, vec![(Some((&["new::t", "new::u"], &[])), "failed"), (None, "failed")], 99, vec![], vec!["assed after a retry", "new::t (attempt", "new::u (attempt"], 1),
        // Attempt 2 passes and reports one of them green and says nothing of the other: only the green one is named.
        (true, vec![(Some((&["new::t", "new::u"], &[])), "failed"), (Some((&[], &["new::t"])), "succeeded")], 2, vec!["new::t (attempt 2)"], vec!["new::u (attempt"], 1),
    ];
    for (pr, attempts, passes_on, said, not_said, reruns) in scenarios {
        let attempt = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let comment = Arc::new(Mutex::new(String::new()));
        let fake = listen(github_that_passes_on(passes_on, attempt.clone(), pr, comment.clone()));
        let (mut pool, dir) = pool_for("retrylist", &fake);
        pool.cfg.tests.rerun_attempts = 3;
        for (i, (results, result)) in attempts.iter().enumerate() {
            attempt.store(i as u64 + 1, std::sync::atomic::Ordering::SeqCst);
            let line = results.map(|(red, green)| results_line_named(red, green));
            a_job_ends(&mut pool, 10 + i as u64, &format!("r{i}"), 700, false, line, result);
            for e in pool.reruns.ends.values_mut() {
                e.0 += 100_000;
            }
            pool.reruns.try_at = 0;
            pool.rerun_due();
        }
        let who = format!("pull request {pr}, {} attempts", attempts.len());
        assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/700/rerun-failed-jobs"), reruns, "{who}: {:?}", fake.calls());
        let checks = fake.bodies("POST", "/repos/o/r/check-runs");
        assert_eq!(checks.len(), 1, "{who}: {:?}", fake.calls());
        let text = comment.lock().unwrap().clone();
        assert!(said.iter().all(|s| checks[0].contains(s)), "{who}: the summary says which tests passed after a retry and when: {}", checks[0]);
        assert!(not_said.iter().all(|s| !checks[0].contains(s) && !text.contains(s)), "{who}: a test no job reported is not said to have passed: {} / {text}", checks[0]);
        if pr && !said.is_empty() {
            assert!(text.contains("all checks passed") && said.iter().all(|s| text.contains(s)), "{who}: the comment says it too: {text}");
        }
        if !pr {
            assert_eq!(fake.count("POST", "/repos/o/r/issues/5/comments"), 0, "a push to the default branch has no pull request to comment on");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_failed_replacement_post_forgets_the_dead_check_id() {
    let ok = github(|id| run_json(id, 2, false));
    let fake = listen(move |m, p, b| match (m, p) {
        ("PATCH", "/repos/o/r/check-runs/9") => (404, "{}".into()),
        ("POST", "/repos/o/r/check-runs") => (500, "{}".into()),
        _ => ok(m, p, b),
    });
    let (mut pool, dir) = pool_for("checklost", &fake);
    pool.reruns.tests.checks.insert(("o/r".into(), 77), (9, now()));
    for _ in 0..2 {
        add_run(&mut pool, 77);
        pool.reruns.try_at = 0;
        pool.rerun_due();
    }
    assert_eq!(fake.count("PATCH", "/repos/o/r/check-runs/9"), 1);
    assert_eq!(fake.count("POST", "/repos/o/r/check-runs"), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_check_run_that_can_no_longer_be_updated_is_written_new_once_and_the_new_id_is_kept() {
    for code in [403u16, 404] {
        let ok = github(|id| run_json(id, 2, false));
        let fake = listen(move |m, p, b| match (m, p) {
            ("PATCH", "/repos/o/r/check-runs/9") => (code, "{}".into()),
            ("POST", "/repos/o/r/check-runs") => (201, r#"{"id":42}"#.into()),
            _ => ok(m, p, b),
        });
        let (mut pool, dir) = pool_for("checkgone", &fake);
        add_run(&mut pool, 77);
        pool.reruns.tests.checks.insert(("o/r".into(), 77), (9, now()));
        pool.rerun_due();
        assert_eq!(fake.count("PATCH", "/repos/o/r/check-runs/9"), 1, "{:?}", fake.calls());
        assert_eq!(fake.count("POST", "/repos/o/r/check-runs"), 1, "answered {code}: the check is written new, once: {:?}", fake.calls());
        assert_eq!(pool.reruns.tests.checks.get(&("o/r".to_string(), 77)).map(|c| c.0), Some(42), "the next write updates the new one");
        assert!(pool.ledger.read(|l| l.faults(now(), 86_400)).is_empty(), "a check that was written is no failure for doctor");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_note_for_a_new_attempt_that_does_not_fit_in_the_table_is_counted_for_doctor() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("notescap", &fake);
    for i in 0..crate::flaky::NOTES_MAX as u64 {
        pool.reruns.tests.notes.insert(("o/other".into(), 5_000 + i), (now(), "known flaky: a::t".into(), 1));
    }
    add_run(&mut pool, 77);
    pool.rerun_due();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 1, "the run is run again all the same");
    assert!(!pool.reruns.tests.notes.contains_key(&("o/r".to_string(), 77)) && pool.reruns.tests.notes.len() == crate::flaky::NOTES_MAX);
    let faults = pool.ledger.read(|l| l.faults(now(), 86_400));
    assert!(faults.iter().any(|(repo, kind, f)| repo == "o/r" && kind == "notes-cap" && f.in_last(now(), 86_400) == 1), "{faults:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_rerun_for_flaky_tests_is_charged_to_the_days_budget_and_the_summary_says_so() {
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("charged", &fake);
    assert_eq!(pool.ledger.read(|l| l.spent_today("o/r", now())), 0);
    add_run(&mut pool, 77);
    pool.rerun_due();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 1);
    assert_eq!(pool.ledger.read(|l| l.spent_today("o/r", now())), 60, "the 60 seconds of the job that is run again are spent");
    assert!(pool.budget_words("o/r").contains("1 min spent"), "{}", pool.budget_words("o/r"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_job_that_left_results_is_judged_when_its_run_is_looked_at_and_the_run_gets_the_check_that_says_so() {
    let fake = listen(github_that_passes_on(1, Arc::new(std::sync::atomic::AtomicU64::new(1)), false, Arc::new(Mutex::new(String::new()))));
    let (mut pool, dir) = pool_for("judged", &fake);
    a_job_ends(&mut pool, 1, "r0", 810, false, Some(results_line(&[], 4, 0)), "succeeded");
    assert!(pool.reruns.tests.had.contains(&("o/r".to_string(), 810)), "the run is remembered as one that left results");
    assert_eq!(pool.ledger.read(|l| l.pending_runs()), vec![("o/r".to_string(), 810)], "its results wait for GitHub to say which branch it was");
    pool.rerun_due();
    assert!(pool.ledger.read(|l| l.pending_runs()).is_empty(), "looked at, the run's results went into the history");
    let checks = fake.bodies("POST", "/repos/o/r/check-runs");
    assert!(checks.len() == 1 && checks[0].contains("Every test passed"), "{checks:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_quarantine_entry_whose_test_is_healthy_again_is_removed_in_the_round_when_the_setting_says_so_and_only_then() {
    for on in [true, false] {
        let fake = listen(github(|id| run_json(id, 1, false)));
        let (mut pool, dir) = pool_for("unquarantine", &fake);
        pool.cfg.tests.unquarantine_when_healthy = on;
        let mut store = crate::quarantine::Store::default();
        store.add(crate::quarantine::Entry { repo: "o/r".into(), test: "a::t".into(), reason: "slow".into(), by: "me".into(), at: 100, ..Default::default() }).unwrap();
        store.save(&pool.cfg.state_dir).unwrap();
        let info = crate::flaky::RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, workflow: "ci.yml".into(), ..Default::default() };
        pool.ledger.edit(|l| {
            // Red then green on one commit, long ago (flaky), and ten days of green after it.
            let b = |sha: &str, red: bool| crate::flaky::Batch { sha: sha.into(), failed: if red { vec!["a::t".into()] } else { vec![] }, passed: if red { vec![] } else { vec![crate::flaky::short_hash("a::t")] }, ..Default::default() };
            l.add_pending("o/r", "j", 90, b(SHA, true), now() - 30 * 86_400);
            l.settle_run("o/r", 90, &info, 20);
            l.add_pending("o/r", "j", 91, b(SHA, false), now() - 30 * 86_400 + 100);
            l.settle_run("o/r", 91, &info, 20);
            for i in 0..10u64 {
                l.add_pending("o/r", "j", 100 + i, b(&format!("{:040x}", i + 7), false), now() - (10 - i) * 86_400);
                l.settle_run("o/r", 100 + i, &crate::flaky::RunInfo { head_sha: format!("{:040x}", i + 7), ..info.clone() }, 20);
            }
        });
        assert!(!pool.ledger.read(|l| crate::quarantine::healthy_ids(&crate::quarantine::Store::load(&pool.cfg.state_dir).unwrap(), l, now()).is_empty()), "the test reads healthy again");
        add_run(&mut pool, 77);
        pool.rerun_due();
        let left = crate::quarantine::Store::load(&pool.cfg.state_dir).unwrap().entries.len();
        assert_eq!(left, usize::from(!on), "unquarantine_when_healthy = {on}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_check_run_the_pool_could_not_write_is_counted_for_doctor_whichever_way_it_failed() {
    // (what the check run POST answers, what the commit status POST answers, what doctor is to be told)
    let cases: [(u16, u16, &str); 4] = [(500, 201, "answered 500"), (0, 201, "POST /repos/o/r/check-runs"), (403, 0, "status: "), (403, 422, "status answered 422")];
    for (check, status, said) in cases {
        let ok = github(|id| run_json(id, 2, false));
        let fake = listen(move |m, p, b| match (m, p) {
            ("POST", "/repos/o/r/check-runs") => (check, "{}".into()),
            ("POST", q) if q.starts_with("/repos/o/r/statuses/") => (status, "{}".into()),
            _ => ok(m, p, b),
        });
        let (mut pool, dir) = pool_for("checkfault", &fake);
        add_run(&mut pool, 77);
        pool.rerun_due();
        let faults = pool.ledger.read(|l| l.faults(now(), 86_400));
        assert!(faults.iter().any(|(repo, kind, f)| repo == "o/r" && kind == "check-run" && f.last.contains(said)), "check {check}, status {status}: {faults:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn an_event_log_the_pool_cannot_write_is_a_fault_for_a_change_found_in_a_round_and_for_a_run_let_through() {
    // A folder where the log's file should be: nothing can be appended to it.
    let fake = listen(github(|id| run_json(id, 1, false)));
    let (mut pool, dir) = pool_for("eventfault", &fake);
    std::fs::create_dir_all(dir.join(crate::flaky::events::FILE)).unwrap();
    change_state(&mut pool);
    pool.rerun_due();
    let faults = pool.ledger.read(|l| l.faults(now(), 86_400));
    assert!(faults.iter().any(|(repo, kind, f)| repo == "(pool)" && kind == "event-log" && f.in_last(now(), 86_400) == 1), "a change of a test's state: {faults:?}");
    let _ = std::fs::remove_dir_all(&dir);

    // A run an excuse lets through, with no change of a test's state to write: its line cannot be written either.
    let (mut pool, dir) = pool_for("eventfault2", &fake);
    std::fs::create_dir_all(dir.join(crate::flaky::events::FILE)).unwrap();
    add_run(&mut pool, 77);
    pool.rerun_due();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 1);
    let faults = pool.ledger.read(|l| l.faults(now(), 86_400));
    assert!(faults.iter().any(|(repo, kind, f)| repo == "(pool)" && kind == "event-log" && f.in_last(now(), 86_400) == 1), "a run let through: {faults:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_pull_request_in_a_repository_whose_table_of_known_tests_did_not_read_gets_no_rerun_and_no_call_out_for_newness() {
    for damaged in [false, true] {
        let fake = listen(github(|id| run_json(id, 1, true)));
        let (mut pool, dir) = pool_for("badtable", &fake);
        if damaged {
            pool.ledger.flush(true);
            crate::util::write_atomic(dir.join(crate::flaky::seen::file_name("o/r")), b"damaged").unwrap();
            pool.ledger = crate::flaky::TestLedger::open(&pool.cfg.state_dir);
        }
        add_run(&mut pool, 77);
        pool.rerun_due();
        let reruns = fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs");
        assert_eq!(reruns, usize::from(!damaged), "a test no tracked run ran is run again as new only when the table that says so is whole (damaged: {damaged})");
        pool.ledger.flush(true);
        let said = crate::flaky::doctor(&pool.cfg.state_dir, &pool.cfg.tests, now());
        assert_eq!(said.iter().any(|c| c.1.contains("seen-o__r.bin")), damaged, "{said:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn separate_jobs_cannot_report_one_anothers_recovery() {
    let n = Arc::new(std::sync::atomic::AtomicU64::new(1));
    let api = github_that_passes_on(2, n.clone(), true, Arc::new(Mutex::new(String::new())));
    let fake = listen(move |m,p,b| {
        if p.ends_with("/logs") { return (200, assertion_log(1)); }
        if p.contains("/attempts/1/jobs") {
            return (200, serde_json::json!({"jobs":[
                {"id":1,"name":"k","runner_name":"one","conclusion":"failure","steps":[{"name":"Run pytest","conclusion":"failure"}]},
                {"id":2,"name":"test","runner_name":"two","conclusion":"failure","steps":[{"name":"Run pytest","conclusion":"failure"}]}
            ]}).to_string());
        }
        api(m,p,b)
    });
    let (mut pool, dir) = pool_for("distinct", &fake);
    for (attempt, a, b, result) in [(1, results_line_named(&["T"], &[]), results_line_named(&["U"], &[]), "failed"), (2, results_line_named(&[], &["X"]), results_line_named(&[], &["T", "U"]), "succeeded")] {
        n.store(attempt, Ordering::SeqCst);
        a_job_named_ends(&mut pool, 1, "one", "k", 87, false, Some(a), result);
        a_job_named_ends(&mut pool, 2, "two", "test", 87, false, Some(b), result);
        pool.reruns.try_at = 0;
        pool.rerun_due();
    }
    let body = &fake.bodies("POST", "/repos/o/r/check-runs")[0];
    assert!(body.contains("U (attempt 2)") && !body.contains("T (attempt 2)"), "{body}");
    std::fs::remove_dir_all(dir).unwrap();
}

mod deliveries;
mod released;
mod claims;
mod untrusted;
mod note_delivery;

#[test]
fn a_green_only_retry_is_visible_in_settings() {
    let (fake, _) = green_api(false, 0);
    let (mut pool, dir) = pool_for("green-settings", &fake);
    pool.cfg.tests.rerun_new = 1;
    green_round(&mut pool, 77, "k", "new::t", "");
    assert_eq!(pool.ledger.read(|l| l.repos_with_reruns()), ["o/r"]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_green_series_stops_at_the_maximum_extra_attempts() {
    let (fake, attempt) = green_api(false, 0);
    let (mut pool, dir) = pool_for("green-limit", &fake);
    pool.cfg.tests.rerun_new = 5;
    for n in 1..=6 {
        attempt.store(n, Ordering::SeqCst);
        green_round(&mut pool, 77, "k", "new::t", "");
        assert_eq!(fake.count("POST", "/repos/o/r/actions/jobs/"), n.min(5) as usize);
    }
    std::fs::remove_dir_all(dir).unwrap();
}
