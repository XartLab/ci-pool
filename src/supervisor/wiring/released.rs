use super::*;
use crate::flaky::{self, Batch, Ledger, RunInfo};
use crate::quarantine::{Entry, Store};

const TEST: &str = "db::slow";

fn quarantine() -> Store {
    let mut store = Store::default();
    store.add(Entry { repo: "o/r".into(), test: TEST.into(), reason: "network".into(), by: "me".into(), ..Default::default() }).unwrap();
    store
}

fn record(ledger: &mut Ledger, run: u64, info: &RunInfo, failed: bool, at: u64) {
    let mut batch = Batch { sha: info.head_sha.clone(), ..Default::default() };
    if failed {
        batch.failed.push(TEST.into());
        batch.failed_hashes.push(flaky::short_hash(TEST));
    } else {
        batch.passed.push(flaky::short_hash(TEST));
    }
    ledger.add_pending("o/r", "k", run, batch, at);
    ledger.settle_run("o/r", run, info, 20);
}

fn after_release(rerun_flaky: bool) {
    let api = github(|id| run_json(id, 2, true));
    let base = format!("/repos/o/r/contents/.ci-pool/tests.toml?ref={}", "b".repeat(40));
    let fake = listen(move |m, p, b| {
        if m == "GET" && p.contains("/attempts/") { return (200, failed_page("k", "one")); }
        if m == "GET" && p == base {
            let content = crate::onboard::base64_encode(b"no_rerun_tests = []");
            return (200, serde_json::json!({"encoding":"base64", "content":content}).to_string());
        }
        api(m, p, b)
    });
    let (mut pool, dir) = pool_for(if rerun_flaky { "release-on" } else { "release-off" }, &fake);
    pool.cfg.tests.auto_quarantine = true;
    pool.cfg.tests.rerun_flaky = rerun_flaky;
    pool.cfg.tests.rerun_attempts = 1;
    let info = RunInfo { branch: "main".into(), head_sha: "c".repeat(40), tracked: true, workflow: "ci.yml".into(), ..Default::default() };
    pool.ledger.edit(|l| {
        // Red and green on one tracked commit, long enough ago for the verdict to apply.
        record(l, 10, &info, true, now() - 7200);
        record(l, 11, &info, false, now() - 7100);
    });
    let mut store = quarantine();
    assert_eq!(store.remove("o/r", TEST, "", "", now()).len(), 1);
    store.save(&pool.cfg.state_dir).unwrap();

    for run in [77, 78] {
        a_job_ends(&mut pool, run, "one", run, false, Some(results_line(&[TEST], 0, 0)), "failed");
        pool.reruns.try_at = 0;
        pool.rerun_due();
        assert_eq!(fake.count("POST", &format!("/repos/o/r/actions/runs/{run}/rerun-failed-jobs")), 0);
    }
    let checks: Vec<serde_json::Value> = fake.bodies("POST", "/repos/o/r/check-runs").iter().map(|b| serde_json::from_str(b).unwrap()).collect();
    let (events, _) = flaky::events::read(&pool.cfg.state_dir).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    let conclusions: Vec<_> = checks.iter().map(|c| c["conclusion"].as_str().unwrap()).collect();
    assert_eq!(conclusions, ["failure", "success"], "only the first failure belongs to the change: {checks:?} {events:?}");
    assert!(checks[0]["output"]["summary"].as_str().unwrap().contains(TEST));
    assert!(!events.iter().any(|e| e.kind == "excuse" && e.note.contains("run 77")), "{events:?}");
}

#[test]
fn the_retry_decision_and_check_agree_on_the_first_failure_after_release() {
    after_release(true);
}

#[test]
fn with_retries_off_a_release_still_counts_for_only_one_failed_run() {
    after_release(false);
}

#[test]
fn a_green_quarantine_check_without_a_retry_does_not_hold_the_settled_run() {
    let api = github(|id| run_json(id, 1, true));
    let fake = listen(move |m, p, b| if p.contains("/attempts/") { (200, failed_page("k", "one")) } else { api(m,p,b) });
    let (mut pool, dir) = pool_for("quarantine-held", &fake);
    pool.cfg.tests.rerun_quarantined = false;
    quarantine().save(&pool.cfg.state_dir).unwrap();
    a_job_ends(&mut pool, 1, "one", 77, false, Some(results_line(&[TEST], 0, 0)), "failed");
    let key = ("o/r".to_string(), 77);
    assert!(!pool.reruns.held.lock().unwrap().contains(&key));
    pool.rerun_due();
    let checks = fake.bodies("POST", "/repos/o/r/check-runs");
    assert_eq!(checks.len(), 1, "{:?}", fake.calls());
    assert_eq!(serde_json::from_str::<serde_json::Value>(&checks[0]).unwrap()["conclusion"], "success");
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/77/rerun-failed-jobs"), 0);
    assert!(!pool.reruns.held.lock().unwrap().contains(&key));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn two_failures_in_twenty_tracked_runs_still_have_high_impact_after_the_commits_are_gone() {
    let mut ledger = Ledger::default();
    for run in 1..=20 + flaky::MAX_COMMITS as u64 {
        let tracked = run <= 20;
        let info = RunInfo {
            branch: if tracked { "main" } else { "feature" }.into(),
            head_sha: format!("{run:040x}"),
            pr: if tracked { 0 } else { 5 },
            tracked,
            workflow: "ci.yml".into(),
            ..Default::default()
        };
        record(&mut ledger, run, &info, run == 1 || run == 20, 1000 + run);
    }
    assert!(flaky::history(&ledger).is_empty(), "the commits with failures have been evicted");
    let rows = flaky::rows(&ledger, 2000);
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].window_red, rows[0].window_runs, rows[0].impact), (2, 20, "high"));
}

#[test]
fn a_run_whose_pull_request_list_was_emptied_gets_its_base_from_the_head_commit() {
    for (listed, closed_pr_branch, ok) in [(false, "feature", true), (false, "other", false), (true, "feature", true)] {
        let base = "c".repeat(40);
        let pulls = format!("/repos/o/r/commits/{SHA}/pulls?per_page=100");
        let (b, p) = (base.clone(), pulls.clone());
        let api = github(|id| {
            let mut run: serde_json::Value = serde_json::from_str(&run_json(id, 1, true)).unwrap();
            run["pull_requests"] = serde_json::json!([]);
            run.to_string()
        });
        let fake = listen(move |m, path, body| {
            if path == p {
                return (200, serde_json::json!([{"head": {"ref": closed_pr_branch}, "base": {"sha": b, "repo": {"full_name": "o/r"}}}]).to_string());
            }
            api(m, path, body)
        });
        let (mut pool, dir) = pool_for("emptied", &fake);
        let mut run: serde_json::Value = serde_json::from_str(&run_json(1, 1, true)).unwrap();
        if !listed {
            run["pull_requests"] = serde_json::json!([]);
        }
        let got = super::testrun::base_file(&pool.gh, &mut pool.reruns.tests, "o/r", &run).map(|_| ());
        assert_eq!(got.is_ok(), ok, "{got:?} {:?}", fake.calls());
        assert_eq!(fake.count("GET", &pulls), usize::from(!listed), "{:?}", fake.calls());
        if ok {
            let want = if listed { "b".repeat(40) } else { base };
            assert_eq!(pool.reruns.tests.base["o/r"].0, want);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
