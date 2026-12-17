//! What a person changes in a stack while the queue holds it, seen when it is read fresh: right before a
//! batch is built, while it is tested and right before the base moves (`stack::changed`, `stack::judge`), and
//! how long a pull request may wait for the rest of its stack. See `Hub::fresh`.
use super::*;
use crate::stacks::{Member, Standing, Stacks};

fn chain(hub: &mut Fake, members: &[u64]) {
    hub.layout.stacks.root = "main".into();
    for (i, n) in members.iter().enumerate() {
        let base = if i == 0 { "main".to_string() } else { format!("b{}", members[i - 1]) };
        hub.layout.stacks.members.insert(*n, Member { number: *n, head_sha: format!("h{n}"), head_ref: format!("b{n}"), base_ref: base, standing: Standing::Open });
        if i > 0 {
            hub.layout.stacks.parent.insert(*n, members[i - 1]);
        }
    }
}

/// What GitHub says of #n when nothing changed, with the queue's label on it.
fn same(hub: &Fake, n: u64) -> Now {
    let m = hub.layout.stacks.members[&n].clone();
    Now { open: true, merged: false, base: m.base_ref, head: m.head_sha, updated: String::new(), labels: vec!["ready-to-merge".into()] }
}

fn why_of(d: &Did) -> Vec<(u64, String)> {
    match d {
        Did::Held(h) => h.clone(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_stack_of_three_lands_each_member_on_its_parents_branch_and_a_member_pointed_elsewhere_does_not() {
    use super::super::gate::fresh_split;
    let members = |n: &[u64]| -> Vec<Pr> { n.iter().map(|k| Pr { number: *k, head_sha: format!("h{k}") }).collect() };
    // #1 stands on the queue's base, #2 on #1's branch, #3 on #2's: that is what GitHub says and what the queue read, so
    // nothing of the three is "moved to another base", and one request asks about all of them.
    let (st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    let (kept, changed) = fresh_split(&st, &mut hub, &members(&[1, 2, 3])).unwrap();
    assert_eq!((kept.iter().map(|p| p.number).collect::<Vec<_>>(), changed.is_empty()), (vec![1, 2, 3], true));
    assert_eq!(hub.fresh_calls, vec![vec![1, 2, 3]]);
    // The stack goes through the steps: built, tested, landed.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![1, 2, 3]));
    // A person pointed #2 at another branch: it, and #3 that stands on it, are not what was read; #1 is.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    let f = Now { base: "elsewhere".into(), ..same(&hub, 2) };
    hub.fresh_over.insert(2, f);
    let (kept, changed) = fresh_split(&st, &mut hub, &members(&[1, 2, 3])).unwrap();
    assert_eq!(kept.iter().map(|p| p.number).collect::<Vec<_>>(), vec![1]);
    assert_eq!(changed.iter().map(|c| c.0).collect::<Vec<_>>(), vec![2, 3]);
    assert!(changed.iter().all(|c| c.1.contains("#2 now stands on elsewhere, it stood on b1")), "{changed:?}");
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    // A member that is not in a stack stands on the queue's base: on another one it is left out.
    let (st, mut hub) = (State::default(), Fake::new(&[1, 2, 7]));
    chain(&mut hub, &[1, 2]);
    hub.moved_base.insert(7);
    let (kept, changed) = fresh_split(&st, &mut hub, &members(&[1, 2, 7])).unwrap();
    assert_eq!((kept.iter().map(|p| p.number).collect::<Vec<_>>(), changed.iter().map(|c| c.0).collect::<Vec<_>>()), (vec![1, 2], vec![7]));
    // And at the landing: pointed elsewhere after the test began, the stack above it does not land and the rest goes on.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    let before = hub.fresh_calls.len();
    hub.fresh_late_after = before + 2;
    let f = Now { base: "elsewhere".into(), ..same(&hub, 3) };
    hub.fresh_late.insert(3, f);
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::CalledOff(vec![1, 2], vec![3]));
    assert_eq!((hub.ff_calls, st.pending.front().map(|p| p.prs.clone())), (0, Some(vec![1, 2])));
}

#[test]
fn a_stack_a_person_pointed_elsewhere_is_not_built_and_each_member_is_told_why() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    // The queue read #1 on `main`; a person has pointed it at another branch since.
    let f = Now { base: "other".into(), ..same(&hub, 1) };
    hub.fresh_over.insert(1, f);
    let d = step(&mut st, &mut hub, &LIM, 0).unwrap();
    let held = why_of(&d);
    assert_eq!(held.iter().map(|h| h.0).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert!(held.iter().all(|h| h.1.contains("#1 now stands on other, it stood on main")), "{held:?}");
    assert!(hub.commits.is_empty() && hub.tested.is_empty() && st.cur.is_none(), "nothing was built");
    assert_eq!(hub.shown.iter().map(|s| s.0).collect::<Vec<_>>(), vec![1, 2, 3]);
}

#[test]
fn a_member_of_a_stack_that_is_closed_or_merged_or_has_a_new_commit_stops_the_build_too() {
    for (what, change) in [("was closed", Now { open: false, ..Default::default() }), ("was merged", Now { open: false, merged: true, ..Default::default() })] {
        let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
        chain(&mut hub, &[1, 2]);
        hub.fresh_over.insert(1, change);
        let held = why_of(&step(&mut st, &mut hub, &LIM, 0).unwrap());
        assert!(held.len() == 2 && held.iter().all(|h| h.1.contains(&format!("#1 {what}"))), "{what}: {held:?}");
        assert!(hub.commits.is_empty());
    }
    // A new commit on the one in the middle: #1 is not touched and goes on alone; #2 and what stands on it are left out and told.
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    let f = Now { head: "new".into(), ..same(&hub, 2) };
    hub.fresh_over.insert(2, f);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1]));
    assert_eq!(hub.shown.iter().map(|s| (s.0, s.2.contains("#2 has a new commit"))).collect::<Vec<_>>(), vec![(2, true), (3, true)]);
}

