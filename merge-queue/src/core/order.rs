//! The order pull requests are taken in, and who may stop a test that is under way. What a
//! priority is and how rules give it lives in `crate::priority`; this file asks the hub for what
//! the rules look at and applies the answer to the queue.
use super::*;
use crate::priority::{Entry, Rank};
use crate::stacks;

/// A pull request that has been missing from the queue for this many steps in a row, and for at least
/// `ABSENT_FOR` seconds, is forgotten: it left. One that is missing from a listing keeps the time it
/// entered (its place in the line), and the count of times its test was stopped.
pub const ABSENT: u32 = 3;
pub const ABSENT_FOR: u64 = 600;

/// When each queued pull request first entered, with the steps each one that is not queued has been
/// away. Pull requests are noted on every step, whether or not a batch is under test, so those that
/// arrive during a long test enter at different times.
pub(super) fn enter(entered: &BTreeMap<u64, u64>, missed: &BTreeMap<u64, u32>, away: &BTreeMap<u64, u64>, queued: &[Pr], now: u64) -> (BTreeMap<u64, u64>, BTreeMap<u64, u32>, BTreeMap<u64, u64>) {
    let (mut entered, mut missed, mut away) = (entered.clone(), missed.clone(), away.clone());
    for p in queued {
        entered.entry(p.number).or_insert(now);
        missed.remove(&p.number);
        away.remove(&p.number);
    }
    for n in entered.keys().copied().collect::<Vec<_>>() {
        if queued.iter().any(|p| p.number == n) {
            continue;
        }
        let steps = missed.entry(n).or_insert(0);
        *steps += 1;
        let since = *away.entry(n).or_insert(now);
        if *steps >= ABSENT && now.saturating_sub(since) >= ABSENT_FOR {
            entered.remove(&n);
            missed.remove(&n);
            away.remove(&n);
        }
    }
    (entered, missed, away)
}

/// The rank of each of these pull requests. A member of a stack has the highest of its own rank
/// and the ranks of the members above it: it cannot land after them, so it is not put behind
/// what they outrank.
pub fn ranks(lim: &Limits, layout: &Layout, prs: &[Pr]) -> BTreeMap<u64, Rank> {
    let mut own: BTreeMap<u64, Rank> = prs.iter().map(|p| (p.number, priority::rank(&lim.rules, &layout.attrs.get(&p.number).cloned().unwrap_or_default()))).collect();
    let above = own.clone();
    for (n, r) in &above {
        for k in layout.stacks.below(*n) {
            if let Some(low) = own.get_mut(&k) {
                low.value = low.value.max(r.value);
            }
        }
    }
    own
}

/// Keep who opened each queued pull request and its priority, for the waiting list; one that left the queue is forgotten.
pub fn note_who(state: &mut State, lim: &Limits, layout: &Layout, queued: &[Pr]) {
    let rank = ranks(lim, layout, queued);
    state.who = queued.iter().map(|p| (p.number, (layout.attrs.get(&p.number).map(|a| a.author.clone()).unwrap_or_default(), rank[&p.number].value))).collect();
}

/// The ready pull requests among `labelled`: those on `base` that are not drafts, in the order they
/// got the queue's `label` (the number breaking ties), so the one labelled first is tested first
/// whatever its number. One whose time is not known goes after the others. GitHub writes every
/// time in one form (`2026-12-14T08:00:00Z`), so their text sorts as the times do.
pub fn ready_on(labelled: &[Labelled], base: &str, label: &str) -> Vec<Pr> {
    let mut on: Vec<&Labelled> = labelled.iter().filter(|p| p.base == base && !p.draft).collect();
    on.sort_by_key(|p| (p.label_time(label).is_none(), p.label_time(label).unwrap_or(""), p.number));
    on.into_iter().map(Labelled::pr).collect()
}

