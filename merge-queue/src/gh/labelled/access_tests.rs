//! A repository that cannot be reached (404 for question 1 and for the repository's own address: it
//! does not exist or this token cannot see it; or 301: it was renamed) is said in words with the time
//! it was found, asked again every five minutes and not at every pass, and after `MISSING_FOR` treated
//! like a label that is gone, except that nothing is written to it (see `doubt.rs`).
use super::fetch::repository_id;
use super::tests::{pass, questions, world, REPO};
use super::*;
use crate::gh::fake::{Gh, LABEL};

const T0: u64 = 1000;

/// What a pass asks of a repository that answers 404 to everything: question 1, then its own address.
fn asked_404() -> Vec<String> {
    vec!["probe".to_string(), "repo".to_string()]
}

#[test]
fn a_repository_that_answers_404_is_said_with_since_when_and_asked_again_every_five_minutes_not_every_pass() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    let first = pass(&shared, &mut gh, T0).unwrap();
    gh.hidden.insert(REPO.to_string());
    let e = pass(&shared, &mut gh, T0 + 5).unwrap_err();
    assert_eq!(gh.log, asked_404());
    assert!(e.contains("o/big") && e.contains("404") && e.contains("does not exist, or this token cannot see it") && e.contains("found at") && e.contains("asks again every 5 minutes") && e.contains("6 hours"), "{e}");
    // The pass has this error, the same words each time, and no request is made for it until the
    // interval for asking again.
    for secs in [1, 20, FULL_READ_EVERY - 1] {
        assert_eq!(pass(&shared, &mut gh, T0 + 5 + secs).unwrap_err(), e);
        assert!(gh.log.is_empty(), "{secs} s: {:?}", gh.log);
    }
    assert_eq!(pass(&shared, &mut gh, T0 + 5 + FULL_READ_EVERY).unwrap_err(), e);
    assert_eq!(gh.log, asked_404());
    // What it had stays known, and it is said once in the notes.
    assert!(Arc::ptr_eq(&shared.known(REPO, LABEL).unwrap(), &first));
    let notes = shared.take_notes();
    assert!(notes.len() == 1 && notes[0].contains("404"), "{notes:?}");
    assert!(!shared.lost(REPO, LABEL), "not yet given up");
}

#[test]
fn after_six_hours_it_is_treated_as_gone_with_nothing_written_and_it_comes_back_by_itself() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    pass(&shared, &mut gh, T0).unwrap();
    gh.hidden.insert(REPO.to_string());
    let found = T0 + 5;
    let mut at = found;
    while at < found + MISSING_FOR {
        assert!(pass(&shared, &mut gh, at).is_err());
        assert!(!shared.lost(REPO, LABEL), "{at}");
        at += FULL_READ_EVERY;
    }
    // The six hours are out: an empty listing, which the loop answers as it does when the label is gone, and `lost`.
    let got = pass(&shared, &mut gh, at).unwrap();
    assert!(got.is_empty() && shared.lost(REPO, LABEL) && !shared.gone(REPO, LABEL));
    assert!(shared.take_notes().iter().any(|n| n.contains("treated as gone") && n.contains("nothing is written")));
    // Not asked at every pass, and the queue is not opened again until it is due.
    assert!(shared.lost_and_waiting(REPO, LABEL, Mono(at + 10)) && !shared.lost_and_waiting(REPO, LABEL, Mono(at + FULL_READ_EVERY)));
    assert!(pass(&shared, &mut gh, at + 10).unwrap().is_empty() && gh.log.is_empty());
    // Still not there when it is asked again.
    assert!(pass(&shared, &mut gh, at + FULL_READ_EVERY).unwrap().is_empty() && shared.lost(REPO, LABEL));
    assert_eq!(gh.log, asked_404());
    // It is there again: read, and the pull requests that carry the label enter as new.
    gh.hidden.clear();
    let back = pass(&shared, &mut gh, at + 2 * FULL_READ_EVERY).unwrap();
    assert_eq!(back.len(), 4);
    assert!(!shared.lost(REPO, LABEL));
    assert!(shared.take_notes().iter().any(|n| n.contains("can be reached again")));
    pass(&shared, &mut gh, at + 2 * FULL_READ_EVERY + 5).unwrap();
    assert_eq!(gh.log, questions());
}

