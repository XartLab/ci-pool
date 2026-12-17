//! What happens while a landing by merge cannot be finished, and what a queue does with what a stopped one left.
//! The queue goes on with what it can (tests, words), nothing lands meanwhile, a refusal that is a property of the
//! repository is not asked again for an hour, and a landing nobody recorded is found again from GitHub.
use super::combined::prepared;
use super::*;

fn shape(scopes: &[&str]) -> Shape {
    Shape { scopes: scopes.iter().map(|s| s.to_string()).collect(), ..Shape::default() }
}

/// `prepared()` with more pull requests waiting (each its own scope) and room for two batches only.
fn waiting_with(extra: &[u64]) -> (State, Fake, Limits) {
    let (st, mut hub, mut lim) = prepared();
    lim.plan.parallel = 2;
    for n in extra {
        hub.ready.push(*n);
        hub.shapes.insert(*n, shape(&[&format!("z{n}")]));
    }
    (st, hub, lim)
}

fn said_to(hub: &Fake, pr: u64, what: &str) -> bool {
    hub.shown.iter().any(|s| s.0 == pr && s.2.contains(what))
}

/// The reviewer's case: a refusal lasted an hour and nothing else was read, started or told.
#[test]
fn while_a_landing_waits_other_batches_are_tested_and_every_waiting_pull_request_is_told_why_nothing_lands() {
    let (mut st, mut hub, lim) = waiting_with(&[3, 4]);
    hub.ff_error = Some("502 Bad Gateway".into());
    // The move is refused: the step goes on, and PR3 starts beside the merge that waits.
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Started(vec![3]));
    assert!(st.prepared.is_some() && st.refusal.is_some());
    assert!(said_to(&hub, 2, "GitHub refused"), "the members are told as ever: {:?}", hub.shown);
    // PR4 waits for a place: it is told why nothing lands, in the steps that follow.
    let did = step(&mut st, &mut hub, &lim, 5).unwrap();
    assert!(matches!(did, Did::Refused(..) | Did::Waiting(_)), "{did:?}");
    assert!(said_to(&hub, 4, "nothing lands now: GitHub refused"), "{:?}", hub.shown);
    // What passes meanwhile does not land: the base does not move under the merge that was made.
    hub.ci_for.insert(Fake::sha(&[1, 3]), Verdict::Green);
    for t in 6..12 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert_eq!(hub.base, vec![1], "nothing lands while the landing waits");
    assert!(st.prepared.is_some());
    // The refusal passes: the merge lands, and then what passed lands.
    hub.ff_error = None;
    assert_eq!(step(&mut st, &mut hub, &lim, 70).unwrap(), Did::MergedCombined(vec![2]));
    let mut kinds = Vec::new();
    for t in 71..90 {
        kinds.push(step(&mut st, &mut hub, &lim, t).unwrap());
    }
    assert!(hub.base.contains(&3), "{kinds:?} {:?}", hub.base);
}

/// The one told at the end of an `Unprepared` is not told in the log only.
#[test]
fn a_landing_that_is_given_up_is_said_on_each_of_its_pull_requests() {
    let (mut st, mut hub, lim) = prepared();
    hub.ff_error = Some("502 Bad Gateway".into());
    step(&mut st, &mut hub, &lim, 4).unwrap();
    let at = st.prepared.as_ref().unwrap().at;
    let did = step(&mut st, &mut hub, &lim, at + 3601).unwrap();
    assert!(matches!(&did, Did::Unprepared(prs, why) if *prs == vec![2] && why.contains("in time")), "{did:?}");
    assert!(said_to(&hub, 2, "not landed by the merge that was made for it"), "{:?}", hub.shown);
}

