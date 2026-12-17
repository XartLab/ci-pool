//! What the pool keeps of test results between a job's end and its run's end, and the settling of
//! results that waited in `tests.json` for GitHub to name their run's branch.

use super::TestLedger;
use crate::config::Tests;
use crate::log;
use crate::outcome;
use std::collections::{HashMap, HashSet};

/// What the pool keeps of test results between a job's end and its run's end.
#[derive(Default)]
pub struct TestState {
    /// Successful jobs awaiting the conclusion of the entire workflow run.
    pub green: HashMap<(String, u64), Vec<(String, crate::quarantine::JobResult)>>,
    /// Per run: each job that failed, with its results (`None`: it left none, or failed for
    /// another reason, so nothing excuses it).
    pub red: HashMap<(String, u64), Vec<Option<crate::quarantine::JobResult>>>,
    /// Same order as `red`. A job that failed for another reason has no eligible runner.
    pub failed_on: HashMap<(String, u64), Vec<Option<String>>>,
    passed_on: HashMap<(String, u64), HashSet<String>>,
    /// Runs whose results wait in `tests.json` for GitHub to say which branch they were on.
    pub pending: HashSet<(String, u64)>,
    pub default_branch: HashMap<String, String>,
    /// Most recently read immutable base commit per repository.
    pub base: HashMap<String, (String, super::repofile::RepoFile)>,
    /// The runs GitHub said are pull requests' (monotonic seconds it said so): when too many
    /// results wait, theirs are dropped first (`flaky::Kind`). A run not here is kept.
    pub prs: HashMap<(String, u64), u64>,
    /// Per pull request head `(repository, commit)`: when it was last used and the paths the pull
    /// request changes (at most `MAX_CHANGED`), read once. At most `CHANGED_MAX` heads; the least
    /// recently used one goes first.
    pub changed: HashMap<(String, String), (u64, Vec<String>)>,
    /// Reads of changed-file lists made in the round under way (bounded by `FILE_READS_PER_ROUND`).
    pub file_reads: usize,
    /// Per run the pool asked GitHub to run again for tests: what it says of the tests, for the
    /// line the new attempt prints in the job's log. Taken by as many jobs as failed (the third number counts them down); kept for `NOTE_KEEP_SECS` (the run is not on the list while it waits for its new attempt), at most `NOTES_MAX`.
    pub notes: HashMap<(String, u64), (u64, String, usize)>,
    /// Runs one of whose jobs left test results: they get the check run `ci-pool tests`.
    pub had: HashSet<(String, u64)>,
    /// Once an ID is evicted or unreadable, a cache miss requires reconciliation on GitHub.
    pub reconcile: bool,
    /// The check run `ci-pool tests` already written for a run (its id and when): the next write
    /// updates it. At most `CHECKS_MAX`, a day each.
    pub checks: HashMap<(String, u64), (u64, u64)>,
    /// Per run of a fork's code: what its jobs' result files counted, summed (numbers only; the
    /// files themselves are never recorded). At most `HAD_MAX` runs.
    pub forks: HashMap<(String, u64), crate::flaky::Counts>,
    /// Per run the pool asked GitHub to run again: its red tests per attempt, for the list of what
    /// passed after the retry (`flaky::retried`).
    pub retried: crate::flaky::retried::Retried,
}

pub const CHECKS_MAX: usize = 4096;

/// How many runs `TestState::prs` holds before the ones that waited longer than the results do go.
const PR_RUNS_MAX: usize = 8192;

/// Keeps `prs` under `cap`: what is older than the results are kept for goes, and when that is
/// not enough the oldest eighth of the room goes, oldest first (not the whole map).
fn make_room(prs: &mut HashMap<(String, u64), u64>, cap: usize, at: u64) {
    if prs.len() < cap {
        return;
    }
    let keep = crate::flaky::PENDING_KEEP_SECS;
    prs.retain(|_, t| at.saturating_sub(*t) < keep);
    if prs.len() >= cap {
        let mut by_age: Vec<((String, u64), u64)> = prs.iter().map(|(k, t)| (k.clone(), *t)).collect();
        by_age.sort_by_key(|(_, t)| *t);
        for (k, _) in by_age.into_iter().take(prs.len() - cap * 7 / 8) {
            prs.remove(&k);
        }
    }
}

impl TestState {
    pub fn failures(&self, key: &(String, u64)) -> impl Iterator<Item = super::retried::Failure> {
        self.red.get(key).into_iter().flatten().flatten().flat_map(|j| j.red.iter().map(|name| super::retried::Failure::new(j.name(), name)))
    }

