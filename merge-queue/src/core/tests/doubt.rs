//! A base that holds a merge nothing tested together (`core/doubt.rs`): the scopes may have been wrong, and a
//! batch that fails on such a base is not blamed on its members before the base itself has been tested.
use super::combined::prepared;
use super::*;
use crate::core::doubt::Unsure;

fn shape(scopes: &[&str]) -> Shape {
    Shape { scopes: scopes.iter().map(|s| s.to_string()).collect(), ..Shape::default() }
}

/// PR1 (web) and PR2 (api) were landed by a merge nobody tested together (the base holds both), PR3 (z) waits
/// and, started on that base, is red; the base itself is `base_says`.
pub(super) fn failed_on_the_merge(base_says: Verdict) -> (State, Fake, Limits) {
    failed_with(base_says, &[3], |lim| lim)
}

/// The same with these pull requests (z) in the batch started on the merge, and the settings changed by `with`.
fn failed_with(base_says: Verdict, batch: &[u64], with: impl Fn(Limits) -> Limits) -> (State, Fake, Limits) {
    let (mut st, mut hub, lim) = prepared();
    let lim = with(lim);
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::MergedCombined(vec![2]));
    assert_eq!(st.doubt.landings.len(), 1);
    assert_eq!(st.doubt.landings[0].prs, vec![2]);
    assert_eq!(st.doubt.landings[0].with, vec![1], "what it was not tested with");
    for n in batch {
        hub.ready.push(*n);
        hub.shapes.insert(*n, shape(&["z"]));
    }
    hub.ci_for.insert(Fake::sha(&[&[1, 2][..], batch].concat()), Verdict::Red);
    hub.ci_for.insert(Fake::sha(&[1, 2]), base_says);
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Started(batch.to_vec()));
    (st, hub, lim)
}

#[test]
fn a_red_batch_on_a_base_holding_a_merge_nothing_tested_is_held_and_the_base_is_tested_once() {
    let (mut st, mut hub, lim) = failed_on_the_merge(Verdict::Pending);
    let starts = hub.calls["start_test"];
    let did = step(&mut st, &mut hub, &lim, 6).unwrap();
    assert!(matches!(&did, Did::BaseInDoubt(prs, _) if *prs == vec![3]), "{did:?}");
    assert!(hub.ejected.is_empty(), "nobody is taken out");
    assert_eq!(hub.calls["start_test"], starts + 1, "the base is tested as it is");
    assert_eq!(hub.slots.len(), 4);
    assert_eq!(hub.tested.last().unwrap(), &Vec::<u64>::new(), "nothing on top of the base");
    assert!(st.doubt.probe.is_some() && st.builds().next().is_none());
    assert_eq!(st.pending.iter().map(|p| p.prs.clone()).collect::<Vec<_>>(), vec![vec![3]]);
    assert_eq!(st.recall(&hub.tree(&Fake::sha(&[1, 2, 3])).unwrap()), None, "its red is not remembered: it says nothing of the content");
    // While the base is tested nothing starts and nothing is asked again.
    assert!(matches!(step(&mut st, &mut hub, &lim, 7).unwrap(), Did::BaseInDoubt(..)));
    assert_eq!(hub.calls["start_test"], starts + 1);
}

