//! `Shared::fresh`: pull requests asked of GitHub by number, never from memory, and what the
//! answer is (every number that exists, with its true state; the judging is the caller's).
use super::tests::{pass, world, REPO};
use super::*;
use crate::gh::fake::{Gh, LABEL};

#[test]
fn it_asks_once_by_number_and_answers_for_every_one_that_exists_with_what_it_is() {
    let (shared, mut gh) = (Shared::default(), world(20, 6));
    let first = pass(&shared, &mut gh, 1000).unwrap();
    let n: Vec<u64> = first.iter().map(|p| p.number).collect();
    // Inside the blind window, with nothing the two questions would show: a push, the label taken
    // off, a close, a draft toggle, a move to another base.
    gh.pulls.iter_mut().find(|p| p.number == n[0]).unwrap().head = "pushed".into();
    gh.pulls.iter_mut().find(|p| p.number == n[1]).unwrap().labels.retain(|l| l != LABEL);
    gh.pulls.iter_mut().find(|p| p.number == n[2]).unwrap().open = false;
    gh.pulls.iter_mut().find(|p| p.number == n[3]).unwrap().draft = true;
    gh.pulls.iter_mut().find(|p| p.number == n[4]).unwrap().base = "release".into();
    gh.log.clear();
    let got = shared.fresh(REPO, LABEL, &n, &mut gh, Mono(1001)).unwrap();
    assert_eq!(gh.log, vec!["fresh"], "one request for six pull requests");
    // Every one that exists, as it is: the caller judges the label, the base, the draft and the state.
    let by: Vec<(u64, String, bool, String, bool, PrState)> = got.iter().map(|p| (p.number, p.head.clone(), p.draft, p.base.clone(), p.labels.iter().any(|l| l == LABEL), p.state)).collect();
    let main = |i: usize| format!("sha{}", n[i]);
    assert_eq!(
        by,
        vec![
            (n[0], "pushed".into(), false, "main".into(), true, PrState::Open),
            (n[1], main(1), false, "main".into(), false, PrState::Open),
            (n[2], main(2), false, "main".into(), true, PrState::Closed),
            (n[3], main(3), true, "main".into(), true, PrState::Open),
            (n[4], main(4), false, "release".into(), true, PrState::Open),
            (n[5], main(5), false, "main".into(), true, PrState::Open),
        ]
    );
    // The listing the others read keeps what is open and carries the label, as GitHub says it now.
    let known = shared.known(REPO, LABEL).unwrap();
    assert_eq!(known.iter().map(|p| p.number).collect::<Vec<_>>(), vec![n[0], n[3], n[4], n[5]]);
    assert_eq!(known.iter().find(|p| p.number == n[0]).map(|p| p.head.as_str()), Some("pushed"));
    // Never from memory: asking again is another request.
    shared.fresh(REPO, LABEL, &n[..1], &mut gh, Mono(1002)).unwrap();
    assert_eq!(gh.count("fresh"), 2);
}

#[test]
fn a_pull_request_that_is_not_labelled_and_not_on_the_base_is_answered_for_with_its_true_state() {
    // The lower member of a stack: another base, no label, perhaps merged already.
    let (shared, mut gh) = (Shared::default(), world(5, 2));
    pass(&shared, &mut gh, 0).unwrap();
    let low = gh.add(REPO, "feature/base", false);
    let merged = gh.add(REPO, "main", false);
    gh.merge(REPO, merged);
    let got = shared.fresh(REPO, LABEL, &[low, merged], &mut gh, Mono(1)).unwrap();
    let by: Vec<(u64, String, PrState, Vec<String>)> = got.iter().map(|p| (p.number, p.base.clone(), p.state, p.labels.clone())).collect();
    assert_eq!(by, vec![(low, "feature/base".into(), PrState::Open, vec!["bug".into()]), (merged, "main".into(), PrState::Merged, vec!["bug".into()])]);
    // It is not the listing's business: the listing is still the labelled ones.
    assert_eq!(shared.known(REPO, LABEL).unwrap().len(), 2);
}

