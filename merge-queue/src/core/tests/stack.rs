//! Tests of the `stack` concern of the queue: see `core/stack.rs`.
use super::*;
use crate::stacks::{Member, Standing};

/// A chain: each number is based on the one before it, the first on the base branch.
pub(super) fn mv(from: &str, to: &str) -> Move {
    Move { from: from.into(), to: to.into() }
}

pub(super) fn chain(hub: &mut Fake, members: &[u64]) {
    hub.layout.stacks.root = "main".into();
    for (i, n) in members.iter().enumerate() {
        let base = if i == 0 { "main".to_string() } else { format!("b{}", members[i - 1]) };
        hub.layout.stacks.members.insert(*n, Member { number: *n, head_sha: format!("h{n}"), head_ref: format!("b{n}"), base_ref: base, standing: Standing::Open });
        if i > 0 {
            hub.layout.stacks.parent.insert(*n, members[i - 1]);
        }
    }
}

#[test]
fn a_whole_stack_is_tested_together_bottom_first_and_lands_in_one_move_of_the_base() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![1, 2, 3]));
    assert_eq!((hub.base.clone(), hub.ff_calls), (vec![1, 2, 3], 1));
    // Every member landed in that one move: there is nothing left to point at the base branch.
    assert!(hub.retargeted.is_empty() && st.retarget.is_empty(), "{:?}", hub.retargeted);
}

#[test]
fn a_stack_longer_than_the_batch_lands_over_consecutive_batches_bottom_first_and_what_landed_stays() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    let lim = Limits { batch_max: 2, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Merged(vec![1, 2]));
    // Only #3 is still open: #2 landed with #1 and has no base to change.
    assert_eq!(hub.retargeted, vec![(3, "main".to_string())]);
    // #1 and #2 are merged; the next batch is what is left of the stack.
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Started(vec![3]));
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Merged(vec![3]));
    assert_eq!(hub.base, vec![1, 2, 3]);
    assert_eq!(hub.tested, vec![vec![1, 2], vec![3]]);
}

#[test]
fn a_stack_that_does_not_fit_beside_older_pull_requests_goes_on_in_the_next_batch_bottom_first() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    chain(&mut hub, &[2, 3, 4]);
    let lim = Limits { batch_max: 3, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Merged(vec![1, 2, 3]));
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Started(vec![4]));
}

#[test]
fn a_member_whose_predecessor_is_a_draft_waits_and_goes_in_with_it_once_it_is_ready() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.layout.stacks.members.get_mut(&1).unwrap().standing = Standing::Draft;
    let Did::Held(h) = step(&mut st, &mut hub, &LIM, 0).unwrap() else { panic!("not held") };
    assert_eq!(h, vec![(2, "waiting for the rest of the stack: #1 is a draft".to_string()), (3, "waiting for the rest of the stack: #1 is a draft".to_string())]);
    assert!(hub.shown.iter().any(|(n, s, t)| *n == 3 && s == "pending" && t.starts_with("waiting for the rest of the stack")));
    assert!(hub.tested.is_empty());
    // It is marked ready: nobody queues anything again, the whole stack goes in.
    hub.layout.stacks.members.get_mut(&1).unwrap().standing = Standing::Open;
    hub.ready = vec![1, 2, 3];
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Started(vec![1, 2, 3]));
}

#[test]
fn a_member_whose_predecessor_is_held_waits_and_says_why() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    hub.held.insert(1, "review required: GitHub still wants an approving review".into());
    let Did::Held(h) = step(&mut st, &mut hub, &LIM, 0).unwrap() else { panic!("not held") };
    assert_eq!(h[0].0, 1);
    assert_eq!(h[1], (2, "waiting for the rest of the stack: #1 is held: review required: GitHub still wants an approving review".to_string()));
    assert!(hub.tested.is_empty());
}

#[test]
fn a_depends_on_for_the_member_below_does_not_keep_a_member_out_of_its_own_stack() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    hub.deps.insert(2, vec![(dep(1), Found::Open)]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    // Outside a stack the same line holds it until #1 has merged.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.deps.insert(2, vec![(dep(1), Found::Open)]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
}

