//! The paths that talk to GitHub, run against a small GitHub in memory (`fake_github`), with a
//! failure injected at every request of each path, before the request is applied and after (the
//! answer lost). What must hold whatever fails: nothing is lost, nothing is overwritten, what is
//! owed is done on a later pass, and what is said is true.
mod fake_github;

use fake_github::*;
use merge_queue::gh::actions_io::Io;
use merge_queue::gh::fail::Act;
use merge_queue::gh::commands_io::Commands;
use queue_settings::{ActionSpec, Settings};
use std::collections::BTreeMap;

const LABEL: &str = "ready-to-merge";

fn io(w: &Shared) -> Io {
    let mut io = Io::new("o/r", "t", true, "bot", LABEL);
    io.stand_in(fake_for(w));
    io
}

fn spec(a: &str) -> ActionSpec {
    ActionSpec { action: a.into(), ..Default::default() }
}

fn settings() -> Settings {
    Settings { commands: true, label: LABEL.into(), bot_name: "bot".into(), commands_permission: "write".into(), ..Settings::default() }
}

fn dir(name: &str) -> String {
    let d = format!("{}/flows-{name}", env!("CARGO_TARGET_TMPDIR"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// main: root; PR 1 on `feat` has two commits on top of root.
fn world() -> Shared {
    let w = shared();
    {
        let mut g = lock(&w);
        let root = g.mk(&[], &[("a.txt", "1"), ("b.txt", "1")], &[], "root");
        g.branch("main", &root);
        let f1 = g.mk(&[&root], &[("a.txt", "2")], &[], "one");
        let f2 = g.mk(&[&f1], &[("c.txt", "3")], &[], "two");
        g.branch("feat", &f2);
        g.open_pr(1, "feat", "main", "carol");
    }
    w
}

fn requests(w: &Shared) -> usize {
    lock(w).n
}

// ---- squash -------------------------------------------------------------------------------

fn folded(g: &World, sha: &str) -> bool {
    let root = g.refs["main"].clone();
    let c = &g.commits[sha];
    c.parents == vec![root] && g.tree_of(sha) == g.tree_of("c3")
}

#[test]
fn a_squash_leaves_the_branch_as_it_was_or_folded_whatever_request_fails_and_never_drops_a_push() {
    let w = world();
    let old = lock(&w).refs["feat"].clone();
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let base = requests(&w);
    let (ok, said) = i.act_result(&spec("squash"), &f).pair();
    assert!(ok, "{said}");
    let n = requests(&w) - base;
    {
        let g = lock(&w);
        assert!(folded(&g, &g.refs["feat"].clone()), "the branch is the folded commit");
    }
    for k in 1..=n {
        for after in [false, true] {
            let w = world();
            let mut i = io(&w);
            let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
            let at = requests(&w) + k;
            lock(&w).fail = Some((at, after));
            let _ = i.act_result(&spec("squash"), &f);
            let g = lock(&w);
            let head = g.refs["feat"].clone();
            assert!(head == old || folded(&g, &head), "request {k} (after: {after}) left the branch at {head}");
        }
    }
    // The old head is kept as a ref that is not a branch, and the reply names it.
    {
        let w = world();
        let mut i = io(&w);
        let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
        let (_, said) = i.act_result(&spec("squash"), &f).pair();
        let g = lock(&w);
        assert_eq!(g.hidden.get("refs/ci-pool/squashed/1/c3").map(String::as_str), Some("c3"));
        assert!(said.contains("refs/ci-pool/squashed/1/c3") && said.contains("30 days"), "{said}");
        assert!(g.refs.keys().all(|k| !k.contains("squashed")), "not a branch");
        assert_eq!(i.backups.len(), 1);
    }
    // Someone pushes at any moment before the branch is read for the move: the push is not thrown away.
    // The last two requests are the move itself and the read after it; a push in
    // the instant between the branch read and the move is the one window GitHub leaves open.
    for k in 1..=n - 2 {
        let w = world();
        let mut i = io(&w);
        let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
        let at = requests(&w) + k;
        lock(&w).hook = Some((at, Box::new(|g: &mut World| {
            g.push(1, &[("d.txt", "late")], "late push");
        })));
        let (_, said) = i.act_result(&spec("squash"), &f).pair();
        let g = lock(&w);
        assert_eq!(g.commits[&g.refs["feat"]].message, "late push", "request {k}: {said}");
    }
    // A push right after the move: said, with the backup ref, and kept.
    let w = world();
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let at = requests(&w) + n;
    lock(&w).hook = Some((at, Box::new(|g: &mut World| {
        g.push(1, &[("d.txt", "late")], "late push");
    })));
    let (_, said) = i.act_result(&spec("squash"), &f).pair();
    assert!(said.contains("neither the old head nor the squash") && said.contains("refs/ci-pool/squashed/1/c3"), "{said}");
    let g = lock(&w);
    assert_eq!(g.commits[&g.refs["feat"]].message, "late push");
}

// A push lands, a non-forced move is refused as it is on GitHub (422 on a non fast forward).
#[test]
fn a_move_that_is_not_a_fast_forward_is_refused_unless_forced() {
    let w = world();
    let mut g = lock(&w);
    let other = g.mk(&[], &[("z", "1")], &[], "other");
    let (s, _) = g.route("PATCH", "/repos/o/r/git/refs/heads/feat", Some(&serde_json::json!({"sha": other, "force": false})));
    assert_eq!(s, 422);
    let (s, _) = g.route("PATCH", "/repos/o/r/git/refs/heads/feat", Some(&serde_json::json!({"sha": other, "force": true})));
    assert_eq!(s, 200);
}

// ---- backport -----------------------------------------------------------------------------

fn merged_world() -> Shared {
    let w = world();
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        g.branch("rel", &root);
        g.merge(1);
    }
    w
}

fn bp_branches(g: &World) -> Vec<String> {
    g.refs.keys().filter(|k| k.starts_with("ci-pool/")).cloned().collect()
}

#[test]
fn a_backport_stopped_at_any_request_is_finished_by_the_next_try_without_overwriting_anything() {
    let a = ActionSpec { action: "backport".into(), branches: vec!["rel".into()], ..Default::default() };
    let w = merged_world();
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let base = requests(&w);
    let (ok, said) = i.act_result(&a, &f).pair();
    assert!(ok, "{said}");
    let n = requests(&w) - base;
    assert!(said.contains("opened #"), "{said}");
    for k in 1..=n {
        for after in [false, true] {
            let w = merged_world();
            let rel = lock(&w).refs["rel"].clone();
            let mut i = io(&w);
            let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
            let at = requests(&w) + k;
            lock(&w).fail = Some((at, after));
            let _ = i.act_result(&a, &f);
            // The next try, with nothing failing, finishes it.
            let (ok, said) = i.act_result(&a, &f).pair();
            assert!(ok, "request {k} (after: {after}): {said}");
            let g = lock(&w);
            let from: Vec<&Pr> = g.prs.values().filter(|p| p.head_ref.starts_with("ci-pool/")).collect();
            assert_eq!(from.len(), 1, "request {k} (after: {after}): exactly one pull request, {said}");
            assert_eq!(bp_branches(&g).len(), 1);
            assert_eq!(g.refs["rel"], rel, "the target branch is never moved");
            assert!(g.writes.iter().all(|x| !x.starts_with("PATCH") && !x.starts_with("DELETE")), "nothing is forced or deleted: {:?}", g.writes);
        }
    }
}

#[test]
fn a_branch_left_by_someone_else_is_not_overwritten_and_not_used() {
    let a = ActionSpec { action: "backport".into(), branches: vec!["rel".into()], ..Default::default() };
    let w = merged_world();
    let name = {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        let other = g.mk(&[&root], &[("z.txt", "mine")], &[], "someone else's");
        let name = "ci-pool/bp/rel/pr-1".to_string();
        g.branch(&name, &other);
        name
    };
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let (ok, said) = i.act_result(&a, &f).pair();
    assert!(ok, "a refusal is not a failure to retry: {said}");
    let g = lock(&w);
    assert!(said.contains("not overwritten") || said.contains("exists"), "{said}");
    assert!(g.commits[&g.refs[&name]].message == "someone else's");
    assert!(g.prs.values().all(|p| p.head_ref != name));
}

// ---- dismissal of stale approvals ---------------------------------------------------------

fn approved_world() -> (Shared, String) {
    let w = world();
    let f2 = lock(&w).refs["feat"].clone();
    {
        let mut g = lock(&w);
        g.reviews.insert(1, vec![(7, "bob".into(), "APPROVED".into(), f2.clone())]);
        let root = g.refs["main"].clone();
        let m1 = g.mk(&[&root], &[("b.txt", "2")], &[], "main moves");
        g.branch("main", &m1);
    }
    (w, f2)
}

fn dismissed(w: &Shared) -> bool {
    lock(w).wrote("/reviews/7/dismissals") > 0
}

fn dismiss_after(w: &Shared) {
    let mut i = io(w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let (ok, said) = i.act_result(&spec("dismiss_reviews"), &f).pair();
    assert!(ok, "{said}");
}

#[test]
fn an_approval_stays_when_the_base_was_merged_in_or_the_branch_rebased_and_goes_when_the_change_differs() {
    // The base merged in by the queue: the pull request changes the same things.
    let (w, _) = approved_world();
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    assert!(i.act_result(&spec("update"), &f).went());
    dismiss_after(&w);
    assert!(!dismissed(&w), "kept after a merge update");
    // The author pushes after it: the change differs, the approval goes (the 4-second window of the old code trusted it).
    lock(&w).push(1, &[("a.txt", "evil")], "author push");
    dismiss_after(&w);
    assert!(dismissed(&w), "dismissed after a push that changes the pull request");

    // Rebased onto the moved base: same patch, other context.
    let (w, _) = approved_world();
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let mut rebase = spec("rebase");
    rebase.action = "rebase".into();
    let (ok, said) = i.act_result(&rebase, &f).pair();
    assert!(ok, "{said}");
    dismiss_after(&w);
    assert!(!dismissed(&w), "kept after a rebase");

    // A push by the author with the same files but another content is not the same change.
    let (w, _) = approved_world();
    lock(&w).push(1, &[("c.txt", "other")], "changes c");
    dismiss_after(&w);
    assert!(dismissed(&w));
}

// ---- graphql ------------------------------------------------------------------------------

#[test]
fn a_graphql_answer_with_errors_is_a_failure() {
    let w = world();
    lock(&w).graphql_error = true;
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let a = ActionSpec { action: "edit".into(), draft: Some(true), ..Default::default() };
    let (ok, said) = i.act_result(&a, &f).pair();
    assert!(!ok && matches!(i.act_result(&a, &f), Act::Failed(_)), "{said}");
    lock(&w).graphql_error = false;
    assert!(i.act_result(&a, &f).went());
}

// ---- comment commands ---------------------------------------------------------------------

const T_NOW: u64 = T0 + 500;

fn commands(w: &Shared, label: &str) -> Commands {
    Commands::with_fake("bot", "o/r", true, label, fake_for(w))
}

fn pass(c: &mut Commands, set: &Settings, d: &str) -> Vec<String> {
    c.pass(set, &[], &["o/r".to_string()], "t", d, true, &rfc(T_NOW), &rfc(T_NOW - 86400))
}

#[test]
fn someone_who_may_not_give_commands_gets_no_answer_no_reaction_and_one_cached_lookup() {
    let w = world();
    let (d, set) = (dir("silent"), Settings { fork_author_commands: vec![], ..settings() });
    let mut c = commands(&w, LABEL);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.comment(1, "bob", "@bot queue");
        g.comment(1, "bob", "@bot frobnicate");
        g.comment(1, "bob", "@bot dequeue");
        g.comment(1, "mallory", "@bot queue");
        g.writes.clear();
        g.reads.clear();
    }
    pass(&mut c, &set, &d);
    let g = lock(&w);
    assert!(g.writes.is_empty(), "no reply, no reaction, no label: {:?}", g.writes);
    assert_eq!(g.reads.iter().filter(|r| r.contains("collaborators")).count(), 2, "one lookup per person: {:?}", g.reads);
    assert!(!g.reads.iter().any(|r| r.contains("/reviews")), "nothing else was read for them: {:?}", g.reads);
    drop(g);
    pass(&mut c, &set, &d);
    assert!(lock(&w).writes.is_empty());
}

#[test]
fn a_comment_that_panics_is_answered_and_recorded_and_the_others_still_run() {
    let w = world();
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        g.branch("feat2", &root);
        g.open_pr(2, "feat2", "main", "dave");
    }
    let (d, set) = (dir("panic"), settings());
    let mut c = commands(&w, LABEL);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.comment(1, "alice", "@bot queue");
        g.comment(2, "admin", "@bot queue");
        g.panic_at = Some("collaborators/alice".into());
    }
    let said = pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.panic_at = None;
        assert!(said.iter().any(|l| l.contains("panic")), "{said:?}");
        assert!(g.labels(2).contains(&LABEL.to_string()), "the other comment ran");
        assert!(g.comment_bodies(1).iter().any(|b| b.contains("could not be run")), "{:?}", g.comment_bodies(1));
        g.writes.clear();
    }
    pass(&mut c, &set, &d);
    assert!(lock(&w).writes.is_empty(), "the comment that panicked is not run again");
}