/// These pull requests in the order they are taken: highest priority first, then the one that
/// entered the queue earlier, then the one whose label was put on first (when GitHub's label events
/// say: `Layout::labelled`; one whose time is not known after those whose time is), then the lower
/// number. One the queue has not seen yet is last.
pub fn sorted(entered: &BTreeMap<u64, u64>, lim: &Limits, layout: &Layout, ready: Vec<Pr>) -> Vec<Pr> {
    let rank = ranks(lim, layout, &ready);
    let mut entries: Vec<Entry> = ready.iter().map(|p| Entry { number: p.number, value: rank[&p.number].value, entered: entered.get(&p.number).copied().unwrap_or(u64::MAX) }).collect();
    priority::order(&mut entries);
    // Stable: what `priority::order` put in number order stays so where no label time tells them apart.
    let time = |n: u64| layout.labelled.get(&n).map(String::as_str);
    entries.sort_by_key(|e| (std::cmp::Reverse(e.value), e.entered, time(e.number).is_none(), time(e.number).unwrap_or("")));
    entries.iter().filter_map(|e| ready.iter().find(|p| p.number == e.number).cloned()).collect()
}

/// The order the queue takes `ready` in (`sorted`), with one that could not be rebased
/// (`State::unrebased`, see `gate::admit`) after the others: what a batch is picked from, and what
/// the positions the surface shows count by.
pub fn taken(state: &State, entered: &BTreeMap<u64, u64>, lim: &Limits, layout: &Layout, ready: Vec<Pr>) -> Vec<Pr> {
    let (later, first): (Vec<Pr>, Vec<Pr>) = sorted(entered, lim, layout, ready).into_iter().partition(|p| state.unrebased.contains_key(&p.number));
    first.into_iter().chain(later).collect()
}

/// Only a rule whose result depends on the missing files warrants a warning.
pub(super) fn unread<'a>(state: &mut State, lim: &Limits, layout: &'a Layout) -> HashMap<u64, &'a str> {
    let empty = Attrs::default();
    let affected: HashMap<_, _> = layout.unread.iter()
        .filter(|(n, _)| priority::rank(&lim.rules, layout.attrs.get(n).unwrap_or(&empty)).unread)
        .map(|(n, why)| (*n, why.as_str())).collect();
    state.unread.retain(|n, _| affected.contains_key(n));
    affected
}

/// The status shared with the gate must also explain what the unread file list changes.
fn tell_unread(reason: &str, hold: Option<&str>) -> String {
    let warning = format!("{reason}: a rule on the changed files cannot be told to apply to it, so it takes the lowest priority any rule gives and does not stop a test");
    match hold {
        Some(h) => format!("{h}. {warning}"),
        None => warning,
    }
}

/// A file-list warning changes priority, never eligibility. Keep its receipt separate from a
/// hold, but send both in one status when they concern the same pull request.
pub(super) fn announce(state: &mut State, hub: &mut dyn Hub, ready: &[Pr], held: &[(u64, String)], unread: &HashMap<u64, &str>) {
    use std::borrow::Cow;
    let holds: HashMap<_, _> = held.iter().map(|(n, why)| (*n, why.as_str())).collect();
    let mut due = Vec::new();
    for p in ready {
        let hold = holds.get(&p.number).copied();
        let why = match (hold, unread.get(&p.number)) {
            (None, None) => continue,
            (Some(why), None) => Cow::Borrowed(why),
            (_, Some(reason)) => {
                if let Some((head, old)) = state.unread.get(&p.number) {
                    if *head != p.head_sha || old != reason {
                        state.first_wanted.remove(&p.number);
                    } else if hold.is_none() && !state.shown.contains_key(&p.number) {
                        continue;
                    }
                }
                Cow::Owned(tell_unread(reason, hold))
            }
        };
        if !state.shown.get(&p.number).is_some_and(|(head, text)| *head == p.head_sha && text == why.as_ref()) {
            due.push((p, why));
        }
    }
    for (p, why) in in_turn(state, due, |(p, why)| (*p, why.as_ref())) {
        let held = holds.contains_key(&p.number);
        if held {
            telling::want(state, p, &why);
        } else {
            state.first_wanted.entry(p.number).or_insert(state.at.0);
        }
        if telling::send(state, hub, p, &why, true) {
            if held {
                state.shown.insert(p.number, (p.head_sha.clone(), why.into_owned()));
            } else {
                state.shown.remove(&p.number);
            }
            if let Some(reason) = unread.get(&p.number) {
                state.unread.insert(p.number, (p.head_sha.clone(), reason.to_string()));
            }
        }
    }
}

