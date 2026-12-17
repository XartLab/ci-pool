//! The queue's write sequences against a scripted GitHub (`fake`): cut between every two writes,
//! the next pass finishes them; and what a ref name or a long list does to the calls.
use super::fake::{self, cut_everywhere, files, writer, GitHub, Shared};
use super::Writer;
use crate::core::{Hub, Pr};
use crate::method::How;
use queue_settings::MergeMethod;
use serde_json::json;
use std::sync::{Arc, Mutex};

fn shared(g: GitHub) -> Shared {
    Arc::new(Mutex::new(g))
}

#[test]
fn every_labelled_pull_request_is_read_however_many_are_open() {
    let mut g = GitHub::new();
    for n in 1..=700 {
        g.pr(n, &[(&format!("f{n}"), "x")]);
    }
    for n in 1..=150 {
        g.pulls.get_mut(&n).unwrap()["labels"] = json!([]);
    }
    g.pulls.get_mut(&690).unwrap()["draft"] = json!(true);
    g.pulls.get_mut(&695).unwrap()["base"]["ref"] = json!("dev");
    let g = shared(g);
    let got = writer(&g, How::default()).0.ready().unwrap();
    assert_eq!(got.len(), 548, "151..=700 but the draft #690 and #695 on dev");
    assert!(got.iter().any(|p| p.number == 700 && p.head_sha == "h700"));
    assert!(!got.iter().any(|p| [690, 695, 150].contains(&p.number)));
}

#[test]
fn a_branch_name_with_a_hash_or_space_reaches_github_whole() {
    let mut g = GitHub::new();
    g.refs.insert("rel#1 x".into(), "base0".into());
    g.pr(7, &[("a", "1")]);
    let g = shared(g);
    let mut w = writer(&g, How::default());
    w.0.names.base = "rel#1 x".into();
    w.0.names.build_branch = "merge-queue/build/rel#1 x".into();
    w.0.names.test_branch = "merge-queue/test/rel#1 x".into();
    assert_eq!(w.base_sha().unwrap(), "base0");
    w.start_test("h7", 0).unwrap();
    assert_eq!(w.test_tip(0).unwrap().as_deref(), Some("h7"));
    let (tip, merged) = w.build("base0", &[pr(7)]).unwrap();
    assert_eq!(merged, [7]);
    assert!(w.fast_forward(&tip, crate::core::MoveToken::for_test()).unwrap());
    assert_eq!(g.lock().unwrap().refs["rel#1 x"], tip);
    w.tidy().unwrap();
    let s = g.lock().unwrap();
    assert!(!s.refs.contains_key("merge-queue/build/rel#1 x") && !s.refs.contains_key("merge-queue/test/rel#1 x"), "{:?}", s.refs.keys());
}

#[test]
fn a_sweep_reads_every_page_and_deletes_names_with_a_hash() {
    let fresh = || {
        let mut g = GitHub::new();
        for n in 0..150 {
            g.refs.insert(format!("merge-queue/build/old-{n:03}"), "base0".into());
        }
        g.refs.insert("merge-queue/test/fix#2".into(), "base0".into());
        g.refs.insert("merge-queue/build/main".into(), "base0".into());
        g
    };
    let sweep = |w: &mut Writer| {
        let _ = w.sweep("merge-queue/", &["main".to_string()]);
    };
    let n = cut_everywhere(fresh, How::default(), sweep, sweep, |g, k| {
        let left: Vec<&String> = g.refs.keys().filter(|b| b.starts_with("merge-queue/")).collect();
        assert_eq!(left, ["merge-queue/build/main"], "cut before write {k}");
    });
    assert_eq!(n, 151);
}

fn squash() -> How {
    How::of(&queue_settings::Settings { merge_method: MergeMethod::Squash, ..Default::default() })
}

fn pr(n: u64) -> Pr {
    Pr { number: n, head_sha: format!("h{n}") }
}

fn two_prs() -> GitHub {
    let mut g = GitHub::new();
    g.pr(1, &[("a", "1")]);
    g.pr(2, &[("b", "2")]);
    g
}

/// The first lines of the messages from `tip` back to `base0`, through first parents.
fn chain(g: &GitHub, tip: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = tip.to_string();
    while at != "base0" {
        let c = &g.commits[&at];
        out.push(c.message.lines().next().unwrap_or("").to_string());
        at = c.parents[0].clone();
    }
    out
}

