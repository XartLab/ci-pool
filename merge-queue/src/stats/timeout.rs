//! `[queue] timeout_auto`: the time a batch may take comes from how long this queue's own batches
//! took, so it follows CI as it gets faster or slower. Pure: the caller reads the queue's event log.
use crate::events::{Event, Kind, Outcome};
use std::collections::HashMap;

/// Fewer passing batches than this in the window: no limit, the history says too little.
pub const MIN_RUNS: usize = 10;
/// The most recent passing batches looked at.
pub const LAST_RUNS: usize = 50;
pub const WINDOW_SECS: u64 = 30 * 86400;
/// No limit is shorter than this.
pub const FLOOR_SECS: u64 = 60;

/// The limit for a batch of this queue at `now`: the 95th percentile of how long its last passing
/// batches took from their start to their green answer (reruns included, as the limit counts
/// them), plus half of it, and at least `FLOOR_SECS`. None: fewer than `MIN_RUNS` passed in the
/// last `WINDOW_SECS`, so there is no limit.
pub fn auto_limit(events: &[Event], now: u64) -> Option<u64> {
    let mut started: HashMap<&str, u64> = HashMap::new();
    let mut took: Vec<(u64, u64)> = Vec::new();
    for e in events {
        match &e.kind {
            Kind::Started { batch, .. } => {
                started.insert(batch.as_str(), e.t);
            }
            Kind::Ended { batch, outcome: Outcome::Passed, .. } => {
                if let Some(s) = started.remove(batch.as_str()) {
                    took.push((e.t, e.t.saturating_sub(s)));
                }
            }
            _ => {}
        }
    }
    took.retain(|(end, _)| end.saturating_add(WINDOW_SECS) >= now);
    took.sort_by_key(|(end, _)| *end);
    let mut secs: Vec<u64> = took.iter().rev().take(LAST_RUNS).map(|(_, s)| *s).collect();
    if secs.len() < MIN_RUNS {
        return None;
    }
    secs.sort_unstable();
    let p95 = secs[(secs.len() * 95).div_ceil(100).clamp(1, secs.len()) - 1];
    Some((p95 + p95 / 2).max(FLOOR_SECS))
}

/// The log is read again after this long.
pub const REREAD_SECS: u64 = 600;

/// What a queue with `timeout_auto` keeps between passes: its event log, when it read it last and
/// the limit that gave. The one part of this file that reads a file.
#[derive(Debug, Clone, PartialEq)]
pub struct Auto {
    pub file: String,
    read_at: Option<u64>,
    secs: Option<u64>,
}

impl Auto {
    pub fn new(file: String) -> Auto {
        Auto { file, read_at: None, secs: None }
    }

    /// The limit in force at `now` (0: none), read again from the log every `REREAD_SECS`, and
    /// the words to log when it is new or changed.
    pub fn limit(&mut self, now: u64) -> (u64, Option<String>) {
        if self.read_at.is_some_and(|at| now < at + REREAD_SECS) {
            return (self.secs.unwrap_or(0), None);
        }
        let new = auto_limit(&crate::events::read_file(&self.file).0, now);
        let changed = (self.read_at.is_none() || new != self.secs).then(|| match new {
            Some(s) => format!("a batch may take {} (timeout_auto: the 95th percentile of the last passing batches, plus half)", crate::stats::dur(s as f64)),
            None => format!("a batch has no time limit (timeout_auto: fewer than {MIN_RUNS} batches passed in the last 30 days)"),
        });
        (self.read_at, self.secs) = (Some(now), new);
        (new.unwrap_or(0), changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(id: usize, start: u64, secs: u64, outcome: Outcome) -> [Event; 2] {
        let ev = |t, kind| Event { t, queue: "o/r@main".into(), kind };
        [ev(start, Kind::Started { batch: format!("b{id}"), prs: vec![1], cap: 4, parallel: 1, retest: false }), ev(start + secs, Kind::Ended { batch: format!("b{id}"), prs: vec![1], outcome })]
    }

    #[test]
    fn the_limit_is_the_95th_percentile_of_passing_batches_plus_half() {
        // Twenty passing batches of 100..=290 s: the 95th percentile is 280 s.
        let mut evs: Vec<Event> = (0..20).flat_map(|i| batch(i, 1000 * i as u64, 100 + 10 * i as u64, Outcome::Passed)).collect();
        // Failed and timed-out batches say nothing of how long a green answer takes.
        evs.extend(batch(90, 30_000, 5, Outcome::Failed));
        evs.extend(batch(91, 31_000, 9_999, Outcome::TimedOut));
        assert_eq!(auto_limit(&evs, 40_000), Some(420));
    }

    #[test]
    fn a_batch_that_ended_exactly_one_window_ago_still_counts() {
        let now = WINDOW_SECS + 1_000;
        let end = now - WINDOW_SECS;
        let evs: Vec<Event> = (0..MIN_RUNS).flat_map(|i| batch(i, end - 5, 5, Outcome::Passed)).collect();
        assert_eq!(auto_limit(&evs, now), Some(FLOOR_SECS));
    }

    #[test]
    fn without_enough_history_there_is_no_limit_and_old_or_many_runs_drop_out() {
        let nine: Vec<Event> = (0..9).flat_map(|i| batch(i, 1000 * i as u64, 600, Outcome::Passed)).collect();
        assert_eq!(auto_limit(&nine, 10_000), None);
        assert_eq!(auto_limit(&[], 0), None);
        // Ten fast ones, but a month and more ago: gone from the window.
        let old: Vec<Event> = (0..10).flat_map(|i| batch(i, 1000 * i as u64, 10, Outcome::Passed)).collect();
        assert_eq!(auto_limit(&old, 20_000), Some(FLOOR_SECS));
        assert_eq!(auto_limit(&old, WINDOW_SECS + 20_000), None);
        // Only the last fifty count: sixty slow ones then fifty fast ones give the fast limit.
        let mut evs: Vec<Event> = (0..60).flat_map(|i| batch(i, 1000 * i as u64, 3000, Outcome::Passed)).collect();
        evs.extend((60..110).flat_map(|i| batch(i, 1000 * i as u64, 200, Outcome::Passed)));
        assert_eq!(auto_limit(&evs, 120_000), Some(300));
    }

    #[test]
    fn a_queue_reads_its_log_again_every_ten_minutes_and_says_when_the_limit_changed() {
        let dir = std::env::temp_dir().join(format!("merge-queue-auto-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("o_r@main.events.jsonl").to_string_lossy().to_string();
        let mut a = Auto::new(file.clone());
        let (secs, said) = a.limit(100_000);
        assert_eq!(secs, 0);
        assert!(said.unwrap().contains("no time limit"));
        let evs: Vec<Event> = (0..10).flat_map(|i| batch(i, 1000 * i as u64, 400, Outcome::Passed)).collect();
        crate::events::append(&file, &evs, 100_000).unwrap();
        // Not read again before ten minutes have passed; then the new limit is said once.
        assert_eq!(a.limit(100_000 + REREAD_SECS - 1), (0, None));
        let (secs, said) = a.limit(100_000 + REREAD_SECS);
        assert_eq!(secs, 600);
        assert!(said.unwrap().contains("10m00s"));
        assert_eq!(a.limit(100_000 + 2 * REREAD_SECS), (600, None));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
