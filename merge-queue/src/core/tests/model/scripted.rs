//! The scripted stories of the model: one hand-made course of events each, run through the same hub that the
//! random sweep uses, for what a sweep may take long to find (a race between a read of the base and its landing,
//! a landing whose answer is lost, a fix pushed to a member of a waiting part).
use super::*;

fn scripted(mode: Mode, pairs: &[(u64, u64)], scopes: &[(&[&str], bool)], slow: u64, split: Split, retries: u32) -> (Vec<String>, Vec<String>) {
    let lim = Limits { batch_max: 1, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries, backoff: Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: Plan { split, parallel: 3, mode, ..Plan::TODAY } };
    let mut m = M { rng: Rng::new(1), now: 0, prs: BTreeMap::new(), hist: HashMap::new(), pairs: BTreeMap::new(), commits: HashMap::new(), base: "B0".into(), nc: 0, tests: HashMap::new(), retries_used: HashMap::new(), budget: HashMap::new(), started_trees: HashSet::new(), green_head_trees: HashSet::new(), ejected: vec![], viol: vec![], fail_in: None, fail_after: false, with_shapes: true, retries_cfg: retries, serial: false, combined: 0, writes: 0, flaky: false, slow: Some(slow), base_reads_fail: 0, compares_fail: 0, land_ref: None, lost_ff: 0, paused: None, frozen: None };
    m.commits.insert("B0".into(), (vec![], None));
    for (i, (sc, bar)) in scopes.iter().enumerate() {
        let k = i as u64 + 1;
        m.hist.insert(item(k, 1), (false, 0));
        m.prs.insert(k, P { ver: 1, labeled: true, closed: false, conflict: false, own_red: false, own_at: 0, utd: None, scopes: sc.iter().map(|s| s.to_string()).collect(), barrier: *bar, mends: false });
    }
    for (a, b) in pairs { m.pairs.insert((*a, *b), 0); }
    let mut st = State::default();
    let mut log = vec![];
    for t in 0..80 {
        m.now = t;
        let d = step(&mut st, &mut m, &lim, t);
        log.push(format!("t{t}: {d:?} base={:?}", m.base_content()));
    }
    let mut viol = m.viol;
    viol.extend(told_violations());
    (viol, log)
}

#[test]
fn scripted_stale_lane() {
    // R=1 scope y (slow CI), L=2 scope x lands meanwhile, N=3 touches x and y, bad together with L.
    let (viol, log) = scripted(Mode::Parallel, &[(2, 3)], &[(&["y"], false), (&["x"], false), (&["x", "y"], false)], 1, Split::Bisect, 0);
    for l in log.iter().take(40) { println!("{l}"); }
    println!("VIOL {viol:?}");
    assert!(viol.is_empty());
}

fn mk(n: u64, bad: &[u64], split: Split, retries: u32) -> (M, Limits) {
    let lim = Limits { batch_max: 4, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries, backoff: Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: Plan { split, parallel: 1, mode: Mode::Serial, ..Plan::TODAY } };
    let mut m = M { rng: Rng::new(1), now: 0, prs: BTreeMap::new(), hist: HashMap::new(), pairs: BTreeMap::new(), commits: HashMap::new(), base: "B0".into(), nc: 0, tests: HashMap::new(), retries_used: HashMap::new(), budget: HashMap::new(), started_trees: HashSet::new(), green_head_trees: HashSet::new(), ejected: vec![], viol: vec![], fail_in: None, fail_after: false, with_shapes: false, retries_cfg: retries, serial: true, combined: 0, writes: 0, flaky: false, slow: None, base_reads_fail: 0, compares_fail: 0, land_ref: None, lost_ff: 0, paused: None, frozen: None };
    m.commits.insert("B0".into(), (vec![], None));
    for k in 1..=n {
        m.hist.insert(item(k, 1), (bad.contains(&k), 0));
        m.prs.insert(k, P { ver: 1, labeled: true, closed: false, conflict: false, own_red: false, own_at: 0, utd: None, scopes: vec![], barrier: false, mends: false });
    }
    (m, lim)
}

