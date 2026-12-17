//! Where the comment reader goes on from: a comment that was put off (its permission could not be
//! read, the pass ran out of reads) is read again, however the comments around it are edited, and
//! a listing whose pages move under the reader loses nothing. GitHub's `since` is exclusive.
mod fake_github;

use fake_github::*;
use merge_queue::gh::commands_io::Commands;
use queue_settings::Settings;

const LABEL: &str = "ready-to-merge";
const T_NOW: u64 = T0 + 500;

fn settings() -> Settings {
    Settings {
        commands: true,
        label: LABEL.into(),
        bot_name: "bot".into(),
        commands_permission: "write".into(),
        commands_per_ten_minutes: 100_000,
        writes_per_minute: 100_000,
        writes_per_hour: 1_000_000,
        ..Settings::default()
    }
}

fn dir(name: &str) -> String {
    let d = format!("{}/cursor-{name}", env!("CARGO_TARGET_TMPDIR"));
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

fn thumbs(w: &Shared, id: u64, what: &str) -> usize {
    lock(w).reactions.iter().filter(|r| r.0 == id && r.1 == what).count()
}

#[test]
fn a_command_whose_permission_cannot_be_read_is_read_again_and_answered_after_three_tries() {
    let w = world();
    let (d, set) = (dir("perm"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let id = lock(&w).comment(1, "alice", "@bot refresh");
    lock(&w).fail_reads = Some("/collaborators/alice".into());
    for _ in 0..5 {
        pass(&mut c, &set, &d);
    }
    assert_eq!(thumbs(&w, id, "-1"), 1, "the three tries end in an answer: {:?}", lock(&w).reactions);
    assert!(lock(&w).comment_bodies(1).iter().any(|b| b.contains("could not be read")), "{:?}", lock(&w).comment_bodies(1));
    // And a permission that comes back in time runs the command.
    let w = world();
    let d = dir("perm-back");
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let id = lock(&w).comment(1, "alice", "@bot refresh");
    lock(&w).fail_reads = Some("/collaborators/alice".into());
    pass(&mut c, &set, &d);
    lock(&w).fail_reads = None;
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    assert_eq!(thumbs(&w, id, "+1"), 1, "run once the permission can be read: {:?}", lock(&w).reactions);
}

/// `n` commands from `n` different people on pull request 1 (each costs a permission read), the one
/// numbered `edit` (1-based) is edited after all of them were made.
fn crowd(w: &Shared, n: usize, edit: Option<usize>) -> Vec<u64> {
    let mut ids = Vec::new();
    for i in 1..=n {
        lock(w).perms.insert(format!("u{i}"), "write".into());
        ids.push(lock(w).comment(1, &format!("u{i}"), "@bot refresh"));
    }
    if let Some(e) = edit {
        lock(w).edit_comment(ids[e - 1], "@bot refresh now");
    }
    ids
}

#[test]
fn comments_the_pass_ran_out_of_reads_for_are_read_again_whatever_was_edited_meanwhile() {
    let n = 330;
    let set = settings();
    // Where does one pass stop? (The first comment it does not reach.)
    let w = world();
    let d = dir("cap-probe");
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let ids = crowd(&w, n, None);
    pass(&mut c, &set, &d);
    let reached = ids.iter().filter(|id| thumbs(&w, **id, "+1") == 1).count();
    assert!(reached > 0 && reached < n, "one pass does not reach all of {n}: {reached}");
    // The first comment it does not reach is edited later than every comment was made.
    let w = world();
    let d = dir("cap");
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    let ids = crowd(&w, n, Some(reached + 1));
    for _ in 0..6 {
        pass(&mut c, &set, &d);
    }
    let missed: Vec<usize> = ids.iter().enumerate().filter(|(i, id)| *i != reached && thumbs(&w, **id, "+1") == 0).map(|(i, _)| i + 1).collect();
    assert!(missed.is_empty(), "never run (the edited one, {}, is not a command): {missed:?}", reached + 1);
}

#[test]
fn a_page_that_moves_under_the_reader_loses_no_command() {
    let set = settings();
    let run = |stop_after: Option<usize>| {
        let w = world();
        let d = dir("pages");
        let mut c = commands(&w);
        pass(&mut c, &set, &d);
        lock(&w).perms.insert("zed".into(), "write".into());
        let ids: Vec<u64> = (0..101).map(|_| lock(&w).comment(1, "zed", "@bot refresh")).collect();
        let (n0, log0) = {
            let g = lock(&w);
            (g.n, g.log.len())
        };
        if let Some(k) = stop_after {
            let first = ids[0];
            lock(&w).after = Some((n0 + k, Box::new(move |g: &mut World| g.edit_comment(first, "@bot refresh edited"))));
        }
        pass(&mut c, &set, &d);
        let first_page = {
            let g = lock(&w);
            g.log[log0..].iter().position(|(m, p)| m == "GET" && p.contains("/issues/comments?")).map_or(0, |i| i + 1)
        };
        lock(&w).after = None;
        for _ in 0..4 {
            pass(&mut c, &set, &d);
        }
        (w, ids, first_page)
    };
    let (_, _, first_page) = run(None);
    assert!(first_page > 0);
    let (w, ids, _) = run(Some(first_page));
    let missed: Vec<usize> = ids.iter().enumerate().filter(|(i, id)| *i != 0 && thumbs(&w, **id, "+1") == 0).map(|(i, _)| i + 1).collect();
    assert!(missed.is_empty(), "never run, though not edited: {missed:?}");
}
