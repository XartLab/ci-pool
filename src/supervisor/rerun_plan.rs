//! Decide which runs can proceed from the observations collected in one round.
use super::*;

/// What GitHub says of a run now.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Look {
    Run { status: String, conclusion: String, attempt: u64 },
    /// The run does not exist any more (404): nothing left to do.
    Gone(String),
    /// GitHub did not answer: try again next round.
    Failed(String),
}

/// The removal of what the slots keep of the repository, run on another thread.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Mend {
    None,
    Running,
    /// How it ended: (slots emptied, slots in use and left), or why not.
    Done(Result<(usize, usize), String>),
}

/// Whether the failed run's log names files a slot kept of an earlier job (a call to GitHub, so
/// it is asked only when the answer decides something).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Kept {
    Unknown,
    Yes,
    No,
}

/// What the test results of a failed run say (read only for a run that failed and is over, when
/// `[tests] rerun_flaky` is on): every failed job failed only on tests that are quarantined or
/// known flaky, so the change is not to blame.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Flaky {
    No,
    Yes { words: String, secs: u64 },
}

/// Everything `plan_round` needs to know about one run waiting to be acted on.
#[derive(Clone, Debug)]
pub(super) struct Facts {
    pub(super) repo: String,
    pub(super) run_id: u64,
    pub(super) next: outcome::Next,
    /// The attempt that failed.
    pub(super) seen: u64,
    pub(super) look: Look,
    pub(super) mend: Mend,
    pub(super) kept: Kept,
    pub(super) flaky: Flaky,
    pub(super) green: Vec<super::green::Request>,
    pub(super) available: u64,
    /// Reruns for tests the settings allow (`flaky::attempts`).
    pub(super) attempts: u64,
    /// The run's changed files are needed and not yet known: it is not decided this round.
    pub(super) hold: bool,
    /// How many rounds in a row GitHub could not be asked about the run, for how long, and whether
    /// the run still owes a note (see `lookup_exhausted`, `owes_note`).
    pub(super) look_fails: u32,
    pub(super) failing_secs: u64,
    pub(super) owes_note: bool,
    /// How long ago GitHub was asked to run the run again, when it was (`Rerun::asked_at`).
    pub(super) asked_ago: Option<u64>,
}

/// After GitHub was asked to run a run again it is not asked again for this long, whatever the lists
/// say: they lag behind what it accepted (7 s measured, `HELD_AFTER_SECS`), and the attempt count
/// that says "already run again" may not show it yet. A request that was refused is not waited for.
pub(super) const ASKED_WAIT_SECS: u64 = 180;

/// What the executor does for one run.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Act {
    /// Leave it for the next round.
    Keep,
    /// Leave it, and read the answer of the removal soon.
    Mending,
    /// Nothing left to do for it.
    Forget,
    /// GitHub could not be asked about the run for too long: log `log`, say so on its pull
    /// request when `say` (the run still owes a note), and forget it.
    GiveUp { log: String, say: bool },
    /// The answer to `Kept` is needed first.
    AskKept,
    /// Remove what the slots keep of the repository, off this thread.
    StartMend,
    /// Say how the run stands (a note on its pull request), log `log`, and forget it.
    Say { state: note::State, log: Option<String> },
    /// Ask GitHub to run its failed jobs again; `event` is the line the note keeps.
    Rerun { why: outcome::Why, attempt: u64, event: String },
    Green { requests: Vec<super::green::Request>, skipped: Vec<usize> },
    /// The removal freed something: log `log`, the reason becomes `Kept`, and `then` follows.
    Mended { log: String, then: Box<Act> },
    /// Only flaky tests failed: log `log`, remember what was said of them and what the rerun
    /// costs (`secs`), the reason becomes `Flaky`, and `then` follows.
    Excused { log: String, words: String, secs: u64, then: Box<Act> },
}

/// Decides, for every run, what to do now. No GitHub, no clock but `at` (wall seconds).
pub(super) fn plan_round(facts: &[Facts], at: u64) -> Vec<Act> {
    let mut reserved = std::collections::HashMap::new();
    facts.iter().map(|f| {
        let used = reserved.entry(&f.repo).or_insert(0u64);
        let mut reserve = |secs| {
            if secs > f.available.saturating_sub(*used) { return false; }
            *used += secs;
            true
        };
        match plan_one(f, at) {
            Act::Green { mut requests, mut skipped } => {
                requests.retain(|j| {
                    if reserve(j.secs) { return true; }
                    skipped.push(j.index);
                    false
                });
                Act::Green { requests, skipped }
            }
            Act::Excused { secs, ref then, .. } if matches!(**then, Act::Rerun { .. }) && !reserve(secs) => {
                Act::Say { state: note::State::Red, log: Some(format!("run {}: rerun budget exhausted", f.run_id)) }
            }
            other => other,
        }
    }).collect()
}

