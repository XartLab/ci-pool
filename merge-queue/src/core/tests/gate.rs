//! Tests of the `gate` concern of the queue: see `core/gate.rs`.
use super::*;

#[test]
fn one_slot_limits_both_green_freezes_and_waiting_requirements() {
    for frozen in [true, false] {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
        let lim = Limits { told: 1, ..LIM };
        assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![1, 2]));
        if frozen {
            hub.frozen = Some("frozen: release".into());
        } else {
            hub.merge_held.extend([1, 2].map(|n| (n, ("waiting for checks".into(), true))));
        }
        for t in 2..=3 {
            let did = step(&mut st, &mut hub, &lim, t).unwrap();
            assert!(matches!(did, Did::Frozen(_) | Did::Held(_)));
            assert_eq!(hub.status_attempts, &([1, 2][..t as usize - 1]));
            assert_eq!(st.telling.left, 0);
        }
    }
}

#[test]
fn a_retained_member_and_new_freezes_take_turns_in_one_order() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    let lim = Limits { told: 1, ..LIM };
    step(&mut st, &mut hub, &lim, 1).unwrap();
    hub.ready.extend(2..=10);
    hub.rules = rules::rules_for(&toml::from_str("[[freeze]]\nreason='audit'").unwrap(), &rules::Book::default(), "o/r", "main").unwrap();
    step(&mut st, &mut hub, &lim, 2).unwrap();
    assert_eq!(hub.status_attempts, [1]);
    step(&mut st, &mut hub, &lim, 3).unwrap();
    assert_eq!(hub.status_attempts, [1, 2]);
}

#[test]
fn only_pull_requests_with_green_checks_enter() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.own_checks.insert(1, Verdict::Pending);
    hub.own_checks.insert(3, Verdict::Red);
    drain(&mut st, &mut hub);
    assert_eq!((hub.tested.clone(), hub.base.clone()), (vec![vec![2]], vec![2]));
    assert!(hub.ejected.is_empty());
}

#[test]
fn a_conflicting_pull_request_is_ejected_and_the_rest_go_on() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.conflicts.insert(2);
    drain(&mut st, &mut hub);
    assert_eq!(hub.base, vec![1, 3]);
    assert_eq!(hub.ejected.len(), 1);
    assert!(hub.ejected[0].0 == 2 && hub.ejected[0].1.contains("conflict"));
}

#[test]
fn a_pull_request_that_lost_its_label_drops_out_of_a_pending_half() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.bad.insert(4);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert!(matches!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Split(..)));
    hub.ready.retain(|n| *n != 2);
    drain(&mut st, &mut hub);
    assert_eq!(hub.base, vec![1, 3]);
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![4]);
}

#[test]
fn a_pull_request_unlabelled_during_the_test_does_not_land() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    let tip = st.cur.as_ref().unwrap().tip.clone();
    hub.ready.retain(|n| *n != 2);
    // CI is green on the batch that still holds #2: it must not land.
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![1, 3], vec![2]));
    assert_eq!((hub.base.clone(), hub.called_off.clone()), (vec![], vec![tip]));
    drain(&mut st, &mut hub);
    assert_eq!(hub.base, vec![1, 3]);
    assert_eq!(hub.tested, vec![vec![1, 2, 3], vec![1, 3]]);
    assert!(hub.ejected.is_empty());
}

#[test]
fn a_commit_pushed_during_the_test_takes_the_old_one_out_of_the_batch() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.pushed.insert(2);
    hub.own_checks.insert(2, Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![1], vec![2]));
    drain(&mut st, &mut hub);
    // #1 lands alone; #2 waits for the checks of its new commit and keeps its label.
    assert_eq!((hub.base.clone(), hub.ejected.len()), (vec![1], 0));
    hub.own_checks.insert(2, Verdict::Green);
    drain(&mut st, &mut hub);
    assert_eq!(hub.base, vec![1, 2]);
}

#[test]
fn a_batch_whose_every_pull_request_left_is_dropped() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ready.clear();
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![], vec![1]));
    assert!(st.cur.is_none() && st.pending.is_empty() && hub.base.is_empty());
}

