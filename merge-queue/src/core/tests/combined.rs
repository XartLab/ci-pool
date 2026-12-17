//! A landing by merge (`parallel` and `isolated`, a base that moved under a batch that shares no scope
//! with what moved it): the merge commit is made off to the side on the base the queue read, noted in the
//! state, and the base is moved to it by a fast-forward in the next step. So the base is never merged
//! into whatever it is by then, and a landing is never one nobody knows of: told on each pull request,
//! recorded as a move of the base and counted, however the move went (see `land::settle`).
use super::*;
use super::super::land as landing;
use queue_settings::Mode;

pub(super) fn lim() -> Limits {
    Limits { batch_max: 1, plan: Plan { parallel: 3, mode: Mode::Parallel, ..Plan::TODAY }, ..LIM }
}

fn shape(scopes: &[&str]) -> Shape {
    Shape { scopes: scopes.iter().map(|s| s.to_string()).collect(), ..Shape::default() }
}

/// PR1 (web) and PR2 (api), tested at the same time on the base and green; PR1 has landed by a
/// fast-forward and the merge of PR2 into the base that moved is made but the base is not moved to it.
pub(super) fn prepared() -> (State, Fake, Limits) {
    let (mut st, mut hub, lim) = (State::default(), Fake::new(&[1, 2]), lim());
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["api"]))]);
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    hub.ci_for.insert(Fake::sha(&[2]), Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![2]));
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Green);
    hub.ci_for.insert(Fake::sha(&[2]), Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 3).unwrap(), Did::Preparing(vec![2]));
    assert_eq!(hub.base, vec![1], "the base is where it was");
    assert!(st.prepared.is_some() && hub.merged_into_base.is_empty());
    (st, hub, lim)
}

/// One step, and whether it is the landing by merge that the event log counts (`events::derive` makes a
/// `combined` event from every `Did::MergedCombined`, and from nothing else: its own test).
fn counted(st: &mut State, hub: &mut Fake, lim: &Limits, t: u64) -> (Result<Did, String>, usize) {
    let did = step(st, hub, lim, t);
    let counted = matches!(did, Ok(Did::MergedCombined(_))) as usize;
    (did, counted)
}

fn told(hub: &Fake, pr: u64) -> bool {
    hub.shown.iter().any(|s| s.0 == pr && s.1 == "success" && s.2.contains("not tested together"))
}

fn recorded(st: &State) -> bool {
    st.moves.iter().any(|m| m.before == Fake::sha(&[1]) && m.after == Fake::sha(&[1, 2]))
}

#[test]
fn the_merge_is_made_on_the_base_that_was_read_and_the_base_moves_by_a_fast_forward_of_its_own() {
    let (mut st, mut hub, lim) = prepared();
    let (ffs, merges) = (hub.calls["fast_forward"], hub.calls["merge_commit"]);
    let (did, combined) = counted(&mut st, &mut hub, &lim, 4);
    assert_eq!(did, Ok(Did::MergedCombined(vec![2])));
    assert_eq!((hub.calls["fast_forward"], hub.calls["merge_commit"]), (ffs + 1, merges), "one fast-forward, no second merge");
    assert_eq!(hub.base, vec![1, 2]);
    assert!(st.prepared.is_none() && recorded(&st) && told(&hub, 2) && combined == 1);
    assert_eq!(hub.merged_into_base, vec![Fake::sha(&[2])]);
}

#[test]
fn a_base_that_moved_after_it_was_read_is_never_merged_into_and_nothing_lands() {
    let (mut st, mut hub, lim) = prepared();
    // A push from outside reaches the base between the queue's read and the move, once.
    hub.push_before_move = true;
    let (did, combined) = counted(&mut st, &mut hub, &lim, 4);
    assert_eq!(did, Ok(Did::Rebuild(vec![2])), "the base has what nobody can account for: built again on it");
    assert!(st.prepared.is_none() && hub.merged_into_base.is_empty() && !told(&hub, 2) && combined == 0);
    assert_eq!(hub.base, vec![1, 901], "the queue did not touch the base");
}

