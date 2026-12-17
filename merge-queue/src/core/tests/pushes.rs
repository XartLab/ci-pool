//! The queue's pause, freezes and merge windows as a part that pushes into the branch of a pull
//! request (the conflict pass) sees them: the same rules and the same facts the queue judges its
//! batches by, asked of the same hub. No GitHub and no clock: the time is passed in.
use super::*;
use crate::core::rules::{rules_for, Book, PauseRec};
use crate::schedule::{parse_instant, Zone};

fn at(t: &str) -> u64 {
    parse_instant(t, &Zone::UTC).unwrap()
}

fn rules(toml: &str) -> Rules {
    rules_for(&toml::from_str(toml).unwrap(), &Book::default(), "o/r", "main").unwrap()
}

fn paused(reason: &str) -> Rules {
    Rules { pause: Some(PauseRec { repo: None, base: None, reason: reason.into(), since: 1 }), ..Rules::default() }
}

fn facts(entries: &[(u64, &[&str], &str)]) -> BTreeMap<u64, Facts> {
    entries.iter().map(|(n, l, a)| (*n, Facts { base: "main".into(), author: a.to_string(), labels: l.iter().map(|x| x.to_string()).collect(), ..Default::default() })).collect()
}

fn prs(numbers: &[u64]) -> Vec<Pr> {
    numbers.iter().map(|n| Pr { number: *n, head_sha: format!("h{n}") }).collect()
}

const RELEASE: &str = "[[freeze]]\nreason = \"release\"\nstarts = \"2026-12-24T18:00:00Z\"\nends = \"2026-12-25T06:00:00Z\"\nlabels = [\"release\"]\n";
const DEPS: &str = "[[schedule]]\nname = \"deps\"\nauthors = [\"dependabot[bot]\"]\ndays = \"Mon-Fri\"\nhours = \"09:00-11:00\"\n";
const UNTIL: &str = "frozen: release (until 2026-12-25T06:00:00Z)";

#[test]
fn a_pause_holds_a_push_into_every_pull_request_and_nothing_else_is_asked() {
    let mut hub = Fake::new(&[1, 2]);
    hub.rules = paused("CI incident");
    // A freezing issue is a request; under a pause the answer does not depend on it.
    hub.frozen = Some("frozen by #9 (x): close that issue to resume merging".into());
    let held = pushes_held(&mut hub, &prs(&[1, 2]), 0);
    let why = "the merge queue is paused: CI incident";
    assert_eq!(held, BTreeMap::from([(1, why.to_string()), (2, why.to_string())]));
    assert!(pushes_held(&mut hub, &[], 0).is_empty(), "no pull request, nothing held");
}

#[test]
fn a_freeze_holds_a_push_into_the_pull_requests_it_names_while_it_lasts() {
    let mut hub = Fake::new(&[1, 2]);
    hub.rules = rules(RELEASE);
    hub.facts = facts(&[(1, &["release"], "alice"), (2, &[], "alice")]);
    let (before, during, after) = (at("2026-12-24T17:00:00Z"), at("2026-12-24T19:00:00Z"), at("2026-12-25T07:00:00Z"));
    assert!(pushes_held(&mut hub, &prs(&[1, 2]), before).is_empty(), "not begun");
    assert_eq!(pushes_held(&mut hub, &prs(&[1, 2]), during), BTreeMap::from([(1, UNTIL.to_string())]), "the one it does not name is pushed into");
    assert!(pushes_held(&mut hub, &prs(&[1, 2]), after).is_empty(), "ended");
}

#[test]
fn a_freezing_issue_holds_every_push_and_a_closed_merge_window_the_pull_requests_it_governs() {
    let mut hub = Fake::new(&[21, 22]);
    hub.frozen = Some("frozen by #3 (release): close that issue to resume merging".into());
    assert_eq!(pushes_held(&mut hub, &prs(&[21, 22]), 0).len(), 2);
    hub.frozen = None;
    hub.rules = rules(DEPS);
    hub.facts = facts(&[(21, &[], "dependabot[bot]"), (22, &[], "alice")]);
    // 2026-12-19 is a Saturday, 2026-12-21 a Monday.
    let held = pushes_held(&mut hub, &prs(&[21, 22]), at("2026-12-19T10:00:00Z"));
    assert_eq!(held.keys().copied().collect::<Vec<_>>(), vec![21]);
    assert!(held[&21].contains("the merge window of deps is closed"), "{held:?}");
    assert!(pushes_held(&mut hub, &prs(&[21, 22]), at("2026-12-21T09:00:00Z")).is_empty(), "the window is open");
}

#[test]
fn rules_that_cannot_be_read_hold_every_push_and_say_why() {
    let mut hub = Fake::new(&[1, 2]);
    hub.rules_err = Some("holds.json: not json".into());
    let held = pushes_held(&mut hub, &prs(&[1, 2]), 0);
    assert_eq!(held.len(), 2);
    assert!(held[&1].contains("could not be read") && held[&1].contains("holds.json: not json") && held[&1].contains("nothing is pushed until it can"), "{held:?}");
}

#[test]
fn the_last_look_reads_the_rules_again_and_a_pause_made_since_the_pass_began_holds_the_push() {
    let mut hub = Fake::new(&[1]);
    let pr = &prs(&[1])[0];
    assert_eq!(push_held_now(&mut hub, pr), None, "nothing newer than what the pass began with");
    hub.later = Some(Ok((paused("deploy"), 5)));
    assert_eq!(push_held_now(&mut hub, pr).as_deref(), Some("the merge queue is paused: deploy"));
    hub.later = Some(Ok((rules(RELEASE), at("2026-12-24T19:00:00Z"))));
    hub.facts = facts(&[(1, &["release"], "alice")]);
    assert_eq!(push_held_now(&mut hub, pr).as_deref(), Some(UNTIL), "a freeze made since then");
    hub.facts = facts(&[(1, &[], "alice")]);
    assert_eq!(push_held_now(&mut hub, pr), None, "one that does not name it");
    hub.later = Some(Err("holds.json: cut".into()));
    assert!(push_held_now(&mut hub, pr).is_some_and(|w| w.contains("could not be read") && w.contains("holds.json: cut")));
}
