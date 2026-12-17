//! A test that was both red and green on the same commit is flaky.
//!
//! Two halves, joined by one line of text. The half that runs where a job's files are
//! (`batch_line`, called by the slot when its job ends) reads the JUnit files of the checkout and
//! of the build directory the job was given outside it (`CARGO_TARGET_DIR`), and says, for the
//! commit checked out, which tests failed and which passed. The half that runs in the supervisor
//! (`hand_over`) keeps that in `<state_dir>/tests.json`, with a bound on its size, and `judge` /
//! `section` turn it into the report.
//!
//! Identity: a test is `classname::name`. Results are kept per (repository, job name, commit),
//! so one test failing in one leg of a matrix and passing in another is not flaky; a test that
//! failed in one execution of a job and passed in another on the same commit is. A test the
//! runner itself reran and passed (nextest `flakyFailure`, surefire `rerunFailure`) counts as
//! both within one execution.

mod doctor;
pub mod failnote;
pub mod retried;
pub mod seen;
pub mod green;
pub mod events;
pub use events::md_cell;
mod jobtime;
mod keep;
mod kept;
mod pending;
mod pins;
mod rerun;
mod line;
pub use line::{batch_line, began, result_paths_of};
#[cfg(test)]
pub use line::Globs;
pub mod repofile;
mod runstate;
mod view;
mod workflow;

// Used by the supervisor, which only the Windows half has.
#[cfg_attr(not(windows), allow(unused_imports))]
pub use keep::{How, Recovery};
#[cfg_attr(not(windows), allow(unused_imports))]
pub use kept::TestLedger;
#[cfg_attr(not(windows), allow(unused_imports))]
pub use doctor::doctor;
#[cfg(test)]
pub use rerun::excuse_in;
#[cfg_attr(not(windows), allow(unused_imports))]
pub use rerun::{attempts, check_body, class_of, excuse_run, not_run_again, tests_verdict, Class, RunCtx, RunVerdict, MAX_CHANGED};
#[cfg_attr(not(windows), allow(unused_imports))]
pub use runstate::{settle_with, TestState, CHANGED_MAX, HAD_MAX, FILE_READS_PER_ROUND, NOTES_MAX, NOTE_KEEP_SECS};
#[cfg(all(windows, test))]
pub use runstate::CHECKS_MAX;
#[cfg(windows)]
pub use runstate::SavedRuns;
#[cfg_attr(not(windows), allow(unused_imports))]
pub use workflow::of_run as workflow_of;

#[cfg_attr(not(windows), allow(unused_imports))]
pub use pending::{Dropped, Kind, PENDING_KEEP_SECS};

use crate::junit::{Scan, Status};
use pending::Pending;
pub use pending::SlotReport;

struct SameRepository;

#[derive(Default)]
pub struct Settlement {
    pub message: String,
    pub results: Vec<(SlotReport, crate::quarantine::JobResult)>,
}
use workflow::Scope;
pub use view::{history, known, rows, Row};
#[cfg(windows)]
pub use view::Hist;
#[cfg(test)]
use view::wilson;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// Line a slot prints at the end of a job that left test results; the rest of the line is a
/// `Batch` as JSON.
pub const PREFIX: &str = "CIPOOL_TESTS ";
const MAX_FAILED: usize = 500;
const MAX_PASSED: usize = 4000;
/// Hashes of skipped tests one batch names (they only keep a test from reading as gone).
const MAX_SKIPPED: usize = 2000;
const MAX_NAME: usize = 300;
/// Records kept per repository, and the size of `tests.json` before the oldest are dropped.
const MAX_COMMITS_PER_REPO: usize = 150;
/// For `tests settings`.
pub const MAX_COMMITS: usize = MAX_COMMITS_PER_REPO;
pub const MAX_HEALTH_RECORDS: usize = MAX_HEALTH;
const MAX_STATE_BYTES: usize = 4 * 1024 * 1024;
const MAX_LINE: usize = 400_000;

/// What one job execution said about the commit it checked out.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Batch {
    pub sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<Counts>,
    /// Names of tests that were red, each cut to `MAX_NAME` characters: for showing, not for
    /// telling tests apart.
    pub failed: Vec<String>,
    /// For each of `failed`, the `short_hash` of the whole id. Absent in a line from an earlier
    /// build; then the hash is taken of the (cut) name.
    #[serde(default)]
    pub failed_hashes: Vec<String>,
    /// `short_hash` of the whole id of tests that were green: names are only needed for tests
    /// that turn out red somewhere.
    pub passed: Vec<String>,
    /// Passing test ids and source paths for pull request policy only. Removed before storage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub green: Vec<(String, String)>,
    /// `short_hash` of tests that were skipped and nowhere red or green: they were in the suite.
    #[serde(default)]
    pub skipped: Vec<String>,
    /// For each of `failed`, the test's `file` from the report ("" when it has none). Absent in a
    /// line from an earlier build.
    #[serde(default)]
    pub failed_files: Vec<String>,
    /// For each of `failed`, the first failure message of its report, "" when it has none (cut to
    /// `junit::MAX_MESSAGE`; `failnote::MAX_MSG_TOTAL` in all). Absent in a line from an earlier build.
    #[serde(default)]
    pub failed_msgs: Vec<String>,
    /// XML files that open like a JUnit report but lie where nothing reads them (`result_paths`).
    #[serde(default)]
    pub unread: Vec<String>,
    /// What the checkout's `.ci-pool/tests.toml` says (`repofile`): jobs and tests not to run again
    /// for, and the job's name in the history.
    #[serde(default)]
    pub optout_jobs: Vec<String>,
    #[serde(default)]
    pub optout_tests: Vec<String>,
    #[serde(default)]
    pub job: String,
    /// What the slot could not read of its own settings (the config's `result_paths`, the
    /// checkout's file): `doctor` says it.
    #[serde(default)]
    pub problem: String,
    pub files: usize,
    pub refused: usize,
    /// More tests than the bounds allow: the rest were not recorded.
    pub cut: bool,
}

impl Batch {
    fn failures(&self) -> impl Iterator<Item = (&String, String)> {
        self.failed.iter().enumerate().map(|(i, name)| {
            let hash = match self.failed_hashes.get(i) {
                Some(h) => h.clone(),
                None => short_hash(name), // Old slot lines have no hashes.
            };
            (name, hash)
        })
    }

    fn complete(&self) -> bool {
        !self.cut && self.refused == 0 && self.unread.is_empty() && self.problem.is_empty()
            && self.failures().all(|(name, hash)| short_hash(name) == hash)
    }
}

/// First 8 hex digits of the SHA-256 of a test id. Of the whole id: two ids that share their
/// first `MAX_NAME` characters are two tests.
pub fn short_hash(name: &str) -> String {
    crate::sha::sha256_hex(name.as_bytes())[..8].to_string()
}

fn is_short_hash(h: &str) -> bool {
    h.len() == 8 && h.bytes().all(|c| c.is_ascii_hexdigit())
}

pub(crate) fn is_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|c| c.is_ascii_hexdigit())
}

/// The commit a checkout is on, read from `.git/HEAD` without running git.
pub fn head_sha(checkout: &Path) -> Option<String> {
    let git = checkout.join(".git");
    if !git.is_dir() {
        return None;
    }
    let head = std::fs::read_to_string(git.join("HEAD")).ok()?;
    let head = head.trim();
    if is_sha(head) {
        return Some(head.to_ascii_lowercase());
    }
    let r = head.strip_prefix("ref: ")?.trim();
    if r.contains("..") || r.starts_with('/') {
        return None;
    }
    if let Ok(s) = std::fs::read_to_string(git.join(r)) {
        if is_sha(s.trim()) {
            return Some(s.trim().to_ascii_lowercase());
        }
    }
    std::fs::read_to_string(git.join("packed-refs")).ok()?.lines().find_map(|l| {
        let (sha, name) = l.split_once(' ')?;
        (name == r && is_sha(sha)).then(|| sha.to_ascii_lowercase())
    })
}

/// Folds a scan into one batch. A name that failed in one file and passed in another, with no
/// rerun, is red: a duplicated name in a job is not evidence of flakiness.
pub fn batch_of(sha: &str, scan: &Scan) -> Batch {
    // (hard failure seen, pass seen, rerun-then-pass seen)
    let mut by: BTreeMap<&str, (bool, bool, bool, bool)> = BTreeMap::new();
    for c in &scan.cases {
        let e = by.entry(c.id.as_str()).or_default();
        match c.status {
            Status::Failed => e.0 = true,
            Status::Passed => {
                e.1 = true;
                e.2 |= c.retries > 0;
            }
            Status::Skipped => e.3 = true,
        }
    }
    let mut b = Batch { sha: sha.to_string(), files: scan.files, refused: scan.refused.len(), cut: scan.cut, ..Batch::default() };
    let files: BTreeMap<&str, &str> = scan.cases.iter().filter(|c| !c.file.is_empty()).map(|c| (c.id.as_str(), c.file.as_str())).collect();
    let said: BTreeMap<&str, &str> = scan.cases.iter().rev().filter(|c| c.status == Status::Failed && !c.msg.is_empty()).map(|c| (c.id.as_str(), c.msg.as_str())).collect();
    let mut skipped: Vec<&str> = Vec::new();
    for (id, (fail, pass, retried, skip)) in by {
        if skip && !fail && !pass {
            skipped.push(id);
        }
        if fail || retried {
            if b.failed.len() < MAX_FAILED {
                b.failed.push(id.chars().take(MAX_NAME).collect());
                b.failed_hashes.push(short_hash(id));
                b.failed_files.push(files.get(id).copied().unwrap_or("").to_string());
                b.failed_msgs.push(said.get(id).copied().unwrap_or("").to_string());
            } else {
                b.cut = true;
            }
        }
        if pass && (!fail || retried) {
            if b.passed.len() < MAX_PASSED {
                b.passed.push(short_hash(id));
            } else {
                b.cut = true;
            }
        }
    }
    b.failed_msgs = failnote::bounded(std::mem::take(&mut b.failed_msgs));
    b.skipped = pick_skipped(&skipped, sha, &mut b.cut);
    b.unread = scan.unread.clone();
    b.counts = Some(Counts { passed: b.passed.len(), failed: b.failed_hashes.iter().filter(|h| !b.passed.contains(h)).count(), skipped: b.skipped.len() });
    b
}

/// The skipped tests to name: all of them up to `MAX_SKIPPED`; past it a window of that size
/// that starts at a place the commit decides, so it is not always the same tail that is left out,
/// and `cut` is set.
fn pick_skipped(skipped: &[&str], sha: &str, cut: &mut bool) -> Vec<String> {
    if skipped.len() <= MAX_SKIPPED {
        return skipped.iter().map(|id| short_hash(id)).collect();
    }
    *cut = true;
    let start = usize::from_str_radix(&short_hash(sha), 16).unwrap_or(0) % skipped.len();
    (0..MAX_SKIPPED).map(|i| short_hash(skipped[(start + i) % skipped.len()])).collect()
}

#[derive(Serialize, Deserialize, Default, Debug)]
struct Commit {
    repo: String,
    job: String,
    sha: String,
    at: u64,
    /// hash -> [red, green]: executions of the job on this commit in which the test was each.
    tests: BTreeMap<String, [u32; 2]>,
    /// hash -> name, for tests that were red at least once.
    names: BTreeMap<String, String>,
    /// The workflow run, branch and pull request it ran for, once GitHub was asked (a commit
    /// recorded before that has none). `tracked`: on a branch whose runs count toward health.
    /// The workflow file of the run; empty in a record made before it was known.
    #[serde(default)]
    workflow: String,
    #[serde(default)]
    run: u64,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    pr: u64,
    #[serde(default)]
    tracked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    green: Option<green::Series>,
}

/// What GitHub says about a workflow run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunInfo {
    pub branch: String,
    pub head_sha: String,
    pub pr: u64,
    /// Its code came from a fork. Such results never enter the history.
    pub fork: bool,
    /// The branch is one whose runs count toward a test's health.
    pub tracked: bool,
    /// The workflow file the run belongs to (see `workflow`); empty when not known.
    pub workflow: String,
    /// `[tests] prevent_off` names the repository: no call-outs on its pull requests.
    pub no_prevention: bool,
    /// `[tests] off` names the repository: its results are not accepted, not read into the history.
    pub off: bool,
    /// `[tests] seen_per_repo`: entries the repository's table of known tests may hold (0: the default).
    pub seen_cap: usize,
}