/// A red base is no dead end (the owner's decision): the queue goes on, one batch at a time, on the base as it
/// is. A batch that is red on it blames nobody: its members are told once and wait.
#[test]
fn a_red_base_does_not_stop_the_queue_a_red_batch_on_it_blames_nobody_and_waits() {
    let (mut st, mut hub, lim) = failed_on_the_merge(Verdict::Red);
    assert!(matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::BaseInDoubt(..)), "the base is tested");
    // The test of the base is read: red. The queue does not wait for the base to change: it tests on it.
    assert_eq!(step(&mut st, &mut hub, &lim, 7).unwrap(), Did::Started(vec![3]));
    let red = st.doubt.red.clone().expect("the base is known red");
    assert_eq!((red.prs.clone(), red.commit.clone()), (vec![1, 2], Fake::sha(&[1, 2])), "since the merge of #2 into what #1 had landed");
    let did = step(&mut st, &mut hub, &lim, 8).unwrap();
    assert!(matches!(&did, Did::BaseInDoubt(prs, why) if *prs == vec![3] && why.contains("tested with it and still red")), "{did:?}");
    assert!(hub.ejected.is_empty() && st.builds().next().is_none() && st.pending.is_empty(), "nobody is taken out, and it is not queued again");
    let told = |hub: &Fake| hub.shown.iter().filter(|s| s.0 == 3 && s.2.contains("base branch is red since the merge of #1, #2") && s.2.contains("tested with it and still red")).count();
    assert_eq!(told(&hub), 1, "{:?}", hub.shown);
    // Not tested again on this base at this commit, and not told again.
    let starts = hub.calls["start_test"];
    for t in 9..20 {
        assert!(matches!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Held(h) if h.len() == 1 && h[0].0 == 3));
    }
    assert_eq!((hub.calls["start_test"], hub.ejected.len(), told(&hub)), (starts, 0, 1));
    // A new commit of its own makes it a pull request that was not tried.
    hub.pushed.insert(3);
    hub.ci_for.insert(Fake::sha(&[1, 2, 3]), Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, 20).unwrap(), Did::Started(vec![3]));
}

/// The case that made a red base a dead end: a pull request that mends the base waits behind the others.
#[test]
fn a_pull_request_that_mends_a_red_base_is_tested_on_it_lands_and_clears_the_doubt() {
    let (mut st, mut hub, lim) = failed_on_the_merge(Verdict::Red);
    hub.ready.push(4);
    hub.shapes.insert(4, shape(&["z"]));
    hub.ci_for.insert(Fake::sha(&[1, 2, 4]), Verdict::Green);
    assert!(matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::BaseInDoubt(..)));
    assert_eq!(step(&mut st, &mut hub, &lim, 7).unwrap(), Did::Started(vec![3]));
    assert_eq!(st.builds().count(), 1, "one batch at a time on a red base: nothing is started beside it");
    assert!(matches!(step(&mut st, &mut hub, &lim, 8).unwrap(), Did::BaseInDoubt(prs, _) if prs == vec![3]));
    assert_eq!(step(&mut st, &mut hub, &lim, 9).unwrap(), Did::Started(vec![4]), "the next one, not the tried one");
    assert_eq!(step(&mut st, &mut hub, &lim, 10).unwrap(), Did::Merged(vec![4]), "it passes on the red base: it lands");
    assert_eq!(hub.base, vec![1, 2, 4]);
    assert!(st.doubt.landings.is_empty(), "a test that passed on a base holding the merge proves it");
    assert!(hub.ejected.is_empty());
    // The base is another one now: the red is gone with its tried, and the one that was red is tested again.
    hub.ci_for.insert(Fake::sha(&[1, 2, 4, 3]), Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, 11).unwrap(), Did::Started(vec![3]));
    assert!(st.doubt.red.is_none());
}

/// A bigger batch that is red on a red base is cut as any is: the part that passes lands.
#[test]
fn a_batch_of_several_that_is_red_on_a_red_base_is_cut_as_usual_and_the_part_that_passes_lands() {
    let (mut st, mut hub, lim) = failed_with(Verdict::Red, &[3, 4], |lim| Limits { batch_max: 2, ..lim });
    hub.ci_for.insert(Fake::sha(&[1, 2, 3]), Verdict::Red);
    hub.ci_for.insert(Fake::sha(&[1, 2, 4]), Verdict::Green);
    assert!(matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::BaseInDoubt(..)));
    assert_eq!(step(&mut st, &mut hub, &lim, 7).unwrap(), Did::Started(vec![3, 4]), "a batch of the size the settings say, on the red base");
    assert!(matches!(step(&mut st, &mut hub, &lim, 8).unwrap(), Did::Split(a, z, _) if a == vec![3] && z == vec![4]), "cut, nobody blamed");
    assert!(hub.ejected.is_empty());
    let mut kinds = Vec::new();
    for t in 9..16 {
        kinds.push(step(&mut st, &mut hub, &lim, t).unwrap());
    }
    assert!(kinds.contains(&Did::Merged(vec![4])), "{kinds:?}");
    assert!(hub.ejected.is_empty() && hub.base.contains(&4), "{:?}", hub.ejected);
    assert!(hub.shown.iter().any(|s| s.0 == 3 && s.2.contains("tested with it and still red")), "{:?}", hub.shown);
}

