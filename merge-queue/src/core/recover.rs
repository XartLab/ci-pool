//! A landing a stopped queue left open, found again from GitHub alone. The merge commit a landing makes
//! carries the pull requests it merges in the last line of its message (`Queue-Members: 12 15 19`) and is kept
//! on a ref of its own until the base holds it; a queue that lost its state (`State::lost`) reads that ref
//! once. When the commit is in the base's history the landing happened, and whoever finds that out tells it
//! and counts it, once: the members are taken from the message and confirmed by GitHub, which shows them merged.
use super::*;

/// How often the ref is read, or the members are waited for, before the recovery is dropped.
const TRIES_MAX: u32 = 6;

/// The first steps of a queue that lost its state: what its land ref says. None: nothing (more) to recover.
pub(super) fn land_ref(state: &mut State, hub: &mut dyn Hub) -> Result<Option<Did>, String> {
    if !state.recover || !hub.writes() {
        return Ok(None);
    }
    state.recover_tries += 1;
    let spent = state.recover_tries > TRIES_MAX;
    let done = |state: &mut State| {
        state.recover = false;
        state.recover_tries = 0;
    };
    let waiting = |why: String| Ok(Some(Did::Recovering(why)));
    let found = match hub.land_ref() {
        Ok(f) => f,
        Err(e) if spent => {
            done(state);
            return Ok(Some(Did::Recovering(format!("what a stopped queue left on GitHub could not be read ({e}): given up"))));
        }
        Err(e) => return waiting(format!("what a stopped queue left on GitHub could not be read yet ({e})")),
    };
    let Some(found) = found else {
        done(state);
        return Ok(None);
    };
    if found.members.is_empty() {
        // The ref holds only the base a merge was to be made on: no landing was open.
        let _ = hub.release_merge();
        done(state);
        return Ok(None);
    }
    let base = hub.base_sha()?;
    match hub.is_ancestor(&found.commit, &base) {
        Ok(true) => {}
        Ok(false) => {
            // Made, never moved to: nothing landed.
            let _ = hub.release_merge();
            done(state);
            return Ok(None);
        }
        Err(e) if spent => {
            done(state);
            return Ok(Some(Did::Recovering(format!("whether the merge {} is in the base could not be read ({e}): given up", &found.commit[..found.commit.len().min(8)]))));
        }
        Err(e) => return waiting(format!("whether the merge {} is in the base could not be read yet ({e})", &found.commit[..found.commit.len().min(8)])),
    }
    let shown = hub.fresh(&found.members)?;
    // Merged as the commit the ref holds, or as one GitHub does not name: not by someone else.
    let merged = |n: &u64| shown.iter().any(|l| l.number == *n && l.state == PrState::Merged && (l.merge_commit.is_empty() || l.merge_commit == found.commit));
    let (landed, open): (Vec<u64>, Vec<u64>) = found.members.iter().partition(|n| merged(n));
    if landed.is_empty() && spent {
        let _ = hub.release_merge();
        done(state);
        return Ok(Some(Did::Recovering(format!("the merge {} is in the base and GitHub did not show its pull requests merged in {TRIES_MAX} reads: given up", &found.commit[..found.commit.len().min(8)]))));
    }
    if landed.is_empty() || (!open.is_empty() && !spent) {
        // GitHub shows a pull request merged a moment after the base holds it: ask again.
        return waiting(format!("the merge {} is in the base and GitHub does not show its pull requests merged yet", &found.commit[..found.commit.len().min(8)]));
    }
    let _ = hub.release_merge();
    done(state);
    state.doubt_landing(found.commit.clone(), landed.clone(), Vec::new());
    land::landed_without_chain(state, hub, &landed, &found.commit);
    Ok(Some(Did::MergedCombined(landed)))
}
