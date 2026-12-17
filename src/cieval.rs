//! `ci-pool eval`: one score for whether the CI of a repository works, from what happened, not
//! from whether the pool's own tests pass. Pure: the caller reads the runs, the first start of
//! each judged run and the times of the pool's log lines; this judges them.
//!
//! Over the runs created in the window:
//! - needed: the newest run of each (workflow, event, head repository, branch); an older run of
//!   the same group was replaced by a newer commit and is counted as replaced, not judged;
//! - verdict rate: needed runs that ended with a result (success or failure) among those that had
//!   time to end (created more than `grace` ago, or ended);
//! - stuck: needed runs older than `grace` that still wait or run;
//! - time to verdict (created to ended) and queue wait (created to the first job's start), p50 and p90;
//! - outage: gaps of more than `OUTAGE_GAP_SECS` between lines of the pool's log (a live supervisor
//!   writes at least every 10 minutes), over the part of the window the kept log files cover.
//!
//! Score (0 to 100) = 50 x verdict rate + 30 x share with a verdict within an hour + 20 x (1 - outage share).

use std::collections::HashMap;

use serde::Serialize;

pub const OUTAGE_GAP_SECS: u64 = 15 * 60;
pub const FAST_SECS: u64 = 60 * 60;

/// One run, as read (times in seconds since 1970).
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub id: u64,
    pub workflow: u64,
    pub event: String,
    pub head_repo: String,
    pub branch: String,
    pub number: u64,
    /// Ended (`completed`) or not.
    pub ended: bool,
    /// What it ended with (`success`, `failure`, `cancelled`, ...), or what it does now when not ended.
    pub state: String,
    pub created: u64,
    pub updated: u64,
}

