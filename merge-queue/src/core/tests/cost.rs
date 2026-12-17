//! What one step costs, as the calls it makes and the writes it does, for few and for many queued
//! pull requests: the calls of a step must not grow with the number of pull requests behind the
//! batch (`LOOK`), and what a pause tells is bounded by `Limits::told`.
use super::*;
use crate::core::batch::{PICK_LOOK, PICK_ROTATE};
use crate::core::freeze::LOOK;
use std::time::Instant;

const FROZEN: &str = "[[freeze]]\nreason = \"audit\"\nlabels = [\"frozen\"]\n";

fn rules(toml: &str) -> Rules {
    crate::core::rules::rules_for(&toml::from_str(toml).unwrap(), &crate::core::rules::Book::default(), "o/r", "main").unwrap()
}

/// A batch of one that a freeze holds back whole, with `behind` pull requests behind it that are
/// not ready to go first; `steps` steps later: (holds asked, checks asked, microseconds per step).
fn behind_a_held_batch(behind: u64, steps: u64) -> (usize, usize, u128) {
    let lim = Limits { batch_max: 1, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    hub.ready.extend(2..2 + behind);
    for n in 2..2 + behind {
        hub.own_checks.insert(n, Verdict::Pending);
    }
    step(&mut st, &mut hub, &lim, 5).unwrap();
    hub.rules = rules(FROZEN);
    hub.facts = [(1, Facts { base: "main".into(), author: "a".into(), labels: vec!["frozen".into()], ..Default::default() })].into_iter().collect();
    hub.going = true;
    hub.ci = Some(Verdict::Pending);
    let (h0, c0) = (hub.asked_holds, hub.asked_checks);
    let started = Instant::now();
    for t in 0..steps {
        step(&mut st, &mut hub, &lim, 6 + t).unwrap();
    }
    (hub.asked_holds - h0, hub.asked_checks - c0, started.elapsed().as_micros() / steps as u128)
}

#[test]
fn the_calls_of_a_step_behind_a_held_batch_do_not_grow_with_the_number_of_pull_requests() {
    let steps = 6;
    let few = behind_a_held_batch(10, steps);
    let many = behind_a_held_batch(3000, steps);
    // Ten behind are all looked at once and then left alone; three thousand are looked at LOOK a step.
    // (Each step also asks the rules about the one member of the batch.)
    assert!(few.0 <= 10 + steps as usize && few.1 <= 10 + steps as usize, "{few:?}");
    assert!(many.0 <= (LOOK + 1) * steps as usize && many.1 <= LOOK * steps as usize + steps as usize, "{many:?}");
}

/// `cargo test cost_per_pass -- --ignored --nocapture`: the numbers the pull request states.
#[test]
#[ignore]
fn cost_per_pass_at_10_1000_and_10000_queued() {
    for n in [10u64, 1000, 10000] {
        let (holds, checks, micros) = behind_a_held_batch(n - 1, 6);
        // A pause tells a bounded number each step: how many steps it takes to tell them all.
        let all: Vec<u64> = (1..=n).collect();
        let lim = Limits { told: 5, ..LIM };
        let (mut st, mut hub) = (State::default(), Fake::new(&all));
        hub.rules = Rules { pause: Some(crate::core::rules::PauseRec { repo: None, base: None, reason: "x".into(), since: 1 }), ..Rules::default() };
        let started = Instant::now();
        step(&mut st, &mut hub, &lim, 0).unwrap();
        let first = (hub.shown.len(), started.elapsed().as_micros());
        let mut passes = 1;
        while hub.shown.len() < n as usize {
            step(&mut st, &mut hub, &lim, passes).unwrap();
            passes += 1;
        }
        println!("{n:>6} queued: held batch: {holds} holds + {checks} checks asked in 6 steps, {micros} us a step; pause: {} written in the first pass ({} us), all told after {passes} passes (told = {})", first.0, first.1, lim.told);
    }
}

/// `n` queued pull requests of which ten are frozen and none has green checks: what each of
/// `passes` idle passes asked about their checks.
fn idle_passes(n: u64, passes: u64, green: &[u64]) -> (Vec<usize>, Vec<Did>) {
    let all: Vec<u64> = (1..=n).collect();
    let (mut st, mut hub) = (State::default(), Fake::new(&all));
    for k in &all {
        hub.own_checks.insert(*k, if green.contains(k) { Verdict::Green } else { Verdict::Pending });
    }
    hub.rules = rules(FROZEN);
    hub.facts = (1..=10).map(|k| (k, Facts { base: "main".into(), author: "a".into(), labels: vec!["frozen".into()], ..Default::default() })).collect();
    let (mut asked, mut did) = (Vec::new(), Vec::new());
    for t in 0..passes {
        let before = hub.asked_checks;
        let d = step(&mut st, &mut hub, &LIM, 5 + t).unwrap();
        asked.push(hub.asked_checks - before);
        let stop = matches!(d, Did::Started(_));
        did.push(d);
        if stop {
            break;
        }
    }
    (asked, did)
}

#[test]
fn an_idle_pass_asks_for_the_checks_of_a_bounded_number_of_pull_requests_whatever_is_queued() {
    for n in [1_000u64, 5_000] {
        let (asked, did) = idle_passes(n, 12, &[]);
        assert!(did.iter().all(|d| *d == Did::Idle), "nothing is green: {did:?}");
        println!("{n} queued, 10 frozen, none green: `checks` asked {:?} times in the first passes (bound {})", &asked[..4], 2 * PICK_LOOK);
        assert!(asked.iter().all(|a| *a <= 2 * PICK_LOOK), "{n} queued: a pass asked {asked:?} times, and 2 x {PICK_LOOK} is the bound");
    }
}

#[test]
fn a_green_pull_request_at_the_front_is_found_at_once_and_one_far_behind_in_rotation() {
    // At the front: the first pass starts it (frozen ones are tested ahead only when nothing else could land).
    let (_, did) = idle_passes(5_000, 3, &[11]);
    assert_eq!(did, vec![Did::Started(vec![11])]);
    // Far behind: found within the passes the rotation needs to reach it, and not later.
    for green in [700u64, 4_321] {
        let (asked, did) = idle_passes(5_000, 400, &[green]);
        assert_eq!(did.last(), Some(&Did::Started(vec![green])), "{green} never started");
        let reach = (green as usize).div_ceil(PICK_ROTATE) + 1;
        assert!(did.len() <= reach, "{green} took {} passes, the rotation reaches it in {reach}", did.len());
        assert!(asked.iter().all(|a| *a <= 2 * PICK_LOOK));
    }
}

#[test]
fn a_frozen_pull_request_is_tested_ahead_when_nothing_else_is_green_even_among_thousands() {
    let all: Vec<u64> = (1..=2_000).collect();
    let (mut st, mut hub) = (State::default(), Fake::new(&all));
    for k in &all {
        hub.own_checks.insert(*k, if *k == 3 { Verdict::Green } else { Verdict::Pending });
    }
    hub.rules = rules(FROZEN);
    hub.facts = (1..=10).map(|k| (k, Facts { base: "main".into(), author: "a".into(), labels: vec!["frozen".into()], ..Default::default() })).collect();
    assert_eq!(step(&mut st, &mut hub, &LIM, 5).unwrap(), Did::Started(vec![3]));
    assert!(hub.asked_checks <= 2 * PICK_LOOK, "{}", hub.asked_checks);
}
