//! Tests of how a failed batch is cut: see `core/split.rs` (strategies, the cap on rounds) and
//! `core/failfirst.rs` (stopping a part early).
use super::*;
use queue_settings::{Mode, Split};

fn plan(split: Split, parallel: usize) -> Plan {
    Plan { split, parallel, ..Plan::TODAY }
}

fn started(log: &[Did]) -> Vec<Vec<u64>> {
    log.iter().filter_map(|d| if let Did::Started(p) = d { Some(p.clone()) } else { None }).collect()
}

#[test]
fn a_multiway_split_sets_the_last_aside_and_tests_the_parts_one_on_top_of_the_other() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4, 5, 6]));
    hub.bad.insert(4);
    let lim = Limits { batch_max: 6, plan: plan(Split::Multiway, 3), ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2, 3, 4, 5, 6]));
    // PR6 is set aside; PR1..5 are cut into three parts, tested at once, each on the one before.
    assert_eq!(cut_of(step(&mut st, &mut hub, &lim, 1).unwrap()), Some((vec![1, 2], vec![3, 4, 5, 6])));
    assert_eq!(st.aside(), vec![6]);
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Started(vec![3, 4]));
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Started(vec![5]));
    hub.ci = None;
    assert_eq!(hub.built_on[2], Fake::sha(&[1, 2]));
    assert_eq!(hub.built_on[3], Fake::sha(&[1, 2, 3, 4]));
    assert_eq!(crate::core::split::status_of(&st, 6).code(), "waiting_for_requeue");
    assert_eq!(crate::core::split::status_of(&st, 1).code(), "bisecting");
    assert_eq!(crate::core::split::status_of(&st, 5).code(), "waiting_for_previous_batches");
    // The first part lands. The second holds the culprit, the part on top of it is stopped.
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Merged(vec![1, 2]));
    assert!(matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::Split(..)));
    assert!(hub.called_off.contains(&Fake::sha(&[1, 2, 3, 4, 5])));
    let log = run(&mut st, &mut hub, &lim);
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![4]);
    assert_eq!(hub.base, vec![1, 2, 3, 5, 6], "{log:?}");
    assert!(st.aside().is_empty() && st.in_flight() == 0 && st.pending.is_empty());
}

#[test]
fn the_pull_request_set_aside_is_the_culprit_when_every_part_passes_and_is_never_tested_alone() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4, 5, 6]));
    hub.bad.insert(6);
    let lim = Limits { batch_max: 6, plan: plan(Split::Multiway, 3), ..LIM };
    let log = run(&mut st, &mut hub, &lim);
    assert_eq!(hub.base, vec![1, 2, 3, 4, 5]);
    assert_eq!(hub.ejected.len(), 1);
    assert_eq!(hub.ejected[0].0, 6);
    assert!(hub.ejected[0].1.contains("every part of its split passed without it"), "{:?}", hub.ejected);
    assert!(started(&log).iter().all(|b| b != &vec![6]), "{:?}", started(&log));
    assert!(st.aside().is_empty());
    // Where a part fails, the one set aside goes back to the queue instead (see above).
}

#[test]
fn a_part_tested_after_the_one_ahead_has_landed_goes_on_the_base() {
    // One check: the parts of a multiway split are tested one after the other.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.bad.insert(3);
    let lim = Limits { plan: plan(Split::OneByOne, 1), ..LIM };
    let log = run(&mut st, &mut hub, &lim);
    assert_eq!(hub.base, vec![1, 2, 4]);
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![3]);
    // [1..4] fails; [1], [2], [3] are tested alone in turn; PR4 was set aside and goes with the next batch.
    assert_eq!(started(&log), vec![vec![1, 2, 3, 4], vec![1], vec![2], vec![3], vec![4]]);
}

#[test]
fn one_by_one_tests_every_part_at_once_when_there_are_checks_for_them() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.bad.insert(2);
    let lim = Limits { plan: plan(Split::OneByOne, 4), ..LIM };
    step(&mut st, &mut hub, &lim, 0).unwrap();
    assert_eq!(cut_of(step(&mut st, &mut hub, &lim, 1).unwrap()), Some((vec![1], vec![2, 3, 4])));
    hub.ci = Some(Verdict::Pending);
    let log: Vec<Did> = (2..5).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    assert_eq!(started(&log), vec![vec![1], vec![2], vec![3]]);
    assert_eq!(hub.built_on[1], Fake::sha(&[]));
    assert_eq!(hub.built_on[2], Fake::sha(&[1]));
    assert_eq!(hub.built_on[3], Fake::sha(&[1, 2]));
}