#[test]
fn the_review_decision_and_the_milestone_come_with_the_listing_and_with_fresh() {
    let (shared, mut gh) = (Shared::default(), world(5, 2));
    let n = gh.pulls.iter().find(|p| p.labels.iter().any(|l| l == LABEL)).unwrap().number;
    gh.pulls.iter_mut().find(|p| p.number == n).unwrap().review = Some("CHANGES_REQUESTED".into());
    gh.pulls.iter_mut().find(|p| p.number == n).unwrap().milestone = Some("v2".into());
    gh.pulls.iter_mut().find(|p| p.number == n).unwrap().merge_commit = Some("m1".into());
    let first = pass(&shared, &mut gh, 0).unwrap();
    let mine = first.iter().find(|p| p.number == n).unwrap();
    assert_eq!((mine.review_decision.as_str(), mine.milestone.as_str(), mine.merge_commit.as_str()), ("CHANGES_REQUESTED", "v2", "m1"));
    let other = first.iter().find(|p| p.number != n).unwrap();
    assert_eq!((other.review_decision.as_str(), other.milestone.as_str()), ("", ""), "none is empty, not a word");
    gh.pulls.iter_mut().find(|p| p.number == n).unwrap().review = Some("APPROVED".into());
    let got = shared.fresh(REPO, LABEL, &[n], &mut gh, Mono(1)).unwrap();
    assert_eq!(got[0].review_decision, "APPROVED");
    assert_eq!(shared.known(REPO, LABEL).unwrap().iter().find(|p| p.number == n).map(|p| p.review_decision.clone()), Some("APPROVED".to_string()));
}

#[test]
fn a_number_github_does_not_know_is_not_in_the_answer_and_a_failure_is_an_error() {
    let (shared, mut gh) = (Shared::default(), world(5, 3));
    let first = pass(&shared, &mut gh, 0).unwrap();
    let (a, b) = (first[0].number, first[1].number);
    let got = shared.fresh(REPO, LABEL, &[a, 9999], &mut gh, Mono(1)).unwrap();
    assert_eq!(got.iter().map(|p| p.number).collect::<Vec<_>>(), vec![a]);
    // A number the listing never had is no entry to take out of it.
    assert_eq!(shared.known(REPO, LABEL).unwrap().len(), 3);
    // One of the listing's own that is gone is taken out of it.
    gh.pulls.retain(|p| p.number != b);
    assert_eq!(shared.fresh(REPO, LABEL, &[a, b], &mut gh, Mono(2)).unwrap().len(), 1);
    assert_eq!(shared.known(REPO, LABEL).unwrap().len(), 2);
    // A failure is an error, names a member, and changes nothing the listing knew.
    gh.fail.insert("fresh".into(), 500);
    let e = shared.fresh(REPO, LABEL, &[a], &mut gh, Mono(3)).unwrap_err();
    assert!(e.contains("500") && e.contains(&format!("#{a}")), "{e}");
    assert_eq!(shared.known(REPO, LABEL).unwrap().len(), 2);
}

/// An answer that holds more labels than the request read (GitHub allows 100 on one pull request).
struct Many;
impl Net for Many {
    fn get(&mut self, _: &Path, _: Option<&str>) -> Reply {
        Reply { status: 200, etag: Some("W/\"1\"".into()), body: json!([]), bytes: 2 }
    }
    fn graphql(&mut self, _: &str, _: &Value) -> Reply {
        let labels: Vec<Value> = (0..100).map(|i| json!({"name": format!("l{i}")})).collect();
        let node = json!({"state": "OPEN", "number": 1, "baseRefName": "main", "headRefOid": "a", "labels": {"totalCount": 101, "nodes": labels}});
        let page = json!({"totalCount": 1, "pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": [node.clone()]});
        Reply { status: 200, etag: None, body: json!({"data": {"repository": {"p0": node, "pullRequests": page}}}), bytes: 1 }
    }
}

#[test]
fn a_pull_request_with_more_labels_than_were_read_cannot_be_told_and_is_an_error_not_a_guess() {
    let e = Shared::default().fresh("o/r", LABEL, &[1], &mut Many, Mono(0)).unwrap_err();
    assert!(e.contains("#1") && e.contains("more labels"), "{e}");
    // The listing is the same: a cut list of labels is no answer to whether it carries one.
    let e = Shared::default().read("o/r", LABEL, &mut Many, Mono(0)).unwrap_err();
    assert!(e.contains("#1") && e.contains("more labels"), "{e}");
}

