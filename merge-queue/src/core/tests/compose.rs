//! Where the halves of the queue meet: the bounded pass that says which pull requests are looked at
//! (`batch::pick`) and the scopes that say which of those share a batch; the pause and the
//! settling of what already happened (`step`); the order of the looks before a test starts
//! (`batch::start`); and the pause, the freezes and the windows next to the priorities and the stacks
//! (`order`, `stack`).
use super::*;
use super::order::{files_rule, labelled, rule, urgent};
use super::stack::chain;
use crate::core::rules::{rules_for, Book, PauseRec};
use crate::core::{Owed, PICK_LOOK, PICK_ROTATE};
use crate::scopes::{FailedBatch, Picture, PrScopes};

const FROZEN_LABEL: &str = "[[freeze]]\nreason = \"audit\"\nlabels = [\"frozen\"]\n";

fn plain(name: &str) -> PrScopes {
    PrScopes { names: [name.to_string()].into(), barrier: false, waiting: None, why: None, outside: false }
}
fn barrier() -> PrScopes {
    PrScopes { names: Default::default(), barrier: true, waiting: None, why: None, outside: false }
}
fn waiting() -> PrScopes {
    PrScopes { names: Default::default(), barrier: false, waiting: Some("waiting for the scopes CI uploads for this commit".into()), why: None, outside: false }
}
fn paused(reason: &str) -> Rules {
    Rules { pause: Some(PauseRec { repo: None, base: None, reason: reason.into(), since: 1 }), ..Rules::default() }
}
fn frozen_rules() -> Rules {
    rules_for(&toml::from_str(FROZEN_LABEL).unwrap(), &Book::default(), "o/r", "main").unwrap()
}
fn frozen_facts(prs: impl Iterator<Item = u64>) -> BTreeMap<u64, Facts> {
    prs.map(|k| (k, Facts { base: "main".into(), author: "a".into(), labels: vec!["frozen".into()], ..Default::default() })).collect()
}
fn lim(max: usize) -> Limits {
    Limits { batch_max: max, skip_identical: false, ..LIM }
}

// ---------------------------------------------------------------- the bounded pass and the scopes

#[test]
fn a_thousand_queued_with_scopes_cost_a_bounded_pass_and_every_batch_honours_the_scopes() {
    let all: Vec<u64> = (1..=1000).collect();
    let barriers = [7u64, 333, 999];
    let waits = [2u64, 500];
    let mut hub = Fake::new(&all);
    hub.picture = Picture {
        by_pr: all
            .iter()
            .map(|n| (*n, if barriers.contains(n) { barrier() } else if waits.contains(n) { waiting() } else { plain(if n % 2 == 0 { "web" } else { "api" }) }))
            .collect(),
    };
    let (mut st, mut batches, mut worst) = (State::default(), Vec::new(), (0, 0));
    for t in 0..6000 {
        let (c, s) = (hub.asked_checks, hub.asked_scopes);
        let d = step(&mut st, &mut hub, &lim(4), t).unwrap();
        worst = (worst.0.max(hub.asked_checks - c), worst.1.max(hub.asked_scopes - s));
        match d {
            Did::Started(b) => batches.push(b),
            Did::Idle => break,
            _ => {}
        }
    }
    println!("1000 queued with scopes: {} batches; at most {} `checks` and {} scopes asked in one step (bound {})", batches.len(), worst.0, worst.1, 2 * PICK_LOOK);
    // Each pass asks about the pull requests it looks at, at most two windows of them, and not about a thousand.
    assert!(worst.0 <= 2 * PICK_LOOK && worst.1 <= PICK_LOOK + 4, "a pass asked {worst:?}");
    // A batch is a barrier alone with barriers or no barrier at all, never one that waits for its upload, at most four.
    for b in &batches {
        assert!(b.len() <= 4 && !b.iter().any(|n| waits.contains(n)), "{b:?}");
        assert!(b.iter().all(|n| barriers.contains(n)) || b.iter().all(|n| !barriers.contains(n)), "a barrier and others in one batch: {b:?}");
    }
    // Everything landed but what waits for its upload, which was looked at and left out each time.
    let left: Vec<u64> = hub.ready.iter().copied().filter(|n| !hub.base.contains(n)).collect();
    assert_eq!(left, waits.to_vec());
    assert!(batches.len() >= 249, "{} batches", batches.len());
}

