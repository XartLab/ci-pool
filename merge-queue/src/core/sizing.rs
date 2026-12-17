//! How big the next batch is: from what waits, the checks that are free and how the last batches
//! ended. Numbers in, a number out; nothing here knows GitHub. Also what a size costs when a batch
//! fails (`largest_clean_batch`) and the figures `advise` suggests from measured ones.
use super::Plan;
use queue_settings::BatchSizing;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// How many results of batches cut from the queue are kept.
const KEEP: usize = 32;

/// How the last batches that were cut from the queue ended: (their size, whether they passed),
/// oldest first. A part of a split is not a result: it says nothing of the size it was cut from.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recent {
    pub results: VecDeque<(usize, bool)>,
}

impl Recent {
    pub fn note(&mut self, size: usize, passed: bool) {
        self.results.push_back((size, passed));
        while self.results.len() > KEEP {
            self.results.pop_front();
        }
    }

    /// The largest batch the results allow, between `min` and `max`: it starts at `max`, is
    /// halved by every failure and grows by one with every pass.
    pub fn ceiling(&self, min: usize, max: usize) -> usize {
        let (min, max) = (min.clamp(1, max.max(1)), max.max(1));
        self.results.iter().fold(max, |c, (_, passed)| if *passed { (c + 1).min(max) } else { (c / 2).max(min) })
    }

    /// How many of the kept results failed.
    pub fn failures(&self) -> usize {
        self.results.iter().filter(|(_, ok)| !ok).count()
    }
}

/// The queue spread over the checks that are free: the size that leaves none of them idle while
/// the queue is long, and keeps a light queue in small batches.
pub fn spread(queued: usize, free_checks: usize) -> usize {
    queued.div_ceil(free_checks.max(1))
}

/// How many pull requests the next batch should hold. `max` is `batch_max`, `queued` the ready
/// ones that could be in it, `free` the checks that can still start.
pub fn size(plan: &Plan, max: usize, recent: &Recent, queued: usize, free: usize) -> usize {
    let max = max.max(1);
    let min = plan.batch_min.clamp(1, max);
    match plan.sizing {
        BatchSizing::Fixed => max,
        BatchSizing::Backlog => spread(queued, free).clamp(min, max),
        BatchSizing::Results => spread(queued, free).clamp(min, recent.ceiling(min, max)),
    }
}

/// The most pull requests a failed batch may hold and still be cleared in `rounds` rounds of a
/// split that gets `checks` checks: one round tells `checks + 1` places apart, and each further
/// round multiplies that by `checks` and adds one.
pub fn largest_clean_batch(checks: usize, rounds: u32) -> usize {
    let n = checks.max(1);
    (0..rounds).fold(1usize, |size, _| size.saturating_mul(n).saturating_add(1))
}

/// The most rounds a split of `size` pull requests takes with `checks` checks. A batch of one needs none.
pub fn rounds_to_find(size: usize, checks: usize) -> u32 {
    let mut r = 0;
    while size > largest_clean_batch(checks, r) && r < 64 {
        r += 1;
    }
    r
}

/// The fewest checks (two at least) that clear a split of `size` pull requests in as few rounds as
/// `max` checks would: a wider cut does not find the culprit sooner.
pub fn checks_that_pay(size: usize, max: usize) -> usize {
    let max = max.max(2);
    let rounds = rounds_to_find(size, max);
    (2..=max).find(|k| rounds_to_find(size, *k) == rounds).unwrap_or(max)
}

/// How many of the `all` checks a split of a batch of `held` pull requests takes when `waiting`
/// other pull requests wait behind other work: its share of the checks by the pull requests it
/// holds up, at least two, and no more than pay off. With one check, that one.
pub fn split_checks(all: usize, held: usize, waiting: usize) -> usize {
    let all = all.max(1);
    if all < 2 {
        return 1;
    }
    let share = ((all * held) as f64 / (held + waiting).max(1) as f64).round() as usize;
    share.clamp(2, all).min(checks_that_pay(held, all))
}

/// What a person who plans a queue asks: CI minutes per run, how often CI passes, merges wanted
/// per hour, and how much CI to spend (100: one run per pull request, as a queue without batches
/// does; below favours batching, above favours more checks at once).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Inputs {
    pub ci_minutes: f64,
    pub pass_rate: f64,
    pub merges_per_hour: f64,
    pub usage_pct: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Advice {
    pub batch_size: usize,
    pub parallel_checks: usize,
    /// CI runs one pull request costs with that batch size, failures and splits included.
    pub runs_per_pr: f64,
    /// The largest batch that splits as cleanly as the one suggested, with those checks.
    pub clean_batch: usize,
}

