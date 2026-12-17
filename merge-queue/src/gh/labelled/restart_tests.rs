//! What a read must not believe, and what it must not install: the first read after a restart, two
//! answers of GitHub that disagree, a count that does not match the list, the mark a read of changes
//! goes back to, what `fresh` found gone, and a label that does not come back.
use super::tests::{pass, questions, world, REPO};
use super::*;
use crate::gh::fake::{Gh, LABEL};

const T0: u64 = 1000;

fn numbers(l: &[Labelled]) -> Vec<u64> {
    l.iter().map(|p| p.number).collect()
}

/// A GitHub that answers wrongly in one way: the listing's count is off, the listing is empty, or the
/// first question says nothing. The rest is the fake's.
struct Warp<'a> {
    gh: &'a mut Gh,
    list: Option<fn(&mut Value)>,
    probe_empty: bool,
}

impl Net for Warp<'_> {
    fn get(&mut self, path: &Path, etag: Option<&str>) -> Reply {
        let r = self.gh.get(path, etag);
        if self.probe_empty && path.as_str().contains("/issues?") {
            return Reply { status: 200, etag: Some("W/\"empty\"".into()), body: json!([]), bytes: 2 };
        }
        r
    }
    fn graphql(&mut self, query: &str, vars: &Value) -> Reply {
        let mut r = self.gh.graphql(query, vars);
        if let Some(f) = self.list.filter(|_| query == LIST_QUERY || query == CHANGED_QUERY) {
            f(&mut r.body);
        }
        r
    }
}

fn read_through(shared: &Shared, warp: &mut Warp, now: u64) -> Result<Arc<Vec<Labelled>>, String> {
    shared.begin_pass();
    warp.gh.log.clear();
    shared.read(REPO, LABEL, warp, Mono(now))
}

fn none_listed(body: &mut Value) {
    let page = &mut body["data"]["repository"]["pullRequests"];
    page["totalCount"] = json!(0);
    page["nodes"] = json!([]);
}

fn count_off(body: &mut Value) {
    let page = &mut body["data"]["repository"]["pullRequests"];
    let n = page["totalCount"].as_u64().unwrap();
    page["totalCount"] = json!(n + 15);
}

#[test]
fn the_first_read_after_a_restart_is_held_against_what_the_saved_state_lists() {
    // The label is gone from every pull request and the program has just started: what it has is its
    // saved state (three pull requests) and no listing.
    let (shared, mut gh) = (Shared::default(), world(10, 3));
    gh.delete_label(REPO, LABEL);
    shared.seed(REPO, LABEL, &[1, 2, 3]);
    // The read says none: not believed, and with nothing else to tell the pass it is an error, never an empty list.
    let e = pass(&shared, &mut gh, T0).unwrap_err();
    assert!(e.contains("not believed") && e.contains("0 pull requests") && e.contains("3 were listed"), "{e}");
    assert!(shared.known(REPO, LABEL).is_none(), "nothing was installed");
    assert_eq!((gh.count("probe"), gh.count("events"), gh.count("list"), gh.count("label")), (1, 1, 1, 0));
    // Until the confirming read: the same error and no request, whatever the probes would say.
    for secs in [1, 10, CONFIRM_AFTER - 1] {
        assert_eq!(pass(&shared, &mut gh, T0 + secs).unwrap_err(), e);
        assert!(gh.log.is_empty(), "{secs} s: {:?}", gh.log);
    }
    // The confirming read asks for the label: it does not exist. An error, nothing installed.
    let e = pass(&shared, &mut gh, T0 + CONFIRM_AFTER).unwrap_err();
    assert!(e.contains("the label `ready-to-merge` does not exist in o/big"), "{e}");
    assert_eq!((gh.count("list"), gh.count("label")), (1, 1));
    assert!(shared.known(REPO, LABEL).is_none());
}

