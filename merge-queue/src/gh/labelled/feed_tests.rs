//! The event feed on a busy repository: it moves at almost every pass (somebody subscribed, somebody
//! was mentioned) and the listing is read only when an event on the page can change it.
use super::feed::FEED_PAGE;
use super::tests::{pass, questions, world, REPO};
use super::*;
use crate::gh::fake::{Gh, LABEL};

const T0: u64 = 1000;

fn graphql_requests(gh: &Gh) -> usize {
    gh.count("list") + gh.count("changed") + gh.count("fresh") + gh.count("search")
}

#[test]
fn a_busy_repository_with_nothing_relevant_costs_two_requests_a_pass_and_no_graphql() {
    // About 6 events a minute, all of them somebody subscribing or being mentioned: 2 in each pass of 20 s.
    let (shared, mut gh) = (Shared::default(), world(30, 6));
    let first = pass(&shared, &mut gh, T0).unwrap();
    let sent = gh.sent.len();
    for k in 1..=14u64 {
        gh.noise(REPO, 2);
        let got = pass(&shared, &mut gh, T0 + 20 * k).unwrap();
        assert_eq!(gh.log, questions(), "pass {k}");
        assert!(Arc::ptr_eq(&got, &first), "pass {k}: the listing is the one before");
    }
    assert_eq!(gh.sent.len(), sent, "no GraphQL at all");
    // What it learned from the events it did not need: they are not asked about again, and the
    // answer of the feed is the one kept for the next conditional request.
    let tag = gh.get(&events_path(REPO), None).etag;
    let page: Vec<u64> = gh.events.iter().rev().take(FEED_PAGE).map(|e| e.0).collect();
    {
        let m = locked(&shared.0.repos);
        let e = m.values().next().unwrap();
        assert_eq!((e.tags.events.clone(), e.tags.seen.clone()), (tag, page));
    }
    // The pass after those, with nothing new at all, is the plain unchanged one.
    pass(&shared, &mut gh, T0 + 20 * 14 + 5).unwrap();
    assert_eq!(gh.log, questions());
}

#[test]
fn what_the_page_says_about_the_listing_decides_whether_it_is_read() {
    // Each event on the feed after a read, and whether the next pass reads the listing. The pull
    // request an event is about is one that is in the listing (a member) or one that is not.
    type Make = fn(&mut Gh, u64, u64);
    // (what, event, a member's number is passed first and a non-member's second, read)
    let cases: Vec<(&str, Make, bool)> = vec![
        ("somebody subscribed", |g, _, _| g.noise(REPO, 1), false),
        ("another label put on a pull request that is not queued", |g, _, other| g.tag(REPO, other, "p1"), false),
        ("a pull request that is not queued is closed", |g, _, other| g.close(REPO, other), false),
        ("a pull request that is not queued is merged", |g, _, other| g.merge(REPO, other), false),
        (
            "a member's label taken off (not the newest one)",
            |g, member, _| {
                g.unlabel(REPO, member);
                g.pulls.iter_mut().find(|p| p.number == member).unwrap().updated = 0;
            },
            true,
        ),
        (
            "a member is merged",
            |g, member, _| {
                g.merge(REPO, member);
                g.pulls.iter_mut().find(|p| p.number == member).unwrap().updated = 0;
            },
            true,
        ),
        (
            "the queue's label put on a pull request that was not queued",
            |g, _, other| {
                g.label(REPO, other);
                g.pulls.iter_mut().find(|p| p.number == other).unwrap().updated = 0;
            },
            true,
        ),
        (
            "a closed pull request that carries the label is opened again",
            |g, _, other| {
                g.pulls.iter_mut().find(|p| p.number == other).unwrap().labels.push(LABEL.into());
                g.reopen(REPO, other);
                g.pulls.iter_mut().find(|p| p.number == other).unwrap().updated = 0;
            },
            true,
        ),
    ];
    for (what, make, read) in cases {
        let (shared, mut gh) = (Shared::default(), world(30, 6));
        let first = pass(&shared, &mut gh, T0).unwrap();
        let top = gh.pulls.iter().filter(|p| p.labels.iter().any(|l| l == LABEL)).max_by_key(|p| (p.updated, p.number)).unwrap().number;
        let member = first.iter().map(|p| p.number).find(|n| *n != top).unwrap();
        let other = gh.pulls.iter().find(|p| !p.labels.iter().any(|l| l == LABEL)).unwrap().number;
        if what.starts_with("a closed pull request") {
            gh.pulls.iter_mut().find(|p| p.number == other).unwrap().open = false;
            // Read again with it closed, so that "opened again" is news.
            gh.noise(REPO, 1);
            pass(&shared, &mut gh, T0 + 1).unwrap();
        }
        make(&mut gh, member, other);
        pass(&shared, &mut gh, T0 + 5).unwrap();
        let asked = graphql_requests(&gh);
        assert_eq!(asked > 0, read, "{what}: {:?}", gh.log);
        assert_eq!(gh.log[..2], ["probe", "events"], "{what}");
    }
}

