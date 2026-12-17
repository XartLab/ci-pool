//! Each merge method under a pause, a freeze and a closed merge window (`core::freeze`): whole
//! passes of `core::step` over the scripted GitHub, the `Writer` itself as the hub and its rules
//! read from `holds.json` and the settings as the queue reads them (`holds::Source`). While a hold
//! is in force nothing is written into the pull request's branch or the base, nothing is owed, and
//! the batch (or, for the methods that rebase, the pull request not rebased) waits; once it lifts,
//! the pull request lands. What a landing left to close (a squash) is closed under a hold too: it
//! is no push and no merge, the commit is on the base already.
use super::fake::{writer, GitHub, Shared, REPO};
use super::Writer;
use crate::core::{self, Backoff, Did, Hub, Limits, State};
use crate::holds::{self, NewFreeze, Source};
use crate::method::How;
use queue_settings::{MergeMethod, Schedule, Settings};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hold {
    Pause,
    Freeze,
    Window,
}

const METHODS: [(MergeMethod, bool); 6] = [
    (MergeMethod::Merge, false),
    (MergeMethod::Squash, false),
    (MergeMethod::MergeBatch, false),
    (MergeMethod::Rebase, false),
    (MergeMethod::FastForward, false),
    (MergeMethod::Merge, true),
];

fn lim(batch_max: usize) -> Limits {
    Limits { batch_max, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: crate::core::Plan::TODAY }
}