#[test]
fn a_new_commit_in_a_waiting_half_needs_its_own_checks_again() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.bad.insert(1);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert!(matches!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Split(..)));
    // #4 waits in the second half and gets a commit whose checks have not run yet.
    hub.pushed.insert(4);
    hub.own_checks.insert(4, Verdict::Pending);
    drain(&mut st, &mut hub);
    assert_eq!(hub.base, vec![2, 3]);
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![1]);
}

#[test]
fn a_held_pull_request_stays_out_while_the_others_land() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.held.insert(2, "review required".into());
    let log = drain(&mut st, &mut hub);
    assert_eq!(log, vec![Did::Started(vec![1, 3]), Did::Merged(vec![1, 3])]);
    assert_eq!(hub.base, vec![1, 3]);
}

#[test]
fn when_everything_is_held_the_queue_says_why_instead_of_idling() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[7]));
    hub.held.insert(7, "changes requested".into());
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Held(vec![(7, "changes requested".into())]));
    assert!(hub.tested.is_empty());
}

#[test]
fn a_held_pull_request_that_loses_its_label_is_told_so() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[5]));
    hub.held.insert(5, "review required".into());
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ready.clear();
    step(&mut st, &mut hub, &LIM, 1).unwrap();
    assert_eq!(hub.shown.last().unwrap(), &(5, "pending".to_string(), "not in the merge queue".to_string()));
}

#[test]
fn a_frozen_repository_tests_but_lands_nothing_until_it_thaws() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.frozen = Some("frozen by #9".into());
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    for t in 1..4 {
        assert_eq!(step(&mut st, &mut hub, &LIM, t).unwrap(), Did::Frozen("frozen by #9".into()));
    }
    assert_eq!(hub.tested, vec![vec![1, 2]], "the test is not held back, and is not made twice");
    assert!(hub.base.is_empty());
    assert_eq!(hub.shown.len(), 2, "each pull request is told once");
    hub.frozen = None;
    assert_eq!(drain(&mut st, &mut hub), vec![Did::Merged(vec![1, 2])]);
    assert_eq!(hub.tested.len(), 1);
}

#[test]
fn a_batch_that_went_green_waits_for_the_thaw_before_landing() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    hub.frozen = Some("frozen by #9".into());
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Frozen("frozen by #9".into()));
    assert!(hub.base.is_empty());
    hub.frozen = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Merged(vec![1]));
}

#[test]
fn a_batch_held_by_a_freeze_says_why_once_and_ends_with_merged() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.frozen = Some("frozen by #9".into());
    for t in 1..4 {
        assert_eq!(step(&mut st, &mut hub, &LIM, t).unwrap(), Did::Frozen("frozen by #9".into()));
    }
    let p = |n: u64, t: &str| (n, "pending".to_string(), t.to_string());
    assert_eq!(hub.shown, vec![p(1, "frozen by #9"), p(2, "frozen by #9")]);
    hub.frozen = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, 4).unwrap(), Did::Merged(vec![1, 2]));
    assert_eq!(hub.shown[2..], [p(1, "in the merge queue"), p(2, "in the merge queue"), (1, "success".into(), "merged by the queue".into()), (2, "success".into(), "merged by the queue".into())]);
    assert!(st.shown.is_empty());
    // Nothing overwrites "merged" afterwards.
    step(&mut st, &mut hub, &LIM, 5).unwrap();
    assert_eq!(hub.shown.len(), 6);
}

#[test]
fn a_freeze_and_a_review_hold_use_the_same_words_without_touching_each_other() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 3]));
    hub.held.insert(3, "review required".into());
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    hub.frozen = Some("frozen by #9".into());
    step(&mut st, &mut hub, &LIM, 1).unwrap();
    step(&mut st, &mut hub, &LIM, 2).unwrap();
    hub.frozen = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, 3).unwrap(), Did::Merged(vec![1]));
    step(&mut st, &mut hub, &LIM, 4).unwrap();
    let of = |n: u64| hub.shown.iter().filter(|s| s.0 == n).map(|s| s.2.as_str()).collect::<Vec<_>>();
    assert_eq!(of(3), vec!["review required"]);
    assert_eq!(of(1), vec!["frozen by #9", "in the merge queue", "merged by the queue"]);
    assert_eq!(st.shown.keys().copied().collect::<Vec<_>>(), vec![3]);
}

