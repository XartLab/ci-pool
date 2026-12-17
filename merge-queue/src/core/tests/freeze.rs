//! Pausing, freezing and merge windows: what the queue tests, what it lands, what it tells.
//! No GitHub and no clock: the time of each step is passed in.
use super::*;
use crate::core::rules::{rules_for, Book, PauseRec};
use crate::schedule::{parse_instant, Zone};

pub(super) fn at(t: &str) -> u64 {
    parse_instant(t, &Zone::UTC).unwrap()
}

pub(super) fn rules(toml: &str) -> Rules {
    rules_for(&toml::from_str(toml).unwrap(), &Book::default(), "o/r", "main").unwrap()
}

fn paused(reason: &str) -> Rules {
    Rules { pause: Some(PauseRec { repo: None, base: None, reason: reason.into(), since: 1 }), ..Rules::default() }
}

fn facts(entries: &[(u64, &[&str], &str)]) -> BTreeMap<u64, Facts> {
    entries.iter().map(|(n, l, a)| (*n, Facts { base: "main".into(), author: a.to_string(), labels: l.iter().map(|x| x.to_string()).collect(), ..Default::default() })).collect()
}

pub(super) const RELEASE: &str = "[[freeze]]\nreason = \"release\"\nstarts = \"2026-12-24T18:00:00Z\"\nends = \"2026-12-25T06:00:00Z\"\n";
const BEFORE: &str = "2026-12-24T17:00:00Z";
pub(super) const DURING: &str = "2026-12-24T19:00:00Z";
const AFTER: &str = "2026-12-25T07:00:00Z";
const UNTIL: &str = "frozen: release (until 2026-12-25T06:00:00Z)";

fn told(hub: &Fake, pr: u64) -> Vec<&str> {
    hub.shown.iter().filter(|s| s.0 == pr).map(|s| s.2.as_str()).collect()
}

#[test]
fn a_paused_queue_tests_nothing_lands_nothing_and_tells_each_pull_request_once() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.rules = paused("CI incident");
    for t in 0..3 {
        assert_eq!(step(&mut st, &mut hub, &LIM, t).unwrap(), Did::Paused("CI incident".into()));
    }
    assert!(hub.tested.is_empty() && hub.base.is_empty());
    assert_eq!((told(&hub, 1), told(&hub, 2)), (vec!["the merge queue is paused: CI incident"], vec!["the merge queue is paused: CI incident"]));
}

#[test]
fn a_pull_request_that_joins_a_paused_queue_keeps_its_place_and_the_order_holds_after_the_resume() {
    let lim = Limits { batch_max: 1, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.rules = paused("deploy");
    step(&mut st, &mut hub, &lim, 0).unwrap();
    hub.ready.push(3);
    step(&mut st, &mut hub, &lim, 1).unwrap();
    assert_eq!(told(&hub, 3), vec!["the merge queue is paused: deploy"], "it is in the queue, and says the queue is paused");
    hub.rules = Rules::default();
    let mut started = Vec::new();
    for t in 2..30 {
        match step(&mut st, &mut hub, &lim, t).unwrap() {
            Did::Started(p) => started.push(p),
            Did::Idle => break,
            _ => {}
        }
    }
    assert_eq!(started, vec![vec![1], vec![2], vec![3]], "the order of joining is the order of testing");
    // The words of the pause are taken back.
    assert_eq!(told(&hub, 1), vec!["the merge queue is paused: deploy", "in the merge queue", "merged by the queue"]);
}

#[test]
fn pausing_calls_off_the_test_in_progress_and_resuming_tests_the_same_batch_again_first() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    hub.rules = paused("CI incident");
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Paused("CI incident".into()));
    assert_eq!(hub.called_off.len(), 1, "the runs on the test branch are cancelled");
    assert!(st.cur.is_none() && st.pending.front().map(|p| &p.prs) == Some(&vec![1, 2, 3]), "the batch keeps its place at the front");
    hub.going = false;
    hub.ci = None;
    hub.rules = Rules::default();
    assert_eq!(drain(&mut st, &mut hub), vec![Did::Started(vec![1, 2, 3]), Did::Merged(vec![1, 2, 3])]);
}

