//! Tests of the `order` concern of the queue: see `core/order.rs`.
use super::*;
use crate::core::order::{self, ranks, sorted};
use crate::priority::{Attrs, Rule};
use crate::stacks::{Member, Standing};

pub(super) fn rule(name: &str, label: &str, priority: u32, interrupt: bool) -> Rule {
    Rule { name: name.into(), priority, label: Some(label.into()), author: None, title: None, files: None, interrupt }
}

/// A repository in which the pull requests named carry these labels.
pub(super) fn labelled(hub: &mut Fake, labels: &[(u64, &str)]) {
    for (n, l) in labels {
        hub.layout.attrs.insert(*n, Attrs { labels: vec![l.to_string()], ..Attrs::default() });
    }
}

pub(super) fn urgent(interrupt: bool) -> Limits {
    Limits { batch_max: 1, rules: vec![rule("urgent", "urgent", 3000, interrupt), rule("later", "later", 1000, false)], ..LIM }
}

#[test]
fn a_higher_priority_is_taken_before_older_pull_requests() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    labelled(&mut hub, &[(3, "urgent"), (1, "later")]);
    drain_with(&mut st, &mut hub, &urgent(false));
    // #3 first (high), then the medium ones oldest first, then #1 (low).
    assert_eq!(hub.tested, vec![vec![3], vec![2], vec![4], vec![1]]);
}

#[test]
fn the_author_and_the_priority_of_each_queued_pull_request_are_kept_while_it_is_queued() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    labelled(&mut hub, &[(2, "urgent")]);
    hub.layout.attrs.get_mut(&2).unwrap().author = "octo".into();
    hub.ci = Some(Verdict::Pending);
    step(&mut st, &mut hub, &urgent(false), 0).unwrap();
    assert_eq!(st.who.get(&2), Some(&("octo".to_string(), 3000)));
    assert_eq!(st.who.get(&1).map(|w| w.1), Some(2000), "no rule matched: medium");
    let queued = [Pr { number: 2, head_sha: String::new() }];
    order::note_who(&mut st, &urgent(false), &hub.layout, &queued);
    assert!(!st.who.contains_key(&1), "a pull request that left the queue is forgotten");
}

#[test]
fn a_number_outranks_a_word_and_a_pull_request_no_rule_matches_is_medium() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    labelled(&mut hub, &[(1, "urgent"), (2, "critical")]);
    let lim = Limits { rules: vec![rule("urgent", "urgent", 3000, false), rule("critical", "critical", 5000, false)], ..urgent(false) };
    drain_with(&mut st, &mut hub, &lim);
    assert_eq!(hub.tested, vec![vec![2], vec![1], vec![3]]);
}

#[test]
fn among_equals_the_one_that_entered_the_queue_first_goes_first_not_the_lower_number() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[5]));
    hub.own_checks.insert(5, Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Idle);
    // #3 is labelled later than #5, though its number is lower.
    hub.ready = vec![3, 5];
    hub.own_checks.insert(3, Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &LIM, 10).unwrap(), Did::Idle);
    hub.own_checks.clear();
    let lim = Limits { batch_max: 1, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 20).unwrap(), Did::Started(vec![5]));
    assert_eq!(st.entered, BTreeMap::from([(3, 10), (5, 0)]));
}

#[test]
fn a_pull_request_that_left_is_forgotten_and_comes_back_as_new() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.own_checks.insert(1, Verdict::Pending);
    hub.own_checks.insert(2, Verdict::Pending);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ready = vec![2];
    // Away for `ABSENT` steps in a row and for ten minutes: it left.
    for t in [5, 6, 7, 604] {
        step(&mut st, &mut hub, &LIM, t).unwrap();
    }
    assert_eq!(st.entered, BTreeMap::from([(1, 0), (2, 0)]));
    step(&mut st, &mut hub, &LIM, 605).unwrap();
    assert_eq!(st.entered, BTreeMap::from([(2, 0)]));
    assert!(st.away.is_empty() && st.missed.is_empty());
    hub.ready = vec![1, 2];
    step(&mut st, &mut hub, &LIM, 700).unwrap();
    assert_eq!(st.entered, BTreeMap::from([(1, 700), (2, 0)]));
}

