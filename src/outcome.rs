//! What happens to a job after it ends. One table, decided from facts the pool measured
//! itself and the result GitHub reported. No log text is read, so the language a tool prints
//! in does not matter.
//!
//! A job is always in exactly one state:
//!
//!   queued -> running -> passed
//!                     -> left         (someone cancelled it)
//!                     -> again(why)   (the machine failed it: the pool runs it again)
//!                     -> back(why)    (the change failed it: its author acts)
//!   again  -> queued                  (while attempts remain)
//!          -> given up                (attempts used: a person looks once)

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The pool or the machine stopped while the job ran.
    Stopped,
    DiskFull,
    /// Killed at its own memory limit, and the limit can still grow.
    Memory,
    /// The slot ended and nothing reported how.
    Lost,
    /// The job reached a runner started for the other kind of job (the repository's own code
    /// or a fork's), and the hook stopped it before its first step.
    WrongRunner,
    /// Killed at its memory limit when the limit already is all this machine gives jobs.
    TooBig,
    TimeLimit,
    /// It ran to its end and said no.
    Failed,
    /// Its log says it broke on what a slot kept of an earlier job. Not known from the slot's
    /// measurements: the pool read the log, removed what the slot kept, and runs it again.
    Kept,
    /// Every red test in the failed jobs is quarantined or known flaky: it failed, but not for
    /// the change. Decided once the run is over and GitHub has said which branch it was on.
    Flaky,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Passed,
    Left,
    Again(Why),
    Back(Why),
}

/// What the slot measured when it ended. `None` for the whole struct means the slot vanished.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Slot {
    /// Why the slot says it ended: "" (the runner finished), "stdin", "disk", "max", "idle".
    pub ended: String,
    /// The pool closed it: "stop", "drain", "idle".
    pub closed: String,
    pub oom: u64,
    pub peak_mb: u64,
    pub limit_mb: u64,
}

/// Killed for its own use, not as a bystander of another job's: it was at 90% of its limit.
pub fn own_oom(s: &Slot) -> bool {
    s.oom > 0 && s.peak_mb.saturating_mul(10) >= s.limit_mb.saturating_mul(9)
}

/// `result` is GitHub's word for the job: "succeeded", "failed", "canceled", or "" when it
/// never reported one. `budget_mb` is the most memory one job may ever get here.
pub fn next(result: &str, slot: Option<&Slot>, budget_mb: u64) -> Next {
    match result {
        "succeeded" => return Next::Passed,
        "canceled" | "cancelled" => return Next::Left,
        _ => {}
    }
    let Some(s) = slot else { return Next::Again(Why::Lost) };
    if s.ended == "disk" {
        return Next::Again(Why::DiskFull);
    }
    if s.ended == "wrong" {
        return Next::Again(Why::WrongRunner);
    }
    if s.ended == "stdin" || s.closed == "stop" || s.closed == "drain" {
        return Next::Again(Why::Stopped);
    }
    if own_oom(s) {
        return if s.limit_mb >= budget_mb { Next::Back(Why::TooBig) } else { Next::Again(Why::Memory) };
    }
    if s.ended == "max" {
        return Next::Back(Why::TimeLimit);
    }
    if result.is_empty() { Next::Again(Why::Lost) } else { Next::Back(Why::Failed) }
}

/// A run the change failed becomes one the pool runs again when `excused`: every failed job
/// failed only on tests that are quarantined or known flaky. Nothing else is changed.
pub fn excuse(next: Next, excused: bool) -> Next {
    match next {
        Next::Back(Why::Failed) if excused => Next::Again(Why::Flaky),
        n => n,
    }
}

/// Runs of one workflow run GitHub has made so far, against how many the pool will cause.
/// The count lives on GitHub (`run_attempt`), so a restart of the pool cannot lose it.
pub const MAX_ATTEMPTS: u64 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// The run is still going: its other jobs must end before it can be run again.
    Wait,
    Rerun,
    GiveUp,
    /// Someone already ran it again, or it is gone.
    Drop,
}

/// `status` and `attempt` as GitHub reports the run now; `seen` is the attempt that failed.
#[cfg(test)]
pub fn act(status: &str, attempt: u64, seen: u64) -> Act {
    act_within(status, attempt, seen, MAX_ATTEMPTS)
}

/// `act` with the run's attempt limit given: reruns for tests may be asked for more than `MAX_ATTEMPTS`.
pub fn act_within(status: &str, attempt: u64, seen: u64, max: u64) -> Act {
    if attempt > seen {
        Act::Drop
    } else if status != "completed" {
        Act::Wait
    } else if attempt >= max {
        Act::GiveUp
    } else {
        Act::Rerun
    }
}

/// A job that broke on what a slot kept is run again after the pool removed it, once per run:
/// the first attempt only. If the second breaks the same way, what the slot kept was not the
/// whole cause, and a person hears of it instead of a third and fourth try changing nothing.
pub fn repair_once(attempt: u64) -> bool {
    attempt <= 1
}