#[test]
fn a_batch_whose_runs_have_all_ended_is_not_called_off_and_lands_after_the_resume() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.rules = paused("deploy");
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Paused("deploy".into()));
    assert!(hub.called_off.is_empty() && st.cur.is_some() && hub.base.is_empty(), "nothing lands while paused, even a green batch");
    hub.rules = Rules::default();
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Merged(vec![1]));
    assert_eq!(hub.tested.len(), 1);
}

#[test]
fn a_freeze_tests_as_usual_and_lands_at_its_end_without_a_second_test() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.rules = rules(RELEASE);
    // Before it begins nothing is held back; it begins while the batch is under test.
    assert_eq!(step(&mut st, &mut hub, &LIM, at(BEFORE)).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, at(DURING)).unwrap(), Did::Frozen(UNTIL.into()));
    assert_eq!(step(&mut st, &mut hub, &LIM, at(DURING) + 60).unwrap(), Did::Frozen(UNTIL.into()));
    assert!(hub.base.is_empty());
    assert_eq!(told(&hub, 1), vec![UNTIL], "each pull request is told once, with the end of the freeze");
    assert_eq!(step(&mut st, &mut hub, &LIM, at(AFTER)).unwrap(), Did::Merged(vec![1, 2]));
    assert_eq!(hub.tested, vec![vec![1, 2]]);
}

#[test]
fn a_retained_green_batch_tells_newcomers_their_own_freeze_reason() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    let lim = Limits { told: 5, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    hub.rules = rules("[[freeze]]\nreason='release'\nlabels=['first']\n[[freeze]]\nreason='audit'\nwithout_labels=['first']");
    hub.facts = facts(&[(1, &["first"], "a")]);
    assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Frozen(_)));
    hub.ready.extend(2..=10_000);
    for t in 2..=3 {
        assert!(matches!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Frozen(_)));
        assert!(st.telling.wanted[&10_000].1.contains("audit"));
    }
    assert_eq!(hub.tested, vec![vec![1]]);
    assert_eq!(told(&hub, 1).len(), 1);
    for n in 2..=11 {
        assert!(matches!(told(&hub, n).as_slice(), [why] if why.contains("audit")));
    }
}

#[test]
fn a_freeze_that_is_already_in_force_does_not_stop_the_test_from_starting() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.rules = rules(RELEASE);
    assert_eq!(step(&mut st, &mut hub, &LIM, at(DURING)).unwrap(), Did::Started(vec![1]));
    assert_eq!(told(&hub, 1), vec![UNTIL], "it is told at once, not only when the test is green");
    assert_eq!(step(&mut st, &mut hub, &LIM, at(DURING) + 1).unwrap(), Did::Frozen(UNTIL.into()));
    assert_eq!(told(&hub, 1), vec![UNTIL]);
}

#[test]
fn a_freeze_without_an_end_lasts_until_it_is_removed() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.rules = rules("[[freeze]]\nreason = \"audit\"\n");
    step(&mut st, &mut hub, &LIM, 5).unwrap();
    let want = "frozen: audit (until someone removes the freeze)";
    assert_eq!(step(&mut st, &mut hub, &LIM, at("2099-01-01T00:00:00Z")).unwrap(), Did::Frozen(want.into()));
    hub.rules = Rules::default();
    assert_eq!(step(&mut st, &mut hub, &LIM, 6).unwrap(), Did::Merged(vec![1]));
}

#[test]
fn a_freeze_holds_back_only_what_its_scope_names_and_the_rest_goes_first() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.rules = rules("[[freeze]]\nreason = \"release\"\nlabels = [\"release\"]\n");
    hub.facts = facts(&[(1, &["release"], "a"), (2, &[], "a")]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![2]), "the older, frozen one is not put in front of it");
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Started(vec![1]), "tested ahead once nothing else can land");
    assert!(matches!(step(&mut st, &mut hub, &LIM, 3).unwrap(), Did::Frozen(_)));
    assert_eq!(hub.base, vec![2]);
}

#[test]
fn a_pull_request_that_meets_every_field_of_the_exception_goes_through_the_freeze() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.rules = rules("[[freeze]]\nreason = \"release\"\nexcept = { labels = [\"hotfix\", \"urgent\"], authors = [\"bob\"] }\n");
    hub.facts = facts(&[(1, &["hotfix"], "a"), (2, &["urgent"], "bob"), (3, &[], "bob")]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![2]));
    assert_eq!(hub.base, vec![2]);
    assert_eq!(told(&hub, 1), vec!["frozen: release (until someone removes the freeze)"], "one field of the exception is not enough");
}

