//! Stacked pull requests in the queue's steps: who waits for the rest of a stack, which members a
//! batch may hold, what leaves with a member that is taken out, where the next member is pointed
//! once one landed. What a stack is lives in `crate::stacks`; the hub says which there are
//! (`Hub::layout`), and says none when stacks are off.
use super::*;
use crate::stacks::{self, Stacks};

/// The reasons these pull requests have to wait for another member of their stack. `held` is
/// what GitHub's rules and the descriptions already keep out.
pub(super) fn waits(layout: &Layout, queued: &[Pr], held: &[(u64, String)]) -> Vec<(u64, String)> {
    let set: BTreeSet<u64> = queued.iter().map(|p| p.number).collect();
    let why: BTreeMap<u64, String> = held.iter().cloned().collect();
    queued.iter().filter_map(|p| layout.stacks.waiting(p.number, &set, &why).map(|w| (p.number, w))).collect()
}

/// `held` with the waits added: a pull request kept out for both says both.
pub(super) fn add_waits(held: Vec<(u64, String)>, waits: Vec<(u64, String)>) -> Vec<(u64, String)> {
    let mut out = held;
    for (n, w) in waits {
        match out.iter_mut().find(|(m, _)| *m == n) {
            Some((_, why)) => *why = format!("{why}; {w}"),
            None => out.push((n, w)),
        }
    }
    out.sort();
    out
}

/// The members of a batch that may go in as they are: one whose stack has a member below it that
/// has not landed and is not ahead of it in this batch would carry that member's changes in
/// with its own, so it is left out (it stays queued and is taken with what it needs).
pub(super) fn complete(batch: Vec<Pr>, layout: &Layout) -> Vec<Pr> {
    let mut out: Vec<Pr> = Vec::new();
    for p in batch {
        if layout.stacks.below(p.number).iter().all(|k| out.iter().any(|q| q.number == *k)) {
            out.push(p);
        }
    }
    out
}

/// How long a cascade that could not be paid waits before it is tried again, by the number of
/// failures in a row: a minute, doubling, at most half an hour. It is never given up.
pub const BACKOFF_FIRST: u64 = 60;
pub const BACKOFF_MAX: u64 = 1800;

pub(super) fn backoff(tries: u32) -> u64 {
    BACKOFF_FIRST.saturating_mul(1u64 << tries.saturating_sub(1).min(8)).min(BACKOFF_MAX)
}

/// What `finish` did, and what the rest of the step has to leave alone.
#[derive(Default)]
pub(super) struct Paid {
    /// What was taken out in this step: no longer queued, though the list the step was handed has it.
    pub taken: Vec<u64>,
    /// Pull requests that stand on one that left and could not be taken out yet: they are not built
    /// into anything (they cannot land without it), and the rest of the queue goes on.
    pub blocked: BTreeSet<u64>,
    /// What the step keeps in the state when it went through: the queued pull requests that carry the label
    /// themselves, and who waits for the rest of their stack.
    pub own: BTreeSet<u64>,
    /// The label `own` is recorded under, and the members whose label was not there at this read (see `State::doubt`).
    pub own_label: String,
    pub doubt: BTreeSet<u64>,
    pub waiting: BTreeMap<u64, Waiting>,
}

/// Take a pull request out of the queue, and what stands on it with it. The debt for the stack above
/// is written into the state and kept by the hub (`Hub::checkpoint`) before the pull request is taken
/// out, so a call that fails, or a stop, between the two leaves a debt `finish` pays and not a stack
/// nobody takes out. Nothing is taken out when the debt could not be kept; when taking the pull
/// request out fails, the debt is withdrawn again (and one that stays on disk anyway is void, see
/// `finish`: the pull request is still queued).
pub(super) fn eject(state: &mut State, hub: &mut dyn Hub, gone: u64, why: &str) -> Result<(), String> {
    let had = state.cascade.iter().any(|o| o.gone == gone);
    if !had {
        state.cascade.push(Owed { gone, why: why.to_string(), tries: 0, last: String::new(), until: 0 });
    }
    let withdraw = |state: &mut State| {
        if !had {
            state.cascade.retain(|o| o.gone != gone);
        }
    };
    if let Err(e) = hub.checkpoint(state) {
        withdraw(state);
        return Err(format!("the state could not be kept before taking #{gone} out, so nothing was changed: {e}"));
    }
    if let Err(e) = hub.eject(gone, why) {
        // Taking out is a label removed and then a comment: a call that failed after the first did half
        // of it, and the stack above still stands on a pull request that is gone. Only a label that is
        // still there, or a read that says nothing, lets the debt be withdrawn; a debt kept for one that is
        // still queued is void anyway (see `finish`).
        if !matches!(hub.carries_label(gone), Ok(false)) {
            withdraw(state);
            let _ = hub.checkpoint(state);
        }
        return Err(e);
    }
    Ok(())
}

