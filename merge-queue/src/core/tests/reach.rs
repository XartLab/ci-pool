//! What reaches the base is what was tested, as it lands (the seventh review, findings 1 to 10): the batch that is
//! tested, the members it is made of at the commits they had, the base it stands on, the scopes it touches and
//! what its members depend on are one thing, read again just before the base moves, and what is not that thing
//! does not land.
use super::combined::prepared;
use super::stack::chain;
use super::*;
use queue_settings::Mode;

fn shape(scopes: &[&str]) -> Shape {
    Shape { scopes: scopes.iter().map(|s| s.to_string()).collect(), ..Shape::default() }
}

fn dep(n: u64) -> Dep {
    Dep { repo: None, number: n }
}

/// Finding 1: with `skip_intermediate_results`, A (x and y) fails x; B and C are both built on A, B fixes x and
/// passes, C passes y only. C lands with A under it (B is not what C stands on), so B's pass covers nothing of what
/// A needs and A, which failed, must not reach the base.
#[test]
fn a_pass_beside_the_batch_that_lands_covers_nothing_of_what_failed_below_it_and_the_failed_one_never_lands() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    let lim = Limits { batch_max: 1, plan: Plan { parallel: 3, mode: Mode::Parallel, skip_intermediate: true, ..Plan::TODAY }, ..LIM };
    hub.shapes = BTreeMap::from([(1, shape(&["x", "y"])), (2, shape(&["x"])), (3, shape(&["y"]))]);
    for c in [&[1][..], &[1, 2], &[1, 3]] {
        hub.ci_for.insert(Fake::sha(c), Verdict::Pending);
    }
    for t in 0..3 {
        assert!(matches!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Started(_)));
    }
    assert_eq!(hub.built_on[1..], [Fake::sha(&[1]), Fake::sha(&[1])], "B and C both stand on A");
    hub.bad.insert(1);
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Red);
    hub.ci_for.insert(Fake::sha(&[1, 2]), Verdict::Green);
    hub.ci_for.insert(Fake::sha(&[1, 3]), Verdict::Green);
    for t in 3..8 {
        let _ = step(&mut st, &mut hub, &lim, t);
        assert!(!hub.base.contains(&1), "the failed batch reached the base: {:?}", hub.base);
    }
}

/// The same decision on the batches themselves, with every other arrangement of what stands on what.
#[test]
fn a_batch_lands_with_those_it_stands_on_only_and_a_batch_beside_it_is_not_asked_to_have_passed() {
    use super::super::speculate::{decide, Decision, Reading::*, View};
    let v = |root: bool, reading, scopes: &[&str], on: Option<usize>| View { root, reading, scopes: scopes.iter().map(|s| s.to_string()).collect(), on };
    // B (index 1) is still running beside C (index 2), which stands on A (index 0) as B does: A passed.
    assert_eq!(decide(&[v(true, Green, &["x"], None), v(false, Wait, &["x"], Some(0)), v(false, Green, &["y"], Some(0))], true), Decision::Land(2), "A and C land, B goes on");
    // A failed on x and y; B passes x and C passes y beside each other: neither alone covers A, and together they are not one landing.
    assert_eq!(decide(&[v(true, Red, &["x", "y"], None), v(false, Green, &["x"], Some(0)), v(false, Green, &["y"], Some(0))], true), Decision::Resolve(0));
    // Stacked on each other, the two passes do cover A and land with it.
    assert_eq!(decide(&[v(true, Red, &["x", "y"], None), v(false, Green, &["x"], Some(0)), v(false, Green, &["y"], Some(1))], true), Decision::Land(2));
}

/// A (x) is tested alone; a batch of `members` (built on the base beside it) is tested while A lands; the answer to what
/// the batch does then: the merge commit of it into the base that moved is made only when A and the batch share no scope.
fn lands_beside(members: &[(u64, Option<Shape>)], stacked: bool) -> (Did, Fake) {
    let (mut st, mut hub) = (State::default(), Fake::new(&[9]));
    let lim = Limits { batch_max: 2, plan: Plan { parallel: 2, mode: Mode::Isolated, ..Plan::TODAY }, ..LIM };
    hub.shapes = BTreeMap::from([(9, shape(&["x"]))]);
    let nums: Vec<u64> = members.iter().map(|(n, _)| *n).collect();
    for (n, s) in members {
        if let Some(s) = s {
            hub.shapes.insert(*n, s.clone());
        }
    }
    if stacked {
        chain(&mut hub, &nums);
        hub.propagated.insert(nums[0]);
    }
    hub.ci_for.insert(Fake::sha(&[9]), Verdict::Pending);
    hub.ci_for.insert(Fake::sha(&nums), Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![9]));
    hub.ready.extend(&nums);
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(nums.clone()));
    hub.ci_for.insert(Fake::sha(&[9]), Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![9]));
    hub.ci_for.insert(Fake::sha(&nums), Verdict::Green);
    let did = step(&mut st, &mut hub, &lim, 3).unwrap();
    (did, hub)
}

/// Finding 2: the pull request a stack brought into the batch (P, in x) is in no map of shapes; the batch built from
/// it and C (y) must not claim to touch y alone and be joined to a base that took in x.
#[test]
fn a_member_a_stack_brought_in_whose_scopes_are_not_known_makes_the_batch_say_nothing_and_it_is_built_again() {
    let (did, hub) = lands_beside(&[(1, None), (2, Some(shape(&["y"])))], true);
    assert_eq!(did, Did::Rebuild(vec![1, 2]), "{did:?}");
    assert!(hub.merged_into_base.is_empty());
}

