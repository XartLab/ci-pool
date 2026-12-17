//! What a pass costs in calls to GitHub, for `max_parallel_checks` 1, 4 and 16 over a long queue.
//! Each call of the hub is one request (or one a cache answers with a 304, which costs no rate limit).
use super::*;
use queue_settings::Mode;

/// A queue of `n` ready pull requests, one to a batch, with CI not done on anything.
fn pending_queue(n: u64, parallel: usize) -> (State, Fake, Limits) {
    let ready: Vec<u64> = (1..=n).collect();
    let mut hub = Fake::new(&ready);
    hub.ci = Some(Verdict::Pending);
    let lim = Limits { batch_max: 1, plan: Plan { parallel, mode: Mode::Serial, ..Plan::TODAY }, ..LIM };
    (State::default(), hub, lim)
}

/// One pass as `tick` runs it: up to `parallel + 2` steps while the queue moves on, one while nothing does.
fn pass(st: &mut State, hub: &mut Fake, lim: &Limits, t: u64) -> (u32, u32) {
    let (mut steps, mut moved) = (0, true);
    for _ in 0..if lim.plan.parallel > 1 { lim.plan.parallel + 2 } else { 1 } {
        if !moved {
            break;
        }
        let before = st.clone();
        let d = step(st, hub, lim, t).unwrap();
        steps += 1;
        moved = *st != before && !matches!(d, Did::Waiting(_));
    }
    let (by, n) = hub.take_calls();
    if std::env::var("COST_DETAIL").is_ok() {
        eprintln!("DETAIL parallel={} steps={steps} calls={n}: {by:?}", lim.plan.parallel);
    }
    (steps, n)
}

#[test]
fn a_pass_costs_calls_that_grow_with_the_batches_in_test_and_not_with_the_queue() {
    let mut table = Vec::new();
    for parallel in [1usize, 4, 16] {
        let (mut st, mut hub, lim) = pending_queue(200, parallel);
        // Passes until every place is taken, then one that finds nothing to do.
        let mut first = 0;
        let mut t = 0;
        for i in 0..parallel + 4 {
            let (steps, calls) = pass(&mut st, &mut hub, &lim, t);
            t += 1;
            if i == 0 {
                first = calls;
            }
            assert!(steps as usize <= parallel + 2, "{steps} steps in one pass");
        }
        assert_eq!(st.in_flight(), parallel, "every place is taken");
        let (steps, steady) = pass(&mut st, &mut hub, &lim, t);
        table.push((parallel, first, steps, steady));
        // A pass that starts nothing asks about each batch under test and about the queue once.
        assert!(steady <= 8 + 4 * parallel as u32, "max_parallel_checks {parallel}: {steady} calls in a pass that starts nothing");
    }
    eprintln!("COST (max_parallel_checks, calls in the first pass, steps, calls in a steady pass): {table:?}");
}

#[test]
fn the_files_of_a_pull_request_are_asked_for_once_not_on_every_step() {
    // The shape of each candidate is read once while the queue is long: here the hub counts the
    // asks, and the pull requests in test are not asked about again.
    let (mut st, mut hub, mut lim) = pending_queue(70, 3);
    lim.plan.mode = Mode::Parallel;
    let sc = |s: &str| Shape { scopes: [s.to_string()].into(), ..Shape::default() };
    hub.shapes = (1..=70).map(|n| (n, sc(&format!("s{n}")))).collect();
    let mut asked = 0;
    for t in 0..8 {
        step(&mut st, &mut hub, &lim, t).unwrap();
        asked += hub.calls.get("shape").copied().unwrap_or(0);
        hub.calls.clear();
    }
    assert!(asked <= 8, "one ask for the candidates on each step that picks, not one for each pull request: {asked}");
}