/// Finding 18 of the seventh review: with one check and a cap of one round, the first cut tests the first part and leaves
/// the rest untested, to leave when it lands; on a red base what failed is the base's, and nobody is left for it.
#[test]
fn a_cut_on_a_red_base_with_a_cap_leaves_nobody_untested_to_be_taken_out_when_the_part_that_mends_it_lands() {
    use queue_settings::Split;
    let (mut st, mut hub, lim) = failed_with(Verdict::Red, &[3, 4, 5], |lim| Limits { batch_max: 3, plan: Plan { rounds_cap: Some(1), split: Split::OneByOne, ..lim.plan.clone() }, ..lim });
    // PR3 mends the base, and the others are good: the red was the base's.
    hub.ci_for.insert(Fake::sha(&[1, 2, 3]), Verdict::Green);
    let mut did = Vec::new();
    for t in 6..30 {
        did.push(step(&mut st, &mut hub, &lim, t).unwrap());
        if matches!(did.last(), Some(Did::Split(..))) {
            hub.ci_for.insert(Fake::sha(&[1, 2, 3, 4, 5]), Verdict::Green);
        }
    }
    assert!(hub.ejected.is_empty(), "nobody is taken out for what the base had: {:?} {did:?}", hub.ejected);
    assert_eq!(hub.base, vec![1, 2, 3, 4, 5], "the part that mends the base landed, and the others after it: {did:?}");
}

/// The rounds of splitting that are allowed do not take a pull request out for a red the base has.
#[test]
fn the_rounds_cap_does_not_take_anybody_out_for_a_red_the_base_has() {
    let (mut st, mut hub, lim) = failed_with(Verdict::Red, &[3, 4], |lim| Limits { batch_max: 2, plan: Plan { rounds_cap: Some(0), ..lim.plan.clone() }, ..lim });
    let mut last = Did::Idle;
    for t in 6..20 {
        last = step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert!(hub.ejected.is_empty(), "{:?} {last:?}", hub.ejected);
    for n in [3, 4] {
        assert!(hub.shown.iter().any(|s| s.0 == n && s.2.contains("tested with it and still red")), "{n}: {:?}", hub.shown);
    }
}

#[test]
fn a_base_known_red_is_tested_again_and_the_queue_goes_on_when_it_passes() {
    let (mut st, mut hub, lim) = failed_on_the_merge(Verdict::Red);
    assert!(matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::BaseInDoubt(..)));
    assert_eq!(step(&mut st, &mut hub, &lim, 7).unwrap(), Did::Started(vec![3]));
    assert!(matches!(step(&mut st, &mut hub, &lim, 8).unwrap(), Did::BaseInDoubt(..)), "red on the red base: it waits");
    let red = st.doubt.red.clone().unwrap();
    assert_eq!((red.retests, red.next), (0, 7 + 900));
    let starts = hub.calls["start_test"];
    // Not before its time; at its time it is tested again, and one more red keeps it red for twice as long.
    assert!(matches!(step(&mut st, &mut hub, &lim, 500).unwrap(), Did::Held(..)));
    assert_eq!(hub.calls["start_test"], starts);
    assert!(matches!(step(&mut st, &mut hub, &lim, 910).unwrap(), Did::Held(..)));
    assert_eq!(hub.calls["start_test"], starts + 1, "tested again");
    // What the test says is read in the step after it was asked for: still red, so what was tried on it is due again, and
    // the queue starts it in the same step.
    assert_eq!(step(&mut st, &mut hub, &lim, 911).unwrap(), Did::Started(vec![3]));
    let red = st.doubt.red.clone().unwrap();
    assert_eq!((red.retests, red.since, red.next), (1, 7, 911 + 1800), "still red: the same since, tested again later");
    assert_eq!((red.tried.len(), red.tried[0].tries, red.tried[0].due), (1, 1, true), "what was tried stays tried while the base is the same, and is tested once more now that the base was tested again and is still red");
    // It is red again on the red base: the second time is told nothing new, and it waits again.
    assert!(matches!(step(&mut st, &mut hub, &lim, 912).unwrap(), Did::BaseInDoubt(..)));
    assert_eq!(st.doubt.red.as_ref().map(|r| (r.tried[0].tries, r.tried[0].due)), Some((2, false)));
    // The next test of the base passes (the red was a flaky one): the queue goes on by itself.
    hub.ci_for.insert(Fake::sha(&[1, 2]), Verdict::Green);
    assert!(matches!(step(&mut st, &mut hub, &lim, 2800).unwrap(), Did::Held(..)), "asked");
    assert!(matches!(step(&mut st, &mut hub, &lim, 2801).unwrap(), Did::Started(prs) if prs == vec![3]), "tested again, green now: the pull request starts in the step that reads it");
    assert!(st.doubt.red.is_none() && st.doubt.landings.is_empty() && hub.ejected.is_empty());
}