/// A base whose protection asks for checks on the commit refuses the queue's fresh merge commit for good.
#[test]
fn a_refusal_that_is_a_property_of_the_repository_is_not_asked_again_and_the_queue_lands_batch_by_batch() {
    let (mut st, mut hub, lim) = waiting_with(&[3]);
    hub.merge_ff_error = Some("fast-forward main: 422 \"Required status check \\\"test\\\" is expected.\"".into());
    let merges = hub.calls["merge_commit"];
    let did = step(&mut st, &mut hub, &lim, 4).unwrap();
    assert!(matches!(&did, Did::Unprepared(prs, why) if *prs == vec![2] && why.contains("Required status check") && why.contains("bypass")), "{did:?}");
    assert!(st.prepared.is_none() && st.refusal.is_none(), "not a refusal to wait out for an hour");
    let no = st.no_merge.clone().expect("the repository is marked");
    assert!(no.why.contains("Required status check"), "the raw text is kept: {no:?}");
    assert!(said_to(&hub, 2, "Required status check"), "told on the pull request: {:?}", hub.shown);
    // From then on batches land one at a time, by fast-forward to the commit that was tested; no merge is made again.
    let mut did = Vec::new();
    for t in 5..30 {
        did.push(step(&mut st, &mut hub, &lim, t).unwrap());
    }
    assert!(hub.base.contains(&2) && hub.base.contains(&3), "{did:?} {:?}", hub.base);
    assert_eq!(hub.calls["merge_commit"], merges, "no second merge: {did:?}");
    assert!(hub.ejected.is_empty());
    assert!(no.words().contains("let the queue's identity bypass") && no.words().contains("one batch at a time"));
}

/// The base moved, the commit may be in it, and what the compare cannot say GitHub's own word for the members does.
#[test]
fn a_merge_that_cannot_be_found_in_the_base_is_a_landing_when_github_shows_its_members_merged() {
    // Unreadable for an hour: the members are merged, so it is a landing, told and counted once.
    let (mut st, mut hub, lim) = prepared();
    hub.base = vec![1, 2, 900];
    hub.compare_error = Some("GitHub did not answer".into());
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Preparing(vec![2]));
    let at = st.prepared.as_ref().unwrap().at;
    let mut counted = 0;
    for t in [at + 3601, at + 3602, at + 3603] {
        counted += matches!(step(&mut st, &mut hub, &lim, t).unwrap(), Did::MergedCombined(_)) as usize;
    }
    assert_eq!(counted, 1, "told and counted once");
    assert!(st.prepared.is_none() && hub.shown.iter().filter(|s| s.0 == 2 && s.2.contains("not tested together")).count() == 1);
    // GitHub cannot be asked either: it is not given up, it is asked again.
    let (mut st, mut hub, lim) = prepared();
    hub.base = vec![1, 2, 900];
    hub.compare_error = Some("GitHub did not answer".into());
    hub.fresh_fails = true;
    step(&mut st, &mut hub, &lim, 4).unwrap();
    let at = st.prepared.as_ref().unwrap().at;
    assert_eq!(step(&mut st, &mut hub, &lim, at + 3601).unwrap(), Did::Preparing(vec![2]));
    assert!(st.prepared.is_some());
    hub.fresh_fails = false;
    assert_eq!(step(&mut st, &mut hub, &lim, at + 3602).unwrap(), Did::MergedCombined(vec![2]));
}

/// A force push took the merge out of the base's history while GitHub shows the members merged: it was a landing.
#[test]
fn a_force_push_that_removed_the_merge_while_github_shows_the_members_merged_is_a_landing() {
    let (mut st, mut hub, lim) = prepared();
    hub.base = vec![1, 900];
    hub.merged_shown.insert(2);
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::MergedCombined(vec![2]));
    assert!(st.prepared.is_none() && told(&hub, 2));
    // Not shown merged: nothing landed, it is judged on the base as it is.
    let (mut st, mut hub, lim) = prepared();
    hub.base = vec![1, 900];
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Rebuild(vec![2]));
}

fn told(hub: &Fake, pr: u64) -> bool {
    hub.shown.iter().any(|s| s.0 == pr && s.1 == "success" && s.2.contains("not tested together"))
}

