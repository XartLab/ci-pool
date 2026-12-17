//! A batch that failed: a single pull request is taken out; a larger one is cut into parts, by the
//! strategy set, that are tested until the pull request that broke it is found; or, when the rounds
//! of splitting that are allowed are used up, all its pull requests leave. Also what a person
//! reads of a split: each batch's status and the split as a tree.
use super::*;
use queue_settings::Split;

/// A failed batch cut into the parts to test, in the order they are tested, and the pull
/// requests set aside.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cut {
    pub parts: Vec<Vec<u64>>,
    /// Not in any part: never tested alone, because the batch already failed with it and the last
    /// part's test is the batch without it.
    pub aside: Vec<u64>,
}

/// Cut the members of a failed batch (two or more) for a split that gets `checks` checks.
/// `bisect`: two halves, the second tested once the first has landed. `multiway`: the last pull
/// request aside, the others in equal parts, as many as there are checks (two on one), tested one
/// on top of the other at once. `one-by-one`: the last aside, every other pull request a part.
pub fn cut(strategy: Split, prs: &[u64], checks: usize) -> Cut {
    match strategy {
        Split::Bisect => {
            let (a, z) = prs.split_at(prs.len().div_ceil(2));
            Cut { parts: vec![a.to_vec(), z.to_vec()], aside: Vec::new() }
        }
        Split::Multiway | Split::OneByOne => {
            let (aside, rest) = match prs.split_last() {
                Some((last, rest)) => (vec![*last], rest),
                None => (Vec::new(), prs),
            };
            let size = match strategy {
                Split::OneByOne => 1,
                _ => rest.len().div_ceil(if checks <= 1 { 2 } else { checks }).max(1),
            };
            Cut { parts: rest.chunks(size).map(<[u64]>::to_vec).collect(), aside }
        }
    }
}

/// Words for the pull requests of a part that still fails when no round of splitting is left.
fn capped(why: &str, cap: u32) -> String {
    format!("{why}, and splitting it again would use more attempts than the {cap} allowed (batch_max_failure_resolution_attempts)")
}

/// How many checks the split of `b` gets: the free ones; fewer where a scope has fewer places than
/// that; and, where other scopes go on while it runs (parallel and isolated queues) and nothing caps
/// the rounds, its share of them by the pull requests it holds up.
fn checks_for(state: &State, hub: &mut dyn Hub, plan: &Plan, b: &Build, above: &[Build], queued: &[Pr]) -> Result<usize, String> {
    let rest: Vec<&Build> = state.builds().filter(|x| x.tip != b.tip && !above.iter().any(|a| a.tip == x.tip)).collect();
    let mut free = speculate::checks(plan, rest.len()).saturating_sub(rest.len()).max(1);
    if plan.rounds_cap.is_none() && plan.independent() && !b.scopes.iter().any(|s| s == shape::EVERYTHING) {
        let flight = state.flight_prs();
        let waiting = queued.iter().filter(|p| !flight.contains(&p.number) && !b.prs.contains(&p.number)).count();
        free = sizing::split_checks(free, b.prs.len(), waiting);
    }
    if !plan.caps.is_empty() || plan.default_cap > 0 {
        let names: BTreeSet<String> = hub.shape(&members_of(b))?.values().flat_map(Shape::names).collect();
        free = free.min(shape::free_places(plan, &names, &rest)).max(1);
    }
    Ok(free)
}