/// A test new in a pull request (never seen on a tracked branch) that passed and failed on one
/// commit of it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Callout {
    pub repo: String,
    pub head_sha: String,
    pub test: String,
    pub at: u64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Metrics {
    /// Flaky tests found in a pull request before it landed.
    pub caught: u32,
    /// Tests seen in pull requests that no tracked branch had.
    pub new_tests: u32,
    /// Job seconds spent on runs the pool ran again because only flaky tests were red, and how
    /// many runs that was (failures quarantine kept off the change's account).
    pub rerun_secs: u64,
    #[serde(default)]
    pub excused: u32,
    /// Times a run was set aside as too broken to count (see `[tests] mass_red`).
    pub mass: u32,
    /// Results refused (not JUnit, too large, cut short) and the last time.
    pub refused: u32,
    pub refused_at: u64,
    /// `[when, job seconds]` of recent reruns, for the daily budget.
    #[serde(default)]
    pub spent: Vec<[u64; 2]>,
    /// `[day, job seconds]` of the jobs that left results, last `JOB_DAYS` days: what a day of
    /// the repository's jobs typically costs.
    #[serde(default)]
    pub job_days: Vec<[u64; 2]>,
    /// Results that hit a bound (some tests were not recorded), and the last time.
    #[serde(default)]
    pub cut: u32,
    #[serde(default)]
    pub cut_at: u64,
    /// Results with a report where nothing reads it, the last such path and when.
    #[serde(default)]
    pub unread: u32,
    #[serde(default)]
    pub unread_path: String,
    #[serde(default)]
    pub unread_at: u64,
    /// Things the pool does for test results that failed, by kind (`Ledger::fault`).
    #[serde(default)]
    pub faults: BTreeMap<String, jobtime::Fault>,
}

mod requests;

#[derive(Serialize, Deserialize, Default, Debug)]
pub struct Ledger {
    commits: Vec<Commit>,
    #[serde(default)]
    claims: Vec<requests::Claim>,
    #[serde(default)]
    pending: Vec<Pending>,
    /// `repo \t branch \t job \t hash` -> what the test's runs say about it. Only tests that
    /// failed on a tracked branch are here; the rest are healthy.
    #[serde(default)]
    health: BTreeMap<String, crate::testhealth::Health>,
    /// `repo \t branch \t job` -> when the job last reported (for dormancy).
    #[serde(default)]
    jobs: BTreeMap<String, u64>,
    #[serde(default)]
    callouts: Vec<Callout>,
    /// What tracked runs named their jobs, for the pull requests' runs of the same jobs.
    #[serde(default)]
    pins: pins::Pins,
    /// The last failure message of each test that failed on a tracked branch (`failnote`).
    #[serde(default)]
    failnotes: Vec<failnote::FailNote>,
    /// What tracked branches know about each test, one table for each repository on its own cap,
    /// each in a file of its own (`seen`), not in `tests.json`.
    #[serde(skip)]
    seen: BTreeMap<String, seen::Table>,
    /// Table files that did not read and were set aside as `<file>.bad`: kept for `doctor` until
    /// the repository's table has learned again (`seen::LEARN_SECS`) or the file is deleted.
    #[serde(default)]
    seen_bad: BTreeMap<String, seen::Bad>,
    /// The table `tests.json` held before there was one for each repository: read, moved into
    /// `seen` once (`adopt_seen`) and never written again.
    #[serde(default, rename = "seen", skip_serializing)]
    legacy_seen: BTreeMap<String, seen::Legacy>,
    #[serde(default)]
    metrics: BTreeMap<String, Metrics>,
    /// Waiting results that were dropped (see `pending`).
    #[serde(default)]
    dropped: Dropped,
    /// Set when the file did not read at start (see `keep`).
    #[serde(default)]
    recovered: Option<Recovery>,
    /// Records moved to a workflow's key in the pass under way (not kept).
    #[serde(skip)]
    migrated: usize,
    /// The old table of `tests.json` was moved into the files of the tables: `tests.json` is
    /// written again without it.
    #[serde(skip)]
    seen_adopted: bool,
}

const MAX_HEALTH: usize = 3000;
/// Health records one pass (`settle_run`) may move from the legacy key to a workflow's key.
const MIGRATE_PER_PASS: usize = 2000;
const MAX_CALLOUTS: usize = 200;
/// Largest `tests.json` this module lets itself write: commits (`MAX_STATE_BYTES`), health,
/// results waiting for GitHub's answer and call-outs together.
pub const STATE_CAP: usize = 6 * 1024 * 1024;

impl Ledger {
    #[cfg(test)]
    fn commits(&self) -> usize {
        self.commits.len()
    }

    /// Adds what one job execution said. Drops the oldest records past the bounds.
    #[cfg(test)]
    pub fn record(&mut self, repo: &str, job: &str, b: &Batch, at: u64) {
        self.record_in(repo, job, "", b, at);
    }

    /// `record` for a job of `workflow`: two workflows that run a job of one name on one commit
    /// are two records, not one test that passed and failed.
    pub fn record_in(&mut self, repo: &str, job: &str, workflow: &str, b: &Batch, at: u64) {
        let scope = Scope::new(repo, "", workflow, job);
        let i = match self.commits.iter().position(|c| scope.holds(&c.repo, &c.job, &c.workflow) && c.sha == b.sha) {
            Some(i) => i,
            None => {
                self.commits.push(Commit { repo: repo.into(), job: job.into(), workflow: workflow.into(), sha: b.sha.clone(), ..Commit::default() });
                self.commits.len() - 1
            }
        };
        let c = &mut self.commits[i];
        c.at = at;
        for (name, h) in b.failures() {
            c.names.insert(h.clone(), name.clone());
            c.tests.entry(h).or_default()[0] += 1;
        }
        for h in b.passed.iter().filter(|h| is_short_hash(h)) {
            c.tests.entry(h.clone()).or_default()[1] += 1;
        }
        self.trim();
    }

    /// `add_pending_with` for a run of unknown kind and a bound that never binds.
    #[cfg(test)]
    pub(crate) fn add_pending(&mut self, repo: &str, job: &str, run: u64, batch: Batch, at: u64) {
        self.add_pending_with(repo, job, run, batch, at, Kind::Branch, usize::MAX);
    }

    pub fn note_refused(&mut self, repo: &str, n: usize, at: u64) {
        if n > 0 {
            let m = self.metrics.entry(repo.into()).or_default();
            m.refused += n as u32;
            m.refused_at = at;
        }
    }

    /// Records the results that waited for run `run` of `repo`: into the history, and, when the
    /// run was on a tracked branch, into each test's health; when it was a pull request, finds
    /// the new tests that passed and failed on one commit. A fork's results are dropped.
    /// Only this boundary can turn a pending line into results for policy and history.
    pub fn settle_run(&mut self, repo: &str, run: u64, info: &RunInfo, mass_red: usize) -> Settlement {
        self.migrated = 0;
        let (mine, rest): (Vec<Pending>, Vec<Pending>) = std::mem::take(&mut self.pending).into_iter().partition(|p| p.repo == repo && p.run == run);
        self.pending = rest;
        if mine.is_empty() {
            return Settlement::default();
        }
        if info.off {
            return Settlement { message: format!("tests repo={repo} run={run}: [tests] off names this repository, {} result(s) not recorded (take it out of off to record them)", mine.len()), results: Vec::new() };
        }
        if info.fork {
            return Settlement { message: format!("tests repo={repo} run={run}: from a fork, {} result(s) not recorded", mine.len()), results: Vec::new() };
        }
        let (mut folded, mut caught) = (0, 0);
        let owner = SameRepository;
        let mut results = Vec::with_capacity(mine.len());
        let mut mine: Vec<_> = mine.into_iter().filter_map(|item| {
            let at = item.at;
            let (mut p, slot) = match item.open(&owner) {
                Ok(pair) => pair,
                Err(e) => {
                    self.fault(repo, "test-results", &e, at);
                    return None;
                }
            };
            let h = describe(self, repo, &p.job, &mut p.batch, at);
            if !slot.runner.is_empty() {
                self.job_time(repo, slot.seconds, at);
                let key = if info.tracked && !h.job.is_empty() { h.job } else { p.job.clone() };
                let github = (key != p.job).then(|| p.job.clone());
                let job = crate::quarantine::JobResult { key, github, red: h.red, green: h.green, passed: h.passed, complete: slot.exited && h.complete, outside: false, secs: slot.seconds, files: h.red_files, optout_jobs: h.optout_jobs, optout_tests: h.optout_tests };
                results.push((slot, job));
            }
            Some(p)
        }).collect();
        mine.sort_by_key(|p| p.at);
        for p in &mut mine {
            p.batch.sha.clone_from(&info.head_sha);
            if info.tracked {
                let name = repofile::pinned_name(&p.batch.job, &p.job);
                self.pins.learn(repo, &info.workflow, &p.job, &name, p.at);
                p.job = name;
            }
        }
        // All of the run's results go into the history first: whether a test also passed on the
        // commit it failed on does not depend on which job reported first.
        for p in &mine {
            self.record_in(repo, &p.job, &info.workflow, &p.batch, p.at);
            let scope = Scope::new(repo, &info.branch, &info.workflow, &p.job);
            if let Some(c) = self.commits.iter_mut().find(|c| scope.holds(&c.repo, &c.job, &c.workflow) && c.sha == p.batch.sha) {
                c.run = run;
                c.branch = info.branch.clone();
                c.pr = info.pr;
                c.tracked |= info.tracked;
            }
        }
        for p in &mine {
            if info.tracked {
                let hashes: Vec<String> = p.batch.failures().map(|(_, h)| h).collect();
                if !p.batch.cut && p.batch.refused == 0 && p.batch.unread.is_empty() {
                    self.note_seen(repo, &info.workflow, &info.branch, &p.job, &p.batch.sha, &hashes, &p.batch.passed, p.at, info.seen_cap);
                }
                self.note_failures(repo, &p.job, &info.branch, run, &p.batch, p.at);
                folded += self.fold(repo, p, info, mass_red);
            } else if !info.no_prevention {
                caught += self.prevent(repo, p, info);
            }
        }
        self.trim_health();
        Settlement { message: format!("tests repo={repo} run={run} branch={} tracked={} folded={folded} caught={caught}", info.branch, info.tracked), results }
    }

    fn commit_counts(&self, scope: &Scope, sha: &str, h: &str) -> [u32; 2] {
        self.commits.iter().find(|c| scope.holds(&c.repo, &c.job, &c.workflow) && c.sha == sha).and_then(|c| c.tests.get(h).copied()).unwrap_or([0, 0])
    }

    /// The key of test `h`'s health in `scope`. The first result with a workflow finds the test's
    /// record under the legacy key and moves it here, history kept; `None` when this pass has
    /// moved `MIGRATE_PER_PASS` records already (the result is left for a later pass to place).
    fn health_key_for(&mut self, scope: &Scope, h: &str) -> Option<String> {
        let key = scope.health_key(h);
        if scope.workflow.is_empty() || self.health.contains_key(&key) {
            return Some(key);
        }
        let old = scope.legacy().health_key(h);
        if !self.health.contains_key(&old) {
            return Some(key);
        }
        if self.migrated >= MIGRATE_PER_PASS {
            return None;
        }
        self.migrated += 1;
        let e = self.health.remove(&old)?;
        self.health.insert(key.clone(), e);
        Some(key)
    }

    fn fold(&mut self, repo: &str, p: &pending::Opened, info: &RunInfo, mass_red: usize) -> usize {
        use crate::testhealth::{step, Obs, State};
        let b = &p.batch;
        let reported = |h: &str| b.passed.iter().any(|x| x == h);
        let scope = Scope::new(repo, &info.branch, &info.workflow, &p.job);
        let failures: Vec<_> = b.failures().collect();
        let fresh = failures.iter().filter(|(_, h)| self.health.get(&scope.health_key(h)).or_else(|| self.health.get(&scope.legacy().health_key(h))).is_none_or(|e| e.state == State::Healthy)).count();
        let mass = mass_red > 0 && fresh >= mass_red;
        if mass {
            self.metrics.entry(repo.into()).or_default().mass += 1;
        }
        let last = self.jobs.entry(scope.job_key()).or_insert(0);
        *last = (*last).max(p.at);
        let mut n = 0;
        for &(name, ref h) in &failures {
            let Some(key) = self.health_key_for(&scope, h) else { continue };
            if mass && self.health.get(&key).map(|e| e.state == State::Healthy).unwrap_or(true) {
                continue;
            }
            let [_, green] = self.commit_counts(&scope, &b.sha, h);
            let e = self.health.entry(key).or_default();
            if e.runs == 0 {
                e.shown = "healthy".into();
            }
            e.name = name.clone();
            step(e, &b.sha, p.at, Obs::Fail { mixed: green > 0, reported: reported(h) });
            n += 1;
        }
        for h in &b.passed {
            if failures.iter().any(|(_, red)| red == h) {
                continue;
            }
            let [red, _] = self.commit_counts(&scope, &b.sha, h);
            let Some(key) = self.health_key_for(&scope, h) else { continue };
            if let Some(e) = self.health.get_mut(&key) {
                step(e, &b.sha, p.at, Obs::Pass { mixed: red > 0 });
                n += 1;
            }
        }
        for h in &b.skipped {
            let Some(key) = self.health_key_for(&scope, h) else { continue };
            if let Some(e) = self.health.get_mut(&key) {
                crate::testhealth::skipped(e, p.at);
            }
        }
        n
    }