#[test]
fn a_base_that_went_elsewhere_between_the_steps_voids_the_merge_and_the_batch_is_judged_on_the_base_as_it_is() {
    let (mut st, mut hub, lim) = prepared();
    hub.base.push(900);
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Rebuild(vec![2]));
    assert!(st.prepared.is_none() && hub.merged_into_base.is_empty());
    assert_eq!(hub.base, vec![1, 900]);
}

#[test]
fn a_member_that_left_between_the_steps_is_not_landed() {
    let (mut st, mut hub, lim) = prepared();
    hub.ready.retain(|n| *n != 2);
    assert!(matches!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::CalledOff(..)), "the pull request left: the batch is stopped, nothing lands");
    assert!(st.prepared.is_none() && hub.merged_into_base.is_empty());
    assert_eq!(hub.base, vec![1]);
}

#[test]
fn a_refusal_of_the_move_waits_and_keeps_the_merge_to_try_again() {
    let (mut st, mut hub, lim) = prepared();
    hub.ff_error = Some("502 Bad Gateway".into());
    assert!(matches!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Refused(prs, _, 1, 60) if prs == vec![2]));
    assert!(st.prepared.is_some(), "the commit is still what is to land");
    assert!(hub.shown.iter().any(|s| s.0 == 2 && s.2.contains("GitHub refused")));
    let asked = hub.ff_calls;
    assert!(matches!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::Refused(..)));
    assert_eq!(hub.ff_calls, asked, "not asked again before the time is up");
    hub.ff_error = None;
    assert_eq!(step(&mut st, &mut hub, &lim, 70).unwrap(), Did::MergedCombined(vec![2]));
    assert!(st.refusal.is_none() && recorded(&st) && told(&hub, 2));
}

#[test]
fn a_move_whose_answer_was_lost_is_a_landing_and_never_a_refusal() {
    let (mut st, mut hub, lim) = prepared();
    hub.ff_lost_answer = true;
    let (did, combined) = counted(&mut st, &mut hub, &lim, 4);
    assert_eq!(did, Ok(Did::MergedCombined(vec![2])), "the base is read after the error: it is the commit that was made");
    assert!(st.refusal.is_none(), "GitHub did not refuse anything");
    assert!(recorded(&st) && told(&hub, 2) && combined == 1);
    assert!(hub.shown.iter().all(|s| !s.2.contains("refused")), "{:?}", hub.shown);
}

#[test]
fn a_later_write_of_the_step_that_failed_does_not_lose_the_landing() {
    let (mut st, mut hub, lim) = prepared();
    // The batch has a pull request to leave untested once it has landed, and GitHub refuses to take it out.
    st.prepared.as_mut().unwrap().chain[0].drop_after = vec![9];
    hub.eject_fails = true;
    let (did, combined) = counted(&mut st, &mut hub, &lim, 4);
    assert!(did.is_err(), "the step failed after the base had moved: {did:?}");
    assert_eq!(hub.base, vec![1, 2]);
    assert!(st.prepared.is_some() && combined == 0, "the step is as if it had not happened");
    let (did, combined) = counted(&mut st, &mut hub, &lim, 5);
    assert_eq!(did, Ok(Did::MergedCombined(vec![2])), "found at the commit that was made");
    assert!(st.prepared.is_none() && recorded(&st) && told(&hub, 2) && combined == 1);
    assert_eq!(st.moves.len(), 2, "recorded once");
    assert_eq!(hub.ejected, vec![(9, landing::DROPPED.to_string())]);
}