/// A queue that lost its state reads the ref the merge was kept on, once.
#[test]
fn a_queue_that_lost_its_state_finds_the_landing_a_stopped_one_left_open_from_github_alone() {
    // The move applied, the process was killed before the record was written, and the state was wiped as well.
    let (st, mut hub, lim) = prepared();
    drop(st);
    hub.base = vec![1, 2];
    hub.commits.insert(Fake::sha(&[1, 2]), vec![1, 2]);
    assert_eq!(hub.land_members, vec![2], "the commit's message names the members");
    let mut st = State::lost();
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::MergedCombined(vec![2]));
    assert!(told(&hub, 2) && hub.landed.contains(&vec![2]), "told and counted");
    assert!(hub.land_ref.is_none() && !st.recover, "the ref is let go of, and not read again");
    assert!(st.doubt.landings.iter().any(|l| l.prs == vec![2]), "recorded as a merge nothing tested together");
    let reads = hub.calls["land_ref"];
    step(&mut st, &mut hub, &lim, 5).unwrap();
    assert_eq!(hub.calls["land_ref"], reads, "once");
    // The commit never became the base: nothing landed, the ref is let go of, nobody is told.
    let (st, mut hub, lim) = prepared();
    drop(st);
    let mut st = State::lost();
    let did = step(&mut st, &mut hub, &lim, 4).unwrap();
    assert!(!matches!(did, Did::MergedCombined(_)) && hub.land_ref.is_none() && !told(&hub, 2), "{did:?}");
    // A ref that cannot be read is asked again, a few times.
    let (st, mut hub, lim) = prepared();
    drop(st);
    hub.land_ref_error = Some("GitHub did not answer".into());
    let mut st = State::lost();
    assert!(matches!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Recovering(_)) && st.recover);
    for t in 5..12 {
        let _ = step(&mut st, &mut hub, &lim, t);
    }
    assert!(!st.recover, "given up after a few tries");
}

/// Finding 28 of the seventh review: the recovery has an end when GitHub never shows a member merged, as when it
/// shows some of them.
#[test]
fn a_recovery_whose_members_github_never_shows_merged_is_given_up_and_does_not_hold_the_queue() {
    let (st, mut hub, lim) = prepared();
    drop(st);
    // The commit is in the base, and the pull request its message names is shown open.
    hub.base = vec![1];
    hub.land_ref = Some(Fake::sha(&[1]));
    hub.land_members = vec![2];
    let mut st = State::lost();
    let mut did = Vec::new();
    for t in 4..20 {
        did.push(step(&mut st, &mut hub, &lim, t).unwrap());
    }
    assert!(!st.recover && st.recover_tries == 0, "given up after the reads it is allowed: {did:?}");
    assert!(hub.land_ref.is_none(), "the ref is let go of");
    assert!(did.iter().filter(|d| matches!(d, Did::Recovering(_))).count() <= 7, "{did:?}");
    assert!(did.iter().any(|d| matches!(d, Did::Recovering(w) if w.contains("given up"))), "it says so: {did:?}");
    assert!(!did.iter().any(|d| matches!(d, Did::MergedCombined(_))), "nothing is counted as a landing that GitHub does not show merged: {did:?}");
    assert!(did.iter().any(|d| matches!(d, Did::Started(_) | Did::Merged(_))), "and the queue goes on with what it was doing: {did:?}");
}

/// A members' line is the last line of the message, bounded.
#[test]
fn the_members_of_a_merge_are_the_last_line_of_its_message() {
    use crate::core::{members_from_message, members_line};
    assert_eq!(members_line(&[12, 15, 19]), "Queue-Members: 12 15 19");
    let msg = format!("Merge queue batch abc into main\n\n{}\n", members_line(&[12, 15, 19]));
    assert_eq!(members_from_message(&msg), vec![12, 15, 19]);
    assert!(members_from_message("Merge pull request #3 from x/y").is_empty());
    assert!(members_from_message("Queue-Members: 1 2\n\nsomething after").is_empty(), "only the last line counts");
    let batch: Vec<u64> = (1..=128).collect();
    assert_eq!(members_from_message(&members_line(&batch)), batch, "a batch of the most batch_max allows is named whole");
    let stack: Vec<u64> = (1..=128 * 128).collect();
    assert_eq!(members_from_message(&members_line(&stack)), stack, "the most a merge can land: 128 batches of 128, named whole, not cut at a number the settings allow past");
    let many: Vec<u64> = (1..=20_000).collect();
    assert_eq!(members_from_message(&members_line(&many)).len(), 128 * 128, "bounded");
}