#[test]
fn a_pull_request_the_scopes_leave_out_is_not_passed_over_and_goes_in_its_place_when_its_scope_frees() {
    let lim = lim(3);
    let (mut st, mut hub) = (State::default(), Fake::new(&(1..=12).collect::<Vec<u64>>()));
    hub.picture = Picture { by_pr: (1..=12).map(|n| (n, if n == 1 { waiting() } else { plain("web") })).collect() };
    let mut started = Vec::new();
    for t in 0..40 {
        match step(&mut st, &mut hub, &lim, t).unwrap() {
            Did::Started(b) => started.push(b),
            Did::Idle => break,
            _ => {}
        }
    }
    // Eleven others went in four batches, and #1 was left out of every one.
    assert_eq!(started.len(), 4, "{started:?}");
    assert!(started.iter().all(|b| !b.contains(&1)));
    assert_eq!(hub.ready.iter().filter(|n| !hub.base.contains(n)).collect::<Vec<_>>(), [&1]);
    // Nothing of it was recorded as a pull request found unfit, and no question about its checks was spent on it.
    assert!(st.passed_over.is_empty() && st.yielded.is_empty(), "{:?} {:?}", st.passed_over, st.yielded);
    assert!(!hub.checked.iter().any(|h| h == "h1"), "its checks were asked about: {:?}", hub.checked);
    // Pull requests that arrive behind it do not take its place: when its scope frees it goes first.
    hub.ready.extend([20, 21]);
    hub.picture.by_pr.extend([(20, plain("web")), (21, plain("web"))]);
    hub.picture.by_pr.insert(1, plain("web"));
    assert_eq!(step(&mut st, &mut hub, &lim, 50).unwrap(), Did::Started(vec![1, 20, 21]));
}

#[test]
fn a_pull_request_that_waits_for_its_scopes_does_not_make_a_held_back_batch_give_way_and_is_not_passed_over() {
    let lim = lim(1);
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.picture = Picture { by_pr: [(1, plain("web")), (2, waiting())].into() };
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Started(vec![1]));
    // A freeze holds the batch back whole while it is under test. #2 is green but cannot start a batch.
    hub.rules = frozen_rules();
    hub.facts = frozen_facts(1..=1);
    hub.ci = Some(Verdict::Pending);
    hub.going = true;
    for t in 6..12 {
        let d = step(&mut st, &mut hub, &lim, t).unwrap();
        assert!(!matches!(d, Did::Yielded(..)), "gave way to a pull request that cannot start a batch: {d:?}");
    }
    assert!(st.passed_over.is_empty(), "a pull request the scopes keep out is not one found unfit: {:?}", st.passed_over);
    assert!(!hub.checked.iter().any(|h| h == "h2"), "its checks were asked about: {:?}", hub.checked);
    // The moment its scopes are known it can go first, with no wait for a back-off.
    hub.picture.by_pr.insert(2, plain("web"));
    assert!(matches!(step(&mut st, &mut hub, &lim, 12).unwrap(), Did::Yielded(..)));
}

#[test]
fn a_held_back_pull_request_is_not_kept_waiting_by_one_that_cannot_start_a_batch() {
    // #1 is held back by a freeze, #2 is free and green but waits for its scopes: nothing can land now,
    // so #1 is tested ahead instead of the queue idling behind a pull request that cannot start.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.rules = frozen_rules();
    hub.facts = frozen_facts(1..=1);
    hub.picture = Picture { by_pr: [(1, plain("web")), (2, waiting())].into() };
    assert_eq!(step(&mut st, &mut hub, &LIM, 5).unwrap(), Did::Started(vec![1]));
}