fn build_both(w: &mut Writer) {
    let _ = w.build("base0", &[pr(1), pr(2)]);
}

#[test]
fn a_squash_cut_between_any_two_writes_is_built_whole_by_the_next_pass() {
    let n = cut_everywhere(two_prs, squash(), build_both, build_both, |g, k| {
        let tip = &g.refs["merge-queue/build/main"];
        assert_eq!(chain(g, tip), ["Change 2 (#2)", "Change 1 (#1)"], "cut before write {k}");
        assert_eq!(g.commits[tip].files, files(&[("README", "0"), ("a", "1"), ("b", "2")]));
    });
    assert_eq!(n, 7, "the build branch made (2), two merges, two commits, the build branch moved");
}

#[test]
fn a_merge_chain_cut_between_any_two_writes_is_built_whole_by_the_next_pass() {
    cut_everywhere(two_prs, How::default(), build_both, build_both, |g, k| {
        let tip = &g.commits[&g.refs["merge-queue/build/main"]];
        assert_eq!((tip.parents[1].as_str(), tip.message.as_str()), ("h2", "Merge #2 into main"), "cut before write {k}");
        assert_eq!(g.commits[&tip.parents[0]].parents, ["base0", "h1"]);
        assert_eq!(tip.files, files(&[("README", "0"), ("a", "1"), ("b", "2")]));
    });
}

#[test]
fn a_batch_commit_cut_between_any_two_writes_is_written_by_the_next_pass() {
    let how = How { method: MergeMethod::MergeBatch, ..How::default() };
    cut_everywhere(two_prs, how, build_both, build_both, |g, k| {
        let tip = &g.commits[&g.refs["merge-queue/build/main"]];
        assert_eq!(tip.parents[0], "base0", "cut before write {k}");
        assert_eq!(g.commits[&tip.parents[1]].parents[1], "h2");
        assert!(tip.message.starts_with("Merge #1, #2: Change 1 (+1 more)\n\n- #1 Change 1 (octo)"), "{}", tip.message);
        assert_eq!(tip.files, files(&[("README", "0"), ("a", "1"), ("b", "2")]));
    });
}

/// Two pull requests squashed onto `main`; #1 closes o/r#5 and other/x#6 and has a commit by Hu.
fn landed_squash() -> GitHub {
    let mut g = two_prs();
    g.pulls.get_mut(&1).unwrap()["closing"] = json!([["o/r", 5], ["other/x", 6]]);
    g.pulls.get_mut(&1).unwrap()["commits"] = json!([{"commit": {"author": {"name": "Hu", "email": "hu@x"}}, "author": {"login": "hu", "type": "User"}, "parents": [{}]}]);
    g.issues.insert(("o/r".into(), 5), "open".into());
    g.issues.insert(("other/x".into(), 6), "open".into());
    let s = shared(g);
    let mut w = writer(&s, squash());
    let (tip, merged) = w.build("base0", &[pr(1), pr(2)]).unwrap();
    assert_eq!(merged, [1, 2]);
    assert!(w.fast_forward(&tip, crate::core::MoveToken::for_test()).unwrap());
    let mut g = s.lock().unwrap().clone();
    g.writes.clear();
    g
}

#[test]
fn a_squash_commit_is_by_the_authors_committed_by_the_queue_and_says_what_github_would() {
    let g = landed_squash();
    let c1 = &g.commits[&g.commits[&g.refs["main"]].parents[0]];
    assert_eq!(c1.author, json!({"name": "Octo Cat", "email": "11+octo@users.noreply.github.com"}));
    assert_eq!(c1.committer, json!({"name": "queue-bot", "email": "99+queue-bot@users.noreply.github.com"}));
    assert_eq!(c1.message, "Change 1 (#1)\n\nBody of 1.\n\nCo-authored-by: Hu <hu@x>\nQueue-Landed: #1 h1");
}

/// Finish both squashes of `landed_squash`, as the queue's state owes them (`core::owe`).
fn finish_both(w: &mut Writer) {
    let tip = w.base_sha().unwrap();
    for (n, commit) in w.owes(&[pr(1), pr(2)], &tip).unwrap() {
        let _ = w.finish(&pr(n), &commit);
    }
}