    /// A pull request's results: count the tests no tracked branch has seen, and call out the
    /// ones among them that passed and failed on the same commit (the runner's own retry
    /// counts). Returns how many were called out.
    fn prevent(&mut self, repo: &str, p: &pending::Opened, info: &RunInfo) -> usize {
        let b = &p.batch;
        let history = self.history_job(repo, &info.workflow, &p.job);
        let mut new_hashes: Vec<String> = b.failures().map(|(_, h)| h).chain(b.passed.iter().cloned()).filter(|h| self.seen_state(repo, &info.workflow, &history, "", h) == seen::Known::New).collect();
        new_hashes.sort();
        new_hashes.dedup();
        let known: std::collections::HashSet<String> = self.callouts.iter().filter(|c| c.repo == repo && c.head_sha == info.head_sha).map(|c| short_hash(&c.test)).collect();
        let mut out = Vec::new();
        let scope = Scope::new(repo, &info.branch, &info.workflow, &p.job);
        if let Some(c) = self.commits.iter().find(|c| scope.holds(&c.repo, &c.job, &c.workflow) && c.sha == b.sha) {
            for h in new_hashes.iter().filter(|h| !known.contains(*h)) {
                if let Some(name) = c.names.get(h).filter(|_| c.tests.get(h).is_some_and(|[red, green]| *red > 0 && *green > 0)) {
                    out.push(Callout { repo: repo.into(), head_sha: info.head_sha.clone(), test: name.clone(), at: p.at });
                }
            }
        }
        let m = self.metrics.entry(repo.into()).or_default();
        m.new_tests += new_hashes.len() as u32;
        m.caught += out.len() as u32;
        let n = out.len();
        self.callouts.extend(out);
        let over = self.callouts.len().saturating_sub(MAX_CALLOUTS);
        self.callouts.drain(..over);
        n
    }

    /// The name tracked runs gave `job` of `workflow` in the history; `job` itself when they gave none.
    pub fn history_job(&self, repo: &str, workflow: &str, job: &str) -> String {
        self.pins.get(repo, workflow, job).unwrap_or(job).to_string()
    }

    /// Tests called out for the pull request whose head is `head_sha`.
    pub fn callouts_for(&self, repo: &str, head_sha: &str) -> Vec<String> {
        self.callouts.iter().filter(|c| c.repo == repo && c.head_sha == head_sha).map(|c| c.test.clone()).collect()
    }
}

pub use pending::Counts;
use pending::Handed;

/// Tests can supply a known local checkout without the supervisor's GitHub lookup.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn hand_over(l: &mut Ledger, repo: &str, job: &str, run: u64, outside: bool, line: &str, at: u64, kind: Kind, pending_cap: usize) -> Result<Handed, String> {
    if outside {
        return Ok(Handed { msg: "outside code, not recorded".into(), ..Handed::default() });
    }
    if run != 0 {
        l.stage(repo, job, run, line.into(), SlotReport::default(), at, kind, pending_cap)?;
        return Ok(Handed::default());
    }
    if line.len() > MAX_LINE {
        return Err("test results line over the size bound".into());
    }
    let mut b: Batch = serde_json::from_str(line).map_err(|e| format!("test results line: {e}"))?;
    if !is_sha(&b.sha) {
        return Err("test results line: not a commit".into());
    }
    let result = describe(l, repo, job, &mut b, at);
    l.record(repo, if result.job.is_empty() { job } else { &result.job }, &b, at);
    Ok(result)
}

fn describe(l: &mut Ledger, repo: &str, job: &str, b: &mut Batch, at: u64) -> Handed {
    let reds: Vec<(usize, &String)> = b.failures().enumerate().filter_map(|(i, (n, h))| (!b.passed.contains(&h)).then_some((i, n))).collect();
    let red: Vec<String> = reds.iter().map(|(_, n)| (*n).clone()).collect();
    let red_files: Vec<String> = reds.iter().map(|(i, _)| b.failed_files.get(*i).cloned().unwrap_or_default()).collect();
    let msg = format!("tests repo={repo} job={job} sha={} red={} green={} files={} refused={}{}", &b.sha[..12], b.failed.len(), b.passed.len(), b.files, b.refused, if b.cut { " cut" } else { "" });
    let complete = b.complete();
    let counts = Counts { passed: b.passed.len(), failed: red.len(), skipped: b.skipped.len() };
    let (pinned, optout_jobs, optout_tests) = (b.job.clone(), b.optout_jobs.clone(), b.optout_tests.clone());
    if !b.problem.is_empty() {
        l.fault(repo, "slot-config", &b.problem, at);
    }
    // The name the checkout pins is only said (`Handed::job`): the history is keyed by it when the run
    // turns out to be on a tracked branch (`settle_run`), not before.
    let pinned = if pinned.is_empty() { pinned } else { repofile::pinned_name(&pinned, job) };
    l.note_refused(repo, b.refused, at);
    l.note_cut_and_unread(repo, b.cut, b.unread.first(), at);
    let green = std::mem::take(&mut b.green);
    let passed = b.passed.clone();
    Handed { msg, counts, red, red_files, green, passed, complete, optout_jobs, optout_tests, job: pinned }
}

#[derive(Debug, PartialEq)]
pub struct Flaky {
    pub repo: String,
    pub test: String,
    /// Records (commit, job) on which the test was both red and green.
    pub commits: u32,
    pub red: u32,
    pub green: u32,
    pub last_at: u64,
    pub last_sha: String,
}

/// Tests that were red and green on the same commit (and job), most commits first.
pub fn judge(l: &Ledger) -> Vec<Flaky> {
    let mut out: BTreeMap<(String, String), Flaky> = BTreeMap::new();
    for c in &l.commits {
        for (h, [red, green]) in &c.tests {
            if *red == 0 || *green == 0 {
                continue;
            }
            let Some(name) = c.names.get(h) else { continue };
            let f = out.entry((c.repo.clone(), name.clone())).or_insert_with(|| Flaky { repo: c.repo.clone(), test: name.clone(), commits: 0, red: 0, green: 0, last_at: 0, last_sha: String::new() });
            f.commits += 1;
            f.red += red;
            f.green += green;
            if c.at >= f.last_at {
                f.last_at = c.at;
                f.last_sha = c.sha.clone();
            }
        }
    }
    let mut v: Vec<Flaky> = out.into_values().collect();
    v.sort_by(|a, b| b.commits.cmp(&a.commits).then(b.last_at.cmp(&a.last_at)).then(a.test.cmp(&b.test)));
    v
}

impl Ledger {
    #[cfg(test)]
    fn metrics_of(&self, repo: &str) -> Metrics {
        self.metrics.get(repo).cloned().unwrap_or_default()
    }

    pub fn repos_with_reruns(&self) -> Vec<String> {
        self.metrics.iter().filter(|(_, m)| m.excused > 0).map(|(r, _)| r.clone()).collect()
    }

    pub fn excused_runs(&self, repo: &str) -> u32 {
        self.metrics.get(repo).map(|m| m.excused).unwrap_or(0)
    }

    pub fn rerun_secs(&self, repo: &str) -> u64 {
        self.metrics.get(repo).map(|m| m.rerun_secs).unwrap_or(0)
    }

    pub fn commit_total(&self) -> usize {
        self.commits.len()
    }

    pub fn health_total(&self) -> usize {
        self.health.len()
    }
}

/// The report's part about health: what reads flaky or broken now, what the pool did about
/// failures on flaky tests, and what it found in pull requests.
pub fn health_section(l: &Ledger, now: u64) -> String {
    let rows: Vec<Row> = rows(l, now).into_iter().filter(|r| matches!(r.health, crate::testhealth::View::Flaky | crate::testhealth::View::Broken)).collect();
    let m: Metrics = l.metrics.values().fold(Metrics::default(), |mut a, b| {
        a.caught += b.caught;
        a.new_tests += b.new_tests;
        a.rerun_secs += b.rerun_secs;
        a.excused += b.excused;
        a.mass += b.mass;
        a.refused += b.refused;
        a
    });
    if rows.is_empty() && m == Metrics::default() {
        return String::new();
    }
    let cell = md_cell;
    let hist = history(l);
    let mut s = String::from("\n## 测试健康\n\n只在默认分支（和 `[tests] branches`）上判；同一测试在不同分支和任务各有各的状态。\n\n");
    if rows.is_empty() {
        s.push_str("现在没有 flaky 或 broken 的测试。\n");
    } else {
        s.push_str("| 仓库 | 分支 | 任务 | 测试 | 状态 | 失败率（保留记录） | 依据 |\n|---|---|---|---|---|---|---|\n");
        for r in rows.iter().take(40) {
            let rate = hist.iter().find(|h| h.repo == r.repo && h.test == r.test).map(|h| h.words()).unwrap_or_else(|| "-".into());
            s.push_str(&format!("| {} | {} | {} | {} | {} | {} | {} |\n", cell(&r.repo), cell(&r.branch), cell(&r.job), cell(&r.test), r.health.word(), rate, r.confidence));
        }
        if rows.len() > 40 {
            s.push_str(&format!("\n另有 {} 个未列出（`ci-pool tests`）。\n", rows.len() - 40));
        }
    }
    s.push_str(&format!("\n因只红了隔离或已知 flaky 的测试而重跑的运行：{} 次，花掉任务时间 {} 分钟；在 PR 里抓到的 flaky 新测试：{}；PR 里见到的新测试：{}；因一次大面积变红而不计入的运行：{}；被拒的结果文件：{}。\n", m.excused, m.rerun_secs / 60, m.caught, m.new_tests, m.mass, m.refused));
    s
}

/// `owner/name`: two parts, no spaces.
fn is_repo_name(r: &str) -> bool {
    r.split_once('/').is_some_and(|(o, n)| !o.is_empty() && !n.is_empty() && !n.contains('/') && !r.contains(char::is_whitespace))
}

pub fn section(l: &Ledger) -> String {
    if l.commits.is_empty() {
        return String::new();
    }
    let cell = md_cell;
    let flaky = judge(l);
    let mut s = String::from("\n## 不稳定的测试\n\n");
    if flaky.is_empty() {
        s.push_str(&format!("读过 {} 条（仓库、任务、提交）的测试结果，没有发现同一提交上既红又绿的测试。\n", l.commits.len()));
        return s;
    }
    s.push_str("同一仓库、同一任务、同一提交上既失败过又通过过的测试（不同矩阵分支不互相比较）：\n\n| 仓库 | 测试 | 涉及提交数 | 红 | 绿 | 最近一次 |\n|---|---|---|---|---|---|\n");
    for f in flaky.iter().take(50) {
        s.push_str(&format!("| {} | {} | {} | {} | {} | {} {} |\n", cell(&f.repo), cell(&f.test), f.commits, f.red, f.green, crate::util::fmt_iso(f.last_at), &f.last_sha[..f.last_sha.len().min(10)]));
    }
    if flaky.len() > 50 {
        s.push_str(&format!("\n另有 {} 个未列出。\n", flaky.len() - 50));
    }
    s
}

#[cfg(test)]
mod tests {
    use std::time::{Instant, SystemTime};
    use super::*;
    use crate::junit::{Case, Scan};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn case(id: &str, status: Status, retries: u32) -> Case {
        Case { id: id.into(), secs: 0.0, status, retries, file: String::new(), msg: String::new() }
    }

    fn scan(cases: Vec<Case>) -> Scan {
        Scan { cases, files: 1, ..Scan::default() }
    }

    #[test]
    fn batch_folds_duplicates_to_red_and_a_rerun_pass_to_both() {
        let b = batch_of(
            SHA,
            &scan(vec![
                case("a", Status::Passed, 0),
                case("dup", Status::Passed, 0),
                case("dup", Status::Failed, 0),
                case("wobbly", Status::Passed, 2),
                case("skip", Status::Skipped, 0),
            ]),
        );
        assert_eq!(b.failed, ["dup", "wobbly"]);
        assert_eq!(b.passed, [short_hash("a"), short_hash("wobbly")]);
        assert_eq!(b.skipped, [short_hash("skip")], "a skipped test is named apart, and only when it was neither red nor green");
    }