#[test]
fn a_first_read_that_is_empty_for_good_reasons_is_believed_after_the_confirming_read_and_one_with_nothing_to_doubt_at_once() {
    // The pull requests were all merged while the program was down: the label exists, so 30 s later it is believed.
    let (shared, mut gh) = (Shared::default(), world(10, 3));
    for n in 1..=10 {
        if gh.pulls[n as usize - 1].labels.iter().any(|l| l == LABEL) {
            gh.close(REPO, n);
        }
    }
    shared.seed(REPO, LABEL, &[1, 2, 3]);
    assert!(pass(&shared, &mut gh, T0).unwrap_err().contains("not believed"));
    let got = pass(&shared, &mut gh, T0 + CONFIRM_AFTER).unwrap();
    assert!(got.is_empty());
    assert_eq!(gh.count("label"), 1);
    // The state listed nothing (a queue with no work): an empty first read is no drop.
    let (shared, mut gh) = (Shared::default(), world(10, 0));
    shared.seed(REPO, LABEL, &[]);
    assert!(pass(&shared, &mut gh, T0).unwrap().is_empty());
    // A short first read (3 of 12) is a drop as well; one that is only a little short is not.
    for (read, held) in [(3, true), (6, true), (7, false), (12, false)] {
        let (shared, mut gh) = (Shared::default(), world(20, read));
        shared.seed(REPO, LABEL, &(100..112).collect::<Vec<_>>());
        assert_eq!(pass(&shared, &mut gh, T0).is_err(), held, "12 held by the state, {read} read");
    }
}

#[test]
fn what_the_state_lists_counts_only_before_the_first_listing() {
    let (shared, mut gh) = (Shared::default(), world(10, 3));
    pass(&shared, &mut gh, T0).unwrap();
    // A queue that opens later in a repository that has a listing is not a restart: nothing is kept.
    shared.seed(REPO, LABEL, &(100..200).collect::<Vec<_>>());
    assert!(locked(&shared.0.repos).values().all(|e| e.seeded.is_empty()));
    // And what was kept before the first listing is forgotten once there is one.
    let (shared, mut gh) = (Shared::default(), world(10, 3));
    shared.seed(REPO, LABEL, &[1, 2, 3]);
    assert_eq!(locked(&shared.0.repos).values().map(|e| e.seeded.len()).sum::<usize>(), 3);
    pass(&shared, &mut gh, T0).unwrap();
    assert!(locked(&shared.0.repos).values().all(|e| e.seeded.is_empty()));
    // The listing itself is the baseline from then on: all three leave, and that is held as a drop to nothing.
    for n in numbers(&shared.known(REPO, LABEL).unwrap()) {
        gh.unlabel(REPO, n);
    }
    assert_eq!(pass(&shared, &mut gh, T0 + 5).unwrap().len(), 3);
}

#[test]
fn a_graphql_list_that_says_none_while_the_rest_list_has_a_pull_request_is_an_error_and_not_a_doubt() {
    let (shared, mut gh) = (Shared::default(), world(10, 3));
    // No listing yet: an error, and nothing installed.
    let e = read_through(&shared, &mut Warp { gh: &mut gh, list: Some(none_listed), probe_empty: false }, T0).unwrap_err();
    assert!(e.contains("two answers disagree") && e.contains(REPO), "{e}");
    assert!(shared.known(REPO, LABEL).is_none());
    // The next pass reads again (the questions' answers were not kept as if they had been used) and it is fine.
    let first = pass(&shared, &mut gh, T0 + 5).unwrap();
    assert_eq!(first.len(), 3);
    // With a listing: the same error, the listing stands, and nobody is asked whether the label exists.
    let e = read_through(&shared, &mut Warp { gh: &mut gh, list: Some(none_listed), probe_empty: false }, T0 + FULL_READ_EVERY + 10).unwrap_err();
    assert!(e.contains("two answers disagree"), "{e}");
    assert!(Arc::ptr_eq(&shared.known(REPO, LABEL).unwrap(), &first));
    assert_eq!(gh.count("label"), 0);
    assert!(shared.take_notes().is_empty(), "an error is not a doubt");
    assert_eq!(pass(&shared, &mut gh, T0 + FULL_READ_EVERY + 15).unwrap().len(), 3);
}

#[test]
fn a_rest_list_that_says_none_while_graphql_lists_some_is_an_error_too() {
    let (shared, mut gh) = (Shared::default(), world(10, 3));
    let e = read_through(&shared, &mut Warp { gh: &mut gh, list: None, probe_empty: true }, T0).unwrap_err();
    assert!(e.contains("two answers disagree") && e.contains("3 pull requests"), "{e}");
    assert!(shared.known(REPO, LABEL).is_none());
    // A label with a comma in its name cannot be asked of the REST list, which splits at commas: no comparison.
    let (shared, mut gh) = (Shared::default(), Gh::default());
    gh.add(REPO, "main", false);
    gh.tag(REPO, 1, "a,b");
    shared.begin_pass();
    let mut warp = Warp { gh: &mut gh, list: None, probe_empty: true };
    assert_eq!(shared.read(REPO, "a,b", &mut warp, Mono(T0)).unwrap().len(), 1);
}