/// Every waiting pull request is told the base is red (or unanswered) and that the queue goes one at a time;
/// the one tried on it that was red is told its own change may be at fault too and how that is found out.
#[test]
fn every_waiting_pull_request_is_told_when_the_base_is_red_not_only_the_ones_tried() {
    let (mut st, mut hub, lim) = super::doubt::failed_on_the_merge(Verdict::Red);
    for n in [4, 5, 6] {
        hub.ready.push(n);
        hub.shapes.insert(n, shape(&["z"]));
    }
    for t in 6..12 {
        let _ = step(&mut st, &mut hub, &lim, t);
    }
    for n in [4, 5, 6] {
        assert!(hub.shown.iter().any(|s| s.0 == n && s.2.contains("base branch is red") && s.2.contains("one at a time")), "PR{n} waits behind the red base and is told: {:?}", hub.shown);
    }
    let tried = hub.shown.iter().find(|s| s.0 == 3 && s.2.contains("tested with it and still red")).expect("PR3 was tried");
    assert!(tried.2.contains("its own change may be at fault") && tried.2.contains("tested once more"), "{}", tried.2);
}

#[test]
fn every_waiting_pull_request_is_told_when_the_test_of_the_base_says_nothing() {
    let (mut st, mut hub, lim) = super::doubt::failed_on_the_merge(Verdict::Nothing);
    let lim = Limits { no_ci_secs: 100, ..lim };
    for n in [4, 5] {
        hub.ready.push(n);
        hub.shapes.insert(n, shape(&["z"]));
    }
    for t in [6, 50, 120, 121, 122, 123] {
        let _ = step(&mut st, &mut hub, &lim, t);
    }
    assert!(st.doubt.unsure.is_some());
    for n in [4, 5] {
        assert!(hub.shown.iter().any(|s| s.0 == n && s.2.contains("said nothing") && s.2.contains("one at a time")), "PR{n}: {:?}", hub.shown);
    }
}

/// One budget for the step: a long list of the untold does not keep the pull request that was let go of from being
/// told so, and the step does not write more than the budget however many reasons it has.
#[test]
fn the_telling_of_one_step_has_one_budget_and_a_pull_request_let_go_of_is_not_starved() {
    let (mut st, mut hub) = (State::default(), Fake::new(&(1..=80).collect::<Vec<u64>>()));
    for n in 1..=80 {
        hub.held.insert(n, "review required".into());
    }
    assert!(matches!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Held(_)));
    assert_eq!(hub.shown.len(), LIM.told, "the budget of one step");
    // PR1 is let go of while sixty are still untold: it is told in the next step, not after all of them.
    hub.held.remove(&1);
    let before = hub.shown.len();
    step(&mut st, &mut hub, &LIM, 1).unwrap();
    assert!(hub.shown[before..].iter().any(|s| s.0 == 1 && s.2 == "in the merge queue"), "{:?}", &hub.shown[before..]);
    assert!(hub.shown.len() - before <= LIM.told + 1, "{} writes in one step", hub.shown.len() - before);
}

/// The landing's own words and the others' are written from one budget.
#[test]
fn what_a_landing_that_waits_and_a_red_base_tell_in_one_step_is_bounded_together() {
    let (mut st, mut hub, lim) = waiting_with(&(3..=60).collect::<Vec<u64>>());
    hub.ff_error = Some("502 Bad Gateway".into());
    let before = hub.shown.len();
    step(&mut st, &mut hub, &lim, 4).unwrap();
    let told: usize = hub.shown[before..].iter().filter(|s| s.0 != 2).count();
    assert!(told <= lim.told, "{told} writes to pull requests that wait, in one step");
}