#[test]
fn a_review_taken_back_during_the_test_keeps_the_batch_from_landing() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    let tip = st.cur.as_ref().unwrap().tip.clone();
    hub.held.insert(2, "changes requested".into());
    // CI is green on the batch that still holds #2: it must not land, and #2 is told why.
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![1, 3], vec![2]));
    assert_eq!((hub.base.clone(), hub.called_off.clone()), (vec![], vec![tip]));
    assert_eq!(hub.shown, vec![(2, "pending".to_string(), "changes requested".to_string())]);
    drain(&mut st, &mut hub);
    assert_eq!(hub.base, vec![1, 3]);
    assert_eq!(hub.tested, vec![vec![1, 2, 3], vec![1, 3]]);
    assert!(hub.ejected.is_empty());
    assert_eq!(hub.shown.iter().filter(|s| s.0 == 2).count(), 1);
}

#[test]
fn a_new_commit_on_a_held_pull_request_gets_the_reason_again() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[4]));
    hub.held.insert(4, "review required".into());
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    step(&mut st, &mut hub, &LIM, 1).unwrap();
    assert_eq!(hub.shown.len(), 1);
    hub.pushed.insert(4);
    step(&mut st, &mut hub, &LIM, 2).unwrap();
    step(&mut st, &mut hub, &LIM, 3).unwrap();
    assert_eq!(hub.shown, vec![(4, "pending".to_string(), "review required".to_string()); 2]);
    assert_eq!(st.shown[&4], ("n4".to_string(), "review required".to_string()));
}

#[test]
fn a_dependency_that_cannot_be_read_or_was_closed_unmerged_holds_with_the_reason() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[5]));
    hub.deps.insert(5, vec![(Dep { repo: Some("o/x".into()), number: 1 }, Found::Unreadable("404".into()))]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Held(vec![(5, "waits for o/x#1 (cannot be read: 404)".into())]));
    hub.deps.insert(5, vec![(dep(6), Found::ClosedUnmerged)]);
    let Did::Held(h) = step(&mut st, &mut hub, &LIM, 1).unwrap() else { panic!("not held") };
    assert!(h[0].1.contains("#6 (closed without merging"), "{h:?}");
    assert!(hub.tested.is_empty());
}

#[test]
fn pull_requests_that_wait_for_each_other_are_told_it_is_a_cycle() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.deps.insert(1, vec![(dep(2), Found::Open)]);
    hub.deps.insert(2, vec![(dep(1), Found::Open)]);
    let Did::Held(h) = step(&mut st, &mut hub, &LIM, 0).unwrap() else { panic!("not held") };
    assert_eq!(h.iter().map(|x| x.0).collect::<Vec<_>>(), vec![1, 2]);
    assert!(h[0].1.starts_with("Depends-On cycle #1 -> #2 -> #1"), "{h:?}");
    assert!(h[1].1.starts_with("Depends-On cycle #2 -> #1 -> #2"), "{h:?}");
}

#[test]
fn a_pull_request_depending_on_itself_is_held_with_that_reason() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[8]));
    hub.deps.insert(8, vec![(dep(8), Found::Open)]);
    let Did::Held(h) = step(&mut st, &mut hub, &LIM, 0).unwrap() else { panic!("not held") };
    assert!(h[0].1.contains("itself"), "{h:?}");
}

#[test]
fn a_dependency_hold_replaces_the_review_hold_of_the_same_pull_request() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[7]));
    hub.held.insert(7, "review required".into());
    hub.deps.insert(7, vec![(dep(1), Found::Open)]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Held(vec![(7, "waits for #1".into())]));
}

#[test]
fn a_depends_on_line_added_while_the_batch_is_tested_keeps_that_pull_request_from_landing() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    hub.deps.insert(2, vec![(dep(40), Found::Open)]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![1, 3], vec![2]));
    assert_eq!(hub.shown, vec![(2, "pending".to_string(), "waits for #40".to_string())]);
    drain(&mut st, &mut hub);
    assert_eq!(hub.base, vec![1, 3]);
}

