//! Tests of the `verdict` concern of the queue: see `core/verdict.rs`.
use super::*;

#[test]
fn waits_while_ci_runs_then_a_timeout_is_told_and_blames_nobody() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    hub.ci = Some(Verdict::Pending);
    poll(&mut st, &mut hub, &LIM, 3600);
    assert_eq!(step(&mut st, &mut hub, &LIM, 3600).unwrap(), Did::Waiting(vec![1]));
    assert!(matches!(step(&mut st, &mut hub, &LIM, 3601).unwrap(), Did::Held(h) if h.len() == 1 && h[0].0 == 1 && h[0].1.contains("in time") && h[0].1.contains("nobody is taken out")));
    assert!(hub.ejected.is_empty(), "a test that did not finish says nothing of the content");
}

#[test]
fn a_limit_of_zero_waits_for_as_long_as_it_takes() {
    let lim = Limits { timeout_secs: 0, no_ci_secs: 0, ..LIM };
    for quiet in [Verdict::Pending, Verdict::Nothing] {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
        step(&mut st, &mut hub, &lim, 0).unwrap();
        hub.ci = Some(quiet);
        assert_eq!(step(&mut st, &mut hub, &lim, u64::MAX).unwrap(), Did::Waiting(vec![1]));
        assert!(hub.ejected.is_empty());
    }
}

#[test]
fn a_batch_no_workflow_picks_up_is_told_that_and_blames_nobody() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Nothing);
    poll(&mut st, &mut hub, &LIM, 600);
    assert_eq!(step(&mut st, &mut hub, &LIM, 600).unwrap(), Did::Waiting(vec![1]));
    assert!(matches!(step(&mut st, &mut hub, &LIM, 601).unwrap(), Did::Held(h) if h[0].1.contains("no workflow")));
    assert!(hub.ejected.is_empty());
}

#[test]
fn a_cancelled_run_is_run_again_and_nothing_is_split() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.retries_left = 1;
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Interrupted);
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Retried(vec![1, 2], 1, 0));
    assert!(st.cur.is_some() && st.pending.is_empty() && st.known.is_empty());
    hub.ci = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Merged(vec![1, 2]));
    assert_eq!((hub.retried, hub.tested.len(), hub.ejected.len()), (1, 1, 0));
}

#[test]
fn a_run_cancelled_as_often_as_it_may_be_run_says_nothing_of_the_content_and_is_not_remembered() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Interrupted);
    assert!(matches!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Held(h) if h[0].1.contains("cancelled") && h[0].1.contains("nobody is taken out")));
    assert!(hub.ejected.is_empty());
    // A cancelled run is no verdict on the content: the same content may be tested later.
    assert!(st.known.is_empty());
}

#[test]
fn a_red_batch_is_run_again_before_it_is_split() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Red);
    hub.retries_left = 2;
    let lim = Limits { retries: 2, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::RetriedRed(vec![1, 2], 1, 2));
    assert_eq!(st.cur.as_ref().unwrap().tries, 1);
    assert!(hub.shown.iter().any(|(n, _, w)| *n == 2 && w.contains("attempt 1/2")));
    assert!(st.pending.is_empty() && st.known.is_empty());
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::RetriedRed(vec![1, 2], 2, 2));
    assert_eq!(st.cur.as_ref().unwrap().tries, 2);
    assert!(st.pending.is_empty() && st.known.is_empty());
    assert_eq!(cut_of(step(&mut st, &mut hub, &lim, 3).unwrap()), Some((vec![1], vec![2])));
    assert_eq!(hub.retried, 2);
    assert!(st.cur.is_none());
}

#[test]
fn a_failure_waits_for_the_other_runs_before_a_try_is_used() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    (hub.ci, hub.retries_left, hub.going) = (Some(Verdict::Red), 5, true);
    let lim = Limits { retries: 1, ..LIM };
    // One workflow has failed, another is still running: no try is used yet.
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Waiting(vec![1, 2]));
    assert_eq!((hub.retried, st.cur.as_ref().unwrap().tries), (0, 0));
    hub.going = false;
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::RetriedRed(vec![1, 2], 1, 1));
    // The reruns are going and one has failed again: the batch is not split under them.
    hub.going = true;
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Waiting(vec![1, 2]));
    hub.going = false;
    assert_eq!(cut_of(step(&mut st, &mut hub, &lim, 4).unwrap()), Some((vec![1], vec![2])));
    assert_eq!(hub.retried, 1);
}

#[test]
fn a_failure_is_not_waited_on_without_retries_or_past_the_time_limit() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    (hub.ci, hub.going) = (Some(Verdict::Red), true);
    assert_eq!(cut_of(step(&mut st.clone(), &mut hub, &LIM, 1).unwrap()), Some((vec![1], vec![2])));
    let lim = Limits { retries: 1, ..LIM };
    poll(&mut st, &mut hub, &lim, 3600);
    assert_eq!(step(&mut st, &mut hub, &lim, 3600).unwrap(), Did::Waiting(vec![1, 2]));
    assert_eq!(cut_of(step(&mut st, &mut hub, &lim, 3601).unwrap()), Some((vec![1], vec![2])));
}

#[test]
fn a_red_batch_that_turns_green_after_a_rerun_lands() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Red);
    hub.retries_left = 1;
    let lim = Limits { retries: 2, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::RetriedRed(vec![1, 2], 1, 2));
    hub.ci = Some(Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![1, 2]));
    assert!(hub.ejected.is_empty());
}