    #[test]
    fn a_test_the_job_only_skips_does_not_read_as_gone_after_a_week() {
        let mut l = Ledger::default();
        let main = RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, ..RunInfo::default() };
        l.add_pending("o/r", "t", 1, batch_of(SHA, &scan(vec![case("a::t", Status::Failed, 0), case("b::t", Status::Failed, 0)])), 1_000);
        l.settle_run("o/r", 1, &main, 20);
        let week = 1_000 + 20 * 86_400;
        let sha2 = "2".repeat(40);
        // Later runs: `a::t` is skipped, `b::t` is not in the suite at all, and some other test ran.
        l.add_pending("o/r", "t", 2, batch_of(&sha2, &scan(vec![case("a::t", Status::Skipped, 0), case("c::t", Status::Passed, 0)])), week);
        l.settle_run("o/r", 2, &RunInfo { head_sha: sha2, ..main.clone() }, 20);
        let view = |t: &str| rows(&l, week).into_iter().find(|r| r.test == t).unwrap().health;
        assert_eq!(view("a::t"), crate::testhealth::View::Broken, "skipped is in the suite");
        assert_eq!(view("b::t"), crate::testhealth::View::Dormant, "absent for 20 days is gone");
    }

    #[test]
    fn two_workflows_with_a_job_of_one_name_keep_separate_histories() {
        let mut l = Ledger::default();
        let on = |wf: &str, run| (RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, workflow: wf.into(), ..RunInfo::default() }, run);
        let (a, ra) = on("a.yml", 1);
        let (b, rb) = on("b.yml", 2);
        l.add_pending("o/r", "test", ra, batch_of(SHA, &scan(vec![case("t::x", Status::Failed, 0)])), 10);
        l.settle_run("o/r", ra, &a, 20);
        l.add_pending("o/r", "test", rb, batch_of(SHA, &scan(vec![case("t::x", Status::Passed, 0)])), 20);
        l.settle_run("o/r", rb, &b, 20);
        let r = rows(&l, 100);
        assert_eq!(r.len(), 1, "the pass in b.yml is not a pass of the failing test in a.yml");
        assert_eq!((r[0].workflow.as_str(), r[0].runs), ("a.yml", 1));
        assert_eq!(known(&l, "o/r", "test", "a.yml", "t::x", 100).len(), 1);
        assert!(known(&l, "o/r", "test", "b.yml", "t::x", 100).is_empty(), "b.yml has no history of it");
        assert!(known(&l, "o/r", "test", "", "t::x", 100).is_empty(), "a record with no workflow is not a.yml's");
    }

    fn settle(l: &mut Ledger, run: u64, wf: &str, sha: &str, cases: Vec<Case>, at: u64) {
        let info = RunInfo { branch: "main".into(), head_sha: sha.into(), tracked: true, workflow: wf.into(), ..RunInfo::default() };
        l.add_pending("o/r", "test", run, batch_of(sha, &scan(cases)), at);
        l.settle_run("o/r", run, &info, 20);
    }

    #[test]
    fn two_workflows_running_a_job_of_one_name_on_one_commit_are_not_one_flaky_test() {
        let mut l = Ledger::default();
        settle(&mut l, 1, "a.yml", SHA, vec![case("t::x", Status::Passed, 0)], 10);
        settle(&mut l, 2, "b.yml", SHA, vec![case("t::x", Status::Failed, 0)], 20);
        assert!(judge(&l).is_empty(), "a pass in a.yml and a fail in b.yml is no evidence of flakiness");
        let r = rows(&l, 30);
        assert_eq!((r.len(), r[0].workflow.as_str(), r[0].health), (1, "b.yml", crate::testhealth::View::Broken));
        assert_eq!(l.commits(), 2, "one record of the commit per workflow");
    }

    fn legacy_broken(l: &mut Ledger) {
        settle(l, 1, "", SHA, vec![case("t::x", Status::Failed, 0)], 10);
        assert_eq!(rows(l, 20)[0].workflow, "");
    }

    #[test]
    fn a_record_from_before_workflows_moves_once_to_the_first_workflow_that_reports_and_heals_there() {
        let mut l = Ledger::default();
        legacy_broken(&mut l);
        assert!(known(&l, "o/r", "test", "a.yml", "t::x", 20).is_empty(), "the old record excuses nothing in a workflow by itself");
        for (i, c) in ["1", "2", "3"].iter().enumerate() {
            settle(&mut l, 10 + i as u64, "a.yml", &c.repeat(40), vec![case("t::x", Status::Passed, 0)], 100 + i as u64);
        }
        let r = rows(&l, 200);
        assert_eq!((r.len(), r[0].workflow.as_str(), r[0].health, r[0].fails, r[0].runs), (1, "a.yml", crate::testhealth::View::Healthy, 1, 4), "history kept, three clean passes heal it, the count did not double");
        assert!(l.health.keys().all(|k| k.ends_with("a.yml")));
    }

    #[test]
    fn upgrade_with_two_workflows_the_first_takes_the_old_record_and_the_other_starts_clean() {
        let mut l = Ledger::default();
        legacy_broken(&mut l);
        settle(&mut l, 2, "a.yml", &"1".repeat(40), vec![case("t::x", Status::Passed, 0)], 100);
        settle(&mut l, 3, "b.yml", &"2".repeat(40), vec![case("t::x", Status::Passed, 0)], 110);
        assert_eq!(l.health_total(), 1, "b.yml has no record of its own to pass");
        settle(&mut l, 4, "b.yml", &"3".repeat(40), vec![case("t::x", Status::Failed, 0)], 120);
        assert_eq!(l.health_total(), 2);
        let r = rows(&l, 200);
        let of = |w: &str| r.iter().find(|r| r.workflow == w).unwrap();
        assert_eq!((of("a.yml").runs, of("b.yml").runs), (2, 1));
        assert_eq!(known(&l, "o/r", "test", "b.yml", "t::x", 200).len(), 1);
    }

    #[test]
    fn migration_moves_no_more_records_than_one_pass_may() {
        let mut l = Ledger::default();
        let cases: Vec<Case> = (0..MIGRATE_PER_PASS + 5).map(|i| case(&format!("t{i}"), Status::Failed, 0)).collect();
        let main = RunInfo { branch: "main".into(), head_sha: "9".repeat(40), tracked: true, ..RunInfo::default() };
        l.add_pending("o/r", "test", 1, Batch { failed: cases.iter().take(MAX_FAILED).map(|c| c.id.clone()).collect(), sha: "9".repeat(40), ..Batch::default() }, 10);
        l.settle_run("o/r", 1, &main, 0);
        l.add_pending("o/r", "test", 2, Batch { failed: cases.iter().skip(MAX_FAILED).map(|c| c.id.clone()).collect(), sha: "7".repeat(40), ..Batch::default() }, 11);
        l.settle_run("o/r", 2, &RunInfo { head_sha: "7".repeat(40), ..main.clone() }, 0);
        let before = l.health_total();
        assert_eq!(before, MIGRATE_PER_PASS + 5);
        let passed: Vec<Case> = (0..MIGRATE_PER_PASS + 5).map(|i| case(&format!("t{i}"), Status::Passed, 0)).collect();
        // One pass places every pending result of the run; a result may be 4000 tests but only 2000 move.
        let info = RunInfo { branch: "main".into(), head_sha: "8".repeat(40), tracked: true, workflow: "a.yml".into(), ..RunInfo::default() };
        l.add_pending("o/r", "test", 5, batch_of(&"8".repeat(40), &scan(passed)), 50);
        l.settle_run("o/r", 5, &info, 0);
        assert_eq!(l.health_total(), before, "the count did not double");
        assert_eq!(l.health.keys().filter(|k| k.ends_with("a.yml")).count(), MIGRATE_PER_PASS, "the rest wait for a later pass");
    }

    #[test]
    fn a_file_the_version_before_wrote_loads_and_reads_as_records_of_no_workflow() {
        let old = r#"{"commits":[{"repo":"o/r","job":"test","sha":"abc","at":5,"tests":{"aa":[1,1]},"names":{"aa":"t::x"}}],"health":{}}"#;
        let l: Ledger = serde_json::from_str(old).unwrap();
        assert_eq!(l.commit_total(), 1);
        assert!(l.commits[0].workflow.is_empty());
        // The version before has no `deny_unknown_fields`: it reads a file with workflows and ignores them.
    }

    #[test]
    fn a_repository_in_prevent_off_gets_no_call_out_and_the_others_do() {
        let run = |off: bool| {
            let mut l = Ledger::default();
            let main = RunInfo { branch: "main".into(), head_sha: "9".repeat(40), tracked: true, ..RunInfo::default() };
            l.add_pending("o/r", "t", 2, batch_of(&"9".repeat(40), &scan(vec![case("old::t", Status::Passed, 0)])), 5);
            l.settle_run("o/r", 2, &main, 20);
            let pr = RunInfo { branch: "feature".into(), head_sha: SHA.into(), pr: 5, no_prevention: off, ..RunInfo::default() };
            l.add_pending("o/r", "t", 1, batch_of(SHA, &scan(vec![case("new::t", Status::Passed, 1)])), 10);
            l.settle_run("o/r", 1, &pr, 20);
            l.callouts_for("o/r", SHA)
        };
        assert_eq!(run(false), vec!["new::t".to_string()]);
        assert!(run(true).is_empty());
    }

    #[test]
    fn the_results_of_a_repository_in_off_are_refused_and_the_log_says_which_key_to_change() {
        let run = |off: bool| {
            let mut l = Ledger::default();
            let main = RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, off, ..RunInfo::default() };
            l.add_pending("o/r", "t", 1, batch_of(SHA, &scan(vec![case("a::t", Status::Failed, 0)])), 10);
            let said = l.settle_run("o/r", 1, &main, 20).message;
            (l.commit_total(), l.pending.len(), said)
        };
        assert_eq!(run(false).0, 1, "a repository not in off has its results recorded");
        let (commits, pending, said) = run(true);
        assert_eq!((commits, pending), (0, 0), "nothing recorded, nothing kept waiting");
        assert!(said.contains("[tests] off") && said.contains("1 result"), "{said}");
    }

    #[test]
    fn one_red_after_many_greens_is_a_low_impact_and_few_runs_give_no_tier() {
        let mut l = Ledger::default();
        for i in 0..120u64 {
            settle(&mut l, i + 1, "a.yml", &format!("{:040x}", i + 1), vec![case("t::x", Status::Passed, 0)], 10 + i);
        }
        settle(&mut l, 99, "a.yml", &format!("{:040x}", 99), vec![case("t::x", Status::Failed, 0)], 50);
        let r = rows(&l, 60);
        assert_eq!((r[0].window_red, r[0].window_runs, r[0].impact), (1, 121, "low"), "{:?}", r[0]);
        let mut few = Ledger::default();
        settle(&mut few, 1, "a.yml", &"1".repeat(40), vec![case("t::x", Status::Failed, 0)], 10);
        settle(&mut few, 2, "a.yml", &"2".repeat(40), vec![case("t::x", Status::Passed, 0)], 11);
        assert_eq!(rows(&few, 20)[0].impact, "unknown", "one red of two runs is not 50 percent of anything yet");
    }

    #[test]
    fn past_the_bound_the_skipped_tests_named_are_a_window_that_moves_with_the_commit_and_doctor_says_the_cut() {
        let cases: Vec<Case> = (0..MAX_SKIPPED + 500).map(|i| case(&format!("s::{i}"), Status::Skipped, 0)).collect();
        let (a, b) = (batch_of(&"a".repeat(40), &scan(cases.clone())), batch_of(&"b".repeat(40), &scan(cases)));
        assert!(a.cut && b.cut, "the overflow is flagged");
        assert_eq!((a.skipped.len(), b.skipped.len()), (MAX_SKIPPED, MAX_SKIPPED));
        assert_ne!(a.skipped, b.skipped, "not always the same tail left out");
        let few = batch_of(SHA, &scan((0..10).map(|i| case(&format!("s::{i}"), Status::Skipped, 0)).collect()));
        assert!(!few.cut && few.skipped.len() == 10);
        let mut l = Ledger::default();
        hand_over(&mut l, "o/r", "t", 1, false, &serde_json::to_string(&a).unwrap(), 10, Kind::Branch, 1 << 20).unwrap();
        assert_eq!(l.metrics_of("o/r").cut, 0);
        l.settle_run("o/r", 1, &RunInfo { head_sha: SHA.into(), ..Default::default() }, 20);
        let d = std::env::temp_dir().join(format!("cipool-cut-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        l.save(&d.to_string_lossy(), false).unwrap();
        let said = doctor(&d.to_string_lossy(), &crate::config::Tests::default(), 30);
        assert!(said.iter().any(|(_, w, _)| w.contains("hit a bound")), "{said:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn doctor_names_what_the_pool_failed_to_do_for_test_results_and_a_day_of_budget_used_up() {
        let mut l = Ledger::default();
        let at = 1_800_000_000;
        l.fault("o/r", "changed-files", "status 500", at - 60);
        l.fault("o/r", "check-run", "answered 422", at - 60);
        l.fault("o/r", "check-run", "answered 422", at - 50);
        for i in 0..4 {
            l.fault("o/r", "note", "slot", at - 3 * 86_400 + i);
        }
        l.fault("o/r", "note", "slot", at - 30);
        l.fault("o/old", "check-run", "answered 422", at - 5 * 86_400);
        l.spend("o/r", 4 * 3600 + 60, at - 10);
        l.metrics.get_mut("o/r").unwrap().excused = 1;
        let d = std::env::temp_dir().join(format!("cipool-faults-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        l.save(&d.to_string_lossy(), false).unwrap();
        let said = doctor(&d.to_string_lossy(), &crate::config::Tests::default(), at);
        let text: Vec<&str> = said.iter().map(|x| x.1.as_str()).collect();
        assert!(text.iter().any(|w| w.contains("changed-files failure") && w.contains("status 500")), "{text:?}");
        assert!(text.iter().any(|w| w.contains("2 check-run failure") && w.contains("o/r")) && !text.iter().any(|w| w.contains("o/old")), "only the last day: {text:?}");
        assert!(text.iter().any(|w| w.starts_with("tests: 1 note failure")), "four faults of three days ago are not the last day's, one a half minute ago is: {text:?}");
        assert!(text.iter().any(|w| w.contains("has used its 240 minutes")), "{text:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_reports_property_names_the_job_before_the_one_line_file_and_that_before_the_tests_file() {
        let d = std::env::temp_dir().join(format!("cipool-jobname-line-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".git")).unwrap();
        std::fs::create_dir_all(d.join(".ci-pool")).unwrap();
        std::fs::write(d.join(".git/HEAD"), "0123456789abcdef0123456789abcdef01234567").unwrap();
        std::fs::write(d.join(".ci-pool/tests.toml"), "job = \"from-toml-{matrix}\"\nresult_paths = [\"out/**\"]\n").unwrap();
        std::fs::create_dir_all(d.join("out")).unwrap();
        let report = |prop: &str| format!("<testsuite>{prop}<testcase classname=\"a\" name=\"t\"><failure/></testcase></testsuite>");
        let job_of = |d: &std::path::Path| serde_json::from_str::<Batch>(&batch_line(d, &[], std::time::SystemTime::UNIX_EPOCH, &Globs::default()).unwrap()).unwrap().job;
        std::fs::write(d.join("out/r.xml"), report("")).unwrap();
        assert_eq!(job_of(&d), "from-toml-{matrix}");
        std::fs::write(d.join(".ci-pool/test-job"), "from-file-{matrix}\n").unwrap();
        assert_eq!(job_of(&d), "from-file-{matrix}");
        std::fs::write(d.join("out/r.xml"), report(r#"<properties><property name="ci-pool.job" value="from-report-{matrix}"/></properties>"#)).unwrap();
        assert_eq!(job_of(&d), "from-report-{matrix}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_repositorys_own_file_rides_the_tests_line_and_a_fork_gets_none_of_it() {
        let d = std::env::temp_dir().join(format!("cipool-repofile-line-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".git")).unwrap();
        std::fs::create_dir_all(d.join(".ci-pool")).unwrap();
        std::fs::create_dir_all(d.join("out")).unwrap();
        let sha = "0123456789abcdef0123456789abcdef01234567";
        std::fs::write(d.join(".git/HEAD"), sha).unwrap();
        std::fs::write(d.join(".ci-pool/tests.toml"), "job = \"unit\"\nno_rerun_jobs = [\"unit\"]\nno_rerun_tests = [\"db::*\"]\nresult_paths = [\"out/**\"]\n").unwrap();
        std::fs::write(d.join("out/r.xml"), "<testsuite><testcase classname=\"db\" name=\"slow\"><failure/></testcase></testsuite>").unwrap();
        let line = batch_line(&d, &[], std::time::SystemTime::UNIX_EPOCH, &Globs::default()).expect("the file's result_paths found the report");
        let b: Batch = serde_json::from_str(&line).unwrap();
        assert_eq!((b.job.as_str(), b.optout_jobs, b.optout_tests, b.failed.len()), ("unit", vec!["unit".to_string()], vec!["db::*".to_string()], 1));
        let mut l = Ledger::default();
        let h = hand_over(&mut l, "o/r", "test", 0, false, &line, 10, Kind::Branch, 1 << 20).unwrap();
        assert_eq!((h.job.as_str(), h.optout_jobs.len()), ("unit", 1));
        assert_eq!(l.commits[0].job, "unit", "the history is under the pinned name");
        let fork = hand_over(&mut Ledger::default(), "o/r", "test", 0, true, &line, 10, Kind::Branch, 1 << 20).unwrap();
        assert!(fork.optout_jobs.is_empty() && fork.optout_tests.is_empty() && fork.job.is_empty() && fork.red.is_empty(), "a fork's file changes nothing");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_test_is_new_per_workflow_for_the_call_out() {
        let mut l = Ledger::default();
        let main = RunInfo { branch: "main".into(), head_sha: "1".repeat(40), tracked: true, workflow: "a.yml".into(), ..RunInfo::default() };
        l.add_pending("o/r", "t", 1, batch_of(&"1".repeat(40), &scan(vec![case("new::t", Status::Passed, 0)])), 10);
        l.settle_run("o/r", 1, &main, 20);
        // b.yml has tracked runs too, of another test; c.yml has none.
        let main_b = RunInfo { workflow: "b.yml".into(), ..main.clone() };
        l.add_pending("o/r", "t", 4, batch_of(&"1".repeat(40), &scan(vec![case("other::t", Status::Passed, 0)])), 10);
        l.settle_run("o/r", 4, &main_b, 20);
        let mut pr = |wf: &str, run: u64, sha: &str| {
            let info = RunInfo { branch: "feature".into(), head_sha: sha.into(), pr: 5, workflow: wf.into(), ..RunInfo::default() };
            l.add_pending("o/r", "t", run, batch_of(sha, &scan(vec![case("new::t", Status::Passed, 1)])), 30);
            l.settle_run("o/r", run, &info, 20);
        };
        pr("a.yml", 2, &"2".repeat(40));
        pr("b.yml", 3, &"3".repeat(40));
        pr("c.yml", 5, &"5".repeat(40));
        assert!(l.callouts_for("o/r", &"2".repeat(40)).is_empty(), "a.yml has seen it on the default branch");
        assert_eq!(l.callouts_for("o/r", &"3".repeat(40)), vec!["new::t".to_string()], "b.yml has not");
        assert!(l.callouts_for("o/r", &"5".repeat(40)).is_empty(), "no tracked run of c.yml was ever noted: nobody can say it is new");
    }

    #[test]
    fn a_test_the_full_history_could_not_hold_is_not_called_out_as_new_and_not_counted_as_new() {
        let mut l = Ledger::default();
        let main = RunInfo { branch: "main".into(), head_sha: "1".repeat(40), tracked: true, workflow: "ci.yml".into(), seen_cap: 1000, ..RunInfo::default() };
        for job in 0..4u64 {
            let cases: Vec<Case> = (0..500).map(|i| case(&format!("held::{job}::{i}"), Status::Passed, 0)).collect();
            l.add_pending("o/r", &format!("job{job}"), job + 1, batch_of(&"1".repeat(40), &scan(cases)), 10);
            l.settle_run("o/r", job + 1, &main, 20);
        }
        assert_eq!(l.seen_full().len(), 1);
        let (mut new, mut unknown) = (None, None);
        for i in 0..100_000 {
            let n = format!("probe::t{i}");
            if l.new_among("o/r", "ci.yml", "", "", std::slice::from_ref(&n)).is_empty() { unknown.get_or_insert(n); } else { new.get_or_insert(n); }
            if new.is_some() && unknown.is_some() {
                break;
            }
        }
        let (new, unknown) = (new.unwrap(), unknown.unwrap());
        let sha = "2".repeat(40);
        let pr = RunInfo { branch: "feature".into(), head_sha: sha.clone(), pr: 5, workflow: "ci.yml".into(), ..RunInfo::default() };
        l.add_pending("o/r", "job0", 9, batch_of(&sha, &scan(vec![case(&new, Status::Passed, 1), case(&unknown, Status::Passed, 1)])), 30);
        l.settle_run("o/r", 9, &pr, 20);
        assert_eq!(l.callouts_for("o/r", &sha), vec![new.clone()], "only the test nobody ran is called out: {unknown} is unknown, not new");
        assert_eq!(l.metrics["o/r"].new_tests, 1, "an unknown test is not counted as new");
    }

    #[test]
    fn the_table_an_earlier_build_kept_in_tests_json_moves_into_a_file_of_its_own_and_reads_the_same() {
        let dir = std::env::temp_dir().join(format!("cipool-legacyseen-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let h = short_hash("legacy::t");
        let old = format!(r#"{{"commits":[],"health":{{}},"seen":{{"o/r\tci.yml\t{h}\tmain\ttest":{{"first":"aaaaaaaaaaaa","last":100,"runs":3,"red":1}},"x/y\t\t{h}\tmain\ttest":{{"first":"bbbbbbbbbbbb","last":100,"runs":9,"red":0}}}}}}"#);
        std::fs::write(dir.join("tests.json"), old).unwrap();
        let kept = kept::TestLedger::open(d);
        assert!(kept.read(|l| l.new_among("o/r", "ci.yml", "", &"c".repeat(40), &["legacy::t".to_string()]).is_empty() && l.window_of("o/r", "ci.yml", &h, "main", "test") == (1, 3)));
        kept.flush(true);
        let text = std::fs::read_to_string(dir.join("tests.json")).unwrap();
        assert!(!text.contains("\"seen\""), "tests.json no longer holds the table: {text}");
        assert!(dir.join(seen::file_name("o/r")).exists() && dir.join(seen::file_name("x/y")).exists(), "one file for each repository");
        let again = kept::TestLedger::open(d);
        assert!(again.read(|l| l.window_of("x/y", "", &h, "main", "test") == (0, 9) && l.new_among("x/y", "other.yml", "", "", &["legacy::t".to_string()]).is_empty()), "a table with no workflow counts for every one");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_a_tracked_run_noted_is_in_its_repositorys_file_after_a_flush_and_known_after_a_restart() {
        let dir = std::env::temp_dir().join(format!("cipool-seenflush-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let kept = kept::TestLedger::open(d);
        let info = RunInfo { branch: "main".into(), head_sha: "1".repeat(40), tracked: true, workflow: "ci.yml".into(), ..RunInfo::default() };
        kept.edit(|l| {
            l.add_pending("o/r", "t", 1, batch_of(&"1".repeat(40), &scan(vec![case("kept::t", Status::Passed, 0)])), 10);
            l.settle_run("o/r", 1, &info, 20);
        });
        kept.flush(true);
        assert!(dir.join(seen::file_name("o/r")).exists());
        let again = kept::TestLedger::open(d);
        assert!(again.read(|l| l.new_among("o/r", "ci.yml", "", &"2".repeat(40), &["kept::t".to_string(), "other::t".to_string()]) == vec!["other::t".to_string()]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_says_when_a_history_is_full_or_a_file_of_it_does_not_read_and_a_big_file_is_never_a_reason_to_delete_history() {
        let dir = std::env::temp_dir().join(format!("cipool-seendoctor-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let cfg = crate::config::Tests { seen_per_repo: 1000, ..crate::config::Tests::default() };
        let kept = kept::TestLedger::open(d);
        let main = RunInfo { branch: "main".into(), head_sha: "1".repeat(40), tracked: true, workflow: "ci.yml".into(), seen_cap: 1000, ..RunInfo::default() };
        kept.edit(|l| {
            for job in 0..4u64 {
                let cases: Vec<Case> = (0..500).map(|i| case(&format!("held::{job}::{i}"), Status::Passed, 0)).collect();
                l.add_pending("o/r", &format!("job{job}"), job + 1, batch_of(&"1".repeat(40), &scan(cases)), 10);
                l.settle_run("o/r", job + 1, &main, 20);
            }
        });
        kept.flush(true);
        let said = doctor(d, &cfg, 1000);
        assert!(said.iter().any(|c| c.0 == "WARN" && c.1.contains("known tests of o/r is full") && c.1.contains("unknown, never as new") && c.2.contains("seen_per_repo")), "{said:?}");
        drop(kept);
        std::fs::write(dir.join("seen-x__y.bin"), b"junk").unwrap();
        let kept = kept::TestLedger::open(d);
        kept.flush(true);
        assert!(dir.join("seen-x__y.bin.bad").exists() && !dir.join("seen-x__y.bin").exists(), "the damaged file is kept aside");
        assert!(doctor(d, &cfg, 1000).iter().any(|c| c.0 == "WARN" && c.1.contains("seen-x__y.bin")));
        // A file over its cap (an older build wrote it): the next write trims it; nothing says to delete the history.
        let text = std::fs::read_to_string(dir.join("tests.json")).unwrap();
        std::fs::write(dir.join("tests.json"), format!("{text}{}", " ".repeat(STATE_CAP))).unwrap();
        let said = doctor(d, &cfg, 1000);
        assert!(said.iter().any(|c| c.0 == "WARN" && c.1.contains("over its")), "{said:?}");
        assert!(!said.iter().any(|c| c.2.contains("delete tests.json")), "{said:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tracked run of `job` on main in `workflow` at `at` that ran `names`, all green.
    fn tracked(l: &mut Ledger, repo: &str, workflow: &str, job: &str, run: u64, at: u64, names: &[&str]) {
        let sha = format!("{run:040x}");
        let info = RunInfo { branch: "main".into(), head_sha: sha.clone(), tracked: true, workflow: workflow.into(), ..RunInfo::default() };
        l.add_pending(repo, job, run, batch_of(&sha, &scan(names.iter().map(|n| case(n, Status::Passed, 0)).collect())), at);
        l.settle_run(repo, run, &info, 20);
    }

    #[test]
    fn a_test_is_new_only_against_a_job_a_tracked_run_was_noted_for_and_never_when_there_is_no_table() {
        let mut l = Ledger::default();
        let new = |l: &Ledger, repo: &str, job: &str| l.new_among(repo, "ci.yml", job, &"f".repeat(40), &["brand::new".to_string()]);
        assert!(new(&l, "o/r", "test").is_empty(), "no table for the repository: nobody can say");
        tracked(&mut l, "o/r", "ci.yml", "test", 1, 100, &["a::t"]);
        assert_eq!(new(&l, "o/r", "test"), vec!["brand::new".to_string()], "a job a tracked run was noted for: a test it never ran is new");
        assert!(new(&l, "o/r", "lint").is_empty(), "the first run of a job on a tracked branch has not happened yet: its tests are unknown, not new");
        tracked(&mut l, "o/r", "ci.yml", "lint", 2, 200, &["lint::t"]);
        assert_eq!(new(&l, "o/r", "lint"), vec!["brand::new".to_string()], "after that run the job is known");
        assert!(l.new_among("o/r", "other.yml", "test", &"f".repeat(40), &["brand::new".to_string()]).is_empty(), "nor is another workflow's job");
        // The repository is renamed: its tests come under the new name with no table.
        assert!(new(&l, "o/renamed", "test").is_empty(), "a renamed repository has no table: unknown, never new");
        // A missing table must not be reconstructed from the bounded commit history.
        let mut reopened: Ledger = serde_json::from_slice(&serde_json::to_vec(&l).unwrap()).unwrap();
        let pr = RunInfo { head_sha: "b".repeat(40), branch: "feature".into(), workflow: "ci.yml".into(), pr: 3, ..Default::default() };
        reopened.add_pending("o/r", "test", 3, batch_of(&pr.head_sha, &scan(vec![case("pr::t", Status::Passed, 0)])), 300);
        reopened.settle_run("o/r", 3, &pr, 20);
        assert!(new(&reopened, "o/r", "test").is_empty());
        let mut partial = batch_of(&pr.head_sha, &scan(vec![case("partial::t", Status::Passed, 0)]));
        partial.cut = true;
        reopened.add_pending("o/r", "test", 4, partial, 400);
        reopened.settle_run("o/r", 4, &RunInfo { tracked: true, branch: "main".into(), pr: 0, ..pr }, 20);
        assert!(new(&reopened, "o/r", "test").is_empty());
    }

    #[test]
    fn a_table_that_lost_what_it_knew_reads_nothing_as_new_until_it_has_learned_for_a_week() {
        let mut l = Ledger::default();
        let names: Vec<String> = (0..2_000).map(|i| format!("big::t{i}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let info = |run: u64| RunInfo { branch: "main".into(), head_sha: format!("{run:040x}"), tracked: true, workflow: "ci.yml".into(), seen_cap: 1000, ..RunInfo::default() };
        let noted = |l: &mut Ledger, run: u64, at: u64, some: &[&str]| {
            l.add_pending("o/r", "test", run, batch_of(&format!("{run:040x}"), &scan(some.iter().map(|n| case(n, Status::Passed, 0)).collect())), at);
            l.settle_run("o/r", run, &info(run), 20);
        };
        noted(&mut l, 1, 100, &refs);
        assert!(l.seen_full().len() == 1, "2000 tests do not fit in 1000");
        // 91 days later a few of its tests run: what it held has expired and it has room again.
        let later = 100 + 91 * 86_400;
        noted(&mut l, 2, later, &refs[..1_100]);
        let asked: Vec<String> = names.iter().cloned().chain((0..200).map(|i| format!("never::t{i}"))).collect();
        assert!(l.new_among("o/r", "ci.yml", "test", &"f".repeat(40), &asked).is_empty(), "a table that has just lost what it knew calls nothing new");
        noted(&mut l, 3, later + 3 * 86_400, &refs[..1_100]);
        assert!(l.new_among("o/r", "ci.yml", "test", &"f".repeat(40), &asked).is_empty(), "three days are not a week");
        noted(&mut l, 4, later + 8 * 86_400, &refs[..1_100]);
        assert_eq!(l.new_among("o/r", "ci.yml", "test", &"f".repeat(40), &["never::t0".to_string()]).len(), 1, "a week of tracked runs later it is whole again");
    }

    #[test]
    fn a_table_file_that_does_not_read_is_set_aside_and_nothing_reads_as_new_until_the_table_has_learned_and_the_doctor_line_stays_meanwhile() {
        let file = seen::file_name("o/r");
        let probe = |kept: &kept::TestLedger| kept.read(|l| l.new_among("o/r", "ci.yml", "test", &"f".repeat(40), &["brand::new".to_string()]).len());
        // Damaged, then truncated, then of another version: whichever way it is bad, the answer is the same.
        for which in 0..3 {
            let dir = std::env::temp_dir().join(format!("cipool-badseen{which}-{}-{}", std::process::id(), crate::util::now_ms()));
            std::fs::create_dir_all(&dir).unwrap();
            let d = dir.to_str().unwrap();
            let kept = kept::TestLedger::open(d);
            kept.edit(|l| tracked(l, "o/r", "ci.yml", "test", 1, 100, &["a::t"]));
            assert_eq!(probe(&kept), 1);
            kept.flush(true);
            drop(kept);
            let junk = match which {
                0 => b"junk".to_vec(),
                1 => std::fs::read(dir.join(&file)).unwrap()[..20].to_vec(),
                _ => b"CPSEEN99 and the rest".to_vec(),
            };
            std::fs::write(dir.join(&file), &junk).unwrap();
            let kept = kept::TestLedger::open(d);
            kept.flush(true);
            assert!(dir.join(seen::bad_name(&file)).exists() && !dir.join(&file).exists(), "set aside");
            assert_eq!(probe(&kept), 0, "no table: nothing is new");
            std::fs::remove_file(dir.join(seen::bad_name(&file))).unwrap();
            kept.flush(true);
            assert!(doctor(d, &crate::config::Tests::default(), 300).iter().any(|c| c.1.contains(&file)), "deleting the evidence does not restore the history");
            kept.edit(|l| tracked(l, "o/r", "ci.yml", "test", 2, 200, &["a::t"]));
            assert_eq!(probe(&kept), 0, "a first tracked run since the loss does not make it whole");
            kept.flush(true);
            assert!(doctor(d, &crate::config::Tests::default(), 300).iter().any(|c| c.0 == "WARN" && c.1.contains(&file)), "the line stays after the next table was written");
            drop(kept);
            let again = kept::TestLedger::open(d);
            assert!(doctor(d, &crate::config::Tests::default(), 300).iter().any(|c| c.0 == "WARN" && c.1.contains(&file)), "and after a restart, though the file there now reads");
            assert_eq!(probe(&again), 0);
            // Learned: a week later of tracked runs.
            again.edit(|l| tracked(l, "o/r", "ci.yml", "test", 3, 200 + seen::LEARN_SECS + 5, &["a::t"]));
            assert_eq!(probe(&again), 1, "learned: new again");
            again.flush(true);
            assert!(!doctor(d, &crate::config::Tests::default(), 300).iter().any(|c| c.1.contains(&file)), "the line goes when the table has learned");
            drop(again);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn the_file_of_three_thousand_records_across_several_workflows_stays_under_its_cap() {
        let mut l = Ledger::default();
        let mut run = 0;
        for wf in ["a.yml", "b.yml", "c.yml"] {
            for chunk in 0..(MAX_HEALTH / MAX_FAILED + 2) {
                run += 1;
                let sha = format!("{:040x}", run);
                let cases: Vec<Case> = (0..MAX_FAILED).map(|i| case(&format!("{wf}::chunk{chunk}::test_with_a_realistic_name_{i}"), Status::Failed, 0)).collect();
                settle(&mut l, run, wf, &sha, cases, 10 + run);
            }
        }
        assert!(l.health.len() <= MAX_HEALTH, "{}", l.health.len());
        let bytes = serde_json::to_vec(&l).unwrap().len();
        assert!(bytes < STATE_CAP, "{bytes} bytes against the cap of {STATE_CAP}");
    }

    #[test]
    fn pull_request_traffic_cannot_make_a_known_test_new_or_a_known_impact_unknown() {
        let mut l = Ledger::default();
        for i in 0..40u64 {
            settle(&mut l, i + 1, "a.yml", &format!("{:040x}", i + 1), vec![case("stable::t", Status::Passed, 0)], 10 + i);
        }
        let before = rows_for_impact(&l);
        for i in 0..400u64 {
            let sha = format!("{:040x}", 1000 + i);
            let info = RunInfo { branch: format!("pr-{i}"), head_sha: sha.clone(), pr: i + 1, workflow: "a.yml".into(), ..RunInfo::default() };
            l.add_pending("o/r", "test", 1000 + i, batch_of(&sha, &scan(vec![case(&format!("other::t{i}"), Status::Passed, 0)])), 100 + i);
            l.settle_run("o/r", 1000 + i, &info, 20);
        }
        assert!(l.commits() <= MAX_COMMITS_PER_REPO, "the per-commit records are still bounded");
        assert!(l.new_among("o/r", "a.yml", "", &"f".repeat(40), &["stable::t".to_string()]).is_empty(), "a test main ran is not new, whatever the pull requests did to the commit records");
        assert_eq!(l.new_among("o/r", "a.yml", "", &"f".repeat(40), &["never::seen".to_string()]).len(), 1);
        settle(&mut l, 5000, "a.yml", &format!("{:040x}", 5000), vec![case("stable::t", Status::Failed, 0)], 9000);
        let r = rows(&l, 9100);
        assert_eq!((r[0].window_red, r[0].window_runs), (1, 41), "the window is the tracked runs, not what the commit records kept");
        assert_eq!(r[0].impact, "medium", "1 of 41: past the minimum runs, so a tier");
        assert_eq!(before, 40);
    }

    fn rows_for_impact(l: &Ledger) -> u32 {
        l.window_of("o/r", "a.yml", &short_hash("stable::t"), "main", "test").1
    }

    #[test]
    fn the_table_of_what_tracked_branches_know_stays_on_its_bound_with_fifty_thousand_tests() {
        let mut l = Ledger::default();
        for chunk in 0..100u64 {
            let hashes: Vec<String> = (0..500).map(|i| short_hash(&format!("suite{chunk}::test_with_a_realistic_name_{i}"))).collect();
            l.note_seen("o/r", "ci.yml", "main", "test", &format!("{:040x}", chunk), &[], &hashes, chunk, 0);
        }
        assert!(l.seen["o/r"].entries() <= seen::SEEN_PER_REPO, "{}", l.seen["o/r"].entries());
        let bytes = l.seen["o/r"].encode("o/r").len();
        assert!(bytes < seen::SEEN_PER_REPO * seen::ENTRY_BYTES + 1024, "{bytes} bytes for the table at its bound");
        let mut tenk = Ledger::default();
        for i in 0..10_000u64 {
            let sha = format!("{:040x}", i);
            let info = RunInfo { branch: format!("pr-{i}"), head_sha: sha.clone(), pr: i + 1, workflow: "ci.yml".into(), ..RunInfo::default() };
            tenk.add_pending("o/r", "test", i + 1, batch_of(&sha, &scan(vec![case("t::x", Status::Passed, 0)])), i);
            tenk.settle_run("o/r", i + 1, &info, 20);
        }
        assert!(tenk.commits() <= MAX_COMMITS_PER_REPO && tenk.seen.is_empty(), "ten thousand pull requests cost 150 commit records and nothing in the table");
        assert!(serde_json::to_vec(&tenk).unwrap().len() < STATE_CAP);
    }

    /// A tracked run of `repo` on `main` in which each of `jobs` jobs ran `per` tests.
    fn suite_run(l: &mut Ledger, repo: &str, run: u64, jobs: usize, per: usize, at: u64) {
        let sha = format!("{run:040x}");
        let info = RunInfo { branch: "main".into(), head_sha: sha.clone(), tracked: true, workflow: "ci.yml".into(), ..RunInfo::default() };
        for j in 0..jobs {
            let passed: Vec<String> = (0..per).map(|i| short_hash(&format!("{repo}::job{j}::t{i}"))).collect();
            l.add_pending(repo, &format!("job{j}"), run, Batch { sha: sha.clone(), passed, ..Batch::default() }, at + j as u64);
        }
        l.settle_run(repo, run, &info, 20);
    }

    /// Of the tests of that suite, how many a red run of a pull request would take for new.
    fn false_new(l: &Ledger, repo: &str, jobs: usize, per: usize) -> usize {
        let probe = "f".repeat(40);
        (0..jobs).flat_map(|j| (0..per).map(move |i| format!("{repo}::job{j}::t{i}"))).filter(|n| !l.new_among(repo, "ci.yml", "", &probe, std::slice::from_ref(n)).is_empty()).count()
    }

    #[test]
    fn a_repository_of_24000_tests_is_known_whole_by_what_tracked_branches_know() {
        let mut l = Ledger::default();
        for run in 1..=3 {
            suite_run(&mut l, "o/r", run, 6, 4000, run * 100);
        }
        assert_eq!(false_new(&l, "o/r", 6, 4000), 0, "every test its tracked runs ran is known");
    }

    #[test]
    fn a_repository_of_32000_tests_is_known_whole_though_the_old_table_cap_was_30000_for_everyone() {
        let mut l = Ledger::default();
        for run in 1..=3 {
            suite_run(&mut l, "o/r", run, 8, 4000, run * 100);
        }
        assert_eq!(false_new(&l, "o/r", 8, 4000), 0, "before: past the one cap the least recently seen tests went, and a red one of them was called new (rerun, call-out)");
    }

    #[test]
    fn a_repository_past_its_cap_reads_what_the_table_could_not_hold_as_unknown_and_never_as_new() {
        let mut l = Ledger::default();
        for run in 1..=3 {
            suite_run(&mut l, "o/r", run, 13, 4000, run * 100);
        }
        assert_eq!(false_new(&l, "o/r", 13, 4000), 0, "52000 tests against a cap of 50000: some are not held, none is new");
        let probe = "f".repeat(40);
        let (mut known, mut unknown) = (0usize, 0usize);
        for j in 0..13 {
            for i in 0..4000 {
                match l.seen_state("o/r", "ci.yml", "", &probe, &short_hash(&format!("o/r::job{j}::t{i}"))) {
                    seen::Known::Yes => known += 1,
                    seen::Known::Unknown => unknown += 1,
                    seen::Known::New => panic!("a test its tracked runs ran is new"),
                }
            }
        }
        assert!(known * 100 >= 52_000 * 92 && unknown > 0, "{known} known, {unknown} unknown of 52000");
        assert!(l.seen["o/r"].entries() <= seen::SEEN_PER_REPO && l.seen["o/r"].full());
        assert_eq!(l.seen_full().len(), 1, "the history of this repository says it is full");
    }

    #[test]
    fn one_busy_repository_does_not_empty_the_table_of_forty_quiet_ones() {
        let mut l = Ledger::default();
        for q in 0..40 {
            suite_run(&mut l, &format!("o/quiet{q}"), 1, 1, 500, 10);
        }
        for run in 1..=3 {
            suite_run(&mut l, "o/busy", 100 + run, 13, 4000, 1000 + run * 100);
        }
        let lost: usize = (0..40).map(|q| false_new(&l, &format!("o/quiet{q}"), 1, 500)).sum();
        assert_eq!(lost, 0, "before: the busy repository's runs pushed the quiet ones' entries out of the one shared table");
    }

    /// Every part of `tests.json` filled to its bound with the longest names the pool lets in.
    fn the_fullest_ledger(pending_cap: usize) -> Ledger {
        let mut l = Ledger::default();
        let long = |tag: &str, n: usize| format!("{tag}{}", "x".repeat(n.saturating_sub(tag.len())));
        let mut at = 1_000;
        // Commit records: many repositories, the most red and green tests a batch may name.
        for r in 0..6u64 {
            let repo = long(&format!("owner/repo{r}-"), 100);
            for c in 0..6u64 {
                at += 1;
                let failed: Vec<String> = (0..MAX_FAILED).map(|i| long(&format!("r{r}c{c}::t{i}::"), MAX_NAME)).collect();
                let b = Batch { sha: format!("{:040x}", r * 100 + c), failed_hashes: failed.iter().map(|n| short_hash(n)).collect(), failed, passed: (0..MAX_PASSED).map(|i| short_hash(&format!("p{r}{c}{i}"))).collect(), ..Batch::default() };
                l.record_in(&repo, &long("job-", 100), "ci.yml", &b, at);
            }
        }
        // Health records of tracked runs: long branch, job, workflow, repository, test names.
        for run in 0..30u64 {
            let sha = format!("{:040x}", 90_000 + run);
            let info = RunInfo { branch: long("branch-", 200), head_sha: sha.clone(), tracked: true, workflow: long("w", 60), ..RunInfo::default() };
            let failed: Vec<String> = (0..MAX_FAILED).map(|i| long(&format!("h{run}::t{i}::"), MAX_NAME)).collect();
            let b = Batch { sha, failed_hashes: failed.iter().map(|n| short_hash(n)).collect(), failed, ..Batch::default() };
            l.add_pending(&long("owner/health-", 100), &long("job", 100), run + 1, b, 5_000 + run);
            l.settle_run(&long("owner/health-", 100), run + 1, &info, 0);
        }
        // Results waiting for their branch.
        for run in 0..40u64 {
            let b = Batch { sha: format!("{:040x}", 70_000 + run), passed: (0..MAX_PASSED).map(|i| short_hash(&format!("w{run}{i}"))).collect(), ..Batch::default() };
            l.add_pending_with("o/waiting", "job", 500 + run, b, 9_000 + run, Kind::Branch, pending_cap);
        }
        for i in 0..MAX_CALLOUTS * 2 {
            l.callouts.push(Callout { repo: long("o/", 100), head_sha: "a".repeat(40), test: long(&format!("c{i}"), MAX_NAME), at: 1 });
        }
        for i in 0..failnote::MAX_FAILNOTES as u64 {
            let b = Batch { sha: "c".repeat(40), failed: vec![long(&format!("n{i}"), MAX_NAME)], failed_msgs: vec!["z".repeat(crate::junit::MAX_MESSAGE)], ..Batch::default() };
            l.note_failures(&long("owner/notes-", 100), &long("job", 100), &long("branch-", 200), i, &b, 20_000 + i);
        }
        for r in 0..300u64 {
            let repo = format!("owner/metric{r}");
            for k in 0..12 {
                l.fault(&repo, &format!("kind{k}"), &"m".repeat(400), 9_999);
            }
            for d in 0..400u64 {
                l.spend(&repo, 60, 10_000 + d);
                l.job_time(&repo, 60, d * 86_400);
            }
        }
        l
    }

    #[test]
    fn the_file_with_every_part_at_its_bound_is_written_under_its_cap() {
        let l = the_fullest_ledger(8 * 1024 * 1024);
        let whole = serde_json::to_vec(&l).unwrap().len();
        assert!(whole > STATE_CAP + STATE_CAP / 2, "the parts together are {whole} bytes: this ledger is the worst case");
        let dir = std::env::temp_dir().join(format!("cipool-fullest-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let kept = kept::TestLedger::open(d);
        kept.edit(|k| *k = l);
        kept.flush(true);
        let bytes = std::fs::metadata(dir.join("tests.json")).unwrap().len() as usize;
        assert!(bytes <= STATE_CAP, "the worst case is {bytes} bytes against the cap of {STATE_CAP}");
        let back = Ledger::load_checked(d).unwrap();
        assert!(back.commit_total() > 0 && back.health_total() > 0, "what is kept still reads");
        assert!(back.dropped().total() > 0, "what was shed from the waiting results is counted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_ledger_of_ordinary_size_is_written_whole() {
        let mut l = Ledger::default();
        for i in 0..50u64 {
            l.record("o/r", "test", &Batch { sha: format!("{i:040x}"), failed: vec!["t::a".into()], failed_hashes: vec![short_hash("t::a")], ..Batch::default() }, 1000 + i);
        }
        let before = serde_json::to_vec(&l).unwrap();
        assert_eq!(l.fit(), before.len());
        assert_eq!(serde_json::to_vec(&l).unwrap(), before, "nothing was shed");
    }

    #[test]
    fn red_in_one_run_and_green_in_another_on_one_commit_is_flaky() {
        let mut l = Ledger::default();
        let red = batch_of(SHA, &scan(vec![case("t::x", Status::Failed, 0), case("t::y", Status::Passed, 0)]));
        let green = batch_of(SHA, &scan(vec![case("t::x", Status::Passed, 0), case("t::y", Status::Passed, 0)]));
        l.record("o/r", "test", &red, 100);
        assert!(judge(&l).is_empty());
        l.record("o/r", "test", &green, 200);
        let j = judge(&l);
        assert_eq!(j.len(), 1);
        assert_eq!((j[0].test.as_str(), j[0].commits, j[0].red, j[0].green, j[0].last_at), ("t::x", 1, 1, 1, 200));
    }

    #[test]
    fn green_first_then_red_is_the_same_and_other_commits_or_jobs_are_not_mixed() {
        let mut l = Ledger::default();
        let sha2 = "f".repeat(40);
        let red = batch_of(SHA, &scan(vec![case("x", Status::Failed, 0)]));
        let green = batch_of(SHA, &scan(vec![case("x", Status::Passed, 0)]));
        let green2 = batch_of(&sha2, &scan(vec![case("x", Status::Passed, 0)]));
        l.record("o/r", "linux", &green, 1);
        l.record("o/r", "windows", &red, 2);
        l.record("o/r", "linux", &green2, 3);
        assert!(judge(&l).is_empty(), "different leg or commit must not count");
        l.record("o/r", "linux", &red, 4);
        assert_eq!(judge(&l).len(), 1);
    }

    #[test]
    fn a_rerun_that_passed_is_flaky_on_its_own() {
        let mut l = Ledger::default();
        l.record("o/r", "t", &batch_of(SHA, &scan(vec![case("w", Status::Passed, 1)])), 5);
        assert_eq!(judge(&l).len(), 1);
    }

    #[test]
    fn the_ledger_is_bounded_per_repo_and_in_bytes() {
        let mut l = Ledger::default();
        let b = |n: usize| batch_of(&format!("{n:040x}"), &scan(vec![case("x", Status::Failed, 0)]));
        for n in 0..MAX_COMMITS_PER_REPO + 20 {
            l.record("o/r", "t", &b(n), n as u64);
        }
        assert_eq!(l.commits(), MAX_COMMITS_PER_REPO);
        assert_eq!(l.commits[0].at, 20, "the oldest went first");
        let mut big = Ledger::default();
        let many = Batch { sha: SHA.into(), passed: (0..MAX_PASSED).map(|i| format!("{i:08x}")).collect(), ..Batch::default() };
        for r in 0..90 {
            big.record(&format!("o/r{r}"), "t", &many, r as u64);
        }
        assert!(serde_json::to_string(&big).unwrap().len() <= MAX_STATE_BYTES);
        assert!(big.commits() < 90 && big.commits() > 10, "{}", big.commits());
    }

    #[test]
    fn the_pool_acts_only_on_what_is_still_red_after_the_frameworks_own_retries() {
        let mut l = Ledger::default();
        let line = serde_json::to_string(&batch_of(SHA, &scan(vec![case("passed_on_its_third_try", Status::Passed, 2), case("still_red", Status::Failed, 0)]))).unwrap();
        let h = hand(&mut l, "o/r", "t", 0, false, &line, 1).unwrap();
        assert_eq!(h.red, ["still_red"], "the retried test is green at the end of the job; it is evidence of flakiness, not a failure");
        assert_eq!(l.commits.iter().map(|c| c.tests.len()).sum::<usize>(), 2, "both are kept");
    }

    #[test]
    fn hand_over_rejects_what_is_not_a_batch_and_keeps_what_is() {
        let mut l = Ledger::default();
        assert!(hand(&mut l, "o/r", "t", 0, false, "not json", 1).is_err());
        assert!(hand(&mut l, "o/r", "t", 0, false, r#"{"sha":"zz","failed":[],"passed":[],"files":0,"refused":0,"cut":false}"#, 1).is_err());
        let ok = serde_json::to_string(&batch_of(SHA, &scan(vec![case("x", Status::Failed, 0)]))).unwrap();
        assert!(hand(&mut l, "o/r", "t", 0, false, &ok, 1).unwrap().msg.contains("red=1"));
        assert_eq!(l.commits(), 1);
    }

    /// `hand_over` for a run of a branch and a bound that does not bind.
    fn hand(l: &mut Ledger, repo: &str, job: &str, run: u64, outside: bool, line: &str, at: u64) -> Result<Handed, String> {
        hand_over(l, repo, job, run, outside, line, at, Kind::Branch, 1 << 20)
    }

    #[test]
    fn the_report_section_lists_unhealthy_tests_with_their_rate_and_the_pools_spending() {
        let mut l = Ledger::default();
        assert_eq!(health_section(&l, 100), "");
        let main = RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, ..RunInfo::default() };
        l.add_pending("o/r", "t", 1, batch_of(SHA, &scan(vec![case("a|b", Status::Failed, 0)])), 10);
        l.settle_run("o/r", 1, &main, 20);
        l.spend("o/r", 120, 50);
        let s = health_section(&l, 100);
        assert!(s.contains("| o/r | main | t | a\\|b | broken | 1 red of 1 runs") && s.contains("1 次，花掉任务时间 2 分钟"), "{s}");
    }

    #[test]
    fn a_fork_runs_results_never_enter_the_history() {
        let mut l = Ledger::default();
        let red = serde_json::to_string(&batch_of(SHA, &scan(vec![case("fake::t", Status::Failed, 0)]))).unwrap();
        // The job ran outside code: nothing is kept at all.
        let h = hand(&mut l, "o/r", "t", 7, true, &red, 1).unwrap();
        assert!(h.msg.contains("not recorded") && h.red.is_empty() && !h.complete);
        assert_eq!((l.commits(), l.pending.len()), (0, 0));
        // The slot did not know, but GitHub says the run's head is another repository.
        hand(&mut l, "o/r", "t", 8, false, &red, 2).unwrap();
        let info = RunInfo { branch: "main".into(), head_sha: SHA.into(), fork: true, tracked: true, ..RunInfo::default() };
        assert!(l.settle_run("o/r", 8, &info, 20).message.contains("from a fork"));
        assert_eq!((l.commits(), l.health.len(), l.pending.len()), (0, 0, 0), "recorded nowhere");
        assert!(judge(&l).is_empty() && history(&l).is_empty());
    }

    #[test]
    fn a_new_test_that_passed_and_failed_on_one_commit_in_a_pull_request_is_called_out() {
        let mut l = Ledger::default();
        let main = RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, ..RunInfo::default() };
        l.add_pending("o/r", "t", 1, batch_of(SHA, &scan(vec![case("old::t", Status::Passed, 0)])), 10);
        l.settle_run("o/r", 1, &main, 20);
        let sha2 = "1".repeat(40);
        let pr = RunInfo { branch: "feature".into(), head_sha: sha2.clone(), pr: 5, ..RunInfo::default() };
        // A test the default branch has never seen, red then green on the same commit; and an old one that does the same.
        let b = |status, retries| batch_of(&sha2, &scan(vec![case("new::t", status, retries), case("old::t", status, retries)]));
        l.add_pending("o/r", "t", 2, b(Status::Failed, 0), 20);
        l.add_pending("o/r", "t", 2, b(Status::Passed, 0), 30);
        let msg = l.settle_run("o/r", 2, &pr, 20).message;
        assert!(msg.contains("caught=1"), "{msg}");
        assert_eq!(l.callouts_for("o/r", &sha2), vec!["new::t".to_string()], "the old test is not new: it is not this pull request's to fix");
        assert!(l.callouts_for("o/r", SHA).is_empty());
        assert_eq!(l.metrics_of("o/r").caught, 1);
        assert!(l.metrics_of("o/r").new_tests >= 1, "the test no tracked branch had is counted as new");
        assert_eq!(l.health.len(), 0, "the pull request's runs are kept, never judged");
        // The runner's own retry (failed, then passed) counts.
        let sha3 = "2".repeat(40);
        let pr3 = RunInfo { branch: "feature".into(), head_sha: sha3.clone(), pr: 6, ..RunInfo::default() };
        l.add_pending("o/r", "t", 3, batch_of(&sha3, &scan(vec![case("retry::t", Status::Passed, 1)])), 40);
        l.settle_run("o/r", 3, &pr3, 20);
        assert_eq!(l.callouts_for("o/r", &sha3), vec!["retry::t".to_string()]);
    }

    #[test]
    fn a_run_where_many_tests_turn_red_at_once_counts_against_none_of_them() {
        let mut l = Ledger::default();
        let main = RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, ..RunInfo::default() };
        let many: Vec<Case> = (0..25).map(|i| case(&format!("t{i}"), Status::Failed, 0)).collect();
        l.add_pending("o/r", "t", 1, batch_of(SHA, &scan(many.clone())), 10);
        l.settle_run("o/r", 1, &main, 20);
        assert!(l.health.is_empty(), "the CI was broken, not 25 tests");
        assert_eq!(l.metrics_of("o/r").mass, 1);
        l.add_pending("o/r", "t", 2, batch_of(&"3".repeat(40), &scan(many[..3].to_vec())), 20);
        l.settle_run("o/r", 2, &main, 20);
        assert_eq!(l.health.len(), 3, "three red tests are tests");
    }

    #[test]
    fn history_counts_over_the_kept_records_and_states_the_interval() {
        let mut l = Ledger::default();
        for (i, st) in [Status::Failed, Status::Passed, Status::Passed, Status::Passed].into_iter().enumerate() {
            l.record("o/r", if i % 2 == 0 { "linux" } else { "windows" }, &batch_of(&format!("{i:040x}"), &scan(vec![case("flaky::t", st, 0)])), 100 + i as u64);
        }
        let h = history(&l);
        assert_eq!(h.len(), 1);
        let h = &h[0];
        assert_eq!((h.red, h.green, h.commits, h.first_at, h.last_at, h.last_red_at), (1, 3, 4, 100, 103, 100));
        assert_eq!(h.jobs, vec!["linux".to_string(), "windows".to_string()]);
        assert!((h.failure_rate - 0.25).abs() < 1e-9 && h.low < 0.25 && h.high > 0.25 && h.high < 1.0 && h.low > 0.0, "{h:?}");
        assert!(h.words().contains("1 red of 4 runs on 4 commits = 25.0%"), "{}", h.words());
        assert_eq!(wilson(0, 0), (0.0, 1.0));
    }

    #[test]
    fn doctor_warns_of_a_prevent_off_entry_that_is_not_a_repository_name() {
        let d = std::env::temp_dir().join(format!("cipool-doc2-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        let cfg = crate::config::Tests { prevent_off: vec!["o/r".into(), "just-a-name".into(), "o/r/x".into()], ..Default::default() };
        let v = doctor(d.to_str().unwrap(), &cfg, 1000);
        let warns: Vec<&str> = v.iter().filter(|c| c.1.contains("prevent_off")).map(|c| c.1.as_str()).collect();
        assert_eq!(warns.len(), 2, "{v:?}");
        assert!(warns[0].contains("just-a-name") && warns[1].contains("o/r/x"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn doctor_names_a_file_it_cannot_read_a_refusal_and_an_expired_entry() {
        let d = std::env::temp_dir().join(format!("cipool-doc-{}-{}-{:?}", std::process::id(), crate::util::now_ms(), std::thread::current().id()));
        std::fs::create_dir_all(&d).unwrap();
        let s = d.to_str().unwrap();
        let cfg = crate::config::Tests { quarantine: vec!["nonsense".into()], ..Default::default() };
        let level = |v: &[(String, String, String)], w: &str| v.iter().filter(|c| c.0 == w).count();
        let ok = doctor(s, &cfg, 1000);
        assert_eq!((level(&ok, "FAIL"), level(&ok, "WARN")), (0, 1), "{ok:?}");
        assert!(ok.iter().any(|c| c.1.contains("0 commit records")));
        let mut l = Ledger::default();
        l.note_refused("o/r", 2, 900);
        l.save(s, false).unwrap();
        assert!(doctor(s, &cfg, 1000).iter().any(|c| c.0 == "WARN" && c.1.contains("2 result file(s) of o/r were refused") && c.2.contains("slot-exec")));
        let mut q = crate::quarantine::Store::default();
        q.entries.push(crate::quarantine::Entry { id: 1, test: "t".into(), until: 5, reason: "r".into(), ..Default::default() });
        q.save(s).unwrap();
        assert!(doctor(s, &cfg, 1000).iter().any(|c| c.1.contains("1 entry expired") && c.2.contains("prune")));
        std::fs::write(d.join("tests.json"), "{oops").unwrap();
        let bad = doctor(s, &cfg, 1000);
        assert!(bad.iter().any(|c| c.0 == "FAIL" && c.1.contains("tests.json")), "{bad:?}");
        std::fs::write(d.join("tests.json"), vec![b' '; STATE_CAP + 1]).unwrap();
        assert!(doctor(s, &cfg, 1000).iter().any(|c| c.0 == "FAIL"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn head_sha_reads_a_detached_head_a_loose_ref_and_packed_refs() {
        let d = std::env::temp_dir().join(format!("cipool-head-{}-{}-{:?}", std::process::id(), crate::util::now_ms(), std::thread::current().id()));
        let g = d.join(".git");
        std::fs::create_dir_all(g.join("refs/heads")).unwrap();
        std::fs::write(g.join("HEAD"), format!("{SHA}\n")).unwrap();
        assert_eq!(head_sha(&d).as_deref(), Some(SHA));
        std::fs::write(g.join("HEAD"), "ref: refs/heads/m\n").unwrap();
        assert_eq!(head_sha(&d), None);
        std::fs::write(g.join("packed-refs"), format!("# pack\n{SHA} refs/heads/m\n")).unwrap();
        assert_eq!(head_sha(&d).as_deref(), Some(SHA));
        let other = "a".repeat(40);
        std::fs::write(g.join("refs/heads/m"), &other).unwrap();
        assert_eq!(head_sha(&d), Some(other));
        std::fs::write(g.join("HEAD"), "ref: ../../etc/passwd").unwrap();
        assert_eq!(head_sha(&d), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn clipped_label_does_not_erase_a_distinct_failure() {
        let prefix = "a".repeat(MAX_NAME);
        let long = format!("{prefix}x");
        let b = batch_of(SHA, &scan(vec![case(&prefix, Status::Passed, 0), case(&long, Status::Failed, 0), case("Q", Status::Failed, 0)]));
        let mut l = Ledger::default();
        let h = hand(&mut l, "o/r", "test", 0, false, &serde_json::to_string(&b).unwrap(), 10).unwrap();
        assert_eq!(h.red, ["Q", &prefix]);
        assert!(!h.complete, "a clipped label cannot match a quarantine by prefix");
        let info = RunInfo { branch: "main".into(), tracked: true, head_sha: SHA.into(), ..Default::default() };
        l.add_pending("o/r", "test", 1, b, 11);
        l.settle_run("o/r", 1, &info, 20);
        let scope = Scope::new("o/r", "main", "", "test");
        assert!(l.health.contains_key(&scope.health_key(&short_hash(&long))));
        assert!(!l.health.contains_key(&scope.health_key(&short_hash(&prefix))));
    }

    #[test]
    fn separate_settlements_find_a_new_failure_then_pass() {
        let mut l = Ledger::default();
        let info = RunInfo { branch: "main".into(), tracked: true, head_sha: SHA.into(), ..Default::default() };
        l.add_pending("o/r", "t", 1, batch_of(SHA, &scan(vec![case("old", Status::Passed, 0)])), 10);
        l.settle_run("o/r", 1, &info, 20);
        let pr = RunInfo { branch: "feature".into(), head_sha: "1".repeat(40), pr: 5, ..Default::default() };
        for status in [Status::Failed, Status::Passed] {
            l.add_pending("o/r", "t", 2, batch_of(&pr.head_sha, &scan(vec![case("new", status, 0)])), 30);
            l.settle_run("o/r", 2, &pr, 20);
        }
        assert_eq!(l.callouts_for("o/r", &pr.head_sha), ["new"]);
    }

    #[test]
    fn ids_that_share_their_first_300_characters_are_different_tests() {
        let head = "p".repeat(MAX_NAME);
        let (red_id, green_id) = (format!("{head}::red"), format!("{head}::green"));
        let mut l = Ledger::default();
        l.record("o/r", "t", &batch_of(SHA, &scan(vec![case(&red_id, Status::Failed, 0), case(&green_id, Status::Passed, 0)])), 1);
        assert!(judge(&l).is_empty(), "one red and one green test of one run are not one flaky test: {:?}", judge(&l));
        // The same long id red in one run and green in another is still found; only its name is cut.
        l.record("o/r", "t", &batch_of(SHA, &scan(vec![case(&red_id, Status::Passed, 0)])), 2);
        let j = judge(&l);
        assert_eq!(j.len(), 1, "{j:?}");
        assert_eq!((j[0].test.chars().count(), j[0].commits, j[0].red, j[0].green), (MAX_NAME, 1, 1, 1));
    }

    #[test]
    fn a_batch_of_the_old_form_and_a_ledger_of_the_old_form_still_load() {
        // No `failed_hashes`: what a slot of an earlier build prints. The name is hashed as it comes.
        let h = short_hash("t::x");
        let old = format!(r#"{{"sha":"{SHA}","failed":["t::x"],"passed":["{h}"],"files":1,"refused":0,"cut":false}}"#);
        let d = std::env::temp_dir().join(format!("cipool-flaky-old-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        let s = d.to_str().unwrap();
        let mut fresh = Ledger::default();
        assert!(hand(&mut fresh, "o/r", "t", 0, false, &old, 1).unwrap().msg.contains("red=1 green=1"));
        let j = judge(&fresh);
        assert_eq!((j.len(), j[0].test.as_str()), (1, "t::x"));
        // `tests.json` as it was written before: same fields, the hash is that of the name.
        let file = format!(r#"{{"commits":[{{"repo":"o/r","job":"t","sha":"{SHA}","at":5,"tests":{{"{h}":[1,1]}},"names":{{"{h}":"t::x"}}}}]}}"#);
        std::fs::write(d.join("tests.json"), file).unwrap();
        let l = Ledger::load(s);
        assert_eq!((l.commits(), judge(&l).len()), (1, 1));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn batch_line_reads_the_build_dir_the_job_was_given_outside_its_checkout() {
        let d = std::env::temp_dir().join(format!("cipool-batch-{}-{}", std::process::id(), crate::util::now_ms()));
        let (co, kept) = (d.join("work/r/r"), d.join("cache/target/o_r/0"));
        std::fs::create_dir_all(co.join(".git")).unwrap();
        std::fs::write(co.join(".git/HEAD"), SHA).unwrap();
        std::fs::create_dir_all(kept.join("nextest/ci")).unwrap();
        let xml = "<testsuites><testsuite><testcase classname='c' name='red'><failure/></testcase><testcase classname='c' name='green'/></testsuite></testsuites>";
        std::fs::write(kept.join("nextest/ci/junit.xml"), xml).unwrap();
        let began = SystemTime::now() - std::time::Duration::from_secs(60);

        let b: Batch = serde_json::from_str(&batch_line(&co, &[kept.as_path()], began, &Globs::default()).expect("a line")).unwrap();
        assert_eq!((b.sha.as_str(), b.failed.as_slice(), b.passed.as_slice(), b.files), (SHA, &["c::red".to_string()][..], &[short_hash("c::green")][..], 1));
        assert_eq!(b.failed_hashes, [short_hash("c::red")]);
        assert_eq!(batch_line(&co, &[], began, &Globs::default()), None, "the checkout alone holds no result");
        let later = SystemTime::now() + std::time::Duration::from_secs(3600);
        assert_eq!(batch_line(&co, &[kept.as_path()], later, &Globs::default()), None, "a report older than the job is not its result");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn began_is_the_time_the_job_started() {
        let t = began(Instant::now() - std::time::Duration::from_secs(90));
        let ago = SystemTime::now().duration_since(t).unwrap().as_secs();
        assert!((90..95).contains(&ago), "{ago}");
    }

    #[test]
    fn the_section_is_empty_without_data_and_lists_flaky_tests() {
        assert_eq!(section(&Ledger::default()), "");
        let mut l = Ledger::default();
        l.record("o/r", "t", &batch_of(SHA, &scan(vec![case("a|b", Status::Failed, 0)])), 1);
        assert!(section(&l).contains("没有发现"));
        l.record("o/r", "t", &batch_of(SHA, &scan(vec![case("a|b", Status::Passed, 0)])), 2);
        let s = section(&l);
        assert!(s.contains("| o/r | a\\|b | 1 | 1 | 1 |") && s.contains("0123456789"), "{s}");
    }
}