#[test]
fn a_stack_member_that_fails_takes_the_ones_above_it_out_and_what_landed_below_stays() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    chain(&mut hub, &[1, 2, 3]);
    hub.bad.insert(2);
    drain_with(&mut st, &mut hub, &Limits { reuse_red: false, ..LIM });
    // #1 landed, #2 failed, #3 was stacked on it and goes with it; #4 is nobody's business.
    assert_eq!(hub.base, vec![1, 4]);
    let out: Vec<u64> = hub.ejected.iter().map(|e| e.0).collect();
    assert_eq!(out, vec![2, 3]);
    assert!(hub.ejected[0].1.contains("CI failed"));
    assert_eq!(hub.ejected[1].1, "stack-predecessor-dequeued: #2 below it in its stack left the queue (CI failed on the merged result)");
    assert!(st.pending.is_empty() && st.cur.is_none());
}

#[test]
fn taking_out_the_bottom_takes_out_the_whole_stack_and_nothing_else() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    chain(&mut hub, &[1, 2, 3]);
    hub.conflicts.insert(1);
    drain(&mut st, &mut hub);
    assert_eq!(hub.base, vec![4]);
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert!(hub.ejected[0].1.contains("conflict") && hub.ejected[1].1.starts_with("stack-predecessor-dequeued: #1 "));
}

#[test]
fn a_member_above_one_that_left_is_taken_out_even_when_it_was_not_in_the_failed_batch() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.bad.insert(1);
    let lim = Limits { batch_max: 1, ..LIM };
    drain_with(&mut st, &mut hub, &lim);
    assert!(hub.base.is_empty());
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![1, 2, 3]);
}

#[test]
fn after_the_bottom_landed_the_next_member_is_pointed_at_the_base_branch() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    let lim = Limits { batch_max: 1, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(hub.retargeted, vec![]);
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Merged(vec![1]));
    assert_eq!(hub.retargeted, vec![(2, "main".to_string())]);
    // The next batch is #2, built on the base that holds #1.
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Started(vec![2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Merged(vec![2]));
    assert_eq!(hub.base, vec![1, 2]);
}

#[test]
fn a_member_whose_predecessor_needs_a_review_while_the_batch_is_tested_leaves_it_with_that_one() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    hub.held.insert(1, "changes requested: fix them, then ask the reviewer to approve again".into());
    // #2 would carry #1's commits in with it: it leaves too. #3 is not stacked and goes on.
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![3], vec![1, 2]));
    hub.held.clear();
    drain(&mut st, &mut hub);
    assert_eq!(hub.base, vec![3, 1, 2]);
}

#[test]
fn a_member_that_merged_without_the_one_below_it_is_built_again_without_it() {
    // #2 is said to be stacked on #1, which conflicts: a build that let #2 in would carry #1's
    // commits in. The batch is built again with what is whole.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2]);
    hub.layout.stacks.members.get_mut(&1).unwrap().standing = Standing::Open;
    hub.conflicts.insert(1);
    hub.only_with_earlier.extend([1, 2]);
    let d = step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert_eq!(d, Did::Started(vec![3]));
    assert_eq!(hub.tested, vec![vec![3]]);
}

#[test]
fn a_rebase_that_keeps_the_files_is_still_a_new_commit_because_the_commit_that_was_tested_does_not_stand_for_it() {
    // The same tree on another base is another change (a revert of what the base took in reads the same as a head
    // that never had it), and the batch that is tested holds the old head: it is taken out and tested again.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ci = Some(Verdict::Pending);
    hub.pushed.insert(2);
    hub.rebased.insert(2);
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![1], vec![2]));
    assert_eq!(hub.called_off.len(), 1);
}

#[test]
fn a_rebase_that_changes_the_files_is_a_new_commit() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ci = Some(Verdict::Pending);
    hub.pushed.insert(2);
    hub.own_checks.insert(2, Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![1], vec![2]));
}