#[test]
fn a_404_that_lasts_two_minutes_changes_nothing_and_ends_by_itself_at_the_next_look() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    let first = pass(&shared, &mut gh, T0).unwrap();
    let numbers = |l: &Arc<Vec<Labelled>>| l.iter().map(|p| p.number).collect::<Vec<_>>();
    // The repository answers 404 to question 1 and to its own address, for two minutes.
    gh.hidden.insert(REPO.to_string());
    assert!(pass(&shared, &mut gh, T0 + 5).is_err());
    assert!(pass(&shared, &mut gh, T0 + 125).is_err(), "it answers again, but it is asked again only every five minutes");
    gh.hidden.clear();
    assert!(!shared.lost(REPO, LABEL), "not given up: that takes `MISSING_FOR`");
    assert!(Arc::ptr_eq(&shared.known(REPO, LABEL).unwrap(), &first), "what it had stays what the readers know");
    // The next look: it is read, the doubt is gone, and the listing is what it was.
    let back = pass(&shared, &mut gh, T0 + 5 + FULL_READ_EVERY).unwrap();
    assert_eq!(numbers(&back), numbers(&first));
    assert!(!shared.lost(REPO, LABEL) && !shared.gone(REPO, LABEL));
    assert!(shared.take_notes().iter().any(|n| n.contains("can be reached again")));
    // And it is an ordinary repository again: an unchanged pass costs the usual questions.
    pass(&shared, &mut gh, T0 + 6 + FULL_READ_EVERY).unwrap();
    assert_eq!(gh.log, questions());
}

#[test]
fn a_404_of_question_1_when_the_repository_itself_answers_is_an_error_like_any_other() {
    // The repository is there and question 1 says 404 (nothing says it is lost): no doubt is made of it.
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    pass(&shared, &mut gh, T0).unwrap();
    gh.fail.insert("probe".into(), 404);
    let e = pass(&shared, &mut gh, T0 + 5).unwrap_err();
    assert!(e.contains("404") && !e.contains("cannot see it"), "{e}");
    assert_eq!(gh.count("repo"), 1);
    // Asked again at the next pass: it is not a state that waits.
    assert!(pass(&shared, &mut gh, T0 + 6).is_err());
    assert_eq!(gh.count("probe"), 1);
    assert!(!shared.lost(REPO, LABEL));
}

#[test]
fn a_renamed_repository_follows_the_301_once_and_says_the_new_name_in_the_error() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    pass(&shared, &mut gh, T0).unwrap();
    gh.renamed.insert(REPO.to_string(), (4242, "o/renamed".to_string()));
    let e = pass(&shared, &mut gh, T0 + 5).unwrap_err();
    assert_eq!(gh.log, vec!["probe".to_string(), "repository".to_string()], "the 301 of question 1, and the new name asked for once by its number");
    assert!(e.contains("o/big") && e.contains("301") && e.contains("o/renamed") && e.contains("configuration has to name o/renamed"), "{e}");
    // Held like any other: asked again in five minutes, not at every pass.
    assert_eq!(pass(&shared, &mut gh, T0 + 60).unwrap_err(), e);
    assert!(gh.log.is_empty());
    assert_eq!(pass(&shared, &mut gh, T0 + 5 + FULL_READ_EVERY).unwrap_err(), e);
    assert_eq!(gh.log, vec!["probe".to_string(), "repository".to_string()]);
}

