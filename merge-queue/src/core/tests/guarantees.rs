//! What the queue promises however a batch fails: every pull request that breaks CI leaves, none
//! that does not is taken out with it, none is lost or in two places, and nothing is ejected on
//! a guess.
use super::*;
use queue_settings::{Mode, Split};

fn lim(split: Split, parallel: usize) -> Limits {
    Limits { batch_max: 6, reuse_red: false, plan: Plan { split, parallel, ..Plan::TODAY }, ..LIM }
}

/// Step until the queue is idle, checking after each step that no pull request is in two places.
fn settle(st: &mut State, hub: &mut Fake, lim: &Limits, what: &str) -> Vec<Did> {
    let mut log = Vec::new();
    for t in 0..400 {
        let d = step(st, hub, lim, t).unwrap();
        let mut seen: Vec<u64> = st.flight_prs();
        seen.extend(st.pending.iter().flat_map(|p| p.prs.iter()));
        let n = seen.len();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(n, seen.len(), "{what}: a pull request is in two places after {d:?}: cur={:?} spec={:?} pending={:?}", st.cur, st.spec, st.pending);
        if matches!(d, Did::Idle) {
            return log;
        }
        log.push(d);
    }
    panic!("{what}: the queue did not settle: {log:?}");
}

fn ejected(hub: &Fake) -> Vec<u64> {
    let mut v: Vec<u64> = hub.ejected.iter().map(|e| e.0).collect();
    v.sort_unstable();
    v
}

#[test]
fn a_bad_pull_request_takes_no_innocent_one_out_with_it() {
    // PR1 is the only bad one. Its part fails alone; PR6, set aside, and the parts after it did nothing.
    for split in [Split::OneByOne, Split::Multiway] {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4, 5, 6]));
        hub.bad.insert(1);
        let log = settle(&mut st, &mut hub, &lim(split, 1), &format!("{split:?}"));
        assert_eq!(ejected(&hub), vec![1], "{split:?}: {log:?}");
        assert_eq!(hub.base, vec![2, 3, 4, 5, 6], "{split:?}");
    }
}

#[test]
fn the_pull_request_set_aside_is_tested_when_the_cut_it_was_set_aside_by_cannot_vouch_for_it() {
    // PR4 is the culprit and leaves while its part waits: the parts that are left all pass, but
    // that says nothing of PR6, which was never tested on its own. It is tested, and it lands.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4, 5, 6]));
    hub.bad.insert(4);
    let lim = lim(Split::Multiway, 1);
    for t in 0..2 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    hub.ready.retain(|n| *n != 4);
    settle(&mut st, &mut hub, &lim, "member left");
    assert_eq!(ejected(&hub), Vec::<u64>::new(), "{:?}", hub.ejected);
    assert_eq!(hub.base, vec![1, 2, 3, 5, 6]);
}

#[test]
fn a_batch_that_failed_without_a_verdict_does_not_blame_the_one_set_aside() {
    // The batch timed out: nothing says PR6 broke it, so it is tested, and it passes.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    let lim = Limits { timeout_secs: 100, ..lim(Split::Multiway, 1) };
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    assert!(matches!(step(&mut st, &mut hub, &lim, 500).unwrap(), Did::Split(..)));
    hub.ci = None;
    settle(&mut st, &mut hub, &lim, "timeout");
    assert_eq!(ejected(&hub), Vec::<u64>::new());
    assert_eq!(hub.base, vec![1, 2, 3]);
}

#[test]
fn the_pull_request_set_aside_is_still_the_culprit_when_a_real_failure_is_cleared_by_every_part() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4, 5, 6]));
    hub.bad.insert(6);
    let log = settle(&mut st, &mut hub, &lim(Split::Multiway, 3), "culprit aside");
    assert_eq!(ejected(&hub), vec![6], "{log:?}");
    assert!(!log.iter().any(|d| *d == Did::Started(vec![6])), "never tested on its own: {log:?}");
}