/// Drop the debts for pull requests that were not taken out after all. A pull request that is in the
/// queue only because one above it is queued has no label of its own to lose: that it is listed
/// does not make its debt void. A read that fails keeps the debt and pays it after a back-off.
fn void_debts(state: &mut State, hub: &mut dyn Hub, queued: &[Pr], now: u64) {
    let mut kept = Vec::new();
    for mut o in std::mem::take(&mut state.cascade) {
        if queued.iter().any(|p| p.number == o.gone) {
            match hub.carries_label(o.gone) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    o.tries += 1;
                    o.until = now + backoff(o.tries);
                    o.last = format!("whether #{} is still queued could not be read: {e}", o.gone);
                }
            }
        }
        kept.push(o);
    }
    state.cascade = kept;
}

/// A pull request that carried the label itself at the last step and does not now, is open and has members
/// of its stack queued above it was taken out by a person: it leaves, and what stands on it leaves with it, told
/// why and how to come back. This is not a record kept for it: it is what the label says, asked of GitHub
/// before anyone is taken out, and asked twice, at two steps in a row (a listing that lacks a pull request for a
/// moment, or a short lag on GitHub's side, takes nobody out). A parent that never carried the label itself (it is
/// queued for the ones above it) is not one. Gives the members whose first read said they do not carry it.
fn lost_label(state: &mut State, hub: &mut dyn Hub, queued: &[Pr], layout: &Layout) -> Result<BTreeSet<u64>, String> {
    let lost: Vec<u64> = state.own.iter().copied().filter(|k| !layout.own.contains(k) && !state.cascade.iter().any(|o| o.gone == *k)).collect();
    let (mut owed, mut doubt) = (false, BTreeSet::new());
    for k in lost {
        let stands = layout.stacks.above(k).iter().any(|n| queued.iter().any(|p| p.number == *n));
        if !stands || layout.stacks.members.get(&k).is_none_or(|m| m.standing != stacks::Standing::Open) || hub.carries_label(k)? {
            continue;
        }
        if !state.stack_doubt.contains(&k) {
            doubt.insert(k);
            continue;
        }
        let why = format!("its queue label was removed, so it left the queue; label #{k} again to queue the stack again, or point this pull request at {} and label it", layout.stacks.root);
        state.cascade.push(Owed { gone: k, why, tries: 0, last: String::new(), until: 0 });
        owed = true;
    }
    if owed {
        hub.checkpoint(state).map_err(|e| format!("the state could not be kept before taking out what stands on a pull request whose label was removed, so nothing was changed: {e}"))?;
    }
    Ok(doubt)
}

/// How long a pull request may wait for one below it in its stack that is not queued (or was closed) before a
/// person is told, and before it is taken out with the reason: nothing waits for ever.
pub const WAIT_NEED: u64 = 3600;
pub const WAIT_OUT: u64 = 24 * 3600;