#[test]
fn a_301_that_does_not_say_where_is_said_as_that() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    pass(&shared, &mut gh, T0).unwrap();
    // The number the 301 names is one nobody can read.
    gh.renamed.insert(REPO.to_string(), (4242, "o/renamed".to_string()));
    gh.fail.insert("repository".into(), 404);
    let e = pass(&shared, &mut gh, T0 + 5).unwrap_err();
    assert!(e.contains("301") && e.contains("does not say where to"), "{e}");
}

#[test]
fn the_number_in_the_address_of_a_moved_repository_is_read() {
    for (url, want) in [("https://api.github.com/repositories/4242/issues?labels=x", Some(4242)), ("https://api.github.com/repositories/7", Some(7)), ("https://api.github.com/repos/o/r/issues", None), ("https://api.github.com/repositories/x", None), ("", None)] {
        assert_eq!(repository_id(url), want, "{url}");
    }
}

/// A repository the configuration lists without a base is opened by asking for its default branch,
/// and that is the same state as a read that finds the repository unreachable.
fn branch(shared: &Shared, gh: &mut Gh, now: u64) -> Result<String, String> {
    gh.log.clear();
    shared.default_branch(REPO, LABEL, gh, Mono(now))
}

#[test]
fn opening_a_repository_without_a_base_that_answers_404_is_said_with_since_when_and_asked_every_five_minutes() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    assert_eq!(branch(&shared, &mut gh, T0).as_deref(), Ok("trunk"));
    gh.hidden.insert(REPO.to_string());
    let e = branch(&shared, &mut gh, T0 + 5).unwrap_err();
    assert_eq!(gh.log, vec!["repo".to_string()]);
    assert!(e.contains("o/big") && e.contains("404") && e.contains("does not exist, or this token cannot see it") && e.contains("found at") && e.contains("asks again every 5 minutes") && e.contains("6 hours"), "{e}");
    // The same words at every pass, and no request until it is due again.
    for secs in [1, 20, FULL_READ_EVERY - 1] {
        assert_eq!(branch(&shared, &mut gh, T0 + 5 + secs).unwrap_err(), e);
        assert!(gh.log.is_empty(), "{secs} s: {:?}", gh.log);
    }
    assert_eq!(branch(&shared, &mut gh, T0 + 5 + FULL_READ_EVERY).unwrap_err(), e);
    assert_eq!(gh.log, vec!["repo".to_string()]);
    // It is said once (in the notes, with the pass's other news) and the loop knows the words.
    let notes = shared.take_notes();
    assert!(notes.len() == 1 && notes[0] == e, "{notes:?}");
    assert_eq!(shared.unreachable_words(REPO, LABEL), Some(e));
    assert!(!shared.lost(REPO, LABEL), "not yet given up");
}

#[test]
fn a_read_that_found_the_repository_unreachable_holds_the_opening_too_and_the_other_way_round() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    gh.hidden.insert(REPO.to_string());
    let e = pass(&shared, &mut gh, T0).unwrap_err();
    // The read said it: the opening does not ask, and carries the same words.
    assert_eq!(branch(&shared, &mut gh, T0 + 10).unwrap_err(), e);
    assert!(gh.log.is_empty());
    assert_eq!(shared.take_notes().len(), 1);
    // Found by the opening first: the read after it holds as well, without a request.
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    gh.hidden.insert(REPO.to_string());
    let e = branch(&shared, &mut gh, T0).unwrap_err();
    assert_eq!(pass(&shared, &mut gh, T0 + 10).unwrap_err(), e);
    assert!(gh.log.is_empty(), "{:?}", gh.log);
}

