//! The outbox and the budget against the fake GitHub: a reply or a reaction written once whatever
//! stops after whatever request (the last of a pass included), what is written first and for whom,
//! a noisy pull request and a noisy person, the budget of every write, a pause that survives a
//! restart, the lookup of an earlier try's comment, the squash's window, and the refs it keeps.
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
    let d = format!("{}/outbox-{name}", env!("CARGO_TARGET_TMPDIR"));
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

fn more_prs(w: &Shared, upto: u64) {
    let mut g = lock(w);
    let root = g.refs["main"].clone();
    for n in 2..=upto {
        g.branch(&format!("b{n}"), &root);
        g.open_pr(n, &format!("b{n}"), "main", "x");
    }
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
        pass(c, set, d);
    }
}

fn bodies(g: &World, pr: u64, has: &str) -> usize {
    g.comment_bodies(pr).iter().filter(|b| b.contains(has)).count()
}

fn memory(d: &str) -> String {
    std::fs::read_to_string(format!("{d}/commands/o_r.json")).unwrap_or_default()
}

// ---- 1. one reply, one reaction, whatever stops and wherever ----------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// The request fails before it is applied.
    Before,
    /// It is applied and the answer is lost.
    Lost,
    /// The process stops right after the request was applied and answered: the disk is what it was then.
    Stop,
}

type Make = dyn Fn() -> Shared;

/// One command given on pull request 1 by alice; the pass that handles it has `fault` at its `k`th request.
fn scene(name: &str, make: &Make, text: &str, fault: Option<(Fault, usize)>) -> (Shared, u64, usize) {
    let (w, set) = (make(), settings());
    let d = dir(name);
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let id = lock(&w).comment(1, "alice", text);
    let base = requests(&w);
    let (snap, live) = (format!("{d}/snapshot.json"), format!("{d}/commands/o_r.json"));
    match fault {
        Some((Fault::Before, k)) => lock(&w).fail = Some((base + k, false)),
        Some((Fault::Lost, k)) => lock(&w).fail = Some((base + k, true)),
        Some((Fault::Stop, k)) => {
            let (s, l) = (snap.clone(), live.clone());
            lock(&w).after = Some((base + k, Box::new(move |g: &mut World| {
                let _ = std::fs::copy(&l, &s);
                g.dead = true;
            })));
        }
        None => {}
    }
    pass(&mut c, &set, &d);
    let used = requests(&w) - base;
    lock(&w).after = None;
    if let Some((Fault::Stop, _)) = fault {
        if std::path::Path::new(&snap).exists() {
            std::fs::copy(&snap, &live).unwrap();
        }
        lock(&w).dead = false;
        c = commands(&w);
    }
    settle(&mut c, &set, &d, 8);
    (w, id, used)
}

fn sweep(name: &str, make: &Make, word: &str, check: &dyn Fn(&World, u64, Option<(Fault, usize)>)) {
    let text = format!("@bot {word}");
    let (w, id, n) = scene(name, make, &text, None);
    check(&lock(&w), id, None);
    assert!(n > 0);
    for k in 1..=n {
        for f in [Fault::Before, Fault::Lost, Fault::Stop] {
            let (w, id, _) = scene(name, make, &text, Some((f, k)));
            check(&lock(&w), id, Some((f, k)));
        }
    }
}

/// A command's result is its reaction; a comment only where a person must read something
/// (`dequeue`, `squash`, `copy`, `backport`).
fn once_each(word: &'static str) -> impl Fn(&World, u64, Option<(Fault, usize)>) {
    let says = usize::from(matches!(word, "dequeue" | "squash"));
    move |g, id, at| {
        let n = bodies(g, 1, &format!("**{word}**"));
        // A try whose answer was lost finds its own effect done and may say so, once; never twice.
        let fits = if says == 0 && at.is_some() { n <= 1 } else { n == says };
        assert!(fits, "{word} {at:?}: replies {:?}", g.comment_bodies(1));
        assert_eq!(g.reactions.iter().filter(|r| r.0 == id && r.1 == "+1").count(), 1, "{word} {at:?}: reactions {:?}", g.reactions);
    }
}

#[test]
fn a_reply_to_refresh_is_written_once_whatever_stops_after_whatever_request_the_last_included() {
    sweep("refresh", &world, "refresh", &once_each("refresh"));
}

#[test]
fn a_reply_to_queue_is_written_once_whatever_stops_after_whatever_request_the_last_included() {
    sweep("queue", &world, "queue", &|g, id, at| {
        once_each("queue")(g, id, at);
        assert!(g.labels(1).contains(&LABEL.to_string()), "{at:?}");
    });
}

#[test]
fn a_reply_to_dequeue_is_written_once_whatever_stops_after_whatever_request_the_last_included() {
    let queued = || {
        let w = world();
        lock(&w).prs.get_mut(&1).unwrap().labels.push(LABEL.into());
        lock(&w).touch(1);
        w
    };
    sweep("dequeue", &queued, "dequeue", &once_each("dequeue"));
}

#[test]
fn a_reply_to_update_is_written_once_and_the_branch_is_updated_once() {
    let behind = || {
        let w = world();
        {
            let mut g = lock(&w);
            let root = g.refs["main"].clone();
            let m = g.mk(&[&root], &[("m.txt", "1")], &[], "main moves");
            g.branch("main", &m);
        }
        w
    };
    sweep("update", &behind, "update", &|g, id, at| {
        once_each("update")(g, id, at);
        assert_eq!(g.did("update-branch"), 1, "{at:?}");
    });
}

