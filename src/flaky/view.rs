//! What the kept records say about each test, read out: health rows, one test's history over the
//! kept commits. Pure reads of a `Ledger`.

use super::workflow::{split_hkey, Scope};
use super::{short_hash, Ledger};
use serde::Serialize;
use std::collections::BTreeMap;

/// One test's health on one branch and job.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Row {
    pub repo: String,
    pub branch: String,
    pub job: String,
    /// The workflow file (empty: recorded before it was known).
    pub workflow: String,
    /// `low`, `medium` or `high`: how much the test's failures cost CI (`testhealth::impact`).
    pub impact: &'static str,
    pub test: String,
    pub health: crate::testhealth::View,
    pub since: u64,
    /// Runs and fails counted since the test first failed (what its health rests on).
    pub runs: u32,
    pub fails: u32,
    /// Executions of the test by its job on its branch, and how many were red, over a rolling
    /// window of at most `seen::WINDOW` runs kept per test on tracked branches (`flaky::seen`,
    /// pull request traffic does not touch it): what the impact tier is the share of.
    pub window_runs: u32,
    pub window_red: u32,
    pub evidence: u32,
    pub first_seen: u64,
    pub last_seen: u64,
    pub last_fail_sha: String,
    pub confidence: String,
    pub actionable: bool,
}

/// Every test that ever failed on a tracked branch, with how it reads now.
pub fn rows(l: &Ledger, now: u64) -> Vec<Row> {
    let mut v: Vec<Row> = l
        .health
        .iter()
        .filter_map(|(k, h)| {
            let (repo, branch, job, workflow) = split_hkey(k)?;
            let last = l.jobs.get(&Scope::new(repo, branch, workflow, job).job_key()).copied().unwrap_or(0);
            let hash = k.split('\t').nth(3).unwrap_or("");
            let (wr, wruns) = l.window_of(repo, workflow, hash, branch, job);
            Some(Row {
                repo: repo.into(),
                branch: branch.into(),
                job: job.into(),
                workflow: workflow.into(),
                impact: crate::testhealth::impact(wr, wruns),
                window_runs: wruns,
                window_red: wr,
                test: h.name.clone(),
                health: crate::testhealth::view(h, now, last),
                since: h.since,
                runs: h.runs,
                fails: h.fails,
                evidence: h.evidence,
                first_seen: h.first_seen,
                last_seen: h.last_seen,
                last_fail_sha: h.last_fail_sha.clone(),
                confidence: crate::testhealth::confidence(h),
                actionable: crate::testhealth::actionable(h, now),
            })
        })
        .collect();
    v.sort_by(|a, b| (a.health as u8).cmp(&(b.health as u8)).then(b.last_seen.cmp(&a.last_seen)).then(a.test.cmp(&b.test)));
    v
}

/// How the tracked branches read a test of `job` in `workflow` (any branch of the repository;
/// "": the records made before workflows were told apart, which answer for no workflow): the rows for that test, for deciding whether a red test is already known.
pub fn known(l: &Ledger, repo: &str, job: &str, workflow: &str, test: &str, now: u64) -> Vec<Row> {
    let h = short_hash(test);
    rows(l, now).into_iter().filter(|r| r.repo == repo && r.job == job && r.workflow == workflow && short_hash(&r.test) == h).collect()
}

/// A test's record over the kept commits: how often it failed, when, and in which jobs.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Hist {
    pub repo: String,
    pub test: String,
    pub red: u32,
    pub green: u32,
    pub commits: u32,
    pub first_at: u64,
    pub last_at: u64,
    pub last_red_at: u64,
    pub jobs: Vec<String>,
    pub failure_rate: f64,
    /// 95% Wilson interval of the failure rate: how far the counts let it be trusted.
    pub low: f64,
    pub high: f64,
}

pub fn wilson(red: u32, n: u32) -> (f64, f64) {
    if n == 0 {
        return (0.0, 1.0);
    }
    let (p, n, z) = (f64::from(red) / f64::from(n), f64::from(n), 1.96f64);
    let d = 1.0 + z * z / n;
    let c = p + z * z / (2.0 * n);
    let m = z * ((p * (1.0 - p) + z * z / (4.0 * n)) / n).sqrt();
    (((c - m) / d).max(0.0), ((c + m) / d).min(1.0))
}

impl Hist {
    pub fn words(&self) -> String {
        format!("{} red of {} runs on {} commits = {:.1}% (95% between {:.1}% and {:.1}%)", self.red, self.red + self.green, self.commits, self.failure_rate * 100.0, self.low * 100.0, self.high * 100.0)
    }
}

/// Every test that was red at least once in the kept records. Fork results are not there.
pub fn history(l: &Ledger) -> Vec<Hist> {
    let mut names: BTreeMap<(&str, &str), &str> = BTreeMap::new();
    for c in &l.commits {
        for (h, n) in &c.names {
            names.insert((c.repo.as_str(), h.as_str()), n.as_str());
        }
    }
    let mut out: BTreeMap<(&str, &str), Hist> = BTreeMap::new();
    for c in &l.commits {
        for (h, [red, green]) in &c.tests {
            let Some(name) = names.get(&(c.repo.as_str(), h.as_str())) else { continue };
            let e = out.entry((c.repo.as_str(), h.as_str())).or_insert_with(|| Hist { repo: c.repo.clone(), test: (*name).to_string(), red: 0, green: 0, commits: 0, first_at: u64::MAX, last_at: 0, last_red_at: 0, jobs: Vec::new(), failure_rate: 0.0, low: 0.0, high: 1.0 });
            e.red += red;
            e.green += green;
            e.commits += 1;
            e.first_at = e.first_at.min(c.at);
            e.last_at = e.last_at.max(c.at);
            if *red > 0 {
                e.last_red_at = e.last_red_at.max(c.at);
            }
            if !e.jobs.contains(&c.job) {
                e.jobs.push(c.job.clone());
            }
        }
    }
    let mut v: Vec<Hist> = out.into_values().collect();
    for e in &mut v {
        let n = e.red + e.green;
        e.failure_rate = if n == 0 { 0.0 } else { f64::from(e.red) / f64::from(n) };
        (e.low, e.high) = wilson(e.red, n);
        e.jobs.sort();
    }
    v.sort_by(|a, b| b.failure_rate.partial_cmp(&a.failure_rate).unwrap_or(std::cmp::Ordering::Equal).then(b.last_at.cmp(&a.last_at)).then(a.test.cmp(&b.test)));
    v
}

