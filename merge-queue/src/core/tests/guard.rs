//! What must hold whatever else goes wrong: a queue that cannot read what stops it does not start
//! and does not land, a pause made a moment ago stops the landing that was about to happen, a
//! dry run changes nothing, and one pass writes on no more pull requests than its budget.
use super::*;
use crate::core::rules::PauseRec;

fn paused(reason: &str) -> Rules {
    Rules { pause: Some(PauseRec { repo: None, base: None, reason: reason.into(), since: 1 }), ..Rules::default() }
}

fn told(hub: &Fake, pr: u64) -> Vec<&str> {
    hub.shown.iter().filter(|s| s.0 == pr).map(|s| s.2.as_str()).collect()
}

// The original full stop is now a pause. An issue freeze alone permits testing.
#[test]
fn a_frozen_repository_starts_nothing_and_resumes_when_it_thaws() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.frozen = Some("frozen by #9".into());
    hub.rules = paused("frozen by #9");
    for t in 0..3 {
        assert_eq!(step(&mut st, &mut hub, &LIM, t).unwrap(), Did::Paused("frozen by #9".into()));
    }
    assert!(hub.tested.is_empty() && hub.commits.is_empty() && hub.base.is_empty());
    assert_eq!(hub.shown.len(), 2, "each pull request is told once");
    for n in [1, 2] {
        assert_eq!(told(&hub, n), ["the merge queue is paused: frozen by #9"]);
    }
    hub.frozen = None;
    hub.rules = Rules::default();
    assert_eq!(drain(&mut st, &mut hub), vec![Did::Started(vec![1, 2]), Did::Merged(vec![1, 2])]);
}

#[test]
fn nothing_starts_while_what_pauses_and_freezes_the_queue_cannot_be_read_and_each_pull_request_is_told() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.rules_err = Some("state/queue/holds.json cannot be understood".into());
    for t in 0..5 {
        match step(&mut st, &mut hub, &LIM, t).unwrap() {
            Did::Paused(why) => assert!(why.contains("could not be read") && why.contains("holds.json cannot be understood") && why.contains("nothing lands"), "{why}"),
            other => panic!("the queue went on without knowing what stops it: {other:?}"),
        }
    }
    assert!(hub.tested.is_empty() && hub.commits.is_empty() && hub.base.is_empty() && hub.ff_calls == 0, "nothing was built, tested or landed");
    assert_eq!(told(&hub, 1).len(), 1, "told once, not at every step: {:?}", hub.shown);
    assert!(told(&hub, 1)[0].starts_with("the merge queue is paused: what pauses and freezes the queue could not be read"), "{:?}", told(&hub, 1));
    assert_eq!(st.rules_unread, 5, "the passes without an answer are counted, for the overview to say");
    // Read again: the count starts over and the queue goes on.
    hub.rules_err = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, 9).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(st.rules_unread, 0);
}

#[test]
fn nothing_lands_while_what_pauses_and_freezes_the_queue_cannot_be_read_even_for_a_green_batch() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    hub.rules_err = Some("the configured freezes cannot be read".into());
    // The batch is green (its runs have ended), and would land at once if the rules were open.
    assert!(matches!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Paused(_)));
    assert!(hub.base.is_empty() && hub.ff_calls == 0, "it must not move the base while it cannot tell whether a pause is in force");
    assert!(st.cur.is_some(), "the batch keeps its place");
    // One that is still running is called off, like under a pause, and keeps its place at the front.
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    assert!(matches!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Paused(_)));
    assert_eq!((hub.called_off.len(), st.pending.front().map(|p| p.prs.clone())), (1, Some(vec![1])));
    hub.going = false;
    hub.ci = None;
    hub.rules_err = None;
    assert_eq!(drain(&mut st, &mut hub), vec![Did::Started(vec![1]), Did::Merged(vec![1])]);
}

#[test]
fn a_pause_made_after_the_step_began_stops_the_landing_it_was_about_to_do() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    // The rules read at the start of the step say nothing is stopped; a person pauses before the move.
    hub.later = Some(Ok((paused("CI incident"), 1)));
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Paused("CI incident".into()));
    assert_eq!((hub.ff_calls, hub.base.clone()), (0, vec![]), "the base was not moved");
    assert!(st.cur.is_some() && st.refusal.is_none(), "no refusal is made of it: the batch waits for the resume");
    hub.later = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Merged(vec![1]));
}

