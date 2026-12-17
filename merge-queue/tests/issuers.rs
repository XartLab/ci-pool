//! Who gave a command, and whether it is still theirs to give when it runs: an edited comment is
//! never a command, only the queue's own account is a bot, a fork's author runs only the listed
//! commands, and a command that waited is judged again, in full, when it is run.
mod fake_github;

use fake_github::*;
use merge_queue::gh::commands_io::Commands;
use queue_settings::Settings;

const LABEL: &str = "ready-to-merge";
const T_NOW: u64 = T0 + 500;

fn settings() -> Settings {
    Settings { commands: true, label: LABEL.into(), bot_name: "bot".into(), commands_permission: "write".into(), ..Settings::default() }
}

fn dir(name: &str) -> String {
    let d = format!("{}/issuers-{name}", env!("CARGO_TARGET_TMPDIR"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// main: root; PR 1 on `feat` (by carol) has two commits on top of root; branch `rel`.
fn world() -> Shared {
    let w = shared();
    {
        let mut g = lock(&w);
        let root = g.mk(&[], &[("a.txt", "1"), ("b.txt", "1")], &[], "root");
        g.branch("main", &root);
        g.branch("rel", &root);
        let f1 = g.mk(&[&root], &[("a.txt", "2")], &[], "one");
        let f2 = g.mk(&[&f1], &[("c.txt", "3")], &[], "two");
        g.branch("feat", &f2);
        g.open_pr(1, "feat", "main", "carol");
    }
    w
}

fn commands(w: &Shared) -> Commands {
    Commands::with_fake("bot", "o/r", true, LABEL, fake_for(w))
}

fn pass(c: &mut Commands, set: &Settings, d: &str) -> Vec<String> {
    c.pass(set, &[], &["o/r".to_string()], "t", d, true, &rfc(T_NOW), &rfc(T_NOW - 86400))
}

/// A settings value whose action budget is empty: a command is accepted and kept, not run.
fn held(set: &Settings) -> Settings {
    Settings { writes_per_minute: 0, ..set.clone() }
}

#[test]
fn a_comment_edited_into_a_command_is_never_obeyed() {
    let w = world();
    let (d, set) = (dir("edited"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let id = lock(&w).comment(1, "alice", "thanks");
    lock(&w).edit_comment(id, "@bot queue");
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    let g = lock(&w);
    assert!(g.labels(1).is_empty(), "an edited comment queued the pull request: {:?}", g.labels(1));
    assert!(g.comment_bodies(1).iter().any(|b| b.contains("edited")), "the author is told once: {:?}", g.comment_bodies(1));
    assert_eq!(g.comment_bodies(1).iter().filter(|b| b.contains("edited")).count(), 1, "said once");
}

#[test]
fn a_bot_that_is_not_the_queue_cannot_give_commands_even_where_anyone_may() {
    let w = world();
    let (d, mut set) = (dir("bot"), settings());
    set.command_permissions.insert("queue".into(), "anyone".into());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).bots.insert("other-app[bot]".into());
    lock(&w).comment(1, "other-app[bot]", "@bot queue");
    lock(&w).writes.clear();
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    let g = lock(&w);
    assert!(g.labels(1).is_empty(), "another app queued the pull request");
    assert!(g.writes.is_empty(), "and was answered: {:?}", g.writes);
}

#[test]
fn a_fork_author_runs_only_the_listed_commands_whatever_their_permission() {
    let w = world();
    // alice may write here and wrote this pull request from her own fork.
    {
        let mut g = lock(&w);
        let p = g.prs.get_mut(&1).unwrap();
        p.author = "alice".into();
        p.fork = true;
    }
    let (d, set) = (dir("fork"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot queue");
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    let g = lock(&w);
    assert!(g.labels(1).is_empty(), "`queue` is not in the fork author's list: {:?}", g.labels(1));
    assert!(g.comment_bodies(1).iter().any(|b| b.contains("fork")), "said why: {:?}", g.comment_bodies(1));
}

#[test]
fn a_command_that_waited_is_run_only_if_its_author_may_still_give_it() {
    let w = world();
    let (d, set) = (dir("revoked"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot queue");
    pass(&mut c, &held(&set), &d);
    assert!(lock(&w).labels(1).is_empty(), "kept, not run");
    lock(&w).perms.insert("alice".into(), "read".into());
    c.skew(4000);
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    assert!(lock(&w).labels(1).is_empty(), "alice lost her access before it ran: {:?}", lock(&w).labels(1));
}

#[test]
fn a_command_whose_permission_cannot_be_read_when_it_runs_is_not_run() {
    let w = world();
    let (d, set) = (dir("unread"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot queue");
    pass(&mut c, &held(&set), &d);
    lock(&w).fail_reads = Some("collaborators".into());
    c.skew(4000);
    pass(&mut c, &set, &d);
    lock(&w).fail_reads = None;
    pass(&mut c, &set, &d);
    assert!(lock(&w).labels(1).is_empty(), "queued although who gave it could not be checked");
}

#[test]
fn a_command_that_waited_does_not_act_on_a_replacement_head() {
    let w = world();
    let (d, set) = (dir("head"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot queue");
    pass(&mut c, &held(&set), &d);
    lock(&w).push(1, &[("evil.txt", "x")], "replacement");
    c.skew(4000);
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    let g = lock(&w);
    assert!(g.labels(1).is_empty(), "the command was written against another head: {:?}", g.labels(1));
    assert!(g.comment_bodies(1).iter().any(|b| b.contains("changed")), "said once: {:?}", g.comment_bodies(1));
}

#[test]
fn a_stop_does_not_wait_for_the_head_it_was_written_against() {
    let w = world();
    let (d, set) = (dir("stop"), settings());
    lock(&w).prs.get_mut(&1).unwrap().labels.push(LABEL.into());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot dequeue");
    pass(&mut c, &held(&set), &d);
    lock(&w).push(1, &[("more.txt", "x")], "another push");
    c.skew(4000);
    pass(&mut c, &set, &d);
    assert!(lock(&w).labels(1).is_empty(), "the stop was obeyed");
}

#[test]
fn a_command_that_waited_is_not_run_after_its_comment_was_edited_or_withdrawn() {
    for withdraw in [false, true] {
        let w = world();
        let (d, set) = (dir("late-edit"), settings());
        let mut c = commands(&w);
        pass(&mut c, &set, &d);
        let id = lock(&w).comment(1, "alice", "@bot queue");
        pass(&mut c, &held(&set), &d);
        if withdraw {
            lock(&w).comments.retain(|x| x.0 != id);
        } else {
            lock(&w).edit_comment(id, "@bot queue please");
        }
        c.skew(4000);
        pass(&mut c, &set, &d);
        pass(&mut c, &set, &d);
        assert!(lock(&w).labels(1).is_empty(), "withdraw={withdraw}: run although the comment is not what was accepted");
    }
}

#[test]
fn a_backport_waiting_for_the_merge_is_judged_again_when_the_pull_request_merges() {
    let w = world();
    let (d, set) = (dir("backport"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot backport rel");
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    assert!(lock(&w).comment_bodies(1).iter().any(|b| b.contains("waits")), "kept for the merge");
    lock(&w).perms.insert("alice".into(), "read".into());
    c.skew(4000);
    lock(&w).merge(1);
    for _ in 0..3 {
        pass(&mut c, &set, &d);
    }
    let g = lock(&w);
    assert!(!g.prs.values().any(|p| p.head_ref.starts_with("ci-pool/bp/rel")), "backported for someone who lost their access");
}
