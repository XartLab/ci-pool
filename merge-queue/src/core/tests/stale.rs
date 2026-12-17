//! Tests of what reached the base: batches that do not wait for each other are built again when it
//! reached the base without them, whatever the way it got there (see `core/stale.rs`).
use super::*;
use queue_settings::Mode;

fn lim(mode: Mode) -> Limits {
    Limits { batch_max: 1, plan: Plan { parallel: 3, mode, ..Plan::TODAY }, ..LIM }
}

fn shape(scopes: &[&str]) -> Shape {
    Shape { scopes: scopes.iter().map(|s| s.to_string()).collect(), ..Shape::default() }
}

/// Two pull requests of one scope, tested at the same time on the base; PR1 is green.
fn two_of_one_scope(mode: Mode) -> (State, Fake, Limits) {
    let (mut st, mut hub, lim) = (State::default(), Fake::new(&[1, 2]), lim(mode));
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["web"]))]);
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    hub.ci_for.insert(Fake::sha(&[2]), Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![2]));
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Green);
    hub.ci_for.insert(Fake::sha(&[2]), Verdict::Green);
    (st, hub, lim)
}

#[test]
fn what_the_queue_lands_is_recorded_by_the_commits_it_moved_the_base_between() {
    let (mut st, mut hub, lim) = two_of_one_scope(Mode::Isolated);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![1]));
    assert_eq!(st.moves.iter().map(|m| (m.before.clone(), m.after.clone(), m.scopes.clone())).collect::<Vec<_>>(), vec![(Fake::sha(&[]), Fake::sha(&[1]), vec!["web".to_string()])]);
}

#[test]
fn a_landing_whose_answer_was_lost_is_found_out_from_the_base_and_what_shares_its_scope_is_built_again() {
    let (mut st, mut hub, lim) = two_of_one_scope(Mode::Isolated);
    // GitHub moved the base to PR1 and the answer never came.
    hub.ff_lost_answer = true;
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![1]), "the base says it landed");
    assert!(st.refusal.is_none(), "a landing is not a refusal");
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Rebuild(vec![2]), "PR2 was tested without PR1");
    assert!(hub.merged_into_base.is_empty(), "never merged");
}

#[test]
fn a_landing_the_state_lost_leaves_a_base_nothing_explains_and_everything_standing_on_the_old_one_is_built_again() {
    let (mut st, mut hub, lim) = two_of_one_scope(Mode::Isolated);
    let saved = st.clone();
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![1]));
    // The process died before the state was written: the base has PR1, the state still tests it.
    st = saved;
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::CalledOff(vec![], vec![1]), "PR1 is merged: it left the queue");
    let d = step(&mut st, &mut hub, &lim, 4).unwrap();
    assert_eq!(d, Did::Rebuild(vec![2]));
    assert!(hub.merged_into_base.is_empty());
    assert!(hub.shown.iter().any(|s| s.0 == 2 && s.2.contains("cannot account for")), "it is told why: {:?}", hub.shown);
}

#[test]
fn an_outside_push_builds_everything_in_flight_again_in_the_independent_modes() {
    let (mut st, mut hub, lim) = (State::default(), Fake::new(&[1, 2]), lim(Mode::Parallel));
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["api"]))]);
    hub.ci = Some(Verdict::Pending);
    for t in 0..2 {
        assert!(matches!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Started(_)));
    }
    hub.base.push(900);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Rebuild(vec![1, 2]), "no scope in common is not enough when nobody knows what the push touched");
    assert!(st.cur.is_none() && st.spec.is_empty());
    assert_eq!(st.pending.iter().map(|p| p.prs.clone()).collect::<Vec<_>>(), vec![vec![1], vec![2]]);
}

#[test]
fn a_chain_that_is_about_to_land_on_a_moved_base_is_stale_when_what_reached_it_may_share_files_and_merged_when_it_cannot() {
    use super::super::land;
    let chain = |scopes: &[&str]| Build { tip: Fake::sha(&[2]), base_sha: Fake::sha(&[]), prs: vec![2], heads: vec!["h2".into()], scopes: scopes.iter().map(|s| s.to_string()).collect(), tree: "t".into(), ..Build::default() };
    let moved = |known: bool| {
        let mut st = State::default();
        if known {
            st.moves.push_back(BaseMove { before: Fake::sha(&[]), after: Fake::sha(&[1]), scopes: vec!["web".into()], prs: vec![1] });
        }
        let mut hub = Fake::new(&[2]);
        hub.base = vec![1];
        hub.commits.insert(Fake::sha(&[2]), vec![2]);
        (st, hub)
    };
    let lim = lim(Mode::Parallel);
    let (mut st, mut hub) = moved(true);
    st.cur = Some(chain(&["web"]));
    assert_eq!(land::merge(&mut st, &mut hub, &lim, vec![chain(&["web"])], 0, &[]).unwrap(), Did::Rebuild(vec![2]), "the same scope");
    assert!(hub.merged_into_base.is_empty());
    let (mut st, mut hub) = moved(false);
    st.cur = Some(chain(&["api"]));
    assert_eq!(land::merge(&mut st, &mut hub, &lim, vec![chain(&["api"])], 0, &[]).unwrap(), Did::Rebuild(vec![2]), "a move nobody recorded");
    assert!(hub.merged_into_base.is_empty());
    let (mut st, mut hub) = moved(true);
    hub.shapes.insert(2, shape(&["api"]));
    st.cur = Some(chain(&["api"]));
    assert_eq!(land::merge(&mut st, &mut hub, &lim, vec![chain(&["api"])], 0, &[]).unwrap(), Did::Preparing(vec![2]), "another scope, and the record explains the base: the merge is made first");
    assert_eq!(hub.base, vec![1], "and nothing moved");
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::MergedCombined(vec![2]));
    assert_eq!(hub.merged_into_base, vec![Fake::sha(&[2])]);
    assert_eq!(st.moves.back().map(|m| (m.before.clone(), m.after.clone())), Some((Fake::sha(&[1]), Fake::sha(&[1, 2]))), "and the merge is in the record");
}

#[test]
fn a_batch_does_not_stand_on_a_lane_that_was_built_before_what_landed_meanwhile_and_the_lane_is_left_alone() {
    // PR1 (api) is slow; PR2 (web) lands meanwhile; PR3 touches both and would stand behind PR1, on a
    // base that does not have PR2.
    let (mut st, mut hub, lim) = (State::default(), Fake::new(&[1, 2]), lim(Mode::Parallel));
    hub.shapes = BTreeMap::from([(1, shape(&["api"])), (2, shape(&["web"])), (3, shape(&["web", "api"]))]);
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![2]));
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![2]));
    hub.ready.push(3);
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Waiting(vec![1]), "PR3 waits for the lane");
    assert!(hub.called_off.is_empty(), "PR1 does not touch what landed: it stays");
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Preparing(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::MergedCombined(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 6).unwrap(), Did::Started(vec![3]));
    assert_eq!(hub.built_on.last().unwrap(), &Fake::sha(&[2, 1]), "now on a base that has both");
}
