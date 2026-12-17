//! Tests of batches tested at the same time: see `core/speculate.rs` and `core/fill.rs`.
use super::*;
use queue_settings::Mode;

/// `n` batches at once, one pull request each.
fn par(n: usize) -> Limits {
    Limits { batch_max: 1, plan: Plan { parallel: n, ..Plan::TODAY }, ..LIM }
}

fn scoped(mode: Mode, n: usize) -> Limits {
    Limits { batch_max: 1, plan: Plan { parallel: n, mode, ..Plan::TODAY }, ..LIM }
}

/// Start `n` batches while CI has not answered on any, then let it answer by content again.
fn start_all(st: &mut State, hub: &mut Fake, lim: &Limits, n: u64) -> Vec<Did> {
    let was = hub.ci.replace(Verdict::Pending);
    let log: Vec<Did> = (0..n).map(|t| step(st, hub, lim, t).unwrap()).collect();
    assert!(log.iter().all(|d| matches!(d, Did::Started(_))), "{log:?}");
    hub.ci = was;
    log
}

fn shape(scopes: &[&str]) -> Shape {
    Shape { scopes: scopes.iter().map(|s| s.to_string()).collect(), ..Shape::default() }
}

#[test]
fn with_one_check_nothing_changes_and_a_second_batch_never_starts() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let lim = Limits { batch_max: 1, ..LIM };
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Waiting(vec![1]));
    assert!(st.spec.is_empty());
}

#[test]
fn batches_are_tested_on_top_of_each_other_and_land_in_order() {
    // PR1, PR1+PR2, PR1+PR2+PR3 are under test at once, each on its own test branch.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    let lim = par(3);
    let log = start_all(&mut st, &mut hub, &lim, 3);
    assert_eq!(log, vec![Did::Started(vec![1]), Did::Started(vec![2]), Did::Started(vec![3])]);
    assert_eq!(hub.slots, vec![0, 1, 2]);
    assert_eq!(hub.built_on[1], Fake::sha(&[1]), "the second is built on the first");
    assert_eq!(hub.built_on[2], Fake::sha(&[1, 2]));
    assert_eq!(st.in_flight(), 3);
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Waiting(vec![1, 2, 3]), "no room for a fourth, and none has an answer");
    hub.ci = None;
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Merged(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Merged(vec![2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::Merged(vec![3]));
    assert_eq!(hub.base, vec![1, 2, 3]);
    assert_eq!(st.in_flight(), 0);
}

#[test]
fn a_batch_ahead_that_fails_stops_those_on_top_and_they_wait_in_the_queue() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.bad.insert(2);
    let lim = par(3);
    start_all(&mut st, &mut hub, &lim, 3);
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Merged(vec![1]));
    // [1,2] is red and nothing ahead of it is left: it is the culprit; [1,2,3] on top is stopped.
    assert!(matches!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Ejected(2, _)));
    assert_eq!(hub.called_off, vec![Fake::sha(&[1, 2, 3])]);
    assert_eq!(st.in_flight(), 0);
    // PR3 is built again, on the base that has PR1 in it.
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Started(vec![3]));
    assert_eq!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::Merged(vec![3]));
    assert_eq!(hub.base, vec![1, 3]);
}

#[test]
fn the_members_of_a_batch_stopped_by_a_failure_under_it_are_marked_until_they_are_tested_again() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.bad.insert(2);
    let lim = par(3);
    start_all(&mut st, &mut hub, &lim, 3);
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Merged(vec![1]));
    assert!(matches!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Ejected(2, _)));
    assert_eq!(st.ahead_failed.iter().copied().collect::<Vec<_>>(), vec![3], "the culprit is out, the one on top is only stopped");
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Started(vec![3]));
    step(&mut st, &mut hub, &lim, 6).unwrap();
    assert!(st.ahead_failed.is_empty(), "tested again: nothing to say any more");
}