#[test]
fn members_that_landed_in_the_same_batch_are_not_pointed_at_the_base_and_the_one_left_is() {
    // The reader's layout is the one of the read before the landing: #1 and #2 still show as open.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.stale_layout = true;
    let lim = Limits { batch_max: 2, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Merged(vec![1, 2]));
    assert_eq!(hub.retargeted, vec![(3, "main".to_string())]);
    assert!(st.retarget.is_empty());
}

fn two_batches() -> (State, Fake, Limits) {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    let lim = Limits { batch_max: 1, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    (st, hub, lim)
}

#[test]
fn a_retarget_that_did_not_go_through_is_tried_again_by_the_next_pass_and_after_a_restart() {
    let (mut st, mut hub, lim) = two_batches();
    hub.retarget_err = Some("PATCH: 502 Bad Gateway".into());
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Merged(vec![1]));
    // #1 is merged and #2 still stands on its branch: that is kept in the state, not in memory.
    assert_eq!((st.retarget.clone(), hub.retargeted.is_empty()), (BTreeMap::from([(2, mv("b1", "main"))]), true));
    // The process died: the state is read back, and the next pass still owes the change.
    let mut st: State = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
    assert_eq!(st.retarget, BTreeMap::from([(2, mv("b1", "main"))]));
    // Still down: the pull request is not started on and nothing is lost.
    step(&mut st, &mut hub, &lim, 2).unwrap();
    assert!(hub.retargeted.is_empty() && !st.retarget.is_empty());
    hub.retarget_err = None;
    step(&mut st, &mut hub, &lim, 3).unwrap();
    assert_eq!(hub.retargeted, vec![(2, "main".to_string())]);
    assert!(st.retarget.is_empty());
}

#[test]
fn a_retarget_github_refuses_is_said_on_the_pull_request_and_not_asked_again() {
    let (mut st, mut hub, lim) = two_batches();
    hub.retarget_refused = Some("422 base branch is protected".into());
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Merged(vec![1]));
    assert!(st.retarget.is_empty());
    assert_eq!(st.refused, BTreeMap::from([(2, "422 base branch is protected".to_string())]));
    assert!(hub.shown.iter().any(|(n, _, t)| *n == 2 && t.contains("would not point it at main") && t.contains("base branch is protected")));
    // The pull request is still stranded on a branch that merged: each pass sees that and says nothing more.
    hub.layout.stranded.insert(2, mv("b1", "main"));
    let said = hub.shown.len();
    for t in 2..5 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert!(st.retarget.is_empty() && hub.retargeted.is_empty());
    assert_eq!(hub.shown.iter().filter(|(n, _, t)| *n == 2 && t.contains("would not point it")).count(), 1);
    assert!(hub.shown.len() >= said);
    // When it is no longer stranded (a person pointed it right), the refusal is forgotten.
    hub.layout.stranded.clear();
    step(&mut st, &mut hub, &lim, 6).unwrap();
    assert!(st.refused.is_empty());
}

#[test]
fn a_labelled_pull_request_left_on_a_merged_branch_is_pointed_at_the_base_even_with_no_record_of_it() {
    // The record is gone (the state was lost, or the change was made by hand and undone): GitHub's own
    // listing says #7 is based on the branch of a pull request that merged into main.
    let (mut st, mut hub) = (State::default(), Fake::new(&[7]));
    hub.layout.stranded.insert(7, mv("b6", "main"));
    hub.own_checks.insert(7, Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Idle);
    assert_eq!(hub.retargeted, vec![(7, "main".to_string())]);
    assert!(st.retarget.is_empty() && st.refused.is_empty());
    assert!(hub.shown.iter().any(|(n, _, t)| *n == 7 && t.contains("has merged")));
    // Once the listing no longer shows it stranded, nothing more is done for it.
    hub.layout.stranded.clear();
    step(&mut st, &mut hub, &LIM, 1).unwrap();
    assert_eq!(hub.retargeted.len(), 1);
}

