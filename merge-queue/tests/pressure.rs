//! Work that must not grow with what is asked: answers under pressure, backports kept for a merge,
//! small budgets, the limits inside one command and the opening of many pull requests at once.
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
    let d = format!("{}/pressure-{name}", env!("CARGO_TARGET_TMPDIR"));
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
        g.perms.insert("alice".into(), "write".into());
    }
    w
}

fn commands(w: &Shared) -> Commands {
    Commands::with_fake("bot", "o/r", true, LABEL, fake_for(w))
}

fn pass(c: &mut Commands, set: &Settings, d: &str) -> Vec<String> {
    c.pass(set, &[], &["o/r".to_string()], "t", d, true, &rfc(T_NOW), &rfc(T_NOW - 86400))
}

fn settle(c: &mut Commands, set: &Settings, d: &str, rounds: usize) {
    for _ in 0..rounds {
        c.skew(100_000);
        pass(c, set, d);
    }
}

fn bodies(g: &World, pr: u64, has: &str) -> usize {
    g.comment_bodies(pr).iter().filter(|b| b.contains(has)).count()
}

fn memory(d: &str) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(format!("{d}/commands/o_r.json")).unwrap_or_default()).unwrap_or_default()
}

// ---- 14. what a person is owed is never dropped ---------------------------------------------