#[test]
fn a_failure_on_top_says_nothing_until_the_batch_under_it_has_an_answer() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.bad.insert(2);
    let lim = par(2);
    start_all(&mut st, &mut hub, &lim, 2);
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    // [1,2] is red already, but it may be PR1's doing: nothing is taken out while PR1 is untested.
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Waiting(vec![1, 2]));
    assert!(hub.ejected.is_empty() && hub.called_off.is_empty());
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Merged(vec![1]));
}

#[test]
fn the_base_moving_stops_every_batch_and_the_one_on_the_base_is_built_first_again() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let lim = par(2);
    hub.ci = Some(Verdict::Pending);
    for t in 0..2 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    hub.base.push(900);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Rebuild(vec![1]));
    assert_eq!(hub.called_off.len(), 2, "both runs are stopped");
    assert_eq!(st.in_flight(), 0);
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Started(vec![2]));
}

#[test]
fn a_member_leaving_stops_its_batch_and_those_on_top_and_the_rest_is_tested_again() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    let lim = Limits { batch_max: 2, plan: Plan { parallel: 2, ..Plan::TODAY }, ..LIM };
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![3]));
    hub.ready.retain(|n| *n != 1);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::CalledOff(vec![2], vec![1]));
    assert_eq!(hub.called_off.len(), 2);
    assert_eq!(st.pending.iter().map(|p| p.prs.clone()).collect::<Vec<_>>(), vec![vec![2]], "PR2 first, PR3 waits in the queue");
}

#[test]
fn each_batch_has_its_own_clock_and_a_slow_one_fails_alone() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let lim = Limits { timeout_secs: 100, ..par(2) };
    hub.ci = Some(Verdict::Pending);
    step(&mut st, &mut hub, &lim, 0).unwrap();
    step(&mut st, &mut hub, &lim, 50).unwrap();
    assert_eq!(step(&mut st, &mut hub, &lim, 100).unwrap(), Did::Waiting(vec![1, 2]));
    // At 101 the first has run for 101 seconds, the second for 51.
    let Did::Held(held) = step(&mut st, &mut hub, &lim, 101).unwrap() else { panic!("the first batch should time out") };
    assert!(held[0].0 == 1 && held[0].1.contains("did not finish in time"), "{held:?}");
    assert!(hub.ejected.is_empty(), "a test that did not finish blames nobody");
    assert_eq!(hub.called_off, vec![Fake::sha(&[1, 2])]);
}

#[test]
fn each_batch_has_its_own_tries() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.bad.insert(2);
    hub.retries_left = 5;
    let lim = Limits { retries: 1, ..par(2) };
    start_all(&mut st, &mut hub, &lim, 2);
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    // The top one is red and gets its try; the one under it has not answered.
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::RetriedRed(vec![2], 1, 1));
    assert_eq!(st.spec[0].tries, 1);
    assert_eq!(st.cur.as_ref().unwrap().tries, 0);
}

#[test]
fn a_pass_above_lands_what_is_under_it_with_skip_intermediate_results() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let mut lim = par(2);
    lim.plan.skip_intermediate = true;
    start_all(&mut st, &mut hub, &lim, 2);
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![1, 2]));
    assert_eq!(hub.base, vec![1, 2]);
    assert_eq!(hub.called_off, vec![Fake::sha(&[1])], "nobody waits for the run that is no longer needed");
    // Without it the batch under has to pass first.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let lim = par(2);
    start_all(&mut st, &mut hub, &lim, 2);
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Waiting(vec![1, 2]));
}

#[test]
fn the_number_of_checks_follows_the_pool_when_asked_to() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    let mut lim = par(3);
    lim.plan.follow_pool = true;
    lim.plan.pool_free = Some(0);
    hub.ci = Some(Verdict::Pending);
    // No runner is free, and one batch is always tested, or nothing would ever land.
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Waiting(vec![1]));
    // A runner is free: one batch more.
    lim.plan.pool_free = Some(1);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Started(vec![2]));
    lim.plan.pool_free = Some(0);
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Waiting(vec![1, 2]));
    // Not asked to follow: the setting is the number.
    lim.plan.follow_pool = false;
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Started(vec![3]));
}