#[test]
fn a_stop_right_after_the_move_is_found_at_the_next_pass_and_told_and_counted_then() {
    let (mut st, mut hub, lim) = prepared();
    let saved = st.clone();
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::MergedCombined(vec![2]));
    // The process stopped before it wrote the state or anything else: the base has the commit, the state has the note.
    st = saved;
    hub.shown.clear();
    let (did, combined) = counted(&mut st, &mut hub, &lim, 5);
    assert_eq!(did, Ok(Did::MergedCombined(vec![2])), "not 'merged by someone else': the queue knows what it made");
    assert!(st.prepared.is_none() && recorded(&st) && told(&hub, 2) && combined == 1);
    assert_eq!(hub.base, vec![1, 2]);
    assert!(st.builds().next().is_none(), "the batch is gone from the test, not stopped as one whose pull request left");
}

#[test]
fn an_untested_batch_is_never_merged_into_a_moved_base_it_is_built_again() {
    // Landing without a test only fast-forwards: what has no test of its own is not merged into what moved.
    let (mut st, mut hub, lim) = (State::default(), Fake::new(&[1, 2]), lim());
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["api"]))]);
    let b = Build { base_sha: Fake::sha(&[]), tip: Fake::sha(&[2]), prs: vec![2], heads: vec!["h2".into()], scopes: vec!["api".into()], tree: "t".into(), ..Build::default() };
    hub.commits.insert(Fake::sha(&[2]), vec![2]);
    hub.commits.insert(Fake::sha(&[]), vec![]);
    st.moves.push_back(BaseMove { before: Fake::sha(&[]), after: Fake::sha(&[1]), scopes: vec!["web".into()], prs: vec![1] });
    hub.base = vec![1];
    let members = vec![Pr { number: 2, head_sha: "h2".into() }];
    // CI has already passed on exactly this content, so it would land without a test of its own.
    st.remember("t", true, "tip");
    assert_eq!(landing::untested(&mut st, &mut hub, &lim, 0, &b, &members, &[]), Ok(Some(Did::Rebuild(vec![2]))));
    assert!(hub.merged_into_base.is_empty() && st.prepared.is_none() && hub.base == vec![1]);
    assert_eq!(st.pending.iter().map(|p| p.prs.clone()).collect::<Vec<_>>(), vec![vec![2]]);
}

#[test]
fn a_slow_batch_is_explained_however_many_landings_pass_it_by() {
    // PR1 (y) is slow; far more pull requests of another scope than a fixed record would hold land while it
    // runs; it lands by merge at last, and was not built again on the way.
    let n = 150u64;
    let (mut st, mut hub, lim) = (State::default(), Fake::new(&(1..=n + 1).collect::<Vec<_>>()), lim());
    hub.shapes.insert(1, shape(&["y"]));
    for k in 2..=n + 1 {
        hub.shapes.insert(k, shape(&["x"]));
    }
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    let (mut longest, mut rebuilt) = (0, 0);
    for t in 0..2000u64 {
        if (2..=n + 1).all(|k| hub.base.contains(&k)) {
            hub.ci_for.insert(Fake::sha(&[1]), Verdict::Green);
        }
        let d = step(&mut st, &mut hub, &lim, t).unwrap();
        rebuilt += matches!(&d, Did::Rebuild(prs) if prs.contains(&1)) as u32;
        longest = longest.max(st.moves.len());
        if hub.base.contains(&1) {
            break;
        }
    }
    assert!(hub.base.contains(&1), "PR1 landed: {:?}", hub.base.len());
    assert_eq!(rebuilt, 0, "PR1 was never built again");
    assert!(longest > 128, "the record held {longest} moves");
    assert!(hub.merged_into_base.contains(&Fake::sha(&[1])), "by merge: nothing it shares a scope with had landed");
}

