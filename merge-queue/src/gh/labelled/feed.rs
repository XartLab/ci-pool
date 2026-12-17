//! What the repository's issue event feed says about the listing. Pure: no network.
//!
//! The feed is the second of the two questions the read asks every pass (`GET /repos/{repo}/issues/
//! events?per_page=FEED_PAGE`, answered 304 when nothing happened). On a busy repository something
//! always happened (measured on a large public repository: about 6 events a minute, most of them
//! `subscribed` and `mentioned`), so a moved feed does not mean the listing changed. The page is
//! read: the events that were not on the last page are judged one by one, and only those that can
//! change the listing make the pass read it (`relevant`). New is "not among the ids of the last page",
//! never "a higher id": the page is ordered by creation time and ids are not in that order (one
//! inversion seen in 100 real events), so an event that arrives late with a lower id than one already
//! seen is still news. Which question sees what:
//!
//! - the feed: a label put on or taken off, a close, a merge, a reopening, a force push, a retarget,
//!   a draft toggle, a rename (it is the one that sees a member leave, wherever it was in the order);
//! - question 1 (the most recently updated labelled item): a push, an edit, a comment, a review, any
//!   change that touches a member (it becomes the top). A plain push is in no feed.
//!
//! The page holds `FEED_PAGE` events, not the 100 GitHub allows: an event of this feed is about
//! 8 to 10 KB of JSON, and on a busy repository the page is answered in full at every pass (a 304
//! only when nothing happened). Measured on a large public repository with `gh api -i`: 1 event
//! 13.5 KB, 10 events 96 KB (`FEED_PAGE`), 20 events 204 KB, 30 events 244 KB, 100 events
//! 826 KB; the ETag is stable from one call to the next and `If-None-Match` gets 304 at every
//! size. At 100 a repository with 6 events a minute and a pass every 20 s would cost 150 MB an
//! hour; at 10, 17 MB. When more than a page happened since the last page seen (none of its ids is on
//! this page) the listing is read as what changed, which costs one GraphQL point.
use crate::core::same_label;
use serde_json::Value;

/// How many events one answer of the feed holds: with a pass every 20 s, up to 27 events a minute
/// are seen whole.
pub const FEED_PAGE: usize = 10;

/// How many ids of the pages seen are kept (a few pages: GitHub may send more than was asked for).
pub const SEEN_KEPT: usize = FEED_PAGE * 4;

/// What a page of the feed amounts to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Judged {
    /// The ids on the page, as they came (newest first): what the next page is held against.
    pub ids: Vec<u64>,
    /// Something new on it can change the listing, or the page does not tell (no page seen before to
    /// compare with, or more happened than it shows).
    pub relevant: bool,
}

/// Whether one event can change the listing of pull requests with `label`: `listed` says whether a
/// number is in it now.
fn matters(e: &Value, label: &str, listed: &dyn Fn(u64) -> bool) -> bool {
    let issue = &e["issue"];
    let (number, is_pr) = (issue["number"].as_u64().unwrap_or(0), !issue["pull_request"].is_null());
    match e["event"].as_str().unwrap_or("") {
        // The label on or off a pull request, and a pull request that is open again: it may enter.
        "labeled" | "unlabeled" => is_pr && e["label"]["name"].as_str().is_some_and(|n| same_label(n, label)),
        "reopened" => is_pr,
        // What happens to one that is in it.
        "closed" | "merged" | "head_ref_force_pushed" | "base_ref_changed" | "base_ref_force_pushed" | "convert_to_draft" | "ready_for_review" | "renamed" => is_pr && listed(number),
        _ => false,
    }
}

