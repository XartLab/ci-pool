//! What a read must not be believed at once about, and when each read is asked. Pure: no network.
//!
//! A read that says the repository's labelled pull requests are all gone, or fewer by more than
//! `max(5, a fifth)`, is the answer that would close queues, call off a batch under test and write
//! "dequeued" on every pull request. GitHub gives that same answer, with status 200, for a label that
//! was renamed or deleted (a label that does not exist matches nothing: measured), and any one answer
//! can be a transient empty one. So it is held: the previous listing stands (a first read after a
//! restart has none: it is an error, never an empty list, and what the saved state lists is what it is
//! compared with), and a full read at least `CONFIRM_AFTER` seconds later, on a later pass, must say
//! the same; then the label itself is asked for. The label exists: a person took the label off, the
//! drop is real and is believed. The label does not exist: nothing is closed, called off or dequeued,
//! the queue holds with the words "the label `x` does not exist in owner/name" and the time it gives up
//! in its status (and so in `doctor`), and asks again every `FULL_READ_EVERY`. After `MISSING_FOR` of
//! that the label is treated as gone: the listing is empty, batches are called off, the queue closes,
//! each pull request is told why once; if the label comes back, what carries it enters as new.
//!
//! Which pull requests are missing counts as well as how many. A read that lacks one of the pull
//! requests the queue has in a batch under test or waiting (told by each queue, `Shared::in_flight`)
//! that the listing before had is held like a drop, whatever its size: a read that lacks exactly the
//! three members of the batch out of forty is under `max(5, a fifth)` and would be believed by the
//! count alone. A member that really left is confirmed `CONFIRM_AFTER` seconds later, and `fresh`
//! (which asks GitHub by number before a commit is built and before a landing) protects the landing
//! meanwhile.
//!
//! A repository that cannot be reached (question 1 answers 404 and so does the repository's own
//! address: it does not exist, or this token cannot see it; or 301: it was renamed, and the answer
//! names the new one) is not an error of every pass for ever either: it says so in words with the
//! time it was first found and the time it is given up, is asked again every `FULL_READ_EVERY`, and
//! after `MISSING_FOR` of that is treated like a label that is gone, except that nothing is written to
//! it (no branch deleted, no pull request told: there is no access): the queue's saved state is closed
//! and kept aside by the loop.
use super::{Mono, FULL_READ_EVERY};

/// How long a drop in the listing waits for its confirming read.
pub const CONFIRM_AFTER: u64 = 30;

/// How long a label that does not exist is waited for (6 hours) before it is treated as gone.
pub const MISSING_FOR: u64 = 6 * 3600;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Doubt {
    /// A read said `now` where `was` were listed, or lacks `lost` (members of a batch under test or
    /// waiting that the listing before had); not believed until a later full read says it again.
    Suspect { since: Mono, was: usize, now: usize, lost: Vec<u64> },
    /// The label does not exist: first found out at `first`, asked about last at `since`; what the
    /// queue has stands, nothing is done on it, and `why` is what is said.
    Missing { since: Mono, first: Mono, why: String },
    /// The label did not exist for `MISSING_FOR`: it is treated as gone (asked about at `since`).
    Gone { since: Mono },
    /// The repository cannot be reached: first found out at `first`, asked about last at `since`; what
    /// the queue has stands, nothing is done on it, and `why` is what is said.
    Lost { since: Mono, first: Mono, why: String },
    /// The repository could not be reached for `MISSING_FOR`: treated as gone, with nothing written to
    /// it (asked about at `since`).
    Abandoned { since: Mono },
}

/// Whether a listing that went from `before` to `after` pull requests in one read is not believed
/// at once: from some to none, or a drop by more than 5 and by more than a fifth.
pub fn suspicious(before: usize, after: usize) -> bool {
    let drop = before.saturating_sub(after);
    (before >= 1 && after == 0) || (drop > 5 && drop * 5 > before)
}

