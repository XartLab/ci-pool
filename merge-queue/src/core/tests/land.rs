//! Tests of the `land` concern of the queue: see `core/land.rs`.
use super::*;

#[test]
fn a_green_batch_lands_in_one_test() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    let log = drain(&mut st, &mut hub);
    assert_eq!(log, vec![Did::Started(vec![1, 2, 3]), Did::Merged(vec![1, 2, 3])]);
    assert_eq!((hub.base.clone(), hub.tested.len()), (vec![1, 2, 3], 1));
}

#[test]
fn an_up_to_date_green_pull_request_lands_without_a_second_test() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.up_to_date.insert(1, vec![]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::MergedAsTested(vec![1], 1));
    assert_eq!((hub.base.clone(), hub.tested.len(), st.cur.is_none()), (vec![1], 0, true));
}

#[test]
fn a_stale_pull_request_is_still_tested() {
    // #2 was up to date with the empty base, but #1 landed first: the result is new content.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.up_to_date.insert(1, vec![]);
    hub.up_to_date.insert(2, vec![]);
    let lim = Limits { batch_max: 1, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::MergedAsTested(vec![1], 1));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![2]));
    assert_eq!(hub.tested, vec![vec![2]]);
}

#[test]
fn a_batch_of_two_is_tested_even_if_each_was_up_to_date() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.up_to_date.insert(1, vec![]);
    hub.up_to_date.insert(2, vec![]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
}

#[test]
fn a_batch_lands_untested_when_one_pull_request_already_contains_it_all() {
    // #2 was stacked on #1: its branch holds the base, #1 and itself.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.up_to_date.insert(2, vec![1]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::MergedAsTested(vec![1, 2], 2));
    assert_eq!((hub.base.clone(), hub.tested.len()), (vec![1, 2], 0));
}

#[test]
fn content_that_passed_on_the_test_branch_lands_without_a_rerun() {
    // The base moves under a green batch; the rebuild on the moved base is new content and
    // is tested. A verdict is only reused for the very same tree.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    let tree = st.cur.as_ref().unwrap().tree.clone();
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![1]));
    assert_eq!(st.recall(&tree), Some(true));
    // Same content shows up again (base reset, pull request queued again).
    hub.base = vec![];
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::MergedKnown(vec![1]));
    assert_eq!(hub.tested.len(), 1);
}

#[test]
fn the_ledger_is_bounded_and_survives_a_round_trip() {
    let mut st = State::default();
    for i in 0..KNOWN_MAX + 10 {
        st.remember(&format!("t{i}"), i % 2 == 0, "tip");
    }
    assert_eq!(st.known.len(), KNOWN_MAX);
    assert_eq!((st.recall("t0"), st.recall("t265")), (None, Some(false)));
    let back: State = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
    assert_eq!(back, st);
    assert_eq!(serde_json::from_str::<State>("{\"cur\":null,\"pending\":[]}").unwrap(), State::default());
}

#[test]
fn the_skip_can_be_turned_off() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.up_to_date.insert(1, vec![]);
    let lim = Limits { skip_identical: false, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
}

#[test]
fn batches_are_capped_and_follow_each_other() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4, 5, 6]));
    drain(&mut st, &mut hub);
    assert_eq!(hub.tested, vec![vec![1, 2, 3, 4], vec![5, 6]]);
    assert_eq!(hub.base, vec![1, 2, 3, 4, 5, 6]);
}

#[test]
fn a_moved_base_rebuilds_the_same_batch() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.base_moves_once = true;
    let log = drain(&mut st, &mut hub);
    assert_eq!(log[1], Did::Rebuild(vec![1, 2]));
    assert_eq!(hub.base, vec![900, 1, 2]);
    assert_eq!(hub.tested.len(), 2);
}

#[test]
fn a_base_moved_during_the_test_stops_the_test_and_rebuilds_the_batch() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    let tip = st.cur.as_ref().unwrap().tip.clone();
    hub.base.push(900);
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Rebuild(vec![1, 2]));
    assert_eq!(hub.called_off, vec![tip]);
    assert!(st.cur.is_none());
    drain(&mut st, &mut hub);
    assert_eq!(hub.base.clone(), vec![900, 1, 2]);
    assert_eq!(hub.tested.len(), 2);
    assert!(hub.ejected.is_empty());
}

#[test]
fn a_member_that_left_during_a_base_move_is_dropped_before_the_rebuild() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    let tip = st.cur.as_ref().unwrap().tip.clone();
    hub.base.push(900);
    hub.ready.retain(|n| *n != 2);
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![1], vec![2]));
    assert_eq!(hub.called_off, vec![tip]);
    drain(&mut st, &mut hub);
    assert_eq!(hub.base, vec![900, 1]);
    assert_eq!(hub.tested, vec![vec![1, 2], vec![1]]);
}

