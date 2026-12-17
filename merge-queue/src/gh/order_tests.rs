//! The queue's order and what a pass costs with it. The order is by when the queue's label was last
//! put on each pull request (`core::ready_on`), the number breaking ties: the time comes with the
//! shared reader's facts (`Labelled::labelled_at`, from the label events of the one listing), so no
//! pull request is read on its own for it, however many are labelled and however often the queue
//! starts. What a landing leaves owed (`core::owe`) and the views (`crate::views`) are read from the
//! queue's own files.
use super::fake::{writer, GitHub, Shared, LABEL};
use crate::core::{self, Backoff, Did, Hub, Labelled, Limits, Closing, Pr, State};
use crate::method::How;
use serde_json::json;
use std::sync::{Arc, Mutex};

fn shared(g: GitHub) -> Shared {
    Arc::new(Mutex::new(g))
}

fn labelled(n: u64, at: Option<&str>) -> Labelled {
    let labelled_at = at.map(|t| vec![(LABEL.to_string(), t.to_string())]).unwrap_or_default();
    Labelled { number: n, head: format!("h{n}"), base: "main".into(), labels: vec![LABEL.into()], labelled_at, ..Labelled::default() }
}

fn numbers(prs: &[Pr]) -> Vec<u64> {
    prs.iter().map(|p| p.number).collect()
}

#[test]
fn the_list_goes_by_label_time_then_number_and_unknown_times_go_last() {
    let at = "2026-12-14T08:00:00Z";
    let list = vec![labelled(3, Some("2026-12-14T09:00:00Z")), labelled(4, None), labelled(5, Some(at)), labelled(7, Some(at))];
    // #5 and #7 were labelled first (number breaks the tie), then #3; #4's time is unknown.
    assert_eq!(numbers(&core::ready_on(&list, "main", LABEL)), [5, 7, 3, 4]);
    // The label is matched whatever its case; another label's time is not the queue's.
    let other = Labelled { labelled_at: vec![("bug".into(), "2026-12-14T07:00:00Z".into())], ..labelled(2, None) };
    assert_eq!(numbers(&core::ready_on(&[other, labelled(9, Some(at))], "main", "Ready-To-Merge")), [9, 2]);
}

#[test]
fn ordering_sixty_thousand_labelled_pull_requests_is_no_search_of_the_list_per_entry() {
    let list: Vec<Labelled> = (1..=60_000u64).map(|n| labelled(n, Some(&format!("2026-12-14T{:02}:{:02}:{:02}Z", (60_000 - n) / 3600 % 24, (60_000 - n) / 60 % 60, (60_000 - n) % 60)))).collect();
    let t = std::time::Instant::now();
    let order = core::ready_on(&list, "main", LABEL);
    assert!(t.elapsed().as_secs() < 2, "{:?}", t.elapsed());
    assert_eq!(order.len(), 60_000);
}

/// `n` labelled pull requests, #n labelled first, #1 last.
fn many(n: u64) -> GitHub {
    let mut g = GitHub::new();
    for i in 1..=n {
        g.pr(i, &[]);
        g.pulls.get_mut(&i).unwrap()["events"][0]["created_at"] = json!(format!("2026-12-14T08:{:02}:{:02}Z", (n - i) / 60, (n - i) % 60));
    }
    g
}

/// The requests made since `from`, by kind: `METHOD path` with the numbers of pull requests made `N`.
fn kinds(g: &Shared, from: usize) -> Vec<(String, usize)> {
    let mut out: Vec<(String, usize)> = Vec::new();
    for r in g.lock().unwrap().requests[from..].iter() {
        let k: String = r.split('/').map(|s| if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) { "N" } else { s }).collect::<Vec<_>>().join("/");
        match out.iter_mut().find(|(x, _)| *x == k) {
            Some((_, c)) => *c += 1,
            None => out.push((k, 1)),
        }
    }
    out
}

fn count(g: &Shared) -> usize {
    g.lock().unwrap().requests.len()
}

/// The order the queue takes the ready pull requests in when none has entered before the others
/// (a first start): by when the label went on (`Layout::labelled`, from the listing).
fn order(w: &mut super::Writer) -> Vec<Pr> {
    let ready = w.0.ready().unwrap();
    let layout = w.layout(&ready).unwrap();
    core::order::sorted(&std::collections::BTreeMap::new(), &LIM, &layout, ready)
}