#[test]
fn the_rotation_reaches_a_green_pull_request_far_behind_whatever_the_scopes_leave_out_in_front() {
    // Every pull request but #700 waits for its scopes. A pass in which nothing can start goes on in the
    // rotation, so #700 is found in the passes the rotation needs, and not later.
    let all: Vec<u64> = (1..=2000).collect();
    let mut hub = Fake::new(&all);
    hub.picture = Picture { by_pr: all.iter().map(|n| (*n, if *n == 700 { plain("web") } else { waiting() })).collect() };
    let (mut st, mut passes) = (State::default(), 0);
    loop {
        passes += 1;
        let c = hub.asked_checks;
        let d = step(&mut st, &mut hub, &LIM, passes).unwrap();
        assert!(hub.asked_checks - c <= PICK_LOOK, "a pass asked {} times", hub.asked_checks - c);
        if d == Did::Started(vec![700]) {
            break;
        }
        assert!(passes < 200, "700 was never found");
    }
    assert!(passes as usize <= 700usize.div_ceil(PICK_ROTATE) + 1, "{passes} passes");
}

// ---------------------------------------------------------------- a pause and what already happened

#[test]
fn a_pause_does_not_hold_the_settling_of_what_happened_but_builds_tests_and_lands_nothing() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    st.owed = vec!["c[7]".into()];
    hub.rules = paused("deploy");
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Paused("deploy".into()));
    // What the queue owed a batch that ended before is settled and gone from the state.
    assert_eq!((hub.settled.clone(), st.owed.clone()), (vec!["c[7]".to_string()], Vec::<String>::new()));
    // Nothing was built, tested or landed.
    assert!(hub.commits.is_empty() && hub.tested.is_empty() && hub.published.is_empty() && hub.base.is_empty());
    assert_eq!((hub.ff_calls, hub.start_calls), (0, 0));
}

#[test]
fn a_pause_that_calls_off_the_test_tells_the_hub_that_batch_has_ended_and_what_it_cannot_settle_stays_owed() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    let tip = st.cur.as_ref().unwrap().tip.clone();
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    hub.rules = paused("CI incident");
    hub.settle_fails = true;
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Paused("CI incident".into()));
    assert_eq!((hub.called_off.len(), hub.ended_tips.clone()), (1, vec![tip.clone()]));
    assert!(st.cur.is_none(), "the batch gave up the test branch");
    assert_eq!(st.owed, vec![tip.clone()], "a removal the hub could not do is kept in the state, over a restart");
    // It stays owed while the queue is paused, and is settled the moment the hub can, paused or not.
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Paused("CI incident".into()));
    assert_eq!(st.owed, vec![tip.clone()]);
    hub.settle_fails = false;
    assert_eq!(step(&mut st, &mut hub, &LIM, 3).unwrap(), Did::Paused("CI incident".into()));
    assert_eq!((st.owed.clone(), hub.settled.clone(), hub.notes.clone()), (Vec::<String>::new(), vec![tip], Vec::<String>::new()));
    assert!(hub.tested.len() == 1 && hub.base.is_empty(), "no new test and no landing under the pause");
}

#[test]
fn a_state_file_written_by_either_side_of_the_merge_loads_and_a_full_one_comes_back_as_it_was() {
    let full = State {
        trail: vec![FailedBatch { batch_pr_number: None, batch_pr_head_sha: "c[1, 2]".into(), checked_pull_requests: vec![1, 2] }],
        owed: vec!["c[3]".into()],
        yielded: [3u64].into(),
        passed_over: [(4u64, ("h4".to_string(), 99u64))].into(),
        rules_unread: 2,
        look_after: 7,
        held_look_after: 8,
        pending: [Part::of(vec![5u64, 6])].into(),
        ..State::default()
    };
    let v = serde_json::to_value(&full).unwrap();
    assert_eq!(serde_json::from_value::<State>(v.clone()).unwrap(), full);
    let without = |keys: &[&str]| {
        let mut v = v.clone();
        for k in keys {
            assert!(v.as_object_mut().unwrap().remove(*k).is_some(), "{k} is not a field of the state");
        }
        serde_json::from_value::<State>(v).unwrap()
    };
    // Written before scopes (the pause side): the trail and what is owed start empty, the rest is kept.
    let a = without(&["trail", "owed"]);
    assert_eq!((a.trail.is_empty(), a.owed.is_empty(), a.look_after, a.held_look_after, a.rules_unread, a.yielded.len(), a.passed_over.len()), (true, true, 7, 8, 2, 1, 1));
    // Written before the pause (the scopes side): what only this side keeps starts at nothing, the rest is kept.
    let b = without(&["yielded", "passed_over", "rules_unread", "look_after", "held_look_after"]);
    assert_eq!((b.trail.len(), b.owed.clone(), b.look_after, b.held_look_after, b.rules_unread, b.yielded.is_empty(), b.passed_over.is_empty()), (1, vec!["c[3]".to_string()], 0, 0, 0, true, true));
    // And one older than both.
    let c = without(&["trail", "owed", "yielded", "passed_over", "rules_unread", "look_after", "held_look_after"]);
    assert_eq!((c.pending.len(), c.trail.is_empty(), c.owed.is_empty(), c.look_after), (1, true, true, 0));
}