/// The landing of what was tested is the step in which GitHub shows a pull request pushed to: its new commit is what the
/// step reads of it fresh, and the listing the queue goes on with next time shows it too.
fn push_during_the_landing(st: &mut State, hub: &mut Fake, lim: &Limits, n: u64, t0: u64) -> Vec<Did> {
    hub.bad.remove(&n);
    hub.fresh_over.insert(n, Now { open: true, base: "main".into(), head: format!("pushed-{n}"), labels: vec!["ready-to-merge".into()], ..Now::default() });
    let mut log = Vec::new();
    for t in t0..t0 + 6 {
        let d = step(st, hub, lim, t).unwrap();
        let landed = matches!(d, Did::Merged(_));
        log.push(d);
        if landed {
            break;
        }
    }
    hub.fresh_over.remove(&n);
    hub.pushed.insert(n);
    log
}

/// Finding 17 of the seventh review: what a last round of a split left untested leaves when the batch is resolved, but a
/// pull request pushed to meanwhile is not the one that was left (only its number was kept).
#[test]
fn a_pull_request_pushed_to_after_a_last_round_left_it_untested_is_not_taken_out_for_its_old_commit() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    hub.bad.insert(3);
    let lim = Limits { batch_max: 3, reuse_red: false, plan: Plan { split: Split::OneByOne, rounds_cap: Some(1), parallel: 1, ..Plan::TODAY }, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Split(..)));
    let during = push_during_the_landing(&mut st, &mut hub, &lim, 3, 2);
    assert!(during.contains(&Did::Merged(vec![1])), "{during:?}");
    let log = settle(&mut st, &mut hub, &lim, "the replacement head");
    assert_eq!(ejected(&hub), vec![2], "only the one that is still what was left untested: {during:?} {log:?} {:?}", hub.ejected);
    assert!(hub.base.contains(&1) && hub.base.contains(&3) && st.dropped.is_empty(), "{:?} {:?}", hub.base, st.dropped);
}

/// ... and the one a split set aside and named the culprit of its old commit, when it was pushed to after the listing the step
/// began with.
#[test]
fn a_pull_request_set_aside_that_was_pushed_to_after_the_listing_is_not_named_the_culprit_of_its_old_commit() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.bad.insert(2);
    let lim = Limits { batch_max: 2, reuse_red: false, plan: Plan { split: Split::OneByOne, parallel: 1, ..Plan::TODAY }, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2]));
    assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Split(..)));
    let during = push_during_the_landing(&mut st, &mut hub, &lim, 2, 2);
    assert!(during.contains(&Did::Merged(vec![1])), "{during:?}");
    let log = settle(&mut st, &mut hub, &lim, "the replacement head");
    assert_eq!(ejected(&hub), Vec::<u64>::new(), "{during:?} {log:?} {:?}", hub.ejected);
    assert!(hub.base.contains(&2), "the new commit of it is tested and lands: {:?}", hub.base);
}

#[test]
fn every_bad_pull_request_is_ejected_and_no_good_one_for_every_mix_strategy_and_number_of_checks() {
    let all: Vec<u64> = (1..=6).collect();
    for split in [Split::Bisect, Split::Multiway, Split::OneByOne] {
        for parallel in 1..=3usize {
            for skip in [false, true] {
                for reuse_red in [false, true] {
                    for mask in 0u32..64 {
                        let bad: Vec<u64> = all.iter().copied().filter(|n| mask & (1 << (n - 1)) != 0).collect();
                        let what = format!("{split:?} checks={parallel} skip={skip} reuse_red={reuse_red} bad={bad:?}");
                        let (mut st, mut hub) = (State::default(), Fake::new(&all));
                        hub.bad.extend(bad.iter().copied());
                        let lim = Limits { reuse_red, plan: Plan { skip_intermediate: skip, mode: Mode::Serial, ..lim(split, parallel).plan }, ..lim(split, parallel) };
                        settle(&mut st, &mut hub, &lim, &what);
                        assert_eq!(ejected(&hub), bad, "{what}: every bad one and no good one is ejected: {:?}", hub.ejected);
                        let good: Vec<u64> = all.iter().copied().filter(|n| !bad.contains(n)).collect();
                        let mut landed = hub.base.clone();
                        landed.sort_unstable();
                        assert_eq!(landed, good, "{what}: every good one lands");
                    }
                }
            }
        }
    }
}

