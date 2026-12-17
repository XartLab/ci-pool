//! What a step is limited by (`Limits`) and what it did (`Did`).
use super::*;

#[derive(Clone, Debug)]
pub struct Limits {
    pub batch_max: usize,
    /// A batch whose runs have not finished after this long counts as failed. 0: no limit.
    pub timeout_secs: u64,
    /// A batch no workflow has picked up after this long counts as failed. 0: no limit.
    pub no_ci_secs: u64,
    /// Land a batch without a second test when its result holds exactly the files of one of
    /// its pull requests whose own checks are green: CI has already seen that content.
    pub skip_identical: bool,
    /// Reuse a failure too: content CI already failed on is treated as failed without a rerun.
    /// Saves one run per bisection; turn off where failures are often flaky.
    pub reuse_red: bool,
    /// A red batch has its failed jobs run again this many times before it is split or ejected.
    /// 0: no rerun.
    pub retries: u32,
    /// How batches are sized, waited for, tested side by side and cut when they fail.
    pub plan: Plan,
    /// How long to leave GitHub alone after it refused to move the base branch.
    pub backoff: Backoff,
    /// A base branch moved by someone else's hand stops the batch under test at once (`always`).
    /// False (`never`): its runs go on; the landing, which only fast-forwards, still refuses it.
    pub reset_on_external_merge: bool,
    /// How many pull requests one pass may write words on when a pause, a freeze or a restored
    /// file changes what every queued one is told (`announce`, `resumed`); the rest follow on the
    /// passes after. 0 is taken as 1: nothing is never told.
    pub told: usize,
    /// The priority rules, in the order they are tried.
    pub rules: Vec<priority::Rule>,
    /// How many times a batch's test may be stopped for higher priorities: after that it runs to its verdict.
    pub max_interruptions: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Did {
    Idle,
    Waiting(Vec<u64>),
    Started(Vec<u64>),
    Merged(Vec<u64>),
    /// Landed without a second test: the result is identical to this pull request, already green.
    MergedAsTested(Vec<u64>, u64),
    /// Landed without a test: CI already passed on exactly this content on the test branch.
    MergedKnown(Vec<u64>),
    /// Landed by merging into a base that had moved since the batch was built, in a mode where
    /// batches do not wait for each other and nothing that reached the base meanwhile shares a scope
    /// with the batch: the base as it was and the batch were never tested together.
    MergedCombined(Vec<u64>),
    /// The merge commit of these pull requests is made off to the side and noted; the base moves to it in
    /// the next step (so that what was made is on disk before the base moves).
    Preparing(Vec<u64>),
    /// A batch failed on a base that holds a merge nothing tested together, or the base is red: its
    /// members (and the waiting ones) are held, not taken out. The words say why.
    BaseInDoubt(Vec<u64>, String),
    /// A failed batch was cut: the pull requests of its first part, and all the others (the other
    /// parts and the one set aside).
    Split(Vec<u64>, Vec<u64>, String),
    Ejected(u64, String),
    /// Several pull requests left together, each told the same reason (a split that may go no
    /// further, or untested ones a last round could not reach).
    EjectedAll(Vec<u64>, String),
    /// Fewer pull requests are ready than the batch should hold, and it waits for more:
    /// (ready, wanted, seconds left to wait).
    Filling(Vec<u64>, usize, u64),
    /// The checks that failed in the batch failed again in its part, whose other runs were
    /// stopped: the culprit is in it.
    StoppedEarly(Vec<u64>, Vec<String>),
    Rebuild(Vec<u64>),
    /// Ready, but GitHub's own state keeps every one of them out for now.
    Held(Vec<(u64, String)>),
    /// A freeze holds back every pull request of the batch that went green: it waits, tested,
    /// and lands when the freeze lifts, without a second test.
    Frozen(String),
    /// A person paused the queue (the reason): nothing is tested and nothing lands.
    Paused(String),
    /// The batch went green and waits for its merge window to open: (members, what it waits for).
    Scheduled(Vec<u64>, String),
    /// The batch gave up the test branch because a freeze or a closed merge window holds back
    /// the members in the second list: (members tested again first, members put behind, why).
    Yielded(Vec<u64>, Vec<u64>, String),
    /// CI was cancelled on the batch and is running again: a cancelled run says nothing about
    /// the content, so nothing is split or taken out.
    Retried(Vec<u64>, u32, u32),
    /// CI failed on the batch and its failed jobs are running again: (members, this attempt,
    /// attempts allowed before it is split or taken out).
    RetriedRed(Vec<u64>, u32, u32),
    /// The test was stopped because the second list left the queue or got a new commit while
    /// it ran. The first list goes on without them.
    CalledOff(Vec<u64>, Vec<u64>),
    /// GitHub refuses to move the base branch for a reason that is not "it moved": (members, what
    /// GitHub said, how often in a row, seconds until the next try).
    Refused(Vec<u64>, String, u32, u64),
    /// A merge commit that was made for these pull requests will not be moved to (it could not be, or
    /// not in time): they are judged again on the base as it is. The words say why.
    Unprepared(Vec<u64>, String),
    /// A queue that lost its state is looking on GitHub for a landing a stopped one left open: the words say how far.
    Recovering(String),
    /// The batch failed for no member's own reason (someone else pushed to the test branch):
    /// every member was taken out, with the reason.
    Dropped(Vec<u64>, String),
    /// The test of a batch was stopped for pull requests of a higher priority whose rule allows
    /// it: (the batch that was stopped, the pull requests tested first, seconds of CI the batch
    /// had used, which are lost). The batch is tested again after them.
    Preempted(Vec<u64>, Vec<u64>, u64),
}