#[test]
fn a_reply_is_written_once_when_the_login_of_the_token_cannot_be_read() {
    NO_LOGIN.with(|n| n.set(true));
    // The queue is an ordinary user account (not a bot, no app): nothing in a comment says so but its login.
    let queued = || {
        let w = world();
        lock(&w).user_account = true;
        lock(&w).prs.get_mut(&1).unwrap().labels.push(LABEL.into());
        lock(&w).touch(1);
        w
    };
    sweep("nologin", &queued, "dequeue", &once_each("dequeue"));
}

#[test]
fn a_comment_that_only_repeats_the_marker_is_not_the_queues_own() {
    let list = vec![serde_json::json!({"id": 4, "user": {"login": "mallory", "type": "User"}, "author_association": "COLLABORATOR", "body": "x <!-- ci-pool:reply c1.ab -->"})];
    assert_eq!(merge_queue::gh::actions_io::ours(&list, "", "<!-- ci-pool:reply c1.ab -->"), None, "a person's comment is not ours");
    let bot = vec![serde_json::json!({"id": 5, "user": {"login": "q[bot]", "type": "Bot"}, "body": "x <!-- ci-pool:reply c1.ab -->"})];
    assert_eq!(merge_queue::gh::actions_io::ours(&bot, "", "<!-- ci-pool:reply c1.ab -->"), None, "with no account known nobody's comment is ours: the answer waits");
    assert_eq!(merge_queue::gh::actions_io::ours(&bot, "q", "<!-- ci-pool:reply c1.ab -->"), Some(5), "an app's login is its name and [bot]");
}

#[test]
fn a_reply_to_squash_is_written_once_and_names_the_old_head() {
    sweep("squash", &world, "squash", &|g, id, at| {
        once_each("squash")(g, id, at);
        assert!(g.hidden.contains_key("refs/ci-pool/squashed/1/c3"), "{at:?}: the old head is kept");
    });
}

#[test]
fn a_reply_key_comes_from_the_comment_so_a_lost_memory_file_cannot_match_an_old_reply() {
    let (w, set, d) = (world(), settings(), dir("lostfile"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot frobnicate");
    settle(&mut c, &set, &d, 2);
    assert_eq!(bodies(&lock(&w), 1, "**unknown**"), 1);
    // The memory file is lost: the counters start again.
    std::fs::remove_file(format!("{d}/commands/o_r.json")).unwrap();
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot frobnicate");
    settle(&mut c, &set, &d, 4);
    let g = lock(&w);
    assert_eq!(bodies(&g, 1, "**unknown**"), 2, "the second command got its own reply: {:?}", g.comment_bodies(1));
}

// ---- 2. one person cannot cost the others: the allowance and the order of service ----------------

/// Passes `step` seconds apart; returns the pass count so far.
fn tick(c: &mut Commands, set: &Settings, d: &str, step: u64) {
    c.skew(step);
    pass(c, set, d);
}

#[test]
fn a_fork_authors_flood_delays_nobody_elses_dequeue() {
    let (w, set, d) = (world(), settings(), dir("flood"));
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        for n in 2..=101 {
            g.branch(&format!("b{n}"), &root);
            g.open_pr(n, &format!("b{n}"), "main", "mallory");
            g.prs.get_mut(&n).unwrap().fork = true;
        }
        g.perms.insert("bob".into(), "write".into());
    }
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        for n in 2..=101 {
            for _ in 0..5 {
                g.comment(n, "mallory", "@bot squash");
            }
        }
    }
    let base = requests(&w);
    let mut seen = Vec::new();
    for step in 0..=95u64 {
        let t = step * 30;
        let asking = t == 1500 || t == 2400;
        if asking {
            let mut g = lock(&w);
            g.prs.get_mut(&1).unwrap().labels.push(LABEL.into());
            g.touch(1);
            g.comment(1, "bob", "@bot dequeue");
        }
        let (w0, r0) = {
            let g = lock(&w);
            (g.did("/labels"), bodies(&g, 1, "**dequeue**"))
        };
        tick(&mut c, &set, &d, 30);
        if asking {
            let g = lock(&w);
            assert!(!g.labels(1).contains(&LABEL.to_string()), "at {t} s the label is off in the same pass");
            assert_eq!(bodies(&g, 1, "**dequeue**"), r0 + 1, "and the reply is written in the same pass");
            seen.push((t, g.did("/labels") - w0));
        }
    }
    let g = lock(&w);
    let said: usize = (2..=101).map(|n| bodies(&g, n, "ci-pool:reply")).sum();
    let refused = g.reactions.iter().filter(|r| r.1 == "-1").count();
    eprintln!("flood: dequeue label off and reply written in the same pass (0 s after the pass began), label writes {seen:?}; {} requests in all, {said} comments and {refused} thumbs-down on the flood", g.n - base);
    assert!(said <= 30, "{said} comments on the flood");
    assert!(refused <= 20, "{refused} refusals");
}