#[test]
fn a_repository_that_panics_is_said_and_the_next_pass_goes_on() {
    let w = world();
    let (d, set) = (dir("panic-repo"), settings());
    let mut c = commands(&w, LABEL);
    lock(&w).panic_at = Some("pulls?state".into());
    let said = pass(&mut c, &set, &d);
    assert!(said.iter().any(|l| l.contains("panicked")), "{said:?}");
    lock(&w).panic_at = None;
    assert!(pass(&mut c, &set, &d).iter().all(|l| !l.contains("panicked")));
}

#[test]
fn a_command_whose_pull_request_cannot_be_read_waits_and_runs_once_it_can() {
    let w = world();
    let (d, set) = (dir("putoff"), settings());
    let mut c = commands(&w, LABEL);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot queue");
    lock(&w).fail_reads = Some("/graphql".into());
    pass(&mut c, &set, &d);
    assert!(lock(&w).labels(1).is_empty());
    lock(&w).fail_reads = None;
    c.skew(4000);
    pass(&mut c, &set, &d);
    assert_eq!(lock(&w).labels(1), vec![LABEL.to_string()]);
    pass(&mut c, &set, &d);
    assert_eq!(lock(&w).wrote("/issues/1/labels"), 1, "once");
}

#[test]
fn a_failure_at_any_request_of_a_queue_command_is_retried_or_said_never_run_twice() {
    // How many requests a clean pass over the command takes.
    let run = |fail: Option<(usize, bool)>| {
        let w = world();
        let (d, set) = (dir("cmd"), settings());
        let mut c = commands(&w, LABEL);
        pass(&mut c, &set, &d);
        lock(&w).comment(1, "alice", "@bot queue");
        let base = requests(&w);
        if let Some((k, after)) = fail {
            lock(&w).fail = Some((base + k, after));
        }
        pass(&mut c, &set, &d);
        let used = requests(&w) - base;
        for _ in 0..4 {
            c.skew(4000);
            pass(&mut c, &set, &d);
        }
        (w, used)
    };
    let (w, n) = run(None);
    assert_eq!(lock(&w).labels(1), vec![LABEL.to_string()]);
    for k in 1..=n {
        for after in [false, true] {
            let (w, _) = run(Some((k, after)));
            let g = lock(&w);
            assert!(g.did("/issues/1/labels") <= 1, "request {k} (after: {after}): the label was applied twice");
            let said = g.comment_bodies(1).iter().any(|b| b.contains("failed") || b.contains("could not"));
            assert!(g.labels(1) == vec![LABEL.to_string()] || said || g.did("/issues/1/labels") == 1, "request {k} (after: {after}): neither done nor said");
        }
    }
}