#[test]
fn a_parent_a_person_closed_while_the_stack_is_tested_calls_the_test_off() {
    let lim = Limits { batch_max: 4, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    hub.ci = Some(Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &lim, 1).unwrap(), Did::Waiting(vec![1, 2, 3]));
    // GitHub's list of labelled pull requests has not caught up (it may be a minute behind): only the fresh read says.
    hub.fresh_over.insert(1, Now { open: false, ..Default::default() });
    let d = step(&mut st, &mut hub, &lim, 2).unwrap();
    assert_eq!(d, Did::CalledOff(vec![], vec![1, 2, 3]), "{d:?}");
    assert!(st.cur.is_none() && hub.called_off.len() == 1 && hub.ff_calls == 0);
}

#[test]
fn a_parent_that_changed_between_the_read_and_the_move_of_the_base_does_not_land() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    // The step reads the front, then the batch under test, then (right before the base moves) the members: the
    // change shows only to the last of the three.
    let before = hub.fresh_calls.len();
    hub.fresh_late_after = before + 2;
    let f = Now { base: "other".into(), ..same(&hub, 1) };
    hub.fresh_late.insert(1, f);
    let d = step(&mut st, &mut hub, &LIM, 1).unwrap();
    assert_eq!(hub.fresh_calls.len(), before + 3, "front, test and landing each read fresh");
    assert_eq!(d, Did::CalledOff(vec![], vec![1, 2]), "{d:?}");
    assert_eq!((hub.ff_calls, hub.base.clone(), st.cur.is_none()), (0, vec![], true));
}

#[test]
fn a_stack_a_person_changed_is_not_built_even_when_its_content_is_known_to_be_green() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 1).unwrap(), Did::Merged(vec![1, 2]));
    // The same content comes back (base reset, queued again): it would land without a rerun, unless the stack changed.
    hub.base = vec![];
    let before = hub.fresh_calls.len();
    hub.fresh_late_after = before + 1;
    hub.fresh_late.insert(2, Now { open: false, ..Default::default() });
    let d = step(&mut st, &mut hub, &LIM, 2).unwrap();
    assert_eq!(hub.fresh_calls.len(), before + 2, "the front and the build each read fresh; the landing of content known to be green is in the same step as the build's read");
    assert_eq!(d, Did::Started(vec![1]), "#2 is left out of the build, and what is built of #1 alone is not what was known");
    assert_eq!((hub.base.clone(), hub.ff_calls), (vec![], 1), "the base did not move again");
}

