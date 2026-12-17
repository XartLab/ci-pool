//! What stands between a comment command and its effect: the holds of the queue (a pause, a freeze, a
//! closed window) and what the queue asks of a pull request to enter. A command goes through the same
//! questions the queue asks of its own pushes and entries, and says what it was told.
mod fake_github;

use fake_github::*;
use merge_queue::gh::commands_io::Commands;
use queue_settings::{Freeze, Requirements, Settings};

const LABEL: &str = "ready-to-merge";
const T_NOW: u64 = T0 + 500;

fn dir(name: &str) -> String {
    let d = format!("{}/gates-{name}", env!("CARGO_TARGET_TMPDIR"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// main moved on after PR 1 was cut from it: the pull request is behind.
fn behind() -> Shared {
    let w = shared();
    {
        let mut g = lock(&w);
        let root = g.mk(&[], &[("a.txt", "1")], &[], "root");
        g.branch("main", &root);
        let f1 = g.mk(&[&root], &[("b.txt", "2")], &[], "one");
        g.branch("feat", &f1);
        g.open_pr(1, "feat", "main", "carol");
        let m2 = g.mk(&[&root], &[("c.txt", "3")], &[], "main moves");
        g.branch("main", &m2);
    }
    w
}

fn settings() -> Settings {
    Settings { commands: true, enabled: true, label: LABEL.into(), bot_name: "bot".into(), commands_permission: "write".into(), ..Settings::default() }
}

fn pass(c: &mut Commands, set: &Settings, d: &str) -> Vec<String> {
    c.pass(set, &[], &["o/r".to_string()], "t", d, true, &rfc(T_NOW), &rfc(T_NOW - 86400))
}

/// Say `text` as alice (who may write) on pull request 1, run a pass, and return what the bot answered.
fn say(w: &Shared, set: &Settings, d: &str, text: &str) -> String {
    let mut c = Commands::with_fake("bot", "o/r", true, LABEL, fake_for(w));
    pass(&mut c, set, d);
    lock(w).comment(1, "alice", text);
    let before = lock(w).comments.len();
    pass(&mut c, set, d);
    let g = lock(w);
    g.comments[before..].iter().filter(|c| c.2 == "bot").map(|c| c.3.clone()).collect::<Vec<_>>().join("\n")
}

#[test]
fn a_queue_command_on_a_pull_request_whose_requirement_is_unmet_labels_it_and_says_what_it_lacks() {
    let w = behind();
    let set = Settings { enter: Requirements { labels: vec!["reviewed".into()], ..Default::default() }, ..settings() };
    let answer = say(&w, &set, &dir("unmet"), "@bot queue");
    assert!(answer.contains("reviewed"), "the requirement is named in the answer: {answer}: {:?}", lock(&w).writes);
    assert!(answer.contains("waits outside the queue"), "the answer does not promise a merge: {answer}");
    assert!(lock(&w).labels(1).contains(&LABEL.to_string()), "the label is on: the queue decides when it enters");
    assert_eq!(lock(&w).did("update-branch"), 0, "and nothing is landed or pushed");
    // Met: the answer says nothing of it.
    let w = behind();
    lock(&w).prs.get_mut(&1).unwrap().labels.push("reviewed".into());
    let answer = say(&w, &set, &dir("met"), "@bot queue");
    assert!(!answer.contains("waits outside the queue"), "{answer}");
}

#[test]
fn update_and_rebase_wait_while_a_freeze_holds_and_go_when_it_does_not() {
    for name in ["update", "rebase"] {
        // Frozen: nothing is pushed, and the answer says why.
        let w = behind();
        let set = Settings { freeze: vec![Freeze { reason: Some("release week".into()), ..Default::default() }], ..settings() };
        let answer = say(&w, &set, &dir(&format!("frozen-{name}")), &format!("@bot {name}"));
        assert!(answer.contains("not done") && answer.contains("release week"), "{name}: {answer}");
        {
            let g = lock(&w);
            assert_eq!(g.did("update-branch") + g.did("git/refs/heads"), 0, "{name}: nothing was written into the pull request's branch: {:?}", g.applied);
        }
        // Not frozen: the same command goes through.
        let w = behind();
        let answer = say(&w, &settings(), &dir(&format!("open-{name}")), &format!("@bot {name}"));
        assert!(!answer.contains("not done"), "{name}: {answer}");
        let g = lock(&w);
        assert!(g.did("update-branch") + g.did("git/refs/heads") > 0, "{name}: the branch was updated: {:?}", g.applied);
    }
}

#[test]
fn a_pause_holds_the_pushes_of_the_commands_too() {
    let w = behind();
    let d = dir("paused");
    merge_queue::holds::pause(&d, Some("o/r"), None, "maintenance", T_NOW).expect("a pause is written");
    let answer = say(&w, &settings(), &d, "@bot update");
    assert!(answer.contains("paused") && answer.contains("maintenance"), "{answer}");
    assert_eq!(lock(&w).did("update-branch"), 0);
}

#[test]
fn a_label_that_could_not_be_taken_off_after_a_push_stays_owed_and_is_taken_off_when_it_can() {
    let w = behind();
    let set = settings();
    let d = dir("void-retry");
    let mut c = Commands::with_fake("bot", "o/r", true, LABEL, fake_for(&w));
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot queue");
    pass(&mut c, &set, &d);
    assert!(lock(&w).labels(1).contains(&LABEL.to_string()), "queued");
    // Different content is pushed, and GitHub refuses the label's removal at first.
    {
        let mut g = lock(&w);
        g.push(1, &[("evil.txt", "x")], "another change");
        g.fail_all = Some("labels/ready-to-merge".into());
    }
    let before = lock(&w).comments.len();
    pass(&mut c, &set, &d);
    assert!(lock(&w).labels(1).contains(&LABEL.to_string()), "the removal failed, so the label is still on");
    let said: Vec<String> = lock(&w).comments[before..].iter().map(|c| c.3.clone()).collect();
    assert!(said.iter().all(|s| !s.contains("is void")), "a removal that did not happen is not reported as done: {said:?}");
    // It is tried again on the next pass and then done and said.
    lock(&w).fail_all = None;
    pass(&mut c, &set, &d);
    assert!(!lock(&w).labels(1).contains(&LABEL.to_string()), "the label came off on the retry");
    let said: Vec<String> = lock(&w).comments[before..].iter().map(|c| c.3.clone()).collect();
    assert!(said.iter().any(|s| s.contains("is void")), "{said:?}");
}

#[test]
fn a_commit_the_queue_pushed_once_does_not_vouch_for_other_content_when_it_is_restored() {
    let w = behind();
    let set = settings();
    let d = dir("restored");
    let mut c = Commands::with_fake("bot", "o/r", true, LABEL, fake_for(&w));
    pass(&mut c, &set, &d);
    lock(&w).push(1, &[("more.txt", "2")], "a second commit");
    // A squash by the queue leaves S; then the author pushes A and queues A; then S is restored.
    lock(&w).comment(1, "alice", "@bot squash");
    pass(&mut c, &set, &d);
    let s = lock(&w).prs[&1].head_sha.clone();
    assert!(lock(&w).did("git/commits") > 0, "the squash was made: {:?}", lock(&w).applied);
    let a = lock(&w).push(1, &[("a-only.txt", "A")], "A");
    lock(&w).comment(1, "alice", "@bot queue");
    pass(&mut c, &set, &d);
    assert!(lock(&w).labels(1).contains(&LABEL.to_string()), "queued at A");
    lock(&w).move_head(1, &s);
    pass(&mut c, &set, &d);
    assert_ne!(s, a);
    assert!(!lock(&w).labels(1).contains(&LABEL.to_string()), "S holds other content than A, so the command given for A is void");
}

/// A world where `@bot <cmd>` writes into the pull request's branch: the number of the read that prepares the write
/// (the comparison, the backup of the old head), after the first look at the holds (requests are counted from the start of the world, which two such worlds repeat alike).
fn request_to_hold_before(build: fn() -> Shared, cmd: &str, writes: &str, prepared_by: &str) -> usize {
    let w = build();
    let _ = say(&w, &settings(), &dir("probe"), &format!("@bot {cmd}"));
    let g = lock(&w);
    let write = g.log.iter().position(|(m, p)| m != "GET" && p.contains(writes)).unwrap_or_else(|| panic!("{cmd} wrote no `{writes}`: {:?}", g.log));
    let prep = g.log[..write].iter().rposition(|(m, p)| m == "GET" && p.contains(prepared_by)).unwrap_or_else(|| panic!("{cmd} read no `{prepared_by}`: {:?}", g.log));
    prep + 1
}

fn two_commits_behind() -> Shared {
    let w = behind();
    lock(&w).push(1, &[("more.txt", "2")], "a second commit");
    w
}

#[test]
fn a_hold_that_starts_while_a_push_is_prepared_stops_the_write() {
    let cases: [(fn() -> Shared, &str, &str, &str); 3] = [(behind, "update", "update-branch", "compare"), (behind, "rebase", "update-branch", "compare"), (two_commits_behind, "squash", "git/refs/heads", "squashed")];
    for (build, cmd, writes, prepared_by) in cases {
        let at = request_to_hold_before(build, cmd, writes, prepared_by);
        let w = build();
        let d = dir(&format!("late-{cmd}"));
        let set = settings();
        let mut c = Commands::with_fake("bot", "o/r", true, LABEL, fake_for(&w));
        pass(&mut c, &set, &d);
        lock(&w).comment(1, "alice", &format!("@bot {cmd}"));
        let d2 = d.clone();
        // The pause comes while the push is prepared, long after the first look at the holds.
        lock(&w).hook = Some((at, Box::new(move |_: &mut World| {
            merge_queue::holds::pause(&d2, Some("o/r"), None, "maintenance", T_NOW).expect("a pause is written");
        })));
        let before = lock(&w).comments.len();
        pass(&mut c, &set, &d);
        let g = lock(&w);
        assert!(g.hook.is_none(), "{cmd}: the pause was made in the middle of the run");
        assert_eq!(g.did(writes), 0, "{cmd}: nothing was written into the branch after the pause: {:?}", g.applied);
        let said = g.comments[before..].iter().map(|c| c.3.clone()).collect::<Vec<_>>().join("\n");
        assert!(said.contains("paused") && said.contains("maintenance"), "{cmd}: {said}");
    }
}

/// A pull request from `release` into `main`, two commits, no queue label.
fn from_a_base() -> Shared {
    let w = shared();
    {
        let mut g = lock(&w);
        let root = g.mk(&[], &[("a.txt", "1")], &[], "root");
        g.branch("main", &root);
        let r1 = g.mk(&[&root], &[("b.txt", "2")], &[], "one");
        let r2 = g.mk(&[&r1], &[("c.txt", "3")], &[], "two");
        g.branch("release", &r2);
        g.open_pr(1, "release", "main", "carol");
    }
    w
}

#[test]
fn a_pull_request_whose_head_is_a_paused_base_is_held_and_one_from_the_default_branch_is_refused() {
    // Only `release` is paused; `main`, which the pull request goes into, is open.
    let w = from_a_base();
    let d = dir("head-is-base");
    merge_queue::holds::pause(&d, Some("o/r"), Some("release"), "release freeze", T_NOW).unwrap();
    let answer = say(&w, &settings(), &d, "@bot squash");
    assert!(answer.contains("paused") && answer.contains("release freeze"), "{answer}");
    assert_eq!(lock(&w).did("git/refs/heads"), 0, "the paused base was not rewritten: {:?}", lock(&w).applied);
    // The default branch as a head, whatever its spelling, is never written into.
    for head in ["main", "Main"] {
        let w = shared();
        {
            let mut g = lock(&w);
            let root = g.mk(&[], &[("a.txt", "1")], &[], "root");
            g.branch("main", &root);
            let f = g.mk(&[&root], &[("b.txt", "2")], &[], "one");
            g.branch("dev", &f);
            let f2 = g.mk(&[&f], &[("c.txt", "3")], &[], "two");
            g.branch(head, &f2);
            g.open_pr(1, head, "dev", "carol");
        }
        let answer = say(&w, &settings(), &dir(&format!("default-{head}")), "@bot update");
        assert!(answer.contains("not done") && answer.contains("default branch"), "{head}: {answer}");
        assert_eq!(lock(&w).did("update-branch"), 0, "{head}");
    }
}
