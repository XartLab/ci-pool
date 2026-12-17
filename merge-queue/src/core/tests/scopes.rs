//! The queue with scopes: who is batched together, what CI is told, and that nothing changes
//! when no scope is declared.
use super::*;
use crate::scopes::{PrScopes, Picture};

fn sc(n: &[&str], barrier: bool) -> PrScopes {
    PrScopes { names: n.iter().map(|s| s.to_string()).collect(), barrier, waiting: None, why: None, outside: false }
}
fn lim(max: usize) -> Limits {
    Limits { batch_max: max, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: crate::core::Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: Default::default() }
}

#[test]
fn a_batch_is_filled_by_scope_and_the_batch_is_told_what_it_holds() {
    let mut hub = Fake::new(&[1, 2, 3, 4]);
    hub.picture = Picture { by_pr: [(1, sc(&["web"], false)), (2, sc(&["api"], false)), (3, sc(&["web"], false)), (4, sc(&["docs"], false))].into() };
    let mut state = State::default();
    assert_eq!(step(&mut state, &mut hub, &lim(2), 0).unwrap(), Did::Started(vec![1, 3]));
    let (tip, meta) = hub.published.last().unwrap().clone();
    assert_eq!(tip, state.cur.as_ref().unwrap().tip);
    assert_eq!(meta.scopes, ["web"]);
    assert_eq!(meta.pull_requests.iter().map(|p| p.number).collect::<Vec<_>>(), [1, 3]);
    assert_eq!(meta.checking_base_sha, state.cur.as_ref().unwrap().base_sha);
}

#[test]
fn a_batch_keeps_which_members_touch_each_of_its_scopes() {
    let mut hub = Fake::new(&[1, 2]);
    hub.picture = Picture { by_pr: [(1, sc(&["web", "api"], false)), (2, sc(&["web"], false))].into() };
    let mut state = State::default();
    assert_eq!(step(&mut state, &mut hub, &lim(2), 0).unwrap(), Did::Started(vec![1, 2]));
    let by = &state.cur.as_ref().unwrap().by_scope;
    assert_eq!((by.get("api"), by.get("web")), (Some(&vec![1]), Some(&vec![1, 2])));
}

#[test]
fn without_scopes_the_oldest_go_first_and_the_batch_is_told_none() {
    let mut hub = Fake::new(&[1, 2, 3]);
    let mut state = State::default();
    assert_eq!(step(&mut state, &mut hub, &lim(2), 0).unwrap(), Did::Started(vec![1, 2]));
    assert!(hub.published[0].1.scopes.is_empty() && hub.published[0].1.all_scopes, "no scope is known: CI skips nothing");
}

#[test]
fn a_failed_batch_is_named_as_the_parent_of_its_halves() {
    let mut hub = Fake::new(&[1, 2]);
    hub.bad.insert(2);
    hub.ci = None;
    let mut state = State::default();
    step(&mut state, &mut hub, &lim(2), 0).unwrap();
    let first_tip = state.cur.as_ref().unwrap().tip.clone();
    let mut now = 1;
    while hub.published.len() < 2 && now < 20 {
        step(&mut state, &mut hub, &lim(2), now).unwrap();
        now += 1;
    }
    let half = &hub.published[1].1;
    assert_eq!(half.pull_requests.len(), 1);
    assert_eq!(half.previous_failed_batches.len(), 1, "{:?}", hub.published);
    assert_eq!((half.previous_failed_batches[0].batch_pr_head_sha.as_str(), &half.previous_failed_batches[0].checked_pull_requests[..]), (first_tip.as_str(), &[1u64, 2][..]));
}