/// Who waits for a member below that is not queued or was closed, and since when (the answer is kept by the
/// step); the ones that have waited `WAIT_OUT` are taken out, with the reason (says which were). A failed
/// call is tried again by the next step.
fn waited_long(state: &mut State, hub: &mut dyn Hub, queued: &[Pr], layout: &Layout, now: u64) -> (BTreeMap<u64, Waiting>, Vec<u64>) {
    let set: BTreeSet<u64> = queued.iter().map(|p| p.number).collect();
    let mut waiting = BTreeMap::new();
    for p in queued {
        if let Some((on, why, draft)) = layout.stacks.missing(p.number, &set) {
            let since = state.waiting.get(&p.number).filter(|w| w.on == on).map_or(now, |w| w.since);
            waiting.insert(p.number, Waiting { since, on, why, draft });
        }
    }
    let due: Vec<(u64, Waiting)> = waiting.iter().filter(|(_, w)| now.saturating_sub(w.since) >= WAIT_OUT).map(|(n, w)| (*n, w.clone())).collect();
    let mut out = Vec::new();
    for (n, w) in &due {
        let (n, w) = (*n, w.clone());
        // The lowest of the pull requests that waited out goes; what stands on it goes with it, with its own debt.
        if state.cascade.iter().any(|o| o.gone == n) || layout.stacks.below(n).iter().any(|k| due.iter().any(|(d, _)| d == k)) {
            continue;
        }
        let again = if w.draft { format!("mark #{} ready for review", w.on) } else { format!("label #{}", w.on) };
        let why = format!("it has waited more than {} hours for the rest of its stack ({}); {again} to queue the stack again, or point this pull request at {} and label it", WAIT_OUT / 3600, w.why, layout.stacks.root);
        if state.telling.charge(n) && eject(state, hub, n, &why).is_ok() {
            out.push(n);
        }
    }
    (waiting, out)
}

/// What a person has to look at for the pull requests that wait for the rest of their stack.
pub fn waiting_needs(state: &State, now: u64) -> Vec<Need> {
    let mut by: BTreeMap<u64, Vec<(u64, &Waiting)>> = BTreeMap::new();
    for (n, w) in state.waiting.iter().filter(|(_, w)| now.saturating_sub(w.since) >= WAIT_NEED) {
        by.entry(w.on).or_default().push((*n, w));
    }
    by.into_iter()
        .map(|(on, waits)| {
            let list = waits.iter().map(|(n, _)| format!("#{n}")).collect::<Vec<_>>().join(", ");
            let since = waits.iter().map(|(_, w)| w.since).min().unwrap_or(now);
            Need {
                pr: Some(on),
                what: format!("{list} {} waited {} minutes for the rest of the stack: {}", if waits.len() == 1 { "has" } else { "have" }, now.saturating_sub(since) / 60, waits[0].1.why),
                fix: format!("{} (or point {list} at the base branch); the queue takes {list} out, and says why, after {} hours", if waits[0].1.draft { format!("mark #{on} ready for review") } else { format!("label #{on}") }, WAIT_OUT / 3600),
            }
        })
        .collect()
}

/// What a person has to look at for one queue: what its state keeps failing at, what waits too long for the
/// rest of its stack, and what its hub keeps failing to read (a chain it cannot follow). A dry run keeps no
/// state of its own and says nothing.
pub fn queue_needs(hub: &dyn Hub, state: &State, now: u64) -> Vec<Need> {
    if !hub.writes() {
        return Vec::new();
    }
    let mut v = needs(state);
    v.extend(waiting_needs(state, now));
    v.extend(hub.needs());
    v
}

/// What a queue has in a batch under test or waiting: told to the shared reader (`Hub::in_flight`) at the end of
/// each pass and when the queue opens, so that a read that lacks one of them is held. Only what carries the label
/// itself is told: a member of a stack that is queued for the pull requests above it has none, is never in the
/// listing, and would make the first read after a restart look like a drop.
pub fn in_flight(state: &State, label: &str) -> Vec<u64> {
    let mut v: Vec<u64> = state.in_hand();
    if state.own_label == label && !state.own.is_empty() {
        v.retain(|n| state.own.contains(n));
    }
    v.sort_unstable();
    v.dedup();
    v
}