#[test]
fn a_dependency_reopened_while_the_batch_is_tested_keeps_it_from_landing() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.deps.insert(1, vec![(dep(40), Found::Done)]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.deps.insert(1, vec![(dep(40), Found::Open)]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![2], vec![1]));
    assert!(hub.base.is_empty());
}

#[test]
fn a_pull_request_that_conflicts_only_with_an_earlier_one_waits() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.conflicts.insert(2);
    hub.only_with_earlier.insert(2);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 3]));
    assert!(hub.ejected.is_empty());
    assert!(hub.shown.iter().any(|(n, _, w)| *n == 2 && w.contains("waiting for that one")));
    // Once the batch has landed and the conflict is gone, it is built and tested in its turn.
    hub.conflicts.clear();
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![1, 3]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Started(vec![2]));
}

#[test]
fn a_pull_request_that_conflicts_with_the_base_is_taken_out() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.conflicts.insert(2);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(hub.ejected.len(), 1);
    assert_eq!(hub.ejected[0].0, 2);
    assert!(hub.ejected[0].1.contains("base branch"));
}

#[test]
fn a_failed_conflict_probe_leaves_the_state_and_ejects_nobody() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.conflicts.insert(2);
    hub.conflicts.insert(3);
    hub.probe_fails = true;
    let before = st.clone();
    assert!(step(&mut st, &mut hub, &LIM, 0).is_err());
    assert_eq!(st, before);
    assert!(hub.ejected.is_empty());
}

#[test]
fn a_member_that_no_longer_meets_a_landing_requirement_is_left_out_and_the_batch_is_built_again() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    hub.merge_held.insert(2, ("2 more approval(s) needed".into(), false));
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![1, 3], vec![2]));
    assert_eq!(hub.ejected, vec![(2, "2 more approval(s) needed".to_string())], "#2 is out with the reason");
    assert!(st.cur.is_none() && st.pending.front().map(|p| &p.prs) == Some(&vec![1, 3]), "the others keep their place");
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Started(vec![1, 3]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 3).unwrap(), Did::Merged(vec![1, 3]));
    assert_eq!(hub.base, vec![1, 3]);
}

#[test]
fn a_check_that_has_not_reported_holds_the_batch_only_until_the_ci_time_limit() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.merge_held.insert(2, ("check `lint` has not reported yet".into(), true));
    for t in [1, 100, 3601] {
        poll(&mut st, &mut hub, &LIM, t);
        assert_eq!(step(&mut st, &mut hub, &LIM, t).unwrap(), Did::Held(vec![(2, "check `lint` has not reported yet".into())]));
    }
    assert!(hub.base.is_empty() && hub.ejected.is_empty() && st.cur.is_some());
    assert_eq!(hub.shown.iter().filter(|s| s.0 == 2).count(), 1, "#2 is told once: {:?}", hub.shown.iter().take(4).collect::<Vec<_>>());
    assert_eq!(hub.merge_asked.last(), Some(&Some("c[1, 2]".to_string())), "a tested batch is asked with its tested commit");
    // The wait counts from when it was first found waiting (t = 1), not from the start of the test.
    assert_eq!(step(&mut st, &mut hub, &LIM, 3602).unwrap(), Did::CalledOff(vec![1], vec![2]));
    assert!(hub.ejected[0].1.contains("lint") && hub.ejected[0].1.contains("CI time limit"), "{:?}", hub.ejected);
    assert!(st.wait_since.is_empty());
    assert_eq!(step(&mut st, &mut hub, &LIM, 3603).unwrap(), Did::Started(vec![1]));
}