#[test]
fn a_refused_call_off_after_a_base_move_leaves_the_state_untouched() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    let before = st.clone();
    hub.base.push(900);
    hub.refuse_call_off = true;
    assert!(step(&mut st, &mut hub, &LIM, 1).is_err());
    assert_eq!(st, before);
}

#[test]
fn a_state_written_before_heads_were_kept_still_lands() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    st.cur.as_mut().unwrap().heads.clear();
    let old: State = serde_json::from_str(&serde_json::to_string(&st).unwrap().replace("\"heads\":[],", "")).unwrap();
    assert_eq!(old, st);
    let mut old = old;
    assert_eq!(step(&mut old, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![1]));
}

#[test]
fn a_refused_write_leaves_the_state_untouched() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.read_only = true;
    assert!(step(&mut st, &mut hub, &LIM, 0).is_err());
    assert_eq!(st, State::default());
    assert!(hub.tested.is_empty() && hub.base.is_empty());
}

#[test]
fn state_survives_a_restart() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.bad.insert(1);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    step(&mut st, &mut hub, &LIM, 1).unwrap();
    step(&mut st, &mut hub, &LIM, 2).unwrap();
    let mut back: State = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
    assert_eq!(back, st);
    drain(&mut back, &mut hub);
    assert_eq!(hub.base, vec![2, 3, 4]);
}

#[test]
fn the_reason_is_written_once_and_replaced_when_it_lifts() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[4]));
    hub.held.insert(4, "review required".into());
    for t in 0..3 {
        step(&mut st, &mut hub, &LIM, t).unwrap();
    }
    assert_eq!(hub.shown, vec![(4, "pending".to_string(), "review required".to_string())]);
    hub.held.clear();
    let log = drain(&mut st, &mut hub);
    assert_eq!(log, vec![Did::Started(vec![4]), Did::Merged(vec![4])]);
    assert_eq!(
        hub.shown[1..],
        [(4, "pending".to_string(), "in the merge queue".to_string()), (4, "success".to_string(), "merged by the queue".to_string())]
    );
    assert!(st.shown.is_empty());
}

#[test]
fn a_lost_fast_forward_reply_spends_one_slot_even_if_the_warning_is_refused() {
    let lim = Limits { told: 1, ..LIM };
    for refused in [false, true] {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
        assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![1, 2]));
        hub.ff_error = Some("connection reset (the request may have been sent: look before writing again)".into());
        if refused {
            hub.refuse_status_once.insert(1);
        }
        let did = step(&mut st, &mut hub, &lim, 2).unwrap();
        assert!(matches!(did, Did::Refused(_, why, 1, _) if why.contains("may have been sent")));
        assert_eq!(hub.status_attempts, [1]);
        assert_eq!(st.telling.left, 0);
        assert_eq!(hub.shown.iter().any(|(_, _, text)| text.contains("may have been sent")), !refused);
    }
}

#[test]
fn an_unverified_head_still_needs_ci_when_another_pr_spent_the_slot() {
    let lim = Limits { told: 1, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.held.insert(1, "review required".into());
    hub.up_to_date.insert(2, vec![]);
    hub.skip_blocked.insert(2);
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![2]));
    assert_eq!(hub.status_attempts, [1]);
    assert_eq!(hub.ff_calls, 0);
}

#[test]
fn a_refused_fast_forward_backs_off_and_says_why() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ff_error = Some("fast-forward main: 422 protected branch".into());
    match step(&mut st, &mut hub, &LIM, 1).unwrap() {
        Did::Refused(p, why, 1, 60) => assert_eq!((p, why.contains("protected")), (vec![1], true)),
        d => panic!("{d:?}"),
    }
    assert!(st.cur.is_some());
    assert!(hub.shown.iter().any(|(n, _, w)| *n == 1 && w.contains("protected") && w.contains("60s")));
    // Within the wait GitHub is not asked again.
    let calls = hub.ff_calls;
    assert!(matches!(step(&mut st, &mut hub, &LIM, 30).unwrap(), Did::Refused(_, _, 1, 31)));
    assert_eq!(hub.ff_calls, calls);
    // After it, refused again: the wait doubles.
    assert!(matches!(step(&mut st, &mut hub, &LIM, 61).unwrap(), Did::Refused(_, _, 2, 120)));
    // Accepted at last: it lands and the backoff is forgotten.
    hub.ff_error = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, 181).unwrap(), Did::Merged(vec![1]));
    assert!(st.refusal.is_none() && st.cur.is_none());
}