/// The fourth review's blocker: the move applied and its answer was lost, and by the next step someone has
/// pushed on top. The base is neither the commit nor where it was made, yet the commit is in it: it is told,
/// recorded and counted, and what the push did is an ordinary move from outside.
#[test]
fn a_merge_that_landed_and_has_a_push_on_top_is_told_and_counted_not_forgotten() {
    let (mut st, mut hub, lim) = prepared();
    hub.base = vec![1, 2, 900];
    let ffs = hub.ff_calls;
    let (did, combined) = counted(&mut st, &mut hub, &lim, 4);
    assert_eq!(did, Ok(Did::MergedCombined(vec![2])), "the merge is in the base's history");
    assert!(st.prepared.is_none() && recorded(&st) && told(&hub, 2) && combined == 1);
    assert_eq!(hub.base, vec![1, 2, 900], "the queue moved nothing");
    assert_eq!(hub.ff_calls, ffs, "and asked for nothing to be moved");
    // And once only: the steps after it do not tell or count it again.
    for t in 5..9 {
        let (did, combined) = counted(&mut st, &mut hub, &lim, t);
        assert!(combined == 0, "{t}: {did:?}");
    }
    assert_eq!(hub.shown.iter().filter(|s| s.0 == 2 && s.2.contains("not tested together")).count(), 1);
}

/// The same, as the model plays it: the fast-forward applies and answers with an error, the read of the base
/// fails as well, and someone pushes on top before the queue can look again.
#[test]
fn a_move_that_applied_with_the_answer_lost_the_read_failing_and_a_push_on_top_is_still_a_landing() {
    let (mut st, mut hub, lim) = prepared();
    hub.ff_lost_answer = true;
    hub.unreadable_after_lost_answer = true;
    // The move applies, the answer is lost, and the read that would tell fails: a refusal it looks like.
    let (did, combined) = counted(&mut st, &mut hub, &lim, 4);
    assert!(matches!(did, Ok(Did::Refused(..))), "{did:?}");
    assert_eq!((hub.base.clone(), combined), (vec![1, 2], 0), "the move applied");
    assert!(st.prepared.is_some(), "the record stays");
    hub.base.push(900);
    let (did, combined) = counted(&mut st, &mut hub, &lim, 5);
    assert_eq!(did, Ok(Did::MergedCombined(vec![2])));
    assert!(st.prepared.is_none() && recorded(&st) && told(&hub, 2) && combined == 1);
}

/// A base that went elsewhere, with a compare that says the commit is not in it, is judged as it is; a compare
/// that cannot be read keeps the record and asks again, and tells when it can.
#[test]
fn a_compare_that_cannot_be_read_keeps_the_merge_and_asks_again() {
    let (mut st, mut hub, lim) = prepared();
    hub.base = vec![1, 2, 900];
    hub.compare_error = Some("GitHub did not answer".into());
    for t in 4..8 {
        assert_eq!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Preparing(vec![2]), "{t}");
        assert!(st.prepared.is_some() && !told(&hub, 2));
    }
    hub.compare_error = None;
    let (did, combined) = counted(&mut st, &mut hub, &lim, 8);
    assert_eq!(did, Ok(Did::MergedCombined(vec![2])));
    assert!(st.prepared.is_none() && recorded(&st) && told(&hub, 2) && combined == 1);
}

/// What cannot be settled in the time it is given is dropped and said: the base cannot be compared for
/// over an hour of seen time, and the batches are judged on the base as it is.
#[test]
fn a_merge_that_cannot_be_settled_for_an_hour_is_given_up_and_said() {
    let (mut st, mut hub, lim) = prepared();
    hub.base = vec![1, 900];
    hub.compare_error = Some("GitHub did not answer".into());
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Preparing(vec![2]));
    let at = st.prepared.as_ref().unwrap().at;
    assert_eq!(step(&mut st, &mut hub, &lim, at + 3600).unwrap(), Did::Preparing(vec![2]), "not yet: the limit is passed, not reached");
    assert!(matches!(step(&mut st, &mut hub, &lim, at + 3601).unwrap(), Did::Unprepared(prs, why) if prs == vec![2] && why.contains("could not be read")));
    assert!(st.prepared.is_none());
    assert_eq!(hub.released, 1, "its helper branch is let go of");
}

