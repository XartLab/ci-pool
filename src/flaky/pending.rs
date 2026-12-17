//! Results that wait for GitHub to say which branch their run was on. A job's results arrive when
//! the job ends; what branch the run was on, and whose code, is known only when GitHub answers
//! for the whole run (`Ledger::settle_run`). Until then they are kept here, bounded by bytes
//! (`[tests] pending_bytes`): when more waits than fits, the results of pull requests go first
//! (they only feed call-outs and the count of new tests) and then those of other runs (they feed
//! each test's health), each oldest first. What was dropped is counted in the ledger (`Dropped`)
//! and `doctor` says so.

use super::{Batch, Ledger};
use serde::{Deserialize, Serialize};

/// What a job's results say in numbers and nothing else: tests passed, failed (red at the end of
/// the job) and skipped. The one thing a fork's job gets shown of its own results.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl Counts {
    pub fn anonymous(line: &str) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Header { counts: Counts }
        serde_json::from_str::<Header>(line).map(|h| h.counts).map_err(|e| format!("anonymous counts: {e}"))
    }

    pub fn add(&mut self, o: Counts) {
        self.passed = self.passed.saturating_add(o.passed);
        self.failed = self.failed.saturating_add(o.failed);
        self.skipped = self.skipped.saturating_add(o.skipped);
    }

    /// `12 passed, 1 failed, 3 skipped`.
    pub fn words(&self) -> String {
        format!("{} passed, {} failed, {} skipped", self.passed, self.failed, self.skipped)
    }
}

/// What a job's test results line said, as far as the pool acts on it.
#[derive(Debug, PartialEq, Default)]
pub struct Handed {
    /// The line's numbers, whoever's job it was.
    pub counts: Counts,
    pub msg: String,
    /// Tests red at the end of the job (a test that failed and then passed on the runner's own
    /// retry is not red).
    pub red: Vec<String>,
    /// The `file` of each of `red` ("" when the report gave none).
    pub red_files: Vec<String>,
    pub green: Vec<(String, String)>,
    pub passed: Vec<String>,
    /// Every result file was read whole: nothing red can hide in a refused or cut file.
    pub complete: bool,
    /// What the repository's own file says (empty for code from outside the repository).
    pub optout_jobs: Vec<String>,
    pub optout_tests: Vec<String>,
    /// The job's name in the history when the repository pinned one; else empty.
    pub job: String,
}

/// How long results wait for GitHub's answer before they are given up on.
pub const PENDING_KEEP_SECS: u64 = 2 * 86_400;

/// What a run is, as far as is known when its job's results arrive (the job message carries the
/// event). Only decides what goes first when too much waits: GitHub's own answer decides the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    PullRequest,
    /// Anything else, and a run whose event is not known: kept longest.
    Branch,
}

impl Kind {
    pub fn of_event(event: &str) -> Kind {
        if event == "pull_request" || event == "pull_request_target" { Kind::PullRequest } else { Kind::Branch }
    }
}

/// A job's results that arrived before GitHub said which branch and pull request the run is
/// for, and whether it came from a fork. Nothing of it enters the history until it does.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Pending {
    pub(super) repo: String,
    pub(super) job: String,
    pub(super) run: u64,
    pub(super) at: u64,
    batch: Box<serde_json::value::RawValue>,
    #[serde(default)]
    slot: SlotReport,
    /// From a run of a pull request: the first to go when too much waits.
    #[serde(default)]
    pub(super) pr: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SlotReport {
    pub runner: String,
    pub seconds: u64,
    pub exited: bool,
}

pub(super) struct Opened {
    pub job: String,
    pub at: u64,
    pub batch: Batch,
}

impl Pending {
    pub(super) fn open(self, _: &super::SameRepository) -> Result<(Opened, SlotReport), String> {
        let batch: Batch = serde_json::from_str(self.batch.get()).map_err(|e| format!("test results line: {e}"))?;
        if !super::is_sha(&batch.sha) {
            return Err("test results line: not a commit".into());
        }
        Ok((Opened { job: self.job, at: self.at, batch }, self.slot))
    }
}

/// What was dropped from the waiting results, and when last: for `doctor`.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Dropped {
    pub pr: u32,
    pub branch: u32,
    /// Waited past `PENDING_KEEP_SECS` with GitHub never saying what the run was.
    pub expired: u32,
    pub at: u64,
    /// Last time the ledger shed history to stay within its file size limit.
    #[serde(default)]
    pub history_at: u64,
}

impl Dropped {
    pub fn total(&self) -> u32 {
        self.pr + self.branch + self.expired
    }
}