#[test]
fn a_part_that_still_fails_when_the_rounds_are_used_up_leaves_with_the_reason() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.bad.insert(3);
    let lim = Limits { plan: Plan { rounds_cap: Some(1), ..Plan::TODAY }, ..LIM };
    let log = run(&mut st, &mut hub, &lim);
    // One round: [1,2] and [3,4]. [1,2] lands, [3,4] still fails and both leave.
    assert!(matches!(log.last(), Some(Did::EjectedAll(p, _)) if *p == vec![3, 4]), "{log:?}");
    assert_eq!(hub.base, vec![1, 2]);
    let why = &hub.ejected[0].1;
    assert!(why.contains("splitting") && why.contains("attempts") && why.contains("batch_max_failure_resolution_attempts"), "{why}");
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![3, 4]);
}

#[test]
fn with_no_rounds_allowed_a_failed_batch_is_not_split_and_all_of_it_leaves() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.bad.insert(2);
    let lim = Limits { plan: Plan { rounds_cap: Some(0), ..Plan::TODAY }, ..LIM };
    let log = run(&mut st, &mut hub, &lim);
    assert!(matches!(log.last(), Some(Did::EjectedAll(p, _)) if *p == vec![1, 2, 3]), "{log:?}");
    assert!(hub.base.is_empty() && hub.tested.len() == 1);
}

#[test]
fn with_a_cap_that_is_not_reached_the_culprit_is_found_as_before() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.bad.insert(3);
    let lim = Limits { plan: Plan { rounds_cap: Some(5), ..Plan::TODAY }, ..LIM };
    run(&mut st, &mut hub, &lim);
    assert_eq!(hub.base, vec![1, 2, 4]);
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![3]);
}

#[test]
fn with_one_check_the_last_round_tests_the_first_part_and_drops_the_rest_untested() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4, 5]));
    hub.bad.insert(4);
    let lim = Limits { batch_max: 5, plan: Plan { split: Split::Multiway, rounds_cap: Some(1), ..Plan::TODAY }, ..LIM };
    let log = run(&mut st, &mut hub, &lim);
    // [1,2] is the only part tested; PR3, PR4 and PR5 leave without a test.
    assert_eq!(started(&log), vec![vec![1, 2, 3, 4, 5], vec![1, 2]]);
    assert_eq!(hub.base, vec![1, 2]);
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![3, 4, 5]);
    assert!(hub.ejected.iter().all(|e| e.1.contains("bisection elimination")));
    assert_eq!(crate::surface::Reason::classify(&hub.ejected[0].1).code(), "dropped-by-bisection-elimination");
}

#[test]
fn a_part_whose_suspect_check_fails_again_is_stopped_before_its_runs_end() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.bad.insert(3);
    hub.check_names.insert(3, vec!["unit".into()]);
    let lim = Limits { reuse_red: false, plan: Plan { fail_first: true, ..Plan::TODAY }, ..LIM };
    step(&mut st, &mut hub, &lim, 0).unwrap();
    assert_eq!(cut_of(step(&mut st, &mut hub, &lim, 1).unwrap()), Some((vec![1, 2], vec![3, 4])));
    assert_eq!(st.pending[0].suspects, vec!["unit".to_string()]);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Merged(vec![1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Started(vec![3, 4]));
    // The part is still running, and the suspect has failed in it already.
    hub.ci_for.insert(Fake::sha(&[1, 2, 3, 4]), Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::StoppedEarly(vec![3, 4], vec!["unit".into()]));
    assert_eq!(hub.called_off, vec![Fake::sha(&[1, 2, 3, 4])]);
    // It counts as failed on the next step, and is cut further without waiting for anything.
    assert_eq!(cut_of(step(&mut st, &mut hub, &lim, 6).unwrap()), Some((vec![3], vec![4])));
}