/// A folder of its own for `holds.json`, outside the crate.
fn dir(name: &str) -> String {
    let d = std::env::temp_dir().join(format!("mq-held-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.to_string_lossy().replace('\\', "/")
}

/// A merge window that is never open: it closed in 2000.
fn closed() -> Schedule {
    Schedule { name: Some("nightly".into()), ends: Some("2000-01-01T00:00".into()), ..Schedule::default() }
}

fn settings(method: MergeMethod, update_rebase: bool, window: bool) -> Settings {
    Settings { merge_method: method, update_method_rebase: update_rebase, schedule: if window { vec![closed()] } else { Vec::new() }, ..Settings::default() }
}

/// Put `hold` in force for the queue of `o/r` on `main` at `now`.
fn hold_on(hold: Hold, dir: &str, now: u64) {
    match hold {
        Hold::Pause => drop(holds::pause(dir, Some(REPO), Some("main"), "release in progress", now).unwrap()),
        Hold::Freeze => drop(holds::freeze_create(dir, &NewFreeze { reason: Some("code freeze".into()), ..NewFreeze::default() }, now).unwrap()),
        // The window is in the settings (`settings(.., true)`).
        Hold::Window => {}
    }
}

/// Lift it: a resume, the freeze deleted, the schedule taken out of the config.
fn hold_off(hold: Hold, w: &mut Writer, set: &Settings, dir: &str, now: u64) {
    match hold {
        Hold::Pause => drop(holds::resume(dir, Some(REPO), Some("main"), now).unwrap()),
        Hold::Freeze => drop(holds::freeze_delete(dir, "f1", Some("the release is out"), now).unwrap()),
        Hold::Window => w.0.rulebook.source = Some(Source::new(&Settings { schedule: Vec::new(), ..set.clone() }, dir, REPO, "main")),
    }
}

/// One pass at `t`, as `lib::tick` makes it: the listing read afresh, then one step.
fn pass(w: &mut Writer, state: &mut State, lim: &Limits, t: u64) -> Result<Did, String> {
    w.0.shared().begin_pass();
    let queued = w.ready()?;
    core::step(state, w, lim, t, &queued)
}

/// #1 changes `a`, and `main` has a commit #1 lacks: the methods that rebase have something to push.
fn behind() -> GitHub {
    let mut g = GitHub::new();
    g.pr(1, &[("a", "1")]);
    g.push_main(&[("m", "2")]);
    g
}

fn written_to(g: &GitHub, what: &str) -> Vec<String> {
    g.writes.iter().filter(|w| w.contains(what)).cloned().collect()
}

fn run(method: MergeMethod, update_rebase: bool, hold: Hold) {
    let case = format!("{method:?} update_method_rebase={update_rebase} under {hold:?}");
    let d = dir(&format!("{method:?}-{update_rebase}-{hold:?}"));
    let set = settings(method, update_rebase, hold == Hold::Window);
    let how = How::of(&set);
    let rebases = how.rebases();
    let s: Shared = Arc::new(Mutex::new(behind()));
    let (main, head) = { let g = s.lock().unwrap(); (g.refs["main"].clone(), g.pulls[&1]["head"]["sha"].clone()) };
    let mut w = writer(&s, how);
    w.0.rulebook.source = Some(Source::new(&set, &d, REPO, "main"));
    let lim = lim(if rebases { 1 } else { 4 });
    let mut state = State::default();
    hold_on(hold, &d, 0);
    let mut last = Ok(Did::Idle);
    for t in 1..=6 {
        last = pass(&mut w, &mut state, &lim, t * 1000);
        assert!(last.is_ok(), "{case}: pass {t}: {last:?}");
    }
    {
        let g = s.lock().unwrap();
        assert_eq!(g.refs["main"], main, "{case}: the base moved");
        assert_eq!(g.pulls[&1]["head"]["sha"], head, "{case}: the pull request's branch was written");
        assert!(written_to(&g, "/git/refs/heads/main").is_empty(), "{case}: {:?}", g.writes);
        // The rebase is the one mutation: a write to GraphQL.
        assert!(written_to(&g, "POST /graphql").is_empty(), "{case}: {:?}", g.writes);
        assert_eq!(g.pulls[&1]["state"], "open", "{case}");
    }
    assert!(state.closing.is_empty(), "{case}: owed {:?}", state.closing);
    match (hold, rebases) {
        // A pause: nothing is built or tested.
        (Hold::Pause, _) => {
            assert!(matches!(last, Ok(Did::Paused(_))), "{case}: {last:?}");
            assert!(state.cur.is_none(), "{case}: {:?}", state.cur);
        }
        // A freeze or a closed window: the pull request is not rebased (that is a push into its
        // branch, held as the landing is), and waits without a try.
        (_, true) => {
            let u = state.unrebased.get(&1).unwrap_or_else(|| panic!("{case}: not waiting: {last:?} {:?}", state.cur));
            assert_eq!(u.tries, 0, "{case}: a hold is not a refusal");
            assert!(state.cur.is_none(), "{case}: {:?}", state.cur);
        }
        // A freeze or a closed window: the batch was built on the queue's own branches and tested,
        // and waits, green, to land.
        (_, false) => {
            assert!(matches!(last, Ok(Did::Frozen(_)) | Ok(Did::Scheduled(..))), "{case}: {last:?}");
            assert_eq!(state.cur.as_ref().map(|b| b.prs.clone()), Some(vec![1]), "{case}");
        }
    }
    hold_off(hold, &mut w, &set, &d, 7000);
    let mut landed = false;
    for t in 8..=20 {
        let did = pass(&mut w, &mut state, &lim, t * 1000);
        assert!(did.is_ok(), "{case}: pass {t} after the hold: {did:?}");
        if matches!(did, Ok(Did::Merged(ref p)) if p == &vec![1]) {
            landed = true;
            break;
        }
    }
    assert!(landed, "{case}: did not land once the hold lifted: {:?} {:?}", state.cur, state.unrebased);
    let g = s.lock().unwrap();
    assert_ne!(g.refs["main"], main, "{case}");
    assert_eq!(written_to(&g, "POST /graphql").len(), usize::from(rebases), "{case}: {:?}", g.writes);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn under_a_pause_no_method_writes_a_branch_or_the_base_and_each_lands_after_the_resume() {
    for (m, u) in METHODS {
        run(m, u, Hold::Pause);
    }
}

#[test]
fn under_a_freeze_no_method_writes_a_branch_or_the_base_and_each_lands_once_it_is_deleted() {
    for (m, u) in METHODS {
        run(m, u, Hold::Freeze);
    }
}

#[test]
fn outside_its_merge_window_no_method_writes_a_branch_or_the_base_and_each_lands_once_it_opens() {
    for (m, u) in METHODS {
        run(m, u, Hold::Window);
    }
}

/// A squash landed and its close was refused; then a hold comes. The close is settled at the next
/// pass that is due all the same: it is no push and no merge, its commit is on the base already.
#[test]
fn a_squash_landed_before_a_hold_is_closed_under_it() {
    for hold in [Hold::Pause, Hold::Freeze, Hold::Window] {
        let d = dir(&format!("owed-{hold:?}"));
        let set = settings(MergeMethod::Squash, false, false);
        let mut g = GitHub::new();
        g.pr(1, &[("a", "1")]);
        g.refuse.insert("PATCH /repos/o/r/pulls/1".into());
        let s: Shared = Arc::new(Mutex::new(g));
        let mut w = writer(&s, How::of(&set));
        w.0.rulebook.source = Some(Source::new(&set, &d, REPO, "main"));
        let (lim, mut state) = (lim(4), State::default());
        assert_eq!(pass(&mut w, &mut state, &lim, 1), Ok(Did::Started(vec![1])), "{hold:?}");
        assert_eq!(pass(&mut w, &mut state, &lim, 2), Ok(Did::Merged(vec![1])), "{hold:?}");
        assert_eq!(state.closing.iter().map(|c| c.number).collect::<Vec<_>>(), [1], "{hold:?}: the close was refused, so it is owed");
        let main = s.lock().unwrap().refs["main"].clone();
        hold_on(hold, &d, 3);
        if hold == Hold::Window {
            w.0.rulebook.source = Some(Source::new(&settings(MergeMethod::Squash, false, true), &d, REPO, "main"));
        }
        s.lock().unwrap().refuse.clear();
        let did = pass(&mut w, &mut state, &lim, 100_000);
        assert!(did.is_ok(), "{hold:?}: {did:?}");
        let g = s.lock().unwrap();
        assert_eq!((g.pulls[&1]["state"].as_str(), &g.refs["main"]), (Some("closed"), &main), "{hold:?}");
        assert!(state.closing.is_empty(), "{hold:?}: {:?}", state.closing);
        let _ = std::fs::remove_dir_all(&d);
    }
}
