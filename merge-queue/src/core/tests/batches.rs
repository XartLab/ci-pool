//! Tests of how big a batch is and when it starts: see `core/sizing.rs`, `core/shape.rs`, `core/batch.rs`.
use super::*;
use queue_settings::BatchSizing;

fn started(log: &[Did]) -> Vec<Vec<u64>> {
    log.iter().filter_map(|d| if let Did::Started(p) = d { Some(p.clone()) } else { None }).collect()
}

#[test]
fn the_backlog_is_spread_over_the_free_checks() {
    // Five checks, batches of one or two, seven pull requests: two, two, one, one, one.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4, 5, 6, 7]));
    hub.ci = Some(Verdict::Pending);
    let lim = Limits { batch_max: 2, plan: Plan { parallel: 5, sizing: BatchSizing::Backlog, ..Plan::TODAY }, ..LIM };
    let log: Vec<Did> = (0..5).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    assert_eq!(started(&log), vec![vec![1, 2], vec![3, 4], vec![5], vec![6], vec![7]]);
}

#[test]
fn a_light_queue_gets_small_batches_and_a_long_one_grows_to_the_limit() {
    let lim = Limits { batch_max: 4, plan: Plan { parallel: 2, sizing: BatchSizing::Backlog, batch_min: 1, ..Plan::TODAY }, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.ci = Some(Verdict::Pending);
    let log: Vec<Did> = (0..2).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    assert_eq!(started(&log), vec![vec![1], vec![2]], "two ready, two checks: one each");
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4, 5, 6, 7, 8, 9]));
    hub.ci = Some(Verdict::Pending);
    let log: Vec<Did> = (0..2).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    assert_eq!(started(&log), vec![vec![1, 2, 3, 4], vec![5, 6, 7, 8]], "nine ready: the limit");
}

#[test]
fn the_size_falls_after_a_failure_and_grows_again_after_passes() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4, 5, 6, 7, 8]));
    hub.bad.insert(2);
    let lim = Limits { plan: Plan { sizing: BatchSizing::Results, ..Plan::TODAY }, ..LIM };
    let log = run(&mut st, &mut hub, &lim);
    let sizes: Vec<usize> = started(&log).iter().map(Vec::len).collect();
    // [1..4] fails and is cut down to the culprit; the next batches are cut at most half as big
    // as the one that failed, and grow by one for each pass.
    assert_eq!(started(&log).first(), Some(&vec![1, 2, 3, 4]));
    assert!(started(&log).contains(&vec![5, 6]), "{sizes:?}");
    assert_eq!(st.recent.results.iter().map(|r| r.1).collect::<Vec<_>>(), vec![false, true, true]);
    assert_eq!(hub.base, vec![1, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn a_part_of_a_split_says_nothing_of_the_size_it_was_cut_from() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.bad.insert(2);
    run(&mut st, &mut hub, &LIM);
    assert_eq!(st.recent.results.len(), 1, "only the batch cut from the queue counts, not its halves");
}

#[test]
fn a_batch_that_is_not_full_waits_for_more_up_to_the_time_allowed() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.ci = Some(Verdict::Pending);
    let lim = Limits { plan: Plan { wait_secs: 30, ..Plan::TODAY }, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 100).unwrap(), Did::Filling(vec![1, 2], 4, 30));
    assert_eq!(step(&mut st, &mut hub, &lim, 110).unwrap(), Did::Filling(vec![1, 2], 4, 20));
    // A third one arriving does not start the wait again.
    hub.ready.push(3);
    assert_eq!(step(&mut st, &mut hub, &lim, 120).unwrap(), Did::Filling(vec![1, 2, 3], 4, 10));
    assert_eq!(step(&mut st, &mut hub, &lim, 130).unwrap(), Did::Started(vec![1, 2, 3]));
    assert_eq!(st.forming, None);
}

#[test]
fn a_full_batch_does_not_wait_and_an_empty_queue_forgets_the_wait() {
    let lim = Limits { plan: Plan { wait_secs: 30, ..Plan::TODAY }, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2, 3, 4]));
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert!(matches!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Filling(..)));
    assert_eq!(st.forming, Some(0));
    hub.ready.clear();
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Idle);
    assert_eq!(st.forming, None, "the wait counts from the first pull request of the next batch");
}

#[test]
fn without_a_wait_a_batch_starts_with_what_is_ready() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
}

