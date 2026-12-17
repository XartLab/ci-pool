//! Work the queue still owes, kept on disk until it is done: what a pull request's switches fired
//! (`Owed`), a command somebody gave (`CmdOwed`), and what is still to be written on a pull
//! request (`Out`: a reply or a reaction). None of it leaves the record until it is done or has
//! failed for good (retried with a growing wait, then said on the pull request once and to
//! `doctor`). Pure: the clock is an argument.
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// What a pull request still owes the switches that fired on it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Owed {
    /// Which firing of the switches this is: a marker made of it tells this firing's comment from
    /// an earlier one of the same kind.
    pub id: u64,
    pub events: Vec<crate::switches::Event>,
    /// Actions done (by their key). `sent:<key>` is a dispatch that was sent and whose answer was
    /// not seen: it is not sent again (at most once).
    pub done: Vec<String>,
    /// A toggle is relative to the first observation, even after a partial write or restart.
    pub initial_labels: std::collections::BTreeMap<String, Vec<String>>,
    pub tries: u32,
    /// Not before this time (seconds).
    pub next: u64,
}

/// A command somebody gave in a comment, until it has been run (or has failed for good).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CmdOwed {
    pub pr: u64,
    /// Who gave it.
    pub by: String,
    /// The command as written after the bot's name.
    pub text: String,
    /// The author's account id, and when the comment was made and last changed: what the command
    /// was judged on, so that it can be judged again (`issued::judge`) when it is run.
    pub by_id: u64,
    pub created: String,
    pub updated: String,
    /// The head of the pull request when the command was seen (empty: not known).
    pub head: String,
    /// A try of it sent a write that moves the branch and did not end well: the head may be its own.
    pub pushed: bool,
    /// A `queue`, `requeue` or `dequeue` was written down as started before its label request went out
    /// (saved, with the comment's id as the key of this record): one found started when a pass begins was
    /// stopped in the middle, and whether its request went through is not known.
    pub started: bool,
    /// A box of the controls comment was ticked (the key is that comment's id, `by` is empty): no comment
    /// said it, so it is not judged by who wrote it (the ceiling for boxes was checked when it was taken), and
    /// `reset` is the unchecking of the box that is still owed before it runs.
    pub tick: bool,
    pub reset: bool,
    pub tries: u32,
    pub next: u64,
    /// When a limit first held it up (0: not held up), and whether that has been said.
    pub held: u64,
    pub told: bool,
}

/// How long a command may be held up by a limit before the pull request is told once.
pub const HELD_SAYS_AFTER: u64 = 600;

/// A limit held the command up: nothing is consumed and no try is counted. Returns true once, when
/// it has been held up for `HELD_SAYS_AFTER`: then the pull request is told (one comment).
pub fn hold_up(c: &mut CmdOwed, now: u64) -> bool {
    if c.held == 0 {
        c.held = now;
    }
    if !c.told && c.held + HELD_SAYS_AFTER <= now {
        c.told = true;
        return true;
    }
    false
}

/// One write on a pull request that is still to be made: a result comment (`react == 0`) or a
/// reaction to the comment `react`. A result carries a marker with `key` (the comment that asked
/// for it: one result a command), and a reaction is looked for before it is made again: both are
/// written down as being sent (`sending`, saved) before the request.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Out {
    pub key: String,
    pub pr: u64,
    pub react: u64,
    pub text: String,
    pub tries: u32,
    /// The time (seconds) it was marked as being sent; 0: not yet. Found marked after a restart, it
    /// first looks whether it went through.
    pub sending: u64,
    /// The answer to a `dequeue`: written before every other.
    pub stop: bool,
}

/// What a person has given lately: the times of the commands that ran in the last ten minutes, and
/// when they were last told (by a reaction) that they were over the allowance.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Given {
    pub ran: Vec<u64>,
    pub refused: u64,
}

