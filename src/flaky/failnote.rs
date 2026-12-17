//! The last failure message of a test on a tracked branch, kept so that the prompt for fixing it
//! (`ci-pool tests show --prompt`) can say what went wrong and link the run: one note for each
//! repository and test, `MAX_FAILNOTES` in all, `junit::MAX_MESSAGE` characters each.

use super::{Batch, Ledger};
use serde::{Deserialize, Serialize};

/// Notes kept in all; the one written longest ago goes first.
pub const MAX_FAILNOTES: usize = 300;
/// Characters of failure messages one job's line carries in all (the first tests get theirs).
pub const MAX_MSG_TOTAL: usize = 100_000;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FailNote {
    pub repo: String,
    /// The test's name as the batch gave it (cut), as the history names it.
    pub test: String,
    pub job: String,
    pub branch: String,
    pub sha: String,
    pub run: u64,
    pub at: u64,
    pub text: String,
}

/// The messages of `names` (aligned with them) cut so that no more than `MAX_MSG_TOTAL`
/// characters are carried: a test past the bound has none.
pub fn bounded(mut msgs: Vec<String>) -> Vec<String> {
    let mut left = MAX_MSG_TOTAL;
    for m in &mut msgs {
        let n = m.chars().count().min(crate::junit::MAX_MESSAGE);
        if n > left {
            m.clear();
        } else {
            *m = m.chars().take(n).collect();
            left -= n;
        }
    }
    msgs
}

impl Ledger {
    /// Notes the failure messages of a tracked run's batch (`b`, from `job`).
    pub(super) fn note_failures(&mut self, repo: &str, job: &str, branch: &str, run: u64, b: &Batch, at: u64) {
        for (name, text) in b.failed.iter().zip(&b.failed_msgs).filter(|(_, t)| !t.is_empty()) {
            let note = FailNote { repo: repo.into(), test: name.clone(), job: job.into(), branch: branch.into(), sha: b.sha.clone(), run, at, text: text.chars().take(crate::junit::MAX_MESSAGE).collect() };
            match self.failnotes.iter_mut().find(|n| n.repo == repo && n.test == *name) {
                Some(n) if n.at <= at => *n = note,
                Some(_) => {}
                None => self.failnotes.push(note),
            }
        }
        if self.failnotes.len() > MAX_FAILNOTES {
            self.failnotes.sort_by_key(|n| n.at);
            let over = self.failnotes.len() - MAX_FAILNOTES;
            self.failnotes.drain(..over);
        }
    }

    /// The last failure message noted for `test` of `repo`.
    pub fn failure_of(&self, repo: &str, test: &str) -> Option<&FailNote> {
        self.failnotes.iter().find(|n| n.repo == repo && n.test == test)
    }

    /// Drops the oldest half of the notes (at least one).
    pub(super) fn shed_failnotes(&mut self) {
        self.failnotes.sort_by_key(|n| n.at);
        self.failnotes.drain(..self.failnotes.len().div_ceil(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(names: &[&str], text: &str) -> Batch {
        Batch { sha: "a".repeat(40), failed: names.iter().map(|s| s.to_string()).collect(), failed_msgs: names.iter().map(|_| text.to_string()).collect(), ..Batch::default() }
    }

    #[test]
    fn the_message_of_the_last_failure_is_kept_for_each_test_and_the_notes_are_bounded() {
        let mut l = Ledger::default();
        l.note_failures("o/r", "unit", "main", 5, &batch(&["a::t"], "first"), 10);
        l.note_failures("o/r", "unit", "main", 6, &batch(&["a::t"], "second"), 20);
        l.note_failures("o/r", "unit", "main", 4, &batch(&["a::t"], "older"), 5);
        let n = l.failure_of("o/r", "a::t").unwrap();
        assert_eq!((n.text.as_str(), n.run), ("second", 6), "the newest failure stands, an older one noted late does not replace it");
        for i in 0..MAX_FAILNOTES + 50 {
            l.note_failures("o/r", "unit", "main", 7, &batch(&[&format!("t{i}")], &"x".repeat(5000)), 100 + i as u64);
        }
        assert_eq!(l.failnotes.len(), MAX_FAILNOTES);
        assert!(l.failnotes.iter().all(|n| n.text.chars().count() <= crate::junit::MAX_MESSAGE));
        assert!(l.failure_of("o/r", "a::t").is_none(), "the one written longest ago went first");
    }

    #[test]
    fn a_line_carries_no_more_than_the_total_of_messages_and_the_first_tests_get_theirs() {
        let msgs = bounded((0..100).map(|_| "y".repeat(5000)).collect());
        let total: usize = msgs.iter().map(|m| m.chars().count()).sum();
        assert!(total <= MAX_MSG_TOTAL && msgs[0].chars().count() == crate::junit::MAX_MESSAGE && msgs[99].is_empty(), "{total}");
    }
}