#[test]
fn a_landing_without_a_test_asks_the_gate_too() {
    // #1 is up to date and green, so it would land untested.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.up_to_date.insert(1, vec![]);
    hub.merge_held.insert(1, ("label `hold` keeps it out: remove it".into(), false));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::CalledOff(vec![], vec![1]));
    assert!(hub.base.is_empty(), "nothing landed");
    assert_eq!(hub.merge_asked, vec![Some("h1".to_string())], "asked on the commit that proved the tree green (here its own head)");
    assert_eq!(hub.ejected.len(), 1);
    // A waiting one waits like the tested path does, bounded by the same limit.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.up_to_date.insert(1, vec![]);
    hub.merge_held.insert(1, ("check `lint` has not reported yet".into(), true));
    assert!(matches!(step(&mut st, &mut hub, &LIM, 10).unwrap(), Did::Held(_)));
    poll(&mut st, &mut hub, &LIM, 3610);
    assert!(matches!(step(&mut st, &mut hub, &LIM, 3610).unwrap(), Did::Held(_)));
    assert!(hub.ejected.is_empty() && hub.base.is_empty());
    assert_eq!(step(&mut st, &mut hub, &LIM, 3611).unwrap(), Did::CalledOff(vec![], vec![1]));
    assert!(hub.ejected[0].1.contains("CI time limit"));
    // And content known green from the test branch is asked as well.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    step(&mut st, &mut hub, &LIM, 1).unwrap();
    hub.base = vec![];
    hub.merge_held.insert(1, ("no".into(), false));
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::CalledOff(vec![], vec![1]));
    assert!(hub.base.is_empty());
    assert_eq!(hub.merge_asked.last(), Some(&Some("c[1]".to_string())), "the checks are judged on the commit whose test proved the tree green, not on the head");
}

#[test]
fn a_freeze_stops_a_landing_without_a_test_too() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.up_to_date.insert(1, vec![]);
    hub.frozen = Some("release freeze".into());
    // A freeze holds back landing only: the pull request that would land untested is tested instead,
    // and nothing moves the base while the freeze stands.
    let did = step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert!(matches!(did, Did::Started(_)), "{did:?}");
    assert!(hub.base.is_empty());
}

#[test]
fn a_member_that_waits_for_a_moment_leaves_the_batch_but_not_the_queue_and_is_not_bounded_by_the_ci_limit() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.merge_held.insert(2, ("`Merge-After`: may land after 2026-12-24 09:00 UTC".into(), true));
    hub.merge_timed.insert(2);
    // Far past the CI limit: it is still not ejected, the rest goes on without it.
    assert_eq!(step(&mut st, &mut hub, &LIM, 100_000).unwrap(), Did::CalledOff(vec![1], vec![2]));
    assert!(hub.ejected.is_empty(), "its label stays: {:?}", hub.ejected);
    assert!(hub.shown.iter().any(|s| s.0 == 2 && s.2.contains("may land after")), "it is told what it waits for");
    assert!(st.pending.front().map(|p| &p.prs) == Some(&vec![1]) && st.wait_since.is_empty());
}

#[test]
fn something_that_could_not_be_read_waits_longer_than_a_check_and_then_leaves_the_batch_without_being_ejected() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.merge_held.insert(2, ("the pull request itself could not be read from GitHub".into(), true));
    hub.merge_unread.insert(2);
    assert!(matches!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Held(_)), "it waits");
    // Past the CI limit, a check would be ejected; a read that failed is not.
    poll(&mut st, &mut hub, &LIM, 2 + super::super::gate::wait_limit(&LIM));
    assert!(matches!(step(&mut st, &mut hub, &LIM, 2 + super::super::gate::wait_limit(&LIM)).unwrap(), Did::Held(_)));
    assert!(hub.ejected.is_empty());
    poll(&mut st, &mut hub, &LIM, 1 + super::super::gate::wait_limit(&LIM) * 4 + 1);
    assert_eq!(step(&mut st, &mut hub, &LIM, 1 + super::super::gate::wait_limit(&LIM) * 4 + 1).unwrap(), Did::CalledOff(vec![1], vec![2]), "after a longer limit it leaves the batch");
    assert!(hub.ejected.is_empty(), "and keeps its label: {:?}", hub.ejected);
}

#[test]
fn a_member_whose_head_cannot_show_a_land_check_is_tested_instead_of_landing_untested_and_never_ejected() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.up_to_date.insert(1, vec![]);
    hub.skip_blocked.insert(1);
    let did = step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert!(matches!(did, Did::Started(_)), "a test is started: {did:?}");
    assert!(hub.base.is_empty() && hub.ejected.is_empty(), "nothing landed, nobody ejected");
    assert!(hub.shown.iter().any(|s| s.0 == 1 && s.2.contains("reported only on tested commits")), "said plainly: {:?}", hub.shown);
}

