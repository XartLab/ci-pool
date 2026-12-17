//! The commands of one pull request count in the order they were written (a newer `dequeue` always
//! wins over an older `queue`, and nothing older than the last command obeyed is obeyed), and a
//! stop goes first without being unbounded: it is still held to the person's allowance and to the
//! repository's write ceiling.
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
    let d = format!("{}/stops-{name}", env!("CARGO_TARGET_TMPDIR"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// `n` open pull requests (1..=n), each on its own branch, by carol.
fn world(n: u64) -> Shared {
    let w = shared();
    {
        let mut g = lock(&w);
        let root = g.mk(&[], &[("a.txt", "1")], &[], "root");
        g.branch("main", &root);
        for i in 1..=n {
            let f = g.mk(&[&root], &[("a.txt", &format!("f{i}"))], &[], "one");
            g.branch(&format!("feat{i}"), &f);
            g.open_pr(i, &format!("feat{i}"), "main", "carol");
        }
    }
    w
}

fn commands(w: &Shared) -> Commands {
    Commands::with_fake("bot", "o/r", true, LABEL, fake_for(w))
}

fn pass(c: &mut Commands, set: &Settings, d: &str) -> Vec<String> {
    c.pass(set, &[], &["o/r".to_string()], "t", d, true, &rfc(T_NOW), &rfc(T_NOW - 86400))
}

fn label_writes(g: &World) -> usize {
    g.applied.iter().filter(|a| a.contains("/labels")).count()
}

#[test]
fn an_older_queue_does_not_defeat_a_newer_dequeue_nor_an_older_requeue() {
    for older in ["queue", "requeue"] {
        let w = world(1);
        let (d, set) = (dir("older"), settings());
        let mut c = commands(&w);
        pass(&mut c, &set, &d);
        lock(&w).comment(1, "alice", &format!("@bot {older}"));
        lock(&w).comment(1, "alice", "@bot dequeue");
        pass(&mut c, &set, &d);
        pass(&mut c, &set, &d);
        let g = lock(&w);
        assert!(g.labels(1).is_empty(), "{older} then dequeue: the older one won: {:?}", g.labels(1));
        assert_eq!(label_writes(&g), 0, "{older} then dequeue: the label was touched: {:?}", g.applied);
    }
}

#[test]
fn a_newer_queue_after_a_dequeue_still_queues_and_a_dequeue_held_back_still_beats_the_older_queue() {
    let w = world(1);
    let (d, set) = (dir("newer"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot dequeue");
    lock(&w).comment(1, "alice", "@bot queue");
    pass(&mut c, &set, &d);
    assert_eq!(lock(&w).labels(1), vec![LABEL.to_string()], "the newer queue wins");
    // A stop that has to wait for the budget is still newer than a queue before it.
    let w = world(1);
    let (d, set) = (dir("held"), settings());
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    lock(&w).comment(1, "alice", "@bot queue");
    lock(&w).comment(1, "alice", "@bot dequeue");
    pass(&mut c, &Settings { writes_per_minute: 0, ..set.clone() }, &d);
    c.skew(4000);
    pass(&mut c, &set, &d);
    pass(&mut c, &set, &d);
    assert!(lock(&w).labels(1).is_empty(), "the held stop lost to the older queue: {:?}", lock(&w).labels(1));
}

#[test]
fn a_stop_is_first_but_held_to_the_allowance_and_the_write_ceiling() {
    // The allowance: eleven stops from one person on eleven pull requests, ten allowed.
    let w = world(11);
    let (d, set) = (dir("allowance"), settings());
    for n in 1..=11 {
        lock(&w).prs.get_mut(&n).unwrap().labels.push(LABEL.into());
    }
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    for n in 1..=11 {
        lock(&w).comment(n, "alice", "@bot dequeue");
    }
    for _ in 0..3 {
        pass(&mut c, &set, &d);
    }
    let left = (1..=11).filter(|n| !lock(&w).labels(*n).is_empty()).count();
    assert_eq!(left, 1, "ten stops run, the eleventh is over the allowance of {} in ten minutes", set.commands_per_ten_minutes);
    // The ceiling: with room for four writes a minute the stops do not write more than four in it.
    let w = world(11);
    let (d, set) = (dir("ceiling"), Settings { commands_per_ten_minutes: 100, writes_per_minute: 4, ..settings() });
    for n in 1..=11 {
        lock(&w).prs.get_mut(&n).unwrap().labels.push(LABEL.into());
    }
    let mut c = commands(&w);
    pass(&mut c, &set, &d);
    for n in 1..=11 {
        lock(&w).comment(n, "alice", "@bot dequeue");
    }
    for _ in 0..3 {
        pass(&mut c, &set, &d);
    }
    let g = lock(&w);
    assert!(g.applied.len() <= 4, "{} writes in one minute with a ceiling of 4: {:?}", g.applied.len(), g.applied);
}

// ---- the check boxes ---------------------------------------------------------------------------

/// A pull request that carries the label and has the queue's check boxes; then the label is taken off
/// and the box ticked. Returns the id of the comment with the boxes.
fn ticked_world(w: &Shared, c: &mut Commands, set: &Settings, d: &str) -> u64 {
    pass(c, set, d);
    {
        let mut g = lock(w);
        g.prs.get_mut(&1).unwrap().labels.push(LABEL.into());
        g.touch(1);
    }
    pass(c, set, d);
    let id = lock(w).comments.iter().find(|x| x.3.contains("ci-pool:controls")).map(|x| x.0).expect("the boxes were posted");
    {
        let mut g = lock(w);
        g.prs.get_mut(&1).unwrap().labels.clear();
        g.touch(1);
        g.edit_comment(id, "<!-- ci-pool:controls -->\n- [x] Queue this pull request once it meets the queue conditions\n");
    }
    id
}

fn boxes_set() -> Settings {
    Settings { queue_controls_comment: true, ..settings() }
}

#[test]
fn a_ticked_box_whose_enqueue_could_not_be_written_is_not_lost() {
    let w = world(1);
    let (d, set) = (dir("tick-lost"), boxes_set());
    let mut c = commands(&w);
    let id = ticked_world(&w, &mut c, &set, &d);
    // No writes fit: the tick is seen and cannot be run.
    for _ in 0..2 {
        pass(&mut c, &Settings { writes_per_minute: 0, ..set.clone() }, &d);
    }
    assert!(lock(&w).labels(1).is_empty());
    for _ in 0..3 {
        c.skew(4000);
        pass(&mut c, &set, &d);
    }
    let g = lock(&w);
    assert_eq!(g.labels(1), vec![LABEL.to_string()], "the tick was lost");
    assert!(g.comments.iter().any(|x| x.0 == id && !x.3.contains("[x]")), "the box was reset");
}

#[test]
fn a_ticked_box_is_obeyed_once_when_its_reset_fails_for_a_while_and_a_person_removes_the_label() {
    let w = world(1);
    let (d, set) = (dir("tick-once"), boxes_set());
    let mut c = commands(&w);
    let id = ticked_world(&w, &mut c, &set, &d);
    // Somebody's earlier command cannot be dealt with yet (its permission cannot be read): the cursor stays behind the tick.
    lock(&w).comment(1, "alice", "@bot refresh");
    lock(&w).fail_reads = Some("/collaborators/alice".into());
    lock(&w).fail_all = Some(format!("/issues/comments/{id}"));
    for _ in 0..2 {
        c.skew(4000);
        pass(&mut c, &set, &d);
    }
    let label_requests = |g: &World| g.applied.iter().filter(|a| a.starts_with("POST") && a.contains("/issues/1/labels")).count();
    {
        let g = lock(&w);
        assert_eq!(label_requests(&g), 0, "run before the box could be reset: {:?}", g.applied);
    }
    lock(&w).fail_all = None;
    for _ in 0..2 {
        c.skew(4000);
        pass(&mut c, &set, &d);
    }
    assert_eq!(lock(&w).labels(1), vec![LABEL.to_string()], "queued by the tick once the box is reset");
    lock(&w).prs.get_mut(&1).unwrap().labels.clear();
    lock(&w).touch(1);
    for _ in 0..3 {
        c.skew(4000);
        pass(&mut c, &set, &d);
    }
    let g = lock(&w);
    assert!(g.labels(1).is_empty(), "the same tick was obeyed again: {:?}", g.labels(1));
    assert_eq!(label_requests(&g), 1, "{:?}", g.applied);
}

#[test]
fn a_tick_that_cannot_be_recorded_is_not_passed_over() {
    let w = world(1);
    let (d, set) = (dir("tick-save"), boxes_set());
    let mut c = commands(&w);
    let id = ticked_world(&w, &mut c, &set, &d);
    std::fs::create_dir_all(format!("{d}/commands/o_r.json.tmp")).unwrap();
    for _ in 0..3 {
        c.skew(4000);
        pass(&mut c, &set, &d);
    }
    assert!(lock(&w).labels(1).is_empty(), "run without a record of it");
    std::fs::remove_dir_all(format!("{d}/commands/o_r.json.tmp")).unwrap();
    for _ in 0..3 {
        c.skew(4000);
        pass(&mut c, &set, &d);
    }
    let g = lock(&w);
    assert_eq!(g.labels(1), vec![LABEL.to_string()], "taken once it can be recorded");
    assert!(g.comments.iter().any(|x| x.0 == id && !x.3.contains("[x]")), "and reset");
}
