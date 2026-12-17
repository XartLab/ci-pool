//! Which tests were red on which attempt of a run the pool asked GitHub to run again, so that the
//! check and the comment of a later attempt can say which of them passed after the retry, and on
//! which attempt. Held in memory, bounded; a restart between two attempts loses it and the
//! summary then has no list.

use std::collections::{HashMap, HashSet};

/// Runs kept; past it the longest-held one goes.
pub const MAX_RUNS: usize = 512;
/// Attempts of one run kept.
pub const MAX_ATTEMPTS: usize = 6;
/// Red tests kept of one attempt (the first ones in the order the jobs reported them).
pub const MAX_NAMES: usize = 20;
/// A test name is cut to this many characters.
pub const MAX_NAME: usize = 200;
/// Names a summary lists before it says how many more.
pub const SHOWN: usize = 10;
/// How long a run's record is kept without a new attempt (a run waits for its attempt, then for the list).
pub const KEEP_SECS: u64 = 6 * 3600;

type Key = (String, u64);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Failure {
    job: String,
    hash: String,
    name: String,
}

impl Failure {
    pub fn new(job: &str, name: &str) -> Self {
        Self { job: job.into(), hash: super::short_hash(name), name: name.chars().filter(|c| !c.is_control()).take(MAX_NAME).collect() }
    }
}

/// What is kept of one run: when it was last written, the red tests of each attempt that was run
/// again, the attempt each test was last reported green on, and the tests reported green since the
/// last rerun (they belong to the attempt that is under way).
#[derive(Default, Debug)]
struct Run {
    at: u64,
    reds: Vec<(u64, Vec<Failure>)>,
    green: HashMap<Failure, u64>,
    pending: HashSet<Failure>,
}

/// Per run the pool asked GitHub to run again.
#[derive(Default, Debug)]
pub struct Retried(HashMap<Key, Run>);

impl Retried {
    /// `attempt` of run `key` ended with `red` tests red and was asked to run again: what its jobs
    /// reported green meanwhile is green as of this attempt.
    pub fn note(&mut self, key: Key, attempt: u64, red: &[Failure], at: u64) {
        if red.is_empty() {
            return;
        }
        if self.0.len() >= MAX_RUNS && !self.0.contains_key(&key) {
            self.forget_older_than(at, KEEP_SECS);
            if self.0.len() >= MAX_RUNS {
                if let Some(oldest) = self.0.iter().min_by_key(|(_, r)| r.at).map(|(k, _)| k.clone()) {
                    self.0.remove(&oldest);
                }
            }
        }
        let e = self.0.entry(key).or_default();
        e.at = at;
        // A test red on this attempt has not passed since; one reported green on it passed on the
        // first attempt that said so.
        for n in red {
            e.green.remove(n);
            e.pending.remove(n);
        }
        for n in e.pending.drain() {
            e.green.entry(n).or_insert(attempt);
        }
        if e.reds.len() >= MAX_ATTEMPTS || e.reds.iter().any(|(a, _)| *a == attempt) {
            return;
        }
        e.reds.push((attempt, red.iter().take(MAX_NAMES).cloned().collect()));
    }

    /// Whether run `key` was run again, so that what its jobs report is worth reading.
    pub fn wants(&self, key: &Key) -> bool {
        self.0.contains_key(key)
    }

    /// A job of run `key` reported the tests with these hashes green: those among the ones that were
    /// red on an earlier attempt are green on the attempt under way.
    pub fn saw_green(&mut self, key: &Key, job: &str, passed_hashes: &[String]) {
        let Some(run) = self.0.get_mut(key) else { return };
        let hashes: HashSet<&str> = passed_hashes.iter().map(String::as_str).collect();
        run.pending.extend(run.reds.iter().flat_map(|(_, n)| n).filter(|n| n.job == job && hashes.contains(n.hash.as_str())).cloned());
    }

    /// Drops what has not been written for `secs`.
    pub fn forget_older_than(&mut self, at: u64, secs: u64) {
        self.0.retain(|_, r| at.saturating_sub(r.at) < secs);
    }

