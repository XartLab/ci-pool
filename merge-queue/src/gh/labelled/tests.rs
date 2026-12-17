//! The labelled read against a GitHub in memory (`gh::fake`) that counts requests.
use super::*;
use crate::core::ready_on;
use crate::gh::fake::{stamp, Gh, LABEL};
use crate::gh::limit::Decision;

pub(super) const REPO: &str = "o/big";

/// `open` open pull requests of which `labelled` carry the label, the labelled ones spread among the others.
pub(super) fn world(open: usize, labelled: usize) -> Gh {
    let mut gh = Gh::default();
    let every = (open / labelled.max(1)).max(1);
    let mut made = 0;
    for i in 0..open {
        let take = made < labelled && i % every == 0;
        gh.add(REPO, "main", take);
        made += take as usize;
    }
    while made < labelled {
        gh.add(REPO, "main", true);
        made += 1;
    }
    gh
}

pub(super) fn pass(shared: &Shared, gh: &mut Gh, now: u64) -> Result<Arc<Vec<Labelled>>, String> {
    shared.begin_pass();
    gh.log.clear();
    shared.read(REPO, LABEL, gh, Mono(now))
}

/// What an unchanged pass costs: the two conditional questions, nothing else.
pub(super) fn questions() -> Vec<String> {
    vec!["probe".to_string(), "events".to_string()]
}

fn pages(n: usize) -> usize {
    n.div_ceil(100).max(1)
}

#[test]
fn an_unchanged_pass_costs_two_requests_at_every_size_and_a_first_pass_follows_the_labelled() {
    // (open pull requests, labelled): the open ones must not matter.
    for (open, labelled) in [(10, 5), (1000, 5), (10_000, 5), (1000, 100), (1000, 1000)] {
        let (shared, mut gh) = (Shared::default(), world(open, labelled));
        let first = pass(&shared, &mut gh, 1000).unwrap();
        assert_eq!(first.len(), labelled, "{open} open, {labelled} labelled");
        assert_eq!(gh.log.len(), pages(labelled) + 2, "first pass at {open} open, {labelled} labelled: {:?}", gh.count("list"));
        assert_eq!((gh.count("probe"), gh.count("events"), gh.count("list")), (1, 1, pages(labelled)));
        // Nothing changed: the two questions answer 304 and that is all.
        let again = pass(&shared, &mut gh, 1010).unwrap();
        assert_eq!((gh.log.clone(), Arc::ptr_eq(&first, &again)), (questions(), true), "unchanged pass at {open} open, {labelled} labelled");
        // One labelled pull request got a push: the questions, and one page of what changed.
        let n = first[labelled / 2].number;
        gh.push(REPO, n);
        let changed = pass(&shared, &mut gh, 1020).unwrap();
        assert_eq!(gh.log, vec!["probe", "events", "changed"], "changed pass at {open} open, {labelled} labelled");
        assert_eq!(changed.iter().find(|p| p.number == n).map(|p| p.head.clone()), Some(format!("sha{n}x")));
        assert_eq!(changed.len(), labelled);
        // ... and the pass after it is unchanged again.
        pass(&shared, &mut gh, 1030).unwrap();
        assert_eq!(gh.log, questions());
    }
}

#[test]
fn a_second_ask_in_the_same_pass_costs_nothing_whoever_asks() {
    // Two queues (two bases) of one repository, and the loop's own look: one read.
    let (shared, mut gh) = (Shared::default(), world(50, 7));
    gh.add(REPO, "release", true);
    shared.begin_pass();
    let a = shared.read(REPO, LABEL, &mut gh, Mono(5)).unwrap();
    let b = shared.read(REPO, LABEL, &mut gh, Mono(5)).unwrap();
    let c = shared.read(&REPO.to_uppercase(), &LABEL.to_uppercase(), &mut gh, Mono(5)).unwrap();
    assert!(Arc::ptr_eq(&a, &b) && Arc::ptr_eq(&a, &c));
    assert_eq!(gh.log.len(), 3, "the two questions and one page for all of them: {:?}", gh.log);
    assert_eq!((ready_on(&a, "main", LABEL).len(), ready_on(&a, "release", LABEL).len()), (7, 1));
}