#[test]
fn a_full_read_whose_count_and_list_differ_is_an_error_that_keeps_the_listing_and_the_third_in_a_row_is_said() {
    let (shared, mut gh) = (Shared::default(), world(40, 25));
    // The first read: nothing is installed.
    let e = read_through(&shared, &mut Warp { gh: &mut gh, list: Some(count_off), probe_empty: false }, T0).unwrap_err();
    assert!(e.contains("counts 40") && e.contains("listed 25"), "{e}");
    assert!(shared.known(REPO, LABEL).is_none(), "an uneven read is not a listing");
    // An even one: installed.
    let first = pass(&shared, &mut gh, T0 + 5).unwrap();
    assert_eq!(first.len(), 25);
    // Uneven ones after it: errors, the previous listing stands, every pass reads in full again, and the third says so.
    let mut said = Vec::new();
    for k in 1..=4u64 {
        let e = read_through(&shared, &mut Warp { gh: &mut gh, list: Some(count_off), probe_empty: false }, T0 + 5 + FULL_READ_EVERY + k).unwrap_err();
        assert!(Arc::ptr_eq(&shared.known(REPO, LABEL).unwrap(), &first), "read {k}");
        assert_eq!(gh.count("list"), 1, "read {k}: in full");
        said.push(e);
    }
    assert!(said[..2].iter().all(|e| !e.contains("in a row")), "{said:?}");
    assert!(said[2].contains("3 reads in a row") && said[3].contains("4 reads in a row"), "{said:?}");
    let notes = shared.take_notes();
    assert_eq!(notes.iter().filter(|n| n.contains("3 reads in a row")).count(), 1, "said once in the notes: {notes:?}");
    // An even read ends the run.
    assert_eq!(pass(&shared, &mut gh, T0 + 5 + FULL_READ_EVERY + 10).unwrap().len(), 25);
    let e = read_through(&shared, &mut Warp { gh: &mut gh, list: Some(count_off), probe_empty: false }, T0 + 5 + 2 * FULL_READ_EVERY + 20).unwrap_err();
    assert!(!e.contains("in a row"), "{e}");
}

#[test]
fn what_fresh_wrote_into_the_listing_does_not_move_the_mark_the_next_read_of_changes_goes_back_to() {
    let (shared, mut gh) = (Shared::default(), world(10, 4));
    let first = pass(&shared, &mut gh, T0).unwrap();
    // J gets the label, L loses it, member A is pushed (the newest of the three), and a batch asks `fresh` about A.
    let j = gh.add(REPO, "main", false);
    gh.label(REPO, j);
    let (l, a) = (first[0].number, first[1].number);
    gh.unlabel(REPO, l);
    gh.push(REPO, a);
    shared.fresh(REPO, LABEL, &[a], &mut gh, Mono(T0 + 5)).unwrap();
    let got = pass(&shared, &mut gh, T0 + 10).unwrap();
    let mut want: Vec<u64> = numbers(&first).into_iter().filter(|n| *n != l).chain([j]).collect();
    want.sort_unstable();
    assert_eq!(numbers(&got), want, "J is in and L is not");
    assert_eq!(got.iter().find(|p| p.number == a).map(|p| p.head.as_str()), Some(format!("sha{a}x").as_str()));
    // And the listing is an ordinary one from there.
    pass(&shared, &mut gh, T0 + 15).unwrap();
    assert_eq!(gh.log, questions());
}

#[test]
fn members_fresh_found_gone_still_count_as_the_drop_that_a_confirming_read_is_held_against() {
    let (shared, mut gh) = (Shared::default(), world(10, 4));
    let first = pass(&shared, &mut gh, T0).unwrap();
    gh.delete_label(REPO, LABEL);
    // The full read that finds nothing: held, the old listing stands.
    assert!(Arc::ptr_eq(&pass(&shared, &mut gh, T0 + FULL_READ_EVERY).unwrap(), &first));
    // A batch is about to be built: its four members are asked of GitHub, and none carries the label.
    let got = shared.fresh(REPO, LABEL, &numbers(&first), &mut gh, Mono(T0 + FULL_READ_EVERY + 10)).unwrap();
    assert_eq!(got.len(), 4);
    assert!(shared.known(REPO, LABEL).unwrap().is_empty(), "they are out of what the pass is told");
    // The confirming read says nothing again; it is a drop of four, not of nothing: the label is asked, and it does not exist.
    let e = pass(&shared, &mut gh, T0 + FULL_READ_EVERY + CONFIRM_AFTER).unwrap_err();
    assert!(e.contains("does not exist"), "{e}");
    assert_eq!(gh.count("label"), 1);
}