#[test]
fn a_pull_request_away_for_many_steps_but_under_ten_minutes_keeps_its_place_and_its_count_of_stops() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.own_checks.insert(1, Verdict::Pending);
    hub.own_checks.insert(2, Verdict::Pending);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    st.interrupted.insert(1, 1);
    // A listing that lacks #1 for ten steps in a row over nine minutes (GitHub's search lagging): it is not forgotten.
    hub.ready = vec![2];
    for t in (60..=540).step_by(60) {
        step(&mut st, &mut hub, &LIM, t).unwrap();
    }
    assert!(st.missed[&1] >= 8, "{:?}", st.missed);
    hub.ready = vec![1, 2];
    step(&mut st, &mut hub, &LIM, 570).unwrap();
    assert_eq!(st.entered, BTreeMap::from([(1, 0), (2, 0)]));
    assert_eq!(st.interrupted, BTreeMap::from([(1, 1)]));
    assert!(st.missed.is_empty() && st.away.is_empty());
}

#[test]
fn a_pull_request_missing_from_one_listing_keeps_the_time_it_entered() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.own_checks.insert(1, Verdict::Pending);
    hub.own_checks.insert(2, Verdict::Pending);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    // One listing without #1 (GitHub's search lags, a page was short): it is not a new arrival when it is back.
    hub.ready = vec![2];
    step(&mut st, &mut hub, &LIM, 5).unwrap();
    hub.ready = vec![1, 2];
    step(&mut st, &mut hub, &LIM, 9).unwrap();
    assert_eq!(st.entered, BTreeMap::from([(1, 0), (2, 0)]));
    assert!(st.missed.is_empty());
}

#[test]
fn pull_requests_that_arrive_while_a_batch_is_under_test_enter_at_different_times() {
    let lim = Limits { batch_max: 1, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    hub.ci = Some(Verdict::Pending);
    // #5 is labelled first, #2 ten minutes later, both while #1 is being tested.
    hub.ready.push(5);
    assert_eq!(step(&mut st, &mut hub, &lim, 100).unwrap(), Did::Waiting(vec![1]));
    hub.ready.push(2);
    assert_eq!(step(&mut st, &mut hub, &lim, 700).unwrap(), Did::Waiting(vec![1]));
    assert_eq!(st.entered, BTreeMap::from([(1, 0), (2, 700), (5, 100)]));
    // The one that was labelled first goes first, though its number is higher.
    hub.ci = None;
    drain_with(&mut st, &mut hub, &lim);
    assert_eq!(hub.tested, vec![vec![1], vec![5], vec![2]]);
}

#[test]
fn an_older_state_without_the_entry_times_still_reads() {
    let st: State = serde_json::from_str(r#"{"cur":null,"pending":[]}"#).unwrap();
    assert!(st.entered.is_empty());
}

#[test]
fn by_default_a_higher_priority_waits_behind_the_batch_under_test_and_goes_first_after_it() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let lim = Limits { batch_max: 2, ..urgent(false) };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ready.push(3);
    hub.ci = Some(Verdict::Pending);
    labelled(&mut hub, &[(3, "urgent")]);
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Waiting(vec![1, 2]));
    assert!(hub.called_off.is_empty());
    hub.ci = None;
    drain_with(&mut st, &mut hub, &lim);
    assert_eq!(hub.tested, vec![vec![1, 2], vec![3]]);
    assert_eq!(hub.base, vec![1, 2, 3]);
}

#[test]
fn when_the_rule_allows_it_a_higher_priority_stops_the_test_and_the_batch_is_tested_again_after_it() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let lim = Limits { batch_max: 2, ..urgent(true) };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    let tip = st.cur.as_ref().unwrap().tip.clone();
    hub.ready.push(3);
    hub.ci = Some(Verdict::Pending);
    labelled(&mut hub, &[(3, "urgent")]);
    // 340 seconds into the test of the batch: that CI time is what the stop costs.
    assert_eq!(step(&mut st, &mut hub, &lim, 340).unwrap(), Did::Preempted(vec![1, 2], vec![3], 340));
    assert_eq!(hub.called_off, vec![tip]);
    assert!(st.cur.is_none() && hub.shown.iter().any(|(n, _, t)| *n == 1 && t.contains("stopped after 340s") && t.contains("#3") && t.contains("rule `urgent`")));
    hub.ci = None;
    drain_with(&mut st, &mut hub, &lim);
    assert_eq!(hub.tested, vec![vec![1, 2], vec![3], vec![1, 2]]);
    assert_eq!(hub.base, vec![3, 1, 2]);
}

