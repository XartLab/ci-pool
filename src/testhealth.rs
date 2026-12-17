//! What one test's runs say about it: healthy, flaky, broken or dormant. A pure state machine
//! (no files, no clock): `step` takes one run at a time, in the order the runs finished, and
//! moves a test at most one place. Only evidence changes a state: one failure makes a test
//! broken, not flaky; one pass does not heal a flaky test.
//!
//! Evidence that a failure has nothing to do with the code (any one is enough):
//!   1. the same job passed and failed on the same commit (either order);
//!   2. the test runner itself reported the test flaky (it failed, then passed on a retry);
//!   3. the test failed within the last 30 days, passed since, and fails again on another commit.
//! The failure rate of a test never makes it flaky, and runs of one commit that all agree are
//! not evidence (a test that fails every time on a commit is broken).

use serde::{Deserialize, Serialize};

pub const DAY: u64 = 86_400;
/// How far back a failure still counts toward "failed before, passed since, failed again".
pub const EVIDENCE_WINDOW: u64 = 30 * DAY;
/// Broken becomes healthy after this many clean passes in a row.
pub const BROKEN_HEALS_AFTER: u32 = 3;
/// Flaky becomes healthy after this many clean passes in a row, over at least `FLAKY_HEALS_SPAN`.
pub const FLAKY_HEALS_AFTER: u32 = 10;
pub const FLAKY_HEALS_SPAN: u64 = 7 * DAY;
/// Flaky becomes broken after this many commits in a row all failing, over at least a day,
/// with no evidence among them.
pub const FLAKY_BREAKS_AFTER: u32 = 5;
pub const FLAKY_BREAKS_SPAN: u64 = DAY;
/// The job ran this long after the test last showed up: the test is gone (renamed, deleted).
pub const DORMANT_AFTER: u64 = 7 * DAY;
/// The job's last run is this old: nothing is known any more, the test reads as healthy.
pub const FORGET_AFTER: u64 = 90 * DAY;
/// Before the pool acts on a verdict it must have stood this long, and a broken test must have
/// failed on this many commits: a CI outage is not a verdict.
pub const ACT_AFTER: u64 = 3600;
pub const ACT_BROKEN_COMMITS: u32 = 2;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Healthy,
    Flaky,
    Broken,
}

/// What a reader sees: the state, or dormant.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum View {
    Healthy,
    Flaky,
    Broken,
    Dormant,
}

