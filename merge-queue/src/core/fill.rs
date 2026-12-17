//! Whether another batch may start now, and with which pull requests: room among the batches
//! already under test, what may enter, then the next batch (or the next part of a split). A freeze or a
//! closed merge window stops landing, not testing: what it holds back is tested ahead only when nothing
//! else can land (`batch::pick`).
use super::batch::{self, Picked};
use super::doubt;
use super::*;

/// What `step` does when nothing under test needs an answer.
#[allow(clippy::too_many_arguments)]
pub(super) fn next(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, queued: &[Pr], entered: &BTreeMap<u64, u64>, rules: &Rules, tell: &mut gate::Telling) -> Result<Did, String> {
    let running = state.in_flight();
    // Nothing is set aside once no part of the split waits or runs.
    if state.pending.is_empty() && !state.builds().any(|b| b.round > 0) {
        state.splits.clear();
    }
    if running > 0 && running >= speculate::checks(&lim.plan, running) {
        return Ok(Did::Waiting(state.flight_prs()));
    }
    // A pull request that owes something has landed, or may have: it is not built again. Nor is one
    // labelled again at a head that landed.
    let owned = owe::not_owed(state, queued.to_vec());
    let owned = owe::not_landed(state, hub, owned)?;
    let queued = &owned[..];
    state.release_aside(queued);
    if let Some(d) = doubt::hold_queue(state, hub, queued) {
        return Ok(d);
    }
    // A pull request that left the queue no longer waits for its turn.
    state.yielded.retain(|n| queued.iter().any(|p| p.number == *n));
    let testing = state.flight_prs();
    state.ahead_failed.retain(|n| !testing.contains(n) && queued.iter().any(|p| p.number == *n));
    let layout = hub.layout(queued)?;
    stack::absorb(state, hub, &layout);
    let (ready, held, stops) = gate::admit(state, hub, tell, rules, now, queued.to_vec(), &layout, lim)?;
    order::note_who(state, lim, &layout, queued);
    let ready = order::taken(state, entered, lim, &layout, ready);
    // What is under test is not queued again.
    let flight = state.flight_prs();
    let ready: Vec<Pr> = ready.into_iter().filter(|p| !flight.contains(&p.number)).collect();
    match batch::pick(state, hub, lim, now, &ready, &stops, &layout)? {
        Picked::Batch { prs, part, shapes } => batch::start(state, hub, lim, now, prs, part, &shapes, queued, &stops),
        Picked::Filling { have, want, left } => Ok(Did::Filling(have, want, left)),
        Picked::Nothing if running > 0 => Ok(Did::Waiting(flight)),
        Picked::Nothing if held.is_empty() => Ok(Did::Idle),
        Picked::Nothing => Ok(Did::Held(held)),
    }
}
