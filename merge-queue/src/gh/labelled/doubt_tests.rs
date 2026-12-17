//! A listing that drops (to nothing, or by more than five and a fifth) is not believed at once, and
//! what the queue took out itself is not a drop: see `doubt.rs`. The label is made to vanish in the way
//! that gives the drop its worst case: from every pull request at once, with no event and no touch,
//! so that only the periodic full read finds it.
use super::tests::{pass, questions, world, REPO};
use super::*;
use crate::gh::fake::{Gh, LABEL};

const T0: u64 = 1000;

/// The label is gone from these pull requests the way a rename or a deletion takes it (nothing says which).
fn vanish(gh: &mut Gh, numbers: &[u64]) {
    for p in gh.pulls.iter_mut().filter(|p| numbers.contains(&p.number)) {
        p.labels.retain(|l| l != LABEL);
    }
}

fn numbers(l: &[Labelled]) -> Vec<u64> {
    l.iter().map(|p| p.number).collect()
}

#[test]
fn a_drop_to_nothing_is_held_and_believed_by_a_confirming_read_once_the_label_is_known_to_exist() {
    let (shared, mut gh) = (Shared::default(), world(10, 4));
    let first = pass(&shared, &mut gh, T0).unwrap();
    vanish(&mut gh, &numbers(&first));
    // The full read that finds it: the old listing stands, and nothing about the label is asked yet.
    let held = pass(&shared, &mut gh, T0 + FULL_READ_EVERY).unwrap();
    assert!(Arc::ptr_eq(&held, &first), "the previous listing stands");
    assert_eq!((gh.count("probe"), gh.count("events"), gh.count("list"), gh.count("label")), (1, 1, 1, 0));
    let notes = shared.take_notes();
    assert!(notes.len() == 1 && notes[0].contains("0 pull requests") && notes[0].contains("4 were listed") && notes[0].contains("not believed"), "{notes:?}");
    // Until the confirming read is due nothing is asked at all, and the old listing still stands.
    for secs in [1, 10, CONFIRM_AFTER - 1] {
        let got = pass(&shared, &mut gh, T0 + FULL_READ_EVERY + secs).unwrap();
        assert!(gh.log.is_empty() && Arc::ptr_eq(&got, &first), "{secs} s after the drop: {:?}", gh.log);
    }
    // The confirming read: in full, and the label is asked for; it exists, so the drop is real.
    let got = pass(&shared, &mut gh, T0 + FULL_READ_EVERY + CONFIRM_AFTER).unwrap();
    assert!(got.is_empty());
    assert_eq!((gh.count("list"), gh.count("label"), gh.log.len()), (1, 1, 4));
    assert!(shared.take_notes()[0].contains("believed again"));
    // And it is an ordinary listing from then on.
    pass(&shared, &mut gh, T0 + FULL_READ_EVERY + CONFIRM_AFTER + 5).unwrap();
    assert_eq!(gh.log, questions());
}

