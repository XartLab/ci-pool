//! The queue's numbers: pure functions from the event and command logs and a time window.
//! Nothing here reads a file or the clock; `compute` gets the events, the window and says what
//! it found.
//!
//! Where each thing is counted (so a window that cuts something in half has one answer):
//! - a pull request: entered when its `entered` falls in the window, an exit when its `landed` or
//!   `left` does. Queue time and the time breakdown use the pull requests that landed in the
//!   window, whole (not clipped), and need a known start (`unknown_start` counts the others);
//! - a batch: counted (runs, size, runtime, retries, wasted) in the window where it ended; one
//!   still running is not counted but does show in `max_running_checks`;
//! - peaks (`max_queue_size`, `max_running_checks`) look at the window only: what was already
//!   there when it opened counts from its first second.
//!
//! The time of a landed pull request is split into the first one that fits, per moment:
//! `freeze` (merging was frozen), `schedule` (a tested batch waited for its merge window), `ci` (a batch holding it was under test), `capacity` (another
//! batch was under test: the queue tests one batch at a time, so this is the wait for the one
//! test slot), `other` (nothing was under test: its own checks, a review, a dependency, the
//! gap between two polls).
use crate::conflict::activity::{self, Figures, Logged, Seen, Settled};
use crate::conflict::Lands;
use crate::events::{Event, Kind, Outcome, Reason};
use serde::Serialize;
use std::collections::BTreeMap;

pub mod timeout;