/// Who the next step reads fresh before anything else: the batch under test, the next batches and the line's
/// first pull requests, those of them that are members of a stack, with every member below them. Nothing
/// at all without a stack.
pub(super) fn front(state: &State, hub: &mut dyn Hub, lim: &Limits, entered: &BTreeMap<u64, u64>, queued: &[u64]) -> Vec<u64> {
    let Ok(layout) = hub.layout(&[]) else { return Vec::new() };
    let mut first: Vec<u64> = state.flight_prs().into_iter().collect();
    first.extend(state.pending.iter().take(2).flat_map(|g| g.prs.iter()).copied());
    let mut line: Vec<u64> = queued.to_vec();
    line.sort_by_key(|n| (entered.get(n).copied().unwrap_or(u64::MAX), *n));
    first.extend(line.into_iter().take(lim.batch_max * 2));
    let mut out = BTreeSet::new();
    for n in first.into_iter().filter(|n| layout.stacks.is_member(*n)) {
        out.insert(n);
        out.extend(layout.stacks.below(n));
    }
    out.into_iter().take(FRONT_MAX).collect()
}
const FRONT_MAX: usize = 100;

/// What a pull request was when the queue read it: where it stands, the commit it is at, and the label it
/// has to carry (None: it is queued for the pull requests above it and has none).
pub struct Expect<'a> {
    pub base: &'a str,
    /// Empty: not compared (a state written before heads were kept).
    pub head: &'a str,
    pub label: Option<&'a str>,
}

/// What GitHub's answer for a pull request says differs from what was read, in words that follow its number
/// (`#7 was closed`); None when nothing does: it is open, not a draft, on the branch it stood on, at the
/// commit it was at, and carries its label.
pub fn differs(f: &Labelled, e: &Expect) -> Option<String> {
    if f.state == PrState::Merged {
        Some("was merged".into())
    } else if f.state != PrState::Open {
        Some("was closed".into())
    } else if f.base != e.base {
        Some(format!("now stands on {}, it stood on {}", f.base, e.base))
    } else if f.draft {
        Some("was made a draft".into())
    } else if !e.head.is_empty() && f.head != e.head {
        Some("has a new commit".into())
    } else if e.label.is_some_and(|l| !l.is_empty() && !f.labels.iter().any(|x| same_label(x, l))) {
        Some("lost the queue label".into())
    } else {
        None
    }
}

/// The queued pull requests that carry the label themselves: the ones the last read says, and the ones
/// the last step recorded (a label taken off since is a change to be seen, `lost_label`). What was recorded
/// under another label (a reload) says nothing about this one until it is built again.
pub fn own_of(state: &State, label: &str, layout: &Layout) -> BTreeSet<u64> {
    let mut own = layout.own.clone();
    if state.own_label == label {
        own.extend(state.own.iter().copied());
    }
    own
}

/// Whether what a person changed on a pull request of a stack since the queue read it makes it, or
/// anything below it, something other than what was read (`differs`, against what `stacks` holds of each).
/// `fresh` is what GitHub says now (`Hub::fresh`); a pull request it says nothing about is not judged. One
/// reason for each member of `prs` that differs, naming the member it is about.
pub fn judge(stacks: &Stacks, own: &BTreeSet<u64>, label: &str, prs: &[u64], fresh: &BTreeMap<u64, Labelled>) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    for n in prs {
        let mut chain = stacks.below(*n);
        chain.push(*n);
        for k in chain {
            let (Some(f), Some(m)) = (fresh.get(&k), stacks.members.get(&k)) else { continue };
            if let Some(w) = differs(f, &Expect { base: &m.base_ref, head: &m.head_sha, label: own.contains(&k).then_some(label) }) {
                out.push((*n, format!("its stack changed since the queue read it: #{k} {w}")));
                break;
            }
        }
    }
    out
}

/// `judge` for these pull requests, asked of GitHub now: one `Hub::fresh` for them and every member below
/// them. Nothing is asked when none of them is in a stack.
pub(super) fn changed(state: &State, hub: &mut dyn Hub, prs: &[Pr]) -> Result<Vec<(u64, String)>, String> {
    let layout = hub.layout(&[])?;
    let label = hub.queue_label();
    let nums: Vec<u64> = prs.iter().map(|p| p.number).collect();
    let mut ask: BTreeSet<u64> = BTreeSet::new();
    for n in nums.iter().filter(|n| layout.stacks.is_member(**n)) {
        ask.insert(*n);
        ask.extend(layout.stacks.below(*n));
    }
    if ask.is_empty() {
        return Ok(Vec::new());
    }
    let fresh: BTreeMap<u64, Labelled> = hub.fresh(&ask.into_iter().collect::<Vec<_>>())?.into_iter().map(|f| (f.number, f)).collect();
    Ok(judge(&layout.stacks, &own_of(state, &label, &layout), &label, &nums, &fresh))
}

