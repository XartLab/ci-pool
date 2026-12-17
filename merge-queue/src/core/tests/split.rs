//! Tests of the `split` concern of the queue: see `core/split.rs`.
use super::*;

#[test]
fn bisection_reuses_the_failure_of_the_whole_batch() {
    // [1,2] fails. [1] passes and lands. [2] on top of it is the content that already failed.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.bad.insert(2);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(cut_of(step(&mut st, &mut hub, &LIM, 1).unwrap()), Some((vec![1], vec![2])));
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 3).unwrap(), Did::Merged(vec![1]));
    assert!(matches!(step(&mut st, &mut hub, &LIM, 4).unwrap(), Did::Ejected(2, _)));
    assert_eq!(hub.tested, vec![vec![1, 2], vec![1]]);
}

#[test]
fn without_reuse_red_the_second_half_is_tested_again() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    hub.bad.insert(2);
    let lim = Limits { reuse_red: false, ..LIM };
    for t in 0..4 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Started(vec![2]));
}

#[test]
fn bisect_ejects_only_the_bad_one() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 4]));
    hub.bad.insert(3);
    drain(&mut st, &mut hub);
    // [3,4] on top of the landed [1,2] is the content that already failed: not run again.
    assert_eq!(hub.tested, vec![vec![1, 2, 3, 4], vec![1, 2], vec![3], vec![4]]);
    assert_eq!(hub.base, vec![1, 2, 4]);
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![3]);
    assert!(st.pending.is_empty() && st.cur.is_none());
}

#[test]
fn a_single_red_pull_request_is_ejected_without_a_split() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[7]));
    hub.bad.insert(7);
    let log = drain(&mut st, &mut hub);
    assert!(matches!(log.last(), Some(Did::Ejected(7, _))));
    assert!(hub.base.is_empty());
}