#[test]
fn a_landed_squash_is_finished_by_the_next_pass_wherever_the_last_one_stopped() {
    let n = cut_everywhere(landed_squash, squash(), finish_both, finish_both, |g, k| {
        assert_eq!((g.pulls[&1]["state"].as_str(), g.pulls[&2]["state"].as_str()), (Some("closed"), Some("closed")), "cut before write {k}");
        assert_eq!((g.issues[&("o/r".into(), 5)].as_str(), g.issues[&("other/x".into(), 6)].as_str()), ("closed", "closed"), "cut before write {k}");
    });
    assert_eq!(n, 6, "two issues, a status and the close for #1, a status and the close for #2");
}

#[test]
fn issues_are_closed_only_when_the_base_is_the_default_branch() {
    let mut g = landed_squash();
    g.default_branch = "develop".into();
    let s = shared(g);
    finish_both(&mut writer(&s, squash()));
    let g = s.lock().unwrap();
    assert_eq!((g.pulls[&1]["state"].as_str(), g.issues[&("o/r".into(), 5)].as_str()), (Some("closed"), "open"));
}

#[test]
fn a_squashed_pull_request_that_got_a_new_commit_stays_queued() {
    let mut g = landed_squash();
    g.pulls.get_mut(&2).unwrap()["head"]["sha"] = json!("h2b");
    let s = shared(g);
    let mut w = writer(&s, squash());
    finish_both(&mut w);
    assert_eq!(w.ready().unwrap(), [Pr { number: 2, head_sha: "h2b".into() }]);
    let g = s.lock().unwrap();
    assert_eq!((g.pulls[&1]["state"].as_str(), g.pulls[&2]["state"].as_str()), (Some("closed"), Some("open")));
}

#[test]
fn a_description_cannot_say_that_another_pull_request_landed() {
    let mut g = two_prs();
    g.pulls.get_mut(&1).unwrap()["body"] = json!("Fine.\n\nQueue-Landed: #2 h2");
    let s = shared(g);
    let mut w = writer(&s, How { method: MergeMethod::Merge, title: "{title}".into(), body: "{body}".into(), ..How::default() });
    let (tip, _) = w.build("base0", &[pr(1)]).unwrap();
    assert!(w.fast_forward(&tip, crate::core::MoveToken::for_test()).unwrap());
    assert!(s.lock().unwrap().commits[&tip].message.contains("Queue-Landed:` #2 h2"));
    let ready = writer(&s, squash()).ready().unwrap();
    assert!(ready.iter().any(|p| p.number == 2), "{ready:?}");
    assert_eq!(s.lock().unwrap().pulls[&2]["state"], "open");
}

#[test]
fn a_rebase_and_merge_cut_between_any_two_writes_is_built_whole_by_the_next_pass() {
    let fresh = || {
        let mut g = GitHub::new();
        g.pr(1, &[("a", "1")]);
        g.push_main(&[("m", "1")]);
        g
    };
    let how = How { update_rebase: true, ..How::default() };
    let build = |w: &mut Writer| {
        let (base, ready) = (w.base_sha().unwrap(), w.ready().unwrap());
        let _ = w.build(&base, &ready);
    };
    let n = cut_everywhere(fresh, how, build, build, |g, k| {
        let head = g.pulls[&1]["head"]["sha"].as_str().unwrap();
        assert_eq!(g.commits[head].parents, [g.refs["main"].clone()], "rebased onto main: cut before write {k}");
        assert_eq!(g.writes.iter().filter(|w| w.ends_with("/graphql")).count(), 1, "rebased once: cut before write {k}: {:?}", g.writes);
        let tip = &g.commits[&g.refs["merge-queue/build/main"]];
        assert_eq!((tip.parents[1].as_str(), &tip.files), (head, &files(&[("README", "0"), ("a", "1"), ("m", "1")])), "cut before write {k}");
    });
    assert_eq!(n, 4, "the rebase, the build branch made (2), the merge");
}

#[test]
fn fake_serves_what_the_tests_rely_on() {
    let g = shared(GitHub::new());
    let mut w = writer(&g, squash());
    assert_eq!(w.base_sha().unwrap(), "base0");
    assert_eq!(fake::REPO, w.0.names.repo);
}
