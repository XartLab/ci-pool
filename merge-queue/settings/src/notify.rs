//! The kinds of queue event a notification may be sent for (`notify_events`): the events of the
//! queue's event log, by the name the log writes. merge-queue's `notify` maps each event of the
//! log to one of these with a `match` that has no default arm, so a new kind of event does not
//! build until it has a name here.
use serde::Deserialize;

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum NotifyEvent {
    // A pull request was first seen with the queue's label.
    Entered,
    // A batch was built and its test started.
    Started,
    // CI's answer on a batch: passed, failed, timed out, cancelled, no workflow, or stopped.
    Ended,
    // The failed jobs of a batch were run again.
    Retried,
    // A batch that failed and passed on the retry of its failed jobs: the failure was not real (flaky).
    Flaky,
    // A failed batch was split in two.
    Split,
    // A failed batch's remaining checks were stopped early (`fail_first`).
    StoppedEarly,
    // A batch landed by a merge commit made on a base that had moved (`mode = "parallel"` or `"isolated"`):
    // the result was not tested together with what landed meanwhile.
    Combined,
    // Pull requests went into the base branch.
    Landed,
    // A pull request left the queue without merging, with the reason.
    Left,
    // Merging was frozen, and unfrozen.
    Frozen,
    Thawed,
    // The queue settled, or tried to settle, a pull request's conflict by rule.
    Conflict,
    // A freeze made by command reached its end and was removed.
    FreezeEnded,
    // Every pause and freeze made by command was dropped (`ci-pool queue holds --reset`).
    HoldsReset,
}