#[test]
fn opening_a_repository_without_a_base_is_given_up_after_six_hours_and_comes_back_by_itself() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    gh.hidden.insert(REPO.to_string());
    let found = T0;
    let mut at = found;
    while at < found + MISSING_FOR {
        assert!(branch(&shared, &mut gh, at).unwrap_err().contains("found at"));
        assert!(!shared.lost(REPO, LABEL), "{at}");
        at += FULL_READ_EVERY;
    }
    // The six hours are out: said once, treated as gone, and the error says so.
    let e = branch(&shared, &mut gh, at).unwrap_err();
    assert!(e.contains("could not be reached for 6 hours") && e.contains("treated as gone") && e.contains("nothing is written to it"), "{e}");
    assert!(shared.lost(REPO, LABEL));
    assert_eq!(shared.unreachable_words(REPO, LABEL), Some(e.clone()));
    assert!(shared.take_notes().iter().any(|n| n.contains("treated as gone") && n.contains("nothing is written")));
    // Not asked at every pass; asked again every five minutes, and nothing more is said of it.
    assert_eq!(branch(&shared, &mut gh, at + 10).unwrap_err(), e);
    assert!(gh.log.is_empty());
    assert_eq!(branch(&shared, &mut gh, at + FULL_READ_EVERY).unwrap_err(), e);
    assert_eq!(gh.log, vec!["repo".to_string()]);
    assert!(shared.take_notes().is_empty());
    // It is there again: the branch is read, and the next read of the repository says it is back.
    gh.hidden.clear();
    assert_eq!(branch(&shared, &mut gh, at + 2 * FULL_READ_EVERY).as_deref(), Ok("trunk"));
    assert_eq!(pass(&shared, &mut gh, at + 2 * FULL_READ_EVERY).unwrap().len(), 4);
    assert!(!shared.lost(REPO, LABEL) && shared.unreachable_words(REPO, LABEL).is_none());
    assert!(shared.take_notes().iter().any(|n| n.contains("can be reached again")));
}

#[test]
fn opening_a_renamed_repository_without_a_base_says_the_new_name_and_waits_like_any_other() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    gh.renamed.insert(REPO.to_string(), (4242, "o/renamed".to_string()));
    let e = branch(&shared, &mut gh, T0).unwrap_err();
    assert_eq!(gh.log, vec!["repo".to_string(), "repository".to_string()]);
    assert!(e.contains("301") && e.contains("configuration has to name o/renamed"), "{e}");
    assert_eq!(branch(&shared, &mut gh, T0 + 60).unwrap_err(), e);
    assert!(gh.log.is_empty());
}

#[test]
fn an_answer_that_is_neither_found_nor_lost_is_an_error_of_the_opening_only() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    // The queue waits out GitHub's rate limit: nothing was asked, and nothing is believed about the repository.
    struct Held;
    impl Net for Held {
        fn get(&mut self, _: &Path, _: Option<&str>) -> Reply {
            Reply::none("waiting for GitHub's rate limit")
        }
        fn graphql(&mut self, _: &str, _: &Value) -> Reply {
            Reply::none("waiting for GitHub's rate limit")
        }
    }
    let e = shared.default_branch(REPO, LABEL, &mut Held, Mono(T0)).unwrap_err();
    assert!(e.contains("o/big") && e.contains("default branch") && e.contains("rate limit"), "{e}");
    assert!(shared.unreachable_words(REPO, LABEL).is_none() && shared.take_notes().is_empty());
    // Asked again at the next pass: this is not a state that waits.
    assert_eq!(branch(&shared, &mut gh, T0 + 1).as_deref(), Ok("trunk"));
    assert_eq!(gh.log, vec!["repo".to_string()]);
}

#[test]
fn the_error_of_opening_that_the_notes_said_is_not_said_again_and_any_other_is() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    gh.hidden.insert(REPO.to_string());
    let e = branch(&shared, &mut gh, T0).unwrap_err();
    assert!(!shared.unsaid(REPO, LABEL, &e), "the words of the state are in the notes");
    assert!(shared.unsaid(REPO, LABEL, "asking for its default branch: 502 bad"), "another error is said");
    assert!(shared.unsaid("o/other", LABEL, &e), "so is the same text of another repository");
    // Given up: the words of that are in the notes as well.
    let e = branch(&shared, &mut gh, T0 + MISSING_FOR).unwrap_err();
    assert!(shared.lost(REPO, LABEL) && !shared.unsaid(REPO, LABEL, &e));
}