/// Expected CI runs per pull request that enters the queue, in batches of `b` when each passes
/// with probability `p`: the batch's own run, plus, for each pull request expected to be bad, the
/// rounds of a bisection that finds it. A batch of one costs one run.
pub fn runs_per_pr(b: usize, p: f64) -> f64 {
    let bad = b as f64 * (1.0 - p);
    (1.0 + bad * (b as f64).log2().ceil().max(0.0)) / b as f64
}

pub fn advise(i: &Inputs) -> Advice {
    let p = i.pass_rate.clamp(0.01, 1.0);
    let budget = (i.usage_pct / 100.0).max(0.01);
    // The smallest batch that fits the CI budget; when none does, the one that costs least.
    let fits = (1..=128usize).find(|b| runs_per_pr(*b, p) <= budget);
    let batch = fits.unwrap_or_else(|| (1..=128usize).min_by(|a, b| runs_per_pr(*a, p).total_cmp(&runs_per_pr(*b, p))).unwrap_or(1));
    let per_merge = runs_per_pr(batch, p);
    let runs_per_hour = i.merges_per_hour.max(0.0) * per_merge;
    let parallel = ((runs_per_hour * i.ci_minutes.max(0.0) / 60.0).ceil() as usize).clamp(1, 128);
    Advice { batch_size: batch, parallel_checks: parallel, runs_per_pr: per_merge, clean_batch: largest_clean_batch(parallel.max(2), rounds_to_find(batch, parallel.max(2)).max(1)) }
}