#[test]
fn a_pull_request_that_does_not_outrank_every_member_of_the_batch_does_not_stop_it() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let lim = Limits { batch_max: 2, rules: vec![rule("urgent", "urgent", 3000, true), rule("high", "high", 3000, true)], ..LIM };
    labelled(&mut hub, &[(2, "high")]);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![2, 1]));
    hub.ready.push(3);
    labelled(&mut hub, &[(3, "urgent")]);
    hub.ci = Some(Verdict::Pending);
    // #3 is as high as #2 and not higher: the batch keeps its test.
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Waiting(vec![2, 1]));
    assert!(hub.called_off.is_empty());
}

#[test]
fn a_test_that_has_finished_is_not_stopped_and_neither_is_one_for_a_pull_request_that_cannot_go_in() {
    let lim = Limits { batch_max: 2, ..urgent(true) };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    hub.ready.push(3);
    labelled(&mut hub, &[(3, "urgent")]);
    // CI is green: the batch lands, nothing is stopped.
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Merged(vec![1]));
    assert!(hub.called_off.is_empty());

    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    step(&mut st, &mut hub, &lim, 0).unwrap();
    hub.ready.push(3);
    hub.ci = Some(Verdict::Pending);
    labelled(&mut hub, &[(3, "urgent")]);
    hub.held.insert(3, "review required".into());
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Waiting(vec![1]));
    hub.held.clear();
    hub.own_checks.insert(3, Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Waiting(vec![1]));
    assert!(hub.called_off.is_empty());
}

#[test]
fn a_member_of_a_stack_takes_the_priority_of_the_members_above_it() {
    let mut hub = Fake::new(&[1, 2, 3]);
    labelled(&mut hub, &[(2, "urgent")]);
    for (n, p) in [(1u64, None), (2, Some(1u64))] {
        hub.layout.stacks.members.insert(n, Member { number: n, head_sha: format!("h{n}"), head_ref: format!("b{n}"), base_ref: "main".into(), standing: Standing::Open });
        if let Some(p) = p {
            hub.layout.stacks.parent.insert(n, p);
        }
    }
    let ready = hub.ready().unwrap();
    let r = ranks(&urgent(false), &hub.layout, &ready);
    assert_eq!((r[&1].value, r[&2].value, r[&3].value), (3000, 3000, 2000));
    let st = State::default();
    assert_eq!(sorted(&st.entered, &urgent(false), &hub.layout, ready).iter().map(|p| p.number).collect::<Vec<_>>(), vec![1, 2, 3]);
}

#[test]
fn a_test_is_not_stopped_when_nothing_could_start_in_its_place() {
    let lim = Limits { batch_max: 2, ..urgent(true) };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ready.push(3);
    hub.ci = Some(Verdict::Pending);
    labelled(&mut hub, &[(3, "urgent")]);
    // Merging is frozen: stopping the test would only lose its CI time.
    hub.frozen = Some("release freeze".into());
    assert_eq!(step(&mut st, &mut hub, &lim, 10).unwrap(), Did::Waiting(vec![1, 2]));
    assert!(hub.called_off.is_empty() && st.cur.is_some());
    // GitHub refused to move the base and the wait is not over: the same.
    hub.frozen = None;
    st.refusal = Some(Refusal { why: "protected branch".into(), tries: 1, until: 100 });
    assert_eq!(step(&mut st, &mut hub, &lim, 50).unwrap(), Did::Waiting(vec![1, 2]));
    assert!(hub.called_off.is_empty());
    // Once a batch could start, it is stopped.
    assert_eq!(step(&mut st, &mut hub, &lim, 150).unwrap(), Did::Preempted(vec![1, 2], vec![3], 150));
    assert_eq!(hub.called_off.len(), 1);
}