#[test]
fn skip_intermediate_results_lands_only_what_the_landing_batch_was_tested_on_top_of() {
    // Four batches in a chain over scopes x, y, z, x. The first failed, the second passed, the third
    // is still running and the fourth passed. The fourth cannot land (the third is not covered by
    // it), and the second alone does not cover what failed in the first: nothing lands.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    let sc = |s: &str| Shape { scopes: [s.to_string()].into(), ..Shape::default() };
    hub.shapes = BTreeMap::from([(1, sc("x")), (2, sc("y")), (3, sc("z")), (4, sc("x"))]);
    let lim = Limits { batch_max: 1, plan: Plan { parallel: 4, skip_intermediate: true, ..Plan::TODAY }, ..LIM };
    hub.ci = Some(Verdict::Pending);
    for t in 0..4 {
        assert!(matches!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Started(_)));
    }
    hub.ci = None;
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Red);
    hub.ci_for.insert(Fake::sha(&[1, 2]), Verdict::Green);
    hub.ci_for.insert(Fake::sha(&[1, 2, 3]), Verdict::Pending);
    hub.ci_for.insert(Fake::sha(&[1, 2, 3, 4]), Verdict::Green);
    let d = step(&mut st, &mut hub, &lim, 5).unwrap();
    assert!(matches!(d, Did::Waiting(_)), "{d:?}");
    assert!(hub.base.is_empty() && hub.ejected.is_empty(), "base {:?} ejected {:?}", hub.base, hub.ejected);
}

/// A chain that lands together (what the batch on top was tested on top of) is judged by the one evaluator once, for
/// every member of every batch of it, on the commit that was tested: a member of a batch below that no longer meets
/// what landing asks leaves, the batches above it with the batch, and nothing of the chain lands.
#[test]
fn a_chain_that_lands_together_is_judged_for_all_its_members_and_one_that_does_not_qualify_stops_it_all() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let sc = |s: &str| Shape { scopes: [s.to_string()].into(), ..Shape::default() };
    hub.shapes = BTreeMap::from([(1, sc("x")), (2, sc("x"))]);
    let lim = Limits { batch_max: 1, plan: Plan { parallel: 2, skip_intermediate: true, ..Plan::TODAY }, ..LIM };
    hub.ci = Some(Verdict::Pending);
    for t in 0..2 {
        assert!(matches!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Started(_)));
    }
    hub.ci = None;
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    hub.ci_for.insert(Fake::sha(&[1, 2]), Verdict::Green);
    hub.merge_held.insert(1, ("2 more approval(s) needed".into(), false));
    let asked = hub.merge_asked.len();
    let d = step(&mut st, &mut hub, &lim, 5).unwrap();
    assert!(matches!(d, Did::CalledOff(_, ref gone) if *gone == vec![1]), "{d:?}");
    assert!(hub.base.is_empty(), "nothing of the chain landed: {:?}", hub.base);
    assert_eq!(hub.ejected, vec![(1, "2 more approval(s) needed".to_string())]);
    assert_eq!(&hub.merge_asked[asked..], [Some(Fake::sha(&[1, 2]))], "asked once for the chain, on the commit that was tested");
    assert_eq!(st.in_flight(), 0, "what was above it went with it");
    hub.merge_held.clear();
    assert_eq!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::Started(vec![2]), "and goes back to the queue, to be tested again");
}

fn fail_first(retries: u32) -> Limits {
    Limits { reuse_red: true, retries, plan: Plan { fail_first: true, ..Plan::TODAY }, ..LIM }
}