#[test]
fn a_hotfix_that_arrives_during_a_freeze_takes_the_test_branch_from_a_frozen_batch_and_it_is_tested_again_behind() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.rules = rules("[[freeze]]\nreason = \"release\"\nlabels = [\"release\"]\n");
    hub.facts = facts(&[(1, &["release"], "a")]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    hub.ready.push(2);
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    let d = step(&mut st, &mut hub, &LIM, 1).unwrap();
    assert!(matches!(&d, Did::Yielded(kept, aside, why) if kept.is_empty() && aside == &vec![1] && why.starts_with("frozen: release")), "{d:?}");
    assert_eq!(hub.called_off.len(), 1);
    assert!(st.yielded.contains(&1) && st.cur.is_none());
    hub.going = false;
    hub.ci = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Started(vec![2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 3).unwrap(), Did::Merged(vec![2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 4).unwrap(), Did::Started(vec![1]));
    assert!(st.yielded.is_empty(), "tested again, it no longer waits for its turn");
    assert!(matches!(step(&mut st, &mut hub, &LIM, 5).unwrap(), Did::Frozen(_)));
    assert_eq!(hub.tested, vec![vec![1], vec![2], vec![1]]);
}

/// Finding 21 of the seventh review: a green batch that a freeze holds back was chosen again at every step, which
/// ended the step before a free place could start the pull request the freeze lets through.
#[test]
fn a_green_batch_that_a_freeze_holds_back_does_not_keep_a_free_place_from_a_pull_request_the_freeze_lets_through() {
    use queue_settings::Mode;
    for mode in [Mode::Isolated, Mode::Serial] {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
        let lim = Limits { batch_max: 1, plan: Plan { parallel: 2, mode, ..Plan::TODAY }, ..LIM };
        let shape = |s: &str| Shape { scopes: [s.to_string()].into(), ..Shape::default() };
        hub.shapes = BTreeMap::from([(1, shape("web")), (2, shape("api"))]);
        hub.rules = rules("[[freeze]]\nreason = \"release\"\nlabels = [\"release\"]\n");
        hub.facts = facts(&[(1, &["release"], "a"), (2, &[], "a")]);
        assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]), "{mode:?}");
        assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Frozen(_)), "{mode:?}: the release is green and held");
        // The hotfix arrives: one place is free.
        hub.ready.push(2);
        let mut did = Vec::new();
        for t in 2..8 {
            did.push(step(&mut st, &mut hub, &lim, t).unwrap());
        }
        assert!(hub.base.contains(&2) && !hub.base.contains(&1), "{mode:?}: the hotfix landed and the release did not: {:?} {did:?}", hub.base);
        assert!(hub.ejected.is_empty());
    }
}

#[test]
fn a_batch_of_which_only_some_members_are_held_back_is_tested_again_without_them() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.rules = rules("[[freeze]]\nreason = \"release\"\nlabels = [\"release\"]\n");
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    // Pull request 2 gets the label while the batch is tested.
    hub.facts = facts(&[(2, &["release"], "a")]);
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    let d = step(&mut st, &mut hub, &LIM, 1).unwrap();
    assert!(matches!(&d, Did::Yielded(kept, aside, _) if kept == &vec![1] && aside == &vec![2]), "{d:?}");
    hub.going = false;
    hub.ci = None;
    assert_eq!(drain(&mut st, &mut hub), vec![Did::Started(vec![1]), Did::Merged(vec![1]), Did::Started(vec![2])]);
}

#[test]
fn a_frozen_batch_goes_on_when_nothing_behind_it_could_land_and_gives_way_to_nothing_that_cannot() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.rules = rules("[[freeze]]\nreason = \"release\"\nlabels = [\"release\"]\n");
    hub.facts = facts(&[(1, &["release"], "a"), (2, &[], "a"), (3, &[], "a")]);
    hub.own_checks.insert(2, Verdict::Red);
    hub.held.insert(3, "review required".into());
    // 2 and 3 are not held back by the freeze, but neither can be tested: no reason to give up the branch.
    st.cur = Some(Build { base_sha: "c[]".into(), tip: "c[1]".into(), prs: vec![1], heads: vec!["h1".into()], started: 0, tree: "t".into(), tries: 0, ..Default::default() });
    hub.commits.insert("c[1]".into(), vec![1]);
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    for t in 1..4 {
        assert_eq!(step(&mut st, &mut hub, &LIM, t).unwrap(), Did::Waiting(vec![1]));
    }
    assert!(hub.called_off.is_empty() && st.cur.is_some());
}