#[test]
fn a_labelled_pull_request_created_after_600_older_open_ones_is_seen() {
    let (shared, mut gh) = (Shared::default(), Gh::default());
    gh.open(REPO, 600);
    let late = gh.add(REPO, "main", true);
    assert_eq!(late, 601);
    // What `main` did: list the open pull requests of the base, five pages of 100 at most, and stop
    // without a word. The labelled one is on the seventh page.
    let mut seen = Vec::new();
    for page in 1..=5 {
        let r = gh.get(&Path::repo(REPO).then("/pulls").query("state", "open").query("base", "main").query("sort", "created").query("direction", "asc").query("per_page", "100").query_num("page", page as u64), None);
        seen.extend(r.body.as_array().unwrap().iter().map(|p| p["number"].as_u64().unwrap()));
    }
    assert_eq!((seen.len(), seen.contains(&late)), (500, false), "the old reader never saw it");
    gh.log.clear();
    let got = pass(&shared, &mut gh, 0).unwrap();
    assert_eq!(got.iter().map(|p| p.number).collect::<Vec<_>>(), vec![late]);
    assert_eq!(gh.log.len(), 3);
}

#[test]
fn a_thousand_labelled_are_all_read_and_a_hundred_and_first_page_is_not_a_limit() {
    let (shared, mut gh) = (Shared::default(), world(3000, 2345));
    let got = pass(&shared, &mut gh, 0).unwrap();
    assert_eq!(got.len(), 2345);
    assert_eq!(got.iter().map(|p| p.number).collect::<std::collections::BTreeSet<_>>().len(), 2345);
    assert_eq!(gh.count("list"), 24);
}

#[test]
fn a_cursor_that_repeats_is_an_error_for_that_repository_only_and_not_a_hang() {
    let (shared, mut gh) = (Shared::default(), Gh::default());
    gh.add("o/good", "main", true);
    for _ in 0..150 {
        gh.add("o/bad", "main", true);
    }
    gh.endless.insert("o/bad".into());
    shared.begin_pass();
    let bad = shared.read("o/bad", LABEL, &mut gh, Mono(0)).unwrap_err();
    assert!(bad.contains("o/bad") && bad.contains("twice"), "{bad}");
    assert!(gh.count("list") <= 3, "it stopped at the repeat, after {} pages", gh.count("list"));
    // Nothing of it was kept as if it were a listing; the other repository is not touched by it.
    assert!(shared.known("o/bad", LABEL).is_none());
    assert_eq!(shared.read("o/good", LABEL, &mut gh, Mono(0)).unwrap().len(), 1);
    // The same pass asks again: the same error, no new request.
    let n = gh.log.len();
    assert_eq!(shared.read("o/bad", LABEL, &mut gh, Mono(0)).unwrap_err(), bad);
    assert_eq!(gh.log.len(), n);
}

#[test]
fn a_read_that_fails_keeps_the_previous_result_and_the_pass_gets_the_error() {
    let (shared, mut gh) = (Shared::default(), world(30, 3));
    let first = pass(&shared, &mut gh, 0).unwrap();
    // The probe fails: an error, and what was known stays known.
    gh.fail.insert("probe".into(), 502);
    let e = pass(&shared, &mut gh, 5).unwrap_err();
    assert!(e.contains("502") && e.contains(REPO), "{e}");
    assert!(Arc::ptr_eq(&shared.known(REPO, LABEL).unwrap(), &first));
    // The listing fails after a change, and so does an answer with data and errors together.
    gh.fail.clear();
    gh.push(REPO, first[0].number);
    gh.fail.insert("list".into(), 500);
    assert!(pass(&shared, &mut gh, 10).unwrap_err().contains("500"));
    gh.fail.clear();
    gh.partial.insert(REPO.into());
    assert!(pass(&shared, &mut gh, 15).unwrap_err().contains("Something went wrong"));
    assert!(Arc::ptr_eq(&shared.known(REPO, LABEL).unwrap(), &first), "a partial read replaced nothing");
    // GitHub answers again: the next pass reads and goes on from there.
    gh.partial.clear();
    let healed = pass(&shared, &mut gh, 20).unwrap();
    assert_eq!(healed.len(), 3);
    assert_eq!(healed.iter().find(|p| p.number == first[0].number).map(|p| p.head.as_str()), Some("sha1x"));
}