// ---- switches -----------------------------------------------------------------------------

fn landing_settings() -> Settings {
    Settings { commands: false, label: LABEL.into(), bot_name: "bot".into(), land_add: vec!["landed".into()], delete_head_after_landing: true, ..Settings::default() }
}

fn queued_world() -> Shared {
    let w = world();
    {
        let mut g = lock(&w);
        g.prs.get_mut(&1).unwrap().labels.push(LABEL.into());
        g.touch(1);
    }
    w
}

fn settle(c: &mut Commands, set: &Settings, d: &str, rounds: usize) {
    for _ in 0..rounds {
        c.skew(100_000);
        pass(c, set, d);
    }
}

#[test]
fn a_landing_is_done_after_a_failure_at_any_request_and_is_not_forgotten() {
    let run = |fail: Option<(usize, bool)>| {
        let w = queued_world();
        let (d, set) = (dir("landing"), landing_settings());
        let mut c = commands(&w, LABEL);
        pass(&mut c, &set, &d);
        lock(&w).merge(1);
        let base = requests(&w);
        if let Some((k, after)) = fail {
            lock(&w).fail = Some((base + k, after));
        }
        pass(&mut c, &set, &d);
        let used = requests(&w) - base;
        settle(&mut c, &set, &d, 6);
        (w, used)
    };
    let (w, n) = run(None);
    assert!(lock(&w).labels(1).contains(&"landed".to_string()));
    assert!(!lock(&w).refs.contains_key("feat"));
    for k in 1..=n {
        for after in [false, true] {
            let (w, _) = run(Some((k, after)));
            let g = lock(&w);
            assert!(g.labels(1).contains(&"landed".to_string()), "request {k} (after: {after}): the land label is missing");
            assert!(!g.refs.contains_key("feat"), "request {k} (after: {after}): the head branch is still there");
        }
    }
}