/// Take out what stands on `o.gone`, member by member. Err: the member that could not be taken out and
/// why; the ones before it are out.
fn pay(state: &mut State, hub: &mut dyn Hub, above: &[u64], o: &Owed, paid: &mut Paid) -> Result<bool, (u64, String)> {
    for (i, n) in above.iter().enumerate() {
        if !state.telling.charge(*n) {
            paid.blocked.extend(above[i..].iter().copied());
            return Ok(false);
        }
        hub.eject(*n, &stacks::cascade_why(o.gone, &o.why)).map_err(|e| (*n, e))?;
        paid.taken.push(*n);
        state.pending.iter_mut().for_each(|half| half.prs.retain(|m| m != n));
        state.pending.retain(|half| !half.prs.is_empty());
    }
    Ok(true)
}

/// Pay what earlier steps owe: take out the stacks above pull requests that left, and point the
/// members whose parent landed at the queue's base. `queued` is the queue as the step read it (and
/// the hub's layout is of that read). A cascade that fails is tried again after a back-off that
/// grows (`backoff`), and what stands on the pull request that left is kept out of the step's
/// queue meanwhile (`Paid::blocked`): nothing is built on it, and the rest of the queue goes on. A
/// debt for a pull request that still carries the label is void: it was written before the pull request
/// was to be taken out, and that did not happen. A base that could not be changed is tried again by the
/// next step. A pull request that left the queue with others standing on it and no debt (the label was
/// removed by hand, or a debt was lost) is found by `left_behind`.
pub(super) fn finish(state: &mut State, hub: &mut dyn Hub, queued: &[Pr], now: u64) -> Result<Paid, String> {
    retarget_pending(state, hub);
    void_debts(state, hub, queued, now);
    let layout = hub.layout(&[])?;
    // A queue label that is not the one `own` was recorded under (a reload): `own` is built again from the listing.
    let label = hub.queue_label();
    let doubt = if state.own_label == label { lost_label(state, hub, queued, &layout)? } else { BTreeSet::new() };
    let (waiting, out) = waited_long(state, hub, queued, &layout, now);
    let own = layout.own.union(&doubt).copied().collect();
    let mut paid = Paid { taken: out, own, own_label: label, doubt, waiting, ..Paid::default() };
    let mut left = Vec::new();
    for mut o in std::mem::take(&mut state.cascade) {
        let above: Vec<u64> = layout.stacks.above(o.gone).into_iter().filter(|n| queued.iter().any(|p| p.number == *n)).collect();
        if o.until > now {
            paid.blocked.extend(above);
            left.push(o);
            continue;
        }
        let (n, e) = match pay(state, hub, &above, &o, &mut paid) {
            Ok(true) => continue,
            Ok(false) => {
                left.push(o);
                continue;
            }
            Err(failure) => failure,
        };
        o.tries += 1;
        o.until = now + backoff(o.tries);
        if o.tries == 1 {
            state.telling.pending(hub, n, &format!("it stands on #{}, which left the queue ({}), and taking it out too did not go through: {e}; tried again by itself", o.gone, o.why));
        }
        o.last = e;
        let pos = above.iter().position(|m| *m == n).unwrap_or(0);
        paid.blocked.extend(above[pos..].iter().copied());
        left.push(o);
    }
    state.cascade = left;
    Ok(paid)
}

/// `finish`, in the middle of a step that has just taken a pull request out: what could not be done
/// stays owed and is done by the next step.
pub(super) fn finish_now(state: &mut State, hub: &mut dyn Hub, now: u64) {
    if let Ok(queued) = hub.ready() {
        let _ = finish(state, hub, &queued, now);
    }
}