    /// The tests that were red on an attempt before `attempt` of run `key` and have been reported
    /// green since by a job of a later attempt, and are not red now (`red_now`): each with the
    /// attempt of its first green report since it was last red, in order of that attempt and name; cut to `SHOWN`, and how
    /// many more there were. A test no job reported (a job that failed with no results, a test the
    /// job did not run again) is not named.
    pub fn passed(&self, key: &Key, attempt: u64, red_now: &HashSet<Failure>) -> (Vec<(String, u64)>, usize) {
        let Some(run) = self.0.get(key) else { return (Vec::new(), 0) };
        let mut last_red: HashMap<&Failure, u64> = HashMap::new();
        for (a, names) in run.reds.iter().filter(|(a, _)| *a < attempt) {
            for n in names {
                let e = last_red.entry(n).or_insert(*a);
                *e = (*e).max(*a);
            }
        }
        let mut out: Vec<(String, u64)> = last_red
            .into_iter()
            .filter(|(n, _)| !red_now.contains(*n))
            .filter_map(|(n, red)| {
                let green = run.green.get(n).copied().or_else(|| run.pending.contains(n).then_some(attempt))?;
                (green > red).then(|| (n.name.clone(), green))
            })
            .collect();
        out.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        let more = out.len().saturating_sub(SHOWN);
        out.truncate(SHOWN);
        (out, more)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

/// `passed` as one phrase: `a::t (attempt 2), b::u (attempt 3) and 4 more`.
pub fn words(passed: &[(String, u64)], more: usize) -> String {
    let list = passed.iter().map(|(n, a)| format!("{} (attempt {a})", super::events::inert(super::events::field(n)))).collect::<Vec<_>>().join(", ");
    if more > 0 { format!("{list} and {more} more") } else { list }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flaky::short_hash;

    fn key() -> Key {
        ("o/r".into(), 7)
    }
    fn names(v: &[&str]) -> Vec<Failure> {
        v.iter().map(|n| Failure::new("job", n)).collect()
    }
    fn hashes(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| short_hash(s)).collect()
    }

    #[test]
    fn a_test_passed_only_when_a_later_attempt_reported_it_green_and_one_red_now_has_not_passed() {
        let mut r = Retried::default();
        r.note(key(), 1, &names(&["a", "b", "c"]), 10);
        r.saw_green(&key(), "job", &hashes(&["a"]));
        r.note(key(), 2, &names(&["b", "c"]), 20);
        r.saw_green(&key(), "job", &hashes(&["b"]));
        let now = names(&["c"]).into_iter().collect();
        let (p, more) = r.passed(&key(), 3, &now);
        assert_eq!((p.as_slice(), more), (&[("a".to_string(), 2), ("b".to_string(), 3)][..], 0));
        assert_eq!(words(&p, more), "a (attempt 2), b (attempt 3)");
        assert_eq!(r.passed(&key(), 1, &HashSet::new()).0.len(), 0, "nothing is earlier than attempt 1");
        assert_eq!(r.passed(&("o/r".into(), 8), 3, &HashSet::new()), (Vec::new(), 0));
    }

    #[test]
    fn a_test_nobody_reported_is_not_named_and_a_report_of_something_else_names_nothing() {
        let mut r = Retried::default();
        r.note(key(), 1, &names(&["a", "b"]), 10);
        // Attempt 2: its job failed with no results, or reported other tests only.
        assert_eq!(r.passed(&key(), 2, &HashSet::new()), (Vec::new(), 0), "no job reported anything");
        r.saw_green(&key(), "job", &hashes(&["other"]));
        assert_eq!(r.passed(&key(), 2, &HashSet::new()), (Vec::new(), 0), "a report of other tests");
        r.saw_green(&key(), "job", &hashes(&["b"]));
        assert_eq!(r.passed(&key(), 2, &HashSet::new()).0, vec![("b".to_string(), 2)], "only the one a job reported green");
        // A test that turned red again later is not named for the attempt before.
        r.note(key(), 2, &names(&["a"]), 20);
        assert_eq!(r.passed(&key(), 3, &names(&["a"]).into_iter().collect()).0, vec![("b".to_string(), 2)]);
    }

    #[test]
    fn what_is_kept_is_bounded_per_attempt_per_run_and_in_all() {
        let mut r = Retried::default();
        let many: Vec<_> = (0..100).map(|i| Failure::new("job", &format!("t{i:03}"))).collect();
        r.note(key(), 1, &many, 1);
        r.saw_green(&key(), "job", &many.iter().map(|n| short_hash(&n.name)).collect::<Vec<_>>());
        let (p, more) = r.passed(&key(), 2, &HashSet::new());
        assert_eq!((p.len(), more), (SHOWN, MAX_NAMES - SHOWN), "20 names kept, 10 shown, the rest counted");
        assert!(words(&p, more).ends_with("and 10 more"));
        for a in 2..=20 {
            r.note(key(), a, &names(&["x"]), a);
        }
        assert_eq!(r.0[&key()].reds.len(), MAX_ATTEMPTS);
        let mut r = Retried::default();
        for run in 0..(MAX_RUNS as u64 + 50) {
            r.note(("o/r".into(), run), 1, &names(&["x"]), run);
        }
        assert_eq!(r.len(), MAX_RUNS);
        assert!(!r.0.contains_key(&("o/r".to_string(), 0)) && r.0.contains_key(&("o/r".to_string(), MAX_RUNS as u64 + 49)), "the one held longest went");
        r.forget_older_than(MAX_RUNS as u64 + 100, 60);
        assert!(r.len() < MAX_RUNS);
        r.note(key(), 1, &names(&[&"\u{7}ab".repeat(300)]), 5);
        let label = &r.0[&key()].reds[0].1[0].name;
        assert!(label.chars().count() <= MAX_NAME && !label.contains('\u{7}'));
    }
}