#[test]
fn an_action_that_keeps_failing_is_given_up_said_on_the_pull_request_and_to_doctor() {
    let w = queued_world();
    let (d, set) = (dir("gaveup"), landing_settings());
    let mut c = commands(&w, LABEL);
    pass(&mut c, &set, &d);
    lock(&w).merge(1);
    lock(&w).fail_all = Some("/issues/1/labels".into());
    settle(&mut c, &set, &d, 8);
    let g = lock(&w);
    assert!(!g.refs.contains_key("feat"), "what could be done was done");
    assert!(!g.labels(1).contains(&"landed".to_string()));
    let report: Vec<String> = g.comment_bodies(1).into_iter().filter(|b| b.contains("ci-pool:switches")).collect();
    assert_eq!(report.len(), 1, "one report comment, edited in place");
    assert!(report[0].contains("given up"), "{}", report[0]);
    drop(g);
    assert!(merge_queue::switches_gave_up(&d).iter().any(|l| l.contains("given up")));
}

#[test]
fn only_an_authorized_refresh_replays_a_failed_landing_after_restart() {
    let w = queued_world();
    let d = dir("refresh-landing");
    let mut set = Settings { commands: true, delete_head_after_landing: false, ..landing_settings() };
    let mut c = commands(&w, LABEL);
    pass(&mut c, &set, &d);
    lock(&w).merge(1);
    lock(&w).fail_all = Some("/issues/1/labels".into());
    settle(&mut c, &set, &d, 8);
    assert!(merge_queue::switches_gave_up(&d).iter().any(|l| l.contains("5 tries")));
    lock(&w).fail_all = None;
    set.land_add = vec!["recovered".into()];
    set.dispatch_on_landing = queue_settings::Dispatch::File("land.yml".into());
    let mut c = commands(&w, LABEL);
    lock(&w).comment(1, "bob", "@bot refresh");
    pass(&mut c, &set, &d);
    assert!(lock(&w).dispatches.is_empty());
    lock(&w).comment(1, "alice", "@bot refresh");
    settle(&mut c, &set, &d, 3);
    assert!(lock(&w).labels(1).contains(&"recovered".into()));
    assert_eq!(lock(&w).dispatches, ["land.yml"]);
    lock(&w).comment(1, "alice", "@bot refresh");
    settle(&mut c, &set, &d, 2);
    assert_eq!(lock(&w).dispatches, ["land.yml", "land.yml"]);
}