/// How long a pull request whose checks have not finished, or that something keeps out, is left alone
/// before it is asked about again (a floor: asking every pass costs requests, and waiting a little for
/// an optional interruption costs nothing).
pub const PROBE_AGAIN: u64 = 120;
/// How long what keeps a pull request out is believed when nothing known has changed: a rule or a
/// dependency of another repository may clear without the pull request or the queue seeing it.
pub const PROBE_CEILING: u64 = 900;

/// How many candidates one step may ask GitHub about (what keeps each out, its own checks): the answers
/// that still stand cost nothing, and what is left over is asked by the next steps, so a thousand held
/// pull requests are not a thousand requests in a row.
pub const PROBE_BUDGET: usize = 30;

/// Whether the last answer for a pull request still stands at `now`. Red checks stand for the head commit
/// they failed on, whatever else changes. Anything else (something keeps it out, or its checks have not
/// finished) is asked again after `PROBE_AGAIN`: when the pull request itself changed (a review, an
/// approval, a label, a push), or something landed (a dependency of it may have been one); a pending
/// one whatever happened; a held one in any case after `PROBE_CEILING`.
fn answer_stands(k: &Probed, p: &Pr, updated: &str, landings: u64, now: u64) -> bool {
    if k.sha != p.head_sha {
        return false;
    }
    if k.settled {
        return true;
    }
    let age = now.saturating_sub(k.at);
    if age < PROBE_AGAIN {
        return true;
    }
    k.held && k.updated == updated && k.landings == landings && age < PROBE_CEILING
}

/// Whether this pull request could go in at once ahead of the batch under test: nothing keeps it
/// out (GitHub's rules, a dependency, another member of its stack) and its own checks are green.
/// See `answer_stands` for when a "no" is believed again.
#[allow(clippy::too_many_arguments)]
fn probe(state: &mut State, hub: &mut dyn Hub, layout: &Layout, stops: &Stops, queued: &[Pr], p: &Pr, now: u64, budget: &mut usize) -> Result<bool, String> {
    if layout.stacks.below(p.number).iter().any(|k| stops.contains_key(k)) {
        return Ok(false);
    }
    let updated = layout.attrs.get(&p.number).map(|a| a.updated.clone()).unwrap_or_default();
    if state.probed.get(&p.number).is_some_and(|k| answer_stands(k, p, &updated, state.landings, now)) {
        return Ok(false);
    }
    // Over what this step may ask: not asked, and nothing is remembered, so a later step asks.
    if *budget == 0 {
        return Ok(false);
    }
    *budget -= 1;
    let mut needs: Vec<Pr> = queued.iter().filter(|q| layout.stacks.below(p.number).contains(&q.number)).cloned().collect();
    needs.push(p.clone());
    let open = gate::open_ones(hub, &needs, layout)?.iter().any(|q| q.number == p.number);
    let verdict = if open { hub.checks(&p.head_sha)? } else { Verdict::Nothing };
    if open && verdict == Verdict::Green {
        state.probed.remove(&p.number);
        return Ok(true);
    }
    state.probed.insert(p.number, Probed { sha: p.head_sha.clone(), at: now, settled: open && verdict == Verdict::Red, held: !open, updated, landings: state.landings });
    Ok(false)
}