#[test]
fn a_cascade_that_fails_is_tried_again_later_and_the_rest_of_the_queue_goes_on() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    chain(&mut hub, &[1, 2, 3]);
    hub.conflicts.insert(1);
    // GitHub fails on #2, the first member above #1 that has to be taken out, and keeps failing.
    hub.eject_down.insert(2, "502 Bad Gateway".into());
    // The step does not fail: it did what it could, and the unrelated #4 is not held up by it.
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![1]);
    assert_eq!((st.cascade.len(), st.cascade[0].tries, st.cascade[0].until), (1, 1, 60));
    for t in 1..60 {
        step(&mut st, &mut hub, &LIM, t).unwrap();
    }
    // Nothing of the stack was built meanwhile, and #2 was not asked about again before the wait was over.
    assert!(hub.tested.iter().all(|b| !b.contains(&2) && !b.contains(&3)), "{:?}", hub.tested);
    assert!(hub.tested.contains(&vec![4]) && hub.base == vec![4], "{:?} {:?}", hub.tested, hub.base);
    assert_eq!(hub.eject_asked.iter().filter(|n| **n == 2).count(), 1);
    // Said on the pull request, once, and to a person.
    assert_eq!(hub.shown.iter().filter(|(n, _, t)| *n == 2 && t.contains("did not go through")).count(), 1);
    let need = &crate::core::stack::needs(&st)[0];
    assert_eq!(need.pr, Some(1));
    assert!(need.what.contains("#1") && need.what.contains("502 Bad Gateway") && need.fix.contains("remove the queue label"), "{need:?}");
    // The wait grows each time, and the step still never fails.
    step(&mut st, &mut hub, &LIM, 60).unwrap();
    assert_eq!((st.cascade[0].tries, st.cascade[0].until), (2, 60 + 120));
    step(&mut st, &mut hub, &LIM, 180).unwrap();
    assert_eq!((st.cascade[0].tries, st.cascade[0].until), (3, 180 + 240));
    // GitHub is back: the rest of the stack is taken out, nobody twice, and nothing is owed.
    hub.eject_down.clear();
    step(&mut st, &mut hub, &LIM, 420).unwrap();
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert!(st.cascade.is_empty() && crate::core::stack::needs(&st).is_empty());
}

#[test]
fn the_wait_after_a_failed_cascade_doubles_to_half_an_hour_and_stays_there() {
    let waits: Vec<u64> = (1..=9).map(crate::core::stack::backoff).collect();
    assert_eq!(waits, vec![60, 120, 240, 480, 960, 1800, 1800, 1800, 1800]);
}

#[test]
fn a_cascade_that_fails_after_a_failed_single_pull_request_was_taken_out_is_finished_later() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.bad.insert(1);
    hub.eject_err.insert(3, "502 Bad Gateway".into());
    let lim = Limits { batch_max: 1, reuse_red: false, ..LIM };
    // #1 failed alone; #2 went with it, #3 failed to go once: it is taken out when the wait is over.
    for t in 0..100 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert!(hub.base.is_empty() && st.cascade.is_empty() && st.cur.is_none());
}

#[test]
fn the_debt_for_the_stack_above_is_kept_before_the_pull_request_is_taken_out() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    hub.conflicts.insert(1);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    // At the first time the state was kept, #1 was owed and nobody had been taken out yet.
    assert_eq!(hub.checkpoints[0], (vec![1], Vec::<u64>::new()));
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![1, 2]);
}

#[test]
fn a_state_that_cannot_be_kept_takes_nobody_out() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    hub.conflicts.insert(1);
    hub.checkpoint_fails = true;
    let e = step(&mut st, &mut hub, &LIM, 0).unwrap_err();
    assert!(e.contains("could not be kept") && e.contains("disk full"), "{e}");
    assert!(hub.ejected.is_empty() && st.cascade.is_empty());
    // The same for a pull request whose test failed alone.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    hub.bad.insert(1);
    let lim = Limits { batch_max: 1, reuse_red: false, ..LIM };
    step(&mut st, &mut hub, &lim, 0).unwrap();
    hub.checkpoint_fails = true;
    assert!(step(&mut st, &mut hub, &lim, 1).is_err());
    assert!(hub.ejected.is_empty() && st.cascade.is_empty() && st.cur.is_some());
}