#[test]
fn a_pull_request_that_cannot_go_in_is_asked_about_once_per_head_commit_not_every_pass() {
    let lim = Limits { batch_max: 2, ..urgent(true) };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ready.push(3);
    hub.ready.push(4);
    hub.ci = Some(Verdict::Pending);
    labelled(&mut hub, &[(3, "urgent"), (4, "urgent")]);
    hub.held.insert(3, "review required".into());
    hub.own_checks.insert(4, Verdict::Red);
    for t in 1..=6 {
        assert_eq!(step(&mut st, &mut hub, &lim, t * 10).unwrap(), Did::Waiting(vec![1, 2]));
    }
    // #3 was asked about once, #4 once, though six passes went by (the batch's own members never).
    assert_eq!(hub.holds_asked.iter().filter(|n| **n == 3).count(), 1, "{:?}", hub.holds_asked);
    assert_eq!(hub.checks_asked.iter().filter(|n| **n == 4).count(), 1, "{:?}", hub.checks_asked);
    // A new commit is asked about again; so is one whose checks have only not finished yet, after a while.
    hub.pushed.insert(3);
    step(&mut st, &mut hub, &lim, 70).unwrap();
    assert_eq!(hub.holds_asked.iter().filter(|n| **n == 3).count(), 2);
    let pending = hub.checks_asked.len();
    hub.pushed.insert(4);
    hub.own_checks.insert(4, Verdict::Pending);
    step(&mut st, &mut hub, &lim, 80).unwrap();
    step(&mut st, &mut hub, &lim, 100).unwrap();
    assert_eq!(hub.checks_asked.len(), pending + 1);
    step(&mut st, &mut hub, &lim, 80 + order::PROBE_AGAIN).unwrap();
    assert_eq!(hub.checks_asked.len(), pending + 2);
}

#[test]
fn a_pull_request_whose_changed_files_cannot_be_read_is_told_so_once_and_the_queue_goes_on() {
    let lim = Limits { batch_max: 1, rules: vec![files_rule(1000)], ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.layout.unread.insert(2, "it changes more than 3000 files, which is more than GitHub lists".into());
    hub.own_checks.insert(1, Verdict::Pending);
    hub.own_checks.insert(2, Verdict::Pending);
    for t in 0..3 {
        assert_eq!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Idle);
    }
    let said: Vec<&(u64, String, String)> = hub.shown.iter().filter(|(n, _, t)| *n == 2 && t.contains("3000 files")).collect();
    assert_eq!(said.len(), 1, "{:?}", hub.shown);
    assert!(said[0].2.contains("a rule on the changed files cannot be told to apply to it") && said[0].2.contains("lowest priority"));
    // Nothing else is held: the pull request goes in, at the lowest priority.
    hub.own_checks.clear();
    drain_with(&mut st, &mut hub, &lim);
    assert_eq!(hub.base, vec![1, 2]);
    // It is told again for a new commit, and forgotten when it can be read.
    hub.layout.unread.clear();
    hub.ready = vec![3];
    step(&mut st, &mut hub, &lim, 10).unwrap();
    assert!(st.unread.is_empty());
}

#[test]
fn changing_unread_heads_share_turns_with_a_stable_review_hold() {
    let lim = Limits { told: 5, rules: vec![files_rule(1000)], ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&(1..=10_000).collect::<Vec<_>>()));
    for n in 1..=5 {
        hub.layout.unread.insert(n, "files unavailable".into());
        hub.own_checks.insert(n, Verdict::Pending);
    }
    for n in 6..=10_000 {
        hub.held.insert(n, "review required".into());
    }
    let mut queued = hub.ready().unwrap();
    for t in 1..=3 {
        for p in &mut queued[..5] {
            p.head_sha = format!("{}{n}", ['h', 'n', 'p'][t as usize - 1], n = p.number);
        }
        step_on(&mut st, &mut hub, &lim, t, &queued).unwrap();
        assert_eq!(hub.status_attempts.len(), 5 * t as usize);
    }
    assert!(hub.shown.iter().any(|(n, _, why)| *n == 6 && why == "review required"));
    assert!(hub.shown.iter().any(|(n, _, why)| *n <= 5 && why.contains("lowest priority")));
}