#[test]
fn a_pause_made_after_the_step_began_stops_the_test_it_was_about_to_start_and_the_landing_without_one() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.later = Some(Ok((paused("deploy"), 0)));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Paused("deploy".into()));
    assert!(hub.tested.is_empty() && st.cur.is_none(), "the test branch was not pushed");
    // Content CI already passed on lands without a test: that door is shut too.
    hub.later = None;
    assert_eq!(drain(&mut st, &mut hub), vec![Did::Started(vec![1]), Did::Merged(vec![1])]);
    let mut again = Fake::new(&[1]);
    let mut st2 = State { known: st.known.clone(), ..State::default() };
    st2.known.push_back((format!("t{:?}", vec![1u64]), true));
    // It begins after the look at the start of the step: the move without a test is the one stopped.
    again.later = Some(Ok((paused("deploy"), 10)));
    again.later_after = 1;
    assert_eq!(step(&mut st2, &mut again, &LIM, 10).unwrap(), Did::Paused("deploy".into()));
    assert_eq!((again.ff_calls, again.later_asked), (0, 2));
    // And a test that was about to be pushed.
    let (mut st3, mut third) = (State::default(), Fake::new(&[1]));
    third.later = Some(Ok((paused("deploy"), 20)));
    third.later_after = 1;
    assert_eq!(step(&mut st3, &mut third, &LIM, 20).unwrap(), Did::Paused("deploy".into()));
    assert!(third.tested.is_empty() && st3.cur.is_none(), "the test branch was not pushed");
}

#[test]
fn a_dry_run_with_a_batch_going_shows_paused_and_not_an_error() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    hub.rules = paused("CI incident");
    hub.read_only = true;
    let before = st.clone();
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Paused("CI incident".into()));
    assert!(hub.called_off.is_empty(), "a dry run cancels nothing");
    assert_eq!(st.cur, before.cur, "and does not take the batch off the test branch in what it remembers");
}

#[test]
fn resuming_tells_only_the_pull_requests_that_are_still_queued() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.rules = paused("deploy");
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    // #2 left while the queue was paused (its label was taken off); the others stay.
    hub.ready.retain(|n| *n != 2);
    hub.rules = Rules::default();
    step(&mut st, &mut hub, &LIM, 1).unwrap();
    assert_eq!(told(&hub, 1), vec!["the merge queue is paused: deploy", "in the merge queue"]);
    assert_eq!(told(&hub, 3), vec!["the merge queue is paused: deploy", "in the merge queue"]);
    assert_eq!(told(&hub, 2), vec!["the merge queue is paused: deploy"], "nothing is written on a pull request that is no longer in the queue");
    assert!(!st.shown.contains_key(&2), "and it is forgotten");
}

#[test]
fn a_pass_writes_on_no_more_pull_requests_than_its_one_budget_when_the_queue_resumes() {
    let lim = Limits { told: 5, batch_max: 1, ..LIM };
    let all: Vec<u64> = (1..=12).collect();
    let (mut st, mut hub) = (State::default(), Fake::new(&all));
    hub.rules = paused("deploy");
    for t in 0..4 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert_eq!(hub.shown.len(), 12, "everyone told the pause");
    hub.shown.clear();
    hub.rules = Rules::default();
    let mut per_pass = Vec::new();
    for t in 10..20 {
        // What it writes on the pull requests that wait (the outcome of a batch that landed is not one of them).
        let before = hub.shown.iter().filter(|s| s.2 == "in the merge queue").count();
        step(&mut st, &mut hub, &lim, t).unwrap();
        per_pass.push(hub.shown.iter().filter(|s| s.2 == "in the merge queue").count() - before);
    }
    assert!(per_pass.iter().all(|n| *n <= 5), "a pass wrote on more pull requests than one budget of 5: {per_pass:?}");
    assert!(per_pass.iter().sum::<usize>() >= 12, "and all were told in the end: {per_pass:?}");
    assert!(st.shown.is_empty());
}