#[test]
fn in_parallel_mode_batches_that_share_no_scope_are_tested_and_landed_apart() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["api"])), (3, shape(&["web"]))]);
    let lim = scoped(Mode::Parallel, 3);
    start_all(&mut st, &mut hub, &lim, 3);
    let base = Fake::sha(&[]);
    assert_eq!(hub.built_on, vec![base.clone(), base, Fake::sha(&[1])], "PR2 stands on the base, PR3 behind PR1 which shares its scope");
    // PR1 lands; PR2 was built on a base that has moved: its merge commit is made on the base as it was
    // read and noted (nothing moves), the next step moves the base to it: the two were never tested
    // together, and the queue says so. PR3 stood behind PR1, so it lands on PR1 the same way.
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Merged(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Preparing(vec![2]));
    assert_eq!(hub.base, vec![1], "nothing moved yet");
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::MergedCombined(vec![2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::Preparing(vec![3]));
    assert_eq!(step(&mut st, &mut hub, &lim, 7).unwrap(), Did::MergedCombined(vec![3]));
    assert_eq!(hub.base, vec![1, 2, 3]);
}

#[test]
fn a_failure_in_one_scope_does_not_stop_the_other() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.bad.insert(1);
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["api"]))]);
    let lim = scoped(Mode::Parallel, 2);
    start_all(&mut st, &mut hub, &lim, 2);
    assert!(matches!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Ejected(1, _)));
    assert!(hub.called_off.is_empty(), "the batch of the other scope was not stopped");
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Merged(vec![2]));
}

#[test]
fn a_pull_request_that_touches_every_scope_is_tested_alone_and_the_others_stand_behind_it() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.shapes = BTreeMap::from([(1, Shape { barrier: true, ..Shape::default() }), (2, shape(&["api"]))]);
    let lim = scoped(Mode::Parallel, 2);
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![2]));
    assert_eq!(hub.built_on[1], Fake::sha(&[1]));
    // And the other way round: the barrier comes second and waits for everything ahead of it.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.shapes = BTreeMap::from([(1, shape(&["api"])), (2, Shape { barrier: true, ..Shape::default() })]);
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Waiting(vec![1]));
}

#[test]
fn isolated_batches_are_built_on_the_base_alone_and_landed_each_on_its_own() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.bad.insert(2);
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["api"]))]);
    let lim = scoped(Mode::Isolated, 2);
    start_all(&mut st, &mut hub, &lim, 2);
    assert_eq!(hub.built_on, vec![Fake::sha(&[]), Fake::sha(&[])]);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![1]));
    // PR2 failed on a base that is not the base now (PR1 landed since): it is tested once more on the one that
    // is, and the failure that comes back is its own, PR1 is not in what failed.
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Rebuild(vec![2]));
    let mut did = Vec::new();
    for t in 4..8 {
        did.push(step(&mut st, &mut hub, &lim, t).unwrap());
    }
    assert!(did.iter().any(|d| matches!(d, Did::Ejected(2, _))), "{did:?}");
    assert_eq!(hub.built_on.len(), 3, "one more build for the one more test, no more");
}

/// A failure read on a base that is not the base now says nothing of the pull request yet: what landed since may be
/// what mended it (or the scopes may be wrong about what it touches).
#[test]
fn a_red_read_on_a_base_that_a_landing_has_since_mended_takes_nobody_out() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["api"]))]);
    let lim = scoped(Mode::Isolated, 2);
    // Both are under test; PR1 passes and lands; then PR2 is read red: it is red on the base that lacks PR1 and
    // green on the one that has it.
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    hub.ci_for.insert(Fake::sha(&[2]), Verdict::Pending);
    hub.ci_for.insert(Fake::sha(&[1, 2]), Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![2]));
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Green);
    let mut did = vec![step(&mut st, &mut hub, &lim, 2).unwrap()];
    assert_eq!(did[0], Did::Merged(vec![1]));
    hub.ci_for.insert(Fake::sha(&[2]), Verdict::Red);
    for t in 3..10 {
        did.push(step(&mut st, &mut hub, &lim, t).unwrap());
    }
    assert!(hub.ejected.is_empty(), "nobody is taken out for what the base had when it was read: {did:?}");
    assert!(did.contains(&Did::Rebuild(vec![2])), "{did:?}");
    assert_eq!(hub.base, vec![1, 2], "PR2 landed on the base that mended it");
    assert_eq!(st.rechecked.len(), 1, "once, for these members on that base");
}