/// The advice in words: what it was worked out from, and the settings that carry it out.
pub fn describe(i: &Inputs, a: &Advice) -> String {
    let mut out = format!(
        "With {:.0} minutes of CI per run, {:.0}% of runs passing, {:.1} merges an hour and {:.0}% of one CI run per pull request to spend:\n  batch_max = {}, max_parallel_checks = {}  (about {:.2} CI runs per pull request)",
        i.ci_minutes, i.pass_rate * 100.0, i.merges_per_hour, i.usage_pct, a.batch_size, a.parallel_checks, a.runs_per_pr
    );
    if a.batch_size > 1 {
        let checks = a.parallel_checks.max(2);
        out.push_str(&format!("\n  a failed batch of {} is cut with {checks} checks (split = \"multiway\") and its culprit found in {} round(s); a batch of up to {} would take no more rounds", a.batch_size, rounds_to_find(a.batch_size, checks), a.clean_batch));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(sizing: BatchSizing, min: usize) -> Plan {
        Plan { sizing, batch_min: min, ..Plan::TODAY }
    }

    #[test]
    fn a_split_takes_its_share_of_the_checks_by_the_pull_requests_it_holds_up_and_no_more_than_pay_off() {
        // 6 checks, a failed batch of 13: with 26 waiting elsewhere it holds a third (2 checks), with
        // 13 waiting a half (3), with none it takes only as many as save a round (3).
        assert_eq!((split_checks(6, 13, 26), split_checks(6, 13, 13), split_checks(6, 13, 0)), (2, 3, 3));
        // 3 checks, a failed batch of 6 and 12 waiting: a third of 3 is 1, raised to 2.
        assert_eq!(split_checks(3, 6, 12), 2);
        assert_eq!((split_checks(1, 6, 0), split_checks(2, 6, 100)), (1, 2));
        assert_eq!((checks_that_pay(13, 6), checks_that_pay(6, 3), checks_that_pay(2, 5)), (3, 2, 2));
    }

    #[test]
    fn the_advice_is_said_with_the_settings_that_carry_it_out() {
        let i = Inputs { ci_minutes: 20.0, pass_rate: 0.7, merges_per_hour: 30.0, usage_pct: 50.0 };
        let text = describe(&i, &advise(&i));
        assert!(text.contains("batch_max = 2, max_parallel_checks = 8") && text.contains("split = \"multiway\""), "{text}");
        let one = Inputs { ci_minutes: 10.0, pass_rate: 0.8, merges_per_hour: 4.0, usage_pct: 100.0 };
        assert!(!describe(&one, &advise(&one)).contains("a failed batch"), "a batch of one has nothing to cut");
    }

    #[test]
    fn a_fixed_size_is_the_maximum_whatever_waits() {
        let r = Recent::default();
        assert_eq!(size(&Plan::TODAY, 4, &r, 1, 1), 4);
        assert_eq!(size(&Plan::TODAY, 4, &r, 40, 3), 4);
    }

    #[test]
    fn the_queue_is_spread_over_the_free_checks_and_a_light_queue_stays_at_the_minimum() {
        // Five free checks, sizes 1 to 2 (the figure of the batches page): 3 queued stay single,
        // 7 give two batches of two, 10 give five of two, 12 still give two.
        let (p, r) = (plan(BatchSizing::Backlog, 1), Recent::default());
        let sizes = |mut queued: usize| {
            let mut out = Vec::new();
            for free in (1..=5).rev() {
                if queued == 0 {
                    break;
                }
                let s = size(&p, 2, &r, queued, free).min(queued);
                out.push(s);
                queued -= s;
            }
            out
        };
        assert_eq!(sizes(3), vec![1, 1, 1]);
        assert_eq!(sizes(7), vec![2, 2, 1, 1, 1]);
        assert_eq!(sizes(12), vec![2, 2, 2, 2, 2]);
        // With one check the whole queue goes in one batch, as far as the maximum allows.
        assert_eq!(size(&p, 4, &r, 9, 1), 4);
        assert_eq!(size(&plan(BatchSizing::Backlog, 2), 4, &r, 1, 3), 2);
    }

    #[test]
    fn the_ceiling_falls_after_failures_and_grows_after_passes_within_the_limits() {
        let mut r = Recent::default();
        assert_eq!(r.ceiling(1, 8), 8);
        r.note(8, false);
        assert_eq!(r.ceiling(1, 8), 4);
        r.note(4, false);
        assert_eq!(r.ceiling(1, 8), 2);
        r.note(2, true);
        r.note(2, true);
        assert_eq!(r.ceiling(1, 8), 4);
        for _ in 0..10 {
            r.note(4, true);
        }
        assert_eq!(r.ceiling(1, 8), 8);
        for _ in 0..6 {
            r.note(8, false);
        }
        assert_eq!(r.ceiling(2, 8), 2);
        assert_eq!(r.ceiling(1, 8), 1);
        // The size a pass was cut at does not matter, only that it passed or failed.
        assert!(r.failures() >= 6);
    }

    #[test]
    fn results_size_follows_the_ceiling_but_never_leaves_the_range() {
        let p = plan(BatchSizing::Results, 2);
        let mut r = Recent::default();
        assert_eq!(size(&p, 6, &r, 20, 1), 6);
        r.note(6, false);
        assert_eq!(size(&p, 6, &r, 20, 1), 3);
        r.note(3, false);
        r.note(2, false);
        assert_eq!(size(&p, 6, &r, 20, 1), 2);
        assert_eq!(size(&p, 6, &r, 1, 1), 2);
        for _ in 0..40 {
            r.note(2, true);
        }
        assert_eq!(size(&p, 6, &r, 20, 1), 6);
        // Only the last results are kept.
        assert_eq!(r.results.len(), KEEP);
    }

    #[test]
    fn a_split_clears_the_batch_sizes_of_the_failures_page() {
        // The table of "When a Batch Fails": checks -> largest batch in 1, 2 and 3 rounds.
        let table = [(2, [3, 7, 15]), (3, [4, 13, 40]), (4, [5, 21, 85]), (5, [6, 31, 156])];
        for (checks, row) in table {
            assert_eq!([1, 2, 3].map(|r| largest_clean_batch(checks, r)), row, "{checks} checks");
        }
        assert_eq!(largest_clean_batch(3, 0), 1);
        assert_eq!((rounds_to_find(1, 3), rounds_to_find(4, 3), rounds_to_find(5, 3), rounds_to_find(13, 3), rounds_to_find(14, 3)), (0, 1, 2, 2, 3));
        // The batch of six PR4 broke, with three checks: two rounds.
        assert_eq!(rounds_to_find(6, 3), 2);
    }

    #[test]
    fn the_advice_batches_to_save_ci_and_adds_checks_for_speed() {
        let base = Inputs { ci_minutes: 20.0, pass_rate: 0.95, merges_per_hour: 12.0, usage_pct: 100.0 };
        let a = advise(&base);
        assert_eq!(a.batch_size, 1);
        assert_eq!(a.parallel_checks, 4);
        // Half the CI: batches, and fewer checks are needed.
        let b = advise(&Inputs { usage_pct: 50.0, ..base });
        assert!(b.batch_size >= 3 && b.runs_per_pr <= 0.5, "{b:?}");
        assert!(b.parallel_checks < a.parallel_checks);
        // When no batch is cheap enough, the cheapest one is suggested, not nothing.
        let c = advise(&Inputs { usage_pct: 1.0, pass_rate: 0.5, ..base });
        assert!(c.batch_size >= 1 && c.runs_per_pr > 0.01);
        // A failing queue is not batched: one in two passing makes every batch a split.
        assert!(runs_per_pr(8, 0.5) > runs_per_pr(1, 0.5));
    }
}