/// The words for a drop that waits for its confirming read.
pub fn suspect_text(repo: &str, label: &str, was: usize, now: usize, lost: &[u64]) -> String {
    let missing = if lost.is_empty() { String::new() } else { format!(" and it lacks {} that the queue has in a batch under test or waiting", lost.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ")) };
    format!("{repo}: GitHub lists {now} pull requests with the label `{label}` where {was} were listed{missing}: not believed until a full read at least {CONFIRM_AFTER} s later says the same, and the old listing stands until then")
}

/// What the next read of a repository does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Nothing is asked: a drop waits for its confirming read, or the label is known missing or gone.
    Hold,
    /// Ask the cheap questions; read what changed only if they say something did.
    Probe,
    /// Read the whole listing (after the cheap questions, which give the ETags to keep).
    Full,
}

/// The pure decision: `age` is seconds since the last full read.
pub fn plan(has_data: bool, stale: bool, age: u64, doubt: Option<&Doubt>, now: Mono) -> Plan {
    match doubt {
        Some(Doubt::Suspect { since, .. }) if now.since(*since) < CONFIRM_AFTER => Plan::Hold,
        Some(Doubt::Missing { since, .. } | Doubt::Gone { since } | Doubt::Lost { since, .. } | Doubt::Abandoned { since }) if now.since(*since) < FULL_READ_EVERY => Plan::Hold,
        Some(_) => Plan::Full,
        None if !has_data || stale || age >= FULL_READ_EVERY => Plan::Full,
        None => Plan::Probe,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drop_is_suspicious_from_some_to_none_and_by_more_than_five_and_a_fifth() {
        // (before, after, suspicious)
        let table = [
            (0, 0, false),
            (1, 0, true),
            (9, 0, true),
            (30, 0, true),
            (9, 1, true),
            (9, 4, false),
            (10, 5, false),
            (10, 4, true),
            (11, 5, true),
            (10, 0, true),
            (100, 80, false),
            (100, 79, true),
            (100, 120, false),
            (5, 5, false),
            (1000, 800, false),
            (1000, 799, true),
            (1000, 600, true),
            (1000, 995, false),
            (30, 24, false),
            (30, 23, true),
        ];
        for (b, a, want) in table {
            assert_eq!(suspicious(b, a), want, "{b} -> {a}");
        }
    }

    #[test]
    fn what_a_read_does_next() {
        let (t0, s) = (Mono(1000), |since| Doubt::Suspect { since, was: 5, now: 0, lost: Vec::new() });
        let m = |since| Doubt::Missing { since, first: Mono(1), why: "x".into() };
        let g = |since| Doubt::Gone { since };
        // (has data, stale, age, doubt, seconds after t0, plan)
        let table: Vec<(bool, bool, u64, Option<Doubt>, u64, Plan)> = vec![
            (false, false, 0, None, 0, Plan::Full),
            (true, true, 5, None, 0, Plan::Full),
            (true, false, 5, None, 0, Plan::Probe),
            (true, false, FULL_READ_EVERY - 1, None, 0, Plan::Probe),
            (true, false, FULL_READ_EVERY, None, 0, Plan::Full),
            // A drop waits CONFIRM_AFTER seconds, whatever the age or the probes would say, then is read in full.
            (true, false, 5, Some(s(t0)), 1, Plan::Hold),
            (true, false, 5, Some(s(t0)), CONFIRM_AFTER - 1, Plan::Hold),
            (true, false, 5, Some(s(t0)), CONFIRM_AFTER, Plan::Full),
            (false, false, 0, Some(s(t0)), 1, Plan::Hold),
            // A missing label is asked about again after the full-read interval, not before; so is a gone one.
            (true, false, 5, Some(m(t0)), 1, Plan::Hold),
            (true, false, 5, Some(m(t0)), FULL_READ_EVERY - 1, Plan::Hold),
            (true, false, 5, Some(m(t0)), FULL_READ_EVERY, Plan::Full),
            (true, false, 5, Some(g(t0)), FULL_READ_EVERY - 1, Plan::Hold),
            (true, false, 5, Some(g(t0)), FULL_READ_EVERY, Plan::Full),
        ];
        for (data, stale, age, doubt, after, want) in table {
            assert_eq!(plan(data, stale, age, doubt.as_ref(), t0.plus(after)), want, "{data} {stale} {age} {doubt:?} +{after}");
        }
    }
}