    /// At start: the runs whose results the last start left waiting for their branch.
    pub fn at_start(ledger: &TestLedger) -> TestState {
        TestState { pending: ledger.read(|l| l.pending_runs()).into_iter().collect(), ..TestState::default() }
    }

    /// Synchronize the wait list with the bounded ledger, including evictions.
    pub fn adopt(&mut self, ledger: &TestLedger) {
        self.pending = ledger.read(|l| l.pending_runs()).into_iter().collect();
    }

    pub fn expire(&mut self, ledger: &TestLedger, at: u64) {
        if ledger.read(|l| l.pending.iter().any(|p| at.saturating_sub(p.at) >= super::PENDING_KEEP_SECS)) {
            ledger.edit(|l| l.expire_pending(at));
        }
        self.adopt(ledger);
    }

    /// A job of a fork's run left results that counted `c`. Past `HAD_MAX` runs one is not kept
    /// (its check says it left no results the pool could read), and `false` says so.
    pub fn add_counts(&mut self, repo: &str, run: u64, c: crate::flaky::Counts) -> bool {
        let key = (repo.to_string(), run);
        if self.forks.len() >= HAD_MAX && !self.forks.contains_key(&key) {
            return false;
        }
        self.forks.entry(key).or_default().add(c);
        true
    }

    /// GitHub says a job of this run started or ended, and what started the run.
    pub fn note_event(&mut self, repo: &str, run: u64, event: &str, at: u64) {
        if crate::flaky::Kind::of_event(event) != crate::flaky::Kind::PullRequest {
            return;
        }
        make_room(&mut self.prs, PR_RUNS_MAX, at);
        self.prs.insert((repo.to_string(), run), at);
    }

    /// What kind of run `run` is, as far as its jobs' messages said.
    pub fn kind_of(&self, repo: &str, run: u64) -> crate::flaky::Kind {
        if self.prs.contains_key(&(repo.to_string(), run)) { crate::flaky::Kind::PullRequest } else { crate::flaky::Kind::Branch }
    }

    /// The job at `runner` ended its run's part as `next`: a job the change failed carries what
    /// its test results said, once the run is over decides whether the failure is the change's.
    pub fn job_settled(&mut self, runner: &str, repo: &str, run_id: u64, next: outcome::Next) {
        if matches!(next, outcome::Next::Back(_)) {
            self.red.entry((repo.to_string(), run_id)).or_default().push(None);
            self.failed_on.entry((repo.into(), run_id)).or_default().push((next == outcome::Next::Back(outcome::Why::Failed)).then(|| runner.into()));
        } else if next == outcome::Next::Passed {
            self.passed_on.entry((repo.into(), run_id)).or_default().insert(runner.into());
        }
    }

    fn accept(&mut self, key: &(String, u64), runner: String, job: crate::quarantine::JobResult) {
        if self.retried.wants(key) {
            self.retried.saw_green(key, job.name(), &job.passed);
        }
        if let Some(i) = self.failed_on.get(key).and_then(|v| v.iter().position(|r| r.as_ref() == Some(&runner))) {
            self.red.get_mut(key).expect("runner of failed job")[i] = Some(job);
        } else if self.passed_on.get(key).is_some_and(|r| r.contains(&runner)) && job.complete && (!job.green.is_empty() || !job.passed.is_empty()) {
            self.green.entry(key.clone()).or_default().push((runner, job));
        }
    }

    pub fn retain_jobs(&mut self, live: &HashSet<(String, u64)>) {
        self.red.retain(|k, _| live.contains(k));
        self.green.retain(|k, _| live.contains(k));
        self.failed_on.retain(|k, _| live.contains(k));
        self.passed_on.retain(|k, _| live.contains(k));
    }
}

/// What GitHub says of a run, for the history of its test results. `tracked`: the branch is the
/// repository's default branch or one `[tests] branches` lists, and the run is not a pull request.
pub fn run_info(run: &serde_json::Value, repo: &str, default_branch: &str, extra: &[String]) -> crate::flaky::RunInfo {
    let branch = run["head_branch"].as_str().unwrap_or("").to_string();
    // No head repository is a fork that was deleted: treated as a fork, so is any other repository.
    let fork = match run["head_repository"]["full_name"].as_str() {
        Some(h) => !h.eq_ignore_ascii_case(repo),
        None => super::Kind::of_event(run["event"].as_str().unwrap_or("")) == super::Kind::PullRequest,
    };
    let tracked = !fork && super::Kind::of_event(run["event"].as_str().unwrap_or("")) != super::Kind::PullRequest && !branch.is_empty() && (branch == default_branch || extra.iter().any(|b| *b == branch));
    crate::flaky::RunInfo { head_sha: run["head_sha"].as_str().unwrap_or("").to_string(), pr: run["pull_requests"][0]["number"].as_u64().unwrap_or(0), fork, tracked, branch, workflow: crate::flaky::workflow_of(run), no_prevention: false, off: false, seen_cap: 0 }
}