#[test]
fn time_the_queue_knew_it_could_not_look_does_not_count_against_the_members() {
    // CI is still pending; the reads fail from t=3000 to t=3700 (steps at 3300 and 3700 end in an error).
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Pending);
    poll(&mut st, &mut hub, &LIM, 3001);
    hub.fail_runs = true;
    assert!(step(&mut st, &mut hub, &LIM, 3300).is_err() && step(&mut st, &mut hub, &LIM, 3700).is_err());
    hub.fail_runs = false;
    assert_eq!(step(&mut st, &mut hub, &LIM, 3730).unwrap(), Did::Waiting(vec![1]), "the first good look after a blind stretch is a look, not a verdict");
    assert!(hub.ejected.is_empty());
    // The limit runs on only over the time it could look: about 3000 s of 3600 were, some 600 s remain.
    poll(&mut st, &mut hub, &LIM, 3730 + 540);
    assert!(hub.ejected.is_empty() && st.cur.is_some(), "still within the seen time");
    poll(&mut st, &mut hub, &LIM, 3730 + 700);
    assert!(hub.ejected.is_empty(), "a test that did not finish takes nobody out: {:?}", hub.ejected);
    assert!(hub.shown.iter().any(|(n, _, w)| *n == 1 && w.contains("in time") && w.contains("nobody is taken out")), "{:?}", hub.shown);
}

#[test]
fn failed_steps_for_700_seconds_cost_the_batch_nothing() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Pending);
    step(&mut st, &mut hub, &LIM, 30).unwrap();
    hub.fail_runs = true;
    for t in [60, 90, 3000, 3500] {
        assert!(step(&mut st, &mut hub, &LIM, t).is_err());
    }
    hub.fail_runs = false;
    assert_eq!(step(&mut st, &mut hub, &LIM, 3700).unwrap(), Did::Waiting(vec![1]), "3 670 s of failed reads are not 3 600 s of waiting");
    assert_eq!(st.cur.as_ref().map(|b| b.started), Some(3670), "shifted by the whole stretch, once");
}

#[test]
fn a_restart_after_two_hours_down_with_a_batch_in_flight_looks_before_it_judges() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Pending);
    step(&mut st, &mut hub, &LIM, 30).unwrap();
    let mut st = serde_json::from_str::<State>(&serde_json::to_string(&st).unwrap()).unwrap();
    assert_eq!(step(&mut st, &mut hub, &LIM, 30 + 7200).unwrap(), Did::Waiting(vec![1]));
    assert!(hub.ejected.is_empty());
}

#[test]
fn a_green_or_a_red_that_arrived_while_the_queue_could_not_look_is_taken_at_once() {
    for (ci, green) in [(Verdict::Green, true), (Verdict::Red, false)] {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
        step(&mut st, &mut hub, &LIM, 0).unwrap();
        hub.ci = Some(Verdict::Pending);
        step(&mut st, &mut hub, &LIM, 30).unwrap();
        hub.fail_runs = true;
        assert!(step(&mut st, &mut hub, &LIM, 4000).is_err());
        hub.fail_runs = false;
        hub.ci = Some(ci);
        let did = step(&mut st, &mut hub, &LIM, 9000).unwrap();
        if green {
            assert!(matches!(did, Did::Merged(_)), "{did:?}");
        } else {
            assert!(matches!(did, Did::Ejected(1, ref w) if w.contains("CI failed")), "{did:?}");
        }
    }
}

#[test]
fn a_wait_for_a_check_does_not_run_out_while_the_rate_limit_held_the_queue_back() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.merge_held.insert(2, ("check `lint` has not reported yet".into(), true));
    poll(&mut st, &mut hub, &LIM, 3000);
    assert!(matches!(step(&mut st, &mut hub, &LIM, 3000).unwrap(), Did::Held(_)));
    // A step the stop held back ends well but was no look: 3000 to 3700 is blind.
    hub.stopped = Some("waiting for GitHub's rate limit".into());
    assert!(matches!(step(&mut st, &mut hub, &LIM, 3500).unwrap(), Did::Held(_)));
    hub.stopped = None;
    assert!(matches!(step(&mut st, &mut hub, &LIM, 3700).unwrap(), Did::Held(_)));
    assert!(hub.ejected.is_empty() && st.cur.is_some());
}