/// What the kept log files say: the times of their lines in the window, the time of the first line
/// they keep, and whether older lines were rotated away (the oldest kept file exists).
#[derive(Clone, Debug, Default)]
pub struct LogTimes {
    pub times: Vec<u64>,
    pub first: Option<u64>,
    pub rotated_away: bool,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Stuck {
    pub id: u64,
    pub branch: String,
    pub event: String,
    pub state: String,
    pub age_min: f64,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Gap {
    pub from: u64,
    pub to: u64,
    pub min: f64,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Spread {
    pub p50_min: Option<f64>,
    pub p90_min: Option<f64>,
    pub count: usize,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Eval {
    pub repo: String,
    pub at: u64,
    pub hours: f64,
    pub runs: usize,
    pub replaced: usize,
    pub judged: usize,
    pub outcomes: std::collections::BTreeMap<String, usize>,
    pub verdict_rate: Option<f64>,
    pub stuck: Vec<Stuck>,
    pub to_verdict: Spread,
    pub within_hour: f64,
    pub queue_wait: Spread,
    /// `None` when no log was read.
    pub outage_min: Option<f64>,
    pub outages: Vec<Gap>,
    /// Where the outage is measured from; `covers_window` false when older lines were rotated away.
    pub covers_from: Option<u64>,
    pub covers_window: Option<bool>,
    pub score: f64,
}

fn mins(secs: u64) -> f64 {
    (secs as f64 / 6.0).round() / 10.0
}

/// The value at `p` percent of `xs` (nearest rank).
fn pct(xs: &mut [u64], p: u64) -> Option<u64> {
    if xs.is_empty() {
        return None;
    }
    xs.sort_unstable();
    let i = ((p as f64 / 100.0) * (xs.len() - 1) as f64).round() as usize;
    Some(xs[i.min(xs.len() - 1)])
}

fn spread(mut xs: Vec<u64>) -> Spread {
    Spread { p50_min: pct(&mut xs, 50).map(mins), p90_min: pct(&mut xs, 90).map(mins), count: xs.len() }
}

/// The newest run of each group, and how many runs a newer one replaced.
pub fn needed(runs: &[Run]) -> (Vec<&Run>, usize) {
    let mut newest: HashMap<(u64, &str, String, &str), &Run> = HashMap::new();
    for r in runs {
        let key = (r.workflow, r.event.as_str(), r.head_repo.to_lowercase(), r.branch.as_str());
        let e = newest.entry(key).or_insert(r);
        if r.number > e.number {
            *e = r;
        }
    }
    let mut out: Vec<&Run> = newest.into_values().collect();
    out.sort_by_key(|r| r.id);
    let replaced = runs.len() - out.len();
    (out, replaced)
}

/// The needed runs that are judged: ended, or older than `grace`.
pub fn judged<'a>(needed: &[&'a Run], now: u64, grace: u64) -> Vec<&'a Run> {
    needed.iter().copied().filter(|r| r.ended || now.saturating_sub(r.created) >= grace).collect()
}

/// Gaps of more than `OUTAGE_GAP_SECS` from `start` through `times` to `now`.
pub fn gaps(times: &[u64], start: u64, now: u64) -> Vec<Gap> {
    let mut points: Vec<u64> = times.iter().copied().filter(|t| *t >= start && *t <= now).collect();
    points.sort_unstable();
    points.insert(0, start);
    points.push(now);
    points.windows(2).filter(|w| w[1] - w[0] > OUTAGE_GAP_SECS).map(|w| Gap { from: w[0], to: w[1], min: mins(w[1] - w[0]) }).collect()
}

/// Judges `runs` (the whole window from `since` to `now`). `starts` holds the first job's start of
/// the judged runs that started; `log` the kept log lines, when a log was read.
pub fn evaluate(repo: &str, runs: &[Run], starts: &HashMap<u64, u64>, log: Option<&LogTimes>, since: u64, now: u64, grace: u64) -> Eval {
    let (need, replaced) = needed(runs);
    let judged = judged(&need, now, grace);
    let mut outcomes = std::collections::BTreeMap::new();
    let (mut to_verdict, mut waits, mut stuck, mut results) = (Vec::new(), Vec::new(), Vec::new(), 0usize);
    for r in &judged {
        let kind = if r.ended { r.state.clone() } else { format!("stuck:{}", r.state) };
        *outcomes.entry(kind).or_insert(0) += 1;
        if !r.ended {
            stuck.push(Stuck { id: r.id, branch: r.branch.clone(), event: r.event.clone(), state: r.state.clone(), age_min: mins(now.saturating_sub(r.created)) });
        } else if matches!(r.state.as_str(), "success" | "failure") {
            results += 1;
            to_verdict.push(r.updated.saturating_sub(r.created));
        }
        if let Some(s) = starts.get(&r.id) {
            waits.push(s.saturating_sub(r.created));
        }
    }
    let verdict_rate = (!judged.is_empty()).then(|| results as f64 / judged.len() as f64);
    let within_hour = if to_verdict.is_empty() { 0.0 } else { to_verdict.iter().filter(|s| **s <= FAST_SECS).count() as f64 / to_verdict.len() as f64 };
    let (outages, covers_from, covers_window, uptime) = match log {
        None => (Vec::new(), None, None, 1.0),
        Some(l) => {
            // Before the first kept line there was no pool to be down, unless older lines were rotated away.
            let start = l.first.map_or(since, |f| f.max(since));
            let g = gaps(&l.times, start, now);
            let down: u64 = g.iter().map(|g| g.to - g.from).sum();
            let covered = now.saturating_sub(start);
            let up = if covered == 0 { 1.0 } else { 1.0 - down as f64 / covered as f64 };
            let whole = l.first.is_some_and(|f| f <= since || !l.rotated_away);
            (g, Some(start), Some(whole), up)
        }
    };
    let outage_min = log.map(|_| outages.iter().map(|g| g.min).sum::<f64>());
    let score = ((50.0 * verdict_rate.unwrap_or(0.0) + 30.0 * within_hour + 20.0 * uptime) * 10.0).round() / 10.0;
    Eval {
        repo: repo.to_string(),
        at: now,
        hours: (now - since) as f64 / 3600.0,
        runs: runs.len(),
        replaced,
        judged: judged.len(),
        outcomes,
        verdict_rate: verdict_rate.map(|v| (v * 1000.0).round() / 1000.0),
        stuck,
        to_verdict: spread(to_verdict),
        within_hour: (within_hour * 1000.0).round() / 1000.0,
        queue_wait: spread(waits),
        outage_min,
        outages,
        covers_from,
        covers_window,
        score,
    }
}

/// What a person reads. `iso` writes a time.
pub fn text(e: &Eval, iso: impl Fn(u64) -> String) -> String {
    let opt = |v: Option<f64>| v.map_or("-".to_string(), |v| v.to_string());
    let mut s = format!("{}: last {} h, {} runs ({} replaced by a newer commit)\n", e.repo, e.hours.round(), e.runs, e.replaced);
    s += &format!("  needed runs judged: {}  outcomes: {:?}\n", e.judged, e.outcomes);
    s += &format!("  verdict rate: {}  stuck: {}\n", e.verdict_rate.map_or("-".to_string(), |v| format!("{:.0}%", v * 100.0)), e.stuck.len());
    for st in &e.stuck {
        s += &format!("    stuck {} {} {} ({}) for {} min\n", st.id, st.event, st.branch, st.state, st.age_min);
    }
    s += &format!("  time to verdict (min): p50 {} p90 {}, within an hour {:.0}%\n", opt(e.to_verdict.p50_min), opt(e.to_verdict.p90_min), e.within_hour * 100.0);
    s += &format!("  queue wait (min): p50 {} p90 {} over {} started runs\n", opt(e.queue_wait.p50_min), opt(e.queue_wait.p90_min), e.queue_wait.count);
    match e.outage_min {
        None => s += "  outage: not measured (no log)\n",
        Some(m) => {
            s += &format!("  outage (min): {m}\n");
            if e.covers_window == Some(false) {
                s += &format!("  the kept log starts at {}: older lines were rotated away, the outage share is over what is kept\n", e.covers_from.map(&iso).unwrap_or_default());
            }
            for g in &e.outages {
                s += &format!("    {} .. {}  {} min\n", iso(g.from), iso(g.to), g.min);
            }
        }
    }
    s += &format!("  score: {} / 100\n", e.score);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: u64 = 3600;

    fn run(id: u64, branch: &str, number: u64, ended: bool, state: &str, created: u64, updated: u64) -> Run {
        Run { id, workflow: 1, event: "pull_request".into(), head_repo: "o/r".into(), branch: branch.into(), number, ended, state: state.into(), created, updated }
    }

    #[test]
    fn only_the_newest_run_of_a_branch_is_needed() {
        let runs = [run(1, "a", 1, true, "cancelled", 0, 0), run(2, "a", 2, true, "success", 0, 0), run(3, "b", 3, true, "failure", 0, 0)];
        let (need, replaced) = needed(&runs);
        assert_eq!(need.iter().map(|r| r.id).collect::<Vec<_>>(), vec![2, 3]);
        assert_eq!(replaced, 1);
    }

    #[test]
    fn a_run_within_its_grace_is_not_judged_and_one_past_it_is_stuck() {
        let now = 10 * H;
        let runs = [run(1, "a", 1, false, "queued", now - H, now - H), run(2, "b", 2, false, "queued", now - 3 * H, now - 3 * H)];
        let e = evaluate("o/r", &runs, &HashMap::new(), None, 0, now, 2 * H);
        assert_eq!(e.judged, 1);
        assert_eq!(e.stuck.len(), 1);
        assert_eq!(e.stuck[0].id, 2);
        assert_eq!(e.verdict_rate, Some(0.0));
    }

    #[test]
    fn the_score_is_its_three_shares() {
        let now = 10 * H;
        // Two results (one within an hour, one after two hours) and one cancelled run; no log.
        let runs = [run(1, "a", 1, true, "success", 0, 600), run(2, "b", 2, true, "failure", 0, 2 * H), run(3, "c", 3, true, "cancelled", 0, 60)];
        let starts: HashMap<u64, u64> = [(1, 60), (2, 120)].into();
        let e = evaluate("o/r", &runs, &starts, None, 0, now, 2 * H);
        assert_eq!(e.verdict_rate, Some(0.667));
        assert_eq!(e.within_hour, 0.5);
        assert_eq!(e.queue_wait.count, 2);
        assert_eq!(e.score, ((50.0 * 2.0 / 3.0 + 15.0 + 20.0) * 10.0f64).round() / 10.0);
    }

    #[test]
    fn an_outage_is_a_gap_in_the_log_and_time_before_the_first_kept_line_is_not_counted() {
        let now = 10 * H;
        let log = LogTimes { times: vec![4 * H, 4 * H + 600, 8 * H], first: Some(4 * H), rotated_away: false };
        let e = evaluate("o/r", &[], &HashMap::new(), Some(&log), 0, now, 2 * H);
        assert_eq!(e.outages.len(), 2, "{:?}", e.outages);
        assert_eq!(e.outages[0].from, 4 * H + 600);
        assert_eq!(e.covers_from, Some(4 * H));
        assert_eq!(e.covers_window, Some(true), "nothing rotated away: before the first line there was no pool");
        let rotated = LogTimes { rotated_away: true, ..log };
        assert_eq!(evaluate("o/r", &[], &HashMap::new(), Some(&rotated), 0, now, 2 * H).covers_window, Some(false));
    }

    #[test]
    fn short_gaps_are_not_outages() {
        assert!(gaps(&[100, 700, 1300], 0, 1500).is_empty());
        assert_eq!(gaps(&[100], 0, 100 + OUTAGE_GAP_SECS + 1).len(), 1);
    }
}
