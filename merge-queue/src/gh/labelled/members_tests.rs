//! A read is doubted by which pull requests are missing, not only by how many: the members of a
//! batch under test or waiting (told by each queue with `Shared::in_flight`) that the listing before
//! had and a read lacks make that read wait for a confirming one, whatever the size of the drop (see
//! `doubt.rs`). Exactly the three members of a batch out of forty is a drop of three, under
//! `max(5, a fifth)`, and by the count alone it would be believed.
use super::tests::{pass, world, REPO};
use super::*;
use crate::gh::fake::{Gh, LABEL};

const T0: u64 = 1000;

fn numbers(l: &[Labelled]) -> Vec<u64> {
    l.iter().map(|p| p.number).collect()
}

/// A person takes the label off these (each is an event, as it is when a person does it).
fn take_off(gh: &mut Gh, numbers: &[u64]) {
    for n in numbers {
        gh.unlabel(REPO, *n);
    }
}

/// The label is gone from these the way a lagging index shows it: nothing says so, nothing is touched.
fn vanish(gh: &mut Gh, numbers: &[u64]) {
    for p in gh.pulls.iter_mut().filter(|p| numbers.contains(&p.number)) {
        p.labels.retain(|l| l != LABEL);
    }
}

fn batch_of(first: &[Labelled]) -> Vec<u64> {
    numbers(first)[5..8].to_vec()
}

#[test]
fn a_read_that_lacks_the_members_of_a_batch_is_held_though_the_drop_is_small_and_believed_a_confirming_read_later() {
    let (shared, mut gh) = (Shared::default(), world(60, 40));
    let first = pass(&shared, &mut gh, T0).unwrap();
    let batch = batch_of(&first);
    shared.in_flight(REPO, LABEL, "main", &batch);
    take_off(&mut gh, &batch);
    // 40 to 37: by the count alone believed. The members are what is missing, so it is held.
    let held = pass(&shared, &mut gh, T0 + 5).unwrap();
    assert!(Arc::ptr_eq(&held, &first), "the old listing stands");
    let notes = shared.take_notes();
    let names = batch.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ");
    assert!(notes.len() == 1 && notes[0].contains("37 pull requests") && notes[0].contains("40 were listed") && notes[0].contains(&format!("lacks {names}")) && notes[0].contains("batch under test or waiting"), "{notes:?}");
    // Until the confirming read is due nothing is asked.
    for secs in [1, 10, CONFIRM_AFTER - 1] {
        let got = pass(&shared, &mut gh, T0 + 5 + secs).unwrap();
        assert!(gh.log.is_empty() && Arc::ptr_eq(&got, &first), "{secs} s after: {:?}", gh.log);
    }
    // The confirming read says the same, the label exists: they left, and that is believed.
    let got = pass(&shared, &mut gh, T0 + 5 + CONFIRM_AFTER).unwrap();
    assert_eq!(got.len(), 37);
    assert!(batch.iter().all(|n| !numbers(&got).contains(n)));
    assert_eq!(gh.count("label"), 1);
    assert!(shared.take_notes()[0].contains("believed again"));
}

#[test]
fn the_same_drop_of_pull_requests_that_are_not_in_flight_is_believed_at_once() {
    let (shared, mut gh) = (Shared::default(), world(60, 40));
    let first = pass(&shared, &mut gh, T0).unwrap();
    let batch = batch_of(&first);
    // Three others leave while the batch stays.
    shared.in_flight(REPO, LABEL, "main", &batch);
    let others = numbers(&first)[10..13].to_vec();
    take_off(&mut gh, &others);
    let got = pass(&shared, &mut gh, T0 + 5).unwrap();
    assert_eq!(got.len(), 37);
    assert!(shared.take_notes().is_empty());
    // And with nothing told as in flight, the very pull requests of that batch are an ordinary drop.
    let (shared, mut gh) = (Shared::default(), world(60, 40));
    let first = pass(&shared, &mut gh, T0).unwrap();
    take_off(&mut gh, &batch_of(&first));
    assert_eq!(pass(&shared, &mut gh, T0 + 5).unwrap().len(), 37);
}

