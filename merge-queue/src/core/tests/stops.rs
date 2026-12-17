//! A pause that begins while a step is under way (the seventh review, findings 11 and 12): every test the queue asks
//! for, a first one, a run again or a test of the base, and every move of the base, is looked at once more right
//! before it is asked for, after whatever was read in between.
use super::doubt::failed_on_the_merge;
use super::*;

fn paused(reason: &str) -> Rules {
    Rules { pause: Some(crate::core::rules::PauseRec { repo: None, base: None, reason: reason.into(), since: 1 }), ..Rules::default() }
}

/// What the step does with a pause that begins after the `after`-th last look of the step.
fn pause_after(hub: &mut Fake, after: usize) {
    hub.later = Some(Ok((paused("CI incident"), 6)));
    hub.later_asked = 0;
    hub.later_after = after;
}

/// Finding 11: a batch that failed on a base holding a merge nobody tested together would have the base tested as it
/// is; a pause that began while the base was read stops that test, and nothing is called off or taken out.
#[test]
fn a_test_of_the_base_is_not_started_under_a_pause_that_began_during_the_step() {
    let (mut st, mut hub, lim) = failed_on_the_merge(Verdict::Pending);
    let starts = hub.calls["start_test"];
    pause_after(&mut hub, 0);
    let did = step(&mut st, &mut hub, &lim, 6).unwrap();
    assert!(matches!(did, Did::Paused(_)), "{did:?}");
    assert_eq!(hub.calls["start_test"], starts, "no test of the base was asked for");
    assert!(st.doubt.probe.is_none() && st.builds().count() == 1, "the red batch stays as it is, to be read again once the pause is lifted");
    assert!(hub.called_off.is_empty() && hub.ejected.is_empty());
}

/// Finding 11, the test of a base known red that is asked for again when its time comes.
#[test]
fn a_base_known_red_is_not_tested_again_under_a_pause_that_began_during_the_step() {
    let (mut st, mut hub, lim) = failed_on_the_merge(Verdict::Red);
    assert!(matches!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::BaseInDoubt(..)));
    assert_eq!(step(&mut st, &mut hub, &lim, 7).unwrap(), Did::Started(vec![3]));
    let (starts, due) = (hub.calls["start_test"], st.doubt.red.as_ref().map(|r| r.next).unwrap());
    pause_after(&mut hub, 0);
    let did = step(&mut st, &mut hub, &lim, due + 1).unwrap();
    assert!(matches!(did, Did::Paused(_)), "{did:?}");
    assert_eq!(hub.calls["start_test"], starts, "the base was not tested again");
}

/// Finding 12: a run again of a red or cancelled batch is a test like a first one.
#[test]
fn a_batch_is_not_run_again_under_a_pause_that_began_during_the_step() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1]));
    let lim = Limits { retries: 1, ..LIM };
    hub.retries_left = 1;
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    hub.ci = Some(Verdict::Red);
    pause_after(&mut hub, 0);
    let did = step(&mut st, &mut hub, &lim, 1).unwrap();
    assert!(matches!(did, Did::Paused(_)), "{did:?}");
    assert_eq!(hub.retried, 0, "nothing was run again");
    assert_eq!(st.cur.as_ref().map(|b| b.tries), Some(0));
}