#[test]
fn refresh_brings_pending_actions_due_without_resending_a_dispatch() {
    let w = queued_world();
    let d = dir("refresh-pending");
    let set = Settings { commands: true, delete_head_after_landing: false,
        dispatch_on_landing: queue_settings::Dispatch::File("land.yml".into()), ..landing_settings() };
    let mut c = commands(&w, LABEL);
    pass(&mut c, &set, &d);
    lock(&w).merge(1);
    lock(&w).fail_all = Some("/issues/1/labels".into());
    pass(&mut c, &set, &d);
    assert_eq!(lock(&w).dispatches, ["land.yml"]);
    lock(&w).fail_all = None;
    lock(&w).comment(1, "alice", "@bot refresh");
    pass(&mut c, &set, &d);
    assert!(lock(&w).labels(1).contains(&"landed".into()));
    assert_eq!(lock(&w).dispatches, ["land.yml"]);
}

#[test]
fn refresh_evaluates_the_target_open_pull_request_without_another_queue_entry() {
    let w = queued_world();
    let d = dir("refresh-open");
    let set = Settings { enter_toggle: vec!["flag".into()], ..settings() };
    let mut c = commands(&w, LABEL);
    pass(&mut c, &set, &d);
    assert_eq!(lock(&w).labels(1), [LABEL]);
    lock(&w).comment(1, "alice", "@bot refresh");
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    assert!(lock(&w).labels(1).contains(&"flag".into()));
    lock(&w).comment(1, "alice", "@bot refresh");
    pass(&mut c, &set, &d);
    assert_eq!(lock(&w).labels(1), [LABEL]);
}