// ---------------------------------------------------------------- the order of the looks before a test starts

#[test]
fn a_pause_made_while_the_batch_was_built_is_seen_before_anything_is_published_for_it() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    // The first look, at the start of the batch, finds nothing; the second, after the build, finds a pause.
    hub.later = Some(Ok((paused("deploy"), 20)));
    hub.later_after = 1;
    assert_eq!(step(&mut st, &mut hub, &lim(4), 20).unwrap(), Did::Paused("deploy".into()));
    assert_eq!(hub.later_asked, 2, "one look before the build and one after it");
    assert_eq!(hub.commits.len(), 1, "the batch was built between the two looks: {:?}", hub.commits);
    assert!(hub.published.is_empty() && hub.notes.is_empty(), "nothing is published for a test that does not start");
    assert_eq!((hub.start_calls, hub.tested.len(), st.cur.is_none()), (0, 0, true));
}

#[test]
fn what_was_published_for_a_test_that_could_not_be_pushed_is_taken_back_and_the_next_step_publishes_it_again() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.start_fails = Some("push refused".into());
    assert_eq!(step(&mut st, &mut hub, &lim(4), 0).unwrap_err(), "push refused");
    let tip = hub.published[0].0.clone();
    assert_eq!((hub.published.len(), hub.start_calls), (1, 1), "it was published, then the push failed");
    assert_eq!(hub.ended_tips, vec![tip.clone()], "the queue says the batch has ended: nothing is under test");
    assert!(hub.notes.is_empty() && st.owed.is_empty() && st.cur.is_none(), "taken back at once");
    // When the hub cannot take it back it is owed, kept in the state, and settled by the next step
    // before the same batch is published again, so the new note is not the one removed.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.start_fails = Some("push refused".into());
    hub.settle_fails = true;
    assert!(step(&mut st, &mut hub, &lim(4), 0).is_err());
    assert_eq!((st.owed.clone(), hub.notes.clone()), (vec![tip.clone()], vec![tip.clone()]));
    hub.start_fails = None;
    hub.settle_fails = false;
    assert_eq!(step(&mut st, &mut hub, &lim(4), 1).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(hub.settled, vec![tip.clone()]);
    assert_eq!((st.owed.clone(), hub.notes.clone()), (Vec::<String>::new(), vec![tip]), "the removal came first and the note of the test now under way stands");
}

// ---------------------------------------------------------------- a pause, a freeze or a window next to priorities and stacks

#[test]
fn a_pause_pays_what_a_stack_is_owed_and_builds_tests_and_lands_nothing() {
    // #1 landed and #2, which stood on it, is owed a new base: the pointing did not go through.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2]);
    let lim = Limits { batch_max: 1, ..lim(1) };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    hub.retarget_err = Some("PATCH: 502 Bad Gateway".into());
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Merged(vec![1]));
    assert_eq!(st.retarget.len(), 1);
    // A pause, and GitHub answers again: the base is pointed, and that is all that happens.
    hub.retarget_err = None;
    hub.rules = paused("deploy");
    let (tested, base) = (hub.tested.clone(), hub.base.clone());
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Paused("deploy".into()));
    assert_eq!((hub.retargeted.clone(), st.retarget.is_empty()), (vec![(2, "main".to_string())], true));
    assert_eq!((hub.tested.clone(), hub.base.clone(), hub.ff_calls), (tested, base, 1));
    // The pause lifts and the queue goes on with #2, which entered before #3.
    hub.rules = Rules::default();
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Started(vec![2]));
}