#[test]
fn what_neither_question_can_see_is_read_when_the_listing_is_five_minutes_old() {
    assert_eq!(FULL_READ_EVERY, 5 * 60, "a listing neither question has moved is read in full every five minutes");
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    let first = pass(&shared, &mut gh, 1000).unwrap();
    let top = gh.pulls.iter().filter(|p| p.labels.iter().any(|l| l == LABEL)).max_by_key(|p| (p.updated, p.number)).unwrap().number;
    let other = first.iter().map(|p| p.number).find(|n| *n != top).unwrap();
    // A label taken off a member that is not the most recently updated one, in a way GitHub makes no
    // event of: the pull request has left the list the first question asks for, whose first item is
    // the same as before, and the feed has nothing new.
    gh.change(REPO, other, |p| p.labels.retain(|l| l != LABEL));
    gh.pulls.iter_mut().find(|p| p.number == other).unwrap().updated = 0;
    for secs in [1, 30, 200, FULL_READ_EVERY - 1] {
        let got = pass(&shared, &mut gh, 1000 + secs).unwrap();
        assert_eq!((gh.log.clone(), got.len()), (questions(), 4), "{secs} s after the read the removal is still unseen");
    }
    // Five minutes after the full read the questions still say 304, and the listing is read in full anyway.
    let got = pass(&shared, &mut gh, 1000 + FULL_READ_EVERY).unwrap();
    assert_eq!((gh.count("probe"), gh.count("events"), gh.count("list"), got.len()), (1, 1, 1, 3));
    assert!(got.iter().all(|p| p.number != other));
    // The five minutes count from that read, not from the first.
    pass(&shared, &mut gh, 1000 + FULL_READ_EVERY + 5).unwrap();
    assert_eq!(gh.log, questions());
}

#[test]
fn a_member_that_leaves_the_set_is_seen_at_once_through_the_feed_wherever_it_was_in_the_order() {
    // The first question cannot see these (the most recently updated member is the same one); the
    // feed has an event for each, so the pass reads what changed, finds the count is off, and reads in full.
    type Leave = fn(&mut Gh, u64);
    let cases: Vec<(&str, Leave)> = vec![("its label taken off", |g, n| g.unlabel(REPO, n)), ("closed or merged", |g, n| g.close(REPO, n))];
    for (what, leave) in cases {
        let (shared, mut gh) = (Shared::default(), world(30, 6));
        let first = pass(&shared, &mut gh, 0).unwrap();
        let top = gh.pulls.iter().filter(|p| p.labels.iter().any(|l| l == LABEL)).max_by_key(|p| (p.updated, p.number)).unwrap().number;
        let other = first.iter().map(|p| p.number).find(|n| *n != top).unwrap();
        // The member is touched by this, and so would be the most recently updated one: to show that
        // it is the feed and not the first question, the touch is undone.
        leave(&mut gh, other);
        gh.pulls.iter_mut().find(|p| p.number == other).unwrap().updated = 0;
        let got = pass(&shared, &mut gh, 5).unwrap();
        assert!(got.iter().all(|p| p.number != other) && got.len() == 5, "{what}: seen at once, 5 s after the read");
        assert_eq!((gh.count("probe"), gh.count("events"), gh.count("changed"), gh.count("list")), (1, 1, 1, 1), "{what}: the questions, what changed, then the whole listing because the count was off");
        pass(&shared, &mut gh, 10).unwrap();
        assert_eq!(gh.log, questions(), "{what}: and cheap again");
    }
}