/// [1] [2] with 2 bad: the batch fails, and is cut into the parts [1] and [2] (no rerun of the batch).
fn two_parts(lim: &Limits) -> (State, Fake) {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.bad.insert(2);
    hub.check_names.insert(2, vec!["test".into()]);
    step(&mut st, &mut hub, lim, 0).unwrap();
    assert!(matches!(step(&mut st, &mut hub, lim, 1).unwrap(), Did::Split(..)));
    (st, hub)
}

#[test]
fn fail_first_does_not_judge_a_part_while_it_may_still_be_run_again() {
    let lim = fail_first(2);
    let (mut st, mut hub) = two_parts(&lim);
    // The part [1] is innocent, and one check named `test` fails in it once, while the others run.
    hub.retries_left = 5;
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    hub.fail_names_for.insert(Fake::sha(&[1]), vec!["test".into()]);
    let log: Vec<Did> = (2..6).map(|t| step(&mut st, &mut hub, &lim, t).unwrap()).collect();
    assert!(!log.iter().any(|d| matches!(d, Did::StoppedEarly(..))), "{log:?}");
    assert!(hub.called_off.is_empty(), "its runs were not stopped: {:?}", hub.called_off);
    assert!(hub.ejected.is_empty(), "an innocent pull request is not taken out: {:?}", hub.ejected);
}

#[test]
fn a_part_stopped_early_is_not_remembered_as_red() {
    // With no tries left the stopped part is red and is cut, but its runs never finished: a verdict
    // that is not a verdict of the content must not turn the same tree away later (`reuse_red`).
    let lim = fail_first(0);
    let (mut st, mut hub) = two_parts(&lim);
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    hub.fail_names_for.insert(Fake::sha(&[1]), vec!["test".into()]);
    let mut stopped_tree = String::new();
    for t in 2..8 {
        let d = step(&mut st, &mut hub, &lim, t).unwrap();
        if let Some(b) = st.cur.as_ref().filter(|b| !b.stopped.is_empty()) {
            stopped_tree = b.tree.clone();
        }
        if matches!(d, Did::Ejected(..) | Did::Split(..)) {
            break;
        }
    }
    assert!(!stopped_tree.is_empty(), "the part was stopped early");
    assert_eq!(st.recall(&stopped_tree), None, "a stopped run is never remembered as red");
}

#[test]
fn a_call_that_fails_while_a_part_is_started_loses_nothing_of_it() {
    // A part with its round, suspects and the pull requests it settles: GitHub refuses to start its test.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 6]));
    st.pending.push_back(Part { prs: vec![1, 2], round: 2, from: "t0".into(), suspects: vec!["unit".into()], stacked: false, drop_after: vec![9] });
    st.splits.push(Inference::cut(&Build { tip: "t0".into(), prs: vec![1, 2, 6], heads: vec!["h1".into(), "h2".into(), "h6".into()], ..Build::default() }, &[vec![1, 2]], &[6], true));
    let before = st.clone();
    hub.fail_start = true;
    assert!(step(&mut st, &mut hub, &LIM, 0).is_err());
    assert_eq!(st, before, "the part is still there, with all it carries");
    // The next step starts it, and what it carries goes with it.
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Started(vec![1, 2]));
    let b = st.cur.as_ref().unwrap();
    assert_eq!((b.round, b.suspects.clone(), b.drop_after.clone(), st.aside()), (2, vec!["unit".to_string()], vec![9], vec![6]));
}

#[test]
fn a_base_that_moved_builds_again_the_batches_that_settle_other_pull_requests() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    let build = |tip: &str, base: &str, prs: &[u64], drop_after: &[u64]| Build { tip: tip.into(), base_sha: base.into(), prs: prs.to_vec(), drop_after: drop_after.to_vec(), round: 2, from: "t0".into(), ..Build::default() };
    let old = Fake::sha(&[77]);
    st.cur = Some(build("a", &old, &[1], &[]));
    st.spec = vec![build("b", "a", &[2], &[9]), build("c", "b", &[3], &[])];
    let d = step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert_eq!(d, Did::Rebuild(vec![1]));
    let parts: Vec<(Vec<u64>, Vec<u64>)> = st.pending.iter().map(|p| (p.prs.clone(), p.drop_after.clone())).collect();
    assert_eq!(parts, vec![(vec![1], vec![]), (vec![2], vec![9])], "the one that settles PR9 is built again and keeps what it settles; the other goes back to the queue");
    assert!(st.cur.is_none() && st.spec.is_empty());
}

