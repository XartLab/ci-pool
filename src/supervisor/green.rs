//! Job-level reruns of passing pull request tests. Scale-set request ids are not REST job ids.
use super::{now, testrun, Gh, TestLedger, TestState};
use crate::config::Tests;
use crate::quarantine::Excuse;
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct Job {
    id: u64,
    name: String,
    runner_name: Option<String>,
    conclusion: Option<String>,
    #[serde(default)]
    steps: Vec<Value>,
}

fn jobs(gh: &Gh, repo: &str, run: u64, attempt: u64) -> Result<Vec<Job>, String> {
    #[derive(Deserialize)]
    struct Page { jobs: Vec<Job>, total_count: Option<usize> }
    let path = format!("/repos/{repo}/actions/runs/{run}/attempts/{attempt}/jobs?per_page=100");
    let total = std::cell::Cell::new(None);
    let (jobs, cut) = gh.list(&path, |body| serde_json::from_slice::<Page>(body).map(|p| {
        total.set(p.total_count);
        p.jobs
    }).map_err(|e| format!("{path}: {e}")))?;
    if cut.is_some() || total.get().is_some_and(|n| n != jobs.len()) { return Err(format!("{path}: incomplete job list")); }
    Ok(jobs)
}

pub(super) fn same_repo(run: &Value, repo: &str) -> bool {
    run["event"] == "pull_request" && run["head_repository"]["full_name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(repo))
}

pub(super) fn enabled(cfg: &Tests, repo: &str) -> bool {
    cfg.rerun_new > 0 && cfg.rerun_flaky && cfg.rerun_pull_requests && !cfg.off.iter().any(|r| r.eq_ignore_ascii_case(repo))
}

/// Match each failure to exactly one local runner and one failed test step.
pub(super) fn covered(gh: &Gh, state: &TestState, key: &(String, u64), attempt: u64) -> Result<bool, String> {
    let Some(runners) = state.failed_on.get(key) else { return Ok(false) };
    let local = &state.red[key];
    let remote = jobs(gh, &key.0, key.1, attempt)?;
    let mut matched = std::collections::HashSet::new();
    for j in remote {
        match j.conclusion.as_deref() {
            Some("success" | "skipped" | "neutral") => continue,
            Some("failure") => {}
            _ => return Ok(false),
        }
        let mut failed = j.steps.iter().filter(|s| !matches!(s["conclusion"].as_str(), Some("success" | "skipped" | "neutral")));
        let Some(step) = failed.next() else { return Ok(false) };
        if failed.next().is_some() || step["conclusion"] != "failure" { return Ok(false); }
        let Some(runner) = j.runner_name else { return Ok(false) };
        let Some(i) = runners.iter().position(|r| r.as_ref() == Some(&runner)) else { return Ok(false) };
        if !matched.insert(i) || !local[i].as_ref().is_some_and(|t| t.name() == j.name && t.complete && !t.red.is_empty()) { return Ok(false); }
        let report = local[i].as_ref().expect("matched report");
        let log = gh.get(&format!("/repos/{}/actions/jobs/{}/logs", key.0, j.id))?;
        let text = std::str::from_utf8(log.body()).map_err(|e| format!("job {} log: {e}", j.id))?;
        if !assertion_exit(text, report.red.len()) { return Ok(false); }
    }
    Ok(!matched.is_empty() && matched.len() == local.len())
}

/// A test framework whose own exit status and summary line the pool can read in a job's log.
#[derive(Clone, Copy, PartialEq)]
enum Framework {
    Pytest,
    Nextest,
}

impl Framework {
    /// The exit status the framework gives when tests failed (the log line ends it with a dot).
    fn assertion_status(self) -> &'static str {
        match self {
            Framework::Pytest => "1.",
            Framework::Nextest => "100.",
        }
    }

    /// Whether the step ran this framework directly: nothing in front of it, nothing chained.
    fn ran_as(self, invocation: &str) -> bool {
        if invocation.contains([';', '|', '&', '`', '$', '>', '<']) {
            return false;
        }
        let mut words = invocation.strip_prefix("python -m ").unwrap_or(invocation).split_whitespace();
        match self {
            Framework::Pytest => words.next() == Some("pytest"),
            Framework::Nextest => words.next() == Some("cargo") && words.next() == Some("nextest") && words.next() == Some("run"),
        }
    }
}