#[test]
fn without_fail_first_a_running_part_is_waited_for() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.bad.insert(3);
    let lim = Limits { reuse_red: false, ..LIM };
    for t in 0..5 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    hub.ci_for.insert(Fake::sha(&[1, 2, 3, 4]), Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 9).unwrap(), Did::Waiting(vec![3, 4]));
}

#[test]
fn a_suspect_left_out_of_fail_first_is_not_used_to_judge_a_part() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.bad.insert(3);
    hub.check_names.insert(3, vec!["unit".into()]);
    let lim = Limits { plan: Plan { fail_first: true, fail_skip: vec!["unit".into()], ..Plan::TODAY }, ..LIM };
    step(&mut st, &mut hub, &lim, 0).unwrap();
    step(&mut st, &mut hub, &lim, 1).unwrap();
    assert!(st.pending[0].suspects.is_empty());
}

#[test]
fn the_events_of_a_stopped_part_give_the_two_fail_first_numbers() {
    use crate::events::{self, Kind, Track};
    let before = State { cur: Some(Build { tip: "t3".into(), prs: vec![3, 4], started: 100, ..Build::default() }), ..State::default() };
    let mut track = Track::default();
    let evs = events::derive(&mut track, "o/r@main", 160, 4, 1, &before, &Ok(Did::StoppedEarly(vec![3, 4], vec!["unit".into()])), &before, None, &[]);
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].kind, Kind::StoppedEarly { batch: "t3".into(), prs: vec![3, 4], checks: vec!["unit".into()], after_secs: 60 });
    // A batch that passed took 600 seconds; the part that was stopped ran for 60, so 540 were saved.
    let pass = [
        events::Event { t: 10, queue: "o/r@main".into(), kind: Kind::Started { batch: "a".into(), prs: vec![1], cap: 4, parallel: 1, retest: false } },
        events::Event { t: 610, queue: "o/r@main".into(), kind: Kind::Ended { batch: "a".into(), prs: vec![1], outcome: events::Outcome::Passed } },
    ];
    let all: Vec<events::Event> = pass.into_iter().chain(evs).collect();
    let s = crate::stats::compute(&all, 0, 1000);
    assert_eq!((s.fail_first.steps_stopped_early, s.fail_first.time_saved_secs), (1, 540.0));
    assert!(crate::stats::render(&s).contains("Fail First: 1 bisection step(s) stopped early"));
}

#[test]
fn the_event_that_starts_a_split_counts_the_pull_request_set_aside_as_a_sub_batch_of_its_own() {
    use crate::events::{self, Kind, Track};
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4, 5, 6]));
    hub.bad.insert(4);
    let lim = Limits { batch_max: 6, plan: plan(Split::Multiway, 3), ..LIM };
    let mut track = Track::default();
    let mut all = Vec::new();
    for t in 0..3 {
        let before = st.clone();
        let did = step(&mut st, &mut hub, &lim, t);
        all.extend(events::derive(&mut track, "o/r@main", t, 6, 1, &before, &did, &st, None, &[]));
    }
    let split = all.iter().find_map(|e| if let Kind::Split { sub_batches, .. } = &e.kind { Some(*sub_batches) } else { None });
    assert_eq!(split, Some(4), "three parts and PR6 set aside: one more than the parts");
}

#[test]
fn the_culprit_set_aside_leaves_as_a_ci_failure_in_the_events_when_the_last_part_lands() {
    use crate::events::{self, Kind, Reason, Track};
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.bad.insert(3);
    let lim = Limits { batch_max: 3, plan: plan(Split::Multiway, 2), ..LIM };
    let mut track = Track::default();
    track.live.extend([1, 2, 3]);
    let mut all = Vec::new();
    for t in 0..8 {
        let before = st.clone();
        let did = step(&mut st, &mut hub, &lim, t);
        all.extend(events::derive(&mut track, "o/r@main", t, 3, 1, &before, &did, &st, None, &[]));
    }
    assert!(all.iter().any(|e| matches!(&e.kind, Kind::Left { pr: 3, reason: Reason::CiFailed, .. })), "{all:?}");
}