/// Seed 1012556 of the model: the move applied, its answer was lost and someone pushed on top, the reads that would show
/// it fail, so the landing waits (not yet recorded); a batch started on that base goes red, and the pair that made the base
/// bad is the landing's, not the batch's. The queue does not blame it before the landing is settled.
#[test]
fn a_red_on_a_batch_started_while_a_landing_waits_blames_nobody_until_the_landing_is_settled() {
    let (mut st, mut hub, lim) = waiting_with(&[3]);
    // The base holds the merge and one more commit on top; the compare that would say so is not answered.
    hub.base = vec![1, 2, 900];
    hub.compare_error = Some("GitHub did not answer".into());
    let did = step(&mut st, &mut hub, &lim, 4).unwrap();
    assert_eq!(did, Did::Started(vec![3]), "the landing waits and the queue goes on");
    assert!(st.prepared.is_some());
    let b = st.builds().find(|b| b.prs == vec![3]).unwrap().clone();
    assert!(b.started_under.is_some(), "it knows what it was started under");
    hub.ci_for.insert(b.tip.clone(), Verdict::Red);
    for t in 5..9 {
        let did = step(&mut st, &mut hub, &lim, t).unwrap();
        assert!(!matches!(did, Did::Ejected(..)), "{did:?}");
        assert!(hub.ejected.is_empty(), "nobody is ejected while the landing is not settled: {:?}", hub.ejected);
    }
    // The landing is settled: recorded, and the red is of a base that holds it: the base is tested as it is first.
    hub.compare_error = None;
    assert_eq!(step(&mut st, &mut hub, &lim, 9).unwrap(), Did::MergedCombined(vec![2]));
    assert!(told(&hub, 2) && st.prepared.is_none());
    let did = step(&mut st, &mut hub, &lim, 10).unwrap();
    assert!(matches!(&did, Did::BaseInDoubt(prs, _) if *prs == vec![3]), "{did:?}");
    assert!(hub.ejected.is_empty(), "{:?}", hub.ejected);
}

/// Telling is not gated by a free place: with every place busy a base in question is told to every waiting pull request,
/// `Limits::told` writes a step, and when the doubt is over the words are taken back at the same pace until none is left.
#[test]
fn five_thousand_waiting_are_told_the_base_is_in_question_and_told_it_is_over_at_the_pace_of_the_budget_with_every_place_busy() {
    let all: Vec<u64> = (1..=5000).collect();
    let (mut st, mut hub) = (State::default(), Fake::new(&all));
    st.doubt.unsure = Some(crate::core::doubt::Unsure { commit: hub.base_sha().unwrap(), tries: 1, next: 10_000_000, tried: Vec::new() });
    // The first step tells as many as the budget lets and starts a batch: from then on the only place is busy.
    let Did::Started(batch) = step(&mut st, &mut hub, &LIM, 0).unwrap() else { panic!("a batch starts") };
    hub.ci_for.insert(Fake::sha(&batch), Verdict::Pending);
    let (mut steps, mut writes_max) = (0usize, 0usize);
    while st.shown.len() < 5000 && steps < 400 {
        let before = hub.shown.len();
        steps += 1;
        step(&mut st, &mut hub, &LIM, steps as u64).unwrap();
        writes_max = writes_max.max(hub.shown.len() - before);
    }
    let pace = 5000 / LIM.told;
    assert!(writes_max <= LIM.told, "{writes_max} writes in one step");
    assert!((pace - 5..=pace + 5).contains(&steps), "told in {steps} steps at {} a step: {} told", LIM.told, st.shown.len());
    assert!(hub.shown.iter().all(|s| s.2.contains("one at a time")), "what is said");
    // The doubt is over: the words are taken back at the same pace, and no pull request keeps them (the members of the
    // batch under test have what is said of the landing, not of the queue, to keep).
    st.doubt.unsure = None;
    let (mut cleared, mut writes_max) = (0usize, 0usize);
    while st.shown.len() > batch.len() && cleared < 400 {
        let before = hub.shown.len();
        cleared += 1;
        step(&mut st, &mut hub, &LIM, 1000 + cleared as u64).unwrap();
        writes_max = writes_max.max(hub.shown.len() - before);
    }
    assert!(writes_max <= LIM.told, "{writes_max} writes in one step");
    assert!((pace - 5..=pace + 10).contains(&cleared), "taken back in {cleared} steps");
    for n in (1..=5000).filter(|n| !batch.contains(n)) {
        let last = hub.shown.iter().rev().find(|s| s.0 == n).map(|s| s.2.as_str());
        assert_eq!(last, Some("in the merge queue"), "PR{n} keeps {last:?}");
    }
}