#[test]
fn pull_requests_that_touch_the_same_scope_are_batched_together_and_a_higher_rank_goes_first() {
    let sh = |scope: &str| Shape { scopes: [scope.to_string()].into(), dirs: [scope.to_string()].into(), ..Shape::default() };
    let mut hub = Fake::new(&[1, 2, 3, 4]);
    hub.shapes = BTreeMap::from([(1, sh("api")), (2, sh("web")), (3, sh("api")), (4, sh("web"))]);
    hub.ci = Some(Verdict::Pending);
    let lim = Limits { batch_max: 2, plan: Plan { group: true, parallel: 2, ..Plan::TODAY }, ..LIM };
    let mut st = State::default();
    let log: Vec<Did> = (0..2).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    assert_eq!(started(&log), vec![vec![1, 3], vec![2, 4]]);
    // A higher rank starts the first batch, and the ones like it come along.
    super::order::labelled(&mut hub, &[(4, "urgent")]);
    let lim = Limits { rules: vec![super::order::rule("urgent", "urgent", 3000, false)], ..lim };
    let mut st = State::default();
    let log: Vec<Did> = (0..2).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    assert_eq!(started(&log), vec![vec![4, 2], vec![1, 3]]);
}

#[test]
fn a_pull_request_in_a_stack_goes_into_the_batch_of_the_rest_of_its_stack() {
    let mut hub = Fake::new(&[1, 2, 3, 4]);
    let stacked = |n| Shape { stack: Some(n), ..Shape::default() };
    hub.shapes = BTreeMap::from([(1, stacked(7)), (3, stacked(7)), (4, stacked(7))]);
    hub.ci = Some(Verdict::Pending);
    let lim = Limits { batch_max: 3, plan: Plan { group: true, ..Plan::TODAY }, ..LIM };
    let mut st = State::default();
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 3, 4]));
}

#[test]
fn a_pull_request_that_touches_what_a_batch_touches_is_not_taken_ahead_of_a_higher_priority() {
    use super::order::{labelled, rule};
    let sh = |scope: &str| Shape { scopes: [scope.to_string()].into(), dirs: [scope.to_string()].into(), ..Shape::default() };
    let mut hub = Fake::new(&[1, 2, 3, 4]);
    hub.shapes = BTreeMap::from([(1, sh("api")), (2, sh("web")), (3, sh("api")), (4, sh("web"))]);
    hub.ci = Some(Verdict::Pending);
    // #4 is of the same scope as #2, the urgent one that starts the batch, and the oldest; #1 is of medium priority.
    labelled(&mut hub, &[(2, "urgent"), (4, "later")]);
    let lim = Limits { batch_max: 2, rules: vec![rule("urgent", "urgent", 3000, false), rule("later", "later", 1000, false)], plan: Plan { group: true, ..Plan::TODAY }, ..LIM };
    let mut st = State::default();
    let log: Vec<Did> = (0..1).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    assert_eq!(started(&log), vec![vec![2, 1]], "the low one does not go in before the medium one because it is closer in scope");
}

#[test]
fn what_an_urgent_pull_request_stands_on_goes_first_while_the_urgent_one_waits_for_its_checks() {
    use super::order::{labelled, rule};
    let sh = |scope: &str| Shape { scopes: [scope.to_string()].into(), dirs: [scope.to_string()].into(), ..Shape::default() };
    let mut hub = Fake::new(&[1, 2, 3]);
    super::stack::chain(&mut hub, &[1, 2]);
    hub.shapes = BTreeMap::from([(1, sh("api")), (2, sh("api")), (3, sh("web"))]);
    hub.own_checks.insert(2, Verdict::Pending);
    hub.ci = Some(Verdict::Pending);
    // #2 is urgent and stands on #1; #3 is of medium priority and stands on nothing.
    labelled(&mut hub, &[(2, "urgent"), (3, "soon")]);
    let lim = Limits { batch_max: 1, rules: vec![rule("urgent", "urgent", 3000, false), rule("soon", "soon", 2500, false)], plan: Plan { group: true, ..Plan::TODAY }, ..LIM };
    let mut st = State::default();
    let log: Vec<Did> = (0..1).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    assert_eq!(started(&log), vec![vec![1]], "the parent of the urgent one is not passed by a lower priority");
}