#[test]
fn a_label_missing_for_six_hours_is_treated_as_gone_and_one_that_comes_back_enters_as_new() {
    assert_eq!(MISSING_FOR, 6 * 3600);
    let (shared, mut gh) = (Shared::default(), world(10, 4));
    let first = pass(&shared, &mut gh, T0).unwrap();
    gh.delete_label(REPO, LABEL);
    assert!(Arc::ptr_eq(&pass(&shared, &mut gh, T0 + FULL_READ_EVERY).unwrap(), &first));
    let found = T0 + FULL_READ_EVERY + CONFIRM_AFTER;
    let e = pass(&shared, &mut gh, found).unwrap_err();
    // The countdown is in the words the status shows: when, how long, and what happens.
    assert!(e.contains("does not exist") && e.contains("treated as gone") && e.contains("6 hours") && e.contains("is still missing at 20"), "{e}");
    // Every five minutes it is asked again, with the same words, until six hours have passed since it was found.
    let steps = MISSING_FOR / FULL_READ_EVERY;
    for k in 1..steps {
        assert_eq!(pass(&shared, &mut gh, found + k * FULL_READ_EVERY).unwrap_err(), e, "{k} x 5 minutes");
        assert!(!shared.gone(REPO, LABEL));
    }
    assert!(Arc::ptr_eq(&shared.known(REPO, LABEL).unwrap(), &first), "what the queue has stands until then");
    // Six hours: the label is treated as gone. The listing is empty, as it is when the last pull request leaves.
    let at = found + MISSING_FOR;
    let got = pass(&shared, &mut gh, at).unwrap();
    assert!(got.is_empty() && shared.gone(REPO, LABEL));
    assert!(shared.take_notes().iter().any(|n| n.contains("treated as gone") && n.contains("dequeued")));
    assert!(shared.known(REPO, LABEL).unwrap().is_empty());
    // Then it asks for the label alone, every five minutes, and says nothing new while it is not there.
    for secs in [1, 100, FULL_READ_EVERY - 1] {
        assert!(pass(&shared, &mut gh, at + secs).unwrap().is_empty());
        assert!(gh.log.is_empty(), "{secs} s: {:?}", gh.log);
    }
    assert!(pass(&shared, &mut gh, at + FULL_READ_EVERY).unwrap().is_empty());
    assert_eq!(gh.log, vec!["label"]);
    // The label is made again and two pull requests carry it: they enter as new, and the notes say so.
    gh.deleted.clear();
    let (x, y) = (first[0].number, first[1].number);
    gh.label(REPO, x);
    gh.label(REPO, y);
    let back = pass(&shared, &mut gh, at + 2 * FULL_READ_EVERY).unwrap();
    assert_eq!(numbers(&back), vec![x, y]);
    assert!(!shared.gone(REPO, LABEL));
    assert!(shared.take_notes().iter().any(|n| n.contains("exists again") && n.contains("enter as new")));
    pass(&shared, &mut gh, at + 2 * FULL_READ_EVERY + 5).unwrap();
    assert_eq!(gh.log, questions());
}

#[test]
fn a_label_that_comes_back_before_six_hours_resets_the_count() {
    let (shared, mut gh) = (Shared::default(), world(10, 4));
    let first = pass(&shared, &mut gh, T0).unwrap();
    gh.delete_label(REPO, LABEL);
    pass(&shared, &mut gh, T0 + FULL_READ_EVERY).unwrap();
    let found = T0 + FULL_READ_EVERY + CONFIRM_AFTER;
    pass(&shared, &mut gh, found).unwrap_err();
    // Back after five hours, for good: the listing is believed and the next loss counts from its own beginning.
    gh.deleted.clear();
    for n in numbers(&first) {
        gh.label(REPO, n);
    }
    let later = found + 5 * 3600;
    assert_eq!(pass(&shared, &mut gh, later).unwrap().len(), 4);
    gh.delete_label(REPO, LABEL);
    pass(&shared, &mut gh, later + FULL_READ_EVERY).unwrap();
    pass(&shared, &mut gh, later + FULL_READ_EVERY + CONFIRM_AFTER).unwrap_err();
    let got = pass(&shared, &mut gh, later + FULL_READ_EVERY + CONFIRM_AFTER + 3600).unwrap_err();
    assert!(got.contains("treated as gone"), "{got}");
    assert!(!shared.gone(REPO, LABEL), "an hour into the second absence, not six");
}
