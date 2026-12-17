//! A test that said nothing about the content blames nobody (the seventh review, finding 19).
//!
//! A pull request is taken out of the queue only when a test of it alone, on a base that is not in question, came
//! back red. A run that was cancelled, a run that did not finish in time and a branch no workflow ran on say nothing
//! of the content: such a test is asked for again, each time after a longer wait, `STUCK_TRIES` times in all; after
//! that the pull request is held, with the reason and what to do, until it has a new commit. It is never taken out for
//! it, and never kept without being told so.
use super::*;

/// How many tests of one pull request at one commit may say nothing before it is held for good (until it changes).
pub const STUCK_TRIES: u32 = 3;
/// The wait before the second test, in seconds; each later wait is twice the one before.
pub const STUCK_WAIT_SECS: u64 = 900;
/// How many pull requests the queue remembers as stuck: the oldest are forgotten, and are then tested again.
pub const STUCK_MAX: usize = 256;

/// A pull request, at this head commit, whose tests said nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stuck {
    pub pr: u64,
    pub head: String,
    /// How many tests of it said nothing.
    pub tries: u32,
    /// What the last one said (the failure's words).
    pub why: String,
    /// Not tested again before this time; `u64::MAX` once `STUCK_TRIES` tests said nothing.
    pub until: u64,
}

/// A batch whose test said nothing about its content (`why`): nobody is blamed. Its members wait, are told, and are
/// tested again after the wait the count of their tests gives, or held for good after `STUCK_TRIES`.
pub(super) fn note(state: &mut State, hub: &mut dyn Hub, b: &Build, above: &[Build], why: &str, now: u64) -> Result<Did, String> {
    let mut told = Vec::new();
    for (i, n) in b.prs.iter().enumerate() {
        let head = b.heads.get(i).cloned().unwrap_or_default();
        let at = state.stuck.iter().position(|s| s.pr == *n && s.head == head);
        let tries = at.map_or(0, |k| state.stuck[k].tries) + 1;
        let until = if tries >= STUCK_TRIES { u64::MAX } else { now + (STUCK_WAIT_SECS << (tries - 1).min(10)) };
        let entry = Stuck { pr: *n, head: head.clone(), tries, why: why.to_string(), until };
        match at {
            Some(k) => state.stuck[k] = entry.clone(),
            None => state.stuck.push(entry.clone()),
        }
        let words = entry.words_at(now);
        gate::tell(state, hub, &Pr { number: *n, head_sha: head }, &words);
        told.push((*n, words));
    }
    let excess = state.stuck.len().saturating_sub(STUCK_MAX);
    state.stuck.drain(..excess);
    split::finish(state, b, above);
    Ok(Did::Held(told))
}

impl Stuck {
    /// What the pull request is told at `now`.
    fn words_at(&self, now: u64) -> String {
        if self.until == u64::MAX {
            format!("{}, {} times in a row, each test alone on a base that is not in question: nobody is taken out for it, and it is not tested again until it has a new commit (push one, or `git commit --allow-empty -m retest && git push`, or fix what CI waits for)", self.why, self.tries)
        } else {
            format!("{} (test {} of {STUCK_TRIES}): nobody is taken out for it; it is tested again in {} min", self.why, self.tries, self.until.saturating_sub(now).div_ceil(60))
        }
    }
}

/// The queued pull requests that are stuck at the commit they are at now and not yet due, with what each is told;
/// those that left the queue or changed are forgotten.
pub(super) fn held(state: &mut State, queued: &[Pr], now: u64) -> Vec<(u64, String)> {
    state.stuck.retain(|s| queued.iter().any(|p| p.number == s.pr && p.head_sha == s.head));
    state.stuck.iter().filter(|s| s.until > now).map(|s| (s.pr, s.words_at(now))).collect()
}