#[test]
fn a_conflicting_pull_request_is_taken_out_during_a_freeze_as_it_would_be_anyway() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.rules = rules("[[freeze]]\nreason = \"release\"\n");
    hub.conflicts.insert(1);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert_eq!(hub.ejected, vec![(1, "merge conflict with the base branch".to_string())]);
    assert_eq!(st.cur.as_ref().map(|b| b.prs.clone()), Some(vec![2]), "the rest is tested");
}

#[test]
fn content_already_known_green_does_not_land_through_the_door_a_freeze_keeps_shut() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    st.known.push_back(("t[1]".into(), true));
    hub.rules = rules("[[freeze]]\nreason = \"release\"\n");
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    assert!(hub.base.is_empty());
    hub.rules = Rules::default();
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![1]));
}

const DEPS: &str = "[[schedule]]\nname = \"deps\"\nauthors = [\"dependabot[bot]\"]\nwithout_labels = [\"hotfix\"]\ndays = \"Mon-Fri\"\nhours = \"09:00-11:00\"\n";
// 2026-12-19 is a Saturday, 2026-12-21 a Monday.
const SAT: &str = "2026-12-19T10:00:00Z";
const MON_OPEN: &str = "2026-12-21T09:00:00Z";

#[test]
fn a_closed_window_is_tested_ahead_and_lands_when_it_opens_without_a_second_test() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[21]));
    hub.rules = rules(DEPS);
    hub.facts = facts(&[(21, &[], "dependabot[bot]")]);
    assert_eq!(step(&mut st, &mut hub, &LIM, at(SAT)).unwrap(), Did::Started(vec![21]));
    let want = "waiting_schedule: the merge window of deps is closed, it opens 2026-12-21T09:00:00Z";
    assert_eq!(step(&mut st, &mut hub, &LIM, at(SAT) + 60).unwrap(), Did::Scheduled(vec![21], want.into()));
    assert!(hub.base.is_empty());
    assert_eq!(told(&hub, 21), vec![want]);
    assert_eq!(step(&mut st, &mut hub, &LIM, at(MON_OPEN)).unwrap(), Did::Merged(vec![21]));
    assert_eq!(hub.tested.len(), 1);
}

#[test]
fn a_pull_request_outside_the_rule_and_a_hotfix_land_at_any_hour() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[21, 22, 23]));
    hub.rules = rules(DEPS);
    hub.facts = facts(&[(21, &[], "dependabot[bot]"), (22, &[], "alice"), (23, &["hotfix"], "dependabot[bot]")]);
    assert_eq!(drain_at(&mut st, &mut hub, at(SAT)), vec![Did::Started(vec![22, 23]), Did::Merged(vec![22, 23]), Did::Started(vec![21]), Did::Scheduled(vec![21], "waiting_schedule: the merge window of deps is closed, it opens 2026-12-21T09:00:00Z".into())]);
}

fn drain_at(state: &mut State, hub: &mut Fake, now: u64) -> Vec<Did> {
    let mut log = Vec::new();
    for t in 0..20 {
        let d = step(state, hub, &LIM, now + t).unwrap();
        let stop = matches!(d, Did::Idle | Did::Held(_) | Did::Scheduled(..) | Did::Frozen(_) | Did::Paused(_));
        log.push(d);
        if stop {
            return log;
        }
    }
    panic!("queue did not settle: {log:?}");
}