/// Finding 26 of the seventh review: the one pull request that mends a red base was red once (a flaky run) and was
/// never tested again on it, while the base was tested again and again and stayed red. It is tested again each time the
/// base is, `TRIED_MAX` times in all; the last time it is told it is left, why, and what to push to have it tested.
#[test]
fn the_only_pull_request_that_mends_a_red_base_is_tested_again_each_time_the_base_is_and_told_when_it_is_left() {
    use crate::core::doubt::TRIED_MAX;
    let (mut st, mut hub, lim) = failed_on_the_merge(Verdict::Red);
    // Its first run was a bad one: red on the red base; every later run of it is green.
    assert!(matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::BaseInDoubt(..)));
    assert_eq!(step(&mut st, &mut hub, &lim, 7).unwrap(), Did::Started(vec![3]));
    assert!(matches!(step(&mut st, &mut hub, &lim, 8).unwrap(), Did::BaseInDoubt(..)));
    hub.ci_for.insert(Fake::sha(&[1, 2, 3]), Verdict::Green);
    let mut at = 8;
    for round in 1..=TRIED_MAX + 2 {
        // Time goes on to the next test of the base (it is still red), which makes what was tried due.
        at = st.doubt.red.as_ref().map_or(at, |r| r.next) + 1;
        let did = step(&mut st, &mut hub, &lim, at).unwrap();
        assert!(matches!(did, Did::Held(..)), "round {round}: the base is asked again {did:?}");
        for t in 1..8 {
            let _ = step(&mut st, &mut hub, &lim, at + t);
            if hub.base.contains(&3) {
                break;
            }
        }
        if hub.base.contains(&3) {
            break;
        }
    }
    assert!(hub.base.contains(&3), "its green run on the red base lands it, which mends the base: {:?}", hub.base);
    for t in 1..4 {
        let _ = step(&mut st, &mut hub, &lim, at + 20 + t);
    }
    assert!(st.doubt.red.is_none() && hub.ejected.is_empty(), "{:?}", st.doubt);
    // Where it stays red (it is the base that is red, and nothing mends it) it is tested no more than TRIED_MAX times,
    // and told it is left, with the command.
    let (mut st, mut hub, lim) = failed_on_the_merge(Verdict::Red);
    assert!(matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::BaseInDoubt(..)));
    let mut at = 7;
    let mut batches = 0;
    for _ in 0..60 {
        let before = hub.tested.len();
        let did = step(&mut st, &mut hub, &lim, at).unwrap();
        if matches!(did, Did::Started(ref p) if *p == vec![3]) {
            batches += 1;
        }
        let _ = before;
        at = at.max(st.doubt.red.as_ref().map_or(0, |r| r.next)) + 1;
    }
    assert_eq!(batches, TRIED_MAX as usize, "tested {TRIED_MAX} times on the red base, no more");
    assert!(hub.ejected.is_empty(), "nobody is blamed");
    let told: Vec<&String> = hub.shown.iter().filter(|s| s.0 == 3 && s.2.contains("not tested again on it")).map(|s| &s.2).collect();
    assert_eq!(told.len(), 1, "told once that it is left: {:?}", hub.shown);
    assert!(told[0].contains("git commit --allow-empty -m retest && git push") && told[0].contains(&format!("{TRIED_MAX} times")), "{}", told[0]);
    // It does change with a push of its own: tested again.
    hub.pushed.insert(3);
    hub.ci_for.insert(Fake::sha(&[1, 2, 3]), Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, at + 1).unwrap(), Did::Started(vec![3]));
}