#[test]
fn what_the_queue_took_out_itself_and_what_the_listing_did_not_have_is_not_missing() {
    let (shared, mut gh) = (Shared::default(), world(60, 40));
    let first = pass(&shared, &mut gh, T0).unwrap();
    let batch = batch_of(&first);
    // The batch lands: the queue says so, and a number it never saw listed is in flight too.
    shared.in_flight(REPO, LABEL, "main", &[batch.clone(), vec![9999]].concat());
    shared.took_out(REPO, LABEL, &batch, Mono(T0 + 1));
    for n in &batch {
        gh.merge(REPO, *n);
    }
    let got = pass(&shared, &mut gh, T0 + 5).unwrap();
    assert_eq!(got.len(), 37, "believed at once: {:?}", shared.take_notes());
    assert!(!locked(&shared.0.repos).values().any(|e| matches!(e.doubt, Some(Doubt::Suspect { .. }))));
}

#[test]
fn a_member_that_is_back_at_the_confirming_read_was_a_blip_and_the_label_is_not_asked_about() {
    let (shared, mut gh) = (Shared::default(), world(60, 40));
    let first = pass(&shared, &mut gh, T0).unwrap();
    let batch = batch_of(&first);
    shared.in_flight(REPO, LABEL, "main", &batch);
    // The periodic full read finds three missing that nothing touched; they are there again later.
    vanish(&mut gh, &batch);
    let held = pass(&shared, &mut gh, T0 + FULL_READ_EVERY).unwrap();
    assert!(Arc::ptr_eq(&held, &first));
    for n in &batch {
        gh.pulls.iter_mut().find(|p| p.number == *n).unwrap().labels.push(LABEL.into());
    }
    let got = pass(&shared, &mut gh, T0 + FULL_READ_EVERY + CONFIRM_AFTER).unwrap();
    assert_eq!(got.len(), 40);
    assert_eq!(gh.count("label"), 0);
    assert!(shared.take_notes().iter().any(|n| n.contains("believed again")));
}

#[test]
fn fresh_protects_the_landing_while_the_read_is_held_and_the_confirming_read_then_needs_no_doubt() {
    let (shared, mut gh) = (Shared::default(), world(60, 40));
    let first = pass(&shared, &mut gh, T0).unwrap();
    let batch = batch_of(&first);
    shared.in_flight(REPO, LABEL, "main", &batch);
    take_off(&mut gh, &batch);
    pass(&shared, &mut gh, T0 + 5).unwrap();
    // The batch's start and its landing ask GitHub by number: it says they are not queued, and the
    // listing the pass is told leaves them out already.
    let found = shared.fresh(REPO, LABEL, &batch, &mut gh, Mono(T0 + 10)).unwrap();
    assert!(found.iter().all(|p| !p.labels.iter().any(|l| l == LABEL)));
    let told = pass(&shared, &mut gh, T0 + 11).unwrap();
    assert_eq!(told.len(), 37, "the held listing is told without what `fresh` found out");
    // At the confirming read what `fresh` found is not "missing": it is known to have left.
    let got = pass(&shared, &mut gh, T0 + 5 + CONFIRM_AFTER).unwrap();
    assert_eq!(got.len(), 37);
}

#[test]
fn the_first_read_after_a_restart_that_lacks_a_member_of_the_saved_batch_is_an_error_and_not_a_listing() {
    let (shared, mut gh) = (Shared::default(), world(60, 40));
    let all = pass(&shared, &mut gh, T0 - 100).unwrap();
    let batch = batch_of(&all);
    take_off(&mut gh, &batch);
    // A new process: no listing, the saved state says which were in flight.
    let shared = Shared::default();
    shared.in_flight(REPO, LABEL, "main", &batch);
    let e = pass(&shared, &mut gh, T0).unwrap_err();
    assert!(e.contains("37 pull requests") && e.contains(&format!("#{}", batch[0])), "{e}");
    assert_eq!(pass(&shared, &mut gh, T0 + 5).unwrap_err(), e);
    assert!(gh.log.is_empty(), "held: nothing is asked");
    let got = pass(&shared, &mut gh, T0 + CONFIRM_AFTER).unwrap();
    assert_eq!(got.len(), 37);
}

#[test]
fn a_queue_that_tells_nothing_has_nothing_in_flight_and_an_empty_set_is_forgotten() {
    let shared = Shared::default();
    shared.in_flight(REPO, LABEL, "main", &[1, 2]);
    shared.in_flight(REPO, LABEL, "release", &[3]);
    let count = |s: &Shared| locked(&s.0.repos).values().map(|e| e.snap().inflight.len()).sum::<usize>();
    assert_eq!(count(&shared), 3);
    shared.in_flight(REPO, LABEL, "main", &[]);
    assert_eq!(count(&shared), 1);
    // What the queue took out is not in flight any more, whatever it told.
    shared.took_out(REPO, LABEL, &[3], Mono(T0));
    assert_eq!(count(&shared), 0);
}