/// A base that takes changes only by pull request refuses the fast-forward too: nothing lands here, and every waiting
/// pull request is told so (not only the members), until a move works.
#[test]
fn a_fast_forward_that_is_refused_for_a_property_of_the_base_is_told_to_every_waiting_pull_request() {
    let lim = Limits { batch_max: 1, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1]));
    hub.ff_error = Some("fast-forward main: 403 \"GH006: Protected branch update failed: Changes must be made through a pull request.\"".into());
    let did = step(&mut st, &mut hub, &lim, 1).unwrap();
    assert!(matches!(did, Did::Refused(..)), "{did:?}");
    assert!(st.no_land.as_ref().is_some_and(|n| n.why.contains("GH006")), "{:?}", st.no_land);
    for t in 2..5 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    for n in [2, 3] {
        assert!(said_to(&hub, n, "nothing can land on this base branch"), "PR{n}: {:?}", hub.shown);
    }
    assert!(st.no_land.as_ref().unwrap().words_land().contains("bypass"));
    // The move works again: the words are gone with it, and what waited lands.
    hub.ff_error = None;
    let mut dids = Vec::new();
    for t in [100, 4000, 4001, 4002, 4003, 4004] {
        dids.push(step(&mut st, &mut hub, &lim, t).unwrap());
    }
    assert!(st.no_land.is_none() && hub.base.contains(&1), "{dids:?} {:?}", hub.base);
}

/// What GitHub says that the queue does not know as a property of the repository: the merge is given up after an
/// hour, and the same merge made again and given up again is not done for ever: at the third give-up the queue goes
/// batch by batch, keeps the raw text for `doctor`, and says so on the members.
#[test]
fn a_refusal_the_list_does_not_know_is_treated_as_a_property_after_three_give_ups() {
    let (mut st, mut hub, lim) = waiting_with(&[]);
    hub.ff_error = Some("fast-forward main: 500 \"Something we have no word for\"".into());
    let mut said = Vec::new();
    for round in 0..3u64 {
        let base = 10_000 * round;
        if st.prepared.is_none() {
            // The first round made the merge in `prepared()`; the next ones made it again.
            assert!(round > 0 && hub.calls["merge_commit"] > 0);
        }
        let at = st.prepared.as_ref().map_or(base, |p| p.at);
        step(&mut st, &mut hub, &lim, at + 1).unwrap();
        let did = step(&mut st, &mut hub, &lim, at + 3601).unwrap();
        assert!(matches!(&did, Did::Unprepared(prs, _) if *prs == vec![2]), "round {round}: {did:?}");
        said.push(did);
        if round < 2 {
            // The refusal passed for a moment: the merge is made again by the next landing.
            assert!(st.no_merge.is_none(), "not yet: {:?}", st.no_merge);
            // Another batch of the same pull request lands by merge again: put it back as it was.
            let (st2, hub2, _) = prepared();
            st.prepared = st2.prepared.clone().map(|mut p| { p.at = at + 3700; p });
            st.refusal = None;
            hub.base = hub2.base.clone();
        }
    }
    let no = st.no_merge.clone().expect("the third give-up marks the repository");
    assert!(no.counted && no.why.contains("Something we have no word for"), "the raw text is kept: {no:?}");
    assert!(said_to(&hub, 2, "one batch at a time") || said_to(&hub, 2, "batch by batch"), "told on the member: {:?}", hub.shown);
    // It ends with a reload, not before: an hour on it is still in force.
    assert!(!no.over(no.since + 100_000));
}