#[test]
fn a_label_that_does_not_exist_holds_the_queue_says_so_and_goes_on_by_itself_when_it_is_back() {
    let (shared, mut gh) = (Shared::default(), world(10, 4));
    let first = pass(&shared, &mut gh, T0).unwrap();
    gh.delete_label(REPO, LABEL);
    // 200 and an empty list, as GitHub answers for a label that is not there: held, not believed.
    assert!(Arc::ptr_eq(&pass(&shared, &mut gh, T0 + FULL_READ_EVERY).unwrap(), &first));
    // The confirming read finds the same, asks for the label, and gets a 404.
    let at = T0 + FULL_READ_EVERY + CONFIRM_AFTER;
    let e = pass(&shared, &mut gh, at).unwrap_err();
    assert!(e.contains("the label `ready-to-merge` does not exist in o/big"), "{e}");
    assert_eq!(gh.count("label"), 1);
    // What the queue has stays known, so no queue is closed or tidied on a guess, and the pass has an
    // error, never an empty list.
    assert!(Arc::ptr_eq(&shared.known(REPO, LABEL).unwrap(), &first));
    assert!(shared.take_notes().iter().any(|n| n.contains("does not exist")));
    // From then on the same error, without a request, until the interval for asking again.
    for secs in [1, 60, FULL_READ_EVERY - 1] {
        assert_eq!(pass(&shared, &mut gh, at + secs).unwrap_err(), e);
        assert!(gh.log.is_empty(), "{secs} s: {:?}", gh.log);
    }
    // Still missing then: asked again, said again by the error, said once in the notes (the same words).
    assert_eq!(pass(&shared, &mut gh, at + FULL_READ_EVERY).unwrap_err(), e);
    assert_eq!(gh.count("label"), 1);
    assert!(shared.take_notes().is_empty(), "the same words are not said twice");
    // A person makes the label again and puts it back on the pull requests: believed, with no ceremony.
    gh.deleted.clear();
    for n in numbers(&first) {
        gh.label(REPO, n);
    }
    let back = pass(&shared, &mut gh, at + 2 * FULL_READ_EVERY).unwrap();
    assert_eq!(numbers(&back), numbers(&first));
    pass(&shared, &mut gh, at + 2 * FULL_READ_EVERY + 5).unwrap();
    assert_eq!(gh.log, questions());
}

#[test]
fn a_label_made_again_with_nothing_on_it_is_an_empty_listing_that_is_believed() {
    let (shared, mut gh) = (Shared::default(), world(10, 4));
    let first = pass(&shared, &mut gh, T0).unwrap();
    gh.delete_label(REPO, LABEL);
    pass(&shared, &mut gh, T0 + FULL_READ_EVERY).unwrap();
    gh.deleted.clear();
    // The label exists again (200) but no pull request has it: the confirming read says so.
    let got = pass(&shared, &mut gh, T0 + FULL_READ_EVERY + CONFIRM_AFTER).unwrap();
    assert!(got.is_empty() && !first.is_empty());
}

#[test]
fn only_a_drop_to_nothing_or_by_more_than_five_and_a_fifth_is_held() {
    // (labelled, how many lose the label, held): the boundary is max(5, a fifth), whatever the size.
    let table = [(10, 4, false), (10, 5, false), (10, 6, true), (30, 5, false), (30, 6, false), (30, 7, true), (100, 20, false), (100, 21, true), (1000, 200, false), (1000, 201, true), (1000, 400, true), (9, 8, true), (6, 5, false), (6, 6, true), (1, 1, true), (9, 9, true)];
    for (labelled, lose, held) in table {
        let (shared, mut gh) = (Shared::default(), world(labelled + 5, labelled));
        let first = pass(&shared, &mut gh, T0).unwrap();
        let some: Vec<u64> = numbers(&first).into_iter().take(lose).collect();
        vanish(&mut gh, &some);
        let got = pass(&shared, &mut gh, T0 + FULL_READ_EVERY).unwrap();
        assert_eq!(Arc::ptr_eq(&got, &first), held, "{labelled} -> {}: held {held}", labelled - lose);
        assert_eq!(got.len(), if held { labelled } else { labelled - lose });
    }
}

#[test]
fn an_empty_answer_that_goes_away_is_forgotten_without_asking_for_the_label() {
    let (shared, mut gh) = (Shared::default(), world(10, 4));
    let first = pass(&shared, &mut gh, T0).unwrap();
    let all = numbers(&first);
    vanish(&mut gh, &all);
    pass(&shared, &mut gh, T0 + FULL_READ_EVERY).unwrap();
    // GitHub's answer was a transient one: the labels are all back at the confirming read.
    for p in gh.pulls.iter_mut().filter(|p| all.contains(&p.number)) {
        p.labels.push(LABEL.into());
    }
    let got = pass(&shared, &mut gh, T0 + FULL_READ_EVERY + CONFIRM_AFTER).unwrap();
    assert_eq!((numbers(&got), gh.count("label")), (all, 0));
    assert!(shared.take_notes().iter().any(|n| n.contains("believed again: 4 now")));
}