/// Judge a page of the feed (newest first) against the ids of the page seen last (`seen`): an event
/// whose id is not among them is new, whatever the id; the page "reaches back" when it is shorter
/// than a page (the whole feed is on it) or has one of the ids seen.
pub fn judge(page: &Value, seen: &[u64], label: &str, listed: &dyn Fn(u64) -> bool) -> Judged {
    let Some(events) = page.as_array() else { return Judged { ids: seen.to_vec(), relevant: true } };
    let ids: Vec<u64> = events.iter().filter_map(|e| e["id"].as_u64()).take(SEEN_KEPT).collect();
    if seen.is_empty() {
        return Judged { ids, relevant: true };
    }
    let (mut reached, mut relevant) = (events.len() < FEED_PAGE, false);
    for e in events {
        match e["id"].as_u64() {
            Some(id) if seen.contains(&id) => reached = true,
            Some(_) => relevant |= matters(e, label, listed),
            None => relevant = true,
        }
    }
    Judged { ids, relevant: relevant || !reached }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(id: u64, kind: &str, number: u64, pr: bool, label: &str) -> Value {
        let mut issue = json!({"number": number});
        if pr {
            issue["pull_request"] = json!({});
        }
        json!({"id": id, "event": kind, "issue": issue, "label": {"name": label}})
    }

    #[test]
    fn only_what_can_change_the_listing_is_relevant() {
        let listed = |n: u64| n == 7;
        // (event, relevant)
        let table = [
            (ev(11, "subscribed", 7, true, ""), false),
            (ev(11, "mentioned", 7, true, ""), false),
            (ev(11, "labeled", 3, true, "ready-to-merge"), true),
            (ev(11, "labeled", 3, true, "READY-TO-MERGE"), true),
            (ev(11, "unlabeled", 7, true, "ready-to-merge"), true),
            (ev(11, "labeled", 3, true, "bug"), false),
            (ev(11, "labeled", 3, false, "ready-to-merge"), false),
            (ev(11, "closed", 7, true, ""), true),
            (ev(11, "closed", 3, true, ""), false),
            (ev(11, "merged", 7, true, ""), true),
            (ev(11, "reopened", 3, true, ""), true),
            (ev(11, "reopened", 3, false, ""), false),
            (ev(11, "head_ref_force_pushed", 7, true, ""), true),
            (ev(11, "head_ref_force_pushed", 3, true, ""), false),
            (ev(11, "base_ref_changed", 7, true, ""), true),
            (ev(11, "base_ref_force_pushed", 7, true, ""), true),
            (ev(11, "convert_to_draft", 7, true, ""), true),
            (ev(11, "ready_for_review", 7, true, ""), true),
            (ev(11, "renamed", 7, true, ""), true),
            (ev(11, "renamed", 3, true, ""), false),
            (ev(11, "closed", 7, false, ""), false),
        ];
        for (e, want) in table {
            let j = judge(&json!([e.clone()]), &[10], "ready-to-merge", &listed);
            assert_eq!((j.relevant, j.ids), (want, vec![11]), "{e}");
        }
    }

    #[test]
    fn the_label_is_compared_the_way_the_rest_of_the_queue_does_by_unicode_not_only_ascii() {
        let listed = |_: u64| false;
        for (on_the_event, label, want) in [("\u{c4}rger", "\u{e4}rger", true), ("\u{e4}rger", "\u{c4}RGER", true), ("\u{410}", "\u{430}", true), ("a", "b", false)] {
            let j = judge(&json!([ev(11, "labeled", 3, true, on_the_event)]), &[10], label, &listed);
            assert_eq!(j.relevant, want, "{on_the_event} against {label}");
        }
    }

    #[test]
    fn events_on_the_last_page_are_old_and_a_page_that_has_none_of_its_ids_says_nothing_is_known() {
        let listed = |_: u64| true;
        // An old event, however relevant, is not news; the page reaches the ids seen.
        let page: Vec<Value> = (0..FEED_PAGE as u64).map(|i| ev(100 - i, "closed", 7, true, "")).collect();
        let seen: Vec<u64> = (0..FEED_PAGE as u64).map(|i| 100 - i).collect();
        assert!(!judge(&json!(page), &seen, "x", &listed).relevant);
        // A full page of irrelevant events none of which was on the last page: more may have happened
        // than the page shows.
        let page: Vec<Value> = (0..FEED_PAGE as u64).map(|i| ev(100 - i, "subscribed", 7, true, "")).collect();
        assert!(judge(&json!(page), &[50], "x", &listed).relevant);
        // The same, with a short page (the whole feed is on it): not.
        assert!(!judge(&json!(page[..3]), &[50], "x", &listed).relevant);
        // Nothing known of an earlier page: read.
        assert!(judge(&json!(page[..3]), &[], "x", &listed).relevant);
        // Nothing on the page (an empty feed) is nothing new.
        assert_eq!(judge(&json!([]), &[5], "x", &listed), Judged { ids: Vec::new(), relevant: false });
        // Not a list: read, and what was seen stays seen.
        assert_eq!(judge(&json!({"message": "x"}), &[5], "x", &listed), Judged { ids: vec![5], relevant: true });
    }

    #[test]
    fn an_event_with_a_lower_id_than_one_seen_is_new_when_it_is_not_on_the_last_page() {
        let listed = |n: u64| n == 7;
        // The last page had 40 and 30; this one has a closing of member 7 with the id 35, which is
        // the newest by time and lower than the 40 that was seen: it is not skipped.
        let page = json!([ev(35, "closed", 7, true, ""), ev(40, "subscribed", 3, true, ""), ev(30, "subscribed", 3, true, "")]);
        let j = judge(&page, &[40, 30], "x", &listed);
        assert!(j.relevant, "an id below the highest seen is not an old event");
        assert_eq!(j.ids, vec![35, 40, 30]);
        // And once it is on a page seen it is old.
        assert!(!judge(&page, &j.ids, "x", &listed).relevant);
        // The ids kept are bounded.
        let long: Vec<Value> = (0..3 * SEEN_KEPT as u64).map(|i| ev(1000 - i, "subscribed", 3, true, "")).collect();
        assert_eq!(judge(&json!(long), &[1], "x", &listed).ids.len(), SEEN_KEPT);
    }
}