/// ... but only so often: a pull request that stays red on every base is not rebuilt for ever.
#[test]
fn a_pull_request_that_stays_red_is_built_again_on_a_moved_base_only_a_few_times() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[2]));
    hub.shapes = BTreeMap::from([(2, shape(&["api"]))]);
    hub.bad.insert(2);
    let lim = scoped(Mode::Isolated, 2);
    let mut rebuilt = 0;
    for t in 0..40 {
        // The base moves under it before every verdict: somebody else's commit.
        if t % 3 == 2 {
            hub.base.push(900 + t);
        }
        if matches!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Rebuild(_)) {
            rebuilt += 1;
        }
        if !hub.ejected.is_empty() {
            break;
        }
    }
    assert_eq!(hub.ejected.len(), 1, "it is taken out in the end");
    assert!(rebuilt <= 2 + 3, "{rebuilt} rebuilds (two for the red, the rest for the moved base)");
}

/// Finding 20 of the seventh review: a red read on a base that is not the base now is not believed on the third
/// time because the rebuilds were used up: it was read on a base a landing has mended, so it says nothing of the pull
/// request. It blames nobody and is told as stuck.
#[test]
fn a_red_read_on_a_base_that_a_landing_has_mended_after_the_rebuilds_are_used_up_takes_nobody_out_and_is_told_as_stuck() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["api"]))]);
    let lim = scoped(Mode::Isolated, 2);
    // Two earlier reads of this pull request on bases that had moved were each tested again on the base then.
    st.rechecked = vec![(vec![2], "older-base-1".into()), (vec![2], "older-base-2".into())];
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    hub.ci_for.insert(Fake::sha(&[2]), Verdict::Pending);
    hub.ci_for.insert(Fake::sha(&[1, 2]), Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![2]));
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![1]));
    hub.ci_for.insert(Fake::sha(&[2]), Verdict::Red);
    let did: Vec<Did> = (3..6).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    assert!(hub.ejected.is_empty(), "a red read on a base a landing has since mended takes nobody out: {did:?}");
    assert!(matches!(&did[0], Did::Held(h) if h[0].0 == 2 && h[0].1.contains("moved again") && h[0].1.contains("nobody is taken out")), "{did:?}");
    assert!(st.stuck.iter().any(|s| s.pr == 2), "{:?}", st.stuck);
    assert_eq!(hub.base, vec![1], "it is not landed on a red it was not tested without");
}

#[test]
fn a_batch_that_shares_a_scope_with_one_that_landed_is_built_again_on_the_new_base_in_isolated_mode() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["web"])), (3, shape(&["api"]))]);
    let lim = scoped(Mode::Isolated, 3);
    start_all(&mut st, &mut hub, &lim, 3);
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Merged(vec![1]));
    // PR2 was tested on a base without PR1 and touches the same scope: the next pass finds that from
    // the base, stops it and builds it again, it is not merged into the moved base. PR3 touches
    // another scope and stays.
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Rebuild(vec![2]));
    assert!(hub.shown.iter().any(|s| s.0 == 2 && s.2.contains("what landed meanwhile (web) touches what this touches")), "{:?}", hub.shown);
    assert_eq!(hub.called_off, vec![Fake::sha(&[2])]);
    assert_eq!(st.pending.iter().map(|p| p.prs.clone()).collect::<Vec<_>>(), vec![vec![2]]);
    assert_eq!(st.builds().map(|b| b.prs.clone()).collect::<Vec<_>>(), vec![vec![3]]);
    let log = run(&mut st, &mut hub, &lim);
    assert!(log.contains(&Did::Started(vec![2])), "{log:?}");
    assert!(hub.built_on[3..].iter().all(|b| b.contains('1')), "PR2 stands on a base that has PR1 now: {:?}", hub.built_on);
    // PR2 lands by moving the base to what was tested; only PR3 (another scope) was merged into a moved base.
    assert_eq!(hub.base.len(), 3);
    assert_eq!(hub.merged_into_base, vec![Fake::sha(&[3])]);
}