#[derive(Serialize, Debug, Clone, Copy, Default, PartialEq)]
pub struct Dist {
    pub n: u64,
    pub avg: f64,
    pub p95: f64,
    pub max: f64,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Day {
    /// Days since 1970-01-01 (UTC).
    pub day: u64,
    pub entered: u64,
    pub merged: u64,
    pub left: u64,
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Breakdown {
    pub queue_time: Dist,
    pub capacity: Dist,
    pub freeze: Dist,
    /// Time a tested batch waited for its merge window to open.
    pub schedule: Dist,
    pub ci: Dist,
    pub other: Dist,
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Retries {
    /// Times failed jobs were run again, and times a cancelled run was run again.
    pub reruns_failed: u64,
    pub reruns_cancelled: u64,
    /// Batches that were run again after a failure, and how many of those then passed.
    pub batches_retried: u64,
    pub passed_after_retry: u64,
    pub pass_rate: Option<f64>,
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Runs {
    /// Batches whose test ended in the window.
    pub runs: u64,
    pub wasted: u64,
    pub wasted_share: Option<f64>,
    /// Runs per pull request that landed after a test (those landed without a test are not counted).
    pub per_merged_pr: Option<f64>,
    pub by_outcome: BTreeMap<String, u64>,
}

/// What Fail First did: parts of a split whose runs were stopped because a check that had failed
/// failed again, so the rest of their runs were not waited for.
#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct FailFirst {
    /// Bisection steps (parts of a split) stopped early: the stats row `Failed Bisection Steps Stopped Early`.
    pub steps_stopped_early: u64,
    /// Seconds of runtime saved by those stops, estimated: what a part that is let run to the end
    /// takes (the average of the batches that passed in the window, else of all that ended) minus
    /// what the stopped part ran: the stats row `Fail First Time Saved`.
    pub time_saved_secs: f64,
}

/// Landings in the modes where batches do not wait for each other (`mode = "parallel"` or
/// `"isolated"`) that merged a batch into a base that had moved since it was built: the batch and
/// that base were never tested together.
#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Combined {
    pub landings: u64,
    pub prs: u64,
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Peak {
    pub value: u64,
    pub queue: String,
    /// The most pull requests that can be under test at once: the largest batch times
    /// `max_parallel_checks`. A queue longer than this has pull requests waiting for a test slot.
    pub capacity: Option<u64>,
}

/// Each record is one attempt, including retries and refusals.
#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct CommandCounts {
    pub by_kind: BTreeMap<String, u64>,
    pub by_trigger: BTreeMap<String, u64>,
    pub unreadable_lines: usize,
}

impl CommandCounts {
    pub fn add_log(&mut self, text: &str, from: u64, to: u64) {
        #[derive(serde::Deserialize)]
        struct Record<'a> {
            ts: u64,
            kind: &'a str,
            command_trigger: &'a str,
        }
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str::<Record>(line) {
                Ok(r) if (from..to).contains(&r.ts) => {
                    *self.by_kind.entry(r.kind.into()).or_default() += 1;
                    *self.by_trigger.entry(r.command_trigger.into()).or_default() += 1;
                }
                Ok(_) => {}
                Err(_) => self.unreadable_lines += 1,
            }
        }
    }
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Stats {
    pub from: u64,
    pub to: u64,
    pub days: f64,
    pub queues: Vec<String>,
    pub commands: CommandCounts,
    pub entered: u64,
    pub merged: u64,
    /// Pull requests that left the queue in the window, landed or not.
    pub exited: u64,
    /// Landed share of those that left the queue.
    pub merged_rate: Option<f64>,
    pub throughput_per_day: f64,
    /// Share of the queue time of landed pull requests spent waiting for the test slot.
    pub capacity_wait_share: Option<f64>,
    /// Each pull request once, by how it left: `merged` or a `Reason`.
    pub exits: BTreeMap<String, u64>,
    /// Exits caused by a confirmed CI failure (failed or timed out) over all exits.
    pub ci_failure_rate: Option<f64>,
    pub bisections: u64,
    pub fail_first: FailFirst,
    /// Landings whose combination with the base was not tested.
    pub untested_combinations: Combined,
    /// What batch size and how many checks at once these numbers call for (`core::sizing::advise`),
    /// when the window holds batches that ended and pull requests that merged.
    pub advice: Option<crate::core::sizing::Advice>,
    /// Conflicts the queue settled or left by rule, in the window.
    pub conflicts: Figures,
    pub retries: Retries,
    pub ci_runs: Runs,
    pub max_queue_size: Peak,
    pub avg_batch_size: Option<f64>,
    pub max_batch_size: Option<u64>,
    pub max_running_checks: u64,
    pub breakdown: Breakdown,
    pub ci_runtime: Dist,
    pub trend: Vec<Day>,
    /// Exits whose `entered` is not in the log (it was trimmed or came before the log).
    pub unknown_start: u64,
}

struct Stay {
    start: Option<u64>,
    end: u64,
    pr: u64,
    merged: Option<bool>,
    reason: Option<Reason>,
}

struct Batch {
    id: String,
    prs: Vec<u64>,
    start: u64,
    end: Option<u64>,
    outcome: Option<Outcome>,
    cap: usize,
    parallel: usize,
    failed_reruns: u64,
    cancelled_reruns: u64,
}

#[derive(Default)]
struct Queue {
    stays: Vec<Stay>,
    open: BTreeMap<u64, u64>,
    batches: Vec<Batch>,
    splits: Vec<u64>,
    /// (when, seconds the part had run) of each part Fail First stopped.
    stops: Vec<(u64, u64)>,
    /// (when, how many pull requests) of each landing merged into a base that had moved.
    combined: Vec<(u64, u64)>,
    frozen: Vec<(u64, u64)>,
    frozen_since: Option<u64>,
    windowed: Vec<(u64, u64)>,
    windowed_since: Option<u64>,
    entered: Vec<u64>,
    conflicts: Vec<(u64, u64, Lands, Settled, Vec<Seen>)>,
}

fn dist(mut v: Vec<f64>) -> Dist {
    if v.is_empty() {
        return Dist::default();
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let rank = ((v.len() as f64) * 0.95).ceil() as usize;
    Dist { n: v.len() as u64, avg: v.iter().sum::<f64>() / v.len() as f64, p95: v[rank.clamp(1, v.len()) - 1], max: v[v.len() - 1] }
}

fn share(a: u64, b: u64) -> Option<f64> {
    (b > 0).then(|| a as f64 / b as f64)
}

fn reason_name(r: Reason) -> String {
    serde_json::to_value(r).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

fn outcome_name(o: Outcome) -> String {
    serde_json::to_value(o).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

/// The highest count at once of intervals, each clipped to the window; the level at the start
/// counts. Intervals that end where another starts do not overlap.
fn peak(spans: &[(u64, u64)], from: u64, to: u64) -> u64 {
    let mut ev: Vec<(u64, i64)> = Vec::new();
    for &(s, e) in spans {
        let (s, e) = (s.max(from), e.min(to));
        if s < e {
            ev.push((s, 1));
            ev.push((e, -1));
        }
    }
    ev.sort();
    let (mut now, mut top) = (0i64, 0i64);
    for (_, d) in ev {
        now += d;
        top = top.max(now);
    }
    top as u64
}

fn day_of(trend: &mut BTreeMap<u64, Day>, t: u64) -> &mut Day {
    let d = t / 86400;
    trend.entry(d).or_insert(Day { day: d, entered: 0, merged: 0, left: 0 })
}

fn read(events: &[Event]) -> BTreeMap<String, Queue> {
    let mut qs: BTreeMap<String, Queue> = BTreeMap::new();
    for e in events {
        // What is done to every queue's pauses at once belongs to no queue's numbers.
        if matches!(e.kind, Kind::HoldsReset { .. }) {
            continue;
        }
        let q = qs.entry(e.queue.clone()).or_default();
        let t = e.t;
        match &e.kind {
            Kind::Entered { pr } => {
                if !q.open.contains_key(pr) {
                    q.open.insert(*pr, t);
                    q.entered.push(t);
                }
            }
            Kind::Landed { prs, tested } => {
                for pr in prs {
                    let start = q.open.remove(pr);
                    q.stays.push(Stay { start, end: t, pr: *pr, merged: Some(*tested), reason: None });
                }
            }
            Kind::Left { pr, reason, .. } => {
                let start = q.open.remove(pr);
                q.stays.push(Stay { start, end: t, pr: *pr, merged: None, reason: Some(*reason) });
            }
            // A removal of a finished freeze from the file: nothing to count. A flaky finding is a
            // note about a batch already counted by its `ended` and `retried` events.
            Kind::FreezeEnded { .. } | Kind::HoldsReset { .. } | Kind::Flaky { .. } => {}
            Kind::Started { batch, prs, cap, parallel, .. } => q.batches.push(Batch { id: batch.clone(), prs: prs.clone(), start: t, end: None, outcome: None, cap: *cap, parallel: *parallel, failed_reruns: 0, cancelled_reruns: 0 }),
            Kind::Ended { batch, outcome, .. } => {
                if let Some(b) = q.batches.iter_mut().rev().find(|b| b.id == *batch && b.end.is_none()) {
                    b.end = Some(t);
                    b.outcome = Some(*outcome);
                }
            }
            Kind::Retried { batch, failed, .. } => {
                if let Some(b) = q.batches.iter_mut().rev().find(|b| b.id == *batch && b.end.is_none()) {
                    if *failed {
                        b.failed_reruns += 1;
                    } else {
                        b.cancelled_reruns += 1;
                    }
                }
            }
            Kind::Split { .. } => q.splits.push(t),
            Kind::StoppedEarly { after_secs, .. } => q.stops.push((t, *after_secs)),
            Kind::Combined { prs, .. } => q.combined.push((t, prs.len() as u64)),
            Kind::Conflict { pr, lands, settled, files } => q.conflicts.push((t, *pr, *lands, *settled, files.clone())),
            Kind::Frozen => {
                q.frozen_since.get_or_insert(t);
            }
            Kind::Thawed => {
                if let Some(s) = q.frozen_since.take() {
                    q.frozen.push((s, t));
                }
            }
            Kind::WindowClosed => {
                q.windowed_since.get_or_insert(t);
            }
            Kind::WindowOpened => {
                if let Some(s) = q.windowed_since.take() {
                    q.windowed.push((s, t));
                }
            }
        }
    }
    qs
}

/// Seconds of one landed pull request's stay, by what it was waiting for.
fn split_stay(q: &Queue, pr: u64, start: u64, end: u64, to: u64) -> [f64; 5] {
    let frozen: Vec<(u64, u64)> = q.frozen.iter().copied().chain(q.frozen_since.map(|s| (s, to))).collect();
    let windowed: Vec<(u64, u64)> = q.windowed.iter().copied().chain(q.windowed_since.map(|s| (s, to))).collect();
    let tests: Vec<(u64, u64, bool)> = q.batches.iter().map(|b| (b.start, b.end.unwrap_or(to), b.prs.contains(&pr))).collect();
    let mut cuts = vec![start, end];
    for &(s, e) in &frozen {
        cuts.extend([s, e]);
    }
    for &(s, e) in &windowed {
        cuts.extend([s, e]);
    }
    for &(s, e, _) in &tests {
        cuts.extend([s, e]);
    }
    cuts.retain(|c| *c >= start && *c <= end);
    cuts.sort();
    cuts.dedup();
    let mut out = [0f64; 5]; // capacity, freeze, schedule, ci, other
    for w in cuts.windows(2) {
        let (a, len) = (w[0], (w[1] - w[0]) as f64);
        let at = |s: u64, e: u64| s <= a && a < e;
        let slot = if frozen.iter().any(|&(s, e)| at(s, e)) {
            1
        } else if windowed.iter().any(|&(s, e)| at(s, e)) {
            2
        } else if tests.iter().any(|&(s, e, own)| own && at(s, e)) {
            3
        } else if tests.iter().any(|&(s, e, _)| at(s, e)) {
            0
        } else {
            4
        };
        out[slot] += len;
    }
    out
}

/// The numbers for the window `[from, to)` in seconds since the epoch. `events` in time order.
pub fn compute(events: &[Event], from: u64, to: u64) -> Stats {
    let qs = read(events);
    let win = |t: u64| from <= t && t < to;
    let mut s = Stats { from, to, days: to.saturating_sub(from) as f64 / 86400.0, queues: qs.keys().cloned().collect(), ..Stats::default() };
    let mut trend: BTreeMap<u64, Day> = BTreeMap::new();
    let (mut ci_t, mut frz, mut sch, mut oth, mut total) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut cap_t: Vec<f64> = Vec::new();
    let (mut runtime, mut sizes, mut passed_runtime) = (Vec::new(), Vec::new(), Vec::new());
    let mut stops: Vec<u64> = Vec::new();
    let (mut tested_merged, mut ci_fail) = (0u64, 0u64);
    let mut running: Vec<(u64, u64)> = Vec::new();
    let mut met: Vec<&(u64, u64, Lands, Settled, Vec<Seen>)> = Vec::new();
    for (name, q) in &qs {
        for &t in q.entered.iter().filter(|t| win(**t)) {
            s.entered += 1;
            day_of(&mut trend, t).entered += 1;
        }
        for st in q.stays.iter().filter(|x| win(x.end)) {
            s.exited += 1;
            if st.start.is_none() {
                s.unknown_start += 1;
            }
            match (st.merged, st.reason) {
                (Some(tested), _) => {
                    s.merged += 1;
                    tested_merged += tested as u64;
                    *s.exits.entry("merged".into()).or_default() += 1;
                    day_of(&mut trend, st.end).merged += 1;
                    if let Some(start) = st.start {
                        let [c, f, w, i, o] = split_stay(q, st.pr, start, st.end, to);
                        total.push((st.end - start) as f64);
                        cap_t.push(c);
                        frz.push(f);
                        sch.push(w);
                        ci_t.push(i);
                        oth.push(o);
                    }
                }
                (None, Some(r)) => {
                    *s.exits.entry(reason_name(r)).or_default() += 1;
                    day_of(&mut trend, st.end).left += 1;
                    if matches!(r, Reason::CiFailed | Reason::CiTimeout) {
                        ci_fail += 1;
                    }
                }
                _ => {}
            }
        }
        s.bisections += q.splits.iter().filter(|t| win(**t)).count() as u64;
        stops.extend(q.stops.iter().filter(|(t, _)| win(*t)).map(|(_, secs)| *secs));
        for (_, n) in q.combined.iter().filter(|(t, _)| win(*t)) {
            s.untested_combinations.landings += 1;
            s.untested_combinations.prs += n;
        }
        met.extend(q.conflicts.iter().filter(|c| win(c.0)));
        for b in &q.batches {
            running.push((b.start, b.end.unwrap_or(to)));
            let Some(end) = b.end.filter(|e| win(*e)) else { continue };
            s.ci_runs.runs += 1;
            let o = b.outcome.unwrap_or(Outcome::Failed);
            *s.ci_runs.by_outcome.entry(outcome_name(o)).or_default() += 1;
            if o != Outcome::Passed {
                s.ci_runs.wasted += 1;
            }
            if matches!(o, Outcome::Passed | Outcome::Failed | Outcome::TimedOut) {
                runtime.push((end - b.start) as f64);
            }
            if o == Outcome::Passed {
                passed_runtime.push((end - b.start) as f64);
            }
            sizes.push(b.prs.len() as f64);
            s.max_batch_size = Some(s.max_batch_size.unwrap_or(0).max(b.cap as u64));
            s.retries.reruns_failed += b.failed_reruns;
            s.retries.reruns_cancelled += b.cancelled_reruns;
            if b.failed_reruns > 0 {
                s.retries.batches_retried += 1;
                s.retries.passed_after_retry += (o == Outcome::Passed) as u64;
            }
        }
        let spans: Vec<(u64, u64)> = q.stays.iter().filter_map(|x| x.start.map(|st| (st, x.end))).chain(q.open.values().map(|st| (*st, to))).collect();
        let size = peak(&spans, from, to);
        if size > s.max_queue_size.value {
            let cap = q.batches.last().map(|b| (b.cap * b.parallel) as u64);
            s.max_queue_size = Peak { value: size, queue: name.clone(), capacity: cap };
        }
    }
    met.sort_by_key(|c| c.0);
    let logged: Vec<Logged> = met.iter().map(|c| Logged { t: c.0, pr: c.1, lands: c.2, settled: c.3, files: &c.4 }).collect();
    s.conflicts = activity::compute(&logged);
    s.merged_rate = share(s.merged, s.exited);
    s.throughput_per_day = if s.days > 0.0 { s.merged as f64 / s.days } else { 0.0 };
    s.ci_failure_rate = share(ci_fail, s.exited);
    s.retries.pass_rate = share(s.retries.passed_after_retry, s.retries.batches_retried);
    s.ci_runs.wasted_share = share(s.ci_runs.wasted, s.ci_runs.runs);
    s.ci_runs.per_merged_pr = (tested_merged > 0).then(|| s.ci_runs.runs as f64 / tested_merged as f64);
    s.avg_batch_size = (!sizes.is_empty()).then(|| sizes.iter().sum::<f64>() / sizes.len() as f64);
    s.max_running_checks = peak(&running, from, to);
    let total_sum: f64 = total.iter().sum();
    s.capacity_wait_share = (total_sum > 0.0).then(|| cap_t.iter().sum::<f64>() / total_sum);
    s.breakdown = Breakdown { queue_time: dist(total), capacity: dist(cap_t), freeze: dist(frz), schedule: dist(sch), ci: dist(ci_t), other: dist(oth) };
    let typical = |v: &[f64]| (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64);
    let typical_run = typical(&passed_runtime).or_else(|| typical(&runtime));
    s.fail_first = FailFirst { steps_stopped_early: stops.len() as u64, time_saved_secs: stops.iter().map(|after| crate::core::failfirst::saved_secs(typical_run, *after)).sum() };
    s.ci_runtime = dist(runtime);
    s.advice = (s.ci_runtime.n > 0 && s.ci_runs.runs > 0 && s.merged > 0 && s.days > 0.0).then(|| {
        let passed = s.ci_runs.by_outcome.get("passed").copied().unwrap_or(0) as f64;
        crate::core::sizing::advise(&crate::core::sizing::Inputs { ci_minutes: s.ci_runtime.avg / 60.0, pass_rate: passed / s.ci_runs.runs as f64, merges_per_hour: s.merged as f64 / (s.days * 24.0), usage_pct: 100.0 })
    });
    s.trend = trend.into_values().filter(|d| win(d.day * 86400) || win(d.day * 86400 + 86399)).collect();
    s
}

/// `7m12s`, `1h05m`, `42s`.
pub fn dur(secs: f64) -> String {
    let s = secs.round() as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

fn pct(v: Option<f64>) -> String {
    v.map(|x| format!("{:.0}%", x * 100.0)).unwrap_or_else(|| "-".into())
}

fn num(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.1}")).unwrap_or_else(|| "-".into())
}

fn triple(d: &Dist) -> String {
    if d.n == 0 { "-".into() } else { format!("avg {} p95 {} max {}", dur(d.avg), dur(d.p95), dur(d.max)) }
}

/// One short screen.
pub fn render(s: &Stats) -> String {
    let mut o = String::new();
    let mut line = |t: String| {
        o.push_str(&t);
        o.push('\n');
    };
    line(format!("merge queue, last {:.1} days, {} queue(s)", s.days, s.queues.len()));
    for (group, counts) in [("kind", &s.commands.by_kind), ("trigger", &s.commands.by_trigger)] {
        if !counts.is_empty() {
            let entries: Vec<_> = counts.iter().map(|(k, v)| format!("{k} {v}")).collect();
            line(format!("  commands by {group}: {}", entries.join("  ")));
        }
    }
    if s.entered == 0 && s.exited == 0 && s.ci_runs.runs == 0 {
        if s.commands.by_kind.is_empty() {
            line("  nothing in this window (the queue writes its event log only when it writes: `ci-pool queue --write` or the supervisor)".into());
        }
        return o;
    }
    line(format!("  entered {}  merged {}  left {}  merged rate {}  throughput {:.1}/day", s.entered, s.merged, s.exited - s.merged, pct(s.merged_rate), s.throughput_per_day));
    line(format!("  queue time {}  (waiting for the test slot: {})", triple(&s.breakdown.queue_time), pct(s.capacity_wait_share)));
    line(format!("  of it, avg: capacity {}  freeze {}  schedule {}  ci {}  other {}", dur(s.breakdown.capacity.avg), dur(s.breakdown.freeze.avg), dur(s.breakdown.schedule.avg), dur(s.breakdown.ci.avg), dur(s.breakdown.other.avg)));
    line(format!("  CI runs {} ({} per merged PR, {} wasted)  runtime {}", s.ci_runs.runs, num(s.ci_runs.per_merged_pr), pct(s.ci_runs.wasted_share), triple(&s.ci_runtime)));
    line(format!("  CI failure rate {}  bisections {}  reruns {} of failed jobs ({} batches, {} passed)", pct(s.ci_failure_rate), s.bisections, s.retries.reruns_failed, s.retries.batches_retried, pct(s.retries.pass_rate)));
    if s.fail_first.steps_stopped_early > 0 {
        line(format!("  Fail First: {} bisection step(s) stopped early, about {} of runtime saved", s.fail_first.steps_stopped_early, dur(s.fail_first.time_saved_secs)));
    }
    if s.untested_combinations.landings > 0 {
        line(format!("  {} landing(s) of {} pull request(s) were merged into a base that had moved: not tested together with what landed before them (mode parallel or isolated)", s.untested_combinations.landings, s.untested_combinations.prs));
    }
    if let Some(a) = &s.advice {
        line(format!("  at these numbers: batch size {}, {} check(s) at once, about {:.2} runs per pull request (`ci-pool queue --advise` takes your own figures)", a.batch_size, a.parallel_checks, a.runs_per_pr));
    }
    let cap = s.max_queue_size.capacity.map(|c| format!(" (batch limit times parallel checks {c})")).unwrap_or_default();
    line(format!("  max queue size {}{}  avg batch size {} (largest allowed {})  max running checks {}", s.max_queue_size.value, cap, num(s.avg_batch_size), s.max_batch_size.map(|v| v.to_string()).unwrap_or_else(|| "-".into()), s.max_running_checks));
    let exits: Vec<String> = s.exits.iter().map(|(k, v)| format!("{k} {v}")).collect();
    line(format!("  exits: {}", if exits.is_empty() { "-".into() } else { exits.join(", ") }));
    if s.unknown_start > 0 {
        line(format!("  {} exit(s) have no known start (the log was trimmed): left out of queue time", s.unknown_start));
    }
    for l in activity::render(&s.conflicts) {
        line(l);
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    const Q: &str = "o/r@main";
    const D: u64 = 86400;
    fn ev(t: u64, kind: Kind) -> Event {
        Event { t, queue: Q.into(), kind }
    }
    fn entered(t: u64, pr: u64) -> Event {
        ev(t, Kind::Entered { pr })
    }
    fn started(t: u64, id: &str, prs: &[u64]) -> Event {
        ev(t, Kind::Started { batch: id.into(), prs: prs.to_vec(), cap: 4, parallel: 1, retest: false })
    }
    fn ended(t: u64, id: &str, prs: &[u64], outcome: Outcome) -> Event {
        ev(t, Kind::Ended { batch: id.into(), prs: prs.to_vec(), outcome })
    }
    fn landed(t: u64, prs: &[u64]) -> Event {
        ev(t, Kind::Landed { prs: prs.to_vec(), tested: true })
    }
    fn left(t: u64, pr: u64, reason: Reason) -> Event {
        ev(t, Kind::Left { pr, reason, why: String::new() })
    }

    #[test]
    fn conflicts_settled_by_rule_are_counted_by_landing_inside_the_window_and_shown_by_the_command() {
        let lock = vec![Seen { path: "Cargo.lock".into(), strategy: "lockfile".into(), left: None }];
        let c = |t: u64, pr: u64, lands: Lands, settled: Settled, files: &[Seen]| ev(t, Kind::Conflict { pr, lands, settled, files: files.to_vec() });
        let log = [entered(10, 1), c(20, 1, Lands::Batch, Settled::Resolved, &lock), c(30, 2, Lands::Push, Settled::Left, &[Seen { path: "a.rs".into(), strategy: String::new(), left: Some(crate::conflict::LeftCode::NoRule) }]), c(D + 5, 3, Lands::Push, Settled::Resolved, &lock)];
        let s = compute(&log, 0, D);
        assert_eq!(s.conflicts.prs, 2);
        assert_eq!((s.conflicts.by_landing["batch"].resolved, s.conflicts.by_landing["push"].left), (1, 1));
        assert_eq!(s.conflicts.groups["left: no rule covers it"][0].path, "a.rs");
        let text = render(&s);
        assert!(text.contains("conflicts met by 2 pull request(s)") && text.contains("`Cargo.lock` x1"), "{text}");
        assert!(serde_json::to_string(&s).unwrap().contains("\"conflicts\":{\"prs\":2"));
        assert_eq!(compute(&log, D, 2 * D).conflicts.prs, 1);
        // The log line of an event keeps what a reader needs, in a stable shape.
        let line = serde_json::to_string(&c(20, 1, Lands::Batch, Settled::Resolved, &lock)).unwrap();
        assert_eq!(line, r#"{"t":20,"queue":"o/r@main","e":"conflict","pr":1,"lands":"batch","settled":"resolved","files":[{"path":"Cargo.lock","strategy":"lockfile"}]}"#);
        assert_eq!(serde_json::from_str::<Event>(&line).unwrap(), c(20, 1, Lands::Batch, Settled::Resolved, &lock));
    }

    #[test]
    fn command_attempts_use_the_queue_window_and_both_groupings() {
        let mut s = compute(&[], 10, 20);
        let records = [(9, "queue", "comment"), (10, "queue", "comment"), (11, "dequeue", "comment"),
            (19, "dequeue", "push"), (20, "requeue", "comment")];
        let log = records.map(|(ts, cmd, trigger)| crate::commands::log_line(ts, "o/r", 1, cmd, trigger, "a", 1, "b", ts != 11)).join("\n");
        s.commands.add_log(&log, s.from, s.to);
        s.commands.add_log("bad line\n{}", s.from, s.to);
        assert_eq!(serde_json::to_value(&s).unwrap()["commands"], serde_json::json!({
            "by_kind": {"command.queue":1, "command.dequeue":2}, "by_trigger": {"comment":2, "push":1}, "unreadable_lines":2
        }));
        let text = render(&s);
        assert!(text.contains("command.dequeue 2") && text.contains("push 1") && !text.contains("nothing in this window"));
    }

    #[test]
    fn an_empty_log_has_no_numbers_and_says_so() {
        let s = compute(&[], 0, 7 * D);
        assert_eq!((s.entered, s.merged, s.exited, s.max_running_checks, s.max_queue_size.value), (0, 0, 0, 0, 0));
        assert_eq!((s.merged_rate, s.ci_failure_rate, s.avg_batch_size, s.capacity_wait_share), (None, None, None, None));
        assert_eq!(s.breakdown.queue_time.n, 0);
        assert!(s.trend.is_empty());
        let text = render(&s);
        assert!(text.contains("nothing in this window"), "{text}");
        assert_eq!(compute(&[], 5, 5).throughput_per_day, 0.0);
    }

    #[test]
    fn one_pull_request_gives_every_figure_once() {
        let log = [entered(1000, 7), started(1100, "t1", &[7]), ended(1700, "t1", &[7], Outcome::Passed), landed(1700, &[7])];
        let s = compute(&log, 0, D);
        assert_eq!((s.entered, s.merged, s.exited, s.merged_rate), (1, 1, 1, Some(1.0)));
        assert_eq!((s.ci_runs.runs, s.ci_runs.wasted, s.ci_runs.per_merged_pr, s.ci_runs.wasted_share), (1, 0, Some(1.0), Some(0.0)));
        assert_eq!((s.avg_batch_size, s.max_batch_size, s.max_running_checks, s.max_queue_size.value), (Some(1.0), Some(4), 1, 1));
        assert_eq!(s.max_queue_size.capacity, Some(4));
        // 700 s in the queue: 100 s before the test (nothing else running), 600 s of CI.
        assert_eq!(s.breakdown.queue_time, Dist { n: 1, avg: 700.0, p95: 700.0, max: 700.0 });
        assert_eq!((s.breakdown.ci.avg, s.breakdown.other.avg, s.breakdown.capacity.avg, s.breakdown.freeze.avg), (600.0, 100.0, 0.0, 0.0));
        assert_eq!(s.capacity_wait_share, Some(0.0));
        assert_eq!(s.ci_runtime, Dist { n: 1, avg: 600.0, p95: 600.0, max: 600.0 });
        assert_eq!((s.ci_failure_rate, s.bisections, s.exits.get("merged")), (Some(0.0), 0, Some(&1)));
        assert_eq!(s.throughput_per_day, 1.0);
        assert_eq!(s.trend, vec![Day { day: 0, entered: 1, merged: 1, left: 0 }]);
        assert!(render(&s).contains("merged rate 100%"));
    }

    #[test]
    fn a_pull_request_behind_another_batch_waits_for_capacity_and_a_freeze_is_its_own_time() {
        let log = [
            entered(0, 1),
            started(0, "a", &[1]),
            entered(100, 2),
            ev(300, Kind::Frozen),
            ev(400, Kind::Thawed),
            ended(600, "a", &[1], Outcome::Passed),
            landed(600, &[1]),
            started(600, "b", &[2]),
            ended(900, "b", &[2], Outcome::Passed),
            landed(900, &[2]),
        ];
        let s = compute(&log, 0, D);
        // Pull request 2: 100..300 capacity, 300..400 freeze, 400..600 capacity, 600..900 own CI;
        // pull request 1: 0..300 CI, 300..400 freeze, 400..600 CI.
        assert_eq!((s.breakdown.capacity.max, s.breakdown.freeze.max, s.breakdown.ci.max), (400.0, 100.0, 500.0));
        assert_eq!(s.max_queue_size.value, 2);
        assert_eq!(s.max_running_checks, 1, "batches that follow each other do not overlap");
        // 400 s of capacity wait (pull request 2) in 600 + 800 s of queue time.
        assert!((s.capacity_wait_share.unwrap() - 400.0 / 1400.0).abs() < 1e-9);
    }

    #[test]
    fn the_wait_for_a_merge_window_is_its_own_time() {
        let log = [
            entered(0, 1),
            started(0, "a", &[1]),
            ended(300, "a", &[1], Outcome::Passed),
            ev(300, Kind::WindowClosed),
            ev(700, Kind::WindowOpened),
            landed(700, &[1]),
        ];
        let s = compute(&log, 0, D);
        assert_eq!((s.breakdown.schedule.avg, s.breakdown.ci.avg, s.breakdown.queue_time.avg), (400.0, 300.0, 700.0));
        assert!(render(&s).contains("schedule 6m40s"), "{}", render(&s));
    }

    #[test]
    fn a_bisected_batch_counts_runs_waste_exits_and_failure_rate() {
        let log = [
            entered(0, 1),
            entered(0, 2),
            started(10, "t1", &[1, 2]),
            ev(100, Kind::Retried { batch: "t1".into(), prs: vec![1, 2], failed: true, attempt: 1 }),
            ended(200, "t1", &[1, 2], Outcome::Failed),
            ev(200, Kind::Split { prs: vec![1, 2], first: vec![1], second: vec![2], sub_batches: 2 }),
            ev(210, Kind::Started { batch: "t2".into(), prs: vec![1], cap: 4, parallel: 1, retest: true }),
            ended(300, "t2", &[1], Outcome::Passed),
            landed(300, &[1]),
            ev(310, Kind::Started { batch: "t3".into(), prs: vec![2], cap: 4, parallel: 1, retest: true }),
            ended(400, "t3", &[2], Outcome::Failed),
            ev(400, Kind::Left { pr: 2, reason: Reason::CiFailed, why: "CI failed on the merged result".into() }),
        ];
        let s = compute(&log, 0, D);
        assert_eq!((s.bisections, s.ci_runs.runs, s.ci_runs.wasted), (1, 3, 2));
        assert_eq!(s.ci_runs.per_merged_pr, Some(3.0));
        assert_eq!(s.ci_runs.by_outcome.get("failed"), Some(&2));
        assert_eq!((s.entered, s.merged, s.exited, s.merged_rate, s.ci_failure_rate), (2, 1, 2, Some(0.5), Some(0.5)));
        assert_eq!(s.exits.get("ci_failed"), Some(&1));
        assert_eq!(s.avg_batch_size, Some(4.0 / 3.0));
        assert_eq!((s.retries.reruns_failed, s.retries.batches_retried, s.retries.passed_after_retry, s.retries.pass_rate), (1, 1, 0, Some(0.0)));
        assert_eq!(s.max_queue_size.value, 2);
        assert_eq!(s.ci_runtime.n, 3);
        assert_eq!(s.ci_runtime.max, 190.0);
    }

    #[test]
    fn what_the_numbers_call_for_is_worked_out_from_the_runs_that_ended_and_what_merged() {
        // Twelve batches of 10 minutes, ten passing; 24 pull requests merged in a day: one an hour.
        let mut log = Vec::new();
        for i in 0..12u64 {
            let t = i * 3600;
            log.push(entered(t, i + 1));
            log.push(started(t, &format!("b{i}"), &[i + 1]));
            log.push(ended(t + 600, &format!("b{i}"), &[i + 1], if i < 10 { Outcome::Passed } else { Outcome::Failed }));
            if i < 10 {
                log.push(landed(t + 600, &[i + 1]));
            }
        }
        let s = compute(&log, 0, D);
        let a = s.advice.expect("runs ended and pull requests merged");
        let want = crate::core::sizing::advise(&crate::core::sizing::Inputs { ci_minutes: 10.0, pass_rate: 10.0 / 12.0, merges_per_hour: 10.0 / 24.0, usage_pct: 100.0 });
        assert_eq!(a, want);
        assert!(render(&s).contains("at these numbers: batch size"));
        assert!(compute(&[], 0, D).advice.is_none());
    }

    #[test]
    fn a_pull_request_that_left_after_the_cap_or_untested_is_an_exit_of_its_own() {
        let log = [entered(0, 1), entered(0, 2), left(10, 1, Reason::BisectionCap), left(10, 2, Reason::Eliminated)];
        let s = compute(&log, 0, D);
        assert_eq!((s.exits.get("bisection_cap"), s.exits.get("eliminated")), (Some(&1), Some(&1)));
        assert_eq!(s.ci_failure_rate, Some(0.0), "neither is a confirmed CI failure of its own");
    }

    #[test]
    fn landings_merged_into_a_moved_base_are_counted_and_said() {
        let log = [entered(0, 1), entered(0, 2), landed(10, &[1]), landed(20, &[2]), ev(20, Kind::Combined { prs: vec![2], commit: String::new() }), ev(30 + D, Kind::Combined { prs: vec![3, 4], commit: String::new() })];
        let s = compute(&log, 0, D);
        assert_eq!((s.untested_combinations.landings, s.untested_combinations.prs), (1, 1), "only the one inside the window");
        assert!(render(&s).contains("1 landing(s) of 1 pull request(s) were merged into a base that had moved"), "{}", render(&s));
        let s = compute(&[entered(0, 1), landed(10, &[1])], 0, D);
        assert_eq!(s.untested_combinations, Combined::default());
        assert!(!render(&s).contains("merged into a base that had moved"), "nothing to say in a serial queue");
    }

    #[test]
    fn exits_that_are_not_confirmed_ci_failures_stay_out_of_the_failure_rate() {
        let log = [entered(0, 1), entered(0, 2), entered(0, 3), left(10, 1, Reason::CiCancelled), left(10, 2, Reason::KnownRed), left(10, 3, Reason::CiTimeout)];
        let s = compute(&log, 0, D);
        assert_eq!((s.exited, s.ci_failure_rate), (3, Some(1.0 / 3.0)));
        assert_eq!((s.exits.get("ci_cancelled"), s.exits.get("known_red"), s.exits.get("ci_timeout")), (Some(&1), Some(&1), Some(&1)));
        assert_eq!(s.merged_rate, Some(0.0));
    }

    #[test]
    fn a_window_that_cuts_a_batch_in_half_counts_it_where_it_ended_and_the_peak_where_it_ran() {
        let log = [entered(50, 1), started(100, "t1", &[1]), ended(300, "t1", &[1], Outcome::Passed), landed(300, &[1]), entered(310, 2), started(320, "t2", &[2])];
        // The window opens at 200, in the middle of t1; t2 is still running at 350 when it closes.
        let s = compute(&log, 200, 350);
        assert_eq!(s.ci_runs.runs, 1, "t1 ended inside, t2 has not ended");
        assert_eq!((s.entered, s.merged, s.exited), (1, 1, 1), "only what happened inside");
        assert_eq!(s.max_running_checks, 1);
        assert_eq!(s.max_queue_size.value, 1);
        assert_eq!(s.breakdown.queue_time.avg, 250.0, "a stay is whole, not cut at the window");
        // Before it opens nothing ended, and the peak there is the batch that was running.
        let early = compute(&log, 0, 150);
        assert_eq!((early.ci_runs.runs, early.merged, early.max_running_checks), (0, 0, 1));
        assert_eq!(compute(&log, 301, 305).max_running_checks, 0);
    }

    #[test]
    fn batches_tested_at_once_in_one_queue_are_running_checks_and_the_second_waits_only_until_it_starts() {
        let log = [entered(0, 1), entered(0, 2), started(0, "a", &[1]), started(100, "b", &[2]), ended(400, "a", &[1], Outcome::Passed), landed(400, &[1]), ended(500, "b", &[2], Outcome::Passed), landed(500, &[2])];
        let s = compute(&log, 0, D);
        assert_eq!(s.max_running_checks, 2);
        // PR2 waited 100 s for a check, then 400 s for its own; PR1 had 400 s of its own.
        assert_eq!((s.breakdown.capacity.max, s.breakdown.ci.max), (100.0, 400.0));
    }

    #[test]
    fn two_queues_testing_at_once_peak_at_two_and_a_trimmed_log_is_counted_not_hidden() {
        let other = |t: u64, kind: Kind| Event { t, queue: "o/s@main".into(), kind };
        let log = [
            started(0, "a", &[1]),
            Event { t: 10, queue: "o/s@main".into(), kind: Kind::Started { batch: "b".into(), prs: vec![9], cap: 2, parallel: 1, retest: false } },
            ended(50, "a", &[1], Outcome::Passed),
            landed(50, &[1]), // its `entered` is gone
            other(60, Kind::Frozen),
        ];
        let s = compute(&log, 0, 100);
        assert_eq!(s.max_running_checks, 2);
        assert_eq!((s.merged, s.unknown_start), (1, 1));
        assert_eq!(s.breakdown.queue_time.n, 0);
        assert!(render(&s).contains("no known start"));
    }

    #[test]
    fn the_queue_size_reference_is_the_largest_batch_times_the_checks_that_may_run_at_once() {
        let log = [
            entered(0, 1),
            ev(10, Kind::Started { batch: "a".into(), prs: vec![1], cap: 4, parallel: 3, retest: false }),
            ended(50, "a", &[1], Outcome::Passed),
            landed(50, &[1]),
        ];
        let s = compute(&log, 0, 100);
        assert_eq!(s.max_queue_size.capacity, Some(12));
        assert!(render(&s).contains("times parallel checks 12"));
        let old: Kind = serde_json::from_str(r#"{"e":"started","batch":"a","prs":[1],"cap":4,"retest":false}"#).unwrap();
        assert_eq!(old, Kind::Started { batch: "a".into(), prs: vec![1], cap: 4, parallel: 1, retest: false });
    }

    #[test]
    fn the_95th_percentile_is_the_nearest_rank() {
        let d = dist((1..=20).map(|x| x as f64).collect());
        assert_eq!((d.n, d.avg, d.p95, d.max), (20, 10.5, 19.0, 20.0));
        assert_eq!(dist(vec![5.0]).p95, 5.0);
        assert_eq!((dur(42.0), dur(432.0), dur(3900.0)), ("42s".into(), "7m12s".into(), "1h05m".into()));
    }

    #[test]
    fn a_log_written_by_the_queue_is_read_back_into_the_same_numbers() {
        let log = vec![entered(1, 3), started(2, "x", &[3]), ended(9, "x", &[3], Outcome::Passed), landed(9, &[3])];
        let text: String = log.iter().map(|e| serde_json::to_string(e).unwrap() + "\n").collect();
        let back: Vec<Event> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(compute(&back, 0, D), compute(&log, 0, D));
        assert!(text.contains("\"e\":\"entered\""), "{text}");
        let json = serde_json::to_value(compute(&log, 0, D)).unwrap();
        assert_eq!(json["merged"], 1);
        assert_eq!(json["exits"]["merged"], 1);
    }
}