#[test]
fn a_batch_waiting_for_its_window_gives_its_place_to_one_that_can_land_now() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[21]));
    hub.rules = rules(DEPS);
    hub.facts = facts(&[(21, &[], "dependabot[bot]")]);
    assert_eq!(step(&mut st, &mut hub, &LIM, at(SAT)).unwrap(), Did::Started(vec![21]));
    assert!(matches!(step(&mut st, &mut hub, &LIM, at(SAT) + 1).unwrap(), Did::Scheduled(..)));
    // A pull request of the team arrives behind it, and its tested-but-waiting content is not lost.
    hub.ready.push(22);
    hub.facts = facts(&[(21, &[], "dependabot[bot]"), (22, &[], "alice")]);
    let d = step(&mut st, &mut hub, &LIM, at(SAT) + 2).unwrap();
    assert!(matches!(&d, Did::Yielded(kept, aside, why) if kept.is_empty() && aside == &vec![21] && why.starts_with("waiting_schedule")), "{d:?}");
    assert!(hub.called_off.is_empty(), "its runs had ended: nothing to stop");
    assert_eq!(st.recall("t[21]"), Some(true), "the green result is kept in mind, for the same content on the same base");
    assert_eq!(step(&mut st, &mut hub, &LIM, at(SAT) + 3).unwrap(), Did::Started(vec![22]));
    assert_eq!(step(&mut st, &mut hub, &LIM, at(SAT) + 4).unwrap(), Did::Merged(vec![22]));
    // The window opens: the batch is built again on the new base, tested, and lands.
    let d = drain_at(&mut st, &mut hub, at(MON_OPEN));
    assert!(d.contains(&Did::Merged(vec![21])), "{d:?}");
    assert_eq!(hub.base, vec![22, 21]);
}

#[test]
fn a_batch_under_test_whose_window_is_closed_gives_up_its_slot_and_its_runs_are_stopped() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[21]));
    hub.rules = rules(DEPS);
    hub.facts = facts(&[(21, &[], "dependabot[bot]")]);
    step(&mut st, &mut hub, &LIM, at(SAT)).unwrap();
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    hub.ready.push(22);
    hub.facts = facts(&[(21, &[], "dependabot[bot]"), (22, &[], "alice")]);
    assert!(matches!(step(&mut st, &mut hub, &LIM, at(SAT) + 5).unwrap(), Did::Yielded(..)));
    assert_eq!(hub.called_off.len(), 1);
    assert_eq!(st.pending.back().map(|p| &p.prs), Some(&vec![21]));
}

#[test]
fn a_red_batch_is_judged_as_usual_and_does_not_give_way_first() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[21]));
    hub.rules = rules(DEPS);
    hub.facts = facts(&[(21, &[], "dependabot[bot]")]);
    hub.bad.insert(21);
    step(&mut st, &mut hub, &LIM, at(SAT)).unwrap();
    hub.ready.push(22);
    hub.facts = facts(&[(21, &[], "dependabot[bot]"), (22, &[], "alice")]);
    let d = step(&mut st, &mut hub, &LIM, at(SAT) + 5).unwrap();
    assert!(matches!(d, Did::Ejected(21, _)), "{d:?}");
    assert_eq!(hub.tested, vec![vec![21]], "it was not tested a second time to learn what is known");
}

#[test]
fn a_hold_that_lifts_while_a_batch_waits_for_it_lands_that_batch_first_in_the_order_it_had() {
    let lim = Limits { batch_max: 1, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.rules = rules("[[freeze]]\nreason = \"x\"\nlabels = [\"release\"]\n");
    hub.facts = facts(&[(1, &["release"], "a"), (2, &[], "a")]);
    let mut lands = Vec::new();
    for t in 0..40 {
        if t == 10 {
            hub.rules = Rules::default();
        }
        match step(&mut st, &mut hub, &lim, t).unwrap() {
            Did::Merged(p) => lands.push(p),
            Did::Idle => break,
            _ => {}
        }
    }
    assert_eq!(lands, vec![vec![2], vec![1]], "the one that could land goes first, the held one when its hold lifts");
}

#[test]
fn a_freeze_and_a_window_together_stop_what_each_stops_and_nothing_loops() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[21, 22]));
    hub.facts = facts(&[(21, &[], "dependabot[bot]"), (22, &[], "alice")]);
    let all = format!("{DEPS}[[freeze]]\nreason = \"audit\"\nauthors = [\"alice\"]\n");
    hub.rules = rules(&all);
    let mut log = Vec::new();
    for t in 0..12 {
        log.push(step(&mut st, &mut hub, &LIM, at(SAT) + t).unwrap());
    }
    // 21 waits for its window and 22 for the freeze; both are tested, neither lands, nothing spins.
    assert!(hub.base.is_empty() && hub.tested.len() <= 2, "{:?} {log:?}", hub.tested);
    assert!(matches!(log.last(), Some(Did::Frozen(_) | Did::Scheduled(..))), "{log:?}");
    hub.rules = Rules::default();
    let after = drain_at(&mut st, &mut hub, at(MON_OPEN));
    assert!(after.iter().any(|d| matches!(d, Did::Merged(_))), "{after:?}");
    assert_eq!(hub.base.len(), 2, "both landed once the hold was lifted");
}