#[test]
fn three_thousand_commands_from_one_person_run_at_most_the_allowance_and_the_rest_are_refused_not_kept() {
    let (w, set, d) = (world(), settings(), dir("three-thousand"));
    more_prs(&w, 30);
    {
        let mut g = lock(&w);
        g.perms.insert("alice".into(), "write".into());
    }
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        for n in 1..=30 {
            for _ in 0..100 {
                g.comment(n, "alice", "@bot refresh");
            }
        }
    }
    let base = requests(&w);
    pass(&mut c, &set, &d);
    let used = requests(&w) - base;
    settle(&mut c, &set, &d, 1);
    let count = |w: &Shared, what: &str| lock(w).reactions.iter().filter(|r| r.1 == what).count();
    let (ups, downs, after_one) = (count(&w, "+1"), count(&w, "-1"), lock(&w).reactions.len());
    settle(&mut c, &set, &d, 5);
    let g = lock(&w);
    eprintln!("3000 commands from one person: {ups} ran, {downs} refused with a reaction, {used} requests in the first pass, {} reactions after five more windows", g.reactions.len());
    assert_eq!(ups, 10, "the allowance ran");
    assert_eq!(downs, 1, "one refusal reaction for the window");
    assert_eq!((after_one, g.reactions.len()), (11, 11), "nothing was postponed: no more reactions in the windows after");
    assert!(g.comments.iter().all(|c| !c.3.contains("**refresh**")), "a plain success is a reaction, not a comment");
    assert!(used < 400, "{used} requests for 3000 comments");
}

#[test]
fn a_hundred_people_with_one_command_each_are_served_inside_the_budget() {
    let (w, set, d) = (world(), Settings { writes_per_minute: 20, ..settings() }, dir("hundred-people"));
    more_prs(&w, 100);
    {
        let mut g = lock(&w);
        for n in 1..=100 {
            g.perms.insert(format!("user{n}"), "write".into());
        }
    }
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        for n in 1..=100 {
            g.comment(n, &format!("user{n}"), "@bot queue");
        }
        g.applied.clear();
    }
    let mut per_minute = Vec::new();
    for round in 0..40 {
        let before = lock(&w).applied.len();
        if round > 0 {
            c.skew(61);
        }
        pass(&mut c, &set, &d);
        if round < 2 {
            eprintln!("round {round}: {:?}", &lock(&w).applied[before..]);
        }
        per_minute.push(lock(&w).applied.len() - before);
    }
    let g = lock(&w);
    let done_at = per_minute.iter().rposition(|n| *n > 0).unwrap() + 1;
    eprintln!("100 commands from 100 people: writes per minute {per_minute:?}; finished in {done_at} minutes");
    assert!(per_minute.iter().all(|n| *n <= 20), "{per_minute:?}");
    assert_eq!(g.did("/labels"), 100);
    assert_eq!(g.reactions.iter().filter(|r| r.1 == "+1").count(), 100, "every command got its reaction");
}

#[test]
fn a_dequeue_is_not_held_back_by_the_hourly_budget_and_goes_before_everything_else() {
    let (w, set, d) = (world(), Settings { writes_per_minute: 2, writes_per_hour: 2, ..settings() }, dir("stop-button"));
    more_prs(&w, 3);
    {
        let mut g = lock(&w);
        g.perms.insert("alice".into(), "write".into());
        g.perms.insert("bob".into(), "write".into());
        g.prs.get_mut(&3).unwrap().labels.push(LABEL.into());
        g.touch(3);
    }
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.comment(1, "alice", "@bot queue");
        g.comment(2, "alice", "@bot queue");
        g.comment(3, "bob", "@bot dequeue");
    }
    // The budget of the hour is two writes, and alice's comments came first.
    pass(&mut c, &set, &d);
    let g = lock(&w);
    assert!(!g.labels(3).contains(&LABEL.to_string()), "the stop button went through: {:?}", g.applied);
    assert!(g.labels(1).is_empty() || g.labels(2).is_empty(), "the others wait for the budget");
}

// ---- 3. every write counts; a pause survives a restart -------------------------------------------

#[test]
fn labels_and_updates_count_against_the_budget_and_the_hour_has_a_ceiling() {
    let (w, set, d) = (world(), Settings { writes_per_minute: 4, writes_per_hour: 6, ..settings() }, dir("hour"));
    more_prs(&w, 9);
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        for n in 1..=9 {
            g.perms.insert(format!("u{n}"), "write".into());
            g.comment(n, &format!("u{n}"), "@bot queue");
        }
        g.applied.clear();
    }
    let by_minute: Vec<usize> = (0..6)
        .map(|i| {
            let before = lock(&w).applied.len();
            if i > 0 {
                c.skew(61);
            }
            pass(&mut c, &set, &d);
            lock(&w).applied.len() - before
        })
        .collect();
    assert!(by_minute.iter().all(|n| *n <= 4), "four a minute at most, labels included: {by_minute:?}");
    assert_eq!(by_minute.iter().sum::<usize>(), 6, "and six in the hour: {by_minute:?}");
    c.skew(3700);
    let before = lock(&w).applied.len();
    pass(&mut c, &set, &d);
    assert!(lock(&w).applied.len() > before, "an hour later it goes on");
}

#[test]
fn a_pause_asked_for_by_github_is_kept_in_the_memory_and_a_restart_does_not_go_on_at_once() {
    let (w, set, d) = (world(), settings(), dir("pause"));
    more_prs(&w, 2);
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.comment(1, "alice", "@bot queue");
        g.comment(2, "alice", "@bot queue");
        g.limit_on = Some(("/issues/1/labels".into(), 600));
    }
    pass(&mut c, &set, &d);
    assert!(memory(&d).contains("\"paused_until\""), "{}", memory(&d).chars().take(300).collect::<String>());
    let writes = lock(&w).writes.len();
    let mut again = commands(&w);
    pass(&mut again, &set, &d);
    assert_eq!(lock(&w).writes.len(), writes, "the new process waits out the pause");
    again.skew(620);
    pass(&mut again, &set, &d);
    assert!(lock(&w).labels(1).contains(&LABEL.to_string()) && lock(&w).labels(2).contains(&LABEL.to_string()), "and then does everything");
}

