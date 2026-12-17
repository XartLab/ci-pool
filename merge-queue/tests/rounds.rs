//! The third round over the paths that talk to GitHub (`fake_github`): who may give a command,
//! what is written once whatever fails or stops, what is owed and what is given up, how many
//! writes a minute, a rate limit, trees compared with their modes, the squash's backup ref, a
//! pull request that panics, and what a bot's own comment costs.
mod fake_github;

use fake_github::*;
use merge_queue::gh::actions_io::Io;
use merge_queue::gh::commands_io::Commands;
use queue_settings::{ActionSpec, Settings};

const LABEL: &str = "ready-to-merge";
const T_NOW: u64 = T0 + 500;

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

fn switches() -> Settings {
    Settings { commands: false, label: LABEL.into(), bot_name: "bot".into(), ..Settings::default() }
}

fn dir(name: &str) -> String {
    let d = format!("{}/rounds-{name}", env!("CARGO_TARGET_TMPDIR"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// main: root; PR 1 on `feat` has two commits on top of root (`c3` is its head).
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

fn queued_world() -> Shared {
    let w = world();
    {
        let mut g = lock(&w);
        g.prs.get_mut(&1).unwrap().labels.push(LABEL.into());
        g.touch(1);
    }
    w
}

fn asked_in(g: &World) -> usize {
    g.reads.iter().filter(|r| r.as_str() == "/graphql").count()
}

fn requests(w: &Shared) -> usize {
    lock(w).n
}

thread_local! {
    /// The token's login cannot be read (an app's installation token).
    static NO_LOGIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn commands(w: &Shared) -> Commands {
    let login = if NO_LOGIN.with(|n| n.get()) { "" } else { "bot" };
    Commands::with_fake(login, "o/r", true, LABEL, fake_for(w))
}

fn pass(c: &mut Commands, set: &Settings, d: &str) -> Vec<String> {
    c.pass(set, &[], &["o/r".to_string()], "t", d, true, &rfc(T_NOW), &rfc(T_NOW - 86400))
}

fn settle(c: &mut Commands, set: &Settings, d: &str, rounds: usize) {
    for _ in 0..rounds {
        c.skew(100_000);
        let said = pass(c, set, d);
        if std::env::var("DEBUG_ROUNDS").is_ok() {
            eprintln!("settle: {said:?}");
        }
    }
}

fn bodies(g: &World, pr: u64, has: &str) -> usize {
    g.comment_bodies(pr).iter().filter(|b| b.contains(has)).count()
}

// ---- 1. a fork's author -------------------------------------------------------------------

#[test]
fn a_fork_author_may_run_the_commands_the_settings_give_and_no_others() {
    let w = world();
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        let m = g.mk(&[&root], &[("m.txt", "1")], &[], "main moves");
        g.branch("main", &m);
        {
            let p = g.prs.get_mut(&1).unwrap();
            p.fork = true;
            p.maintainer = true;
        }
        g.branch("feat2", &root);
        g.open_pr(2, "feat2", "main", "carol");
        let p = g.prs.get_mut(&2).unwrap();
        p.fork = true;
        p.maintainer = false;
    }
    let (d, set) = (dir("fork"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.comment(1, "carol", "@bot update");
        g.comment(1, "carol", "@bot queue");
        g.comment(2, "carol", "@bot update");
        g.comment(1, "mallory", "@bot update");
    }
    pass(&mut c, &set, &d);
    let g = lock(&w);
    assert_eq!(g.did("pulls/1/update-branch"), 1, "the author of a fork's pull request updates it: {:?}", g.writes);
    assert!(g.labels(1).is_empty(), "and may not queue it");
    assert_eq!(bodies(&g, 1, "**update**"), 0, "a plain success is a reaction, not a comment: {:?}", g.comment_bodies(1));
    assert_eq!(g.did("pulls/2/update-branch"), 0);
    assert!(g.comment_bodies(2).iter().any(|b| b.contains("maintainers")), "a fork that does not let maintainers edit is said so: {:?}", g.comment_bodies(2));
    assert_eq!(g.did("reactions"), 2, "the two updates were thumbed up; queue and mallory got nothing");
}

// ---- 2. one effect, whatever fails or stops ------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// The request fails before it is applied.
    Before,
    /// It is applied and the answer is lost.
    Lost,
    /// The process stops right after the request: the disk is what it was then.
    Crash,
}

type Make = dyn Fn() -> (Shared, Settings);

fn scene(name: &str, make: &Make, event: &dyn Fn(&Shared), fault: Option<(Fault, usize)>) -> (Shared, usize) {
    let (w, set) = make();
    let d = dir(name);
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    event(&w);
    let base = requests(&w);
    let (snap, live) = (format!("{d}/snapshot.json"), format!("{d}/commands/o_r.json"));
    match fault {
        Some((Fault::Before, k)) => lock(&w).fail = Some((base + k, false)),
        Some((Fault::Lost, k)) => lock(&w).fail = Some((base + k, true)),
        Some((Fault::Crash, k)) => {
            let (s, l) = (snap.clone(), live.clone());
            lock(&w).hook = Some((base + k + 1, Box::new(move |g: &mut World| {
                let _ = std::fs::copy(&l, &s);
                g.dead = true;
            })));
        }
        None => {}
    }
    let said = pass(&mut c, &set, &d);
    if std::env::var("DEBUG_ROUNDS").is_ok() {
        eprintln!("{name} {fault:?}: {said:?}");
    }
    let used = requests(&w) - base;
    // A crash that comes after the last request of the pass is no crash of this pass.
    lock(&w).hook = None;
    if let Some((Fault::Crash, _)) = fault {
        if std::path::Path::new(&snap).exists() {
            std::fs::copy(&snap, &live).unwrap();
        }
        lock(&w).dead = false;
        c = commands(&w);
    }
    settle(&mut c, &set, &d, 6);
    (w, used)
}

fn sweep(name: &str, make: &Make, event: &dyn Fn(&Shared), check: &dyn Fn(&World, Option<(Fault, usize)>)) {
    let (w, n) = scene(name, make, event, None);
    check(&lock(&w), None);
    assert!(n > 0);
    for k in 1..=n {
        for f in [Fault::Before, Fault::Lost, Fault::Crash] {
            let (w, _) = scene(name, make, event, Some((f, k)));
            check(&lock(&w), Some((f, k)));
        }
    }
}

fn moves_the_base_and_conflicts(w: &Shared) {
    let mut g = lock(w);
    let root = g.refs["main"].clone();
    let m = g.mk(&[&root], &[("a.txt", "other")], &[], "base moves");
    g.branch("main", &m);
    g.prs.get_mut(&1).unwrap().mergeable = Some(false);
    // The pull request shows up in the list of what changed, so the pass that follows sees it at once.
    g.touch(1);
}

#[test]
fn a_comment_is_posted_once_whatever_request_fails_and_wherever_the_process_stops() {
    sweep(
        "comment",
        &|| (queued_world(), Settings { comment_on_conflict: "This conflicts.".into(), ..switches() }),
        &moves_the_base_and_conflicts,
        &|g, at| assert_eq!(bodies(g, 1, "This conflicts"), 1, "{at:?}: {:?}", g.comment_bodies(1)),
    );
}

#[test]
fn a_comment_is_posted_once_when_the_login_of_the_token_cannot_be_read() {
    NO_LOGIN.with(|n| n.set(true));
    sweep(
        "comment-nologin",
        &|| (queued_world(), Settings { comment_on_conflict: "This conflicts.".into(), ..switches() }),
        &moves_the_base_and_conflicts,
        &|g, at| assert_eq!(bodies(g, 1, "This conflicts"), 1, "{at:?}: {:?}", g.comment_bodies(1)),
    );
}

#[test]
fn reviewers_are_asked_for_once_whatever_request_fails_and_wherever_the_process_stops() {
    sweep(
        "reviewers",
        &|| (world(), Settings { review_users: vec!["alice".into()], ..switches() }),
        &|w| {
            let mut g = lock(w);
            let root = g.refs["main"].clone();
            g.branch("b2", &root);
            g.open_pr(2, "b2", "main", "dave");
        },
        &|g, at| {
            assert_eq!(g.prs[&2].requested, vec!["alice".to_string()], "{at:?}");
            assert_eq!(g.did("pulls/2/requested_reviewers"), 1, "{at:?}");
        },
    );
}

#[test]
fn a_dispatch_is_sent_at_most_once_and_exactly_once_when_nothing_went_wrong_before_it() {
    sweep(
        "dispatch",
        &|| (queued_world(), Settings { dispatch_on_landing: "ci.yml".into(), ..switches() }),
        &|w| lock(w).merge(1),
        &|g, at| {
            assert!(g.dispatches.len() <= 1, "{at:?}: sent {} times", g.dispatches.len());
            if matches!(at, None | Some((Fault::Lost, _))) {
                assert_eq!(g.dispatches.len(), 1, "{at:?}: it was sent");
            }
        },
    );
}

#[test]
fn the_report_comment_is_one_comment_whatever_request_fails_and_wherever_the_process_stops() {
    sweep(
        "report",
        &|| (queued_world(), Settings { land_add: vec!["landed".into()], delete_head_after_landing: true, ..switches() }),
        &|w| lock(w).merge(1),
        &|g, at| {
            assert_eq!(bodies(g, 1, "ci-pool:switches"), 1, "{at:?}: {:?}", g.comment_bodies(1));
            assert!(g.labels(1).contains(&"landed".to_string()) && !g.refs.contains_key("feat"), "{at:?}: the landing was done");
        },
    );
}

#[test]
fn what_is_done_is_not_looked_at_again_while_the_rest_is_still_owed() {
    let w = queued_world();
    let set = Settings { comment_on_conflict: "This conflicts.".into(), draft_on_conflict: true, ..switches() };
    let d = dir("owed-done");
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    moves_the_base_and_conflicts(&w);
    lock(&w).graphql_error = true;
    settle(&mut c, &set, &d, 4);
    let g = lock(&w);
    assert_eq!(bodies(&g, 1, "This conflicts"), 1);
    let listed = g.log.iter().filter(|(m, p)| m == "GET" && p.contains("/issues/1/comments")).count();
    assert_eq!(listed, 0, "the first try posts without looking; later rounds skip what is done");
    assert!(g.writes.iter().filter(|w| w.contains("/graphql")).count() >= 2, "the draft is still tried");
}

// ---- 3. commands are owed work; the minute's writes; a rate limit ---------------------------

#[test]
fn a_command_whose_action_keeps_failing_is_tried_again_then_given_up_and_said_once() {
    let w = world();
    let (d, set) = (dir("cmd-gaveup"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.comment(1, "alice", "@bot queue");
        g.fail_all = Some("/issues/1/labels".into());
    }
    pass(&mut c, &set, &d);
    assert_eq!(bodies(&lock(&w), 1, "**queue**"), 0, "nothing is said while it is still tried");
    settle(&mut c, &set, &d, 8);
    let g = lock(&w);
    assert_eq!(bodies(&g, 1, "could not be run after 5 tries"), 1, "said once: {:?}", g.comment_bodies(1));
    let tries = g.writes.iter().filter(|w| w.contains("/issues/1/labels")).count();
    assert_eq!(tries, 5, "five tries, then no more");
    drop(g);
    assert!(merge_queue::switches_gave_up(&d).iter().any(|l| l.contains("queue") && l.contains("5 tries")), "{:?}", merge_queue::switches_gave_up(&d));
}

#[test]
fn writes_beyond_the_minute_are_kept_and_written_in_order_on_later_passes() {
    let w = world();
    let (d, set) = (dir("budget"), Settings { writes_per_minute: 4, ..settings() });
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        for _ in 0..5 {
            g.comment(1, "alice", "@bot refresh");
        }
        g.applied.clear();
    }
    let content = |g: &World| g.applied.iter().filter(|w| w.contains("/comments") || w.contains("/reactions")).count();
    pass(&mut c, &set, &d);
    assert_eq!(content(&lock(&w)), 2, "the acknowledgements have half of the four in the minute");
    pass(&mut c, &set, &d);
    assert_eq!(content(&lock(&w)), 2, "none more within the same minute");
    for _ in 0..8 {
        c.skew(61);
        pass(&mut c, &set, &d);
    }
    let g = lock(&w);
    assert_eq!(g.did("/reactions"), 5, "nothing was lost");
    assert_eq!(g.reactions.iter().map(|r| r.0).collect::<std::collections::BTreeSet<_>>().len(), 5, "one for each comment: {:?}", g.reactions);
}

#[test]
fn a_rate_limit_answer_stops_writes_until_the_time_it_names_and_loses_nothing() {
    let w = world();
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        for n in 2..=4 {
            g.branch(&format!("b{n}"), &root);
            g.open_pr(n, &format!("b{n}"), "main", "x");
        }
    }
    let (d, set) = (dir("limit"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        for n in 1..=4 {
            g.comment(n, "alice", "@bot queue");
        }
        g.limit_on = Some(("/issues/2/labels".into(), 120));
        g.writes.clear();
    }
    pass(&mut c, &set, &d);
    let sent_at_limit = lock(&w).writes.len();
    assert!(lock(&w).labels(1).contains(&LABEL.to_string()) && lock(&w).labels(2).is_empty());
    assert_eq!(lock(&w).writes.last().map(String::as_str), Some("POST /repos/o/r/issues/2/labels"), "the last write sent was the one that was refused");
    pass(&mut c, &set, &d);
    assert_eq!(lock(&w).writes.len(), sent_at_limit, "nothing is sent while GitHub asked for a pause");
    c.skew(130);
    pass(&mut c, &set, &d);
    c.skew(130);
    pass(&mut c, &set, &d);
    let g = lock(&w);
    for n in 1..=4 {
        assert!(g.labels(n).contains(&LABEL.to_string()), "#{n} was queued in the end");
    }
    assert_eq!(g.reactions.iter().filter(|r| r.1 == "+1").count(), 4, "each was answered once: {:?}", g.reactions);
    drop(g);
    assert!(merge_queue::switches_gave_up(&d).is_empty(), "a pause costs no try");
}

#[test]
fn a_command_on_an_issue_that_is_not_a_pull_request_is_ignored_without_a_word_or_a_retry() {
    let w = world();
    let (d, set) = (dir("issue"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.comment(9, "alice", "@bot queue");
        g.writes.clear();
        g.reads.clear();
    }
    c.skew(100_000);
    pass(&mut c, &set, &d);
    let asked = |w: &Shared| lock(w).reads.iter().filter(|r| r.as_str() == "/graphql").count();
    let after_first = asked(&w);
    assert!(after_first >= 1, "the number was asked for");
    for _ in 0..2 {
        c.skew(100_000);
        pass(&mut c, &set, &d);
    }
    let g = lock(&w);
    assert!(g.writes.is_empty(), "no reply, no reaction: {:?}", g.writes);
    assert_eq!(asked_in(&g), after_first, "read once, then dropped: {:?}", g.reads);
}

#[test]
fn a_hundred_commands_in_one_pass_cost_what_they_need_and_the_answers_wait_their_turn() {
    let w = world();
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        for n in 2..=100 {
            g.branch(&format!("b{n}"), &root);
            g.open_pr(n, &format!("b{n}"), "main", "x");
        }
    }
    let (d, set) = (dir("hundred"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        for n in 1..=100 {
            g.perms.insert(format!("user{n}"), "write".into());
            g.comment(n, &format!("user{n}"), "@bot queue");
        }
        g.writes.clear();
        g.reads.clear();
        g.applied.clear();
    }
    let mut per_pass = Vec::new();
    for round in 0..40 {
        let before = lock(&w).applied.len();
        if round > 0 {
            c.skew(61);
        }
        let said = pass(&mut c, &set, &d);
        if std::env::var("DEBUG_ROUNDS").is_ok() {
            eprintln!("round {round}: {} said", said.len());
        }
        per_pass.push(lock(&w).applied.len() - before);
    }
    let g = lock(&w);
    eprintln!("100 commands in one pass, writes by minute: {per_pass:?}; {} reads in all", g.reads.len());
    assert!(per_pass.iter().all(|n| *n <= 20), "never more than 20 a minute: {per_pass:?}");
    assert_eq!(g.did("/labels"), 100);
    assert_eq!(g.did("/reactions"), 100);
    assert_eq!(g.reactions.iter().filter(|r| r.1 == "+1").count(), 100, "every command got its reaction");
}

// ---- 4. trees --------------------------------------------------------------------------------

#[test]
fn a_mode_a_blob_or_a_cut_tree_makes_a_different_change_whatever_the_patch_looks_like() {
    let w = world();
    let (chmod, same) = {
        let mut g = lock(&w);
        (g.mk(&["c3"], &[("a.txt", "2\u{1}x")], &[], "chmod"), g.mk(&["c3"], &[("a.txt", "2")], &[], "touch"))
    };
    let mut i = io(&w);
    assert!(i.same_change("main", "c3", &same), "the same tree is the same change");
    assert!(!i.same_change("main", "c3", &chmod), "the same lines with another mode is not");
    lock(&w).truncated = true;
    assert!(!i.same_change("main", "c3", &same), "a tree GitHub cut short is not told");
}

#[test]
fn an_approval_goes_when_only_the_mode_of_a_changed_file_moved() {
    let w = world();
    let chmod = lock(&w).mk(&["c3"], &[("a.txt", "2\u{1}x")], &[], "chmod");
    {
        let mut g = lock(&w);
        g.reviews.insert(1, vec![(10, "alice".into(), "APPROVED".into(), "c3".into())]);
        g.move_head(1, &chmod);
    }
    let mut i = io(&w);
    let f = { i.r.shared().begin_pass(); i.facts_full(1).unwrap() };
    let (ok, said) = i.act_result(&spec("dismiss_reviews"), &f).pair();
    assert!(ok, "{said}");
    assert_eq!(lock(&w).reviews[&1][0].2, "DISMISSED");
}

// ---- 5. the squash's backup ref ---------------------------------------------------------------

#[test]
fn the_ref_that_keeps_a_squashed_head_is_removed_after_thirty_days() {
    let w = world();
    let (d, set) = (dir("backup"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot squash");
    pass(&mut c, &set, &d);
    assert!(lock(&w).hidden.contains_key("refs/ci-pool/squashed/1/c3"));
    assert!(lock(&w).comment_bodies(1).iter().any(|b| b.contains("refs/ci-pool/squashed/1/c3")), "the reply names it");
    c.skew(29 * 86400);
    pass(&mut c, &set, &d);
    assert!(lock(&w).hidden.contains_key("refs/ci-pool/squashed/1/c3"), "kept for 30 days");
    c.skew(2 * 86400);
    pass(&mut c, &set, &d);
    assert!(lock(&w).hidden.is_empty(), "removed after 30 days");
}

// ---- 6. a pull request that panics ---------------------------------------------------------------

#[test]
fn a_pull_request_that_panics_is_skipped_at_that_head_said_once_and_the_others_go_on() {
    let w = queued_world();
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        g.branch("b2", &root);
        g.open_pr(2, "b2", "main", "x");
        g.prs.get_mut(&2).unwrap().labels.push(LABEL.into());
        g.touch(2);
    }
    let set = Settings { land_add: vec!["landed".into()], ..switches() };
    let d = dir("poison");
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.merge(1);
        g.merge(2);
        g.panic_at = Some("/pulls/1".into());
    }
    let said = pass(&mut c, &set, &d);
    assert!(said.iter().any(|l| l.contains("#1") && l.contains("error")), "said: {said:?}");
    assert!(lock(&w).labels(2).contains(&"landed".to_string()), "the other pull request went on");
    let before = lock(&w).reads.iter().filter(|r| r.contains("/pulls/1")).count();
    let mut again = Vec::new();
    for _ in 0..3 {
        c.skew(100_000);
        again.extend(pass(&mut c, &set, &d));
    }
    assert!(again.iter().all(|l| !l.contains("stopped on an error")), "said once: {again:?}");
    assert_eq!(lock(&w).reads.iter().filter(|r| r.contains("/pulls/1")).count(), before, "not read again");
    assert!(merge_queue::switches_gave_up(&d).iter().any(|l| l.contains("#1")), "doctor says it");
}

#[test]
fn a_pull_request_that_panics_while_it_is_looked_at_does_not_stop_the_cursor() {
    let w = queued_world();
    let set = Settings { comment_on_conflict: "x".into(), ..switches() };
    let d = dir("poison-look");
    let mut c = commands(&w);
    lock(&w).panic_at = Some("/pulls/1".into());
    let said = pass(&mut c, &set, &d);
    assert!(said.iter().any(|l| l.contains("#1") && l.contains("error")), "{said:?}");
    lock(&w).panic_at = None;
    let reads = lock(&w).reads.len();
    let again = pass(&mut c, &set, &d);
    assert!(again.iter().all(|l| !l.contains("error")), "{again:?}");
    assert_eq!(lock(&w).reads.len() - reads, 1, "an unchanged pass again: the cursor moved");
}

// ---- 7. the permission is read fresh for what writes -------------------------------------------

#[test]
fn what_writes_to_a_branch_reads_the_permission_fresh_and_the_rest_may_use_the_cache() {
    let w = world();
    let (d, set) = (dir("fresh"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let lookups = |w: &Shared| lock(w).reads.iter().filter(|r| r.contains("collaborators/alice")).count();
    lock(&w).comment(1, "alice", "@bot refresh");
    lock(&w).comment(1, "alice", "@bot refresh");
    pass(&mut c, &set, &d);
    assert_eq!(lookups(&w), 1, "refresh may use what was read a moment ago");
    c.skew(40);
    lock(&w).comment(1, "alice", "@bot refresh");
    pass(&mut c, &set, &d);
    assert_eq!(lookups(&w), 2, "ten minutes is enough to accept refresh, but it is run on a permission read in its own pass");
    c.skew(40);
    lock(&w).comment(1, "alice", "@bot queue");
    pass(&mut c, &set, &d);
    assert_eq!(lookups(&w), 3, "queue reads it again: the last one is older than 30 seconds");
}

// ---- 8. copy of a fork --------------------------------------------------------------------------

#[test]
fn copy_of_a_fork_pull_request_is_refused_unless_a_setting_allows_it() {
    let make = || {
        let w = world();
        {
            let mut g = lock(&w);
            let root = g.refs["main"].clone();
            g.branch("rel", &root);
            g.prs.get_mut(&1).unwrap().fork = true;
        }
        w
    };
    let w = make();
    let (d, set) = (dir("copy-fork"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot copy rel");
    pass(&mut c, &set, &d);
    let g = lock(&w);
    assert!(g.refs.keys().all(|k| !k.starts_with("ci-pool/")), "no branch was made");
    assert!(g.comment_bodies(1).iter().any(|b| b.contains("fork") && b.contains("copy_fork_pull_requests")), "{:?}", g.comment_bodies(1));
    drop(g);
    let w = make();
    let (d, set) = (dir("copy-fork-on"), Settings { copy_fork_pull_requests: true, ..settings() });
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot copy rel");
    pass(&mut c, &set, &d);
    assert!(lock(&w).refs.keys().any(|k| k.starts_with("ci-pool/copy/rel")), "the setting allows it");
}

// ---- 9. the bot's own comment bumps the pull request ---------------------------------------------

#[test]
fn a_reply_bumps_the_pull_request_and_costs_one_more_look_that_answers_nothing() {
    let w = world();
    let (d, set) = (dir("bump"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot frobnicate");
    let t = lock(&w).prs[&1].updated;
    pass(&mut c, &set, &d);
    assert!(lock(&w).prs[&1].updated > t, "the reply is a change to the pull request, as on GitHub");
    let w0 = lock(&w).writes.len();
    let r0 = requests(&w);
    pass(&mut c, &set, &d);
    let second = requests(&w) - r0;
    assert_eq!(lock(&w).writes.len(), w0, "the second look answers nothing");
    let r1 = requests(&w);
    pass(&mut c, &set, &d);
    eprintln!("after a reply: the next pass costs {second} requests, the one after {}", requests(&w) - r1);
    assert_eq!(requests(&w) - r1, 2, "and then it is quiet");
    assert!(second <= 4, "{second}");
}