#[test]
fn when_taking_it_out_fails_the_debt_is_withdrawn() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    hub.conflicts.insert(1);
    hub.eject_down.insert(1, "502 Bad Gateway".into());
    assert!(step(&mut st, &mut hub, &LIM, 0).is_err());
    assert!(hub.ejected.is_empty() && st.cascade.is_empty());
    // The debt that was kept before is withdrawn on disk too.
    assert_eq!(hub.checkpoints.last().map(|c| c.0.clone()), Some(Vec::new()));
}

#[test]
fn a_debt_for_a_pull_request_that_is_still_queued_is_void_so_what_stands_on_it_stays() {
    // The debt was kept, then the process stopped before the pull request was taken out.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    st.cascade.push(Owed { gone: 1, why: "merge conflict".into(), tries: 0, last: String::new(), until: 0 });
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert!(hub.ejected.is_empty() && st.cascade.is_empty());
}

#[test]
fn a_retarget_owed_for_a_pull_request_that_is_gone_is_dropped_and_nothing_is_said_on_it() {
    let (mut st, mut hub, lim) = two_batches();
    // #2 was merged or closed, or a person pointed it at another branch, before the queue got to it.
    hub.gone.insert(2);
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Merged(vec![1]));
    assert!(st.retarget.is_empty() && st.retarget_err.is_empty() && hub.retargeted.is_empty());
    assert!(hub.shown.iter().all(|(n, _, _)| *n != 2), "{:?}", hub.shown);
    // The same for one the listing shows stranded.
    hub.layout.stranded.insert(2, mv("b1", "main"));
    step(&mut st, &mut hub, &lim, 2).unwrap();
    assert!(st.retarget.is_empty() && hub.shown.iter().all(|(n, _, _)| *n != 2), "{:?}", hub.shown);
}

#[test]
fn a_retarget_that_keeps_failing_is_said_once_on_the_pull_request_and_to_a_person() {
    let (mut st, mut hub, lim) = two_batches();
    hub.retarget_err = Some("PATCH: 502 Bad Gateway".into());
    step(&mut st, &mut hub, &lim, 1).unwrap();
    step(&mut st, &mut hub, &lim, 2).unwrap();
    assert_eq!(hub.shown.iter().filter(|(n, _, t)| *n == 2 && t.contains("did not go through")).count(), 1);
    let need = &crate::core::stack::needs(&st)[0];
    assert_eq!(need.pr, Some(2));
    assert!(need.what.contains("b1") && need.what.contains("main") && need.what.contains("502") && need.fix.contains("change the base branch of #2 to main"), "{need:?}");
    hub.retarget_err = None;
    step(&mut st, &mut hub, &lim, 3).unwrap();
    assert!(crate::core::stack::needs(&st).is_empty() && st.retarget_err.is_empty());
}

#[test]
fn an_unread_file_list_is_something_a_person_is_told() {
    let mut st = State::default();
    st.unread.insert(7, ("h7".into(), "it changes more than 3000 files, which is more than GitHub lists".into()));
    let n = crate::core::stack::needs(&st);
    assert_eq!((n.len(), n[0].pr), (1, Some(7)));
    assert!(n[0].what.contains("#7") && n[0].what.contains("3000 files") && n[0].fix.contains("lowest"), "{:?}", n[0]);
}