#[test]
fn one_changed_among_a_thousand_labelled_costs_the_questions_and_one_page() {
    let (shared, mut gh) = (Shared::default(), world(1500, 1000));
    let first = pass(&shared, &mut gh, 0).unwrap();
    assert_eq!(gh.count("list"), 10);
    // A push: only the first question moves.
    gh.push(REPO, first[500].number);
    let got = pass(&shared, &mut gh, 1).unwrap();
    assert_eq!(gh.log, vec!["probe", "events", "changed"], "probes + 1 page");
    assert_eq!(got.len(), 1000);
    // The label put on one more pull request: both move, the set grows by one, the count agrees: no full read.
    let late = gh.add(REPO, "main", false);
    gh.label(REPO, late);
    let got = pass(&shared, &mut gh, 2).unwrap();
    assert_eq!(gh.log, vec!["probe", "events", "changed"]);
    assert_eq!(got.len(), 1001);
    assert!(got.iter().any(|p| p.number == late));
    // Many changes: as many pages as it takes to reach the first pull request older than the listing.
    for p in first.iter().take(250) {
        gh.push(REPO, p.number);
    }
    let got = pass(&shared, &mut gh, 3).unwrap();
    assert_eq!(gh.count("changed"), 3, "250 changed fill three pages of 100, the third ends at an old one");
    assert_eq!((gh.count("list"), got.len()), (0, 1001));
    assert_eq!(got.iter().filter(|p| p.head.ends_with('x')).count(), 251, "the 250 and the one pushed before");
}

#[test]
fn an_error_makes_the_next_read_a_full_one() {
    let (shared, mut gh) = (Shared::default(), world(10, 3));
    pass(&shared, &mut gh, 0).unwrap();
    gh.fail.insert("events".into(), 502);
    let e = pass(&shared, &mut gh, 5).unwrap_err();
    assert!(e.contains("502") && e.contains("anything happened"), "{e}");
    gh.fail.clear();
    let got = pass(&shared, &mut gh, 10).unwrap();
    assert_eq!((gh.count("probe"), gh.count("events"), gh.count("list"), got.len()), (1, 1, 1, 3));
    pass(&shared, &mut gh, 15).unwrap();
    assert_eq!(gh.log, questions());
}

#[test]
fn the_queues_own_writes_make_the_next_read_ask_without_the_etags() {
    let (shared, mut gh) = (Shared::default(), world(20, 4));
    let first = pass(&shared, &mut gh, 0).unwrap();
    let top = gh.pulls.iter().filter(|p| p.labels.iter().any(|l| l == LABEL)).max_by_key(|p| (p.updated, p.number)).unwrap().number;
    let other = first.iter().map(|p| p.number).find(|n| *n != top).unwrap();
    // The queue takes a pull request out (it removes the label) and says so, in a way that leaves no event.
    gh.pulls.iter_mut().find(|p| p.number == other).unwrap().labels.retain(|l| l != LABEL);
    shared.forget(REPO, LABEL);
    let got = pass(&shared, &mut gh, 5).unwrap();
    assert_eq!((gh.count("probe"), gh.count("events"), gh.count("changed"), gh.count("list"), got.len()), (1, 1, 1, 1, 3));
    // And the pass after it is cheap again.
    pass(&shared, &mut gh, 10).unwrap();
    assert_eq!(gh.log, questions());
}