#[test]
fn a_pause_takes_out_what_stands_on_a_pull_request_that_left_and_nothing_is_built_meanwhile() {
    // #1 left the queue and the stack above it, #2 and #3, is owed its taking out; #4 stands alone.
    let (mut st, mut hub) = (State::default(), Fake::new(&[2, 3, 4]));
    chain(&mut hub, &[1, 2, 3]);
    st.cascade.push(Owed { gone: 1, why: "merge conflict with the base branch".into(), tries: 0, last: String::new(), until: 0 });
    hub.rules = paused("deploy");
    assert_eq!(step(&mut st, &mut hub, &lim(4), 0).unwrap(), Did::Paused("deploy".into()));
    assert_eq!(hub.ejected.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![2, 3]);
    assert!(st.cascade.is_empty(), "paid: {:?}", st.cascade);
    assert!(hub.commits.is_empty() && hub.tested.is_empty() && hub.base.is_empty(), "nothing is built, tested or landed");
    // A debt that cannot be paid stays, with its back-off, and the pause is not what ends it.
    let (mut st, mut hub) = (State::default(), Fake::new(&[2, 3, 4]));
    chain(&mut hub, &[1, 2, 3]);
    st.cascade.push(Owed { gone: 1, why: "merge conflict with the base branch".into(), tries: 0, last: String::new(), until: 0 });
    hub.rules = paused("deploy");
    hub.eject_down.insert(2, "502".into());
    assert_eq!(step(&mut st, &mut hub, &lim(4), 0).unwrap(), Did::Paused("deploy".into()));
    assert_eq!((st.cascade.len(), st.cascade[0].tries, hub.ejected.is_empty()), (1, 1, true));
}

#[test]
fn a_pull_request_a_freeze_or_a_window_holds_back_does_not_stop_a_test_and_neither_does_one_standing_on_it() {
    let lim = Limits { batch_max: 2, ..urgent(true) };
    let started = || {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
        assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
        hub.ci = Some(Verdict::Pending);
        hub.rules = frozen_rules();
        (st, hub)
    };
    // #3 is urgent and held back: stopping the test for it would lose the CI time and land nothing sooner.
    let (mut st, mut hub) = started();
    hub.ready.push(3);
    labelled(&mut hub, &[(3, "urgent")]);
    hub.facts = frozen_facts(3..=3);
    assert_eq!(step(&mut st, &mut hub, &lim, 10).unwrap(), Did::Waiting(vec![1, 2]));
    assert!(hub.called_off.is_empty() && st.cur.is_some());
    // Once nothing holds it back, it does.
    hub.facts.clear();
    assert_eq!(step(&mut st, &mut hub, &lim, 20).unwrap(), Did::Preempted(vec![1, 2], vec![3], 20));
    // #4 is urgent and free, and stands on #3, which is held back: it could only go in with #3.
    let (mut st, mut hub) = started();
    hub.ready.extend([3, 4]);
    chain(&mut hub, &[3, 4]);
    labelled(&mut hub, &[(4, "urgent")]);
    hub.facts = frozen_facts(3..=3);
    assert_eq!(step(&mut st, &mut hub, &lim, 10).unwrap(), Did::Waiting(vec![1, 2]));
    assert!(hub.called_off.is_empty());
    hub.facts.clear();
    assert_eq!(step(&mut st, &mut hub, &lim, 20).unwrap(), Did::Preempted(vec![1, 2], vec![3, 4], 20));
}