/// The default branch of `repo`: what was read of it before, or what `fetch` says now. Only an
/// answer is kept: a failed read (or a repository that names none) is asked again next time, not
/// remembered as "no default branch" until the pool restarts.
fn default_branch(cache: &mut HashMap<String, String>, repo: &str, fetch: impl FnOnce() -> Result<String, String>) -> Option<String> {
    if let Some(b) = cache.get(repo) {
        return Some(b.clone());
    }
    match fetch() {
        Ok(b) if !b.is_empty() => {
            cache.insert(repo.to_string(), b.clone());
            Some(b)
        }
        Ok(_) => None,
        Err(e) => {
            log!("tests repo={repo}: the default branch could not be read, its results keep waiting: {e}");
            None
        }
    }
}

/// Settles the run `run_id` of `repo`: `fetch_default` reads the repository's default branch.
pub fn settle_with(fetch_default: impl FnOnce() -> Result<String, String>, tests: &Tests, ledger: &TestLedger, state: &mut TestState, repo: &str, run_id: u64, run: &serde_json::Value) {
    let key = (repo.to_string(), run_id);
    if !state.pending.contains(&key) {
        return;
    }
    let mut info = run_info(run, repo, "", &tests.branches);
    if info.fork || state.forks.contains_key(&key) {
        info.fork = true;
        state.had.remove(&key);
        state.red.remove(&key);
        state.green.remove(&key);
        state.forks.entry(key.clone()).or_default();
    } else {
        let Some(default) = default_branch(&mut state.default_branch, repo, fetch_default) else { return };
        info = run_info(run, repo, &default, &tests.branches);
    }
    if !info.fork && !super::is_sha(&info.head_sha) {
        ledger.edit(|l| l.fault(repo, "run-head", &format!("run {run_id}: missing or invalid GitHub head SHA"), crate::util::now()));
        return;
    }
    info.no_prevention = tests.prevention_off(repo);
    info.off = tests.off.iter().any(|o| o.eq_ignore_ascii_case(repo));
    if info.off {
        state.had.remove(&key);
        state.red.remove(&key);
        state.green.remove(&key);
    }
    info.seen_cap = tests.seen_per_repo;
    let settled = ledger.edit(|l| l.settle_run(repo, run_id, &info, tests.mass_red));
    if !settled.message.is_empty() {
        log!("{}", settled.message);
    }
    for (slot, job) in settled.results {
        state.accept(&key, slot.runner, job);
    }
    state.pending.remove(&key);
    state.prs.remove(&key);
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_is_tracked_on_the_default_branch_and_a_forks_run_is_known_by_its_head_repository() {
        let run = |event: &str, branch: &str, head: serde_json::Value| serde_json::json!({"event": event, "head_branch": branch, "head_sha": "abc", "head_repository": {"full_name": head}, "pull_requests": [{"number": 7}]});
        let main = run_info(&run("push", "main", "o/r".into()), "o/r", "main", &[]);
        assert!(main.tracked && !main.fork && main.pr == 7 && main.branch == "main");
        assert!(!run_info(&run("push", "feature", "o/r".into()), "o/r", "main", &[]).tracked, "another branch is only kept");
        assert!(run_info(&run("push", "release", "o/r".into()), "o/r", "main", &["release".to_string()]).tracked, "[tests] branches");
        assert!(!run_info(&run("pull_request", "main", "o/r".into()), "o/r", "main", &[]).tracked, "a pull request is never judged, whatever its branch is called");
        assert!(run_info(&run("pull_request", "main", "evil/r".into()), "o/r", "main", &[]).fork, "another head repository");
        assert!(run_info(&run("pull_request", "x", serde_json::Value::Null), "o/r", "main", &[]).fork, "a deleted fork");
        assert!(!run_info(&run("push", "x", serde_json::Value::Null), "o/r", "main", &[]).fork);
    }

    #[test]
    fn a_scheduled_run_on_the_default_branch_counts_and_a_pull_request_does_not() {
        let run = |event: &str| serde_json::json!({"event": event, "head_branch": "main", "head_sha": "abc", "head_repository": {"full_name": "o/r"}, "path": ".github/workflows/nightly.yml@refs/heads/main"});
        let cron = run_info(&run("schedule"), "o/r", "main", &[]);
        assert!(cron.tracked && !cron.fork, "a cron workflow's repeats of one commit are evidence");
        assert_eq!(cron.workflow, "nightly.yml");
        assert!(!run_info(&run("pull_request"), "o/r", "main", &[]).tracked);
    }

    #[test]
    fn a_job_the_change_failed_carries_its_results_and_one_that_failed_for_another_reason_does_not() {
        let result = |key: &str| crate::quarantine::JobResult { key: key.into(), red: vec!["t::a".into()], complete: true, outside: false, secs: 5, files: Vec::new(), ..Default::default() };
        let mut s = TestState::default();
        s.job_settled("r1", "o/r", 7, outcome::Next::Back(outcome::Why::Failed));
        s.job_settled("r2", "o/r", 7, outcome::Next::Back(outcome::Why::Kept));
        // Nothing is left to excuse in a job that passed or that the pool runs again anyway.
        s.job_settled("r3", "o/r", 7, outcome::Next::Passed);
        assert!(s.red.values().flatten().all(Option::is_none));
        for (runner, name) in [("r1", "a"), ("r2", "b"), ("r3", "c")] {
            s.accept(&("o/r".into(), 7), runner.into(), result(name));
        }
        let jobs = &s.red[&("o/r".to_string(), 7)];
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].as_ref().map(|j| j.key.as_str()), Some("a"));
        assert!(jobs[1].is_none(), "its results do not excuse a failure of another kind");
        assert!(s.green.is_empty(), "no passing results were reported by any job");
    }

    #[test]
    fn a_run_known_to_be_a_pull_requests_is_kept_apart_and_what_is_not_known_is_protected() {
        use crate::flaky::Kind;
        let mut s = TestState::default();
        s.note_event("o/r", 1, "pull_request", 100);
        s.note_event("o/r", 2, "push", 100);
        s.note_event("o/r", 3, "pull_request_target", 100);
        assert_eq!((s.kind_of("o/r", 1), s.kind_of("o/r", 2), s.kind_of("o/r", 3), s.kind_of("o/r", 99), s.kind_of("x/y", 1)), (Kind::PullRequest, Kind::Branch, Kind::PullRequest, Kind::Branch, Kind::Branch));
        // Many pull requests' runs: what it holds stays bounded, and the oldest go first.
        let mut big = TestState::default();
        for run in 0..(PR_RUNS_MAX as u64 + 500) {
            big.note_event("o/r", run, "pull_request", run);
        }
        assert!(big.prs.len() <= PR_RUNS_MAX && big.prs.len() > PR_RUNS_MAX / 2, "{}", big.prs.len());
        // The oldest go, and the newest are still known: the map is not emptied whole when it fills.
        assert_eq!(big.kind_of("o/r", 0), Kind::Branch);
        assert_eq!(big.kind_of("o/r", PR_RUNS_MAX as u64 + 499), Kind::PullRequest);
        assert_eq!(big.kind_of("o/r", PR_RUNS_MAX as u64 - 100), Kind::PullRequest);
        // Runs that have been waiting longer than results are kept are forgotten when it fills.
        let mut old = TestState::default();
        for run in 0..PR_RUNS_MAX as u64 {
            old.note_event("o/r", run, "pull_request", 10);
        }
        old.note_event("o/r", 999_999, "pull_request", 10 + crate::flaky::PENDING_KEEP_SECS + 1);
        assert_eq!(old.prs.len(), 1);
    }

    #[test]
    fn a_default_branch_that_could_not_be_read_is_not_remembered_as_empty() {
        let mut cache = HashMap::new();
        assert_eq!(default_branch(&mut cache, "o/r", || Err("rate limited".into())), None);
        assert_eq!(default_branch(&mut cache, "o/r", || Ok(String::new())), None, "an answer with no name is no answer");
        assert!(cache.is_empty(), "nothing remembered from a failure: {cache:?}");
        assert_eq!(default_branch(&mut cache, "o/r", || Ok("main".into())).as_deref(), Some("main"));
        assert_eq!(default_branch(&mut cache, "o/r", || panic!("asked again for what is known")).as_deref(), Some("main"));
    }

    #[test]
    fn results_keep_waiting_until_the_default_branch_is_known_and_are_then_settled_and_written() {
        let dir = std::env::temp_dir().join(format!("cipool-settle-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let ledger = TestLedger::open(d);
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let line = serde_json::to_string(&crate::flaky::Batch { sha: sha.into(), failed: vec!["t::a".into()], failed_hashes: vec![crate::flaky::short_hash("t::a")], ..Default::default() }).unwrap();
        ledger.edit(|l| crate::flaky::hand_over(l, "o/r", "test", 9, false, &line, 10, crate::flaky::Kind::Branch, 1 << 20).unwrap());
        let mut state = TestState::at_start(&ledger);
        assert!(state.pending.contains(&("o/r".to_string(), 9)));
        let run = serde_json::json!({"event": "push", "head_branch": "main", "head_sha": sha, "head_repository": {"full_name": "o/r"}, "pull_requests": []});
        let tests = Tests::default();
        // The read of the repository fails: nothing is settled, the run is still pending, and it is asked again.
        settle_with(|| Err("GET /repos/o/r: 502".into()), &tests, &ledger, &mut state, "o/r", 9, &run);
        assert!(state.pending.contains(&("o/r".to_string(), 9)), "before: it was dropped from pending with the branch judged against an empty name");
        assert_eq!(ledger.read(|l| (l.pending_total(), l.commit_total())), (1, 0));
        // It answers: settled in the history, no longer pending, and the file gets it.
        settle_with(|| Ok("main".into()), &tests, &ledger, &mut state, "o/r", 9, &run);
        assert!(state.pending.is_empty());
        assert_eq!(ledger.read(|l| (l.pending_total(), l.commit_total())), (0, 1));
        ledger.flush(true);
        assert_eq!(crate::flaky::Ledger::load_checked(d).unwrap().commit_total(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// How long a note waits for the job of the new attempt, and how many are kept.
pub const NOTE_KEEP_SECS: u64 = 2 * 3600;
pub const NOTES_MAX: usize = 512;

pub const CHANGED_MAX: usize = 512;
/// Requests for changed-file lists one round may make (each is up to three pages). A thousand
/// failing pull request runs are all read in ten rounds, inside the hold of `WAIT_ROUNDS`.
pub const FILE_READS_PER_ROUND: usize = 100;

/// Runs with results the supervisor remembers; past it a run is not told about.
pub const HAD_MAX: usize = 16_384;

const RUN_FILE: &str = "test-runs.json";

#[derive(serde::Deserialize)]
pub struct SavedRuns {
    had: Vec<(String, u64)>,
    checks: Vec<(String, u64, u64, u64)>,
    forks: Vec<(String, u64, usize, usize, usize)>,
    #[serde(default)]
    reconcile: bool,
}

impl TestState {
    /// Writes the runs with results and the check runs written (bounded) so a restart keeps them.
    pub fn save(&self, dir: &str) -> Result<(), String> {
        let v = serde_json::json!({
            "reconcile": self.reconcile,
            "had": self.had.iter().take(HAD_MAX).collect::<Vec<_>>(),
            "checks": self.checks.iter().take(CHECKS_MAX).map(|(k, (id, at))| (&k.0, k.1, id, at)).collect::<Vec<_>>(),
            "forks": self.forks.iter().take(HAD_MAX).map(|(k, c)| (&k.0, k.1, c.passed, c.failed, c.skipped)).collect::<Vec<_>>(),
        });
        let text = v.to_string();
        crate::util::write_atomic(format!("{dir}/{RUN_FILE}"), text.as_bytes()).map_err(|e| format!("{RUN_FILE}: {e}"))
    }

    /// What `save` wrote; nothing when there is none or it does not read.
    pub fn restore(&mut self, dir: &str) {
        let saved: SavedRuns = match std::fs::read(format!("{dir}/{RUN_FILE}")) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            bytes => match bytes.map_err(|e| e.to_string()).and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string())) {
                Ok(s) => s,
                Err(e) => {
                    log!("tests: {RUN_FILE}: {e}");
                    self.reconcile = true;
                    return;
                }
            },
        };
        self.reconcile = saved.reconcile || saved.checks.len() > CHECKS_MAX;
        self.had.extend(saved.had.into_iter().take(HAD_MAX));
        self.forks.extend(saved.forks.into_iter().take(HAD_MAX).map(|(r,n,passed,failed,skipped)| ((r,n), super::Counts { passed, failed, skipped })));
        self.checks.extend(saved.checks.into_iter().take(CHECKS_MAX).map(|(r,n,id,at)| ((r,n),(id,at))));
    }

    pub fn remember_check(&mut self, key: (String, u64), id: u64, at: u64) {
        if self.checks.len() >= CHECKS_MAX && !self.checks.contains_key(&key) {
            let oldest = self.checks.iter().min_by_key(|(_, (_, at))| at).expect("full cache").0.clone();
            self.checks.remove(&oldest);
            self.reconcile = true;
        }
        self.checks.insert(key, (id, at));
    }
}