/// A test of the base that says nothing (CI never answered) is not a green one: the doubt stays, nobody is
/// blamed for a failure on that base, the base is asked again after the time a red base is, longer each time, and
/// meanwhile the queue goes on one batch at a time, as on a red base (it was held for hours before).
#[test]
fn a_test_of_the_base_that_says_nothing_is_not_a_green_one_the_doubt_stays_and_it_is_asked_again() {
    let (mut st, mut hub, lim) = failed_on_the_merge(Verdict::Nothing);
    let lim = Limits { no_ci_secs: 100, ..lim };
    assert!(matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::BaseInDoubt(..)));
    let starts = hub.calls["start_test"];
    assert!(matches!(step(&mut st, &mut hub, &lim, 50).unwrap(), Did::BaseInDoubt(..)), "still waiting for CI to say something");
    // No answer: the doubt stays, and the queue goes on in the same step with what waits.
    assert_eq!(step(&mut st, &mut hub, &lim, 120).unwrap(), Did::Started(vec![3]), "nothing holds the queue for the silent test");
    assert_eq!(st.doubt.landings.len(), 1, "the doubt stays");
    assert!(st.doubt.red.is_none() && st.doubt.probe.is_none());
    assert_eq!(st.doubt.unsure.clone().map(|u| (u.tries, u.next)), Some((1, 120 + 900)));
    // A batch that is red on it blames nobody: it waits and is told so.
    let did = step(&mut st, &mut hub, &lim, 121).unwrap();
    assert!(matches!(&did, Did::BaseInDoubt(prs, why) if *prs == vec![3] && why.contains("said nothing") && why.contains("tested with it and still red")), "{did:?}");
    assert!(hub.ejected.is_empty());
    assert_eq!(hub.calls["start_test"], starts + 1, "not asked again before its time (one: the batch)");
    // At its time it is asked again in the background, and again nothing is said: longer this time.
    assert!(matches!(step(&mut st, &mut hub, &lim, 1020).unwrap(), Did::Held(..)));
    assert_eq!(hub.calls["start_test"], starts + 2, "asked again");
    assert_eq!(step(&mut st, &mut hub, &lim, 1130).unwrap(), Did::Started(vec![3]), "the base said nothing again: what was tried on it is tested once more");
    assert_eq!(st.doubt.unsure.clone().map(|u| (u.tries, u.next)), Some((2, 1130 + 1800)));
    assert_eq!(st.doubt.unsure.as_ref().map(|u| u.tried.len()), Some(1), "what was tried on it stays tried");
    assert!(st.doubt.unsure.as_ref().is_some_and(|u| u.tried[0].due), "and is due to be tested once more: the base was asked again and said nothing again");
    assert!(matches!(step(&mut st, &mut hub, &lim, 1131).unwrap(), Did::BaseInDoubt(..)), "red again: it waits again");
    assert_eq!(st.doubt.unsure.as_ref().map(|u| (u.tried[0].tries, u.tried[0].due)), Some((2, false)));
    // At last CI says the base is green: the doubt is over, and the one that was red is tested once more.
    hub.ci_for.insert(Fake::sha(&[1, 2]), Verdict::Green);
    assert!(matches!(step(&mut st, &mut hub, &lim, 3000).unwrap(), Did::Held(..)), "asked again");
    assert!(matches!(step(&mut st, &mut hub, &lim, 3001).unwrap(), Did::Started(prs) if prs == vec![3]));
    assert!(st.doubt.unsure.is_none() && st.doubt.landings.is_empty());
}