/// Finding 3: a member that uploaded no scope (`{"scopes": []}`) touches what nobody can tell: a batch with it is
/// never joined to a base that moved.
#[test]
fn a_member_with_no_scope_at_all_makes_the_batch_say_nothing_and_it_is_built_again_on_a_base_that_moved() {
    let (did, hub) = lands_beside(&[(1, Some(shape(&[]))), (2, Some(shape(&["y"])))], false);
    assert_eq!(did, Did::Rebuild(vec![1, 2]), "{did:?}");
    assert!(hub.merged_into_base.is_empty());
}

/// And a batch whose members all say what they touch, beside what landed, is still joined (nothing was lost by the above).
#[test]
fn a_batch_whose_members_all_name_their_scopes_is_still_joined_to_a_base_that_moved_elsewhere() {
    let (did, hub) = lands_beside(&[(1, Some(shape(&["z"]))), (2, Some(shape(&["y"])))], false);
    assert_eq!(did, Did::Preparing(vec![1, 2]), "{did:?}");
    assert!(hub.merged_into_base.is_empty());
}

/// Finding 4: a join that was made while the queue was independent and merged by merge commits is not moved to when it has
/// gone serial in between (a reload with other settings): the decision is taken again from the settings as they are.
#[test]
fn a_prepared_join_is_not_moved_to_when_the_queue_has_gone_serial_since() {
    let (mut st, mut hub, lim) = prepared();
    let serial = Limits { plan: Plan { mode: Mode::Serial, ..lim.plan.clone() }, ..lim };
    assert_eq!(step(&mut st, &mut hub, &serial, 4).unwrap(), Did::Rebuild(vec![2]));
    assert!(st.prepared.is_none() && hub.merged_into_base.is_empty());
    assert_eq!(hub.base, vec![1], "the commit nobody tested together was not moved to");
}

#[test]
fn a_prepared_join_is_not_moved_to_when_the_method_no_longer_lands_merge_commits() {
    let (mut st, mut hub, lim) = prepared();
    let squash = Limits { plan: Plan { merge_commits: false, ..lim.plan.clone() }, ..lim };
    assert_eq!(step(&mut st, &mut hub, &squash, 4).unwrap(), Did::Rebuild(vec![2]));
    assert!(st.prepared.is_none() && hub.merged_into_base.is_empty());
    assert_eq!(hub.base, vec![1]);
}

/// Finding 4, the scopes: the join of two that were disjoint is not moved to when the scopes say now that they share one.
#[test]
fn a_prepared_join_is_not_moved_to_when_the_scopes_of_its_members_meet_what_landed_now() {
    let (mut st, mut hub, lim) = prepared();
    hub.shapes.insert(2, shape(&["web"]));
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Rebuild(vec![2]));
    assert!(st.prepared.is_none() && hub.merged_into_base.is_empty());
}

/// Finding 8: a `Depends-On:` line added to the description after the pull request was listed, and before the base moves
/// (the description is read from the listing, which GitHub's answer about the pull request corrects), is a dependency
/// the landing meets: at the move and, between the listing and the build, at the start.
#[test]
fn a_dependency_added_after_the_listing_is_met_by_the_landing_and_by_the_start() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.ci = Some(Verdict::Pending);
    hub.deps_late.insert(2, vec![(dep(77), Found::Open)]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]), "the member that depends on something open is left out");
    assert_eq!(hub.tested, vec![vec![1]], "only the member that depends on nothing was built and tested");
    assert!(hub.shown.iter().any(|(n, _, t)| *n == 2 && t.contains("77")), "{:?}", hub.shown);
}

#[test]
fn a_dependency_added_while_the_batch_was_tested_is_met_before_the_base_moves() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ci = None;
    hub.deps_late.insert(2, vec![(dep(77), Found::Open)]);
    let d = step(&mut st, &mut hub, &LIM, 1).unwrap();
    assert!(matches!(d, Did::CalledOff(ref kept, ref gone) if *kept == vec![1] && *gone == vec![2]), "{d:?}");
    assert!(hub.base.is_empty(), "{:?}", hub.base);
    assert!(hub.shown.iter().any(|(n, _, t)| *n == 2 && t.contains("77")), "{:?}", hub.shown);
}

/// Finding 9: a batch that needs no test of its own (its content was seen green) is landed on what was read before it
/// was built; a push or a label taken off while it was built is met by the last read, as for a tested one.
#[test]
fn a_batch_landed_without_a_test_is_read_again_just_before_the_base_moves() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.up_to_date.insert(1, vec![]);
    // The queue's label is taken off after the first read (the second of GitHub's answers about pull request 1).
    hub.fresh_late.insert(1, Now { open: true, base: "main".into(), head: "h1".into(), labels: vec!["bug".into()], ..Now::default() });
    hub.fresh_late_after = 1;
    let d = step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert!(matches!(d, Did::CalledOff(..)), "{d:?}");
    assert!(hub.base.is_empty() && hub.landed.is_empty(), "{:?}", hub.base);
}

/// Finding 10: while a landing that was made waits for the base to move to it, no other batch lands, not even one whose
/// content was seen green (it would move the base from under the merge).
#[test]
fn nothing_lands_without_a_test_while_a_landing_waits_for_its_move() {
    let (mut st, mut hub, lim) = prepared();
    hub.ready.push(3);
    hub.shapes.insert(3, shape(&["docs"]));
    // Its head holds the base as it is, and its own checks are green: the content needs no test.
    hub.up_to_date.insert(3, vec![1]);
    hub.ff_error = Some("502 Bad Gateway".into());
    let d = step(&mut st, &mut hub, &lim, 4).unwrap();
    assert_eq!(d, Did::Started(vec![3]), "it is tested like any other: nothing lands while the merge waits");
    assert!(st.prepared.is_some() && !hub.base.contains(&3), "a second landing went to the base while the first waited: {:?}", hub.base);
}