#[test]
fn what_moves_the_first_question_is_read_at_once() {
    // Each change a person can make to the member it looks at, none of them through the queue, and
    // whether the count then calls for a full read (a member left the set).
    type Change = fn(&mut Gh, u64);
    let cases: Vec<(&str, Change, bool)> = vec![
        ("a push", |g, n| g.push(REPO, n), false),
        ("a force push, which the feed also says", |g, n| g.force_push(REPO, n), false),
        ("a base change", |g, n| g.change(REPO, n, |p| p.base = "release".into()), false),
        ("a draft toggle", |g, n| g.change(REPO, n, |p| p.draft = true), false),
        (
            "a label added to another pull request",
            |g, _| {
                let m = g.add(REPO, "main", false);
                g.change(REPO, m, |p| p.labels.push(LABEL.into()));
            },
            false,
        ),
        ("the most recently updated member closed", |g, n| g.change(REPO, n, |p| p.open = false), true),
    ];
    for (what, change, full) in cases {
        let (shared, mut gh) = (Shared::default(), world(12, 3));
        let first = pass(&shared, &mut gh, 0).unwrap();
        let newest = gh.pulls.iter().filter(|p| p.labels.iter().any(|l| l == LABEL)).max_by_key(|p| (p.updated, p.number)).unwrap().number;
        // The change is made to the member the first question looks at, as a person's change touches it.
        change(&mut gh, newest);
        let got = pass(&shared, &mut gh, 3).unwrap();
        assert_eq!((gh.count("changed"), gh.count("list")), (1, full as usize), "{what}: read at once");
        assert_ne!(*got, *first, "{what}: the listing says something else now");
    }
}

#[test]
fn the_questions_ask_the_feed_and_the_label_by_these_paths() {
    assert_eq!(events_path("o/r").as_str(), "/repos/o/r/issues/events?per_page=10");
    assert_eq!(label_path("o/r", "needs work/ok").as_str(), "/repos/o/r/labels/needs%20work%2Fok");
}

#[test]
fn the_first_question_asks_the_one_most_recently_updated_item_and_escapes_the_label() {
    assert_eq!(probe_path("o/r", "ready-to-merge").as_str(), "/repos/o/r/issues?labels=ready-to-merge&state=open&sort=updated&direction=desc&per_page=1");
    assert_eq!(probe_path("o/r", "needs work/ok").as_str(), "/repos/o/r/issues?labels=needs%20work%2Fok&state=open&sort=updated&direction=desc&per_page=1");
}

#[test]
fn every_value_goes_as_a_variable_never_into_the_query_text() {
    let (shared, mut gh) = (Shared::default(), Gh::default());
    let label = "x\") { evil } #\"";
    gh.add("o/r", "main", false);
    shared.begin_pass();
    shared.read("o/r", label, &mut gh, Mono(0)).unwrap();
    // An account that is not a name a search can be made for is refused before any request is made
    // (`wire::search_account`); a label with a quote or a bracket is a quoted term, whatever it holds.
    let found = search_repos(&mut gh, "me\" user:other", label);
    assert!(found.unwrap_err().contains("is not an account name"));
    assert!(search_repos(&mut gh, "me", label).is_ok());
    // What changed, and the members by number, are asked the same way.
    gh.push("o/r", 1);
    gh.label("o/r", 1);
    shared.begin_pass();
    shared.read("o/r", label, &mut gh, Mono(5)).unwrap();
    shared.fresh("o/r", label, &[1, 2], &mut gh, Mono(5)).unwrap();
    assert!(!gh.sent.is_empty());
    for (query, vars) in &gh.sent {
        for v in ["evil", "o/r", "me\"", "other"] {
            assert!(!query.contains(v), "{v} is in the text of `{query}`");
        }
        // Every variable the text uses is declared, and every one declared is given.
        let used: std::collections::BTreeSet<&str> = query.match_indices('$').map(|(i, _)| query[i + 1..].split(|c: char| !c.is_alphanumeric()).next().unwrap_or("")).collect();
        let given: std::collections::BTreeSet<&str> = vars.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(used, given, "{query}");
    }
    assert!(gh.sent[0].1["l"].as_str() == Some(label));
}