#[test]
fn a_green_base_clears_the_doubt_and_the_failed_batch_is_judged_as_any_other() {
    let (mut st, mut hub, lim) = failed_on_the_merge(Verdict::Green);
    assert!(matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::BaseInDoubt(..)));
    assert!(matches!(step(&mut st, &mut hub, &lim, 7).unwrap(), Did::Started(prs) if prs == vec![3]), "the probe is read, the doubt is over, the pull request starts again");
    assert!(st.doubt.probe.is_none() && st.doubt.landings.is_empty() && st.doubt.red.is_none());
    assert!(matches!(step(&mut st, &mut hub, &lim, 8).unwrap(), Did::Ejected(3, _)), "now its own failure counts");
}

#[test]
fn what_lands_after_a_merge_on_a_base_that_holds_it_has_seen_it_pass() {
    let (mut st, mut hub, lim) = prepared();
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::MergedCombined(vec![2]));
    hub.ready.push(3);
    hub.shapes.insert(3, shape(&["z"]));
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Started(vec![3]));
    assert_eq!(st.doubt.landings.len(), 1);
    assert_eq!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::Merged(vec![3]));
    assert!(st.doubt.landings.is_empty(), "a test that passed on a base holding the merge proves it");
}

#[test]
fn a_batch_built_before_the_merge_is_not_in_doubt_and_one_built_after_it_is() {
    let mut st = State::default();
    st.doubt_landing("m".into(), vec![2], vec![1]);
    let built = |seen| Build { tip: format!("t{seen}"), seen, ..Build::default() };
    st.cur = Some(built(0));
    assert!(!st.doubts(&built(0)));
    assert!(st.doubts(&built(1)));
    st.cur = Some(built(1));
    assert!(st.doubts(&built(1)));
    st.proven_by(&built(1));
    assert!(!st.doubts(&built(1)));
}

#[test]
fn the_doubt_is_kept_with_the_rest_of_the_state() {
    let (mut st, mut hub, lim) = failed_on_the_merge(Verdict::Red);
    step(&mut st, &mut hub, &lim, 6).unwrap();
    step(&mut st, &mut hub, &lim, 7).unwrap();
    step(&mut st, &mut hub, &lim, 8).unwrap();
    st.doubt.unsure = Some(Unsure { commit: "c".into(), tries: 2, next: 99, tried: Vec::new() });
    let back: State = serde_json::from_str(&serde_json::to_string(&st).unwrap()).unwrap();
    assert_eq!(back.doubt, st.doubt);
    assert!(back.doubt.red.as_ref().is_some_and(|r| r.tried.len() == 1));
    let old: State = serde_json::from_str(r#"{"pending":[]}"#).unwrap();
    assert_eq!(old.doubt, Doubt::default(), "a state written before it holds nothing in doubt");
}

#[test]
fn a_queue_that_lost_its_state_tests_the_base_before_it_takes_anybody_out_for_the_first_failure() {
    let lim = Limits { batch_max: 1, plan: Plan { parallel: 3, mode: queue_settings::Mode::Parallel, ..Plan::TODAY }, ..LIM };
    for (base_says, taken_out) in [(Verdict::Green, true), (Verdict::Red, false)] {
        let (mut st, mut hub) = (State::lost(), Fake::new(&[1]));
        hub.ci_for.insert(Fake::sha(&[1]), Verdict::Red);
        hub.ci_for.insert(Fake::sha(&[]), base_says);
        assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
        assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::BaseInDoubt(..)), "its failure is not blamed on the pull request yet");
        assert!(hub.ejected.is_empty());
        let mut last = Did::Idle;
        for t in 2..6 {
            last = step(&mut st, &mut hub, &lim, t).unwrap();
        }
        assert_eq!(!hub.ejected.is_empty(), taken_out, "{last:?}");
        assert_eq!(st.doubt.red.is_some(), !taken_out);
        if let Some(red) = &st.doubt.red {
            assert!(red.words().contains("lost its state"), "no merge to name: {}", red.words());
        }
    }
    // A queue that starts with no file at all lost nothing: its first failure is its own.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Red);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Ejected(1, _)));
}