fn push_fix(m: &mut M, n: u64) {
    let p = m.prs.get_mut(&n).unwrap();
    p.ver += 1;
    let v = p.ver;
    m.hist.insert(item(n, v), (false, 0));
}

fn drive(m: &mut M, st: &mut State, lim: &Limits, until: u64, t0: u64, log: &mut Vec<String>) {
    for t in t0..until {
        m.now = t;
        let d = step(st, m, lim, t);
        log.push(format!("t{t}: {d:?} pend={:?} aside={:?} base={:?}", st.pending.iter().map(|p| (&p.prs, &p.from)).collect::<Vec<_>>(), st.aside(), m.base_content()));
    }
}

/// PR1 is bad, PR2 is good. [1,2] fails; the split tests [1] alone and sets 2 aside. PR1's author pushes a fix while
/// the part waits for its turn (here: one step; with one check and several parts it is minutes).
#[test]
fn scripted_fix_pushed_to_member_of_waiting_part_ejects_the_innocent_aside() {
    for split in [Split::Multiway, Split::OneByOne] {
        let (mut m, lim) = mk(2, &[1], split, 0);
        let (mut st, mut log) = (State::default(), vec![]);
        drive(&mut m, &mut st, &lim, 1, 0, &mut log); // start [1,2]
        // CI answers red (latency): run until split
        let mut t = 1;
        loop {
            drive(&mut m, &mut st, &lim, t + 1, t, &mut log);
            t += 1;
            if !st.pending.is_empty() { break; }
            assert!(t < 60);
        }
        push_fix(&mut m, 1); // fix lands in the one step between Split and the part's start
        drive(&mut m, &mut st, &lim, t + 40, t, &mut log);
        for l in &log { println!("{split:?} {l}"); }
        println!("{split:?} ejected: {:?} base {:?}", m.ejected, m.base_content());
        assert!(m.ejected.iter().all(|e| e.3), "{split:?} innocent PR2 ejected: {:?}", m.ejected);
    }
}

/// Same, with the new commit arriving to the PR set aside, while the split's first part is still pending.
#[test]
fn scripted_new_commit_on_aside_pr_is_ignored_when_the_split_was_cut_from_the_queue() {
    let (mut m, lim) = mk(3, &[3], Split::Multiway, 0);
    let (mut st, mut log) = (State::default(), vec![]);
    let mut t = 0;
    loop {
        drive(&mut m, &mut st, &lim, t + 1, t, &mut log);
        t += 1;
        if !st.pending.is_empty() { break; }
        assert!(t < 60);
    }
    println!("aside={:?} splits={:?}", st.aside(), st.splits);
    push_fix(&mut m, 3); // the aside one (last) gets a new commit
    drive(&mut m, &mut st, &lim, t + 60, t, &mut log);
    println!("ejected: {:?} base {:?}", m.ejected, m.base_content());
    assert!(m.ejected.iter().all(|e| e.3) , "innocent new commit of PR3 ejected as the culprit of its old one: {:?}", m.ejected);
}