#[test]
fn a_pull_request_that_left_while_it_waited_for_its_turn_is_forgotten() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[21, 22]));
    hub.rules = rules(DEPS);
    hub.facts = facts(&[(21, &[], "dependabot[bot]"), (22, &[], "alice")]);
    st.yielded.insert(21);
    st.yielded.insert(99);
    step(&mut st, &mut hub, &LIM, at(SAT)).unwrap();
    assert_eq!(st.yielded.iter().copied().collect::<Vec<_>>(), vec![21], "99 is no longer in the queue");
}

const FROZEN_LABEL: &str = "[[freeze]]\nreason = \"audit\"\nlabels = [\"frozen\"]\n";

#[test]
fn a_held_back_pull_request_is_tested_when_the_only_one_that_could_go_first_is_not_green() {
    // 1 is held back by the freeze; 2 is not, but its own checks have not passed: nothing can land
    // now, so 1 is tested ahead (it lands the moment the freeze lifts) instead of the queue idling.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.rules = rules(FROZEN_LABEL);
    hub.facts = facts(&[(1, &["frozen"], "a"), (2, &[], "a")]);
    hub.own_checks.insert(2, Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &LIM, 5).unwrap(), Did::Started(vec![1]));
}

#[test]
fn a_pull_request_that_is_not_held_back_and_green_still_goes_before_a_held_back_one() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.rules = rules(FROZEN_LABEL);
    hub.facts = facts(&[(1, &["frozen"], "a"), (2, &[], "a")]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 5).unwrap(), Did::Started(vec![2]));
}

#[test]
fn a_batch_held_back_whole_does_not_ask_github_about_every_pull_request_behind_it_at_every_step() {
    let lim = Limits { batch_max: 1, ..LIM };
    let behind: Vec<u64> = (2..302).collect();
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.ready.extend(&behind);
    for n in &behind {
        hub.own_checks.insert(*n, Verdict::Pending);
    }
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Started(vec![1]));
    // The freeze begins while the batch is under test: all of its members are held back, and
    // not one of the 300 behind it is ready to go first.
    hub.rules = rules(FROZEN_LABEL);
    hub.facts = facts(&[(1, &["frozen"], "a")]);
    hub.ci = Some(Verdict::Pending);
    hub.going = true;
    for t in 6..16 {
        let _ = step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert!(hub.asked_holds <= 2 * behind.len(), "asked about {} pull requests in 10 steps", hub.asked_holds);
    assert!(hub.asked_checks <= 2 * behind.len() + 20, "asked the checks of {} commits in 10 steps", hub.asked_checks);
}

#[test]
fn a_pull_request_behind_a_held_back_batch_that_turns_green_lets_the_batch_give_way() {
    let lim = Limits { batch_max: 1, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.own_checks.insert(2, Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Started(vec![1]));
    hub.rules = rules(FROZEN_LABEL);
    hub.facts = facts(&[(1, &["frozen"], "a")]);
    hub.ci = Some(Verdict::Pending);
    hub.going = true;
    assert!(!matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::Yielded(..)));
    hub.own_checks.insert(2, Verdict::Green);
    let mut yielded = false;
    for t in 7..2000 {
        if matches!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Yielded(..)) {
            yielded = true;
            break;
        }
    }
    assert!(yielded, "a pull request that went green behind it is found within minutes, not never");
}

#[test]
fn a_pause_tells_a_bounded_number_of_pull_requests_per_pass_and_the_rest_on_the_passes_after() {
    let all: Vec<u64> = (1..=100).collect();
    let (mut st, mut hub) = (State::default(), Fake::new(&all));
    hub.rules = paused("incident");
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    let first = hub.shown.len();
    assert!(first > 0 && first < 100, "{first} written in the first pass");
    for t in 1..100 {
        step(&mut st, &mut hub, &LIM, t).unwrap();
    }
    assert_eq!(hub.shown.len(), 100, "each told exactly once");
    // The resume takes the words back, also a bounded number per pass.
    hub.rules = Rules::default();
    let lim = Limits { batch_max: 1, ..LIM };
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    let before = hub.shown.len();
    step(&mut st, &mut hub, &lim, 200).unwrap();
    assert!(hub.shown.len() - before < 100, "{} more in one pass", hub.shown.len() - before);
    for t in 201..300 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert!(hub.shown.iter().filter(|s| s.2 == "in the merge queue").count() >= 100, "everyone is told they are in the queue again");
}