#[test]
fn a_slow_but_working_pass_is_not_a_blind_one() {
    // Good look after good look, however far apart: a CI that does not finish is told so (and nobody is taken out) at the limit plus at most one gap.
    for gap in [60u64, 119, 121, 150, 300, 1000] {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
        step(&mut st, &mut hub, &LIM, 0).unwrap();
        hub.ci = Some(Verdict::Pending);
        let (mut t, mut ended) = (0, None);
        while ended.is_none() && t < 20_000 {
            t += gap;
            if matches!(step(&mut st, &mut hub, &LIM, t).unwrap(), Did::Held(..) | Did::Split(..)) {
                ended = Some(t);
            }
        }
        let t = ended.unwrap_or(u64::MAX);
        assert!(t > LIM.timeout_secs && t <= LIM.timeout_secs + gap, "gap {gap}: ended at {t}");
    }
}

#[test]
fn only_the_stretches_from_a_good_look_to_the_next_good_look_around_a_failure_count_as_blind() {
    // good 0, failed 100, good 200, good 300, failed 400, failed 500, good 600:
    // blind 0..200 and 300..600 (the stretches around the failures), 200..300 is not.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Pending);
    step(&mut st, &mut hub, &LIM, 10).unwrap();
    let started = |st: &State| st.cur.as_ref().map(|b| b.started).unwrap();
    hub.fail_runs = true;
    assert!(step(&mut st, &mut hub, &LIM, 100).is_err());
    hub.fail_runs = false;
    step(&mut st, &mut hub, &LIM, 200).unwrap();
    assert_eq!(started(&st), 190, "10 to 200 was blind");
    step(&mut st, &mut hub, &LIM, 300).unwrap();
    assert_eq!(started(&st), 190, "good to good: nothing");
    hub.fail_runs = true;
    assert!(step(&mut st, &mut hub, &LIM, 400).is_err() && step(&mut st, &mut hub, &LIM, 500).is_err());
    hub.fail_runs = false;
    step(&mut st, &mut hub, &LIM, 600).unwrap();
    assert_eq!(started(&st), 490, "300 to 600 was blind, counted once");
}

#[test]
fn a_clock_that_goes_backwards_moves_nothing() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 1000).unwrap();
    hub.ci = Some(Verdict::Pending);
    step(&mut st, &mut hub, &LIM, 1030).unwrap();
    hub.fail_runs = true;
    assert!(step(&mut st, &mut hub, &LIM, 500).is_err());
    hub.fail_runs = false;
    let before = st.cur.as_ref().map(|b| b.started);
    assert!(step(&mut st, &mut hub, &LIM, 400).is_ok());
    assert_eq!(st.cur.as_ref().map(|b| b.started), before);
}

#[test]
fn a_member_whose_checks_could_not_be_read_leaves_the_queue_the_third_time() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.merge_held.insert(2, ("the checks of the tested commit could not be read from GitHub".into(), true));
    hub.merge_unread.insert(2);
    let (mut t, mut leaves) = (0, 0);
    while t < 200_000 && hub.ejected.is_empty() {
        t += 30;
        if let Did::CalledOff(_, gone) = step(&mut st, &mut hub, &LIM, t).unwrap() {
            if gone == vec![2] {
                leaves += 1;
            }
        }
    }
    assert_eq!(leaves, 3, "it left a batch with its label twice and the third time the queue");
    assert!(matches!(hub.ejected.as_slice(), [(2, w)] if w.contains("3 times") && w.contains("push a commit")), "{:?}", hub.ejected);
}

#[test]
fn a_step_works_on_the_list_it_is_given_and_never_asks_for_one() {
    // Idle, starting a batch, and rechecking a batch under test: none of them reads the list
    // again, so a pass costs the one read the loop made (issue 90).
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let list = vec![Pr { number: 1, head_sha: "h1".into() }, Pr { number: 2, head_sha: "h2".into() }];
    assert_eq!(step_on(&mut st, &mut hub, &LIM, 0, &[]).unwrap(), Did::Idle);
    assert_eq!(step_on(&mut st, &mut hub, &LIM, 1, &list).unwrap(), Did::Started(vec![1, 2]));
    hub.ci = Some(Verdict::Pending);
    assert!(matches!(step_on(&mut st, &mut hub, &LIM, 2, &list).unwrap(), Did::Waiting(_)));
    // What the list says decides: pull request 2 is gone from it, so the batch is called off.
    assert_eq!(step_on(&mut st, &mut hub, &LIM, 3, &list[..1]).unwrap(), Did::CalledOff(vec![1], vec![2]));
    assert_eq!(hub.ready_calls, 0);
}