/// What to do with a command from a person: run it, refuse it with a reaction (the first time in
/// the window), or refuse it without a word. A refused command is not postponed and not kept.
#[derive(Debug, PartialEq, Eq)]
pub enum Allow {
    Run,
    Refuse { react: bool },
}

/// Seconds an allowance lasts.
pub const WINDOW: u64 = 600;

/// What the memory of one repository holds at most, whatever is asked of it. Past a cap what comes
/// next is refused in words (once a window), never kept; `retries` drops its oldest instead.
/// Commands owed (one more `dequeue` per pull request may exceed it: `CMDS_MAX` and half again).
pub const CMDS_MAX: usize = 2000;
/// Answers (comments and reactions) waiting to be written, past which no comment that needs an answer is
/// taken up (it waits, unhandled, for the pass after): an answer once made is never dropped.
pub const OUTBOX_MAX: usize = 4000;
/// What a `dequeue` may still add past `OUTBOX_MAX`: the stop button is taken up when the rest is not.
pub const OUTBOX_STOP_RESERVE: usize = 500;
/// Commands kept for the merge of one pull request (`backport`), and in the whole repository: past them a
/// new one is refused in words, never kept.
pub const WAITING_PER_PR: usize = 20;
pub const WAITING_MAX: usize = 2000;
/// Comments put off because GitHub could not be read.
pub const RETRIES_MAX: usize = 2000;
/// People whose allowance is kept.
pub const GIVEN_MAX: usize = 5000;
/// Reads (a permission, a pull request) the handling of new comments makes in one pass at most; the
/// comments not reached wait for the next pass, in order.
pub const HANDLE_READS_PER_PASS: usize = 300;

/// Forget what no longer counts: a person's commands older than the window and a refusal that is
/// over; and, past `GIVEN_MAX` people, those who gave longest ago. Done at the start of every pass.
pub fn prune_given(given: &mut std::collections::BTreeMap<String, Given>, now: u64) {
    given.retain(|_, g| {
        g.ran.retain(|t| *t + WINDOW > now);
        !g.ran.is_empty() || g.refused + WINDOW > now
    });
    while given.len() > GIVEN_MAX {
        let Some(k) = given.iter().min_by_key(|(_, g)| g.ran.last().copied().unwrap_or(0).max(g.refused)).map(|(k, _)| k.clone()) else { break };
        given.remove(&k);
    }
}

/// A person's allowance: `max` commands in ten minutes across the repository. Only a command that
/// runs counts, so a flood is refused at no cost and the window opens again ten minutes after the
/// first command that ran.
pub fn allow(given: &mut std::collections::BTreeMap<String, Given>, by: &str, now: u64, max: u32) -> Allow {
    let g = given.entry(by.to_lowercase()).or_default();
    g.ran.retain(|t| *t + WINDOW > now);
    if g.ran.len() < max as usize {
        g.ran.push(now);
        return Allow::Run;
    }
    let react = g.refused == 0 || g.refused + WINDOW <= now;
    if react {
        g.refused = now;
    }
    given.retain(|_, g| !g.ran.is_empty() || g.refused + WINDOW > now);
    Allow::Refuse { react }
}

/// The order commands are served in: every `dequeue` first (it is the stop button), then the
/// others; within each, one person at a time in turn, and a person's own oldest first. Never plain
/// comment order: whoever gave the most does not go first.
pub fn service_order(cmds: &[(u64, &str, bool)]) -> Vec<u64> {
    let mut out = Vec::with_capacity(cmds.len());
    for stop in [true, false] {
        let mut lanes: Vec<(String, std::collections::VecDeque<u64>)> = Vec::new();
        let mut mine: Vec<&(u64, &str, bool)> = cmds.iter().filter(|c| c.2 == stop).collect();
        mine.sort_by_key(|c| c.0);
        for (id, by, _) in mine {
            match lanes.iter_mut().find(|l| l.0.eq_ignore_ascii_case(by)) {
                Some(l) => l.1.push_back(*id),
                None => lanes.push((by.to_string(), std::collections::VecDeque::from([*id]))),
            }
        }
        loop {
            let mut any = false;
            for l in lanes.iter_mut() {
                if let Some(id) = l.1.pop_front() {
                    out.push(id);
                    any = true;
                }
            }
            if !any {
                break;
            }
        }
    }
    out
}