#[test]
fn an_error_while_confirming_keeps_the_doubt_and_asks_again_next_pass() {
    let (shared, mut gh) = (Shared::default(), world(10, 4));
    let first = pass(&shared, &mut gh, T0).unwrap();
    vanish(&mut gh, &numbers(&first));
    pass(&shared, &mut gh, T0 + FULL_READ_EVERY).unwrap();
    gh.fail.insert("label".into(), 502);
    let at = T0 + FULL_READ_EVERY + CONFIRM_AFTER;
    let e = pass(&shared, &mut gh, at).unwrap_err();
    assert!(e.contains("502") && e.contains("exists"), "{e}");
    assert!(Arc::ptr_eq(&shared.known(REPO, LABEL).unwrap(), &first));
    gh.fail.clear();
    let got = pass(&shared, &mut gh, at + 5).unwrap();
    assert!(got.is_empty(), "asked again at the next pass, and believed");
}

#[test]
fn what_the_queue_took_out_itself_is_left_out_until_the_listing_agrees_and_is_not_a_drop() {
    // The last pull request is landed: GitHub lists it as open for a while, then not.
    let (shared, mut gh) = (Shared::default(), world(10, 1));
    let first = pass(&shared, &mut gh, T0).unwrap();
    let n = first[0].number;
    shared.took_out(REPO, LABEL, &[n], Mono(T0 + 2));
    let got = pass(&shared, &mut gh, T0 + 3).unwrap();
    assert!(got.is_empty(), "left out although GitHub still lists it");
    assert_eq!(numbers(&shared.known(REPO, LABEL).unwrap()), Vec::<u64>::new());
    gh.close(REPO, n);
    let got = pass(&shared, &mut gh, T0 + 6).unwrap();
    assert!(got.is_empty());
    assert_eq!(gh.count("label"), 0, "a drop the queue made itself is not a doubt: nothing is asked of the label");
    assert!(shared.take_notes().is_empty());
    // Agreed: it is not held in the record any more, so a pull request of that number labelled again shows.
    gh.pulls.iter_mut().find(|p| p.number == n).unwrap().open = true;
    gh.label(REPO, n);
    assert_eq!(numbers(&pass(&shared, &mut gh, T0 + 9).unwrap()), vec![n]);
}

#[test]
fn a_pull_request_that_is_still_listed_long_after_the_queue_took_it_out_counts_again_and_it_is_said() {
    let (shared, mut gh) = (Shared::default(), world(10, 3));
    let first = pass(&shared, &mut gh, T0).unwrap();
    let n = first[0].number;
    shared.took_out(REPO, LABEL, &[n], Mono(T0));
    assert_eq!(pass(&shared, &mut gh, T0 + OWN_HOLD - 1).unwrap().len(), 2);
    // GitHub never dropped it (nothing landed after all): past the hold it is queued again.
    shared.forget(REPO, LABEL);
    let got = pass(&shared, &mut gh, T0 + OWN_HOLD).unwrap();
    assert_eq!(got.len(), 3);
    let notes = shared.take_notes();
    assert!(notes.len() == 1 && notes[0].contains(&format!("#{n}")) && notes[0].contains("queued again"), "{notes:?}");
}

#[test]
fn a_repository_is_hot_for_an_hour_after_it_last_had_a_labelled_pull_request() {
    let (shared, mut gh) = (Shared::default(), world(10, 2));
    assert!(!shared.hot(REPO, LABEL, Mono(T0)), "never read");
    let first = pass(&shared, &mut gh, T0).unwrap();
    assert!(shared.hot(REPO, LABEL, Mono(T0)) && shared.hot(REPO, LABEL, Mono(T0 + HOT_FOR - 1)));
    assert!(!shared.hot(REPO, LABEL, Mono(T0 + HOT_FOR)));
    // Empty reads do not renew it.
    for n in numbers(&first) {
        gh.unlabel(REPO, n);
    }
    shared.took_out(REPO, LABEL, &numbers(&first), Mono(T0 + 5));
    pass(&shared, &mut gh, T0 + 10).unwrap();
    assert!(!shared.hot(REPO, LABEL, Mono(T0 + HOT_FOR)));
}