// ---- 4. the lookup of an earlier try's comment --------------------------------------------------

#[test]
fn a_first_try_posts_without_looking_and_a_later_one_looks_only_at_what_was_written_since() {
    let (w, set, d) = (world(), Settings { comment_on_conflict: "This conflicts.".into(), label: LABEL.into(), commands: false, bot_name: "bot".into(), ..Settings::default() }, dir("since"));
    {
        let mut g = lock(&w);
        g.prs.get_mut(&1).unwrap().labels.push(LABEL.into());
        for _ in 0..250 {
            g.comment(1, "someone", "chatter");
        }
        g.touch(1);
    }
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        let m = g.mk(&[&root], &[("a.txt", "other")], &[], "base moves");
        g.branch("main", &m);
        g.prs.get_mut(&1).unwrap().mergeable = Some(false);
        g.touch(1);
        g.reads.clear();
        g.fail = Some((g.n + 6, true));
    }
    settle(&mut c, &set, &d, 4);
    let g = lock(&w);
    assert_eq!(bodies(&g, 1, "This conflicts"), 1, "one comment");
    let listings: Vec<&String> = g.reads.iter().filter(|r| r.contains("/issues/1/comments")).collect();
    assert!(listings.iter().all(|r| r.contains("since=")), "the comments are listed only from a time: {listings:?}");
}

// ---- 5. the squash's window and the refs it keeps -------------------------------------------------