#[test]
fn a_failed_read_builds_nothing_and_a_batch_that_stands_on_the_base_alone_is_asked_about_for_itself_only() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2]));
    chain(&mut hub, &[1, 2]);
    hub.fresh_fails = true;
    let before = st.clone();
    assert!(step(&mut st, &mut hub, &LIM, 0).unwrap_err().contains("GitHub did not answer"));
    assert_eq!((st, hub.commits.len()), (before, 0));
    // Pull requests that stand on the base alone have nothing below them to read: one request, for them.
    let (mut st, mut hub) = (State::default(), Fake::new(&[7, 8]));
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![7, 8]));
    assert_eq!(hub.fresh_calls, vec![vec![7, 8]]);
}

#[test]
fn the_front_of_the_queue_is_read_fresh_at_the_start_of_every_step_and_a_failed_read_stops_nothing() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3, 9]));
    chain(&mut hub, &[1, 2, 3]);
    hub.own_checks.insert(9, Verdict::Pending);
    assert_eq!(step(&mut st, &mut hub, &LIM, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    // The batch under test and the stack's members; #9 stands on the base, so it is none.
    assert_eq!(st.front, vec![1, 2, 3]);
    hub.ci = Some(Verdict::Pending);
    let before = hub.fresh_calls.len();
    step(&mut st, &mut hub, &LIM, 1).unwrap();
    assert_eq!(hub.fresh_calls[before], vec![1, 2, 3]);
    hub.fresh_fails = true;
    assert_eq!(step(&mut st, &mut hub, &LIM, 2).unwrap_err(), "GitHub did not answer", "the read of the test itself is not skipped");
}

#[test]
fn judge_names_what_changed_the_member_it_is_about_and_says_nothing_of_what_it_does_not_know() {
    let mut s = Stacks { root: "main".into(), ..Stacks::default() };
    for (i, n) in [1u64, 2, 3].iter().enumerate() {
        let base = if i == 0 { "main".to_string() } else { format!("b{}", i) };
        s.members.insert(*n, Member { number: *n, head_sha: format!("h{n}"), head_ref: format!("b{n}"), base_ref: base, standing: Standing::Open });
        if i > 0 {
            s.parent.insert(*n, *n - 1);
        }
    }
    let ok = |n: u64| Now { open: true, merged: false, base: s.members[&n].base_ref.clone(), head: s.members[&n].head_sha.clone(), updated: String::new(), labels: vec!["ready-to-merge".into()] };
    let all: BTreeMap<u64, Now> = [1, 2, 3].iter().map(|n| (*n, ok(*n))).collect();
    let own: BTreeSet<u64> = BTreeSet::from([1, 3]);
    let judge = |f: &BTreeMap<u64, Now>, prs: &[u64]| {
        let f: BTreeMap<u64, Labelled> = f.iter().map(|(n, x)| (*n, x.about(*n))).collect();
        crate::core::stack::judge(&s, &own, "ready-to-merge", prs, &f)
    };
    assert!(judge(&all, &[1, 2, 3]).is_empty());
    // Closed, merged, pointed elsewhere, a new commit, a label taken off one that carried it: each names its member, for everything above it.
    let cases: Vec<(&str, u64, Now)> = vec![
        ("#2 was closed", 2, Now { open: false, ..ok(2) }),
        ("#2 was merged", 2, Now { merged: true, ..ok(2) }),
        ("#1 now stands on x, it stood on main", 1, Now { base: "x".into(), ..ok(1) }),
        ("#2 has a new commit", 2, Now { head: "z".into(), ..ok(2) }),
        ("#1 lost the queue label", 1, Now { labels: vec!["other".into()], ..ok(1) }),
    ];
    for (words, k, f) in cases {
        let mut now = all.clone();
        now.insert(k, f);
        let said = judge(&now, &[1, 2, 3]);
        let expect: Vec<u64> = (k..=3).collect();
        assert_eq!(said.iter().map(|d| d.0).collect::<Vec<_>>(), expect, "{words}");
        assert!(said.iter().all(|d| d.1.contains(words)), "{words}: {said:?}");
    }
    // #2 never carried the label itself: it is queued for #3, so its labels say nothing.
    let mut now = all.clone();
    now.insert(2, Now { labels: vec![], ..ok(2) });
    assert!(judge(&now, &[1, 2, 3]).is_empty());
    // What GitHub did not give is not judged; what is not asked about is not either.
    let mut now = all.clone();
    now.remove(&1);
    assert!(judge(&now, &[1, 2, 3]).is_empty());
    let mut now = all.clone();
    now.insert(3, Now { open: false, ..ok(3) });
    assert_eq!(judge(&now, &[1, 2]), vec![]);
    // A label that is spelled in another case is the same label.
    let mut now = all.clone();
    now.insert(1, Now { labels: vec!["Ready-To-Merge".into()], ..ok(1) });
    assert!(judge(&now, &[1, 2, 3]).is_empty());
}

#[test]
fn a_pull_request_that_waits_for_a_parent_that_is_not_queued_is_a_need_after_an_hour_and_taken_out_after_a_day() {
    use crate::core::stack::{waiting_needs, WAIT_NEED, WAIT_OUT};
    // #2 and #3 are labelled; #1 below them is open and not queued (it lost its label, or the stack is too long to bring along).
    let (mut st, mut hub) = (State::default(), Fake::new(&[2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    assert_eq!(step(&mut st, &mut hub, &LIM, 100).unwrap(), Did::Held(vec![(2, "waiting for the rest of the stack: #1 is not queued".into()), (3, "waiting for the rest of the stack: #1 is not queued".into())]));
    assert_eq!(st.waiting.keys().copied().collect::<Vec<_>>(), vec![2, 3]);
    assert!(st.waiting.values().all(|w| w.since == 100 && w.on == 1));
    assert!(waiting_needs(&st, 100 + WAIT_NEED - 1).is_empty());
    // Waiting for #1 only, said once for the one that is missing, not once for each that waits.
    let needs = waiting_needs(&st, 100 + WAIT_NEED);
    assert_eq!(needs.len(), 1, "{needs:?}");
    assert!(needs[0].what.contains("#1 is not queued") && needs[0].what.contains("#2, #3") && needs[0].fix.contains("label #1"), "{:?}", needs[0]);
    assert_eq!(needs[0].pr, Some(1));
    // Still waiting a day later: the lowest of them is taken out with the reason, and what stands on it with it.
    step(&mut st, &mut hub, &LIM, 100 + WAIT_OUT - 1).unwrap();
    assert!(hub.ejected.is_empty());
    step(&mut st, &mut hub, &LIM, 100 + WAIT_OUT).unwrap();
    step(&mut st, &mut hub, &LIM, 100 + WAIT_OUT + 1).unwrap();
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![2, 3]);
    assert!(hub.ejected[0].1.contains("waited more than 24 hours for the rest of its stack") && hub.ejected[0].1.contains("#1 is not queued") && hub.ejected[0].1.contains("label #1"), "{:?}", hub.ejected[0]);
    assert!(hub.ejected[1].1.starts_with("stack-predecessor-dequeued: #2 below it in its stack left the queue"), "{:?}", hub.ejected[1]);
    assert!(st.waiting.is_empty() && st.cascade.is_empty());
}

#[test]
fn a_pull_request_stops_waiting_when_the_parent_is_queued_again_and_the_time_starts_over_for_another() {
    use crate::core::stack::{waiting_needs, WAIT_NEED};
    let (mut st, mut hub) = (State::default(), Fake::new(&[2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    assert_eq!(st.waiting.len(), 2);
    // #1 is labelled again before the hour is out: nobody waits, and no need is left behind.
    hub.ready = vec![1, 2, 3];
    hub.own_checks.insert(1, Verdict::Pending);
    step(&mut st, &mut hub, &LIM, WAIT_NEED - 1).unwrap();
    assert!(st.waiting.is_empty() && waiting_needs(&st, WAIT_NEED * 5).is_empty());
    // Out again later: counted from the new start, not from the first time.
    hub.ready = vec![2, 3];
    step(&mut st, &mut hub, &LIM, WAIT_NEED + 10).unwrap();
    assert!(st.waiting.values().all(|w| w.since == WAIT_NEED + 10));
}

#[test]
fn a_label_missing_on_one_read_and_back_on_the_next_takes_nobody_out() {
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.own_checks.insert(1, Verdict::Pending);
    step(&mut st, &mut hub, &LIM, 0).unwrap();
    // GitHub's answer lags: for one step #1 does not show its label (the listing and the read of it agree).
    hub.propagated.insert(1);
    step(&mut st, &mut hub, &LIM, 20).unwrap();
    assert!(hub.ejected.is_empty() && st.cascade.is_empty());
    assert_eq!((st.stack_doubt.clone(), st.own.clone()), (BTreeSet::from([1]), BTreeSet::from([1, 2, 3])), "kept in `own` so the next read can agree or not");
    // It is back at the next one: nobody left, and nothing is in doubt any more.
    hub.propagated.remove(&1);
    for t in [40, 60] {
        step(&mut st, &mut hub, &LIM, t).unwrap();
    }
    assert!(hub.ejected.is_empty() && st.cascade.is_empty() && st.stack_doubt.is_empty(), "{:?}", hub.ejected);
    assert_eq!(st.own, BTreeSet::from([1, 2, 3]));
}

#[test]
fn a_reload_with_another_queue_label_takes_nobody_out_while_only_the_top_carries_it() {
    let lim = Limits { batch_max: 4, ..LIM };
    let (mut st, mut hub) = (State::default(), Fake::new(&[1, 2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    assert_eq!(step(&mut st, &mut hub, &lim, 0).unwrap(), Did::Started(vec![1, 2, 3]));
    hub.ci = Some(Verdict::Pending);
    step(&mut st, &mut hub, &lim, 1).unwrap();
    assert_eq!((st.own.clone(), st.own_label.as_str()), (BTreeSet::from([1, 2, 3]), "ready-to-merge"));
    // The configuration is reloaded with another label. Only the top carries it yet; the others are queued through it.
    hub.label_name = Some("merge-it".into());
    hub.propagated.extend([1, 2]);
    for t in 2..8 {
        let d = step(&mut st, &mut hub, &lim, t).unwrap();
        assert_eq!(d, Did::Waiting(vec![1, 2, 3]), "step {t}: the test goes on");
    }
    assert!(hub.ejected.is_empty() && st.cascade.is_empty() && hub.called_off.is_empty(), "{:?}", hub.ejected);
    assert_eq!((st.own.clone(), st.own_label.as_str(), st.stack_doubt.is_empty()), (BTreeSet::from([3]), "merge-it", true));
    // From then on the new label is the one that counts: #3 loses it, and nothing stands above it.
    hub.propagated.insert(3);
    step(&mut st, &mut hub, &lim, 9).unwrap();
    assert!(hub.ejected.is_empty());
}

#[test]
fn a_pull_request_that_waits_for_a_draft_parent_is_a_need_after_an_hour_naming_it_and_taken_out_after_a_day() {
    use crate::core::stack::{waiting_needs, WAIT_NEED, WAIT_OUT};
    let (mut st, mut hub) = (State::default(), Fake::new(&[2, 3]));
    chain(&mut hub, &[1, 2, 3]);
    hub.layout.stacks.members.get_mut(&1).unwrap().standing = Standing::Draft;
    let said = why_of(&step(&mut st, &mut hub, &LIM, 100).unwrap());
    assert_eq!(said.iter().map(|d| d.0).collect::<Vec<_>>(), vec![2, 3]);
    assert!(said.iter().all(|d| d.1.contains("#1 is a draft")), "{said:?}");
    assert!(st.waiting.values().all(|w| w.on == 1 && w.draft && w.since == 100), "{:?}", st.waiting);
    assert!(waiting_needs(&st, 100 + WAIT_NEED - 1).is_empty());
    let needs = waiting_needs(&st, 100 + WAIT_NEED);
    assert_eq!(needs.len(), 1, "{needs:?}");
    assert_eq!(needs[0].pr, Some(1));
    assert!(needs[0].what.contains("#1 is a draft") && needs[0].what.contains("#2, #3") && needs[0].fix.contains("mark #1 ready for review"), "{:?}", needs[0]);
    step(&mut st, &mut hub, &LIM, 100 + WAIT_OUT - 1).unwrap();
    assert!(hub.ejected.is_empty());
    step(&mut st, &mut hub, &LIM, 100 + WAIT_OUT).unwrap();
    step(&mut st, &mut hub, &LIM, 100 + WAIT_OUT + 1).unwrap();
    assert_eq!(hub.ejected.iter().map(|e| e.0).collect::<Vec<_>>(), vec![2, 3]);
    let why = &hub.ejected[0].1;
    assert!(why.contains("waited more than 24 hours") && why.contains("#1 is a draft") && why.contains("mark #1 ready for review"), "{why}");
    assert!(hub.ejected[1].1.starts_with("stack-predecessor-dequeued: #2 below it in its stack left the queue"), "{:?}", hub.ejected[1]);
}