#[test]
fn a_landing_that_finds_the_base_moved_builds_again_the_batches_that_settle_other_pull_requests() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let build = |tip: &str, base: &str, prs: &[u64], drop_after: &[u64]| Build { tip: tip.into(), base_sha: base.into(), prs: prs.to_vec(), drop_after: drop_after.to_vec(), tree: format!("tree-{tip}"), ..Build::default() };
    st.cur = Some(build("a", &Fake::sha(&[]), &[1], &[]));
    st.spec = vec![build("b", "a", &[2], &[9])];
    hub.ci_for.insert("a".into(), Verdict::Green);
    hub.ci_for.insert("b".into(), Verdict::Pending);
    hub.base_moves_once = true;
    let d = step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert_eq!(d, Did::Rebuild(vec![1]), "{d:?}");
    let parts: Vec<(Vec<u64>, Vec<u64>)> = st.pending.iter().map(|p| (p.prs.clone(), p.drop_after.clone())).collect();
    assert_eq!(parts, vec![(vec![1], vec![]), (vec![2], vec![9])]);
}

#[test]
fn the_pull_requests_a_last_round_left_out_are_not_taken_into_a_new_batch_while_they_wait_to_leave() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[5, 7, 9]));
    // PR5's part is under test, and PR9 leaves when it has been resolved: it is in no batch and no part.
    st.cur = Some(Build { tip: "a".into(), base_sha: Fake::sha(&[]), prs: vec![5], drop_after: vec![9], ..Build::default() });
    hub.ci_for.insert("a".into(), Verdict::Pending);
    let lim = Limits { batch_max: 4, plan: Plan { parallel: 2, ..Plan::TODAY }, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![7]), "PR9 stays out of it");
}

/// The names of the methods an item of `text` that opens with `opens` declares, to its closing brace at the
/// start of a line.
fn methods(text: &str, opens: &str) -> Vec<String> {
    let body: Vec<&str> = text.lines().skip_while(|l| !l.starts_with(opens)).skip(1).take_while(|l| *l != "}").collect();
    body.iter().filter_map(|l| l.strip_prefix("    fn ").and_then(|r| r.split(['(', '<']).next())).map(str::to_string).collect()
}

/// `Scoped` wraps every hub, and a method of `Hub` that has a body of its own and is not forwarded there
/// is answered by that body for every queue, silently: the wrapper must forward each, or be said not to.
#[test]
fn every_method_of_the_hub_is_forwarded_by_the_wrapper_that_wraps_every_hub() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let (hub, wrapper) = (std::fs::read_to_string(format!("{dir}/src/core/hub.rs")).unwrap(), std::fs::read_to_string(format!("{dir}/src/gh/scoped.rs")).unwrap());
    let (declared, forwarded) = (methods(&hub, "pub trait Hub"), methods(&wrapper, "impl Hub for Scoped"));
    assert!(declared.len() > 30 && forwarded.len() > 30, "the two lists were read: {} and {}", declared.len(), forwarded.len());
    // `shape` is derived from `scopes` in the trait, and the wrapper answers `scopes` itself: one source for both.
    let on_purpose = ["shape"];
    let missing: Vec<&String> = declared.iter().filter(|m| !forwarded.contains(m) && !on_purpose.contains(&m.as_str())).collect();
    assert!(missing.is_empty(), "`Scoped` does not forward {missing:?}: add each to `impl Hub for Scoped` (gh/scoped.rs) so the hub inside answers it");
}