/// What a restart and an outside push cost a serial queue with a long line of pull requests waiting: a
/// restart reads the state back and goes on (one step a pass), an outside push builds what was in test
/// again once and goes on.
#[test]
fn a_restart_costs_nothing_and_an_outside_push_one_round_of_builds_in_a_serial_queue() {
    use super::Fake;
    for parallel in [4usize, 16] {
        let ready: Vec<u64> = (1..=2000).collect();
        let mut hub = Fake::new(&ready);
        hub.ci = Some(Verdict::Pending);
        let lim = Limits { batch_max: 1, plan: Plan { parallel, mode: Mode::Serial, ..Plan::TODAY }, ..super::LIM };
        let mut st = State::default();
        let mut t = 0;
        let run_passes = |st: &mut State, hub: &mut Fake, n: usize, t: &mut u64| -> Vec<(u32, u32)> {
            let mut out = vec![];
            for _ in 0..n {
                let mut steps = 0;
                for _ in 0..(parallel + 2) {
                    let before = st.clone();
                    let d = step(st, hub, &lim, *t).unwrap();
                    steps += 1;
                    if *st == before || matches!(d, Did::Waiting(_)) {
                        break;
                    }
                }
                *t += 1;
                out.push((steps, hub.take_calls().1));
            }
            out
        };
        let fill = run_passes(&mut st, &mut hub, parallel + 2, &mut t);
        assert_eq!(fill[0].0 as usize, parallel + 1, "the first pass starts every batch that may start");
        hub.base.push(900_000); // outside push
        let after_push = run_passes(&mut st, &mut hub, parallel + 3, &mut t);
        assert_eq!(after_push[0].0 as usize, parallel + 2, "one pass builds what was in test again: {after_push:?}");
        assert!(after_push[2..].iter().all(|p| p.0 == 1), "and then it is quiet: {after_push:?}");
        // restart: same state reloaded
        let s = serde_json::to_string(&st).unwrap();
        st = serde_json::from_str(&s).unwrap();
        let after_restart = run_passes(&mut st, &mut hub, 2, &mut t);
        assert!(after_restart.iter().all(|p| p.0 == 1), "a restart rebuilds nothing: {after_restart:?}");
    }
}

/// Isolated mode, both PRs touch scope x and are bad together. Batch [1] lands, but the answer of the
/// fast-forward is lost (the write happened). The next pass finds PR1 merged and drops it from the state;
/// nothing builds [2] again on the new base.
#[test]
fn scripted_lost_answer_of_a_landing_leaves_the_stale_batch_to_land_untested() {
    for mode in [Mode::Isolated, Mode::Parallel] {
        let lim = Limits { batch_max: 1, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: Plan { parallel: 3, mode, ..Plan::TODAY } };
        let (mut m, _) = mk(2, &[], Split::Bisect, 0);
        m.with_shapes = true;
        m.serial = false;
        for k in 1..=2 { m.prs.get_mut(&k).unwrap().scopes = vec!["x".into()]; }
        m.pairs.insert((1, 2), 0);
        let (mut st, mut log) = (State::default(), vec![]);
        let mut armed = false;
        for t in 0..120 {
            m.now = t;
            // arm the failure when [1] is green and about to land: the fast_forward is the write that fails after applying
            if !armed && t > 1 && m.tests.values().filter(|v| matches!(v.last().map(|a| (&a.kind, a.done_at <= t)), Some((Kind::Green, true)))).count() > 0 {
                m.fail_in = Some((0, true));
                armed = true;
            }
            let d = step(&mut st, &mut m, &lim, t);
            log.push(format!("t{t}: {d:?} base={:?} cur={:?}", m.base_content(), st.cur.as_ref().map(|b| &b.prs)));
        }
        for l in log.iter().take(30) { println!("{mode:?} {l}"); }
        println!("{mode:?} VIOL {:?}", m.viol);
        assert!(m.viol.is_empty(), "{mode:?}");
    }
}

#[test]
fn scripted_outside_push_between_the_base_read_and_the_landing() {
    // PR1 touches y and is slow; PR2 touches x and lands first; an outside push that is bad together with PR1
    // reaches the base after the queue read it and before PR1's landing took effect.
    for mode in [Mode::Parallel, Mode::Isolated] {
        RACE.with(|r| r.set(true));
        let (viol, log) = scripted(mode, &[], &[(&["y"], false), (&["x"], false)], 1, Split::Bisect, 0);
        RACE.with(|r| r.set(false));
        let shown: Vec<&String> = log.iter().filter(|l| !l.contains("Idle") && !l.contains("Waiting")).collect();
        assert!(viol.is_empty(), "{mode:?}: {viol:?}\n{shown:#?}");
    }
}