#[test]
fn more_events_than_a_page_since_the_last_one_seen_reads_the_listing_as_what_changed() {
    // (new events since the last pass, whether the page reaches back to the last one seen)
    for (new, reached) in [(1, true), (FEED_PAGE - 1, true), (FEED_PAGE, false), (3 * FEED_PAGE, false)] {
        let (shared, mut gh) = (Shared::default(), world(30, 6));
        pass(&shared, &mut gh, T0).unwrap();
        gh.noise(REPO, new);
        pass(&shared, &mut gh, T0 + 5).unwrap();
        let want: Vec<&str> = if reached { vec!["probe", "events"] } else { vec!["probe", "events", "changed"] };
        assert_eq!(gh.log, want, "{new} new events, a page of {FEED_PAGE}");
    }
}

#[test]
fn a_plain_push_is_in_no_feed_and_the_first_question_sees_it() {
    let (shared, mut gh) = (Shared::default(), world(30, 6));
    let first = pass(&shared, &mut gh, T0).unwrap();
    let events = gh.events.len();
    gh.push(REPO, first[2].number);
    assert_eq!(gh.events.len(), events, "no event");
    let got = pass(&shared, &mut gh, T0 + 5).unwrap();
    assert_eq!(gh.log, vec!["probe", "events", "changed"]);
    assert_eq!(got.iter().find(|p| p.number == first[2].number).map(|p| p.head.clone()), Some(format!("sha{}x", first[2].number)));
}

#[test]
fn the_feed_is_asked_for_a_page_and_the_events_of_a_failed_read_are_judged_again() {
    assert_eq!(events_path("o/r").as_str(), format!("/repos/o/r/issues/events?per_page={FEED_PAGE}"));
    let (shared, mut gh) = (Shared::default(), world(30, 6));
    let first = pass(&shared, &mut gh, T0).unwrap();
    // A relevant event, and the read it calls for fails: nothing is marked as seen.
    gh.unlabel(REPO, first[1].number);
    gh.pulls.iter_mut().find(|p| p.number == first[1].number).unwrap().updated = 0;
    let seen = locked(&shared.0.repos).values().next().unwrap().tags.clone();
    gh.fail.insert("changed".into(), 500);
    assert!(pass(&shared, &mut gh, T0 + 5).is_err());
    assert_eq!(locked(&shared.0.repos).values().next().unwrap().tags, seen, "the events of a read that failed are still news");
    gh.fail.clear();
    let got = pass(&shared, &mut gh, T0 + 10).unwrap();
    assert_eq!(got.len(), 5);
}

#[test]
fn an_event_that_arrives_late_with_a_lower_id_than_one_already_seen_is_still_news() {
    // The page is in the order of creation and ids are not (one inversion was seen in 100 real
    // events): the unlabeling of a member has an id below the one of the event seen before it.
    let (shared, mut gh) = (Shared::default(), world(30, 6));
    let first = pass(&shared, &mut gh, T0).unwrap();
    gh.noise(REPO, 2);
    pass(&shared, &mut gh, T0 + 5).unwrap();
    assert_eq!(gh.log, questions());
    let member = first[1].number;
    gh.unlabel(REPO, member);
    gh.pulls.iter_mut().find(|p| p.number == member).unwrap().updated = 0;
    gh.backdate();
    let (newest_id, last_id) = (gh.events[gh.events.len() - 1].0, gh.events[gh.events.len() - 2].0);
    assert!(newest_id < last_id, "the id is lower than the one before it");
    let got = pass(&shared, &mut gh, T0 + 10).unwrap();
    assert_eq!(gh.log, vec!["probe", "events", "changed", "list"], "the member that left is read");
    assert_eq!(got.len(), 5);
}