#[test]
fn a_long_queue_is_told_of_a_pause_front_first_and_in_order_a_few_each_pass() {
    let lim = Limits { told: 5, ..LIM };
    let all: Vec<u64> = (1..=12).collect();
    let (mut st, mut hub) = (State::default(), Fake::new(&all));
    hub.rules = paused("deploy");
    let mut rounds: Vec<Vec<u64>> = Vec::new();
    for t in 0..4 {
        let before = hub.shown.len();
        step(&mut st, &mut hub, &lim, t).unwrap();
        rounds.push(hub.shown[before..].iter().map(|s| s.0).collect());
    }
    assert_eq!(rounds, vec![vec![1, 2, 3, 4, 5], vec![6, 7, 8, 9, 10], vec![11, 12], vec![]], "tail of {} takes {} passes at 5 a pass", all.len(), all.len().div_ceil(5));
}

#[test]
fn a_batch_kept_from_a_state_without_heads_is_still_checked_against_the_queue() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    // The state of a version that did not keep heads: the batch is not compared with them.
    st.cur.as_mut().unwrap().heads.clear();
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    hub.ready.retain(|n| *n != 2);
    match step(&mut st, &mut hub, &LIM, 1).unwrap() {
        Did::CalledOff(kept, gone) => assert_eq!((kept, gone), (vec![1], vec![2])),
        other => panic!("a pull request left while the batch ran, and nothing noticed: {other:?}"),
    }
}

fn at(t: &str) -> u64 {
    crate::schedule::parse_instant(t, &crate::schedule::Zone::UTC).unwrap()
}

fn rules(toml: &str) -> Rules {
    crate::core::rules::rules_for(&toml::from_str(toml).unwrap(), &crate::core::rules::Book::default(), "o/r", "main").unwrap()
}

fn facts(entries: &[(u64, &[&str])]) -> BTreeMap<u64, Facts> {
    entries.iter().map(|(n, l)| (*n, Facts { base: "main".into(), author: "a".into(), labels: l.iter().map(|x| x.to_string()).collect(), ..Default::default() })).collect()
}

const RELEASE: &str = "[[freeze]]\nreason = \"release\"\nstarts = \"2026-12-24T18:00:00Z\"\nends = \"2026-12-25T06:00:00Z\"\n";
const UNTIL: &str = "frozen: release (until 2026-12-25T06:00:00Z)";
const WORK: &str = "[[schedule]]\nname = \"work\"\ndays = \"Mon-Fri\"\nhours = \"09:00-11:00\"\n";

#[test]
fn a_freeze_made_after_the_step_began_stops_the_landing_it_was_about_to_do() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert_eq!(step(&mut st, &mut hub, &LIM, at("2026-12-24T17:00:00Z")).unwrap(), Did::Started(vec![1]));
    // The rules read at the start of the step stop nothing; the freeze is made before the move.
    hub.later = Some(Ok((rules(RELEASE), at("2026-12-24T18:00:01Z"))));
    assert_eq!(step(&mut st, &mut hub, &LIM, at("2026-12-24T17:59:59Z")).unwrap(), Did::Frozen(UNTIL.into()));
    assert_eq!((hub.ff_calls, hub.base.clone()), (0, vec![]), "the base was not moved");
    assert!(st.cur.is_some() && st.refusal.is_none(), "no refusal is made of it: the batch waits for the end of the freeze");
    hub.later = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, at("2026-12-24T18:00:02Z")).unwrap(), Did::Merged(vec![1]));
}

#[test]
fn a_merge_window_that_closed_after_the_step_began_stops_the_landing_it_was_about_to_do() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.rules = rules(WORK);
    // Monday 2026-12-21, window 09:00-11:00: the step begins inside it and the move is a second late.
    assert_eq!(step(&mut st, &mut hub, &LIM, at("2026-12-21T10:00:00Z")).unwrap(), Did::Started(vec![1]));
    hub.later = Some(Ok((rules(WORK), at("2026-12-21T11:00:00Z"))));
    let want = "waiting_schedule: the merge window of work is closed, it opens 2026-12-22T09:00:00Z";
    assert_eq!(step(&mut st, &mut hub, &LIM, at("2026-12-21T10:59:59Z")).unwrap(), Did::Scheduled(vec![1], want.into()));
    assert_eq!((hub.ff_calls, hub.base.clone()), (0, vec![]), "the base was not moved");
    hub.later = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, at("2026-12-21T10:59:59Z")).unwrap(), Did::Merged(vec![1]));
}

