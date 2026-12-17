//! What someone else did to the queue's own branches while a batch was under test.
use super::*;

/// Asked of a green batch before it lands. Someone else pushed to the test branch the batch was tested
/// on (each batch under test has one: `Build::slot`): what runs there is no longer only the batch, so the
/// batch has failed. Its runs are stopped and every member is taken out, with the reason; a person puts the
/// label back once they know what happened. What was tested on top of it (a batch of the same chain) is
/// called off with it, its members go back to the queue. What lands is never that push: the landing moves
/// the base to the tip kept in the state.
pub(super) fn test_branch(state: &mut State, hub: &mut dyn Hub, b: &Build) -> Result<Option<Did>, String> {
    let Some(at) = hub.test_tip(b.slot)? else { return Ok(None) };
    if at == b.tip {
        return Ok(None);
    }
    let why = format!("someone else pushed {} to the merge queue's test branch while the batch was tested", &at[..at.len().min(8)]);
    let above = state.above(&b.tip);
    hub.call_off(&b.tip)?;
    for a in &above {
        hub.call_off(&a.tip)?;
    }
    let mut dropped = Vec::new();
    for p in members_of(b) {
        if eject(state, hub, &p, &why)? {
            dropped.push(p.number);
        }
    }
    for a in &above {
        state.take(&a.tip);
    }
    state.take(&b.tip);
    // A refusal was about a batch that is gone: the one built next asks GitHub at once (a landing by merge
    // that waits keeps its own).
    if state.prepared.is_none() {
        state.refusal = None;
    }
    // A member of a part left: the split no longer tests what it was cut from.
    let _ = state.again(b);
    Ok(Some(Did::Dropped(dropped, why)))
}

/// Take a pull request out of the queue (and what stands on it, `stack::eject`) when the step's budget of writes has
/// room for it; otherwise it is kept in `State::expulsions` and taken out by `finish` before anything is built again.
pub(super) fn eject(state: &mut State, hub: &mut dyn Hub, p: &Pr, why: &str) -> Result<bool, String> {
    if !state.telling.charge(p.number) {
        state.expulsions.insert(p.number, (p.head_sha.clone(), why.to_string()));
        return Ok(false);
    }
    stack::eject(state, hub, p.number, why)?;
    Ok(true)
}

/// Never remove a label for a failure at a different head. Finish before building again.
pub(super) fn finish(state: &mut State, hub: &mut dyn Hub, queued: &[Pr]) -> Result<Option<Did>, String> {
    state.expulsions.retain(|n, (head, _)| queued.iter().any(|p| p.number == *n && (head.is_empty() || p.head_sha == *head)));
    let Some((&n, (_, why))) = state.expulsions.first_key_value() else { return Ok(None) };
    let why = why.clone();
    let mut dropped = Vec::new();
    while let Some((&pr, (_, reason))) = state.expulsions.first_key_value() {
        if reason != &why || !state.telling.charge(pr) {
            break;
        }
        stack::eject(state, hub, pr, &why)?;
        state.expulsions.pop_first();
        dropped.push(pr);
    }
    Ok(Some(if dropped.len() == 1 { Did::Ejected(n, why) } else { Did::Dropped(dropped, why) }))
}