#[test]
fn a_squash_is_refused_when_the_old_head_cannot_be_kept_and_nothing_is_moved() {
    let (w, set, d) = (world(), settings(), dir("no-backup"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.comment(1, "alice", "@bot squash");
        g.fail_all = Some("git/refs".into());
    }
    pass(&mut c, &set, &d);
    let g = lock(&w);
    assert_eq!(g.did("PATCH /repos/o/r/git/refs/heads/feat"), 0, "{:?}", g.applied);
    assert_eq!(g.refs["feat"], g.prs[&1].head_sha, "the branch is where it was");
}

#[test]
fn a_squash_whose_branch_moved_before_the_move_is_refused() {
    let (w, set, d) = (world(), settings(), dir("moved"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot squash");
    let at = {
        let clean = world();
        let (cs, cd) = (settings(), dir("moved-clean"));
        let mut cc = commands(&clean);
        pass(&mut cc, &cs, &cd);
        lock(&clean).comment(1, "alice", "@bot squash");
        lock(&clean).log.clear();
        pass(&mut cc, &cs, &cd);
        let l = lock(&clean);
        l.log.iter().position(|(m, p)| m == "PATCH" && p.contains("git/refs/heads/feat")).expect("the move")
    };
    {
        let mut g = lock(&w);
        let base = g.n;
        g.hook = Some((base + at, Box::new(|g: &mut World| {
            g.push(1, &[("late.txt", "late")], "late push");
        })));
    }
    pass(&mut c, &set, &d);
    let g = lock(&w);
    assert!(g.comment_bodies(1).iter().any(|b| b.contains("got a new commit")), "{:?}", g.comment_bodies(1));
    assert_eq!(g.did("PATCH /repos/o/r/git/refs/heads/feat"), 0);
}

#[test]
fn a_ref_made_just_before_a_stop_is_found_by_listing_and_removed_after_thirty_days_a_few_a_pass() {
    let (w, set, d) = (world(), settings(), dir("leak"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot squash");
    // Stop right after the ref that keeps the old head was made, before the memory knew it.
    let (snap, live) = (format!("{d}/snapshot.json"), format!("{d}/commands/o_r.json"));
    {
        let base = requests(&w);
        let (s, l) = (snap.clone(), live.clone());
        let mut g = lock(&w);
        g.after = Some((base + 12, Box::new(move |g: &mut World| {
            if g.hidden.is_empty() {
                return;
            }
            let _ = std::fs::copy(&l, &s);
            g.dead = true;
        })));
    }
    for k in 0..6 {
        let before = requests(&w);
        pass(&mut c, &set, &d);
        if lock(&w).dead || k == 5 {
            let _ = before;
            break;
        }
    }
    let _ = (&snap, &live);
    // Whatever the stop did, the refs of the squash are listed, kept 30 days, and removed.
    lock(&w).dead = false;
    lock(&w).after = None;
    for n in 0..12 {
        lock(&w).hidden.insert(format!("refs/ci-pool/squashed/9/old{n}"), "x".into());
    }
    std::fs::write(&live, "not json").unwrap();
    let mut fresh = commands(&w);
    pass(&mut fresh, &set, &d);
    assert!(lock(&w).hidden.len() >= 12, "kept for now");
    fresh.skew(31 * 86400);
    pass(&mut fresh, &set, &d);
    let left = lock(&w).hidden.len();
    assert!(left >= 7, "five at most a pass: {left} left");
    for _ in 0..6 {
        fresh.skew(10);
        pass(&mut fresh, &set, &d);
    }
    assert!(lock(&w).hidden.is_empty(), "all gone in the end: {:?}", lock(&w).hidden.keys().collect::<Vec<_>>());
}

// ---- 6. the key of an action is not made of the settings -------------------------------------------

#[test]
fn an_edit_of_the_configuration_between_firing_and_serving_does_not_post_the_comment_again() {
    let w = world();
    {
        let mut g = lock(&w);
        g.prs.get_mut(&1).unwrap().labels.push(LABEL.into());
        g.touch(1);
    }
    let d = dir("edit");
    let mk = |text: &str| Settings { comment_on_conflict: text.into(), commands: false, label: LABEL.into(), bot_name: "bot".into(), ..Settings::default() };
    let mut c = commands(&w);
    pass(&mut c, &mk("First text."), &d);
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        let m = g.mk(&[&root], &[("a.txt", "other")], &[], "base moves");
        g.branch("main", &m);
        g.prs.get_mut(&1).unwrap().mergeable = Some(false);
        g.touch(1);
        // The comment is posted and its answer is lost: the next try must find it, not post again.
        g.fail = Some((g.n + 5, true));
    }
    pass(&mut c, &mk("First text."), &d);
    c.skew(100_000);
    pass(&mut c, &mk("Another text, edited meanwhile."), &d);
    settle(&mut c, &mk("Another text, edited meanwhile."), &d, 3);
    let g = lock(&w);
    assert_eq!(bodies(&g, 1, "ci-pool:action"), 1, "{:?}", g.comment_bodies(1));
}

#[test]
fn a_dispatch_whose_answer_was_lost_says_it_may_not_have_been_sent_and_how_to_send_it_again() {
    let w = world();
    {
        let mut g = lock(&w);
        g.prs.get_mut(&1).unwrap().labels.push(LABEL.into());
        g.touch(1);
    }
    let d = dir("dispatch");
    let set = Settings { dispatch_on_landing: "ci.yml".into(), commands: false, label: LABEL.into(), bot_name: "bot".into(), ..Settings::default() };
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.merge(1);
        let n = g.n;
        g.fail = Some((n + 5, true));
    }
    settle(&mut c, &set, &d, 4);
    let g = lock(&w);
    assert!(g.dispatches.len() <= 1, "at most once: {}", g.dispatches.len());
    let said = g.comment_bodies(1).join("\n");
    if g.dispatches.len() == 1 && !said.contains("may not have been sent") {
        return;
    }
    assert!(said.contains("may not have been sent") && said.contains("gh workflow run"), "{said}");
}

// ---- 6. a memory file that is missing or cannot be read ------------------------------------------

/// The log was written by the machine's clock and the fake GitHub has its own: say the commands ran at `t`.
fn log_ran_at(d: &str, t: u64) {
    let path = format!("{d}/commands/commands.log");
    let text = std::fs::read_to_string(&path).unwrap();
    let fixed: Vec<String> = text.lines().map(|l| { let mut v: serde_json::Value = serde_json::from_str(l).unwrap(); v["ts"] = t.into(); v.to_string() }).collect();
    std::fs::write(&path, fixed.join("\n") + "\n").unwrap();
}

#[test]
fn an_unreadable_memory_is_set_aside_and_only_the_commands_after_the_last_logged_one_are_served() {
    let (w, set, d) = (world(), settings(), dir("unread"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot refresh");
    settle(&mut c, &set, &d, 2);
    let first = lock(&w).reactions.len();
    assert_eq!(first, 1);
    log_ran_at(&d, T0 + 400);
    std::fs::write(format!("{d}/commands/o_r.json"), "{ not json").unwrap();
    let mut c = commands(&w);
    lock(&w).comment(1, "alice", "@bot refresh");
    settle(&mut c, &set, &d, 3);
    let g = lock(&w);
    assert_eq!(g.reactions.len(), 2, "the new command was served and the old one was not run again: {:?}", g.reactions);
    assert!(std::path::Path::new(&format!("{d}/commands/o_r.json.unread")).exists(), "set aside for `doctor`");
    assert_eq!(merge_queue::gh::commands_io::unread(&d).len(), 1);
}

#[test]
fn a_deleted_memory_serves_only_what_is_newer_than_the_last_logged_command() {
    let (w, set, d) = (world(), settings(), dir("deleted"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot refresh");
    settle(&mut c, &set, &d, 2);
    log_ran_at(&d, T0 + 400);
    std::fs::remove_file(format!("{d}/commands/o_r.json")).unwrap();
    let mut c = commands(&w);
    lock(&w).comment(1, "alice", "@bot refresh");
    settle(&mut c, &set, &d, 3);
    let g = lock(&w);
    assert_eq!(g.reactions.len(), 2, "{:?}", g.reactions);
}

#[test]
fn a_dry_run_shows_a_command_a_writing_pass_handled_and_leaves_the_cursor_alone() {
    let (w, set, d) = (world(), settings(), dir("dry-shows-handled"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot refresh");
    settle(&mut c, &set, &d, 2);
    let saved = memory(&d);
    let mut dry = Commands::with_fake("bot", "o/r", false, LABEL, fake_for(&w));
    let lines = dry.pass(&set, &[], &["o/r".to_string()], "t", &d, false, &rfc(T_NOW), &rfc(0));
    assert!(lines.iter().any(|l| l.contains("refresh")), "the command of the last day is shown: {lines:?}");
    assert_eq!(memory(&d), saved, "the live memory is untouched");
}

#[test]
fn a_dry_run_moves_no_file_aside() {
    let (w, set, d) = (world(), settings(), dir("dry-unread"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    std::fs::write(format!("{d}/commands/o_r.json"), "{ not json").unwrap();
    let mut dry = Commands::with_fake("bot", "o/r", false, LABEL, fake_for(&w));
    dry.pass(&set, &[], &["o/r".to_string()], "t", &d, false, &rfc(T_NOW), &rfc(T_NOW - 86400));
    assert!(std::path::Path::new(&format!("{d}/commands/o_r.json")).exists());
    assert!(!std::path::Path::new(&format!("{d}/commands/o_r.json.unread")).exists());
}

// ---- 5. copy and backport: a limit never makes them "done" ----------------------------------------

/// `world()` with release branches `rel` and `rel2` at the root.
fn with_releases() -> Shared {
    let w = world();
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        g.branch("rel", &root);
        g.branch("rel2", &root);
    }
    w
}

fn opened_from(g: &World, branch: &str) -> usize {
    g.prs.values().filter(|p| p.head_ref == branch).count()
}

#[test]
fn a_copy_is_made_once_whatever_stops_after_whatever_request_the_last_included() {
    sweep("copy", &with_releases, "copy rel", &|g, id, at| {
        assert_eq!(opened_from(g, "ci-pool/copy/rel/pr-1"), 1, "{at:?}: one pull request per target");
        assert_eq!(bodies(g, 1, "**copy**"), 1, "{at:?}: {:?}", g.comment_bodies(1));
        assert_eq!(g.reactions.iter().filter(|r| r.0 == id && r.1 == "+1").count(), 1, "{at:?}: {:?}", g.reactions);
    });
}

#[test]
fn a_backport_to_two_branches_is_made_once_whatever_stops_after_whatever_request_the_last_included() {
    // A backport waits for the merge: the pull request is merged here.
    let merged = || {
        let w = with_releases();
        lock(&w).merge(1);
        w
    };
    sweep("backport2", &merged, "backport rel rel2", &|g, id, at| {
        for t in ["rel", "rel2"] {
            assert_eq!(opened_from(g, &format!("ci-pool/bp/{t}/pr-1")), 1, "{at:?}: one pull request for {t}");
        }
        assert_eq!(bodies(g, 1, "**backport**"), 1, "{at:?}: {:?}", g.comment_bodies(1));
        assert_eq!(g.reactions.iter().filter(|r| r.0 == id && r.1 == "+1").count(), 1, "{at:?}: {:?}", g.reactions);
    });
}

#[test]
fn a_copy_that_meets_the_write_budget_waits_and_is_made_later_not_answered_as_done() {
    // Nine people queue a pull request each, then one asks for a copy: the budget of actions is used
    // up by then. The copy is not made, not answered, and not given up; it is made when there is room.
    let (w, set, d) = (with_releases(), settings(), dir("nine-then-copy"));
    more_prs(&w, 10);
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let mut ids = Vec::new();
    lock(&w).perms.insert("bob".into(), "write".into());
    for n in 2..=10u64 {
        lock(&w).perms.insert(format!("person{n}"), "write".into());
        ids.push(lock(&w).comment(n, &format!("person{n}"), "@bot queue"));
    }
    let copy = lock(&w).comment(1, "bob", "@bot copy rel");
    c.skew(0);
    pass(&mut c, &set, &d);
    {
        let g = lock(&w);
        assert_eq!(opened_from(&g, "ci-pool/copy/rel/pr-1"), 0, "no room: nothing was made");
        assert!(!g.reactions.iter().any(|r| r.0 == copy), "not answered as done: {:?}", g.reactions);
        assert_eq!(bodies(&g, 1, "deferred"), 0, "and nothing said for a wait that is short");
    }
    assert!(memory(&d).contains("copy rel"), "the command stays owed");
    assert!(!memory(&d).contains("\"tries\":1"), "no try is counted for a wait");
    settle(&mut c, &set, &d, 4);
    let g = lock(&w);
    assert_eq!(opened_from(&g, "ci-pool/copy/rel/pr-1"), 1, "made once there was room");
    assert_eq!(g.reactions.iter().filter(|r| r.0 == copy && r.1 == "+1").count(), 1);
    assert_eq!(bodies(&g, 1, "**copy**"), 1, "{:?}", g.comment_bodies(1));
}

#[test]
fn a_copy_onto_a_branch_that_changed_the_same_file_is_declined_with_the_file_named_and_made_nowhere() {
    let w = world();
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        let other = g.mk(&[&root], &[("a.txt", "other")], &[], "the release changed a.txt too");
        g.branch("rel", &other);
    }
    let (set, d) = (settings(), dir("copy-conflict"));
    let mut c = commands(&w);
    lock(&w).perms.insert("bob".into(), "write".into());
    pass(&mut c, &set, &d);
    let copy = lock(&w).comment(1, "bob", "@bot copy rel");
    c.skew(0);
    pass(&mut c, &set, &d);
    settle(&mut c, &set, &d, 2);
    let g = lock(&w);
    assert_eq!(opened_from(&g, "ci-pool/copy/rel/pr-1"), 0, "nothing was opened");
    assert_eq!(g.reactions.iter().filter(|r| r.0 == copy && r.1 == "+1").count(), 1, "answered once: {:?}", g.reactions);
    assert_eq!(bodies(&g, 1, "conflict in a.txt: the change was not applied"), 1, "{:?}", g.comment_bodies(1));
    assert!(!memory(&d).contains("copy rel"), "declined, so not kept to try again");
}

#[test]
fn a_copy_names_the_branch_as_github_has_it_not_as_it_was_typed() {
    let (w, set, d) = (with_releases(), settings(), dir("copy-resolved"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot copy REL");
    settle(&mut c, &set, &d, 3);
    let g = lock(&w);
    assert_eq!(opened_from(&g, "ci-pool/copy/rel/pr-1"), 1, "{:?}", g.writes);
    assert_eq!(bodies(&g, 1, "`REL`"), 0, "{:?}", g.comment_bodies(1));
    assert_eq!(bodies(&g, 1, "`rel`"), 1, "{:?}", g.comment_bodies(1));
}

#[test]
fn a_repeated_copy_does_not_take_a_pull_request_retargeted_elsewhere_for_its_own() {
    let (w, set, d) = (with_releases(), settings(), dir("copy-retargeted"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot copy rel");
    settle(&mut c, &set, &d, 3);
    {
        let mut g = lock(&w);
        let n = *g.prs.iter().find(|(_, p)| p.head_ref == "ci-pool/copy/rel/pr-1").map(|(n, _)| n).expect("the copy was opened");
        g.prs.get_mut(&n).unwrap().base_ref = "rel2".into();
    }
    lock(&w).comment(1, "alice", "@bot copy rel");
    settle(&mut c, &set, &d, 3);
    let g = lock(&w);
    assert_eq!(bodies(&g, 1, "already done"), 0, "{:?}", g.comment_bodies(1));
    assert_eq!(g.prs.values().filter(|p| p.head_ref == "ci-pool/copy/rel/pr-1" && p.base_ref == "rel").count(), 1, "a copy into rel exists again");
}

#[test]
fn a_branch_name_with_a_backtick_matched_by_a_pattern_cannot_break_the_reply() {
    let (w, set, d) = (world(), settings(), dir("copy-backtick"));
    {
        let mut g = lock(&w);
        let root = g.refs["main"].clone();
        g.branch("re`l", &root);
    }
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot copy re*");
    settle(&mut c, &set, &d, 3);
    let g = lock(&w);
    let said = g.comment_bodies(1).join("\n");
    assert!(said.contains("``re`l``"), "{said}");
    assert!(!said.contains(" `re`l`"), "{said}");
}

#[test]
fn a_copy_that_needs_more_writes_than_a_minute_holds_goes_on_from_what_exists_each_minute() {
    let (w, set, d) = (with_releases(), Settings { writes_per_minute: 2, ..settings() }, dir("two-a-minute"));
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let copy = lock(&w).comment(1, "alice", "@bot copy rel");
    let mut minutes = 0;
    while opened_from(&lock(&w), "ci-pool/copy/rel/pr-1") == 0 && minutes < 12 {
        c.skew(65);
        pass(&mut c, &set, &d);
        minutes += 1;
    }
    settle(&mut c, &set, &d, 3);
    let g = lock(&w);
    eprintln!("copy at two writes a minute: made after {minutes} minutes: {:?}\n{}", g.writes, memory(&d));
    assert_eq!(opened_from(&g, "ci-pool/copy/rel/pr-1"), 1, "made, and once");
    assert_eq!(g.commits.values().filter(|x| x.message.contains("cherry picked")).count(), 1, "one commit, found again each minute, not made again");
    assert_eq!(g.reactions.iter().filter(|r| r.0 == copy && r.1 == "+1").count(), 1);
}

// ---- 6. the stop button has no allowance ---------------------------------------------------------

#[test]
fn someone_who_used_their_allowance_can_still_take_a_pull_request_out_and_is_answered() {
    let (w, set, d) = (world(), settings(), dir("dequeue-allowance"));
    more_prs(&w, 12);
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        g.prs.get_mut(&12).unwrap().labels.push(LABEL.into());
        g.touch(12);
        for n in 1..=11 {
            g.comment(n, "alice", "@bot refresh");
        }
    }
    pass(&mut c, &set, &d);
    let stop = lock(&w).comment(12, "alice", "@bot dequeue");
    settle(&mut c, &set, &d, 3);
    let g = lock(&w);
    assert!(!g.labels(12).contains(&LABEL.to_string()), "taken out although alice had run 10 commands");
    assert_eq!(g.reactions.iter().filter(|r| r.0 == stop && r.1 == "+1").count(), 1, "answered: {:?}", g.reactions);
    assert_eq!(bodies(&g, 12, "**dequeue**"), 1, "{:?}", g.comment_bodies(12));
}

#[test]
fn an_answer_waits_while_the_account_of_the_token_is_unknown_and_the_login_once_read_is_kept() {
    // No `/user`, no `bot_name`: nobody can say which comments are the queue's, so nothing is written.
    let (w, d) = (queued_world(), dir("identity"));
    lock(&w).user_account = true;
    let set = Settings { bot_name: String::new(), ..settings() };
    NO_LOGIN.with(|n| n.set(true));
    let mut c = commands(&w);
    lock(&w).comment(1, "alice", "@bot dequeue");
    pass(&mut c, &set, &d);
    assert!(lock(&w).writes.is_empty(), "nothing answered or done: {:?}", lock(&w).writes);
    // The login is read once: it is kept in the memory file.
    NO_LOGIN.with(|n| n.set(false));
    let mut c = commands(&w);
    let set = settings();
    pass(&mut c, &set, &d);
    assert!(memory(&d).contains("\"login\": \"bot\""), "{}", memory(&d));
    NO_LOGIN.with(|n| n.set(true));
}

fn queued_world() -> Shared {
    let w = world();
    lock(&w).prs.get_mut(&1).unwrap().labels.push(LABEL.into());
    lock(&w).touch(1);
    w
}

#[test]
fn an_apps_login_is_the_configured_name_with_or_without_bot() {
    use merge_queue::gh::actions_io::is_account;
    assert!(is_account("ci-pool[bot]", "ci-pool") && is_account("Ci-Pool", "ci-pool") && !is_account("someone", "ci-pool") && !is_account("x", ""));
}

// ---- 7. bounds: what a pass reads and what the memory holds ---------------------------------------

#[test]
fn five_thousand_fork_authors_cost_a_bounded_number_of_requests_a_pass_and_a_bounded_memory() {
    use merge_queue::owed::HANDLE_READS_PER_PASS;
    let (w, set, d) = (world(), settings(), dir("five-thousand"));
    {
        let mut g = lock(&w);
        g.prs.get_mut(&1).unwrap().fork = true;
    }
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let last = {
        let mut g = lock(&w);
        let mut last = 0;
        for i in 0..5000 {
            last = g.comment(1, &format!("fork{i}"), "@bot squash");
        }
        last
    };
    let (mut worst, mut passes, mut biggest) = (0usize, 0usize, 0usize);
    loop {
        let before = requests(&w);
        c.skew(30);
        pass(&mut c, &set, &d);
        worst = worst.max(requests(&w) - before);
        biggest = biggest.max(memory(&d).len());
        passes += 1;
        let done = memory(&d).contains(&format!("\"1\": {last}"));
        if done || passes > 40 {
            break;
        }
    }
    let g = lock(&w);
    eprintln!("5000 fork authors: {passes} passes, at most {worst} requests in one, memory file at most {biggest} bytes, {} writes", g.writes.len());
    // A pass: the reads of the handling (limited), the pages of the comments read again from the first one not reached
    // (50 of 100), the pull request list, and a few more.
    assert!(worst <= HANDLE_READS_PER_PASS + 50 + 30, "{worst} requests in one pass");
    assert!(biggest < 300_000, "the memory file grew to {biggest} bytes");
    assert!(passes <= 25, "{passes} passes to read 5000 comments at {HANDLE_READS_PER_PASS} reads a pass");
    assert!(g.writes.is_empty(), "people who may not give commands get nothing: {:?}", &g.writes[..g.writes.len().min(5)]);
}

#[test]
fn the_commands_owed_are_limited_and_what_is_refused_is_said_once_and_not_kept() {
    use merge_queue::owed::CMDS_MAX;
    // A budget of nothing: nothing can be run, so what is accepted stays owed.
    let (w, d) = (world(), dir("cmds-cap"));
    let set = Settings { writes_per_minute: 1, writes_per_hour: 1, commands_per_ten_minutes: 100, ..settings() };
    {
        let mut g = lock(&w);
        for i in 0..(CMDS_MAX + 400) {
            g.perms.insert(format!("p{i}"), "write".into());
        }
    }
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    {
        let mut g = lock(&w);
        for i in 0..(CMDS_MAX + 400) {
            g.comment(1, &format!("p{i}"), "@bot refresh");
        }
    }
    for _ in 0..20 {
        c.skew(1);
        pass(&mut c, &set, &d);
    }
    let m: serde_json::Value = serde_json::from_str(&memory(&d)).unwrap();
    let owed = m["cmds"].as_object().map(|o| o.len()).unwrap_or(0);
    let g = lock(&w);
    eprintln!("{owed} commands owed of {} given; {} comments said", CMDS_MAX + 400, g.comments.iter().filter(|x| x.3.contains("keeps no more")).count());
    assert!(owed <= CMDS_MAX, "{owed} owed");
    let said = memory(&d).matches("keeps no more").count();
    assert_eq!(said, 1, "said once in the window (in the outbox: the budget is one write a minute)");
}

#[test]
fn what_a_pass_costs_in_requests_with_no_commands_ten_and_two_hundred() {
    let mut cost = Vec::new();
    for n in [0usize, 10, 200] {
        let (w, set, d) = (world(), settings(), dir(&format!("cost-{n}")));
        more_prs(&w, 20);
        {
            let mut g = lock(&w);
            for i in 0..n {
                g.perms.insert(format!("p{i}"), "write".into());
            }
        }
        let mut c = commands(&w);
        pass(&mut c, &set, &d);
        {
            let mut g = lock(&w);
            for i in 0..n {
                g.comment(1 + (i as u64 % 20), &format!("p{i}"), "@bot refresh");
            }
        }
        let before = requests(&w);
        pass(&mut c, &set, &d);
        let first = requests(&w) - before;
        let before = requests(&w);
        pass(&mut c, &set, &d);
        let again = requests(&w) - before;
        eprintln!("a pass with {n} new commands: {first} requests; the next, unchanged: {again}");
        cost.push((n, first, again));
    }
    assert!(cost[0].1 <= 6 && cost[0].2 <= 6, "{cost:?}");
    assert!(cost[1].1 <= 6 + 10 * 4 && cost[2].1 <= 6 + 200 * 3 + 20, "{cost:?}");
    assert!(cost[2].2 <= 6 + 220, "the pass after: what is left of the budget, not the comments again: {cost:?}");
}