#[test]
fn refusals_within_the_grace_are_asked_again_at_the_next_pass_then_wait() {
    let lim = Limits { backoff: Backoff { grace: 2, first_secs: 1800, cap_secs: 7200 }, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &lim, 0).unwrap();
    hub.ff_error = Some("fast-forward main: 422 protected branch".into());
    assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Refused(_, _, 1, 0)));
    assert!(hub.shown.iter().any(|(n, _, w)| *n == 1 && w.contains("at the next pass") && w.contains("refused 1 times")));
    // The next pass asks GitHub again at once; the third refusal starts the wait.
    let calls = hub.ff_calls;
    assert!(matches!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Refused(_, _, 2, 0)));
    assert!(matches!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Refused(_, _, 3, 1800)));
    assert_eq!(hub.ff_calls, calls + 2);
    assert!(matches!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Refused(_, _, 3, 1799)));
    assert_eq!(hub.ff_calls, calls + 2);
}

#[test]
fn a_new_commit_on_a_refused_batch_does_not_wait_for_the_backoff() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ff_error = Some("fast-forward main: 422 protected branch".into());
    assert!(matches!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Refused(_, _, 1, 60)));
    // #2 gets a new commit during the wait: the batch is called off and #1 is asked about at once.
    hub.pushed.insert(2);
    hub.own_checks.insert(2, Verdict::Pending);
    hub.ff_error = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::CalledOff(vec![1], vec![2]));
    assert!(st.refusal.is_none());
    drain(&mut st, &mut hub);
    assert_eq!(hub.base, vec![1]);
}

#[test]
fn a_base_that_moved_is_not_a_refusal() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.base_moves_once = true;
    assert!(matches!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Rebuild(_)));
    assert!(st.refusal.is_none());
}

#[test]
fn a_hub_that_only_reads_does_not_start_a_backoff() {
    struct Dry(Fake);
    impl Hub for Dry {
        fn ready(&mut self) -> Result<Vec<Pr>, String> { self.0.ready() }
        fn base_branch(&self) -> String { self.0.base_branch() }
        fn queue_label(&self) -> String { self.0.queue_label() }
        fn fresh(&mut self, n: &[u64]) -> Result<Vec<Labelled>, String> { self.0.fresh(n) }
        fn checks(&mut self, s: &str) -> Result<Verdict, String> { self.0.checks(s) }
        fn runs(&mut self, s: &str) -> Result<Verdict, String> { self.0.runs(s) }
        fn going(&mut self, s: &str) -> Result<bool, String> { self.0.going(s) }
        fn base_sha(&mut self) -> Result<String, String> { self.0.base_sha() }
        fn tree(&mut self, s: &str) -> Result<String, String> { self.0.tree(s) }
        fn build(&mut self, b: &str, p: &[Pr]) -> Result<(String, Vec<u64>), String> { self.0.build(b, p) }
        fn start_test(&mut self, s: &str, slot: usize) -> Result<(), String> { self.0.start_test(s, slot) }
        fn fast_forward(&mut self, _s: &str, _: MoveToken) -> Result<bool, String> { Err("dry run".into()) }
        fn eject(&mut self, p: u64, w: &str) -> Result<(), String> { self.0.eject(p, w) }
        fn retry(&mut self, s: &str) -> Result<bool, String> { self.0.retry(s) }
        fn call_off(&mut self, s: &str) -> Result<(), String> { self.0.call_off(s) }
        fn writes(&self) -> bool { false }
    }
    let (mut st, mut hub) = (State::default(), Dry(Fake::new(&[1])));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert!(step(&mut st, &mut hub, &LIM, 1).is_err());
    assert!(st.refusal.is_none() && st.cur.is_some());
}

#[test]
fn a_fast_forward_held_back_by_the_rate_limit_is_not_a_refusal_and_is_asked_again_next_pass() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ff_error = Some("stopped by GitHub's rate limit until 2030-01-01T00:00:00Z".into());
    hub.stopped = Some("waiting for GitHub's rate limit until 2030-01-01T00:00:00Z".into());
    assert!(step(&mut st, &mut hub, &LIM, 1).is_err(), "a plain error: the next pass retries");
    assert!(st.refusal.is_none(), "no refusal recorded, no doubling wait");
    assert!(hub.shown.iter().any(|(n, _, w)| *n == 1 && w.contains("waiting for GitHub's rate limit")), "{:?}", hub.shown);
    hub.ff_error = None;
    hub.stopped = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Merged(vec![1]), "asked again at once when the stop is over");
}