#[test]
fn a_flood_of_malformed_commands_does_not_cost_a_stop_its_answers() {
    let (w, set, d) = (world(), Settings { commands_per_ten_minutes: 5000, ..settings() }, dir("flood-stop"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let stop = {
        let mut g = lock(&w);
        g.prs.get_mut(&1).unwrap().labels.push(LABEL.into());
        g.touch(1);
        for _ in 0..4000 {
            g.comment(1, "alice", "@bot queue extra");
        }
        g.comment(1, "alice", "@bot dequeue")
    };
    pass(&mut c, &set, &d);
    {
        let g = lock(&w);
        assert!(!g.labels(1).contains(&LABEL.to_string()), "the stop was obeyed");
        assert_eq!(bodies(&g, 1, "**dequeue**"), 1, "and its reply was written first, in the pass that obeyed it: {:?}", g.comment_bodies(1).len());
        assert!(g.reactions.iter().any(|r| r.0 == stop && r.1 == "+1"), "and its reaction");
    }
    let held = memory(&d)["outbox"].as_array().map_or(0, |o| o.len());
    assert!(held <= merge_queue::owed::OUTBOX_MAX + merge_queue::owed::OUTBOX_STOP_RESERVE, "{held} answers kept");
}

#[test]
fn every_malformed_comment_of_a_flood_is_answered_in_the_end() {
    let (w, set, d) = (world(), Settings { commands_per_ten_minutes: 5000, writes_per_minute: 2000, writes_per_hour: 100_000, ..settings() }, dir("flood-all"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    // More than half of `OUTBOX_MAX` comments, each owed a reaction and a reply: the answers outnumber the room.
    let flood = merge_queue::owed::OUTBOX_MAX / 2 + 100;
    for _ in 0..flood {
        lock(&w).comment(1, "alice", "@bot queue extra");
    }
    let t = std::time::Instant::now();
    for round in 0..600 {
        c.skew(100_000);
        pass(&mut c, &set, &d);
        if round == 4 {
            eprintln!("five passes: {:?}", t.elapsed());
        }
        if memory(&d)["outbox"].as_array().is_some_and(|o| o.is_empty()) && lock(&w).reactions.len() == flood {
            break;
        }
    }
    let g = lock(&w);
    assert_eq!(g.reactions.iter().filter(|r| r.1 == "-1").count(), flood, "every malformed comment got its thumbs-down");
    assert_eq!(bodies(&g, 1, "takes no argument"), flood, "and its words");
}

// ---- 16, 17. a backport asked before the merge is owed, bounded and seen --------------------

fn with_backport_branch(w: &Shared) {
    let mut g = lock(w);
    let root = g.refs["main"].clone();
    g.branch("rel", &root);
}

fn backport_branches(w: &Shared) -> usize {
    lock(w).prs.values().filter(|p| p.head_ref.starts_with("ci-pool/bp/rel")).count()
}

#[test]
fn a_backport_asked_before_the_merge_is_done_after_a_failure_and_a_restart_and_both_replies_are_written() {
    let (w, set, d) = (world(), settings(), dir("bp-durable"));
    with_backport_branch(&w);
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot backport rel");
    settle(&mut c, &set, &d, 3);
    assert!(lock(&w).comment_bodies(1).iter().any(|b| b.contains("waits")), "kept for the merge, and said");
    // The merge, and the first try meets a failure.
    {
        let mut g = lock(&w);
        g.merge(1);
        g.fail_all = Some("/git/trees".into());
    }
    settle(&mut c, &set, &d, 2);
    assert_eq!(backport_branches(&w), 0, "the failure stopped it");
    lock(&w).fail_all = None;
    // A restart: what is owed is on disk.
    let mut c = commands(&w);
    settle(&mut c, &set, &d, 8);
    let made = backport_branches(&w);
    let g = lock(&w);
    assert_eq!(made, 1, "done once: {:?}", g.comment_bodies(1));
    assert!(g.comment_bodies(1).iter().any(|b| b.contains("**backport**") && b.contains("opened #")), "and its result is written: {:?}", g.comment_bodies(1));
    assert!(g.comment_bodies(1).iter().any(|b| b.contains("waits")), "next to the first reply, which is not the result's marker");
}

#[test]
fn a_backport_asked_before_the_merge_is_done_after_a_limit() {
    let (w, set, d) = (world(), settings(), dir("bp-limit"));
    with_backport_branch(&w);
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot backport rel");
    settle(&mut c, &set, &d, 3);
    {
        let mut g = lock(&w);
        g.merge(1);
        g.limit_on = Some(("/git/trees".into(), 120));
    }
    settle(&mut c, &set, &d, 8);
    assert_eq!(backport_branches(&w), 1, "{:?}", lock(&w).comment_bodies(1));
}

#[test]
fn two_things_said_for_one_comment_are_two_answers_and_one_thing_said_twice_is_one() {
    let mut m = merge_queue::commands::Memory::default();
    m.say(1, "c7", "it waits");
    m.say(1, "c7", "it waits");
    m.say(1, "c7", "it was done");
    let keys: Vec<&str> = m.outbox.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert!(keys[0] != keys[1] && keys.iter().all(|k| k.starts_with("c7.")), "{keys:?}");
}

#[test]
fn what_waits_for_a_merge_is_bounded_per_pull_request_and_in_all_and_the_backlog_is_shown() {
    let per = merge_queue::owed::WAITING_PER_PR;
    let (w, set, d) = (world(), Settings { commands_per_ten_minutes: 5000, ..settings() }, dir("bp-bounded"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        for n in 0..per + 3 {
            g.comment(1, "alice", &format!("@bot backport missing-{n}"));
        }
    }
    settle(&mut c, &set, &d, 8);
    let kept = memory(&d)["waiting"]["1"].as_array().map_or(0, |a| a.len());
    assert_eq!(kept, per, "the most a pull request keeps");
    let g = lock(&w);
    assert_eq!(g.reactions.iter().filter(|r| r.1 == "-1").count(), 3, "the ones past it are refused, not kept: {:?}", g.reactions.len());
    drop(g);
    // `queue --once` (a dry run) says what waits.
    let mut dry = Commands::with_fake("bot", "o/r", false, LABEL, fake_for(&w));
    let lines = dry.pass(&set, &[], &["o/r".to_string()], "t", &d, false, &rfc(T_NOW), &rfc(T_NOW - 86400));
    assert!(lines.iter().any(|l| l.contains(&format!("{per} commands wait for a merge"))), "{lines:?}");
}

#[test]
fn answers_are_taken_up_to_the_outbox_limit_and_a_stop_has_a_reserve_past_it() {
    use merge_queue::owed::{OUTBOX_MAX, OUTBOX_STOP_RESERVE};
    let mut m = merge_queue::commands::Memory::default();
    for i in 0..OUTBOX_MAX - 1 {
        m.react(1, i as u64 + 1, "-1");
    }
    assert!(m.answer_room(false) && m.answer_room(true), "one below the limit");
    m.react(1, OUTBOX_MAX as u64, "-1");
    assert_eq!(m.outbox.len(), OUTBOX_MAX);
    assert!(!m.answer_room(false), "at the limit no ordinary comment is taken up");
    assert!(m.answer_room(true), "but a stop is");
    // Answers already owed are never dropped for room: past the limit they are kept.
    for i in 0..OUTBOX_STOP_RESERVE {
        m.react(2, 10_000 + i as u64, "+1");
    }
    assert_eq!(m.outbox.len(), OUTBOX_MAX + OUTBOX_STOP_RESERVE);
    assert!(!m.answer_room(true), "at the reserve's end not even a stop");
}

// ---- 18. small budgets end what they start ---------------------------------------------------

fn owed_commands(d: &str) -> usize {
    memory(d)["cmds"].as_object().map_or(0, |o| o.len())
}

#[test]
fn a_copy_that_needs_more_writes_than_half_an_hour_holds_ends_with_eight_a_minute_and_six_an_hour() {
    let (w, set, d) = (world(), Settings { writes_per_minute: 8, writes_per_hour: 6, ..settings() }, dir("copy-small"));
    with_backport_branch(&w);
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot copy rel");
    settle(&mut c, &set, &d, 12);
    let g = lock(&w);
    let opened = g.prs.values().filter(|p| p.head_ref.starts_with("ci-pool/copy/rel")).count();
    assert_eq!(opened, 1, "the copy was made: {:?}", g.comment_bodies(1));
    drop(g);
    assert_eq!(owed_commands(&d), 0, "and nothing is left owed");
}

#[test]
fn a_squash_ends_with_two_writes_a_minute() {
    let (w, set, d) = (world(), Settings { writes_per_minute: 2, ..settings() }, dir("squash-small"));
    let old = lock(&w).refs["feat"].clone();
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot squash");
    settle(&mut c, &set, &d, 12);
    let g = lock(&w);
    assert_ne!(g.refs["feat"], old, "the branch was moved: {:?}", g.comment_bodies(1));
    assert!(g.hidden.contains_key(&format!("refs/ci-pool/squashed/1/{old}")), "and the old head is kept");
    drop(g);
    assert_eq!(owed_commands(&d), 0, "and nothing is left owed");
}

// ---- 19. the limits are inside a command, not only between commands -----------------------------

fn branches(w: &Shared, n: usize) {
    let mut g = lock(w);
    let root = g.refs["main"].clone();
    for i in 0..n {
        g.branch(&format!("many/b{i:05}"), &root);
    }
}

fn list_requests(g: &World) -> usize {
    g.reads.iter().filter(|r| r.contains("/branches?")).count()
}

#[test]
fn a_pattern_is_matched_against_at_most_the_most_branches_and_never_costs_more_than_their_pages() {
    let most = merge_queue::gh::pick_io::BRANCH_PAGES_MAX as usize * 100;
    // Exactly the most: the pattern is read against all of them (the first ten are the targets).
    let (w, set, d) = (world(), settings(), dir("branches-at"));
    branches(&w, most - 2);
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot copy many/*");
    settle(&mut c, &set, &d, 2);
    {
        let g = lock(&w);
        assert!(g.prs.values().any(|p| p.head_ref.starts_with("ci-pool/copy/many")), "{:?}", g.comment_bodies(1));
    }
    // One more than the most: it is refused in words, after the pages it is allowed.
    let (w, set, d) = (world(), settings(), dir("branches-over"));
    branches(&w, most + 2);
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot copy many/*");
    settle(&mut c, &set, &d, 2);
    let g = lock(&w);
    assert!(!g.prs.values().any(|p| p.head_ref.starts_with("ci-pool/copy/many")), "nothing was made");
    assert!(g.comment_bodies(1).iter().any(|b| b.contains("more than 1000 branches")), "and it said why: {:?}", g.comment_bodies(1));
    assert!(list_requests(&g) <= 2 * (most / 100 + 1), "{} listing requests", list_requests(&g));
}

#[test]
fn ten_thousand_ordinary_comments_are_one_pass_without_a_read_and_move_the_cursor() {
    let (w, set, d) = (world(), settings(), dir("ordinary"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let last = {
        let mut g = lock(&w);
        let mut last = 0;
        for i in 0..10_000 {
            last = g.comment(1, "alice", &format!("thanks {i}"));
        }
        last
    };
    pass(&mut c, &set, &d);
    assert_eq!(memory(&d)["watermark"].as_u64(), Some(last), "the cursor is at the last comment");
}

// ---- 20. what is done for the pull requests does not follow how many there are ------------------

fn open_many(w: &Shared, from: u64, to: u64) {
    let mut g = lock(w);
    let root = g.refs["main"].clone();
    g.branch("many", &root);
    for n in from..=to {
        g.open_pr(n, "many", "main", "x");
    }
}

#[test]
fn ten_thousand_pull_requests_opened_at_once_cost_no_read_of_each_when_no_switch_applies_to_opening() {
    let set = Settings { dispatch_on_landing: queue_settings::Dispatch::File("ci.yml".into()), ..settings() };
    let (w, d) = (world(), dir("opened-many"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    open_many(&w, 2, 10_001);
    let base = lock(&w).n;
    pass(&mut c, &set, &d);
    let used = lock(&w).n - base;
    let owed = memory(&d)["owed"].as_object().map_or(0, |o| o.len());
    assert_eq!(owed, 0, "nothing is owed for an opening no switch is set for");
    // The listing of 10 000 pull requests is 100 pages; nothing is read for each of them.
    assert!(used < 400, "{used} requests for 10000 new pull requests");
}

#[test]
fn what_the_switches_serve_in_a_pass_is_limited_and_the_rest_waits_for_the_next_pass_and_ends() {
    let most = merge_queue::gh::switch_io::SERVE_OWED_PER_PASS;
    let set = Settings { review_users: vec!["bob".into()], writes_per_minute: 1000, writes_per_hour: 100_000, ..settings() };
    let (w, d) = (world(), dir("serve-limit"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    let many = most as u64 * 2 + 1;
    open_many(&w, 2, many + 1);
    let owed = |d: &str| memory(d)["owed"].as_object().map_or(0, |o| o.len());
    c.skew(100_000);
    pass(&mut c, &set, &d);
    assert_eq!(owed(&d), many as usize - most, "{most} are served in a pass, the rest wait");
    for _ in 0..3 {
        c.skew(100_000);
        pass(&mut c, &set, &d);
    }
    assert_eq!(owed(&d), 0, "and the rest are served in the passes after");
}