#[test]
fn the_listing_asks_for_what_the_queue_and_the_others_need_and_nothing_is_dropped_silently() {
    for field in ["number", "title", "body", "isDraft", "baseRefName", "headRefName", "headRefOid", "updatedAt", "createdAt", "author{login}", "isCrossRepository", "headRepository{nameWithOwner}", "maintainerCanModify", "reviewDecision", "milestone{title}", "mergeCommit{oid}", "labels(first:100){totalCount nodes{name}}", "totalCount", "pageInfo{hasNextPage endCursor}", "states:OPEN", "labels:[$l]", "after:$after", "orderBy:{field:CREATED_AT,direction:ASC}"] {
        assert!(LIST_QUERY.contains(field), "{field}");
    }
    // What changed is the same question, the most recently updated first; and nothing asks for `mergeable`.
    assert!(CHANGED_QUERY.contains("orderBy:{field:UPDATED_AT,direction:DESC}") && CHANGED_QUERY.contains("totalCount"));
    for q in [LIST_QUERY.to_string(), CHANGED_QUERY.to_string(), fresh_query(2)] {
        assert!(!q.contains("mergeable"), "{q}");
    }
    let (shared, mut gh) = (Shared::default(), Gh::default());
    let n = gh.add("o/r", "dev", true);
    gh.change("o/r", n, |p| p.draft = true);
    shared.begin_pass();
    let got = shared.read("o/r", LABEL, &mut gh, Mono(0)).unwrap();
    let want = Labelled { number: 1, title: "PR 1".into(), body: "body of 1".into(), head: "sha1".into(), head_ref: "branch1".into(), base: "dev".into(), author: "someone".into(), fork: false, head_repo: "o/r".into(), maintainer_can_modify: true, draft: true, created: stamp(1), updated: stamp(2), labels: vec!["bug".into(), LABEL.into()], state: PrState::Open, review_decision: String::new(), milestone: String::new(), labelled_at: vec![(LABEL.into(), stamp(1))], merge_commit: String::new() };
    assert_eq!(got[0], want);
    // A node without a head is an error for the read, not a pull request left out.
    assert!(list::parse(&json!({"number": 3, "baseRefName": "main"})).is_err());
    let bare = json!({"number": 3, "baseRefName": "main", "headRefOid": "a", "author": null, "headRepository": null, "labels": {"totalCount": 0, "nodes": []}});
    assert_eq!(list::parse(&bare).map(|p| (p.author, p.head_repo)), Ok((String::new(), String::new())));
}

#[test]
fn a_pull_request_the_answer_cannot_describe_fails_the_whole_read() {
    struct Odd;
    impl Net for Odd {
        fn get(&mut self, _: &Path, _: Option<&str>) -> Reply {
            Reply { status: 200, etag: Some("W/\"1\"".into()), body: json!([]), bytes: 2 }
        }
        fn graphql(&mut self, _: &str, _: &Value) -> Reply {
            let body = json!({"data": {"repository": {"pullRequests": {"totalCount": 2, "pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": [{"number": 1, "baseRefName": "main", "headRefOid": "a"}, null]}}}});
            Reply { status: 200, etag: None, body, bytes: 1 }
        }
    }
    let shared = Shared::default();
    let e = shared.read("o/r", LABEL, &mut Odd, Mono(0)).unwrap_err();
    assert!(e.contains("not usable") && e.contains("#1"), "{e}");
    assert!(shared.known("o/r", LABEL).is_none());
}

#[test]
fn a_repository_that_cannot_be_read_says_what_it_is_and_never_looks_empty() {
    let (shared, mut gh) = (Shared::default(), world(5, 1));
    for (status, kind) in [(404, "probe"), (403, "probe"), (500, "list")] {
        gh.fail.clear();
        gh.fail.insert(kind.into(), status);
        let e = pass(&shared, &mut gh, 0).unwrap_err();
        assert!(e.contains(&status.to_string()) && e.contains(REPO), "{e}");
    }
    let e = shared.read("no-slash", LABEL, &mut gh, Mono(0)).unwrap_err();
    assert!(e.contains("owner/name") || e.contains("no-slash"), "{e}");
    // No answer at all (status 0) is a failure too.
    struct Down;
    impl Net for Down {
        fn get(&mut self, _: &Path, _: Option<&str>) -> Reply {
            Reply::none("timed out")
        }
        fn graphql(&mut self, _: &str, _: &Value) -> Reply {
            Reply::none("timed out")
        }
    }
    shared.begin_pass();
    assert!(shared.read(REPO, LABEL, &mut Down, Mono(0)).unwrap_err().contains("timed out"));
}