#[test]
fn a_pull_request_taken_out_half_way_still_takes_the_stack_above_it_out() {
    // The label of #1 came off and the call failed after that: nothing says #1 is queued, and #2 and #3
    // stand on it. The debt stays, and the next step takes them out and tells them why.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.conflicts.insert(1);
    hub.eject_half.insert(1, "502 Bad Gateway".into());
    assert!(step(&mut st, &mut hub, &LIM, 0).unwrap_err().contains("502"));
    assert_eq!(st.cascade.iter().map(|o| o.gone).collect::<Vec<_>>(), vec![1]);
    assert_eq!(hub.checkpoints.last().map(|c| c.0.clone()), Some(vec![1]));
    step(&mut st, &mut hub, &LIM, 1).unwrap();
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![2, 3]);
    assert!(hub.ejected.iter().all(|e| e.1.starts_with("stack-predecessor-dequeued: #1 below it in its stack left the queue")), "{:?}", hub.ejected);
    assert!(st.cascade.is_empty() && hub.ready.is_empty());
}

#[test]
fn a_debt_for_a_member_that_is_queued_only_for_the_ones_above_it_is_not_void() {
    // #1 has no label (it is in the queue because #2 and #3 are): taking its label off leaves it listed,
    // and what stands on it still has to go, or the same failure is found again at every step.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.propagated.insert(1);
    hub.conflicts.insert(1);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert!(st.cascade.is_empty() && hub.ready.is_empty());
}

#[test]
fn a_pull_request_whose_label_a_person_took_off_takes_the_ones_standing_on_it_out_with_how_to_come_back() {
    // #1, #2 and #3 all carry the label themselves; #1's label is taken off while #2 and #3 stay labelled.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.own_checks.insert(1, Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Idle);
    assert_eq!(st.own, BTreeSet::from([1, 2, 3]));
    // The listing still has #1 (it is queued for #2 and #3 now) but it carries no label of its own.
    hub.propagated.insert(1);
    // Read once: the label is not there. It is read again at the next step, and only then does anybody leave.
    step(&mut st, &mut hub, &LIM, 20).unwrap();
    assert!(hub.ejected.is_empty() && st.stack_doubt == BTreeSet::from([1]), "{:?}", hub.ejected);
    step(&mut st, &mut hub, &LIM, 40).unwrap();
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![2, 3]);
    let why = &hub.ejected[0].1;
    assert!(why.starts_with("stack-predecessor-dequeued: #1 below it in its stack left the queue"), "{why}");
    assert!(why.contains("its queue label was removed") && why.contains("label #1 again") && why.contains("point this pull request at main"), "{why}");
    assert!(st.cascade.is_empty());
}

#[test]
fn a_parent_that_never_carried_the_label_stays_queued_through_its_children() {
    // Only #3 is labelled: #1 and #2 are in the queue for it, and nothing was removed from anybody.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.propagated.extend([1, 2]);
    hub.own_checks.insert(1, Verdict::Pending);
    for t in 0..5 {
        assert_eq!(step(&mut st, &mut hub, &LIM, t).unwrap(), Did::Idle);
    }
    assert_eq!(st.own, BTreeSet::from([3]));
    assert!(hub.ejected.is_empty() && st.cascade.is_empty() && hub.ready == vec![1, 2, 3], "{:?}", hub.ejected);
}

#[test]
fn a_parent_that_left_the_listing_whole_while_its_children_wait_is_taken_out_with_them_by_the_label_rule() {
    // A stack longer than the depth the queue brings along: #1 is not queued once its label is gone, and
    // #2 stays labelled. The label rule sees #1 in `own` the step before and not now.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.own_checks.insert(1, Verdict::Pending);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ready.retain(|n| *n != 1);
    step(&mut st, &mut hub, &LIM, 20).unwrap();
    assert!(hub.ejected.is_empty());
    step(&mut st, &mut hub, &LIM, 40).unwrap();
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![2, 3]);
    assert!(hub.ejected[0].1.contains("its queue label was removed"), "{:?}", hub.ejected);
}