pub(super) fn plan_one(f: &Facts, at: u64) -> Act {
    if f.hold && !matches!(f.look, Look::Gone(_)) {
        return Act::Keep;
    }
    let (status, conclusion, attempt) = match &f.look {
        Look::Gone(_) => return Act::Forget,
        Look::Failed(e) if lookup_exhausted(f.look_fails, f.failing_secs) => {
            let log = format!("rerun repo={} run={} given up: GitHub could not be asked about it for {} rounds over {} h (last: {e}) | the run is not watched any more", f.repo, f.run_id, f.look_fails, f.failing_secs / 3600);
            return Act::GiveUp { log, say: f.owes_note };
        }
        Look::Failed(_) => return Act::Keep,
        Look::Run { status, conclusion, attempt } => (status.as_str(), conclusion.as_str(), *attempt),
    };
    if status == "completed" && conclusion == "success" && !f.green.is_empty() {
        return Act::Green { requests: f.green.clone(), skipped: Vec::new() };
    }
    // Every failed job failed only on quarantined or known flaky tests: not the change's fault.
    // Once, on the first attempt, the failed jobs run again; later it is only said.
    if let Flaky::Yes { words, secs } = &f.flaky {
        if f.next == outcome::Next::Back(outcome::Why::Failed) && status == "completed" && conclusion != "success" {
            return plan_flaky(f, words, *secs, status, attempt, at);
        }
    }
    let why = match f.next {
        outcome::Next::Again(why) => why,
        // Nothing to run again: once the whole run is over, say how it stands.
        _ if status != "completed" => return Act::Keep,
        _ => return plan_over(f, conclusion, attempt, status, at),
    };
    by_attempt(f, why, status, attempt, at)
}

/// A failed run whose red tests are all excused.
fn plan_flaky(f: &Facts, words: &str, secs: u64, status: &str, attempt: u64, at: u64) -> Act {
    if attempt <= f.attempts {
        let log = format!("outcome repo={} run={} next=Again(Flaky) | {words}", f.repo, f.run_id);
        let again = Facts { next: outcome::excuse(f.next, true), ..f.clone() };
        return Act::Excused { log, words: words.to_string(), secs, then: Box::new(by_attempt(&again, outcome::Why::Flaky, status, attempt, at)) };
    }
    let log = format!("outcome repo={} run={} attempt={attempt}: failed again on flaky tests only | {words}", f.repo, f.run_id);
    Act::Say { state: note::State::Flaky { tests: words.to_string(), again: false }, log: Some(log) }
}

/// A run that is over and has nothing to run again.
fn plan_over(f: &Facts, conclusion: &str, attempt: u64, status: &str, at: u64) -> Act {
    let red = conclusion != "success";
    let say = |state: note::State, log: Option<String>| Act::Say { state, log };
    let end = || say(if red { note::State::Red } else { note::State::Passed }, None);
    let label = format!("kept state repo={} run={}", f.repo, f.run_id);
    match &f.mend {
        // A run that failed on what a slot kept is not the change's fault: remove what the
        // slots keep of the repository, and run it again (the first attempt only, so a failure
        // that stays is not repeated for nothing).
        Mend::None if red && outcome::repair_once(attempt) => match f.kept {
            Kept::Unknown => Act::AskKept,
            Kept::Yes => Act::StartMend,
            Kept::No => end(),
        },
        Mend::None => end(),
        Mend::Running => Act::Mending,
        Mend::Done(Ok((emptied, busy))) if *emptied > 0 => {
            let log = format!("{label}: the log names files a slot kept of an earlier job; removed what {emptied} slot(s) keep of the repository ({busy} in use, left)");
            Act::Mended { log, then: Box::new(by_attempt(f, outcome::Why::Kept, status, attempt, at)) }
        }
        Mend::Done(Ok((_, busy))) => say(note::State::Red, Some(format!("{label}: the log names files a slot kept of an earlier job, but no idle slot holds the repository ({busy} in use): not run again"))),
        Mend::Done(Err(e)) => say(note::State::Red, Some(format!("{label}: {e}"))),
    }
}

/// A run with a reason to run again: GitHub's attempt count decides.
fn by_attempt(f: &Facts, why: outcome::Why, status: &str, attempt: u64, at: u64) -> Act {
    let max = if why == outcome::Why::Flaky { outcome::MAX_ATTEMPTS.max(f.attempts + 1) } else { outcome::MAX_ATTEMPTS };
    match outcome::act_within(status, attempt, f.seen, max) {
        outcome::Act::Wait => Act::Keep,
        outcome::Act::Drop => Act::Forget,
        outcome::Act::GiveUp => {
            let log = format!("rerun repo={} run={} given up after {attempt} attempts: {} | a person has to look at this run", f.repo, f.run_id, outcome::words(why));
            Act::Say { state: note::State::Person { why: outcome::words(why).to_string(), attempts: attempt }, log: Some(log) }
        }
        outcome::Act::Rerun if f.asked_ago.is_some_and(|a| a < ASKED_WAIT_SECS) => Act::Keep,
        outcome::Act::Rerun if f.asked_ago.is_some() => Act::Say { state: note::State::Red, log: Some(format!("run {}: no new attempt observed after request", f.run_id)) },
        outcome::Act::Rerun => Act::Rerun { why, attempt, event: format!("{} {}: run again (attempt {})", fmt_iso(at), outcome::words(why), attempt + 1) },
    }
}