#[test]
fn a_restart_reads_no_pull_request_on_its_own_for_its_order() {
    let g = shared(many(1000));
    // The first start: the listing (with the label events) is the whole cost, whatever the number.
    let mut first = writer(&g, How::default());
    let taken = order(&mut first);
    assert_eq!((taken[0].number, taken[999].number), (1000, 1), "#1000 was labelled first");
    let started = kinds(&g, 0);
    assert!(started.iter().all(|(k, _)| !k.contains("/N")), "a request about one pull request: {started:?}");
    // A restart (a new process, nothing kept) reads the same and nothing more per pull request.
    let before = count(&g);
    let mut again = writer(&g, How::default());
    assert_eq!(order(&mut again), taken);
    assert_eq!(count(&g) - before, started.iter().map(|(_, c)| c).sum::<usize>(), "{:?}", kinds(&g, before));
    // A pull request labelled again goes to the end of the order.
    g.lock().unwrap().pulls.get_mut(&1000).unwrap()["events"][0]["created_at"] = json!("2026-12-15T00:00:00Z");
    again.0.shared().begin_pass();
    let now = order(&mut again);
    assert_eq!((now[0].number, now[999].number), (999, 1000));
}

const LIM: Limits = Limits { batch_max: 4, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: crate::core::Plan::TODAY };

/// What one pass of a queue costs at 1000 labelled pull requests on the scripted GitHub, printed by
/// kind (`cargo test a_pass_at_1000 -- --nocapture`): the listing that carries the order, the owed
/// landings, the views. The order and the views cost nothing of their own; settling what is owed
/// costs one read of the base and one comparison per entry that is due, never one per labelled pull
/// request; an unchanged listing costs its two conditional requests. (The reviews of every queued
/// pull request are asked in GraphQL pages of 50 each pass, `gate::admit`: 20 at 1000.)
#[test]
fn a_pass_at_1000_labelled_costs_no_request_per_pull_request_for_its_order_owed_landings_or_views() {
    let g = shared(many(1000));
    let mut w = writer(&g, How::default());
    // The pass's labelled read, first and unchanged.
    let queued = w.ready().unwrap();
    let first = kinds(&g, 0);
    let first_total: usize = first.iter().map(|(_, c)| c).sum();
    w.0.shared().begin_pass();
    let before = count(&g);
    assert_eq!(w.ready().unwrap(), queued);
    let unchanged = kinds(&g, before);
    assert_eq!(unchanged.iter().map(|(_, c)| c).sum::<usize>(), 2, "{unchanged:?}");
    // Three landings owed, all due: the base is read once and each is compared with it.
    let main = g.lock().unwrap().refs["main"].clone();
    let owed: Vec<Closing> = (1..=3).map(|n| Closing { number: n, head: format!("h{n}"), commit: format!("gone{n}"), landing: true, tries: 0, why: String::new(), next: 0, since: 0 }).collect();
    let mut state = State { closing: owed, ..State::default() };
    w.0.shared().begin_pass();
    let before = count(&g);
    let queued = w.ready().unwrap();
    let did = core::step(&mut state, &mut w, &LIM, 100, &queued);
    let pass = kinds(&g, before);
    let pass_total: usize = pass.iter().map(|(_, c)| c).sum();
    let compares = pass.iter().filter(|(k, _)| k.contains("/compare/")).map(|(_, c)| c).sum::<usize>();
    assert!(state.closing.is_empty(), "none of the three landed: {:?} {did:?}", state.closing);
    assert_eq!(compares, 3, "{pass:?}");
    assert_eq!(g.lock().unwrap().refs["main"], main);
    // The views read the queue's files only: nothing is asked of GitHub.
    let dir = std::env::temp_dir().join(format!("merge-queue-views-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    crate::keep::Keep::state(&crate::keep::Disk, dir.join("o_r@main.json").to_str().unwrap(), &state).unwrap();
    let before = count(&g);
    let (files, _) = crate::views::read_dir(dir.to_str().unwrap());
    let boards: Vec<_> = files.iter().map(|f| crate::views::board(f, 4, 100)).collect();
    let _ = crate::views::render_status(&boards, 100);
    let _ = crate::views::render_show(7, &crate::views::stories(&files, 7, 4, 100));
    assert_eq!(count(&g), before);
    let _ = std::fs::remove_dir_all(&dir);
    for (k, c) in pass.iter().filter(|(k, _)| k.contains("/N")) {
        assert!(*c <= 50, "{k} asked {c} times in one pass: {pass:?}");
    }
    println!("1000 labelled: first listing {first_total} requests {first:?}; unchanged listing {unchanged:?}; a whole pass with 3 owed landings {pass_total} requests {pass:?} ({did:?}); views 0");
    // The pass goes on to the batch of the four labelled first.
    assert_eq!(did, Ok(Did::Started(vec![1000, 999, 998, 997])));
}