#[test]
fn a_landing_merged_into_a_moved_base_is_told_and_counted_as_untested_in_combination() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["api"]))]);
    let lim = scoped(Mode::Parallel, 2);
    start_all(&mut st, &mut hub, &lim, 2);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![1]));
    assert!(hub.shown.iter().any(|s| s.0 == 1 && s.2 == "merged by the queue"));
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Preparing(vec![2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::MergedCombined(vec![2]));
    let said = hub.shown.iter().rev().find(|s| s.0 == 2).unwrap();
    assert!(said.2.contains("not tested together") && said.2.contains("(web)") && said.2.contains("shares no scope with it"), "{said:?}");
}

#[test]
fn a_scope_holds_as_many_batches_as_its_capacity_and_a_pull_request_waits_for_a_place() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["web"])), (3, shape(&["api"]))]);
    hub.ci = Some(Verdict::Pending);
    let mut lim = scoped(Mode::Parallel, 3);
    lim.plan.caps = BTreeMap::from([("web".to_string(), 1)]);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    // PR2 waits for web, and PR3 does not go ahead of it only because it is another scope.
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![3]));
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Waiting(vec![1, 3]));
}

#[test]
fn a_pull_request_waiting_for_a_place_keeps_the_places_it_needs_in_its_other_scopes() {
    // web holds two, api one. PR1 takes api; PR2 needs web and api and waits for api; PR3 needs only
    // web, which has a place, but PR2 was there first and holds it. PR4, in no limited scope, goes.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.shapes = BTreeMap::from([(1, shape(&["api"])), (2, shape(&["web", "api"])), (3, shape(&["web"])), (4, shape(&["docs"]))]);
    hub.ci = Some(Verdict::Pending);
    let mut lim = scoped(Mode::Parallel, 4);
    lim.plan.caps = BTreeMap::from([("web".to_string(), 2), ("api".to_string(), 1)]);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![4]));
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Waiting(vec![1, 4]));
    // When api is free again PR2 goes before PR3.
    hub.ci = None;
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Merged(vec![1]));
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Started(vec![2]));
}

#[test]
fn in_a_serial_queue_a_pull_request_waiting_for_a_place_is_tested_on_top_of_those_that_went_ahead_of_it() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["web"])), (3, shape(&["api"]))]);
    hub.ci = Some(Verdict::Pending);
    let mut lim = scoped(Mode::Serial, 3);
    lim.plan.caps = BTreeMap::from([("web".to_string(), 1)]);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![3]));
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Waiting(vec![1, 3]));
    hub.ci = None;
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Merged(vec![1]));
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Started(vec![2]));
    assert_eq!(hub.built_on.last().unwrap(), &Fake::sha(&[1, 3]), "PR2 is tested on everything that merges ahead of it");
}

#[test]
fn state_files_written_before_batches_were_tested_at_once_still_load() {
    let old = r#"{"cur":{"base_sha":"b","tip":"t","prs":[1,2],"heads":["h1","h2"],"started":5,"tree":"x","tries":1},"pending":[[3],[4,5]],"known":[["t",true]],"shown":{},"refusal":null}"#;
    let st: State = serde_json::from_str(old).unwrap();
    assert_eq!(st.cur.as_ref().unwrap().prs, vec![1, 2]);
    assert_eq!(st.pending.iter().map(|p| p.prs.clone()).collect::<Vec<_>>(), vec![vec![3], vec![4, 5]]);
    assert!(st.spec.is_empty() && st.aside().is_empty() && st.recent.results.is_empty());
    // And what is written now reads back the same.
    let again: State = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
    assert_eq!(again, st);
}