/// A batch is under test and its CI has not finished. A waiting pull request whose rule allows
/// it and whose priority is higher than every member's stops that test and is tested first, but only
/// when the next step could start its batch (nothing frozen or paused, no refusal to wait out): the
/// CI time the batch had used is lost, and the batch is tested again after it. Without such a
/// rule, a pull request of a higher priority waits behind the batch and goes first after it.
#[allow(clippy::too_many_arguments)]
pub(super) fn interrupt(state: &mut State, hub: &mut dyn Hub, lim: &Limits, rules: &Rules, b: &Build, now: u64, entered: &BTreeMap<u64, u64>, queued: &[Pr]) -> Result<Option<Did>, String> {
    if !priority::may_interrupt(&lim.rules) {
        return Ok(None);
    }
    // A test that has been stopped as often as it may be runs to its verdict: those that outrank it go next.
    if b.prs.iter().any(|n| state.interrupted.get(n).copied().unwrap_or(0) >= lim.max_interruptions) {
        return Ok(None);
    }
    let layout = hub.layout(queued)?;
    let rank = ranks(lim, &layout, queued);
    let members: Vec<u32> = b.prs.iter().filter_map(|n| rank.get(n).map(|r| r.value)).collect();
    let outranking: Vec<Pr> = queued.iter().filter(|p| !b.prs.contains(&p.number) && priority::outranks(&members, &rank[&p.number])).cloned().collect();
    state.probed.retain(|n, _| queued.iter().any(|p| p.number == *n));
    if outranking.is_empty() || !matches!(hub.runs(&b.tip)?, Verdict::Pending | Verdict::Nothing) {
        return Ok(None);
    }
    if gate::may_start(state, now).is_some() {
        return Ok(None);
    }
    // A pull request that a freeze or a closed merge window holds back cannot go first, nor can one
    // that stands on a member held back: stopping a test for it would lose the CI time and land nothing
    // sooner.
    let stops = freeze::stops_for(hub, rules, queued, now)?;
    let outranking: Vec<Pr> = outranking.into_iter().filter(|p| !stops.contains_key(&p.number)).collect();
    if outranking.is_empty() {
        return Ok(None);
    }
    let first: Vec<u64> = sorted(entered, lim, &layout, outranking).iter().map(|p| p.number).collect();
    let mut asked: BTreeMap<u64, bool> = BTreeMap::new();
    let mut budget = PROBE_BUDGET;
    let group = stacks::choose::<String>(&first, &layout.stacks, lim.batch_max, &mut |n| {
        if let Some(v) = asked.get(&n) {
            return Ok(*v);
        }
        let v = match queued.iter().find(|p| p.number == n) {
            Some(p) => probe(state, hub, &layout, &stops, queued, p, now, &mut budget)?,
            None => false,
        };
        asked.insert(n, v);
        Ok(v)
    })?;
    let Some(by) = group.iter().max_by_key(|n| rank.get(n).map_or(0, |r| r.value)).copied() else { return Ok(None) };
    let above = state.above(&b.tip);
    hub.call_off(&b.tip)?;
    for a in &above {
        let _ = hub.call_off(&a.tip);
    }
    for a in &above {
        state.take(&a.tip);
    }
    state.take(&b.tip);
    // The one that outranks goes first, then what was stopped for it, then what was built on that.
    let mut parts: Vec<Part> = vec![Part::of(group.clone()), Part { prs: b.prs.clone(), ..state.again(b) }];
    for a in &above {
        parts.push(Part { prs: a.prs.clone(), ..state.again(a) });
    }
    for part in parts.into_iter().rev() {
        state.pending.push_front(part);
    }
    let spent = now.saturating_sub(b.started);
    for n in &b.prs {
        *state.interrupted.entry(*n).or_default() += 1;
        state.telling.pending(hub, *n, &format!("its test was stopped after {spent}s of CI for #{by} ({}), and runs again after it", priority::why(&rank[&by])));
    }
    Ok(Some(Did::Preempted(b.prs.clone(), group, spent)))
}

/// Every place is taken: a batch held back by a freeze or a closed window gives way to a pull request that
/// could land (`freeze::give_way`), and a higher priority may stop a test for its own (`interrupt`). Only a batch
/// with nothing built on it is stopped: what stands on another is tested as part of it. Where a place is free,
/// a new batch starts in it and nothing is stopped, except that in a queue where a new batch stands on the one before
/// it (not the modes where batches do not wait for each other) a batch held back gives way too: what started on it
/// could not land before it.
#[allow(clippy::too_many_arguments)]
pub(super) fn make_room(state: &mut State, hub: &mut dyn Hub, lim: &Limits, rules: &Rules, stops: &Stops, queued: &[Pr], entered: &BTreeMap<u64, u64>, now: u64) -> Result<Option<Did>, String> {
    let running = state.in_flight();
    let full = running >= speculate::checks(&lim.plan, running);
    if !full && lim.plan.independent() {
        return Ok(None);
    }
    let leaves: Vec<Build> = state.builds().filter(|b| state.is_root(b) && state.above(&b.tip).is_empty()).cloned().collect();
    for b in &leaves {
        if let Some(d) = freeze::give_way(state, hub, stops, b, queued, now)? {
            return Ok(Some(d));
        }
        if !full {
            continue;
        }
        if let Some(d) = interrupt(state, hub, lim, rules, b, now, entered, queued)? {
            return Ok(Some(d));
        }
    }
    Ok(None)
}