/// A parallel queue of `checks` checks that cuts a failed batch of `size` pull requests of scope
/// `web` in the multiway way, with `others` pull requests of scope `api` waiting behind it.
fn failed_web_batch(size: u64, others: u64, checks: usize, caps: &[(&str, u32)]) -> (State, Fake, Limits, Vec<Vec<u64>>) {
    failed_batch(size, others, checks, caps, false)
}

fn failed_batch(size: u64, others: u64, checks: usize, caps: &[(&str, u32)], barrier: bool) -> (State, Fake, Limits, Vec<Vec<u64>>) {
    let all: Vec<u64> = (1..=size + others).collect();
    let (mut st, mut hub) = (State::default(), Fake::new(&all));
    hub.shapes = all.iter().map(|n| (*n, Shape { scopes: [if *n <= size { "web" } else { "api" }.to_string()].into(), barrier: barrier && *n <= size, ..Shape::default() })).collect();
    hub.bad.insert(size / 2);
    let caps = caps.iter().map(|(k, n)| (k.to_string(), *n)).collect();
    let lim = Limits { batch_max: size as usize, plan: Plan { split: Split::Multiway, parallel: checks, mode: Mode::Parallel, caps, ..Plan::TODAY }, ..LIM };
    let first = step(&mut st, &mut hub, &lim, 0).unwrap();
    assert_eq!(first, Did::Started((1..=size).collect()));
    assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Split(..)));
    hub.ci = Some(Verdict::Pending);
    let log: Vec<Did> = (2..3).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    let mut parts = started(&log);
    parts.extend(st.pending.iter().map(|p| p.prs.clone()));
    (st, hub, lim, parts)
}

#[test]
fn a_split_in_a_parallel_queue_takes_the_share_of_the_checks_of_the_pull_requests_it_holds_up() {
    // 6 checks, a failed batch of 13 and 26 waiting in another scope: a third of 6, two checks.
    let (st, _, _, parts) = failed_web_batch(13, 26, 6, &[("api", 1)]);
    assert_eq!(parts, vec![vec![1, 2, 3, 4, 5, 6], vec![7, 8, 9, 10, 11, 12]], "PR13 is set aside");
    assert_eq!(st.aside(), vec![13]);
    // With nothing waiting, it takes only the checks that save a round: three parts, not six.
    let (_, _, _, parts) = failed_web_batch(13, 0, 6, &[]);
    assert_eq!(parts, vec![vec![1, 2, 3, 4], vec![5, 6, 7, 8], vec![9, 10, 11, 12]]);
}

#[test]
fn a_scope_that_holds_two_batches_limits_the_checks_of_its_split_to_two() {
    // The doc's batch of 6 with 3 checks and 12 waiting elsewhere: 2 checks, PR1..3 and PR4..5.
    let (_, _, _, parts) = failed_web_batch(6, 12, 3, &[("api", 1)]);
    assert_eq!(parts, vec![vec![1, 2, 3], vec![4, 5]]);
    // 6 checks and no one waiting would cut it five ways; a scope capacity of 2 allows two.
    let (_, _, _, wide) = failed_web_batch(6, 0, 6, &[]);
    assert_eq!(wide.len(), 5);
    let (_, _, _, capped) = failed_web_batch(6, 0, 6, &[("web", 2)]);
    assert_eq!(capped, vec![vec![1, 2, 3], vec![4, 5]]);
}

#[test]
fn the_split_of_a_barrier_takes_every_check() {
    // The same 13 with 26 waiting: a barrier holds up everything, so it takes all 6 checks.
    let (_, _, _, parts) = failed_batch(13, 26, 6, &[], true);
    assert_eq!(parts.len(), 6);
}

#[test]
fn other_scopes_go_on_while_a_split_runs_and_what_it_set_aside_is_not_taken_into_them() {
    let (mut st, mut hub, lim, parts) = failed_web_batch(6, 12, 3, &[]);
    assert_eq!(parts, vec![vec![1, 2, 3], vec![4, 5]]);
    let log: Vec<Did> = (3..6).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    let all = started(&log);
    assert!(all.contains(&vec![4, 5]) && all.contains(&vec![7, 8, 9, 10, 11, 12]), "{log:?}");
    assert!(all.iter().all(|b| !b.contains(&6)), "PR6 waits for the requeue: {all:?}");
}