#[test]
fn a_stack_standing_on_a_member_a_freeze_holds_back_waits_whole_and_does_not_keep_others_from_landing() {
    // #1 is held back, #2 stands on it and is free, #3 stands alone: #3 goes first, and the stack is
    // tested ahead from its bottom when nothing else can land.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2]);
    hub.rules = frozen_rules();
    hub.facts = frozen_facts(1..=1);
    assert_eq!(step(&mut st, &mut hub, &lim(4), 0).unwrap(), Did::Started(vec![3]));
    assert_eq!(step(&mut st, &mut hub, &lim(4), 1).unwrap(), Did::Merged(vec![3]));
    assert_eq!(step(&mut st, &mut hub, &lim(4), 2).unwrap(), Did::Started(vec![1]));
    // Green and held back: it waits, and #2 behind it cannot go first (it needs #1).
    assert!(matches!(step(&mut st, &mut hub, &lim(4), 3).unwrap(), Did::Frozen(_)));
    assert!(matches!(step(&mut st, &mut hub, &lim(4), 4).unwrap(), Did::Frozen(_)));
    assert_eq!((hub.tested.clone(), hub.base.clone()), (vec![vec![3], vec![1]], vec![3]));
    // The freeze lifts: #1 lands without a second test, and #2 follows, pointed at the base.
    hub.facts.clear();
    assert_eq!(step(&mut st, &mut hub, &lim(4), 5).unwrap(), Did::Merged(vec![1]));
    assert_eq!(hub.retargeted, vec![(2, "main".to_string())]);
}

#[test]
fn a_pass_looks_at_the_pull_requests_in_the_order_they_are_taken_and_its_rotation_follows_that_order() {
    // #99 is urgent, #10 to #20 are low and come last, and #15 is the only green one. The ten looked at
    // first are #99 and 1..=9; the rotation goes on from the last one it looked at, by its place in the
    // order and not by its number, so it gets to the low ones at the end instead of starting again.
    let lim = Limits { batch_max: 1, skip_identical: false, rules: vec![rule("urgent", "urgent", 3000, false), rule("later", "later", 1000, false)], ..LIM };
    let all: Vec<u64> = (1..=100).collect();
    let mut hub = Fake::new(&all);
    labelled(&mut hub, &[(99, "urgent")]);
    for n in 10..=20 {
        labelled(&mut hub, &[(n, "later")]);
    }
    for n in &all {
        hub.own_checks.insert(*n, if *n == 15 { Verdict::Green } else { Verdict::Pending });
    }
    let mut st = State::default();
    let mut found = 0;
    for pass in 1..=8u64 {
        let before = hub.checked.len();
        let d = step(&mut st, &mut hub, &lim, pass).unwrap();
        assert!(hub.checked.len() - before <= PICK_LOOK, "a pass asked {} times", hub.checked.len() - before);
        if pass == 1 {
            assert_eq!(&hub.checked[..3], &["h99".to_string(), "h1".to_string(), "h2".to_string()], "the urgent one is looked at first");
        }
        if d == Did::Started(vec![15]) {
            found = pass;
            break;
        }
    }
    assert_eq!(found, 5, "front 10, then 20 a pass: 21..=40, 41..=60, 61..=80, 81..=98 with 100 and 10, 11..=20");
}

#[test]
fn what_the_order_tells_of_unread_file_lists_spends_the_one_budget_of_writes_of_a_pass() {
    let lim = Limits { batch_max: 1, told: 5, rules: vec![files_rule(1000)], ..LIM };
    let all: Vec<u64> = (1..=12).collect();
    let (mut st, mut hub) = (State::default(), Fake::new(&all));
    for n in &all {
        hub.layout.unread.insert(*n, "it changes more than 3000 files, which is more than GitHub lists".into());
        hub.own_checks.insert(*n, Verdict::Pending);
    }
    let said = |hub: &Fake| hub.shown.iter().filter(|(_, _, t)| t.contains("3000 files")).count();
    for (t, total) in [(0, 5), (1, 10), (2, 12), (3, 12)] {
        step(&mut st, &mut hub, &lim, t).unwrap();
        assert_eq!(said(&hub), total, "after pass {t}");
    }
    // Each was told once, and a pause tells no one of this (it is not reached).
    let mut told: Vec<u64> = hub.shown.iter().filter(|(_, _, t)| t.contains("3000 files")).map(|(n, _, _)| *n).collect();
    told.sort_unstable();
    assert_eq!(told, all);
}