/// A batch that failed on the base is resolved: its pull requests are taken out or cut into parts,
/// and everything built on it, tested as part of it, is stopped and its members go back to the queue.
/// `red`: CI said the content is bad (not a timeout, a silence or a cancelled run). Only then may
/// the pull request a cut sets aside be named the culprit, and only if every part of the cut passes.
pub(super) fn fail(state: &mut State, hub: &mut dyn Hub, lim: &Limits, b: Build, why: &str, red: bool, queued: &[Pr], now: u64) -> Result<Did, String> {
    let plan = &lim.plan;
    let above = state.above(&b.tip);
    for a in &above {
        hub.call_off(&a.tip)?;
    }
    let cap_hit = plan.rounds_cap.filter(|c| b.prs.len() > 1 && b.round >= *c);
    // Red on a base known red says nothing of its members: nobody is named the culprit or taken out for it.
    let on_red = red && state.on_red_base(&b);
    let red = red && !on_red;
    if on_red && (b.prs.len() == 1 || cap_hit.is_some()) {
        return doubt::wait_red(state, hub, &b, &above);
    }
    if b.prs.len() == 1 || cap_hit.is_some() {
        // A test that said nothing about the content (cancelled, did not finish, no workflow ran) blames nobody.
        if !red {
            return stuck::note(state, hub, &b, &above, why, now);
        }
        let text = cap_hit.map_or_else(|| why.to_string(), |c| capped(why, c));
        // The debt for the pull requests stacked on one is kept before it is taken out; they go with it,
        // and when that fails half way, the next step finishes.
        for n in &b.prs {
            if !state.telling.charge(*n) {
                return Ok(Did::Held(vec![(*n, text.clone())]));
            }
        }
        for n in &b.prs {
            stack::eject(state, hub, *n, &text)?;
        }
        land::eject_dropped(state, hub, &b.drop_after)?;
        stopped_by(state, &b, &above);
        finish(state, &b, &above);
        stack::finish_now(state, hub, now);
        return Ok(if b.prs.len() == 1 { Did::Ejected(b.prs[0], text) } else { Did::EjectedAll(b.prs, text) });
    }
    // Once this batch and what is built on it are gone, the checks that are left are the split's.
    let free = checks_for(state, hub, plan, &b, &above, queued)?;
    let Cut { mut parts, mut aside } = cut(plan.split, &b.prs, free);
    let suspects = if plan.fail_first { failfirst::suspects(&hub.failures(&b.tip)?, &plan.fail_skip) } else { Vec::new() };
    // With one check the last round the cap allows tests the first part only; what is after it leaves untested, but only
    // for a red that is the content's: one on a base in question, or a failure that said nothing of the content, takes
    // nobody out, untested or not.
    let mut dropped = Vec::new();
    if red && plan.split != Split::Bisect && free <= 1 && plan.rounds_cap == Some(b.round + 1) && parts.len() > 1 {
        dropped = parts.drain(1..).flatten().chain(std::mem::take(&mut aside)).collect();
        for n in &dropped {
            let head = b.prs.iter().position(|m| m == n).and_then(|i| b.heads.get(i)).cloned().unwrap_or_default();
            state.dropped.insert(*n, head);
        }
    }
    let rest: Vec<u64> = b.prs.iter().copied().filter(|n| !parts[0].contains(n)).collect();
    let first = parts[0].clone();
    // What the cut may conclude about the pull request it sets aside rests on the commits the batch failed with.
    let inference = (!aside.is_empty()).then(|| {
        let (base, below) = state.footing_of(&b);
        Inference::cut(&b, &parts, &aside, red).resting_on(base, below)
    });
    state.trail.push(crate::scopes::FailedBatch { batch_pr_number: None, batch_pr_head_sha: b.tip.clone(), checked_pull_requests: b.prs.clone() });
    stopped_by(state, &b, &above);
    finish(state, &b, &above);
    if b.round > 0 && plan.split != Split::Bisect && !b.from.is_empty() {
        // The parts after the one that failed go back to the queue.
        state.pending.retain(|p| !(p.stacked && p.from == b.from));
    }
    for (i, prs) in parts.into_iter().enumerate().rev() {
        let part = Part { prs, round: b.round + 1, from: b.tip.clone(), suspects: suspects.clone(), stacked: plan.split != Split::Bisect, drop_after: if i == 0 { std::mem::take(&mut dropped) } else { Vec::new() } };
        state.pending.push_front(part);
    }
    state.splits.extend(inference);
    Ok(Did::Split(first, rest, why.to_string()))
}

/// The members of the batches built on a batch that failed are not at fault: they are tested again,
/// and say why meanwhile (`batch-ahead-failed`).
fn stopped_by(state: &mut State, b: &Build, above: &[Build]) {
    state.ahead_failed.extend(above.iter().flat_map(|a| a.prs.iter().copied()).filter(|n| !b.prs.contains(n)));
}

/// A resolved batch leaves the test, with everything built on it, and counts in the results that size the next.
pub(super) fn finish(state: &mut State, b: &Build, above: &[Build]) {
    for a in above {
        state.take(&a.tip);
    }
    state.take(&b.tip);
    if b.round == 0 {
        state.recent.note(b.prs.len(), false);
    }
}

/// The status a pull request has in a split, in the words of the batch statuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchStatus {
    /// Not in a batch.
    Queued,
    Testing,
    /// In a part of a failed batch that is under test.
    Bisecting,
    /// In a part that waits for the ones ahead of it to land.
    WaitingForPreviousBatches,
    /// Set aside, to be tested again in a new batch once the split is over.
    WaitingForRequeue,
}

impl BatchStatus {
    pub fn code(self) -> &'static str {
        match self {
            BatchStatus::Queued => "queued",
            BatchStatus::Testing => "testing",
            BatchStatus::Bisecting => "bisecting",
            BatchStatus::WaitingForPreviousBatches => "waiting_for_previous_batches",
            BatchStatus::WaitingForRequeue => "waiting_for_requeue",
        }
    }
}

pub fn status_of(state: &State, pr: u64) -> BatchStatus {
    if let Some(b) = state.builds().find(|b| b.prs.contains(&pr)) {
        return match (b.round, state.is_root(b)) {
            (0, _) => BatchStatus::Testing,
            (_, true) => BatchStatus::Bisecting,
            (_, false) => BatchStatus::WaitingForPreviousBatches,
        };
    }
    if state.pending.iter().any(|p| p.prs.contains(&pr)) {
        return BatchStatus::WaitingForPreviousBatches;
    }
    if state.is_aside(pr) {
        return BatchStatus::WaitingForRequeue;
    }
    BatchStatus::Queued
}