/// What a log line is as a summary of `failures` failed tests.
enum Summary {
    NotOne,
    /// A summary that reports errors (not failed tests): the log is no evidence at all.
    Errored,
    /// A summary: of this framework when it says exactly `failures` failed.
    Says(Option<Framework>),
}

/// The summary `line` is, if it is one.
fn summary_of(line: &str, failures: usize) -> Summary {
    let count = failures.to_string();
    if line.trim_end().ends_with("===") && line.contains(" in ") {
        let (mut previous, mut said) = (None, None);
        for word in line.split_whitespace() {
            if word.starts_with("error") {
                return Summary::Errored;
            }
            if word.trim_end_matches(',') == "failed" {
                said = (previous == Some(count.as_str())).then_some(Framework::Pytest);
            }
            previous = Some(word);
        }
        return Summary::Says(said);
    }
    if line.contains("Summary [") && line.contains(" tests run: ") {
        let words: Vec<&str> = line.split_whitespace().collect();
        let failed = words.windows(2).any(|w| w[0] == count && w[1].trim_end_matches(',') == "failed");
        let other = words.iter().any(|w| w.starts_with("timed"));
        return Summary::Says((failed && !other).then_some(Framework::Nextest));
    }
    Summary::NotOne
}

/// GitHub's runner exit is not the test command exit. Only a direct invocation with a
/// matching completed failure summary and the framework's assertion status is evidence.
fn assertion_exit(log: &str, failures: usize) -> bool {
    let mut command = None;
    let mut summary = None;
    let mut exit = None;
    for line in log.lines() {
        if let Some((_, invocation)) = line.split_once("##[group]Run ") {
            command = Some(invocation);
            summary = None;
        } else if let Some((_, status)) = line.split_once("##[error]Process completed with exit code ") {
            if exit.is_some() { return false; }
            exit = Some((command.take(), summary, status));
        } else if command.is_some() {
            match summary_of(line, failures) {
                Summary::NotOne => {}
                Summary::Errored => return false,
                Summary::Says(said) => summary = said,
            }
        }
    }
    let Some((Some(invocation), Some(framework), status)) = exit else { return false };
    status == framework.assertion_status() && framework.ran_as(invocation)
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Request {
    pub id: u64,
    pub index: usize,
    pub secs: u64,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn candidates(gh: &Gh, cfg: &Tests, state: &mut TestState, ledger: &TestLedger, repo: &str, id: u64, run: &Value, attempt: u64) -> Result<(Vec<String>, Vec<Request>), String> {
    let mut requests = Vec::new();
    let ctx = testrun::ctx_of(cfg, state, repo, id, run, attempt);
    let mut events = Vec::new();
    let base = testrun::base_file(gh, state, repo, run)?.clone();
    let pending = state.green.get_mut(&(repo.into(), id)).expect("run with successful jobs");
    let mut current = None;
    for (index, (runner, job)) in pending.iter_mut().enumerate() {
        job.optout_jobs.clone_from(&base.no_rerun_jobs);
        job.optout_tests.clone_from(&base.no_rerun_tests);
        match ledger.read(|l| l.green_job(cfg, repo, &ctx, id, job, now())) {
            Excuse::No | Excuse::Broke(_) => continue,
            Excuse::Budget(reason) => {
                events.push(format!("Rerun budget exhausted for {}. {reason}", job.name()));
                continue;
            }
            Excuse::Yes { .. } => {}
        }
        if current.is_none() { current = Some(jobs(gh, repo, id, attempt)?); }
        let mut matches = current.iter().flatten().filter(|j| j.name == job.name() && j.runner_name.as_deref() == Some(runner) && j.conclusion.as_deref() == Some("success"));
        let Some(j) = matches.next().filter(|_| matches.next().is_none()) else {
            return Err(format!("run {id} attempt {attempt}: cannot identify successful job {} on {runner}", job.name()));
        };
        if !ledger.read(|l| l.claimed(repo, id, attempt, Some(j.id))) {
            requests.push(Request { id: j.id, index, secs: job.secs });
        }
    }
    Ok((events, requests))
}

pub(super) fn failures(gh: &Gh, ledger: &TestLedger, repo: &str, id: u64, ctx: &crate::flaky::RunCtx) -> Result<Vec<String>, String> {
    let requested = ledger.read(|l| l.requested_jobs(repo, ctx, id));
    if requested.is_empty() { return Ok(Vec::new()); }
    let attempt = jobs(gh, repo, id, ctx.attempt)?;
    Ok(requested.into_iter().filter(|name| attempt.iter().any(|j| j.name == *name && j.conclusion.as_deref() == Some("failure")))
        .map(|name| format!("{} failed on a rerun of the same commit", crate::flaky::events::field(&name))).collect())
}

impl super::Pool {
    pub(super) fn request(&self, r: &super::reruns::Rerun, attempt: u64, job: Option<u64>, secs: u64) -> Result<(u16, Vec<u8>), String> {
        let path = match job {
            Some(id) => format!("/repos/{}/actions/jobs/{id}/rerun", r.repo),
            None => format!("/repos/{}/actions/runs/{}/rerun-failed-jobs", r.repo, r.run_id),
        };
        self.ledger.edit(|l| l.claim(&r.repo, r.run_id, attempt, job, secs, now()))?;
        if let Err(e) = self.ledger.sync() {
            self.ledger.edit(|l| l.finish_claim(false));
            return Err(e);
        }
        let answer = self.gh.send("POST", &path, &serde_json::json!({}));
        match &answer {
            Ok((201, _)) => self.ledger.edit(|l| l.finish_claim(true)),
            Err(e) if !Gh::is_limit_wait(e) => {} // Delivery is unknown. Keep the durable reservation.
            _ => self.ledger.edit(|l| l.finish_claim(false)),
        }
        answer
    }

    pub(super) fn request_green(&mut self, r: &super::reruns::Rerun, run: &Value, requests: Vec<Request>) -> bool {
        let key = (r.repo.clone(), r.run_id);
        let attempt = run["run_attempt"].as_u64().expect("planned attempt");
        let ctx = testrun::ctx_of(&self.cfg.tests, &self.reruns.tests, &r.repo, r.run_id, run, attempt);
        for j in requests {
            match self.request(r, attempt, Some(j.id), j.secs) {
                Ok((201, _)) => {
                    let job = &self.reruns.tests.green[&key][j.index].1;
                    self.ledger.edit(|l| l.requested_green(&r.repo, &ctx, r.run_id, job, now()));
                }
                Err(e) if Gh::is_limit_wait(&e) => return true,
                Err(e) => self.ledger.edit(|l| l.fault(&r.repo, "green-rerun", &e, now())),
                Ok((code, _)) => self.ledger.edit(|l| l.fault(&r.repo, "green-rerun", &format!("job {}: {code}", j.id), now())),
            }
        }
        self.reruns.tests.green.remove(&key);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::assertion_exit;

    fn log(run: &str, summary: &str, status: u32) -> String {
        format!("##[group]Run {run}\n##[endgroup]\n{summary}\n##[error]Process completed with exit code {status}.")
    }

    #[test]
    fn a_direct_pytest_or_nextest_run_with_its_own_failure_summary_and_exit_status_is_evidence_and_nothing_else_is() {
        let py = "=== 2 failed, 5 passed in 0.14s ===";
        let nx = "     Summary [   0.150s] 7 tests run: 5 passed, 2 failed, 0 skipped";
        assert!(assertion_exit(&log("pytest -q", py, 1), 2));
        assert!(assertion_exit(&log("python -m pytest", py, 1), 2));
        assert!(assertion_exit(&log("cargo nextest run --workspace", nx, 100), 2), "nextest ends 100 when tests failed");
        assert!(!assertion_exit(&log("cargo nextest run", nx, 1), 2), "a status that is not the framework's own: the job broke some other way");
        assert!(!assertion_exit(&log("cargo nextest run", nx, 100), 3), "the summary counts other failures than the report");
        assert!(!assertion_exit(&log("cargo nextest run", "     Summary [   9.9s] 7 tests run: 4 passed, 2 failed, 1 timed out, 0 skipped", 100), 2));
        assert!(!assertion_exit(&log("cargo nextest run && ./deploy", nx, 100), 2), "a chained command may be what failed");
        assert!(!assertion_exit(&log("cargo test", nx, 100), 2), "another command's log is not nextest's");
        assert!(!assertion_exit(&log("pytest", nx, 100), 2), "a framework's summary needs its own exit status");
        assert!(!assertion_exit(&log("pytest", "=== 2 failed, 1 error in 0.1s ===", 1), 2));
    }
}
