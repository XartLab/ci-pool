//! A test that says nothing about the content takes nobody out (the seventh review, finding 19): it is asked again
//! within a named bound, and when the bound is reached the pull request is told so, with what to do.
use super::*;
use crate::core::stuck::{STUCK_TRIES, STUCK_WAIT_SECS};

fn told(hub: &Fake, pr: u64) -> Vec<&str> {
    hub.shown.iter().filter(|s| s.0 == pr).map(|s| s.2.as_str()).collect()
}

/// Every way a test can say nothing: a run cancelled after its tries, one that did not finish, a branch no workflow ran on.
fn silent(how: &str, hub: &mut Fake) {
    hub.ci = Some(match how {
        "cancelled" => Verdict::Interrupted,
        _ => Verdict::Pending,
    });
}

#[test]
fn a_test_that_says_nothing_of_the_content_is_asked_again_after_a_growing_wait_and_then_held_until_the_pull_request_changes() {
    for how in ["cancelled", "timeout"] {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
        let mut t = 0;
        assert_eq!(step(&mut st, &mut hub, &LIM, t).unwrap(), Did::Started(vec![1]), "{how}");
        for round in 1..=STUCK_TRIES {
            silent(how, &mut hub);
            t += if how == "timeout" { LIM.timeout_secs + 1 } else { 1 };
            if how == "timeout" {
                poll(&mut st, &mut hub, &LIM, t);
            }
            let did = step(&mut st, &mut hub, &LIM, t).unwrap();
            assert!(matches!(&did, Did::Held(h) if h[0].0 == 1), "{how} round {round}: {did:?}");
            assert!(hub.ejected.is_empty(), "{how} round {round}: nobody is taken out for a test that said nothing");
            if round < STUCK_TRIES {
                let wait = STUCK_WAIT_SECS << (round - 1);
                // Not before the wait is over, and then it is tested again.
                assert!(matches!(step(&mut st, &mut hub, &LIM, t + wait - 1).unwrap(), Did::Held(_)), "{how} round {round}: still waiting");
                hub.ci = None;
                t += wait;
                assert_eq!(step(&mut st, &mut hub, &LIM, t).unwrap(), Did::Started(vec![1]), "{how} round {round}: tested again when the wait is over");
            }
        }
        let words = told(&hub, 1).last().copied().unwrap_or_default().to_string();
        assert!(words.contains("git commit --allow-empty") && words.contains("nobody is taken out") && words.contains(&format!("{STUCK_TRIES} times")), "{how}: {words}");
        // However long it waits it is not tested again, and not told again.
        let starts = hub.calls["start_test"];
        for later in [3600, 86_400, 30 * 86_400] {
            assert!(matches!(step(&mut st, &mut hub, &LIM, t + later).unwrap(), Did::Held(_)), "{how}");
        }
        assert_eq!((hub.calls["start_test"], hub.ejected.len()), (starts, 0), "{how}");
        // A new commit of its own is a pull request nobody has tried.
        hub.pushed.insert(1);
        hub.ci = None;
        assert_eq!(step(&mut st, &mut hub, &LIM, t + 31 * 86_400).unwrap(), Did::Started(vec![1]), "{how}");
        assert!(st.stuck.iter().all(|s| s.head != "h1"), "the old commit is forgotten: {:?}", st.stuck);
    }
}

#[test]
fn a_pull_request_that_left_the_queue_is_not_remembered_as_stuck() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    let lim = Limits { batch_max: 1, ..LIM };
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    hub.ci = Some(Verdict::Interrupted);
    assert!(matches!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Held(_)));
    assert_eq!(st.stuck.len(), 1);
    hub.ready.retain(|n| *n != 1);
    hub.ci = None;
    step(&mut st, &mut hub, &lim, 2).unwrap();
    assert!(st.stuck.is_empty(), "{:?}", st.stuck);
}