#[test]
fn the_landing_without_a_test_gets_the_same_last_look() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert_eq!(drain(&mut st, &mut hub), vec![Did::Started(vec![1]), Did::Merged(vec![1])]);
    // The content CI passed on comes round again, and is built and landed without a test.
    let (mut again, mut second) = (State { known: st.known.clone(), ..State::default() }, Fake::new(&[1]));
    again.known.push_back((format!("t{:?}", vec![1u64]), true));
    second.later = Some(Ok((rules(RELEASE), at("2026-12-24T19:00:00Z"))));
    // The look before the build is the first, the one before the move the second: it sees the freeze.
    second.later_after = 1;
    assert_eq!(step(&mut again, &mut second, &LIM, at("2026-12-24T17:00:00Z")).unwrap(), Did::Frozen(UNTIL.into()));
    assert_eq!((second.ff_calls, second.later_asked), (0, 2));
    second.later = None;
    assert_eq!(drain(&mut again, &mut second), vec![Did::MergedKnown(vec![1])]);
}

#[test]
fn rules_that_cannot_be_read_at_the_last_look_hold_the_landing() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    hub.later = Some(Err("holds.json cannot be understood".into()));
    match step(&mut st, &mut hub, &LIM, 1).unwrap() {
        Did::Paused(why) => assert!(why.contains("could not be read") && why.contains("holds.json cannot be understood") && why.contains("nothing lands"), "{why}"),
        other => panic!("it landed or went on without knowing what stops it: {other:?}"),
    }
    assert_eq!(hub.ff_calls, 0);
    hub.later = None;
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Merged(vec![1]));
}

#[test]
fn a_freeze_made_after_the_step_began_that_holds_back_only_some_members_stops_the_landing_and_the_next_step_sorts_it_out() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.facts = facts(&[(1, &[]), (2, &["hotfix-hold"])]);
    assert_eq!(step(&mut st, &mut hub, &LIM, at("2026-12-24T17:00:00Z")).unwrap(), Did::Started(vec![1, 2]));
    let only_2 = "[[freeze]]\nreason = \"hold the risky one\"\nlabels = [\"hotfix-hold\"]\n";
    hub.later = Some(Ok((rules(only_2), at("2026-12-24T17:00:01Z"))));
    assert!(matches!(step(&mut st, &mut hub, &LIM, at("2026-12-24T17:00:00Z")).unwrap(), Did::Frozen(_)));
    assert_eq!(hub.ff_calls, 0, "not even the member that is free goes alone: the next step reads the rules and decides");
    // The next step reads the freeze as the rules of the step, and puts the held member aside.
    hub.later = None;
    hub.rules = rules(only_2);
    assert!(matches!(step(&mut st, &mut hub, &LIM, at("2026-12-24T17:00:02Z")).unwrap(), Did::Yielded(kept, aside, _) if kept == vec![1] && aside == vec![2]));
}

#[test]
fn a_freeze_made_after_the_step_began_does_not_stop_a_test_and_one_that_names_other_pull_requests_does_not_stop_a_landing() {
    // Testing goes on under a freeze: only a pause stops the test from starting.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.later = Some(Ok((rules(RELEASE), at("2026-12-24T19:00:00Z"))));
    assert_eq!(step(&mut st, &mut hub, &LIM, at("2026-12-24T17:00:00Z")).unwrap(), Did::Started(vec![1]));
    assert_eq!(hub.tested, vec![vec![1]]);
    // A freeze whose scope is another label holds nothing back here.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.facts = facts(&[(1, &[])]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    hub.later = Some(Ok((rules("[[freeze]]\nreason = \"other\"\nlabels = [\"hotfix-hold\"]\n"), 1)));
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![1]));
}