/// A refusal named by its words ends after an hour: the queue asks again.
#[test]
fn a_property_named_by_the_words_is_believed_for_an_hour_and_then_the_queue_tries_merging_again() {
    let (mut st, mut hub, lim) = waiting_with(&[]);
    hub.merge_ff_error = Some("fast-forward main: 422 \"Required status check \\\"test\\\" is expected.\"".into());
    let did = step(&mut st, &mut hub, &lim, 4).unwrap();
    assert!(matches!(did, Did::Unprepared(..)), "{did:?}");
    let since = st.no_merge.as_ref().expect("marked").since;
    assert!(!st.no_merge.as_ref().unwrap().counted);
    step(&mut st, &mut hub, &lim, since + 10).unwrap();
    assert!(st.no_merge.is_some(), "an hour has not passed");
    step(&mut st, &mut hub, &lim, since + 3601).unwrap();
    assert!(st.no_merge.is_none(), "an hour has passed: asked again");
}

/// Someone merged a member by hand (as a commit that is not the queue's): that is not the queue's landing.
#[test]
fn a_pull_request_someone_else_merged_is_not_counted_as_landed_by_the_queue() {
    let (mut st, mut hub, lim) = prepared();
    hub.base = vec![1, 900];
    hub.merged_shown.insert(2);
    hub.merged_by_other.insert(2);
    let did = step(&mut st, &mut hub, &lim, 4).unwrap();
    assert!(!matches!(did, Did::MergedCombined(_)) && !told(&hub, 2), "{did:?} {:?}", hub.shown);
}

/// Integration's pause means nothing is tested and nothing lands: it is asked at the top of the step, and a landing that
/// waits does not let the work through. With the merge made and its move refused, a pause stops the batch that would
/// have started beside it, and the move itself.
#[test]
fn a_pause_while_a_landing_waits_builds_and_tests_nothing_and_does_not_move_the_base() {
    use crate::core::rules::PauseRec;
    let (mut st, mut hub, lim) = waiting_with(&[3]);
    hub.ff_error = Some("502 Bad Gateway".into());
    hub.rules = Rules { pause: Some(PauseRec { repo: None, base: None, reason: "CI incident".into(), since: 1 }), ..Rules::default() };
    let (built, tested, ffs) = (hub.built_on.len(), hub.tested.len(), hub.ff_calls);
    for t in 4..9 {
        let did = step(&mut st, &mut hub, &lim, t).unwrap();
        assert!(matches!(did, Did::Paused(_)), "{did:?}");
    }
    assert_eq!((hub.built_on.len(), hub.tested.len(), hub.ff_calls), (built, tested, ffs), "nothing built, nothing tested, nothing moved");
    assert!(st.prepared.is_some(), "the merge that was made waits for the pause to end");
    assert!(hub.ready.contains(&3) && st.builds().all(|b| !b.prs.contains(&3)));
    // The pause ends: the work goes on and the landing is made.
    hub.rules = Rules::default();
    hub.ff_error = None;
    let did = step(&mut st, &mut hub, &lim, 9).unwrap();
    assert!(matches!(did, Did::MergedCombined(_) | Did::Started(_)), "{did:?}");
}

/// Integration's freeze stops landing only: held pull requests are still tested, so a landing that waits behind a freeze
/// does not stop a new batch from starting.
#[test]
fn a_freeze_while_a_landing_waits_still_starts_and_tests_batches_and_only_the_landing_waits() {
    let (mut st, mut hub, lim) = waiting_with(&[3]);
    hub.frozen = Some("incident: merging frozen".into());
    let ffs = hub.ff_calls;
    assert_eq!(step(&mut st, &mut hub, &lim, 4).unwrap(), Did::Started(vec![3]), "the freeze holds the landing, not the test");
    assert_eq!((hub.base.clone(), hub.ff_calls), (vec![1], ffs), "the base did not move");
    assert!(st.prepared.is_some());
    // What passes meanwhile is tested and does not land; at the thaw the merge lands first.
    hub.ci_for.insert(Fake::sha(&[1, 3]), Verdict::Green);
    for t in 5..9 {
        step(&mut st, &mut hub, &lim, t).unwrap();
    }
    assert_eq!((hub.base.clone(), hub.ff_calls), (vec![1], ffs), "nothing lands under the freeze");
    hub.frozen = None;
    assert_eq!(step(&mut st, &mut hub, &lim, 9).unwrap(), Did::MergedCombined(vec![2]));
}