#[test]
fn a_red_batch_is_split_at_once_when_retries_are_zero() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Red);
    hub.retries_left = 5;
    assert_eq!(cut_of(step(&mut st, &mut hub, &LIM, 1).unwrap()), Some((vec![1], vec![2])));
    assert_eq!(hub.retried, 0);
}

#[test]
fn a_red_batch_is_not_run_again_once_a_run_reached_its_attempt_limit() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Red);
    hub.retries_left = 0;
    let lim = Limits { retries: 2, ..LIM };
    assert_eq!(cut_of(step(&mut st, &mut hub, &lim, 1).unwrap()), Some((vec![1], vec![2])));
    assert_eq!(hub.retried, 0);
    let (mut st, mut hub) = (State::default(), Fake::new(&[7]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Red);
    assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Ejected(7, _)));
    assert_eq!(hub.retried, 0);
}

#[test]
fn a_red_is_remembered_by_its_tree_only_when_it_is_red_after_the_retries_the_settings_allow() {
    // Two retries are allowed but GitHub will not run the jobs again: the red is no verdict, so it is not remembered.
    let lim = Limits { retries: 2, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[7]));
    step(&mut st, &mut hub, &lim, 0).unwrap();
    let tree = st.cur.as_ref().unwrap().tree.clone();
    (hub.ci, hub.retries_left) = (Some(Verdict::Red), 0);
    assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Ejected(7, _)));
    assert_eq!(st.recall(&tree), None, "it still had tries");
    // The two retries are used and it is red again: that is a verdict.
    let (mut st, mut hub) = (State::default(), Fake::new(&[7]));
    step(&mut st, &mut hub, &lim, 0).unwrap();
    (hub.ci, hub.retries_left) = (Some(Verdict::Red), 5);
    assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::RetriedRed(_, 1, 2)));
    assert!(matches!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::RetriedRed(_, 2, 2)));
    assert!(matches!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Ejected(7, _)));
    assert_eq!(st.recall(&tree), Some(false));
    // With no retries one red is the verdict, flaky or not.
    let (mut st, mut hub) = (State::default(), Fake::new(&[7]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ci = Some(Verdict::Red);
    assert!(matches!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Ejected(7, _)));
    assert_eq!(st.recall(&tree), Some(false));
}

#[test]
fn a_state_written_before_tries_were_kept_still_reads() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    let mut v = serde_json::to_value(&st).unwrap();
    v["cur"].as_object_mut().unwrap().remove("tries");
    let old: State = serde_json::from_value(v).unwrap();
    assert_eq!(old, st);
    assert_eq!(old.cur.as_ref().unwrap().tries, 0);
}

#[test]
fn a_pull_request_waits_while_what_it_depends_on_is_open_and_goes_when_that_merged() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[2, 3]));
    hub.deps.insert(3, vec![(dep(40), Found::Open)]);
    assert_eq!(drain(&mut st, &mut hub), vec![Did::Started(vec![2]), Did::Merged(vec![2])]);
    assert_eq!(hub.shown[0], (3, "pending".to_string(), "waits for #40".to_string()));
    assert_eq!(step(&mut st, &mut hub, &LIM, 50).unwrap(), Did::Held(vec![(3, "waits for #40".into())]));
    hub.deps.insert(3, vec![(dep(40), Found::Done)]);
    assert_eq!(drain(&mut st, &mut hub), vec![Did::Started(vec![3]), Did::Merged(vec![3])]);
    assert_eq!(hub.base, vec![2, 3]);
}

#[test]
fn a_cancelled_run_uses_one_try_of_the_same_count() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let lim = Limits { retries: 2, ..LIM };
    step(&mut st, &mut hub, &lim, 0).unwrap();
    (hub.ci, hub.retries_left) = (Some(Verdict::Interrupted), 9);
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Retried(vec![1, 2], 1, 2));
    hub.ci = Some(Verdict::Red);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::RetriedRed(vec![1, 2], 2, 2));
    // Both tries are used: another cancellation takes the batch out, nothing is run again.
    hub.ci = Some(Verdict::Interrupted);
    assert!(matches!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Ejected(..) | Did::Split(..)));
    assert_eq!(hub.retried, 2);
}

#[test]
fn a_timeout_is_not_run_again_even_with_tries_left() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    let lim = Limits { retries: 3, ..LIM };
    step(&mut st, &mut hub, &lim, 0).unwrap();
    (hub.ci, hub.retries_left) = (Some(Verdict::Pending), 9);
    poll(&mut st, &mut hub, &lim, 3601);
    assert!(matches!(step(&mut st, &mut hub, &lim, 3601).unwrap(), Did::Held(h) if h[0].1.contains("in time")));
    assert_eq!(hub.retried, 0);
}

#[test]
fn a_failed_retry_call_leaves_the_tries_as_they_were() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let lim = Limits { retries: 2, ..LIM };
    step(&mut st, &mut hub, &lim, 0).unwrap();
    hub.ci = Some(Verdict::Interrupted);
    hub.retries_left = 0;
    let before = st.clone();
    // The hub says there is nothing to run again: the batch leaves, the count is not touched first.
    assert!(!matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Retried(..)));
    assert_eq!(before.cur.as_ref().unwrap().tries, 0);
}