fn spread(gh: &mut Gh, repos: usize, per: usize) {
    for r in 0..repos {
        for _ in 0..per {
            gh.add(&format!("me/r{r:02}"), "main", true);
        }
    }
}

#[test]
fn the_search_goes_past_the_thousand_results_it_shows_and_finds_every_repository() {
    let mut gh = Gh::default();
    // 2500 labelled pull requests created one after another in 25 repositories (the later the
    // repository, the later its pull requests): a plain search shows the first 1000, which are in
    // the first ten repositories.
    for r in 0..25 {
        for _ in 0..100 {
            gh.add(&format!("me/r{r:02}"), "main", true);
        }
    }
    gh.add("other/x", "main", true);
    let (repos, problem) = search_repos(&mut gh, "me", LABEL).unwrap();
    assert_eq!((repos.len(), problem), (25, None));
    assert!(repos.contains("me/r00") && repos.contains("me/r24") && !repos.contains("other/x"));
    // Three windows of at most ten pages each, not one request per pull request.
    assert!((25..=36).contains(&gh.count("search")), "{} requests", gh.count("search"));
}

#[test]
fn a_window_of_a_thousand_created_in_one_second_is_a_bound_that_is_said_not_a_hang() {
    let mut gh = Gh::default();
    spread(&mut gh, 12, 100);
    for p in gh.pulls.iter_mut() {
        p.created = 7;
    }
    gh.add("me/late", "main", true);
    let (repos, problem) = search_repos(&mut gh, "me", LABEL).unwrap();
    let said = problem.expect("the cut is said");
    assert!(said.contains("1000") && said.contains("one second"), "{said}");
    assert!(repos.len() >= 10, "what was shown stays: {}", repos.len());
    assert!(gh.count("search") <= 25, "it stopped: {} requests", gh.count("search"));
}

#[test]
fn a_search_that_fails_keeps_what_the_last_one_found_and_is_not_asked_again_at_once() {
    let (shared, mut gh) = (Shared::default(), Gh::default());
    spread(&mut gh, 3, 2);
    let first = shared.discover("me", LABEL, &mut gh, Mono(100));
    assert_eq!((first.repos.len(), first.problem.clone(), first.ran), (3, None, true));
    assert_eq!(gh.count("search"), 1);
    // Within a minute: the same answer, no request, and it says it did not search.
    let again = shared.discover("me", LABEL, &mut gh, Mono(100 + DISCOVER_EVERY - 1));
    assert_eq!((again.repos.clone(), again.problem.clone(), again.ran), (first.repos.clone(), None, false));
    assert_eq!(gh.count("search"), 1);
    // Later, with GitHub failing: the repositories stay, the problem is named.
    gh.fail.insert("search".into(), 502);
    let failed = shared.discover("me", LABEL, &mut gh, Mono(100 + DISCOVER_EVERY));
    assert_eq!(failed.repos, first.repos);
    assert!(failed.problem.as_deref().unwrap_or("").contains("502"), "{:?}", failed.problem);
    // And it heals.
    gh.fail.clear();
    let healed = shared.discover("me", LABEL, &mut gh, Mono(100 + 2 * DISCOVER_EVERY));
    assert_eq!((healed.repos.len(), healed.problem), (3, None));
}

#[test]
fn search_skips_nodes_without_a_repository_and_refuses_an_unreadable_list() {
    struct Search(Value);
    impl Net for Search {
        fn get(&mut self, _: &Path, _: Option<&str>) -> Reply {
            unreachable!()
        }
        fn graphql(&mut self, _: &str, _: &Value) -> Reply {
            Reply { status: 200, etag: None, body: self.0.take(), bytes: 1 }
        }
    }
    let nodes = json!([{"repository": {"nameWithOwner": "o/a"}}, {}, {"repository": {"nameWithOwner": "o/b"}}]);
    let mut reply = Search(json!({"data": {"search": {"nodes": nodes, "issueCount": 3}}}));
    let (repos, problem) = search_repos(&mut reply, "o", LABEL).unwrap();
    assert_eq!(repos.into_iter().collect::<Vec<_>>(), ["o/a", "o/b"]);
    assert_eq!(problem, None);
    assert!(search_repos(&mut Search(json!({})), "o", LABEL).is_err());
}

