//! What is sent is sent only after the record that makes a repeat harmless is on disk: when the
//! save fails nothing is sent, and a look that fails (to see whether an earlier try went through)
//! is an error, never "nothing there".
mod fake_github;

use fake_github::*;
use merge_queue::gh::commands_io::Commands;
use queue_settings::Settings;

const LABEL: &str = "ready-to-merge";
const T_NOW: u64 = T0 + 500;

fn dir(name: &str) -> String {
    let d = format!("{}/saves-{name}", env!("CARGO_TARGET_TMPDIR"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn world() -> Shared {
    let w = shared();
    {
        let mut g = lock(&w);
        let root = g.mk(&[], &[("a.txt", "1")], &[], "root");
        g.branch("main", &root);
        let f = g.mk(&[&root], &[("a.txt", "2")], &[], "one");
        g.branch("feat", &f);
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

/// The queue's own replies on pull request 1.
fn ours(g: &World) -> usize {
    g.comment_bodies(1).iter().filter(|b| b.contains("ci-pool:reply")).count()
}

/// Every save of the commands' memory fails from now on (its temporary file cannot be made).
fn break_saves(d: &str) {
    std::fs::create_dir_all(format!("{d}/commands/o_r.json.tmp")).unwrap();
}

fn mend_saves(d: &str) {
    std::fs::remove_dir_all(format!("{d}/commands/o_r.json.tmp")).unwrap();
}

#[test]
fn a_dispatch_is_not_sent_when_the_mark_that_it_was_sent_cannot_be_saved() {
    let w = world();
    lock(&w).prs.get_mut(&1).unwrap().labels.push(LABEL.into());
    lock(&w).touch(1);
    let d = dir("dispatch");
    let set = Settings { commands: false, label: LABEL.into(), bot_name: "bot".into(), dispatch_on_landing: queue_settings::Dispatch::File("land.yml".into()), ..Settings::default() };
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).merge(1);
    break_saves(&d);
    for _ in 0..2 {
        c.skew(100_000);
        pass(&mut c, &set, &d);
    }
    assert!(lock(&w).dispatches.is_empty(), "sent although the record of it could not be written: {:?}", lock(&w).dispatches);
    mend_saves(&d);
    for _ in 0..3 {
        c.skew(100_000);
        pass(&mut c, &set, &d);
    }
    assert_eq!(lock(&w).dispatches, ["land.yml"], "sent once when it can be recorded");
}

#[test]
fn an_answer_is_not_written_when_the_mark_that_it_is_being_written_cannot_be_saved() {
    let w = world();
    let d = dir("answer");
    let set = Settings { commands: true, label: LABEL.into(), bot_name: "bot".into(), commands_permission: "write".into(), ..Settings::default() };
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let id = lock(&w).comment(1, "alice", "@bot nonsense");
    // The answer is owed and kept, the budget has no room for it yet.
    pass(&mut c, &Settings { writes_per_minute: 0, ..set.clone() }, &d);
    {
        let g = lock(&w);
        assert_eq!(g.reactions.len() + ours(&g), 0, "nothing was written yet");
    }
    break_saves(&d);
    for _ in 0..2 {
        pass(&mut c, &set, &d);
    }
    {
        let g = lock(&w);
        assert!(g.reactions.is_empty() && ours(&g) == 0, "written although its mark could not be saved: {:?} {:?}", g.reactions, g.comment_bodies(1));
    }
    mend_saves(&d);
    for _ in 0..2 {
        pass(&mut c, &set, &d);
    }
    let g = lock(&w);
    assert_eq!(g.reactions.iter().filter(|r| r.0 == id).count(), 1, "{:?}", g.reactions);
    assert_eq!(ours(&g), 1, "{:?}", g.comment_bodies(1));
}

#[test]
fn a_report_is_not_posted_again_when_the_look_for_the_earlier_one_fails() {
    let w = world();
    lock(&w).prs.get_mut(&1).unwrap().labels.push(LABEL.into());
    lock(&w).touch(1);
    let d = dir("report");
    let set = Settings { commands: false, label: LABEL.into(), bot_name: "bot".into(), dispatch_on_landing: queue_settings::Dispatch::File("land.yml".into()), ..Settings::default() };
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).merge(1);
    // The first post fails; it is marked as possibly sent.
    lock(&w).fail_all = Some("/issues/1/comments".into());
    c.skew(100_000);
    pass(&mut c, &set, &d);
    lock(&w).fail_all = None;
    // Now the look for it fails: that is an error, not an empty list.
    lock(&w).fail_reads = Some("/comments?since".into());
    for _ in 0..2 {
        c.skew(100_000);
        pass(&mut c, &set, &d);
    }
    let posted = |g: &World| g.comment_bodies(1).iter().filter(|b| b.contains("ci-pool:switches")).count();
    assert_eq!(posted(&lock(&w)), 0, "posted without knowing whether the earlier one is there");
    lock(&w).fail_reads = None;
    for _ in 0..2 {
        c.skew(100_000);
        pass(&mut c, &set, &d);
    }
    assert_eq!(posted(&lock(&w)), 1, "one report in the end");
}

/// The comment `@bot queue` is given; the pass has the stop right after the request `stop` (the
/// disk is what it was then). Returns the world, the directory, and the number of requests of an
/// undisturbed pass, and the number of the label request in it.
fn queued_then_stopped(stop: Option<usize>) -> (Shared, String, usize, usize) {
    let w = world();
    let (d, set) = (dir("intent"), Settings { commands: true, label: LABEL.into(), bot_name: "bot".into(), commands_permission: "write".into(), ..Settings::default() });
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot queue");
    let (n0, log0) = {
        let g = lock(&w);
        (g.n, g.log.len())
    };
    let (snap, live) = (format!("{d}/snapshot.json"), format!("{d}/commands/o_r.json"));
    if let Some(k) = stop {
        let (s, l) = (snap.clone(), live.clone());
        lock(&w).after = Some((n0 + k, Box::new(move |g: &mut World| {
            let _ = std::fs::copy(&l, &s);
            g.dead = true;
        })));
    }
    pass(&mut c, &set, &d);
    let (used, label_at) = {
        let g = lock(&w);
        (g.n - n0, g.log[log0..].iter().position(|(m, p)| m == "POST" && p.contains("/issues/1/labels")).map_or(0, |i| i + 1))
    };
    lock(&w).after = None;
    if stop.is_some() {
        if std::path::Path::new(&snap).exists() {
            std::fs::copy(&snap, &live).unwrap();
        }
        lock(&w).dead = false;
        // A maintainer takes the label off again while the queue is down.
        lock(&w).prs.get_mut(&1).unwrap().labels.clear();
        lock(&w).touch(1);
        let mut c = commands(&w);
        for _ in 0..4 {
            c.skew(4000);
            pass(&mut c, &set, &d);
        }
    }
    (w, d, used, label_at)
}

#[test]
fn a_queue_command_that_was_started_is_not_run_again_after_a_restart_even_when_its_effect_was_undone() {
    let (_, _, used, label_at) = queued_then_stopped(None);
    assert!(label_at > 0 && label_at <= used, "the label request is part of the pass: {label_at} of {used}");
    let (w, _, _, _) = queued_then_stopped(Some(label_at));
    let g = lock(&w);
    assert!(g.labels(1).is_empty(), "the maintainer's removal was undone by a second run: {:?}", g.labels(1));
    assert_eq!(g.applied.iter().filter(|a| a.contains("/issues/1/labels")).count(), 1, "one label request in all: {:?}", g.applied);
}

#[test]
fn a_label_command_sends_nothing_when_the_record_that_it_started_cannot_be_saved() {
    let w = world();
    let (d, set) = (dir("nostart"), Settings { commands: true, label: LABEL.into(), bot_name: "bot".into(), commands_permission: "write".into(), ..Settings::default() });
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot queue");
    pass(&mut c, &Settings { writes_per_minute: 0, ..set.clone() }, &d);
    break_saves(&d);
    for _ in 0..2 {
        c.skew(4000);
        pass(&mut c, &set, &d);
    }
    assert!(lock(&w).labels(1).is_empty(), "the label went on without a record of it");
    mend_saves(&d);
    for _ in 0..3 {
        c.skew(4000);
        pass(&mut c, &set, &d);
    }
    assert_eq!(lock(&w).labels(1), vec![LABEL.to_string()], "queued once the record can be written");
}