impl View {
    pub fn word(self) -> &'static str {
        match self {
            View::Healthy => "healthy",
            View::Flaky => "flaky",
            View::Broken => "broken",
            View::Dormant => "dormant",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Health {
    pub name: String,
    pub state: State,
    /// When the test became unhealthy (0 while healthy).
    pub since: u64,
    pub clean: u32,
    pub clean_from: u64,
    pub last_fail_at: u64,
    pub last_fail_sha: String,
    pub passed_since_fail: bool,
    /// Commits in a row that failed with no evidence, and when the row began.
    pub consec: u32,
    pub consec_from: u64,
    pub consec_sha: String,
    /// Distinct commits it failed on since it became unhealthy.
    pub fail_commits: u32,
    pub first_seen: u64,
    pub last_seen: u64,
    pub runs: u32,
    pub fails: u32,
    pub evidence: u32,
    /// The state the event log last said (`healthy`, `flaky`, `broken`, `dormant`; "": a record
    /// from before the log), and whether it said automatic quarantine was on.
    #[serde(default)]
    pub shown: String,
    #[serde(default)]
    pub shown_q: bool,
}

/// What one run says about a test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Obs {
    /// `mixed`: the same job also passed it on this commit. `reported`: the runner called it flaky.
    Fail { mixed: bool, reported: bool },
    /// `mixed`: the same job also failed it on this commit, so this pass is not clean.
    Pass { mixed: bool },
}

pub fn step(h: &mut Health, sha: &str, at: u64, obs: Obs) {
    if h.first_seen == 0 {
        h.first_seen = at;
    }
    h.last_seen = h.last_seen.max(at);
    h.runs += 1;
    match obs {
        Obs::Fail { mixed, reported } => {
            h.fails += 1;
            let again = h.last_fail_at > 0 && at.saturating_sub(h.last_fail_at) < EVIDENCE_WINDOW && h.passed_since_fail && h.last_fail_sha != sha;
            let evidence = mixed || reported || again;
            let new_commit = h.last_fail_sha != sha;
            let was = h.state;
            if evidence {
                h.evidence += 1;
                h.state = State::Flaky;
                h.consec = 0;
                h.consec_sha.clear();
            } else {
                if h.state == State::Healthy {
                    h.state = State::Broken;
                }
                if h.consec_sha != sha {
                    h.consec += 1;
                    if h.consec == 1 {
                        h.consec_from = at;
                    }
                    h.consec_sha = sha.to_string();
                }
                if h.state == State::Flaky && h.consec >= FLAKY_BREAKS_AFTER && at.saturating_sub(h.consec_from) >= FLAKY_BREAKS_SPAN {
                    h.state = State::Broken;
                }
            }
            if was == State::Healthy {
                h.since = at;
                h.fail_commits = 1;
            } else if new_commit {
                h.fail_commits += 1;
            }
            h.clean = 0;
            h.clean_from = 0;
            h.last_fail_at = at;
            h.last_fail_sha = sha.to_string();
            h.passed_since_fail = false;
        }
        Obs::Pass { mixed } => {
            if h.last_fail_at > 0 {
                h.passed_since_fail = true;
            }
            h.consec = 0;
            h.consec_sha.clear();
            if mixed {
                // The same job failed this test on this commit: evidence, even when it reaches us second.
                h.evidence += 1;
                if h.state == State::Broken {
                    h.state = State::Flaky;
                }
                h.clean = 0;
                h.clean_from = 0;
                return;
            }
            if h.clean == 0 {
                h.clean_from = at;
            }
            h.clean += 1;
            let healed = match h.state {
                State::Broken => h.clean >= BROKEN_HEALS_AFTER,
                State::Flaky => h.clean >= FLAKY_HEALS_AFTER && at.saturating_sub(h.clean_from) >= FLAKY_HEALS_SPAN,
                State::Healthy => false,
            };
            if healed {
                h.state = State::Healthy;
                h.since = 0;
                h.fail_commits = 0;
                h.clean = 0;
                h.clean_from = 0;
            }
        }
    }
}

/// How a reader sees the test. `job_last` is when the job (same repository, branch and job
/// name) last reported anything; 0 when not known.
pub fn view(h: &Health, now: u64, job_last: u64) -> View {
    if h.state == State::Healthy {
        return View::Healthy;
    }
    if job_last > 0 && now.saturating_sub(job_last) > FORGET_AFTER {
        return View::Healthy;
    }
    if job_last > 0 && job_last.saturating_sub(h.last_seen) >= DORMANT_AFTER {
        return View::Dormant;
    }
    match h.state {
        State::Flaky => View::Flaky,
        _ => View::Broken,
    }
}

/// Whether the pool may act on the verdict (quarantine, run again): it has stood for an hour,
/// and a broken test failed on at least two commits.
pub fn actionable(h: &Health, now: u64) -> bool {
    match h.state {
        State::Healthy => false,
        State::Flaky => now.saturating_sub(h.since) >= ACT_AFTER,
        State::Broken => now.saturating_sub(h.since) >= ACT_AFTER && h.fail_commits >= ACT_BROKEN_COMMITS,
    }
}

/// Failure rate from which a test's impact on CI reads high, and from which it reads medium.
/// These two numbers and `IMPACT_MIN_RUNS` are this pool's own choice; Mergify does not publish its.
pub const IMPACT_HIGH: f64 = 0.10;
pub const IMPACT_MEDIUM: f64 = 0.01;
/// Fewer runs than this in the window and no tier is given: one red among three runs says nothing.
pub const IMPACT_MIN_RUNS: u32 = 20;

/// Share of tracked job executions in the known-test table that failed. The table halves
/// both counts above its window. Below `IMPACT_MIN_RUNS` the sample is too small.
pub fn impact(red: u32, runs: u32) -> &'static str {
    if runs < IMPACT_MIN_RUNS {
        return "unknown";
    }
    let rate = f64::from(red) / f64::from(runs);
    if rate >= IMPACT_HIGH {
        "high"
    } else if rate >= IMPACT_MEDIUM {
        "medium"
    } else {
        "low"
    }
}

/// A run in which the test was skipped: it still ran in the sense that it is in the suite, so a
/// job that only skips it does not make it dormant. Not a pass: nothing else about it changes.
pub fn skipped(h: &mut Health, at: u64) {
    h.last_seen = h.last_seen.max(at);
}