/// Refused for good: GitHub is asked at most until the commit is old enough to be given up.
#[test]
fn a_merge_that_is_refused_for_an_hour_is_given_up_and_said() {
    let (mut st, mut hub, lim) = prepared();
    hub.ff_error = Some("502 Bad Gateway".into());
    assert!(matches!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Refused(..)));
    let at = st.prepared.as_ref().unwrap().at;
    assert!(matches!(step(&mut st, &mut hub, &lim, at + 1800).unwrap(), Did::Refused(..)));
    assert!(matches!(step(&mut st, &mut hub, &lim, at + 3601).unwrap(), Did::Unprepared(prs, why) if prs == vec![2] && why.contains("in time")));
    assert!(st.prepared.is_none() && hub.released == 1);
}

/// Reproduced by the reviewer as a loop of 200 passes with the whole queue stalled: GitHub answers the
/// fast-forward with "object does not exist" (the commit was cleaned up); no asking again will help.
#[test]
fn a_commit_that_is_gone_for_github_is_dropped_and_judged_again_not_asked_for_ever() {
    let (mut st, mut hub, lim) = prepared();
    hub.ff_error = Some("fast-forward main: 422 Object does not exist".into());
    let mut t = 4u64;
    let ffs = hub.ff_calls;
    let first = step(&mut st, &mut hub, &lim, t).unwrap();
    assert_eq!(first, Did::Rebuild(vec![2]), "the chain is built again, not merged again");
    assert!(st.prepared.is_none(), "dropped at the first answer");
    assert!(st.refusal.is_none(), "it is no refusal to wait out");
    assert!(hub.released >= 1);
    for _ in 0..40 {
        t += 1800;
        let _ = step(&mut st, &mut hub, &lim, t);
    }
    assert!(st.prepared.is_none(), "still prepared after 40 passes");
    // GitHub answers every fast-forward so, whatever commit it is asked for: the queue does not stall on
    // one commit, it builds again each time and asks once per pass at most.
    assert!(hub.ff_calls - ffs <= 40, "asked {} times in 40 passes", hub.ff_calls - ffs);
}

/// The merge commit is kept by a branch of its own from the moment it is made until the base has moved to it
/// or it is dropped, so no commit the state refers to is one nothing refers to.
#[test]
fn the_commit_is_kept_by_its_branch_until_the_landing_is_over() {
    let (mut st, mut hub, lim) = prepared();
    assert_eq!(hub.land_ref, Some(Fake::sha(&[1, 2])), "kept while it waits to be moved to");
    hub.ff_error = Some("502 Bad Gateway".into());
    assert!(matches!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Refused(..)));
    assert!(hub.land_ref.is_some() && hub.released == 0, "a refusal does not let go of it");
    hub.ff_error = None;
    assert_eq!(step(&mut st, &mut hub, &lim, 70).unwrap(), Did::MergedCombined(vec![2]));
    assert!((hub.land_ref.clone(), hub.released) == (None, 1), "let go of once the base is at it");
}

/// The freeze is looked at where the base moves, whichever step made the commit: set after it was made, it
/// holds the landing, and the commit waits.
#[test]
fn a_freeze_set_after_the_merge_was_made_holds_the_move() {
    let (mut st, mut hub, lim) = prepared();
    hub.frozen = Some("incident: merging frozen".into());
    let ffs = hub.ff_calls;
    let did = step(&mut st, &mut hub, &lim, 4).unwrap();
    assert!(matches!(did, Did::Frozen(_)), "{did:?}");
    assert_eq!((hub.base.clone(), hub.ff_calls), (vec![1], ffs), "nothing moved, nothing asked");
    assert!(st.prepared.is_some() && hub.merged_into_base.is_empty());
    hub.frozen = None;
    assert_eq!(step(&mut st, &mut hub, &lim, 5).unwrap(), Did::MergedCombined(vec![2]));
}