/// Which of the waiting results go when their bytes pass `cap`, as indices into `waiting` (each
/// `(from a pull request, bytes)`, oldest first): the pull requests' first, then the others,
/// each oldest first, no more than it takes.
pub fn evict(waiting: &[(bool, usize)], cap: usize) -> Vec<usize> {
    let mut total: usize = waiting.iter().map(|w| w.1).sum();
    let mut gone = Vec::new();
    for pr_first in [true, false] {
        for (i, (pr, bytes)) in waiting.iter().enumerate() {
            if total <= cap && waiting.len() - gone.len() <= super::HAD_MAX {
                break;
            }
            if *pr == pr_first {
                total -= bytes;
                gone.push(i);
            }
        }
    }
    gone.sort_unstable();
    gone
}

fn weigh(p: &Pending) -> usize {
    serde_json::to_vec(p).expect("pending results have string keys").len() + 1
}

impl Ledger {
    /// Sets a job's results aside until `settle_run` knows what run they belong to. Results that
    /// waited too long, and, past `cap` bytes, the ones `evict` names, are dropped and counted.
    #[cfg(test)]
    pub fn add_pending_with(&mut self, repo: &str, job: &str, run: u64, batch: Batch, at: u64, kind: Kind, cap: usize) {
        let raw = serde_json::value::to_raw_value(&batch).unwrap();
        self.enqueue(Pending { repo: repo.into(), job: job.into(), run, at, batch: raw, slot: SlotReport::default(), pr: kind == Kind::PullRequest }, cap);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn stage(&mut self, repo: &str, job: &str, run: u64, line: String, slot: SlotReport, at: u64, kind: Kind, cap: usize) -> Result<(), String> {
        if line.len() > super::MAX_LINE {
            return Err("test results line over the size bound".into());
        }
        let batch = serde_json::value::RawValue::from_string(line).map_err(|e| format!("test results line: {e}"))?;
        self.enqueue(Pending { repo: repo.into(), job: job.into(), run, at, batch, slot, pr: kind == Kind::PullRequest }, cap);
        Ok(())
    }

    pub fn discard(&mut self, repo: &str, run: u64) {
        self.pending.retain(|p| p.repo != repo || p.run != run);
    }

    fn enqueue(&mut self, item: Pending, cap: usize) {
        let at = item.at;
        self.pending.push(item);
        self.limit_pending(at, cap);
    }

    /// Apply the same ordering, expiry and byte accounting on recovery as on a job end.
    pub(super) fn limit_pending(&mut self, at: u64, cap: usize) -> bool {
        let before = self.pending.len();
        self.expire_pending(at);
        self.evict_pending(at, Some(cap));
        self.pending.len() != before
    }

    pub(super) fn expire_pending(&mut self, at: u64) {
        let before = self.pending.len();
        self.pending.retain(|p| at.saturating_sub(p.at) < PENDING_KEEP_SECS);
        let expired = before - self.pending.len();
        if expired != 0 {
            self.dropped.expired += expired as u32;
            self.dropped.at = at;
        }
    }

    /// Drops about half of the waiting bytes (`evict`), counted as dropped.
    pub(super) fn shed_pending(&mut self) {
        self.evict_pending(crate::util::now(), None);
    }

    fn evict_pending(&mut self, at: u64, cap: Option<usize>) {
        self.pending.sort_by_key(|p| p.at);
        let waiting: Vec<(bool, usize)> = self.pending.iter().map(|p| (p.pr, weigh(p))).collect();
        let cap = cap.unwrap_or_else(|| waiting.iter().map(|w| w.1).sum::<usize>() / 2);
        let mut gone = evict(&waiting, cap).into_iter().peekable();
        let mut index = 0;
        self.pending.retain(|p| {
            let remove = gone.next_if_eq(&index).is_some();
            index += 1;
            if remove {
                if p.pr {
                    self.dropped.pr += 1;
                } else {
                    self.dropped.branch += 1;
                }
                self.dropped.at = at;
            }
            !remove
        });
    }

    pub fn pending_runs(&self) -> Vec<(String, u64)> {
        let mut v: Vec<(String, u64)> = self.pending.iter().map(|p| (p.repo.clone(), p.run)).collect();
        v.sort();
        v.dedup();
        v
    }

    pub fn pending_total(&self) -> usize {
        self.pending.len()
    }

    /// Bytes the waiting results take in `tests.json`.
    pub fn pending_bytes(&self) -> usize {
        self.pending.iter().map(weigh).sum()
    }

    pub fn dropped(&self) -> &Dropped {
        &self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    /// A result of `tests` green tests: about 11 bytes each in `tests.json`.
    fn batch(tests: usize) -> Batch {
        Batch { sha: SHA.into(), passed: (0..tests).map(|i| format!("{i:08x}")).collect(), files: 1, ..Batch::default() }
    }

    #[test]
    fn what_goes_first_is_a_pull_request_result_then_the_oldest_and_never_more_than_it_takes() {
        // Oldest first: (pull request, bytes).
        let w = [(false, 100), (true, 100), (false, 100), (true, 100), (false, 100)];
        assert_eq!(evict(&w, 500), Vec::<usize>::new());
        assert_eq!(evict(&w, 450), vec![1], "one pull request result is enough");
        assert_eq!(evict(&w, 300), vec![1, 3], "both pull request results, the others stay");
        assert_eq!(evict(&w, 200), vec![0, 1, 3], "then the oldest of the others");
        assert_eq!(evict(&w, 0), vec![0, 1, 2, 3, 4]);
        assert_eq!(evict(&[(false, 900)], 100), vec![0], "one result larger than the whole bound cannot stay");
    }

    #[test]
    fn twenty_one_jobs_of_pull_requests_do_not_push_out_a_default_branch_result() {
        // Before: the 21st result pushed the oldest out, whatever it was: a default-branch run's
        // results, waiting for GitHub's answer, were the first to go.
        let mut l = Ledger::default();
        let cap = 1 << 20;
        l.add_pending_with("o/r", "test", 1, batch(100), 10, Kind::Branch, cap);
        for run in 2..=60 {
            l.add_pending_with("o/r", "test", run, batch(100), 10 + run, Kind::PullRequest, cap);
        }
        assert_eq!(l.pending_total(), 60, "sixty small results fit a megabyte: none is dropped for their number");
        assert!(l.pending_runs().contains(&("o/r".to_string(), 1)));
        assert_eq!(l.dropped(), &Dropped::default());
    }

    #[test]
    fn past_the_byte_bound_pull_request_results_go_first_and_the_drop_is_counted() {
        let mut l = Ledger::default();
        let one = {
            l.add_pending_with("o/r", "test", 1, batch(500), 1, Kind::Branch, usize::MAX);
            l.pending_bytes()
        };
        // Room for six results of that size.
        let cap = one * 6 + one / 2;
        for run in 2..=3 {
            l.add_pending_with("o/r", "test", run, batch(500), run, Kind::Branch, cap);
        }
        for run in 4..=20 {
            l.add_pending_with("o/r", "test", run, batch(500), run, Kind::PullRequest, cap);
        }
        assert!(l.pending_bytes() <= cap, "{} of {cap}", l.pending_bytes());
        let kept: Vec<u64> = l.pending_runs().into_iter().map(|r| r.1).collect();
        assert_eq!(kept, vec![1, 2, 3, 18, 19, 20], "the three branch results stay, the newest three pull request results fill the rest");
        assert_eq!((l.dropped().pr, l.dropped().branch, l.dropped().at), (14, 0, 20));
        // Now only results of other runs arrive: the oldest of them go, and that is counted apart.
        for run in 21..=24 {
            l.add_pending_with("o/r", "test", run, batch(500), run, Kind::Branch, cap);
        }
        assert!(l.pending_bytes() <= cap);
        let kept: Vec<u64> = l.pending_runs().into_iter().map(|r| r.1).collect();
        assert_eq!(kept, vec![2, 3, 21, 22, 23, 24], "the three pull request results made room for three of the four newcomers, then the oldest branch result went");
        assert_eq!((l.dropped().pr, l.dropped().branch), (17, 1));
    }

    #[test]
    fn results_that_waited_two_days_are_given_up_on_and_counted_as_such() {
        let mut l = Ledger::default();
        l.add_pending_with("o/r", "t", 1, batch(5), 100, Kind::Branch, 1 << 20);
        l.add_pending_with("o/r", "t", 2, batch(5), 100 + PENDING_KEEP_SECS + 1, Kind::Branch, 1 << 20);
        assert_eq!(l.pending_total(), 1);
        assert_eq!((l.dropped().expired, l.dropped().pr, l.dropped().branch), (1, 0, 0));
    }

    #[test]
    fn the_kind_of_a_run_comes_from_its_event() {
        assert_eq!(Kind::of_event("pull_request"), Kind::PullRequest);
        assert_eq!(Kind::of_event("pull_request_target"), Kind::PullRequest);
        for e in ["push", "merge_group", "schedule", "workflow_dispatch", ""] {
            assert_eq!(Kind::of_event(e), Kind::Branch, "{e:?}: not known to be a pull request, so kept");
        }
    }
}