/// What a step writes to tell pull requests something is bounded by the pass's one budget (`Limits::told`, the number
/// the pass over what each pull request shows uses as well): a freeze over a queue of hundreds is hundreds of
/// writes otherwise. The rest are told in the steps that follow, and nobody is told twice.
#[test]
fn a_step_tells_at_most_the_budget_of_the_pass_and_the_rest_in_the_steps_after() {
    // A freeze stops landing only: the first pull request is tested (and still under test), and all of them
    // are told they wait, as many in a step as the budget lets.
    let all: Vec<u64> = (1..=50).collect();
    let lim = Limits { batch_max: 1, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&all));
    hub.frozen = Some("frozen by #99".into());
    hub.ci = Some(Verdict::Pending);
    let mut told = Vec::new();
    for t in 0..5 {
        step(&mut st, &mut hub, &lim, t).unwrap();
        told.push(hub.shown.len());
    }
    assert_eq!(told, vec![lim.told, 2 * lim.told, 50, 50, 50], "{told:?}");
    let mut who: Vec<u64> = hub.shown.iter().map(|s| s.0).collect();
    who.sort_unstable();
    assert_eq!(who, all, "everyone once");
    // Taking the words back is a write each too: bounded the same way.
    hub.frozen = None;
    hub.shown.clear();
    step(&mut st, &mut hub, &lim, 10).unwrap();
    assert!(hub.shown.len() <= lim.told + 1, "{} writes in one step after the thaw", hub.shown.len());
    for t in 11..16 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert!(st.shown.keys().all(|n| *n == 1), "all of them but the one under test (the landing takes its words back) are told they are in the queue again: {:?}", st.shown.keys().collect::<Vec<_>>());
}

/// What a landing says to the members that wait for a requirement is told out of the same budget as everything
/// else a step says (`Limits::told`, `State::telling.left`): hundreds of members that wait are not hundreds of
/// writes in one go, and what the budget does not reach is told in the steps after, each once.
#[test]
fn the_members_a_landing_waits_for_are_told_out_of_the_one_budget_of_the_step() {
    let all: Vec<u64> = (1..=40).collect();
    let lim = Limits { batch_max: 40, told: 5, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&all));
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(all.clone()));
    for n in &all {
        hub.merge_held.insert(*n, (format!("check `lint` has not reported on #{n}"), true));
    }
    let mut told = Vec::new();
    for t in 1..=9 {
        assert!(matches!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Held(_)));
        told.push(hub.shown.iter().filter(|s| s.2.contains("lint")).count());
    }
    assert_eq!(told, vec![5, 10, 15, 20, 25, 30, 35, 40, 40], "as many in a step as the budget lets, nobody twice: {told:?}");
    assert!(hub.base.is_empty() && hub.ejected.is_empty(), "nothing landed, nobody was ejected for waiting");
}

#[test]
fn ready_needs_the_label_the_base_and_no_draft() {
    // The listing holds the pull requests that carry the queue's label, on any base, drafts included:
    // what a queue takes in is those on its base that are not drafts, in the order of their numbers.
    let p = |n: u64, base: &str, draft: bool| Labelled { number: n, head: format!("h{n}"), base: base.into(), draft, labels: vec!["ready-to-merge".into()], ..Labelled::default() };
    let all = vec![p(9, "main", false), p(3, "main", true), p(5, "release", false), p(2, "main", false)];
    assert_eq!(super::super::ready_on(&all, "main", "ready-to-merge"), vec![Pr { number: 2, head_sha: "h2".into() }, Pr { number: 9, head_sha: "h9".into() }]);
    assert_eq!(super::super::ready_on(&all, "release", "ready-to-merge"), vec![Pr { number: 5, head_sha: "h5".into() }]);
    assert!(super::super::ready_on(&all, "other", "ready-to-merge").is_empty());
}