/// What GitHub holds a member for (a review, what it depends on) is looked at where the base moves too.
#[test]
fn a_member_held_after_the_merge_was_made_is_not_landed() {
    let (mut st, mut hub, lim) = prepared();
    hub.held.insert(2, "changes requested".into());
    let ffs = hub.ff_calls;
    let did = step(&mut st, &mut hub, &lim, 4).unwrap();
    assert!(matches!(did, Did::CalledOff(..) | Did::Held(..)), "{did:?}");
    assert_eq!((hub.base.clone(), hub.ff_calls), (vec![1], ffs));
    assert!(st.prepared.is_none() && hub.merged_into_base.is_empty() && hub.released == 1);
}

/// What a pull request has to meet to land (`[queue.land]`, judged by `rules::` through `Hub::merge_holds`) is asked
/// where the base moves, whichever road led there: a landing by merge whose commit is made is no way around it. A
/// requirement that is no longer met leaves the member out with the reason, and the base stays where it is; one
/// that only waits holds the move and is said on the member once.
#[test]
fn a_requirement_that_is_no_longer_met_after_the_merge_was_made_keeps_the_base_where_it_is() {
    let (mut st, mut hub, lim) = prepared();
    hub.merge_held.insert(2, ("2 more approval(s) needed".into(), false));
    let ffs = hub.ff_calls;
    let did = step(&mut st, &mut hub, &lim, 4).unwrap();
    assert_eq!(did, Did::CalledOff(vec![], vec![2]), "{did:?}");
    assert_eq!((hub.base.clone(), hub.ff_calls), (vec![1], ffs), "nothing moved, nothing asked of GitHub's base");
    assert_eq!(hub.ejected, vec![(2, "2 more approval(s) needed".to_string())], "out, with the reason");
    assert!(hub.merged_into_base.is_empty() && st.prepared.is_none(), "the merge is let go of");
    assert_eq!(hub.merge_asked.last(), Some(&Some(Fake::sha(&[2]))), "judged on the commit that was tested: the merge commit was never tested");
}

#[test]
fn a_requirement_that_waits_holds_the_move_and_is_said_once_on_the_member() {
    let (mut st, mut hub, lim) = prepared();
    hub.merge_held.insert(2, ("check `lint` has not reported yet".into(), true));
    let ffs = hub.ff_calls;
    for t in 4..8 {
        let did = step(&mut st, &mut hub, &lim, t).unwrap();
        assert!(matches!(did, Did::Held(_)), "{did:?}");
    }
    assert_eq!((hub.base.clone(), hub.ff_calls), (vec![1], ffs), "the base did not move while it waits");
    assert!(st.prepared.is_some(), "the commit that was made waits with it");
    assert_eq!(hub.shown.iter().filter(|s| s.0 == 2 && s.2.contains("lint")).count(), 1, "said once: {:?}", hub.shown);
    hub.merge_held.clear();
    assert_eq!(step(&mut st, &mut hub, &lim, 8).unwrap(), Did::MergedCombined(vec![2]), "met: it lands");
}

/// And what GitHub says of the members just now (`Hub::fresh`): a head that moved on is not landed.
#[test]
fn a_member_pushed_to_after_the_merge_was_made_is_not_landed() {
    let (mut st, mut hub, lim) = prepared();
    hub.pushed.insert(2);
    let ffs = hub.ff_calls;
    let did = step(&mut st, &mut hub, &lim, 4).unwrap();
    assert!(matches!(did, Did::CalledOff(..)), "{did:?}");
    assert_eq!((hub.base.clone(), hub.ff_calls), (vec![1], ffs));
    assert!(st.prepared.is_none() && hub.merged_into_base.is_empty());
}