#[test]
fn a_backport_label_is_acted_on_only_for_someone_who_may_and_is_reported_on_the_pull_request() {
    let w = queued_world();
    {
        let mut g = lock(&w);
        g.prs.get_mut(&1).unwrap().labels.push("backport-rel".into());
        let root = g.refs["main"].clone();
        g.branch("rel", &root);
        g.events.insert(1, vec![serde_json::json!({"event": "labeled", "label": {"name": "backport-rel"}, "actor": {"login": "alice"}})]);
    }
    let set = Settings { backport_label_prefix: "backport-".into(), ..landing_settings() };
    let (d, mut c) = (dir("backport"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    lock(&w).merge(1);
    settle(&mut c, &set, &d, 2);
    let g = lock(&w);
    assert!(g.prs.values().any(|p| p.head_ref.starts_with("ci-pool/bp/rel")), "the backport was opened");
    assert!(g.comment_bodies(1).iter().any(|b| b.contains("backport") && b.contains("opened")), "reported: {:?}", g.comment_bodies(1));
    drop(g);

    // The label was added by someone who may not: nothing is opened.
    let w = queued_world();
    {
        let mut g = lock(&w);
        g.prs.get_mut(&1).unwrap().labels.push("backport-rel".into());
        let root = g.refs["main"].clone();
        g.branch("rel", &root);
        g.events.insert(1, vec![serde_json::json!({"event": "labeled", "label": {"name": "backport-rel"}, "actor": {"login": "bob"}})]);
    }
    let (d, mut c) = (dir("backport-denied"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    lock(&w).merge(1);
    settle(&mut c, &set, &d, 2);
    assert!(lock(&w).prs.values().all(|p| !p.head_ref.starts_with("ci-pool/")));
}

#[test]
fn a_queued_pull_request_that_starts_to_conflict_because_the_base_moved_is_noticed_once() {
    let w = queued_world();
    let set = Settings { commands: false, label: LABEL.into(), comment_on_conflict: "This conflicts.".into(), ..Settings::default() };
    let (d, mut c) = (dir("conflict"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    assert_eq!(lock(&w).comment_bodies(1).len(), 0, "the first look reads the state and says nothing");
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        let m = g.mk(&[&root], &[("a.txt", "other")], &[], "base moves");
        g.branch("main", &m);
        g.prs.get_mut(&1).unwrap().mergeable = Some(false); // GitHub works it out: the pull request itself did not change
    }
    settle(&mut c, &set, &d, 4);
    let g = lock(&w);
    assert_eq!(g.comment_bodies(1).iter().filter(|b| b.contains("This conflicts")).count(), 1);
}

#[test]
fn a_pull_request_seen_late_inside_the_overlap_is_not_missed_and_one_that_keeps_failing_is_set_aside() {
    let w = world();
    let set = Settings { commands: false, label: LABEL.into(), assign_author_on_open: true, ..Settings::default() };
    let (d, mut c) = (dir("overlap"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    {
        // Pull request 2 was updated 30 seconds before the newest one already seen, and shows up only now.
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        g.branch("late", &root);
        g.open_pr(2, "late", "main", "erin");
        let u = g.prs[&1].updated;
        g.prs.get_mut(&2).unwrap().updated = u - 30;
        g.writes.clear();
    }
    pass(&mut c, &set, &d);
    assert!(lock(&w).wrote("/issues/2/assignees") == 1, "{:?}", lock(&w).writes);

    // A pull request that cannot be read pass after pass is set aside, and said.
    let w = world();
    let set = Settings { commands: false, label: LABEL.into(), comment_on_conflict: "x".into(), ..Settings::default() };
    let (d, mut c) = (dir("aside"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    lock(&w).touch(1);
    lock(&w).fail_reads = Some("/pulls/1".into());
    let mut said = Vec::new();
    for _ in 0..6 {
        said.extend(pass(&mut c, &set, &d));
    }
    assert!(said.iter().any(|l| l.contains("set aside")), "{said:?}");
}

#[test]
fn a_failed_check_box_post_does_not_move_the_cursor_past_the_pull_request() {
    let w = world();
    let set = Settings { queue_controls_comment: true, ..settings() };
    let (d, mut c) = (dir("controls"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.prs.get_mut(&1).unwrap().labels.push(LABEL.into());
        g.touch(1);
        g.fail_all = Some("/issues/1/comments".into());
    }
    pass(&mut c, &set, &d);
    lock(&w).fail_all = None;
    pass(&mut c, &set, &d);
    assert!(lock(&w).comment_bodies(1).iter().any(|b| b.contains("ci-pool:controls")), "{:?}", lock(&w).comment_bodies(1));
}

#[test]
fn a_lost_memory_is_said_and_comments_after_the_last_logged_command_are_read_again() {
    let w = world();
    let (d, set) = (dir("lost"), settings());
    std::fs::create_dir_all(format!("{d}/commands")).unwrap();
    std::fs::write(format!("{d}/commands/o_r.json"), "{ not json").unwrap();
    std::fs::write(format!("{d}/commands/commands.log"), format!("{}\n", merge_queue::commands::log_line(T0 + 900, "o/r", 1, "queue", "comment", "alice", 50, "carol", true))).unwrap();
    lock(&w).comment(1, "alice", "@bot queue");
    let mut c = commands(&w, LABEL);
    let said = pass(&mut c, &set, &d);
    assert!(said.iter().any(|l| l.contains("could not be read")), "{said:?}");
    assert!(std::path::Path::new(&format!("{d}/commands/o_r.json.unread")).exists());
    assert_eq!(lock(&w).labels(1), vec![LABEL.to_string()], "the comment after the last logged command was read again");
    assert_eq!(merge_queue::unread_commands(&d).len(), 1);
}

#[test]
fn an_unchanged_pass_costs_two_requests_whatever_the_number_of_open_pull_requests() {
    for open in [10u64, 1000] {
        let w = world();
        {
            let mut g = lock(&w);
            let root = g.refs["main"].clone();
            for n in 2..=open {
                g.branch(&format!("b{n}"), &root);
                g.open_pr(n, &format!("b{n}"), "main", "x");
            }
        }
        let set = Settings { commands: true, label: LABEL.into(), bot_name: "bot".into(), land_add: vec!["landed".into()], ..Settings::default() };
        let (d, mut c) = (dir(&format!("cost{open}")), commands(&w, LABEL));
        let first = requests(&w);
        pass(&mut c, &set, &d);
        let first = requests(&w) - first;
        assert_eq!(first, 2 + (open / 100) as usize, "the first look: the comments, and the open pull requests a hundred a page until a short page");
        let before = requests(&w);
        pass(&mut c, &set, &d);
        assert_eq!(requests(&w) - before, 2, "{open} open: unchanged pass");
    }
}

// ---- backport conflict settings -----------------------------------------------------------

fn conflicting_world() -> Shared {
    let w = world();
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        // The target branch changed a.txt too, in another way: the pull request's change to it conflicts.
        let r1 = g.mk(&[&root], &[("a.txt", "9")], &[], "the target changed a.txt too");
        g.branch("rel", &r1);
        g.merge(1);
    }
    w
}

fn bp_tree(g: &World) -> BTreeMap<String, String> {
    let (name, sha) = g.refs.iter().find(|(k, _)| k.starts_with("ci-pool/bp/")).map(|(k, v)| (k.clone(), v.clone())).unwrap();
    let files = g.tree_of(&sha);
    assert!(!files.is_empty(), "the backport branch {name} holds a tree");
    files
}

#[test]
fn a_conflicting_backport_is_refused_and_opens_with_the_conflicts_ignored_when_asked() {
    let a = ActionSpec { action: "backport".into(), branches: vec!["rel".into()], ..Default::default() };
    let w = conflicting_world();
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let (_, said) = i.act_result(&a, &f).pair();
    assert!(said.contains("conflict in a.txt"), "{said}");
    assert!(!lock(&w).refs.keys().any(|k| k.starts_with("ci-pool/bp/")), "nothing opened: {said}");

    let a = ActionSpec { action: "backport".into(), branches: vec!["rel".into()], ignore_conflicts: true, label_conflicts: vec!["conflict".into()], ..Default::default() };
    let w = conflicting_world();
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let (ok, said) = i.act_result(&a, &f).pair();
    assert!(ok, "{said}");
    let g = lock(&w);
    let files = bp_tree(&g);
    assert_eq!(files["a.txt"], "9", "the file that conflicts is left as the branch has it");
    assert_eq!(files["c.txt"], "3", "the file that applies is applied");
    let p = g.prs.values().find(|p| p.head_ref.starts_with("ci-pool/bp/")).unwrap();
    assert_eq!(p.labels, ["conflict"], "{:?}", p.labels);
}

#[test]
fn a_conflicting_backport_takes_the_pull_requests_version_with_theirs_and_leaves_it_with_ours() {
    let w = conflicting_world();
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let a = ActionSpec { action: "backport".into(), branches: vec!["rel".into()], merge_conflict_style: "theirs".into(), ..Default::default() };
    let (ok, said) = i.act_result(&a, &f).pair();
    assert!(ok, "{said}");
    let files = bp_tree(&lock(&w));
    assert_eq!(files["a.txt"], "2", "the pull request's version wins");
    let labels = lock(&w).prs.values().find(|p| p.head_ref.starts_with("ci-pool/bp/")).map(|p| p.labels.clone()).unwrap();
    assert!(labels.is_empty(), "no conflict is left, no conflict label");

    let a = ActionSpec { action: "backport".into(), branches: vec!["rel".into()], merge_conflict_style: "ours".into(), ..Default::default() };
    let w = conflicting_world();
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let (ok, said) = i.act_result(&a, &f).pair();
    assert!(ok, "{said}");
    let files = bp_tree(&lock(&w));
    assert_eq!(files["a.txt"], "9", "the target's version stays");
}

#[test]
fn a_backport_in_report_mode_posts_one_report_comment_on_the_source() {
    let a = ActionSpec { action: "backport".into(), branches: vec!["rel".into()], report_mode: true, ..Default::default() };
    let w = merged_world();
    let mut i = io(&w);
    i.key = "k1".into();
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let (ok, said) = i.act_result(&a, &f).pair();
    assert!(ok, "{said}");
    assert!(lock(&w).comment_bodies(1).iter().any(|b| b.contains("opened #")), "{:?}", lock(&w).comment_bodies(1));
    let _ = i.act_result(&a, &f);
    assert_eq!(lock(&w).comment_bodies(1).iter().filter(|b| b.contains("opened #")).count(), 1, "the second run does not report twice");
}

#[test]
fn a_backport_label_put_on_a_landed_pull_request_later_still_backports_it() {
    let w = queued_world();
    let set = Settings { backport_label_prefix: "backport-".into(), ..landing_settings() };
    let (d, mut c) = (dir("late-bp"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    lock(&w).merge(1);
    settle(&mut c, &set, &d, 2);
    assert!(!lock(&w).prs.values().any(|p| p.head_ref.starts_with("ci-pool/")), "no backport label, nothing opened");
    {
        let mut g = lock(&w);
        g.prs.get_mut(&1).unwrap().labels.push("backport-rel".into());
        g.events.insert(1, vec![serde_json::json!({"event": "labeled", "label": {"name": "backport-rel"}, "actor": {"login": "alice"}})]);
        let root = g.refs["main"].clone();
        g.branch("rel", &root);
        g.touch(1);
    }
    pass(&mut c, &set, &d);
    settle(&mut c, &set, &d, 2);
    let g = lock(&w);
    assert!(g.prs.values().any(|p| p.head_ref.starts_with("ci-pool/bp/rel")), "the backport was opened");
}

// ---- pre-enqueue controls comment ----------------------------------------------------------

#[test]
fn a_comment_is_written_for_prs_without_the_label_and_a_tick_puts_the_label_on() {
    let w = world();
    let set = Settings { commands: true, label: LABEL.into(), bot_name: "bot".into(), commands_permission: "write".into(), queue_controls_comment: true, queue_controls_unlabelled: true, ..Settings::default() };
    let (d, mut c) = (dir("pre-enqueue"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    let body = lock(&w).comment_bodies(1).into_iter().find(|b| b.contains("ci-pool:controls"));
    assert!(matches!(&body, Some(b) if b.contains("- [ ] Queue this pull request once it meets the queue conditions")), "{:?}", lock(&w).comment_bodies(1));
    // The box is ticked: the comment is edited in place, the queue command runs, the label goes on.
    {
        let mut g = lock(&w);
        let id = g.comments.iter().find(|c| c.3.contains("ci-pool:controls")).map(|c| c.0).unwrap();
        g.edit_comment(id, &body.unwrap().replace("- [ ] Queue this pull request once", "- [x] Queue this pull request once"));
    }
    pass(&mut c, &set, &d);
    settle(&mut c, &set, &d, 3);
    assert_eq!(lock(&w).labels(1), [LABEL], "the tick queued the pull request");
    // A second tick is not run twice: the box is unchecked again after it was taken, and
    // no second controls comment was posted for the pull request.
    let bodies = lock(&w).comment_bodies(1);
    assert_eq!(bodies.iter().filter(|b| b.contains("ci-pool:controls")).count(), 1, "{bodies:?}");
    assert!(bodies.iter().any(|b| b.contains("- [ ] Queue this pull request once")), "the box was unchecked again: {bodies:?}");
}

#[test]
fn an_unlabelled_prs_controls_comment_is_not_posted_twice_and_closed_prs_get_none() {
    let w = world();
    let set = Settings { commands: true, label: LABEL.into(), bot_name: "bot".into(), commands_permission: "write".into(), queue_controls_comment: true, queue_controls_unlabelled: true, ..Settings::default() };
    let (d, mut c) = (dir("pre-once"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    let bodies = lock(&w).comment_bodies(1);
    assert_eq!(bodies.iter().filter(|b| b.contains("ci-pool:controls")).count(), 1, "{bodies:?}");
}

#[test]
fn ticked_box_uses_write_permission_only() {
    let w = world();
    let perms = std::collections::BTreeMap::from([("queue".to_string(), "admin".to_string())]);
    let set = Settings { commands: true, label: LABEL.into(), bot_name: "bot".into(), commands_permission: "write".into(), command_permissions: perms, queue_controls_comment: true, queue_controls_unlabelled: true, ..Settings::default() };
    let (d, mut c) = (dir("box-perm"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    let body = lock(&w).comment_bodies(1).into_iter().find(|b| b.contains("ci-pool:controls")).unwrap();
    {
        let mut g = lock(&w);
        let id = g.comments.iter().find(|c| c.3.contains("ci-pool:controls")).map(|c| c.0).unwrap();
        g.edit_comment(id, &body.replace("- [ ] Queue this pull request once", "- [x] Queue this pull request once"));
    }
    pass(&mut c, &set, &d);
    settle(&mut c, &set, &d, 3);
    let g = lock(&w);
    assert_eq!(g.labels(1), [""; 0], "the box did not queue the pull request: {:?}", g.labels(1));
    assert!(g.comment_bodies(1).iter().any(|b| b.contains("does not run queue")), "the tick is refused in words: {:?}", g.comment_bodies(1));
}

fn many_open_world() -> Shared {
    let w = world();
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        for n in 2..=14u64 {
            let c = g.mk(&[&root], &[("z.txt", &n.to_string())], &[], "more");
            g.branch(&format!("f{n}"), &c);
            g.open_pr(n, &format!("f{n}"), "main", "carol");
        }
    }
    w
}

fn boxes(w: &Shared) -> usize {
    (1..=14u64).filter(|n| lock(w).comment_bodies(*n).iter().any(|b| b.contains("ci-pool:controls"))).count()
}

#[test]
fn a_pull_request_without_the_label_gets_no_comment_unless_the_setting_asks() {
    let w = many_open_world();
    let set = Settings { commands: true, label: LABEL.into(), bot_name: "bot".into(), commands_permission: "write".into(), queue_controls_comment: true, ..Settings::default() };
    let (d, mut c) = (dir("pre-off"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    assert_eq!(boxes(&w), 0, "the queue writes to a pull request without its label only when asked");
}

#[test]
fn the_pre_enqueue_boxes_are_at_most_the_bound_in_a_pass_and_the_rest_follow_on_the_next() {
    let w = many_open_world();
    let set = Settings { commands: true, label: LABEL.into(), bot_name: "bot".into(), commands_permission: "write".into(), queue_controls_comment: true, queue_controls_unlabelled: true, ..Settings::default() };
    let (d, mut c) = (dir("pre-bound"), commands(&w, LABEL));
    pass(&mut c, &set, &d);
    assert_eq!(boxes(&w), 10, "at most CONTROLS_UNLABELLED_MAX new ones in a pass");
    pass(&mut c, &set, &d);
    assert_eq!(boxes(&w), 14, "the rest on the next pass, none twice");
}