struct MovingCursor {
    calls: u32,
    empty: bool,
    repeat: bool,
    stop_after: u32,
}

impl Net for MovingCursor {
    fn get(&mut self, _: &Path, _: Option<&str>) -> Reply {
        panic!("expected a GraphQL read")
    }
    fn graphql(&mut self, query: &str, _: &Value) -> Reply {
        self.calls += 1;
        if self.calls > self.stop_after {
            return Reply::none("unexpected extra request");
        }
        let n = if self.repeat { 1 } else { self.calls };
        let nodes = if self.empty { json!([]) } else {
            json!([{"id": n, "number": n, "headRefOid": "h", "baseRefName": "main", "labels": {"totalCount": 0},
                    "createdAt": stamp(n as u64), "repository": {"nameWithOwner": "o/r"}}])
        };
        let more = self.repeat || query != SEARCH_QUERY || self.calls % 10 != 0;
        let page = json!({"pageInfo": {"hasNextPage": more, "endCursor": format!("c{}", self.calls)}, "nodes": nodes, "issueCount": 200000, "totalCount": 200000});
        let body = if query == SEARCH_QUERY { json!({"data": {"search": page}}) } else { json!({"data": {"repository": {"pullRequests": page}}}) };
        Reply { status: 200, etag: None, body, bytes: 1 }
    }
}

#[test]
fn moving_cursors_cannot_keep_an_empty_or_repeated_page_alive() {
    for search in [false, true] {
        for (empty, expected) in [(true, 1), (false, 2)] {
            let mut gh = MovingCursor { calls: 0, empty, repeat: true, stop_after: 3 };
            let err = if search { search_repos(&mut gh, "o", LABEL).unwrap_err() } else { list::list_all(&mut gh, REPO, LABEL).unwrap_err() };
            assert_eq!(gh.calls, expected, "search={search}, empty={empty}: {err}");
            assert!(err.contains(if empty { "empty page" } else { "repeats page" }), "{err}");
        }
    }
}

#[test]
fn graphql_stops_at_the_request_ceiling_even_across_search_windows() {
    for search in [false, true] {
        let mut gh = MovingCursor { calls: 0, empty: false, repeat: false, stop_after: list::GRAPHQL_PAGES };
        let err = if search { search_repos(&mut gh, "o", LABEL).unwrap_err() } else { list::list_all(&mut gh, REPO, LABEL).unwrap_err() };
        assert_eq!(gh.calls, list::GRAPHQL_PAGES);
        assert!(err.contains(&format!("{} requests", list::GRAPHQL_PAGES)), "{err}");
    }
}

#[test]
fn a_search_cursor_that_repeats_is_an_error() {
    struct Loop;
    impl Net for Loop {
        fn get(&mut self, _: &Path, _: Option<&str>) -> Reply {
            Reply::none("no")
        }
        fn graphql(&mut self, _: &str, _: &Value) -> Reply {
            let body = json!({"data": {"search": {"issueCount": 500, "pageInfo": {"hasNextPage": true, "endCursor": "same"}, "nodes": [{"createdAt": stamp(1), "repository": {"nameWithOwner": "me/a"}}]}}});
            Reply { status: 200, etag: None, body, bytes: 1 }
        }
    }
    assert!(search_repos(&mut Loop, "me", LABEL).unwrap_err().contains("twice"));
}

#[test]
fn the_throttle_is_shared_by_every_clone() {
    let a = Shared::default();
    let b = a.clone();
    assert!(a.waiting(Mono(100)).is_none());
    b.observe("graphql", Decision { secs: 60, why: "limited".into(), all: false, fallback: false, note: None }, Mono(100));
    assert_eq!(a.waiting(Mono(100)).map(|w| w.why), Some("limited".to_string()));
    assert!(a.blocks("graphql", Mono(100)).is_some() && a.blocks("core", Mono(100)).is_none());
    assert!(a.waiting(Mono(160)).is_none());
}