/// Point each pull request that is owed a new base at it. GitHub's refusal is said on the pull
/// request and not asked again; a pull request that is not open or no longer stands on the branch
/// that landed needs nothing, and is not mentioned; a call that did not go through is tried again by
/// the next step, and said on the pull request the first time.
fn retarget_pending(state: &mut State, hub: &mut dyn Hub) -> Vec<(u64, Move)> {
    let mut done = Vec::new();
    for (n, mv) in state.retarget.clone() {
        match hub.retarget(n, &mv) {
            Ok(Retarget::Done) => {
                state.retarget.remove(&n);
                state.retarget_err.remove(&n);
                done.push((n, mv));
            }
            Ok(Retarget::Gone) => {
                state.retarget.remove(&n);
                state.retarget_err.remove(&n);
            }
            Ok(Retarget::Refused(why)) => {
                state.retarget.remove(&n);
                state.retarget_err.remove(&n);
                state.telling.pending(hub, n, &format!("GitHub would not point it at {} ({why}): its base branch is one that has merged, so it is not queued until its base is changed", mv.to));
                state.refused.insert(n, why);
            }
            Err(e) => {
                if state.retarget_err.insert(n, e.clone()).is_none() {
                    state.telling.pending(hub, n, &format!("its base branch is one that has merged, and pointing it at {} did not go through: {e}; tried again by itself", mv.to));
                }
            }
        }
    }
    state.retarget_err.retain(|n, _| state.retarget.contains_key(n));
    done
}

/// These pull requests landed: the members whose base branch was one of theirs are to be pointed at
/// the branch the queue lands on, so they are the bottom of what is left of their stack.
pub(super) fn landed(state: &mut State, hub: &mut dyn Hub, prs: &[u64]) {
    state.landings += prs.len() as u64;
    let Ok(layout) = hub.layout(&[]) else { return };
    for (n, mv) in layout.stacks.to_retarget(prs) {
        state.retarget.insert(n, mv);
    }
    retarget_pending(state, hub);
}

/// Pull requests that carry the label but are based on a branch that has merged (a retarget that was
/// lost, or that GitHub never did) are pointed at the queue's base, unless GitHub already refused.
pub(super) fn absorb(state: &mut State, hub: &mut dyn Hub, layout: &Layout) {
    state.refused.retain(|n, _| layout.stranded.contains_key(n));
    let mut fresh = BTreeSet::new();
    for (n, mv) in &layout.stranded {
        if !state.refused.contains_key(n) && !state.retarget.contains_key(n) {
            state.retarget.insert(*n, mv.clone());
            fresh.insert(*n);
        }
    }
    // Said only for what was done: a pull request that merged or was moved by a person in the meantime
    // is not written on.
    for (n, mv) in retarget_pending(state, hub).into_iter().filter(|(n, _)| fresh.contains(n)) {
        state.telling.pending(hub, n, &format!("its base branch was one that has merged: the queue pointed it at {}", mv.to));
    }
}

/// What a person has to look at, from the state: one entry for each thing the queue keeps failing at.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Need {
    pub pr: Option<u64>,
    pub what: String,
    pub fix: String,
}

pub fn needs(state: &State) -> Vec<Need> {
    let mut out = Vec::new();
    for (n, e) in &state.retarget_err {
        let Some(mv) = state.retarget.get(n) else { continue };
        out.push(Need {
            pr: Some(*n),
            what: format!("#{n} stands on {}, the branch of a pull request that landed, and pointing it at {} failed: {e}", mv.from, mv.to),
            fix: format!("the queue tries again every pass; if it stays, change the base branch of #{n} to {} on GitHub", mv.to),
        });
    }
    for o in state.cascade.iter().filter(|o| o.tries > 0) {
        out.push(Need {
            pr: Some(o.gone),
            what: format!("#{} left the queue ({}), and taking out what is stacked on it failed {} time(s) in a row: {}", o.gone, o.why, o.tries, o.last),
            fix: "the queue tries again with a growing wait (at most 30 minutes); what is stacked on it is kept out of every batch meanwhile; remove the queue label from those pull requests to end it".to_string(),
        });
    }
    for (n, (_, why)) in &state.unread {
        out.push(Need {
            pr: Some(*n),
            what: format!("#{n}: {why}"),
            fix: format!("it ranks lowest of all the rules and never stops a test until its changed files can be read; the queue reads them again by itself, and a pull request of more than 3000 files cannot be: give it the priority by hand (a label a rule matches on) or split it"),
        });
    }
    out
}