#[test]
fn a_pull_request_the_listing_lacks_for_a_moment_but_that_still_has_its_label_takes_nobody_out() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.own_checks.insert(1, Verdict::Pending);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ready.retain(|n| *n != 1);
    hub.still_labelled.insert(1);
    for t in 20..30 {
        step(&mut st, &mut hub, &LIM, t).unwrap();
    }
    assert!(hub.ejected.is_empty() && st.cascade.is_empty(), "{:?}", hub.ejected);
}

#[test]
fn a_merged_pull_request_that_left_the_listing_takes_nobody_out() {
    // #1 landed: it is not in the queue any more, and #2 stands on the base now.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ci = Some(Verdict::Green);
    for t in 1..6 {
        step(&mut st, &mut hub, &LIM, t).unwrap();
    }
    assert!(hub.ejected.is_empty(), "{:?}", hub.ejected);
}

#[test]
fn scopes_choose_who_comes_next_and_a_stack_goes_in_whole_or_not_at_all() {
    use crate::scopes::{Picture, PrScopes};
    let sc = |n: &[&str], barrier: bool| PrScopes { names: n.iter().map(|s| s.to_string()).collect(), barrier, ..Default::default() };
    let lim = Limits { batch_max: 4, ..LIM };
    // #1 <- #2 <- #3 is a stack touching `web`; #4 touches `api`; #5 is a barrier.
    let mut hub = Fake::new(&[1, 2, 3, 4, 5]);
    chain(&mut hub, &[1, 2, 3]);
    let pic = |hub: &mut Fake, v: &[(u64, PrScopes)]| hub.picture = Picture { by_pr: v.iter().cloned().collect() };
    pic(&mut hub, &[(1, sc(&["web"], false)), (2, sc(&["web"], false)), (3, sc(&["web"], false)), (4, sc(&["api"], false)), (5, sc(&["web"], true))]);
    let mut st = State::default();
    // The stack and the pull request of another scope share a batch (the batch is not told the stack's members twice);
    // the barrier stays out: it batches only with barriers.
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2, 3, 4]));
    // CI has not uploaded the scopes of #2 yet: it may join no batch, so #3 above it, which needs it, may not either.
    // #1 below it goes on, and so does the pull request of another scope; the stack's rest waits for the upload.
    let mut hub = Fake::new(&[1, 2, 3, 4]);
    chain(&mut hub, &[1, 2, 3]);
    let waiting = PrScopes { waiting: Some("waiting for the scopes CI uploads for this commit".into()), ..sc(&["web"], false) };
    pic(&mut hub, &[(1, sc(&["web"], false)), (2, waiting), (3, sc(&["web"], false)), (4, sc(&["api"], false))]);
    let mut st = State::default();
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 4]), "#3 would need #2, which waits for its scopes");
    // No scope declared: the stack goes in as before, and the members of a stack are never in a batch twice.
    let mut hub = Fake::new(&[2, 3, 1]);
    chain(&mut hub, &[1, 2, 3]);
    let mut st = State::default();
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2, 3]));
}

#[test]
fn in_isolated_mode_a_child_batch_waits_for_its_parent_to_land_and_the_rest_are_tested_beside_it() {
    use queue_settings::Mode;
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2]);
    hub.shapes = BTreeMap::from([(1, Shape { scopes: ["web".to_string()].into(), ..Shape::default() }), (2, Shape { scopes: ["web".to_string()].into(), ..Shape::default() }), (3, Shape { scopes: ["api".to_string()].into(), ..Shape::default() })]);
    hub.ci = Some(Verdict::Pending);
    let lim = Limits { batch_max: 1, plan: Plan { parallel: 2, mode: Mode::Isolated, ..Plan::TODAY }, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![3]), "the parent is under test: the child is not started, the independent one is");
    assert_eq!(hub.tested.len(), 2);
    hub.ci = None;
    let mut started = Vec::new();
    for t in 2..12 {
        if let Did::Started(p) = step(&mut st, &mut hub, &lim, t).unwrap() {
            started.push(p);
        }
    }
    assert_eq!(started, vec![vec![2]], "the child is tested once the parent has landed");
    assert_eq!(hub.base.first(), Some(&1));
}
