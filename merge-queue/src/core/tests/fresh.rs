//! Tests of what is asked of GitHub by number just before a batch is built and just before it lands:
//! the pass's listing can be minutes old, so a commit pushed, a label taken off, a close or a draft
//! toggle inside that window must not be built in or landed. The listing a step is handed is the
//! stale one here; `Fake::fresh` answers with what the fake repository holds at that moment.
use super::*;

/// What a pass would have read: the listing, taken before the change under test.
fn listed(hub: &mut Fake) -> Vec<Pr> {
    hub.ready().unwrap()
}

/// A change GitHub makes to pull request #2 after the listing was read: (what, the change).
fn changes() -> Vec<(&'static str, fn(&mut Fake))> {
    vec![
        ("a commit pushed", |h| {
            h.pushed.insert(2);
        }),
        ("the label taken off", |h| h.ready.retain(|n| *n != 2)),
        ("closed, label still on", |h| {
            h.closed.insert(2);
        }),
        ("made a draft", |h| {
            h.drafts.insert(2);
        }),
        ("moved to another base", |h| {
            h.moved_base.insert(2);
        }),
        ("gone from GitHub", |h| {
            h.missing.insert(2);
        }),
    ]
}

#[test]
fn the_hub_answers_for_every_pull_request_that_exists_and_the_core_judges_the_label_the_base_and_the_state() {
    // #7 is a lower part of a stack: open, on another branch, no label. #8 is merged. #9 is not there.
    let mut hub = Fake::new(&[1, 2]);
    hub.base.push(8);
    hub.moved_base.insert(7);
    hub.missing.insert(9);
    let got = hub.fresh(&[1, 7, 8, 9]).unwrap();
    let by: Vec<(u64, String, bool, PrState)> = got.iter().map(|p| (p.number, p.base.clone(), p.labels.iter().any(|l| l == "ready-to-merge"), p.state)).collect();
    assert_eq!(by, vec![(1, "main".to_string(), true, PrState::Open), (7, "release".to_string(), false, PrState::Open), (8, "main".to_string(), false, PrState::Merged)]);
    // The judgement is the core's: of these asked as members, one that is open, labelled, on the base, not a draft and unchanged stays.
    let members: Vec<Pr> = [1, 2, 7, 8, 9].iter().map(|n| Pr { number: *n, head_sha: format!("h{n}") }).collect();
    let (kept, gone) = super::super::gate::fresh_split(&State::default(), &mut hub, &members).unwrap();
    assert_eq!((kept.iter().map(|p| p.number).collect::<Vec<_>>(), gone.iter().map(|g| g.0).collect::<Vec<_>>()), (vec![1, 2], vec![7, 8, 9]));
    assert!(gone[2].1.contains("could not read #9"), "{gone:?}");
}

#[test]
fn two_unread_members_leave_the_batch_but_only_one_is_told_per_slot() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let stale = listed(&mut hub);
    hub.missing.extend([1, 2]);
    step_on(&mut st, &mut hub, &Limits { told: 1, ..LIM }, 1, &stale).unwrap();
    assert_eq!(hub.status_attempts, [1]);
    assert!(hub.shown[0].2.contains("could not read #1"));
    assert!(hub.tested.is_empty() && hub.base.is_empty());
    assert_eq!(st.telling.left, 0);
}

#[test]
fn a_change_inside_the_blind_window_keeps_a_pull_request_out_of_the_batch() {
    for (what, change) in changes() {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
        let stale = listed(&mut hub);
        change(&mut hub);
        // The step is handed the listing from before; it asks GitHub about the members itself.
        let d = step_on(&mut st, &mut hub, &LIM, 0, &stale).unwrap();
        assert_eq!(d, Did::Started(vec![1, 3]), "{what}: #2 is not built in");
        assert_eq!(hub.tested, vec![vec![1, 3]], "{what}");
        assert_eq!(hub.fresh_calls, vec![vec![1, 2, 3]], "{what}: one request for the batch start, about its members");
        assert_eq!(st.cur.as_ref().map(|b| b.heads.clone()), Some(vec!["h1".to_string(), "h3".to_string()]), "{what}");
    }
}