/// What a reply's words come to, as sixteen hex digits (FNV-1a): a reply's marker carries it, so that two
/// different things said for one comment are two comments and the same thing said twice is one.
pub fn digest(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// The marker a reply or a report carries, to be found again.
pub fn mark(kind: &str, key: &str) -> String {
    format!("<!-- ci-pool:{kind} {key} -->")
}

/// Tries before an action that keeps failing is given up and reported.
pub const OWED_TRIES: u32 = 5;

/// Wait before the next try: a minute, doubling, at most an hour.
pub fn backoff(tries: u32) -> u64 {
    (60u64 << tries.min(6)).min(3600)
}

/// What came of one round over an owed pull request.
#[derive(Debug, PartialEq, Eq)]
pub enum Settled {
    Done,
    Retry,
    GaveUp,
}

/// Fold one round into the record: `failed` actions remain (retried after a back-off, and counted),
/// none left means the event leaves, `OWED_TRIES` failed rounds mean it is given up. `deferred`
/// actions were not tried (the write budget or a rate limit): they wait a minute and cost no try.
pub fn settle(o: &mut Owed, newly_done: Vec<String>, failed: usize, deferred: usize, now: u64) -> Settled {
    o.done.extend(newly_done);
    if failed == 0 && deferred == 0 {
        return Settled::Done;
    }
    if failed == 0 {
        o.next = now + 60;
        return Settled::Retry;
    }
    o.tries += 1;
    o.next = now + backoff(o.tries);
    if o.tries >= OWED_TRIES { Settled::GaveUp } else { Settled::Retry }
}

/// The same for a command: `true` means failed (counted), `false` deferred.
pub fn settle_cmd(c: &mut CmdOwed, failed: bool, now: u64) -> Settled {
    if !failed {
        c.next = now + 60;
        return Settled::Retry;
    }
    c.tries += 1;
    c.next = now + backoff(c.tries);
    if c.tries >= OWED_TRIES { Settled::GaveUp } else { Settled::Retry }
}

/// The times of the writes of the last hour: at most `per_min` in any 60 seconds and `per_hour` in
/// any hour. Kept in the memory file, so a restart does not start with an empty budget.
#[derive(Debug, Default, Clone)]
pub struct Budget(VecDeque<u64>);

impl Budget {
    pub fn from_times(t: &[u64]) -> Budget {
        Budget(t.iter().copied().collect())
    }
    pub fn times(&self) -> Vec<u64> {
        self.0.iter().copied().collect()
    }
    fn trim(&mut self, now: u64) {
        while self.0.front().is_some_and(|t| *t + 3600 <= now) {
            self.0.pop_front();
        }
    }
    /// Note a write without asking (a `dequeue` is not held back by the budget; it still counts).
    pub fn note(&mut self, now: u64) {
        self.trim(now);
        self.0.push_back(now);
    }

    /// How many writes fit now.
    pub fn room(&mut self, now: u64, per_min: u32, per_hour: u32) -> usize {
        self.trim(now);
        let minute = self.0.iter().filter(|t| **t + 60 > now).count();
        (per_min as usize).saturating_sub(minute).min((per_hour as usize).saturating_sub(self.0.len()))
    }
    /// Take one write at `now`: false when the minute or the hour is full.
    pub fn take(&mut self, now: u64, per_min: u32, per_hour: u32) -> bool {
        if self.room(now, per_min, per_hour) == 0 {
            return false;
        }
        self.0.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn what_a_person_gave_is_forgotten_every_pass_and_a_command_held_up_is_told_once_after_the_wait() {
        let mut g = std::collections::BTreeMap::new();
        for i in 0..GIVEN_MAX + 10 {
            allow(&mut g, &format!("p{i}"), 1000 + i as u64, 10);
        }
        prune_given(&mut g, 1000 + WINDOW + 5);
        assert!(g.len() <= GIVEN_MAX && g.len() > 0, "the oldest are gone, at most {GIVEN_MAX} kept: {}", g.len());
        prune_given(&mut g, 1_000_000);
        assert!(g.is_empty(), "everything outside the window is forgotten");
        let mut c = CmdOwed::default();
        assert!(!hold_up(&mut c, 100) && !hold_up(&mut c, 100 + HELD_SAYS_AFTER - 1));
        assert!(hold_up(&mut c, 100 + HELD_SAYS_AFTER), "told once when it lasts");
        assert!(!hold_up(&mut c, 100 + 3 * HELD_SAYS_AFTER), "and not again");
    }

    use super::*;

    #[test]
    fn a_minute_and_an_hour_each_hold_at_most_their_limit() {
        let mut w = Budget::default();
        assert!((0..3).all(|i| w.take(100 + i, 3, 5)));
        assert!(!w.take(110, 3, 5), "the minute is full");
        assert!(w.take(160, 3, 5), "the first write is a minute old");
        assert!(w.take(161, 3, 5), "the hour has 5");
        assert!(!w.take(162, 3, 5) && !w.take(223, 3, 5), "five in the hour, though the minute is free");
        assert!(w.take(100 + 3600, 3, 5), "an hour later");
        assert!(!Budget::default().take(0, 0, 5), "a limit of 0 writes nothing");
        let r = Budget::from_times(&w.times());
        assert_eq!(r.times(), w.times(), "kept in a file and read back");
    }

    #[test]
    fn a_person_has_an_allowance_and_what_is_over_is_refused_not_postponed() {
        let mut g = Default::default();
        assert!((0..3).all(|i| allow(&mut g, "A", 100 + i, 3) == Allow::Run));
        assert_eq!(allow(&mut g, "a", 110, 3), Allow::Refuse { react: true }, "the first one over is told");
        assert_eq!(allow(&mut g, "a", 111, 3), Allow::Refuse { react: false }, "then nothing, however many");
        assert_eq!(allow(&mut g, "b", 111, 3), Allow::Run, "somebody else is not slowed");
        assert_eq!(allow(&mut g, "a", 690, 3), Allow::Refuse { react: false }, "still the same window");
        assert_eq!(allow(&mut g, "a", 701, 3), Allow::Run, "the window opens again");
    }

    #[test]
    fn dequeue_is_served_first_then_one_person_at_a_time_and_each_persons_oldest_first() {
        let c = [(1, "a", false), (2, "a", false), (3, "a", false), (4, "b", false), (5, "c", true), (6, "a", true), (7, "B", false)];
        assert_eq!(service_order(&c), [5, 6, 1, 4, 2, 7, 3]);
    }

    #[test]
    fn a_deferred_round_costs_no_try_and_a_failed_one_does() {
        let mut o = Owed::default();
        assert_eq!(settle(&mut o, vec!["a".into()], 0, 1, 1000), Settled::Retry);
        assert_eq!((o.tries, o.next, o.done.len()), (0, 1060, 1));
        for _ in 0..4 {
            assert_eq!(settle(&mut o, vec![], 1, 0, 1000), Settled::Retry);
        }
        assert_eq!(settle(&mut o, vec![], 1, 0, 1000), Settled::GaveUp);
        assert_eq!(settle(&mut Owed::default(), vec![], 0, 0, 5), Settled::Done);
        let mut c = CmdOwed::default();
        assert_eq!(settle_cmd(&mut c, false, 10), Settled::Retry);
        assert_eq!((c.tries, c.next), (0, 70));
        assert_eq!(mark("reply", "r7"), "<!-- ci-pool:reply r7 -->");
    }
}