#[test]
fn a_hundred_labels_are_all_read() {
    let (shared, mut gh) = (Shared::default(), Gh::default());
    let n = gh.add("o/r", "main", true);
    for i in 0..98 {
        gh.tag("o/r", n, &format!("l{i}"));
    }
    assert_eq!(gh.pulls[0].labels.len(), 100);
    shared.begin_pass();
    let got = shared.read("o/r", LABEL, &mut gh, Mono(0)).unwrap();
    assert_eq!(got[0].labels.len(), 100);
    assert_eq!(shared.fresh("o/r", LABEL, &[n], &mut gh, Mono(1)).unwrap()[0].labels.len(), 100);
}

#[test]
fn a_hundred_and_twenty_members_go_in_three_requests() {
    let (shared, mut gh) = (Shared::default(), world(150, 150));
    let first = pass(&shared, &mut gh, 0).unwrap();
    let n: Vec<u64> = first.iter().take(120).map(|p| p.number).collect();
    gh.log.clear();
    let got = shared.fresh(REPO, LABEL, &n, &mut gh, Mono(1)).unwrap();
    assert_eq!((got.len(), gh.count("fresh")), (120, 3));
}

#[test]
fn the_names_the_label_is_matched_by_ignore_case_as_github_does() {
    let (shared, mut gh) = (Shared::default(), Gh::default());
    let n = gh.add("o/r", "main", true);
    shared.begin_pass();
    shared.read("o/r", &LABEL.to_uppercase(), &mut gh, Mono(0)).unwrap();
    let got = shared.fresh("o/r", &LABEL.to_uppercase(), &[n], &mut gh, Mono(1)).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(shared.known("o/r", LABEL).unwrap().len(), 1, "the listing keeps it: the label is the same one in any case");
}

#[test]
fn a_member_fresh_found_out_of_the_set_is_counted_like_one_the_queue_took_out_until_the_listing_agrees() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    let first = pass(&shared, &mut gh, 1000).unwrap();
    let n = first[0].number;
    gh.unlabel(REPO, n);
    shared.fresh(REPO, LABEL, &[n], &mut gh, Mono(1001)).unwrap();
    let held = |s: &Shared| locked(&s.0.repos).values().next().unwrap().gone.contains_key(&n);
    assert!(held(&shared), "it is left out of what the pass is told, whatever a late listing says");
    assert_eq!(shared.known(REPO, LABEL).unwrap().len(), 3);
    // The listing agrees at the next read: the record is dropped, so a later labelling of it shows.
    assert_eq!(pass(&shared, &mut gh, 1005).unwrap().len(), 3);
    assert!(!held(&shared));
    gh.label(REPO, n);
    assert_eq!(pass(&shared, &mut gh, 1010).unwrap().len(), 4);
}

#[test]
fn the_label_is_one_label_by_unicode_case_in_the_key_the_listing_and_what_fresh_keeps() {
    // The pull request carries `Ünï`; the queue is set up with `ünï`; GitHub matches them.
    let (spelled, set) = ("\u{dc}n\u{ef}", "\u{fc}n\u{ef}");
    let (shared, mut gh) = (Shared::default(), Gh::default());
    let n = gh.add(REPO, "main", false);
    gh.change(REPO, n, |p| p.labels.push(spelled.to_string()));
    shared.begin_pass();
    let got = shared.read(REPO, set, &mut gh, Mono(1000)).unwrap();
    assert_eq!(got.iter().map(|p| p.number).collect::<Vec<_>>(), vec![n]);
    // The same entry whichever way the label is written.
    assert!(shared.known(REPO, &set.to_uppercase()).is_some());
    // `fresh` keeps it in the listing: it is still the queue's label, and it is not counted as taken out.
    let found = shared.fresh(REPO, set, &[n], &mut gh, Mono(1001)).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(shared.known(REPO, set).unwrap().len(), 1);
    assert!(locked(&shared.0.repos).values().all(|e| e.gone.is_empty()));
}