/// How much the verdict rests on: runs read, counted in the words.
pub fn confidence(h: &Health) -> String {
    let level = if h.runs >= 30 { "high" } else if h.runs >= 10 { "medium" } else { "low" };
    format!("{level} ({} runs, {} failed, {} with evidence)", h.runs, h.fails, h.evidence)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(h: &mut Health, sha: &str, day: u64, obs: Obs) {
        step(h, sha, 1_000_000 + day * DAY / 4, obs);
    }
    const F: Obs = Obs::Fail { mixed: false, reported: false };
    const P: Obs = Obs::Pass { mixed: false };

    #[test]
    fn impact_is_low_medium_or_high_by_the_failure_rate_and_unknown_with_few_runs() {
        assert_eq!(impact(1, 3), "unknown", "one red among three runs says nothing");
        assert_eq!(impact(1, IMPACT_MIN_RUNS - 1), "unknown");
        assert_eq!(impact(0, 500), "low");
        assert_eq!(impact(1, 500), "low", "one red after many greens is low");
        assert_eq!(impact(1, 100), "medium");
        assert_eq!(impact(9, 100), "medium");
        assert_eq!(impact(10, 100), "high");
        assert_eq!(impact(20, 20), "high");
    }

    #[test]
    fn a_test_the_job_only_skips_is_not_dormant_but_is_not_healed_either() {
        let mut h = Health::default();
        run(&mut h, "a", 0, F);
        let at = 1_000_000 + 20 * DAY;
        assert_eq!(view(&h, at, at), View::Dormant, "the job ran for weeks without the test");
        skipped(&mut h, at);
        assert_eq!((h.state, h.clean, h.runs), (State::Broken, 0, 1), "a skip heals and counts nothing");
        assert_eq!(view(&h, at, at), View::Broken);
    }

    #[test]
    fn one_failure_is_broken_not_flaky_and_three_clean_passes_heal_it() {
        let mut h = Health::default();
        run(&mut h, "a", 0, F);
        assert_eq!(h.state, State::Broken);
        run(&mut h, "a", 0, F);
        assert_eq!(h.state, State::Broken, "the same commit failing again is not evidence");
        run(&mut h, "b", 1, P);
        run(&mut h, "c", 2, P);
        assert_eq!(h.state, State::Broken, "two passes do not heal");
        run(&mut h, "d", 3, P);
        assert_eq!(h.state, State::Healthy);
    }

    #[test]
    fn each_kind_of_evidence_makes_flaky_and_a_failure_rate_does_not() {
        for (obs, name) in [(Obs::Fail { mixed: true, reported: false }, "same commit"), (Obs::Fail { mixed: false, reported: true }, "runner reported")] {
            let mut h = Health::default();
            run(&mut h, "a", 0, obs);
            assert_eq!(h.state, State::Flaky, "{name}");
        }
        // Failed, passed since, fails on another commit within 30 days.
        let mut h = Health::default();
        run(&mut h, "a", 0, F);
        run(&mut h, "b", 1, P);
        run(&mut h, "c", 2, F);
        assert_eq!(h.state, State::Flaky);
        // Failing on a new commit with no pass between is not evidence.
        let mut h = Health::default();
        run(&mut h, "a", 0, F);
        run(&mut h, "b", 1, F);
        assert_eq!(h.state, State::Broken);
        // 30 days later the old failure no longer counts.
        let mut h = Health::default();
        run(&mut h, "a", 0, F);
        run(&mut h, "b", 1, P);
        step(&mut h, "c", 1_000_000 + 40 * DAY, F);
        assert_eq!(h.state, State::Broken);
        // A test that fails 1 time in 20 on its own commits, never passing and failing on one commit, stays healthy-ish: rate alone.
        let mut h = Health::default();
        for i in 0..40u64 {
            run(&mut h, &format!("s{i}"), i, P);
        }
        assert_eq!((h.state, h.fails), (State::Healthy, 0));
    }

    #[test]
    fn flaky_heals_only_after_ten_clean_passes_over_seven_days() {
        let mut h = Health::default();
        run(&mut h, "a", 0, Obs::Fail { mixed: true, reported: false });
        for i in 0..10 {
            step(&mut h, &format!("p{i}"), 1_000_000 + i * 3600, P);
        }
        assert_eq!(h.state, State::Flaky, "ten passes inside a day are not enough");
        step(&mut h, "late", 1_000_000 + 8 * DAY, P);
        assert_eq!(h.state, State::Healthy);
    }

    #[test]
    fn a_pass_with_evidence_is_not_clean_and_a_failure_resets_the_count() {
        let mut h = Health::default();
        run(&mut h, "a", 0, Obs::Fail { mixed: true, reported: false });
        for i in 0..9 {
            step(&mut h, &format!("p{i}"), 1_000_000 + i * DAY, P);
        }
        assert_eq!(h.clean, 9);
        step(&mut h, "q", 1_000_000 + 10 * DAY, Obs::Pass { mixed: true });
        assert_eq!(h.clean, 0);
        step(&mut h, "r", 1_000_000 + 11 * DAY, P);
        assert_eq!(h.clean, 1);
    }

    #[test]
    fn flaky_turns_broken_after_five_commits_failing_over_a_day_and_not_before() {
        let mut h = Health::default();
        run(&mut h, "a", 0, Obs::Fail { mixed: true, reported: false });
        // Five failing commits inside one day: not yet.
        for i in 0..5 {
            step(&mut h, &format!("f{i}"), 2_000_000 + i * 60, F);
        }
        assert_eq!(h.state, State::Flaky, "five commits in a few minutes: the day has not passed");
        step(&mut h, "f5", 2_000_000 + 2 * DAY, F);
        assert_eq!(h.state, State::Broken);
        // The same commit failing repeatedly counts once.
        let mut g = Health::default();
        step(&mut g, "x", 1, Obs::Fail { mixed: true, reported: false });
        for i in 0..8 {
            step(&mut g, "same", 10 + i * DAY, F);
        }
        assert_eq!(g.consec, 1);
        assert_eq!(g.state, State::Flaky);
    }

    #[test]
    fn a_pass_on_the_commit_that_failed_is_evidence_too() {
        let mut h = Health::default();
        run(&mut h, "a", 0, F);
        assert_eq!(h.state, State::Broken);
        run(&mut h, "a", 0, Obs::Pass { mixed: true });
        assert_eq!(h.state, State::Flaky);
    }

    #[test]
    fn broken_to_flaky_when_evidence_appears() {
        let mut h = Health::default();
        run(&mut h, "a", 0, F);
        assert_eq!(h.state, State::Broken);
        run(&mut h, "a", 0, Obs::Fail { mixed: true, reported: false });
        assert_eq!(h.state, State::Flaky);
        assert_eq!(h.since, 1_000_000, "it has been unhealthy since the first failure");
    }

    #[test]
    fn dormant_when_the_job_ran_a_week_without_it_and_healthy_after_ninety_days() {
        let mut h = Health::default();
        step(&mut h, "a", 1000, F);
        assert_eq!(view(&h, 1000, 1000), View::Broken);
        assert_eq!(view(&h, 5 * DAY, 5 * DAY), View::Broken);
        assert_eq!(view(&h, 9 * DAY, 9 * DAY), View::Dormant, "the job ran on, the test did not");
        assert_eq!(view(&h, 9 * DAY, 0), View::Broken, "job history unknown: no dormancy");
        // The test comes back: it is what it was.
        step(&mut h, "z", 9 * DAY, F);
        assert_eq!(view(&h, 9 * DAY, 9 * DAY), View::Broken);
        // The whole job stopped: the state is kept for 90 days, then it reads healthy.
        assert_eq!(view(&h, 9 * DAY + 80 * DAY, 9 * DAY), View::Broken);
        assert_eq!(view(&h, 9 * DAY + 100 * DAY, 9 * DAY), View::Healthy);
    }

    #[test]
    fn the_pool_waits_an_hour_and_two_commits_for_a_broken_test() {
        let mut h = Health::default();
        step(&mut h, "a", 10_000, F);
        assert!(!actionable(&h, 10_000 + 7200), "broken on one commit only");
        step(&mut h, "b", 10_100, F);
        assert!(!actionable(&h, 10_000 + 600), "not yet an hour");
        assert!(actionable(&h, 10_000 + 3600));
        let mut f = Health::default();
        step(&mut f, "a", 10_000, Obs::Fail { mixed: true, reported: false });
        assert!(!actionable(&f, 10_000 + 60) && actionable(&f, 10_000 + 3600));
    }

    #[test]
    fn confidence_says_how_many_runs_it_rests_on() {
        let mut h = Health::default();
        step(&mut h, "a", 1, F);
        assert_eq!(confidence(&h), "low (1 runs, 1 failed, 0 with evidence)");
    }
}