#[test]
fn a_pull_request_that_meets_its_requirements_but_a_freeze_holds_is_told_the_freeze_and_nothing_lands() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.rules = rules(RELEASE);
    assert_eq!(step(&mut st, &mut hub, &LIM, at(BEFORE)).unwrap(), Did::Started(vec![1]));
    // Every requirement is met (the gate holds nothing), the test is green; the freeze begins.
    assert!(hub.merge_held.is_empty());
    assert_eq!(step(&mut st, &mut hub, &LIM, at(DURING)).unwrap(), Did::Frozen(UNTIL.into()));
    assert_eq!(step(&mut st, &mut hub, &LIM, at(DURING) + 60).unwrap(), Did::Frozen(UNTIL.into()));
    assert!(hub.base.is_empty() && hub.ejected.is_empty(), "nothing lands and nobody is taken out");
    assert_eq!(told(&hub, 1), vec![UNTIL], "what it sees is the freeze, once, and no requirement");
}

#[test]
fn a_freeze_that_lifts_while_a_protection_is_unmet_lands_nothing_and_says_the_protection() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.rules = rules(RELEASE);
    assert_eq!(step(&mut st, &mut hub, &LIM, at(BEFORE)).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &LIM, at(DURING)).unwrap(), Did::Frozen(UNTIL.into()));
    // While the freeze stood a protection stopped being met. The freeze lifts: the batch does not land.
    hub.merge_held.insert(1, ("protection `review` is not met: 1 more approval needed".into(), false));
    let did = step(&mut st, &mut hub, &LIM, at(AFTER)).unwrap();
    assert!(!matches!(did, Did::Merged(_)), "{did:?}");
    assert!(hub.base.is_empty(), "the base did not move");
    assert_eq!(hub.ejected.len(), 1, "it is taken out with the protection's words: {:?}", hub.ejected);
    assert!(hub.ejected[0].1.contains("protection `review` is not met"), "{:?}", hub.ejected);
}

#[test]
fn a_freeze_tests_multiple_batches_as_usual_and_lands_at_its_end_without_a_second_test() {
    use queue_settings::Mode;
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    let lim = Limits { batch_max: 1, plan: Plan { parallel: 3, mode: Mode::Serial, ..Plan::TODAY }, ..LIM };
    hub.rules = rules(RELEASE);
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    for t in 0..6 {
        step(&mut st, &mut hub, &lim, at(DURING) + t).unwrap();
    }
    assert_eq!(hub.tested, vec![vec![1], vec![1, 2], vec![1, 2, 3]], "every batch is tested while the freeze holds, each on the one before it, not only the first");
    assert!(hub.base.is_empty());
    hub.going = false;
    hub.ci = None;
    for t in 0..8 {
        step(&mut st, &mut hub, &lim, at(AFTER) + t).unwrap();
    }
    assert_eq!(hub.base, vec![1, 2, 3], "they land in queue order");
    assert_eq!(hub.tested.len(), 3, "none is tested a second time");
}

#[test]
fn a_pull_request_passed_over_is_considered_again_exactly_after_the_pass_over_seconds() {
    let lim = Limits { batch_max: 1, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.own_checks.insert(2, Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Started(vec![1]));
    hub.rules = rules("[[freeze]]\nreason = \"audit\"\nlabels = [\"frozen\"]\n");
    hub.facts = facts(&[(1, &["frozen"], "a"), (2, &[], "a")]);
    hub.ci = Some(Verdict::Pending);
    hub.going = true;
    assert!(!matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::Yielded(..)));
    hub.own_checks.insert(2, Verdict::Green);
    let yielded_at = (7..3000).find(|t| matches!(step(&mut st, &mut hub, &lim, *t).unwrap(), Did::Yielded(..)));
    assert_eq!(yielded_at, Some(306), "the pull request is asked about again exactly after 300s, not 301");
}
