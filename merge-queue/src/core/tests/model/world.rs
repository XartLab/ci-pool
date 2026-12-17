//! The model's worlds: a random configuration of the queue (`config`) and the repository it runs against (`world`).

use super::*;
use queue_settings::{BatchSizing, Mode, Split};
use std::collections::{HashMap, HashSet};

pub(super) struct Cfg {
    pub(super) lim: Limits,
    pub(super) desc: String,
}

pub(super) fn config(r: &mut Rng, only_serial: bool) -> Cfg {
    let split = [Split::Bisect, Split::Multiway, Split::OneByOne][r.below(3) as usize];
    let mode = if only_serial || r.pct(45) { Mode::Serial } else if r.pct(50) { Mode::Parallel } else { Mode::Isolated };
    let mut parallel = 1 + r.below(4) as usize;
    if mode == Mode::Isolated && parallel < 2 {
        parallel = 2;
    }
    let batch_max = 1 + r.below(6) as usize;
    let sizing = match r.below(10) { 0..=6 => BatchSizing::Fixed, 7..=8 => BatchSizing::Backlog, _ => BatchSizing::Results };
    let plan = Plan { batch_min: 1 + r.below(batch_max as u64) as usize, sizing, wait_secs: if r.pct(80) { 0 } else { 1 + r.below(3) }, split, rounds_cap: if env("MQ_CAP") && r.pct(40) { Some(1 + r.below(3) as u32) } else { None }, parallel, follow_pool: false, pool_free: None, mode, skip_intermediate: r.pct(50), group: r.pct(20), caps: BTreeMap::new(), default_cap: 0, fail_first: r.pct(40), fail_skip: vec![], merge_commits: !(env("MQ_NOJOIN") && r.pct(40)) };
    let lim = Limits { batch_max, timeout_secs: 0, no_ci_secs: 0, skip_identical: r.pct(50), reuse_red: r.pct(50), retries: r.below(3) as u32, backoff: Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan };
    let desc = format!("{:?} mode={:?} par={} skip={} ff={} group={} sizing={:?}/{} wait={} bmax={} reuse_red={} skip_id={} retries={}", lim.plan.split, lim.plan.mode, lim.plan.parallel, lim.plan.skip_intermediate, lim.plan.fail_first, lim.plan.group, lim.plan.sizing, lim.plan.batch_min, lim.plan.wait_secs, lim.batch_max, lim.reuse_red, lim.skip_identical, lim.retries);
    Cfg { lim, desc }
}

pub(super) struct Outcome {
    pub(super) viol: Vec<String>,
    pub(super) trace: Vec<String>,
    pub(super) desc: String,
    pub(super) npr: usize,
    pub(super) nev: usize,
    pub(super) landed: usize,
    pub(super) ejected: usize,
    /// Ejected as the culprit of a split, on inference.
    pub(super) named: usize,
    pub(super) combined: u32,
}

/// The pull requests, what is bad about them and together, and the hub that knows it.
pub(super) fn world(r: &mut Rng, lim: &Limits, seed: u64, n: u64, with_shapes: bool, flaky: bool) -> M {
    let independent = lim.plan.independent();
    let mut m = M { rng: Rng::new(seed ^ 0xABCDEF), now: 0, prs: BTreeMap::new(), hist: HashMap::new(), pairs: BTreeMap::new(), commits: HashMap::new(), base: "B0".into(), nc: 0, tests: HashMap::new(), retries_used: HashMap::new(), budget: HashMap::new(), started_trees: HashSet::new(), green_head_trees: HashSet::new(), ejected: vec![], viol: vec![], fail_in: None, fail_after: false, with_shapes, retries_cfg: lim.retries, serial: !independent, combined: 0, writes: 0, flaky, slow: None, base_reads_fail: 0, compares_fail: 0, land_ref: None, lost_ff: 0, paused: None, frozen: None };
    m.commits.insert("B0".into(), (vec![], None));
    let bad_p = [0, 20, 35, 50][r.below(4) as usize];
    for k in 1..=n {
        let nsc = 1 + r.below(2);
        let scopes: Vec<String> = (0..nsc).map(|_| ["x", "y", "z"][r.below(3) as usize].to_string()).collect::<BTreeSet<_>>().into_iter().collect();
        let own_red = r.pct(5);
        let bad = r.pct(bad_p);
        m.hist.insert(item(k, 1), (bad, r.below(3) as u8));
        m.prs.insert(k, P { ver: 1, labeled: true, closed: false, conflict: r.pct(4), own_red, own_at: r.below(3), utd: if !bad && r.pct(25) { Some(vec![]) } else { None }, scopes, barrier: r.pct(8), mends: false });
    }
    // Combination badness.
    let npairs = if n >= 2 { if env("MQ_REDBASE") { 1 + r.below(2) } else { r.below(3) } } else { 0 };
    for _ in 0..npairs {
        let (a, b) = (1 + r.below(n), 1 + r.below(n));
        if a == b {
            continue;
        }
        if independent && with_shapes && !env("MQ_LIE") {
            let (pa, pb) = (&m.prs[&a], &m.prs[&b]);
            let shares = pa.barrier || pb.barrier || pa.scopes.iter().any(|s| pb.scopes.contains(s));
            if !shares {
                continue;
            }
        }
        m.pairs.insert((a.min(b), a.max(b)), r.below(3) as u8);
    }
    // A pull request that is good itself and mends a base the combinations made red, now and then.
    if !m.pairs.is_empty() && !env("MQ_NOMEND") && r.pct(if env("MQ_REDBASE") { 80 } else { 40 }) {
        let k = 1 + r.below(n);
        if !m.hist[&item(k, 1)].0 && !m.prs[&k].own_red {
            m.prs.get_mut(&k).unwrap().mends = true;
        }
    }
    m
}