/// One place moves the base: every other function of the core asks that one (`land::move_base`), so a
/// look a landing must make (the freeze, what holds a member, what GitHub says of it now, and what is added
/// later: a pause, a window) cannot be left out of one road to the base. The compiler holds it: `Hub::fast_forward`
/// takes a `MoveToken` that only `land` can make (the two `compile_fail` examples on the type say so); this count of
/// the places that call it, and of the places that make a token, is the second line.
#[test]
fn the_base_moves_in_one_place_only() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/core");
    let mut found: Vec<String> = Vec::new();
    let mut tokens: Vec<String> = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for (i, l) in text.lines().enumerate() {
            if l.trim_start().starts_with("//") {
                continue;
            }
            if l.contains(".fast_forward(") {
                found.push(format!("{}:{}", path.file_name().unwrap().to_string_lossy(), i + 1));
            }
            if l.contains("MoveToken::new(") || l.contains("MoveToken(()") {
                tokens.push(format!("{}:{}", path.file_name().unwrap().to_string_lossy(), i + 1));
            }
        }
    }
    assert_eq!(found.len(), 1, "the core moves the base from {found:?}: ask `land::move_base` instead, which makes the last looks");
    assert!(found[0].starts_with("land.rs:"), "{found:?}");
    assert!(tokens.iter().all(|t| t.starts_with("land.rs:")), "a token to move the base is made in `land` only: {tokens:?}");
}

/// What the reader of the repository is told the queue has in hand (`Hub::in_flight`, from `State::in_hand`): so
/// that a listing that lacks one of them is held, not read as "it left". Every batch counts, the speculative
/// ones and a landing by merge that is made and not yet moved to as well.
#[test]
fn a_batch_under_test_a_speculative_one_and_a_landing_half_done_are_all_in_hand() {
    let (mut st, mut hub, lim) = (State::default(), Fake::new(&[1, 2]), lim());
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["api"]))]);
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    hub.ci_for.insert(Fake::sha(&[2]), Verdict::Pending);
    assert_eq!(st.in_hand(), Vec::<u64>::new());
    step(&mut st, &mut hub, &lim, 0).unwrap();
    assert_eq!(st.in_hand(), vec![1]);
    step(&mut st, &mut hub, &lim, 1).unwrap();
    assert_eq!(st.in_hand(), vec![1, 2], "the second is a batch of its own beside the first");
    let (st, ..) = prepared();
    assert!(st.builds().any(|b| b.prs == vec![2]) && st.prepared.is_some());
    assert_eq!(st.in_hand(), vec![2], "the merge that is made and not yet moved to is in hand");
}

/// A method that lands what CI tested and makes no merge commit of its own (squash, rebase, fast-forward:
/// `Plan::merge_commits` off) does not join a moved base with one: the batch that passed on the old base is built again
/// on the new one, tested, and lands as tested.
#[test]
fn a_method_that_lands_what_was_tested_builds_the_batch_again_on_a_moved_base_instead_of_joining_it() {
    let (mut st, mut hub, mut lim) = (State::default(), Fake::new(&[1, 2]), lim());
    lim.plan.merge_commits = false;
    hub.shapes = BTreeMap::from([(1, shape(&["web"])), (2, shape(&["api"]))]);
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Pending);
    hub.ci_for.insert(Fake::sha(&[2]), Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Started(vec![2]));
    hub.ci_for.insert(Fake::sha(&[1]), Verdict::Green);
    hub.ci_for.insert(Fake::sha(&[2]), Verdict::Green);
    assert_eq!(step(&mut st, &mut hub, &lim, 2).unwrap(), Did::Merged(vec![1]));
    let did = step(&mut st, &mut hub, &lim, 3).unwrap();
    assert!(!matches!(did, Did::Preparing(_) | Did::MergedCombined(_)), "no merge commit is made: {did:?}");
    assert!(st.prepared.is_none() && hub.merged_into_base.is_empty(), "nothing was joined");
    // PR2 is tested again on the base that moved, and lands as tested.
    hub.ci_for.insert(Fake::sha(&[1, 2]), Verdict::Green);
    let mut landed = false;
    for t in 4..12 {
        if matches!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::Merged(p) if p == vec![2]) {
            landed = true;
            break;
        }
    }
    assert!(landed && hub.base == vec![1, 2] && hub.merged_into_base.is_empty(), "{:?} {:?}", hub.base, hub.merged_into_base);
}