/// One word per reason, for what the pool keeps on disk across a restart.
const CODES: &[(Why, &str)] = &[(Why::Stopped, "stopped"), (Why::DiskFull, "disk"), (Why::Memory, "memory"), (Why::Lost, "lost"), (Why::WrongRunner, "wrong"), (Why::TooBig, "toobig"), (Why::TimeLimit, "time"), (Why::Failed, "failed"), (Why::Kept, "kept"), (Why::Flaky, "flaky")];

pub fn code(w: Why) -> &'static str {
    CODES.iter().find(|c| c.0 == w).map(|c| c.1).unwrap_or("stopped")
}

pub fn from_code(s: &str) -> Option<Why> {
    CODES.iter().find(|c| c.1 == s).map(|c| c.0)
}

pub fn words(w: Why) -> &'static str {
    match w {
        Why::Stopped => "the pool stopped while the job ran",
        Why::DiskFull => "the disk filled up",
        Why::Memory => "the job was killed at its memory limit; the limit is raised",
        Why::Lost => "the slot ended without a result",
        Why::WrongRunner => "the job reached a runner started for another kind of job",
        Why::TooBig => "the job needs more memory than this machine gives jobs",
        Why::TimeLimit => "the job ran past its time limit",
        Why::Failed => "the job ran to its end and failed",
        Why::Kept => "the job broke on files an earlier job left in the slot; the pool removed them",
        Why::Flaky => "every red test is quarantined or known flaky, not the change's",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(ended: &str, closed: &str, oom: u64, peak: u64, limit: u64) -> Slot {
        Slot { ended: ended.into(), closed: closed.into(), oom, peak_mb: peak, limit_mb: limit }
    }

    #[test]
    fn every_ending_has_exactly_one_next_state() {
        let ok = slot("", "", 0, 500, 4000);
        assert_eq!(next("succeeded", Some(&ok), 9000), Next::Passed);
        assert_eq!(next("succeeded", None, 9000), Next::Passed);
        assert_eq!(next("canceled", Some(&ok), 9000), Next::Left);
        assert_eq!(next("failed", Some(&ok), 9000), Next::Back(Why::Failed));
        assert_eq!(next("failed", None, 9000), Next::Again(Why::Lost));
        assert_eq!(next("", Some(&ok), 9000), Next::Again(Why::Lost));
        assert_eq!(next("failed", Some(&slot("disk", "", 0, 500, 4000)), 9000), Next::Again(Why::DiskFull));
        assert_eq!(next("failed", Some(&slot("stdin", "", 0, 500, 4000)), 9000), Next::Again(Why::Stopped));
        assert_eq!(next("failed", Some(&slot("wrong", "", 0, 500, 4000)), 9000), Next::Again(Why::WrongRunner));
        assert_eq!(next("failed", Some(&slot("", "stop", 0, 500, 4000)), 9000), Next::Again(Why::Stopped));
        assert_eq!(next("failed", Some(&slot("max", "", 0, 500, 4000)), 9000), Next::Back(Why::TimeLimit));
    }

    #[test]
    fn memory_is_the_machines_fault_only_while_the_limit_can_grow() {
        assert_eq!(next("failed", Some(&slot("", "", 1, 3900, 4000)), 9000), Next::Again(Why::Memory));
        assert_eq!(next("failed", Some(&slot("", "", 1, 8900, 9000)), 9000), Next::Back(Why::TooBig));
        // Killed as a bystander far below its own limit: its failure is not about memory.
        assert_eq!(next("failed", Some(&slot("", "", 1, 800, 4000)), 9000), Next::Back(Why::Failed));
    }

    #[test]
    fn what_a_slot_kept_is_mended_once_per_run_and_survives_a_restart() {
        assert!(repair_once(1) && !repair_once(2) && !repair_once(3));
        assert_eq!(from_code(code(Why::Kept)), Some(Why::Kept));
        assert!(words(Why::Kept).contains("removed"));
    }

    #[test]
    fn a_failure_on_excused_tests_is_run_again_and_nothing_else_is_touched() {
        assert_eq!(excuse(Next::Back(Why::Failed), true), Next::Again(Why::Flaky));
        assert_eq!(excuse(Next::Back(Why::Failed), false), Next::Back(Why::Failed));
        assert_eq!(excuse(Next::Back(Why::TimeLimit), true), Next::Back(Why::TimeLimit), "only a plain failure can be excused");
        assert_eq!(excuse(Next::Passed, true), Next::Passed);
        assert_eq!(from_code(code(Why::Flaky)), Some(Why::Flaky), "it survives a restart");
    }

    #[test]
    fn a_run_is_run_again_only_when_finished_and_only_so_often() {
        assert_eq!(act("in_progress", 1, 1), Act::Wait);
        assert_eq!(act("completed", 1, 1), Act::Rerun);
        assert_eq!(act("completed", 2, 2), Act::Rerun);
        assert_eq!(act("completed", 3, 3), Act::GiveUp);
        assert_eq!(act("queued", 2, 1), Act::Drop);
    }
}