/// The split as lines, one level for each round: each part with its status, and how a part that
/// Fail First stopped ended; then the pull requests set aside.
pub fn tree(state: &State) -> Vec<String> {
    let mut rows: Vec<(u32, String)> = Vec::new();
    for b in state.builds().filter(|b| b.round > 0) {
        let end = if b.stopped.is_empty() { String::new() } else { format!(", stopped early: {} failed again", b.stopped.join(", ")) };
        rows.push((b.round, format!("{:?} {}{end}", b.prs, status_of(state, b.prs[0]).code())));
    }
    for p in state.pending.iter().filter(|p| p.round > 0) {
        rows.push((p.round, format!("{:?} {}", p.prs, BatchStatus::WaitingForPreviousBatches.code())));
    }
    rows.sort_by_key(|r| r.0);
    let mut out: Vec<String> = rows.into_iter().map(|(r, text)| format!("{}round {r}: {text}", "  ".repeat(r.saturating_sub(1) as usize))).collect();
    if !state.aside().is_empty() {
        out.push(format!("set aside: {:?} {}", state.aside(), BatchStatus::WaitingForRequeue.code()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bisection_cuts_in_two_halves_the_first_the_larger() {
        assert_eq!(cut(Split::Bisect, &[1, 2, 3, 4, 5], 9), Cut { parts: vec![vec![1, 2, 3], vec![4, 5]], aside: vec![] });
        assert_eq!(cut(Split::Bisect, &[1, 2], 1), Cut { parts: vec![vec![1], vec![2]], aside: vec![] });
    }

    #[test]
    fn a_multiway_split_sets_the_last_aside_and_cuts_the_rest_in_as_many_equal_parts_as_there_are_checks() {
        // The batch of six PR4 broke, with three checks: PR6 aside, parts of 2, 2 and 1.
        assert_eq!(cut(Split::Multiway, &[1, 2, 3, 4, 5, 6], 3), Cut { parts: vec![vec![1, 2], vec![3, 4], vec![5]], aside: vec![6] });
        // One check cuts in two parts; two checks in two.
        assert_eq!(cut(Split::Multiway, &[1, 2, 3, 4, 5, 6], 1).parts, vec![vec![1, 2, 3], vec![4, 5]]);
        assert_eq!(cut(Split::Multiway, &[1, 2, 3, 4, 5, 6], 2).parts, vec![vec![1, 2, 3], vec![4, 5]]);
        // More checks than pull requests: one part each, never an empty one.
        assert_eq!(cut(Split::Multiway, &[1, 2, 3], 5), Cut { parts: vec![vec![1], vec![2]], aside: vec![3] });
        assert_eq!(cut(Split::Multiway, &[1, 2], 3), Cut { parts: vec![vec![1]], aside: vec![2] });
    }

    #[test]
    fn one_by_one_makes_every_pull_request_but_the_last_a_part() {
        assert_eq!(cut(Split::OneByOne, &[1, 2, 3, 4], 3), Cut { parts: vec![vec![1], vec![2], vec![3]], aside: vec![4] });
    }

    #[test]
    fn every_cut_keeps_every_pull_request_exactly_once() {
        for s in [Split::Bisect, Split::Multiway, Split::OneByOne] {
            for n in 2..12u64 {
                for checks in 1..6 {
                    let prs: Vec<u64> = (1..=n).collect();
                    let c = cut(s, &prs, checks);
                    let mut all: Vec<u64> = c.parts.iter().flatten().chain(c.aside.iter()).copied().collect();
                    all.sort_unstable();
                    assert_eq!(all, prs, "{s:?} {n} {checks}");
                    assert!(c.parts.iter().all(|p| !p.is_empty()));
                }
            }
        }
    }

    #[test]
    fn a_pull_request_has_the_status_of_the_part_of_the_split_it_is_in() {
        let mut st = State::default();
        st.add(Build { tip: "t1".into(), base_sha: "base".into(), prs: vec![1, 2], round: 1, ..Build::default() });
        st.add(Build { tip: "t2".into(), base_sha: "t1".into(), prs: vec![3], round: 1, ..Build::default() });
        st.add(Build { tip: "f".into(), base_sha: "base".into(), prs: vec![8], ..Build::default() });
        st.pending.push_back(Part { round: 1, ..Part::of(vec![4, 5]) });
        st.splits.push(Inference::cut(&Build { tip: "t0".into(), prs: vec![4, 5, 6], ..Build::default() }, &[vec![4, 5]], &[6], true));
        let code = |n| status_of(&st, n).code();
        assert_eq!((code(1), code(2), code(3), code(4), code(6), code(7), code(8)), ("bisecting", "bisecting", "waiting_for_previous_batches", "waiting_for_previous_batches", "waiting_for_requeue", "queued", "testing"));
        st.update("t2", |b| b.stopped = vec!["test".into()]);
        assert_eq!(tree(&st), vec!["round 1: [1, 2] bisecting", "round 1: [3] waiting_for_previous_batches, stopped early: test failed again", "round 1: [4, 5] waiting_for_previous_batches", "set aside: [6] waiting_for_requeue"]);
    }
}