#[test]
fn a_refused_unread_notice_is_retried_on_the_same_head() {
    let lim = Limits { rules: vec![files_rule(1000)], ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.layout.unread.insert(1, "files unavailable".into());
    hub.own_checks.insert(1, Verdict::Pending);
    hub.refuse_status_once.insert(1);
    step(&mut st, &mut hub, &lim, 1).unwrap();
    assert!(st.unread.is_empty());
    step(&mut st, &mut hub, &lim, backoff(1)).unwrap();
    assert_eq!(hub.status_attempts, [1]);
    for t in [1 + backoff(1), 2 + backoff(1)] {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert_eq!(hub.status_attempts, [1, 1]);
    assert!(hub.shown[0].2.contains("files unavailable"));
    assert!(st.shown.is_empty() && st.telling.wanted.is_empty());
}

#[test]
fn lifting_a_review_hold_keeps_the_unread_warning_until_its_write_succeeds() {
    let lim = Limits { rules: vec![files_rule(1000)], ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.layout.unread.insert(1, "files unavailable".into());
    hub.own_checks.insert(1, Verdict::Pending);
    hub.held.insert(1, "review required".into());
    step(&mut st, &mut hub, &lim, 1).unwrap();
    assert!(hub.shown[0].2.contains("review required") && hub.shown[0].2.contains("files unavailable"));
    hub.held.clear();
    hub.refuse_status_once.insert(1);
    for t in [2, 3, 2 + backoff(1), 3 + backoff(1)] {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert_eq!(hub.status_attempts, [1, 1, 1]);
    assert!(hub.shown[1].2.starts_with("files unavailable"));
    assert!(st.shown.is_empty() && st.tell_refused.is_empty());
}

pub(super) fn files_rule(priority: u32) -> Rule {
    Rule { name: "docs".into(), priority, label: None, author: None, title: None, files: Some("docs/*".into()), interrupt: false }
}

#[test]
fn an_unread_file_list_ranks_lowest_and_never_stops_a_test_even_when_a_later_rule_would() {
    // A rule on files comes first, then one on a label that may stop a test. #3 carries the label and its
    // files cannot be read: it cannot be told which of the two it is, so it gets the lowest rank and waits.
    let lim = Limits { batch_max: 2, rules: vec![files_rule(1000), rule("urgent", "urgent", 3000, true)], ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ready.push(3);
    hub.ci = Some(Verdict::Pending);
    labelled(&mut hub, &[(3, "urgent")]);
    hub.layout.unread.insert(3, "it changes more than 3000 files, which is more than GitHub lists".into());
    assert_eq!(step(&mut st, &mut hub, &lim, 340).unwrap(), Did::Waiting(vec![1, 2]));
    assert!(hub.called_off.is_empty());
    let rank = ranks(&lim, &hub.layout, &[Pr { number: 3, head_sha: "h3".into() }]);
    assert_eq!((rank[&3].value, rank[&3].interrupt, rank[&3].unread), (1000, false, true));
    // With the files known the label rule applies, and it stops the test.
    hub.layout.unread.clear();
    hub.layout.attrs.get_mut(&3).unwrap().files = Some(vec!["src/a.rs".into()]);
    assert!(matches!(step(&mut st, &mut hub, &lim, 400).unwrap(), Did::Preempted(..)));
}

fn waiting_with_a_held_urgent_one() -> (State, Fake, Limits) {
    let lim = Limits { batch_max: 2, ..urgent(true) };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ready.push(3);
    hub.ci = Some(Verdict::Pending);
    labelled(&mut hub, &[(3, "urgent")]);
    hub.held.insert(3, "review required".into());
    assert_eq!(step(&mut st, &mut hub, &lim, 10).unwrap(), Did::Waiting(vec![1, 2]));
    (st, hub, lim)
}

#[test]
fn a_held_pull_request_is_asked_again_when_it_changes_and_then_goes_in_ahead_of_the_test() {
    let (mut st, mut hub, lim) = waiting_with_a_held_urgent_one();
    assert_eq!(hub.holds_asked.iter().filter(|n| **n == 3).count(), 1);
    // A review approves it: no new commit, but GitHub moved its `updated_at`. Inside the floor it is
    // not asked; after it, it is, and it stops the test.
    hub.held.clear();
    hub.layout.attrs.get_mut(&3).unwrap().updated = "2026-01-01T00:05:00Z".into();
    assert_eq!(step(&mut st, &mut hub, &lim, 10 + order::PROBE_AGAIN - 1).unwrap(), Did::Waiting(vec![1, 2]));
    assert_eq!(hub.holds_asked.iter().filter(|n| **n == 3).count(), 1);
    assert!(matches!(step(&mut st, &mut hub, &lim, 10 + order::PROBE_AGAIN).unwrap(), Did::Preempted(_, by, _) if by == vec![3]));
}

#[test]
fn a_held_pull_request_is_asked_again_when_something_landed_and_at_the_latest_after_a_while() {
    let (mut st, mut hub, lim) = waiting_with_a_held_urgent_one();
    // Nothing changed about it, nothing landed: not asked again before the ceiling.
    for t in [200, 400, 600, 800] {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert_eq!(hub.holds_asked.iter().filter(|n| **n == 3).count(), 1);
    // Something landed (a dependency of it may have been that): asked again.
    st.landings += 1;
    step(&mut st, &mut hub, &lim, 810).unwrap();
    assert_eq!(hub.holds_asked.iter().filter(|n| **n == 3).count(), 2);
    // And with nothing known to have changed, it is asked once in a while all the same.
    step(&mut st, &mut hub, &lim, 810 + order::PROBE_CEILING).unwrap();
    assert_eq!(hub.holds_asked.iter().filter(|n| **n == 3).count(), 3);
}

#[test]
fn failed_checks_stay_settled_for_the_head_commit_whatever_else_changes() {
    let (mut st, mut hub, lim) = waiting_with_a_held_urgent_one();
    hub.held.clear();
    hub.layout.attrs.get_mut(&3).unwrap().updated = "approved".into();
    hub.own_checks.insert(3, Verdict::Red);
    step(&mut st, &mut hub, &lim, 10 + order::PROBE_AGAIN).unwrap();
    assert_eq!(hub.checks_asked.iter().filter(|n| **n == 3).count(), 1);
    hub.layout.attrs.get_mut(&3).unwrap().updated = "later".into();
    st.landings += 3;
    for t in [500, 1500, 3000] {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert_eq!(hub.checks_asked.iter().filter(|n| **n == 3).count(), 1);
    // A new commit is asked about.
    hub.pushed.insert(3);
    step(&mut st, &mut hub, &lim, 3001).unwrap();
    assert_eq!(hub.checks_asked.iter().filter(|n| **n == 3).count(), 2);
}

#[test]
fn a_pull_request_an_earlier_rule_decides_is_not_demoted_for_an_unread_file_list_and_is_not_told_so() {
    // The label rule comes first and matches: the files are only unknown for the rules after it.
    let lim = Limits { batch_max: 2, rules: vec![rule("urgent", "urgent", 3000, true), files_rule(1000)], ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ready.push(3);
    hub.ci = Some(Verdict::Pending);
    labelled(&mut hub, &[(3, "urgent")]);
    hub.layout.unread.insert(3, "it changes more than 3000 files, which is more than GitHub lists".into());
    assert!(matches!(step(&mut st, &mut hub, &lim, 340).unwrap(), Did::Preempted(_, by, _) if by == vec![3]));
    assert!(hub.shown.iter().all(|(n, _, t)| *n != 3 || !t.contains("3000 files")), "{:?}", hub.shown);
    assert!(st.unread.is_empty());
    // The same when the queue is idle and looks at what to take next: #1 is decided by the label rule, so
    // its unread list is nobody's business; #2 is not, and is told.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    labelled(&mut hub, &[(1, "urgent")]);
    for n in [1, 2] {
        hub.layout.unread.insert(n, "it changes more than 3000 files, which is more than GitHub lists".into());
    }
    step(&mut st, &mut hub, &lim, 0).unwrap();
    assert!(hub.shown.iter().all(|(n, _, t)| *n != 1 || !t.contains("3000 files")), "{:?}", hub.shown);
    assert!(hub.shown.iter().any(|(n, _, t)| *n == 2 && t.contains("3000 files")), "{:?}", hub.shown);
    assert_eq!(st.unread.keys().copied().collect::<Vec<_>>(), vec![2]);
}

#[test]
fn a_test_is_stopped_at_most_as_often_as_the_setting_says_and_then_runs_to_its_verdict() {
    let lim = Limits { batch_max: 2, max_interruptions: 1, ..urgent(true) };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ready.push(3);
    hub.ci = Some(Verdict::Pending);
    labelled(&mut hub, &[(3, "urgent")]);
    // The first urgent pull request stops it, as often as the setting allows.
    assert!(matches!(step(&mut st, &mut hub, &lim, 100).unwrap(), Did::Preempted(_, by, _) if by == vec![3]));
    assert_eq!(st.interrupted, BTreeMap::from([(1, 1), (2, 1)]));
    // #3 goes first, then the batch is tested again.
    hub.ci = None;
    assert_eq!(step(&mut st, &mut hub, &lim, 101).unwrap(), Did::Started(vec![3]));
    assert_eq!(step(&mut st, &mut hub, &lim, 102).unwrap(), Did::Merged(vec![3]));
    assert_eq!(step(&mut st, &mut hub, &lim, 103).unwrap(), Did::Started(vec![1, 2]));
    // A steady supply: another one comes while the batch is under test again. It does not stop it now.
    hub.ready.push(4);
    hub.ci = Some(Verdict::Pending);
    labelled(&mut hub, &[(4, "urgent")]);
    for t in [200, 300, 400] {
        assert_eq!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Waiting(vec![1, 2]));
    }
    assert_eq!(hub.called_off.len(), 1);
    // The batch gets its verdict, lands, and the interrupter goes next.
    hub.ci = None;
    assert_eq!(step(&mut st, &mut hub, &lim, 401).unwrap(), Did::Merged(vec![1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 402).unwrap(), Did::Started(vec![4]));
    // What landed is forgotten once the queue forgets it.
    for t in [403, 404, 405, 1100] {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert!(st.interrupted.is_empty(), "{:?}", st.interrupted);
}

#[test]
fn a_setting_of_zero_never_stops_a_test() {
    let lim = Limits { batch_max: 2, max_interruptions: 0, ..urgent(true) };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    step(&mut st, &mut hub, &lim, 0).unwrap();
    hub.ready.push(3);
    hub.ci = Some(Verdict::Pending);
    labelled(&mut hub, &[(3, "urgent")]);
    assert_eq!(step(&mut st, &mut hub, &lim, 100).unwrap(), Did::Waiting(vec![1, 2]));
}

#[test]
fn a_thousand_held_pull_requests_are_not_a_thousand_questions_in_one_step() {
    let lim = Limits { batch_max: 2, ..urgent(true) };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    hub.ci = Some(Verdict::Pending);
    for n in 3..=1002u64 {
        hub.ready.push(n);
        labelled(&mut hub, &[(n, "urgent")]);
        hub.held.insert(n, "review required".into());
    }
    assert_eq!(step(&mut st, &mut hub, &lim, 10).unwrap(), Did::Waiting(vec![1, 2]));
    // One step asks about as many as its budget says, no more.
    let waiting_asked = |hub: &Fake| hub.holds_asked.iter().filter(|n| **n > 2).count();
    assert_eq!(waiting_asked(&hub), order::PROBE_BUDGET);
    // The next steps ask about the ones not asked yet (what was asked stands), until every one is known.
    for t in 11..=200 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    let mut asked: Vec<u64> = hub.holds_asked.iter().copied().filter(|n| *n > 2).collect();
    let all = asked.len();
    asked.sort_unstable();
    asked.dedup();
    assert_eq!((asked.len(), all), (1000, 1000));
    assert_eq!(st.probed.len(), 1000);
}

#[test]
fn a_pull_request_is_forgotten_after_three_misses_and_six_hundred_seconds_away() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.own_checks.insert(1, Verdict::Pending);
    hub.own_checks.insert(2, Verdict::Pending);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.ready = vec![2];
    for t in [600, 601, 1200] {
        step(&mut st, &mut hub, &LIM, t).unwrap();
    }
    assert_eq!(st.entered, BTreeMap::from([(2, 0)]));
    assert!(st.away.is_empty() && st.missed.is_empty());
    hub.ready = vec![1, 2];
    step(&mut st, &mut hub, &LIM, 1201).unwrap();
    assert_eq!(st.entered, BTreeMap::from([(1, 1201), (2, 0)]));
    assert!(st.away.is_empty() && st.missed.is_empty());
}
