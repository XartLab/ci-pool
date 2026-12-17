//! Whole passes (`core::step`) over a scripted GitHub (`fake`): what a squash landing leaves to
//! finish is kept in the queue's own state, never read back from the base's history.
use super::fake::{cut_everywhere, files, writer, GitHub, Shared, LABEL};
use super::Writer;
use crate::core::{self, Backoff, Did, Hub, Limits, Pr, Rebase, State, Verdict};
use crate::method::How;
use queue_settings::MergeMethod;
use serde_json::json;
use std::cell::RefCell;
use std::sync::{Arc, Mutex};

/// A pass as `lib::tick` makes it: the core over a `Writer`, CI green on every commit, the state
/// written to `disk` when the core asks (`Hub::keep`).
struct Pass<'a> {
    w: &'a mut Writer,
    disk: &'a RefCell<State>,
}

impl Hub for Pass<'_> {
    fn ready(&mut self) -> Result<Vec<Pr>, String> {
        self.w.ready()
    }
    fn base_branch(&self) -> String {
        self.w.base_branch()
    }
    fn queue_label(&self) -> String {
        self.w.queue_label()
    }
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<crate::core::Labelled>, String> {
        self.w.fresh(numbers)
    }
    fn landed(&mut self, members: &[Pr], tip: &str) {
        self.w.landed(members, tip)
    }
    fn checks(&mut self, _: &str) -> Result<Verdict, String> {
        Ok(Verdict::Green)
    }
    fn runs(&mut self, _: &str) -> Result<Verdict, String> {
        Ok(Verdict::Green)
    }
    fn going(&mut self, _: &str) -> Result<bool, String> {
        Ok(false)
    }
    fn base_sha(&mut self) -> Result<String, String> {
        self.w.base_sha()
    }
    fn tree(&mut self, sha: &str) -> Result<String, String> {
        self.w.tree(sha)
    }
    fn build(&mut self, base: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String> {
        self.w.build(base, prs)
    }
    fn start_test(&mut self, sha: &str, slot: usize) -> Result<(), String> {
        self.w.start_test(sha, slot)
    }
    fn fast_forward(&mut self, sha: &str, token: core::MoveToken) -> Result<bool, String> {
        self.w.fast_forward(sha, token)
    }
    fn conflicts_with_base(&mut self, base: &str, pr: &Pr) -> Result<bool, String> {
        self.w.conflicts_with_base(base, pr)
    }
    fn eject(&mut self, pr: u64, why: &str) -> Result<(), String> {
        self.w.eject(pr, why)
    }
    fn retry(&mut self, _: &str) -> Result<bool, String> {
        Ok(false)
    }
    fn call_off(&mut self, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn rebased(&mut self) -> Vec<(u64, Rebase)> {
        self.w.rebased()
    }
    fn left_out(&mut self) -> Vec<(u64, String)> {
        self.w.left_out()
    }
    fn test_tip(&mut self, slot: usize) -> Result<Option<String>, String> {
        self.w.test_tip(slot)
    }
    fn show(&mut self, pr: u64, state: &str, text: &str) {
        self.w.show(pr, state, text)
    }
    fn owes(&mut self, members: &[Pr], tip: &str) -> Result<Vec<(u64, String)>, String> {
        self.w.owes(members, tip)
    }
    fn contains(&mut self, tip: &str, commit: &str) -> Result<bool, String> {
        self.w.contains(tip, commit)
    }
    fn finish(&mut self, pr: &Pr, commit: &str) -> Result<(), String> {
        self.w.finish(pr, commit)
    }
    fn checkpoint(&mut self, state: &State) -> Result<(), String> {
        *self.disk.borrow_mut() = state.clone();
        Ok(())
    }
}

const LIM: Limits = Limits { batch_max: 4, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: Backoff::TODAY, reset_on_external_merge: false, told: 25, rules: Vec::new(), max_interruptions: 2, plan: crate::core::Plan::TODAY };

fn shared(g: GitHub) -> Shared {
    Arc::new(Mutex::new(g))
}

fn squash() -> How {
    How::of(&queue_settings::Settings { merge_method: MergeMethod::Squash, ..Default::default() })
}

/// One pass at `t` by `w` from the state on `disk`; what it ends with is written back, unless the
/// process died on the way (a read fails then).
fn pass_by(w: &mut Writer, disk: &RefCell<State>, t: u64) -> Result<Did, String> {
    let mut state = disk.borrow().clone();
    let mut hub = Pass { w, disk };
    // The pass's one read of the ready pull requests, as `lib::tick` makes it.
    let did = hub.ready().and_then(|queued| core::step(&mut state, &mut hub, &LIM, t, &queued));
    if w.base_sha().is_ok() {
        *disk.borrow_mut() = state;
    }
    did
}

/// One pass by a process that starts afresh.
fn pass(s: &Shared, how: How, disk: &RefCell<State>, t: u64) -> Result<Did, String> {
    pass_by(&mut writer(s, how), disk, t)
}

/// How many commits of `main`'s history say they land pull request `n`.
fn landings(s: &Shared, n: u64) -> usize {
    let g = s.lock().unwrap();
    let (mut todo, mut seen) = (vec![g.refs["main"].clone()], Vec::new());
    while let Some(c) = todo.pop() {
        if seen.contains(&c) {
            continue;
        }
        todo.extend(g.commits[&c].parents.iter().cloned());
        seen.push(c);
    }
    seen.iter().filter(|c| g.commits[*c].message.starts_with(&format!("Change {n} (#{n})"))).count()
}

#[test]
fn a_trailer_an_author_wrote_into_a_landed_commit_closes_nothing() {
    let mut g = GitHub::new();
    g.pr(1, &[("a", "1")]);
    g.pr(2, &[("b", "2")])["labels"] = json!([]);
    // Under the merge method the author's own commits reach the base as they are.
    g.commits.get_mut("h1").unwrap().message = "change 1\n\nQueue-Landed: #2 h2".into();
    let s = shared(g);
    let disk = RefCell::new(State::default());
    assert_eq!(pass(&s, How::default(), &disk, 1), Ok(Did::Started(vec![1])));
    assert_eq!(pass(&s, How::default(), &disk, 2), Ok(Did::Merged(vec![1])));
    {
        let mut g = s.lock().unwrap();
        // GitHub marks #1 merged; #2 is labelled; the method is now squash.
        g.pulls.get_mut(&1).unwrap()["state"] = json!("closed");
        g.pulls.get_mut(&2).unwrap()["labels"] = json!([{"name": LABEL}]);
    }
    assert_eq!(pass(&s, squash(), &disk, 3), Ok(Did::Started(vec![2])));
    assert_eq!(s.lock().unwrap().pulls[&2]["state"], "open");
    assert_eq!(pass(&s, squash(), &disk, 4), Ok(Did::Merged(vec![2])));
    let once = landings(&s, 2);
    assert_eq!((s.lock().unwrap().pulls[&2]["state"].as_str(), once), (Some("closed"), 1));
}

#[test]
fn a_close_that_keeps_failing_stays_owed_and_its_pull_request_never_lands_again() {
    let mut g = GitHub::new();
    g.pr(1, &[("a", "1")]);
    g.refuse.insert("PATCH /repos/o/r/pulls/1".into());
    let s = shared(g);
    let disk = RefCell::new(State::default());
    assert_eq!(pass(&s, squash(), &disk, 1), Ok(Did::Started(vec![1])));
    assert_eq!(pass(&s, squash(), &disk, 2), Ok(Did::Merged(vec![1])));
    for i in 0..200 {
        s.lock().unwrap().push_main(&[(&format!("m{i}"), "x")]);
    }
    for t in 3..60 {
        let did = pass(&s, squash(), &disk, t * 600);
        assert!(matches!(did, Ok(Did::Idle)), "pass {t}: {did:?}");
    }
    let once = landings(&s, 1);
    assert_eq!((s.lock().unwrap().pulls[&1]["state"].as_str(), once), (Some("open"), 1));
    let owed = disk.borrow().closing.clone();
    assert_eq!(owed.iter().map(|o| (o.number, o.landing)).collect::<Vec<_>>(), [(1, false)]);
    assert!(owed[0].tries > 3 && owed[0].why.contains("pull requests: write"), "{owed:?}");
    // Tried again with a growing wait, up to half an hour: not on each of the 58 passes 10 min apart.
    let closes = s.lock().unwrap().writes.iter().filter(|w| *w == "PATCH /repos/o/r/pulls/1").count();
    assert!(closes == owed[0].tries as usize && closes < 58 / 2, "{closes} tries");
    assert_eq!(core::owe::late(&disk.borrow(), 60 * 600).len(), 1, "doctor names it");
    // Once GitHub lets it, the next pass that is due closes it, and nothing is owed.
    s.lock().unwrap().refuse.clear();
    assert_eq!(pass(&s, squash(), &disk, 100_000), Ok(Did::Idle));
    let once = landings(&s, 1);
    assert_eq!((s.lock().unwrap().pulls[&1]["state"].as_str(), once), (Some("closed"), 1));
    assert!(disk.borrow().closing.is_empty());
}

/// Two labelled pull requests; #1 closes o/r#5.
fn two_prs() -> GitHub {
    let mut g = GitHub::new();
    g.pr(1, &[("a", "1")])["closing"] = json!([["o/r", 5]]);
    g.pr(2, &[("b", "2")]);
    g.issues.insert(("o/r".into(), 5), "open".into());
    g
}

#[test]
fn a_landing_cut_between_any_two_writes_lands_each_pull_request_once_and_closes_it() {
    let disk = RefCell::new(State::default());
    // Testing the batch and landing it: two passes of one process, from an empty state.
    let step = |w: &mut Writer| {
        *disk.borrow_mut() = State::default();
        for t in [1, 2] {
            let _ = pass_by(w, &disk, t);
        }
    };
    // The passes after a restart, until nothing is left.
    let next = |w: &mut Writer| {
        for t in 3..12 {
            let _ = pass_by(w, &disk, t * 10_000);
        }
    };
    let n = cut_everywhere(two_prs, squash(), step, next, |g, k| {
        let s = disk.borrow();
        let state = |n: u64| g.pulls[&n]["state"].as_str().unwrap_or("").to_string();
        assert_eq!((state(1), state(2), g.issues[&("o/r".into(), 5)].as_str()), ("closed".into(), "closed".into(), "closed"), "cut before write {k}: {:?}", g.writes);
        assert!(s.closing.is_empty() && s.cur.is_none(), "cut before write {k}: {s:?}");
        let tip = &g.commits[&g.refs["main"]];
        assert_eq!(tip.files, files(&[("README", "0"), ("a", "1"), ("b", "2")]), "cut before write {k}");
        let msgs: Vec<&str> = [&tip.message, &g.commits[&tip.parents[0]].message].iter().map(|m| m.lines().next().unwrap_or("")).collect();
        assert_eq!((msgs, g.commits[&tip.parents[0]].parents[0].as_str()), (vec!["Change 2 (#2)", "Change 1 (#1)"], "base0"), "landed once each: cut before write {k}");
    });
    assert!(n > 10, "{n} writes");
}

/// Each commit of `main` down to `base0`, newest first: (sha, first line of its message).
fn history(g: &GitHub) -> Vec<(String, String)> {
    let (mut out, mut c) = (Vec::new(), g.refs["main"].clone());
    while c != "base0" {
        out.push((c.clone(), g.commits[&c].message.lines().next().unwrap_or("").to_string()));
        c = g.commits[&c].parents[0].clone();
    }
    out
}

/// What the queue said to pull request `n` in a comment.
fn said_to(g: &GitHub, n: u64) -> Vec<String> {
    g.comments.iter().filter(|(m, _)| *m == n).map(|(_, b)| b.clone()).collect()
}

#[test]
fn a_pull_request_reopened_at_the_head_that_landed_is_told_once_and_does_not_land_again() {
    let s = shared(two_prs());
    s.lock().unwrap().pr(3, &[("c", "3")])["labels"] = json!([]);
    let disk = RefCell::new(State::default());
    assert_eq!(pass(&s, squash(), &disk, 1), Ok(Did::Started(vec![1, 2])));
    assert_eq!(pass(&s, squash(), &disk, 2), Ok(Did::Merged(vec![1, 2])));
    s.lock().unwrap().pulls.get_mut(&3).unwrap()["labels"] = json!([{"name": LABEL}]);
    assert_eq!(pass(&s, squash(), &disk, 3), Ok(Did::Started(vec![3])));
    assert_eq!(pass(&s, squash(), &disk, 4), Ok(Did::Merged(vec![3])));
    // A person reopens #2: the same head, the label still on.
    s.lock().unwrap().pulls.get_mut(&2).unwrap()["state"] = json!("open");
    for t in 5..9 {
        let _ = pass(&s, squash(), &disk, t * 10_000);
    }
    let g = s.lock().unwrap();
    let h = history(&g);
    // Not Change 2, Change 3, Change 2, Change 1.
    assert_eq!(h.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(), ["Change 3 (#3)", "Change 2 (#2)", "Change 1 (#1)"]);
    let said = said_to(&g, 2);
    assert!(said.len() == 1 && said[0].contains(&format!("this commit already landed as {}; push a new commit to queue it again", &h[1].0[..h[1].0.len().min(12)])), "{said:?}");
    assert_eq!((g.pulls[&2]["labels"].clone(), g.pulls[&2]["state"].as_str()), (json!([]), Some("open")));
}

#[test]
fn a_squash_whose_content_the_base_holds_already_is_taken_out_not_landed_as_an_empty_commit() {
    let mut g = GitHub::new();
    g.pr(1, &[("a", "1")]);
    // Someone pushed what #1 changes to main by hand.
    let by_hand = g.push_main(&[("a", "1")]);
    let s = shared(g);
    let disk = RefCell::new(State::default());
    for t in 1..4 {
        let _ = pass(&s, squash(), &disk, t);
    }
    let g = s.lock().unwrap();
    assert_eq!(g.refs["main"], by_hand, "nothing landed");
    let said = said_to(&g, 1);
    assert!(said.len() == 1 && said[0].contains("everything it changes is on main already"), "{said:?}");
    assert_eq!(g.pulls[&1]["labels"], json!([]));
}

#[test]
fn an_empty_commit_made_on_purpose_still_lands_as_one_and_is_closed() {
    let mut g = GitHub::new();
    g.pr(1, &[]);
    let s = shared(g);
    let disk = RefCell::new(State::default());
    assert_eq!(pass(&s, squash(), &disk, 1), Ok(Did::Started(vec![1])));
    assert_eq!(pass(&s, squash(), &disk, 2), Ok(Did::Merged(vec![1])));
    let g = s.lock().unwrap();
    let tip = &g.commits[&g.refs["main"]];
    assert_eq!((tip.files.clone(), tip.parents.clone()), (files(&[("README", "0")]), vec!["base0".to_string()]));
    assert_eq!((history(&g)[0].1.as_str(), g.pulls[&1]["state"].as_str()), ("Change 1 (#1)", Some("closed")));
}

#[test]
fn an_entry_kept_without_a_head_is_closed_once_the_base_holds_its_commit_and_never_lands_again() {
    let mut g = GitHub::new();
    g.pr(1, &[("a", "1")]);
    g.refuse.insert("PATCH /repos/o/r/pulls/1".into());
    let s = shared(g);
    let disk = RefCell::new(State::default());
    assert_eq!(pass(&s, squash(), &disk, 1), Ok(Did::Started(vec![1])));
    assert_eq!(pass(&s, squash(), &disk, 2), Ok(Did::Merged(vec![1])));
    // As a state written with an empty head keeps it; GitHub lets the close now.
    disk.borrow_mut().closing[0].head.clear();
    s.lock().unwrap().refuse.clear();
    for t in 3..8 {
        let _ = pass(&s, squash(), &disk, t * 10_000);
    }
    let once = landings(&s, 1);
    assert_eq!((s.lock().unwrap().pulls[&1]["state"].as_str(), once), (Some("closed"), 1));
    assert!(disk.borrow().closing.is_empty());
}

#[test]
fn only_a_squash_leaves_pull_requests_for_the_queue_to_close() {
    for (how, owes) in [(How::default(), false), (How { method: MergeMethod::MergeBatch, ..How::default() }, false), (squash(), true)] {
        let s = shared(two_prs());
        let mut w = writer(&s, how.clone());
        let members = [Pr { number: 1, head_sha: "h1".into() }, Pr { number: 2, head_sha: "h2".into() }];
        let (tip, merged) = w.build("base0", &members).unwrap();
        assert_eq!(merged, [1, 2]);
        let got = w.owes(&members, &tip).unwrap();
        if owes {
            let g = s.lock().unwrap();
            let c1 = g.commits[&tip].parents[0].clone();
            assert_eq!(got, [(1, c1), (2, tip.clone())]);
        } else {
            assert!(got.is_empty(), "{:?}: {got:?}", how.method);
        }
    }
}