#[test]
fn when_every_member_changed_nothing_is_built_and_each_is_said() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let stale = listed(&mut hub);
    hub.ready.clear();
    match step_on(&mut st, &mut hub, &LIM, 0, &stale).unwrap() {
        Did::Held(h) => assert_eq!(h.iter().map(|x| x.0).collect::<Vec<_>>(), vec![1, 2]),
        d => panic!("{d:?}"),
    }
    assert!(hub.tested.is_empty() && st.cur.is_none());
    assert_eq!(hub.fresh_calls.len(), 1);
}

#[test]
fn a_change_inside_the_blind_window_stops_the_landing_and_the_rest_goes_on() {
    for (what, change) in changes() {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
        assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2, 3]));
        // CI is green on the batch; the pass's listing still says every member is ready and as it was.
        let stale = listed(&mut hub);
        change(&mut hub);
        hub.fresh_calls.clear();
        let d = step_on(&mut st, &mut hub, &LIM, 1, &stale).unwrap();
        assert_eq!(d, Did::CalledOff(vec![1, 3], vec![2]), "{what}");
        assert_eq!((hub.base.clone(), hub.ff_calls, hub.landed.len()), (vec![], 0, 0), "{what}: the base branch was not moved");
        assert!(st.cur.is_none(), "{what}");
        assert_eq!(st.pending.front().map(|p| &p.prs), Some(&vec![1, 3]), "{what}: the others are built again without it");
        assert_eq!(hub.fresh_calls, vec![vec![1, 2, 3]], "{what}: one request for the landing");
        // ... and they do land, without it.
        drain(&mut st, &mut hub);
        assert!(hub.base.starts_with(&[1, 3]), "{what}: {:?}", hub.base);
    }
}

#[test]
fn a_landing_costs_one_request_and_tells_the_hub_what_landed() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(hub.fresh_calls.len(), 1, "the batch start asked once");
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![1, 2]));
    assert_eq!((hub.fresh_calls.len(), hub.landed.clone()), (2, vec![vec![1, 2]]), "and the landing once more");
}

#[test]
fn a_batch_that_needs_no_test_asks_before_it_is_built_and_again_before_the_base_moves() {
    // Content CI already passed on lands in the same step that builds it, and what is landed is read last of all: a
    // push or a label taken off while it was built is not one it may land with.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.up_to_date.insert(1, vec![]);
    let d = step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert!(matches!(d, Did::MergedAsTested(..)), "{d:?}");
    assert_eq!(hub.fresh_calls.len(), 2);
    assert_eq!(hub.landed, vec![vec![1]]);
}

#[test]
fn a_member_with_an_unknown_head_is_not_compared_on_it() {
    // A state written before heads were kept has none: the member must still be open and labelled.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    st.cur.as_mut().unwrap().heads.clear();
    hub.pushed.insert(2);
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![1, 2]));
}

#[test]
fn an_answer_that_did_not_come_builds_nothing_and_lands_nothing() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.fresh_fails = true;
    assert!(step(&mut st, &mut hub, &LIM, 0).unwrap_err().contains("did not answer"));
    assert!(hub.tested.is_empty() && st.cur.is_none());
    hub.fresh_fails = false;
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Started(vec![1, 2]));
    hub.fresh_fails = true;
    assert!(step(&mut st, &mut hub, &LIM, 2).is_err());
    assert_eq!((hub.base.clone(), hub.ff_calls), (vec![], 0));
    assert!(st.cur.is_some(), "the state is as it was: the next pass asks again");
}

#[test]
fn a_label_that_github_spells_in_another_case_counts_in_every_alphabet_not_only_ascii() {
    let mut hub = Fake::new(&[1, 2]);
    hub.spelled = true;
    let members: Vec<Pr> = [1, 2].iter().map(|n| Pr { number: *n, head_sha: format!("h{n}") }).collect();
    let (kept, gone) = super::super::gate::fresh_split(&State::default(), &mut hub, &members).unwrap();
    assert_eq!((kept.len(), gone.len()), (2, 0), "the same label to GitHub is the same label here");
    // And one that is another label is not.
    hub.ready.clear();
    let (kept, gone) = super::super::gate::fresh_split(&State::default(), &mut hub, &members).unwrap();
    assert_eq!((kept.len(), gone.len()), (0, 2));
}
