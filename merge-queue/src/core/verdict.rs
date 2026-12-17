//! Reading what CI said about the batches under test: green lands, red is run again or split,
//! a cancelled run is run again, a silent or slow one is failed. Each batch is read on its own,
//! with its own clock and its own tries; which one lands or is resolved is `speculate::decide`.
use super::speculate::{decide, Decision, Reading, View};
use super::*;

/// Say on each member's page that the batch is being run again, and which attempt this is.
fn say_attempt(state: &mut State, hub: &mut dyn Hub, b: &Build, what: &str, tries: u32, of: u32) {
    let of = if of > 0 { format!("/{of}") } else { String::new() };
    let why = format!("{what} on the merged result: running it again (attempt {tries}{of})");
    for n in &b.prs {
        state.telling.pending(hub, *n, &why);
    }
}

/// The batches were built on another base: stop the runs and build the same batches again on the
/// current base. Where batches do not wait for each other the base moves under them all the time
/// (each landing moves it): only those that may share files with what reached it are built again
/// (`stale`), each landed on the base as it is then. With `reset_on_external_merge` off none is stopped for a
/// base moved by someone else: a red answer still counts, and a green one meets the landing.
pub(super) fn base_moved(state: &mut State, hub: &mut dyn Hub, lim: &Limits) -> Result<Option<Did>, String> {
    let Some(b) = state.cur.clone() else { return Ok(None) };
    // With `reset_on_external_merge` off the runs go on: a red answer still counts, and a green one meets the
    // landing, which builds the batch again when the base is not where it was built.
    if !lim.reset_on_external_merge {
        return Ok(None);
    }
    if lim.plan.independent() {
        return stale::rebuild_stale(state, hub);
    }
    if hub.base_sha()? == b.base_sha {
        return Ok(None);
    }
    let all: Vec<Build> = state.builds().cloned().collect();
    for x in &all {
        hub.call_off(&x.tip)?;
    }
    state.cur = None;
    state.spec.clear();
    // Everything under test is built again on the new base, and no split's inference about the
    // pull requests it set aside outlives that.
    state.void_all_inferences();
    // The batches that were on top of it return to the queue, except the ones that settle other
    // pull requests (a last round that left some untested): those are built again too.
    for x in all.iter().rev().filter(|x| x.tip != b.tip && !x.drop_after.is_empty()) {
        let part = state.again(x);
        state.pending.push_front(part);
    }
    let part = state.again(&b);
    state.pending.push_front(part);
    Ok(Some(Did::Rebuild(b.prs)))
}

/// Why a batch counts as failed.
struct Failure {
    why: &'static str,
    /// CI judged the content bad, as against a timeout, a silence or a cancelled run: what a split
    /// may blame a pull request for rests on this.
    red: bool,
    /// The content is remembered as red, so the same tree is not tested again (`reuse_red`). A part
    /// whose runs were stopped early is red but not remembered: its runs never finished.
    remember: bool,
}

const FAILED: &str = "CI failed on the merged result";
const CANCELLED: &str = "CI was cancelled on the merged result, and running it again did not help";

/// One batch: what CI says of it. Running failed jobs again is decided here, once per round of runs.
fn read(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, b: &Build) -> Result<(Reading, Option<Failure>, Option<Did>), String> {
    let age = now.saturating_sub(b.started);
    let timed_out = lim.timeout_secs > 0 && age > lim.timeout_secs;
    // A red is remembered by its tree only when it is red after the retries the settings allow: a failure that may still be run again is not a verdict.
    let failed = |why, red| Ok((Reading::Red, Some(Failure { why, red, remember: red && b.tries >= lim.retries }), None));
    // A part whose runs were stopped because the checks that failed before failed again: the culprit is in it.
    if !b.stopped.is_empty() {
        return Ok((Reading::Red, Some(Failure { why: FAILED, red: true, remember: false }), None));
    }
    // Fail First is for a failure that has had its tries: one that may still be run again is not a verdict.
    if lim.plan.fail_first && !b.suspects.is_empty() && b.tries >= lim.retries {
        let again = failfirst::again(&b.suspects, &hub.failures(&b.tip)?);
        if !again.is_empty() {
            hub.call_off(&b.tip)?;
            state.update(&b.tip, |x| x.stopped = again.clone());
            return Ok((Reading::Wait, None, Some(Did::StoppedEarly(b.prs.clone(), again))));
        }
    }
    let again = |state: &mut State, hub: &mut dyn Hub, what: &str, red: bool| -> Result<Option<Did>, String> {
        // A run again is a test like a first one: a pause that began since the step did stops it.
        if let Some(why) = freeze::paused_now(hub) {
            return Ok(Some(Did::Paused(why)));
        }
        if !hub.retry(&b.tip)? {
            return Ok(None);
        }
        let tries = b.tries + 1;
        state.update(&b.tip, |x| x.tries = tries);
        say_attempt(state, hub, b, what, tries, lim.retries);
        Ok(Some(if red { Did::RetriedRed(b.prs.clone(), tries, lim.retries) } else { Did::Retried(b.prs.clone(), tries, lim.retries) }))
    };
    match hub.runs(&b.tip)? {
        Verdict::Green => Ok((Reading::Green, None, None)),
        // Running failed jobs again is decided once per round of runs: a failure that comes
        // in while other runs are still going would otherwise use up a try alone, and the
        // runs that fail after it would get none.
        Verdict::Red if lim.retries > 0 && !timed_out && hub.going(&b.tip)? => Ok((Reading::Wait, None, None)),
        Verdict::Red if b.tries < lim.retries => match again(state, hub, "CI failed", true)? {
            Some(d) => Ok((Reading::Wait, None, Some(d))),
            None => failed(FAILED, true),
        },
        Verdict::Red => failed(FAILED, true),
        // A cancelled run uses a try like a failed one, so `retries` bounds both; with none
        // set, only the hub says when it is enough.
        Verdict::Interrupted if lim.retries > 0 && b.tries >= lim.retries => failed(CANCELLED, false),
        Verdict::Interrupted => match again(state, hub, "CI was cancelled", false)? {
            Some(d) => Ok((Reading::Wait, None, Some(d))),
            None => failed(CANCELLED, false),
        },
        Verdict::Pending if timed_out => failed("CI did not finish in time on the merged result", false),
        Verdict::Nothing if lim.no_ci_secs > 0 && age > lim.no_ci_secs => failed("no workflow ran on the merge-queue test branch", false),
        Verdict::Pending | Verdict::Nothing => Ok((Reading::Wait, None, None)),
    }
}

/// How often a batch is built again on the present base before a red it got on an older one is believed.
const RECHECKS_MAX: usize = 2;

/// How many such rebuilds are remembered.
const RECHECKED_KEEP: usize = 64;

/// A red that was read on a base that is not the base now blames nobody yet: where batches do not wait for
/// each other the base moves under them (each landing moves it, and what landed may have mended or broken
/// what the batch was tested on), so what CI said was said of that base. The batch (and what stands on it) is
/// built again on the present base, once for each (members, base), at most `RECHECKS_MAX` times for the same
/// members: one more run of CI for it. A red that is still read on a base that is not the base now when they are
/// used up is believed no more than the first: it blames nobody and is told as stuck (`stuck`), to be tested again
/// when the wait is over, by which time the base may be still.
fn recheck(state: &mut State, hub: &mut dyn Hub, lim: &Limits, b: &Build) -> Result<Recheck, String> {
    if !lim.plan.independent() {
        return Ok(Recheck::Current);
    }
    let root = state.root_of(&b.tip).cloned().unwrap_or_else(|| b.clone());
    let now = hub.base_sha()?;
    if root.base_sha == now {
        return Ok(Recheck::Current);
    }
    let mut members = b.prs.clone();
    members.sort_unstable();
    let key = (members, now);
    if state.rechecked.contains(&key) || state.rechecked.iter().filter(|(m, _)| *m == key.0).count() >= RECHECKS_MAX {
        return Ok(Recheck::Spent);
    }
    state.rechecked.push(key);
    let excess = state.rechecked.len().saturating_sub(RECHECKED_KEEP);
    state.rechecked.drain(..excess);
    Ok(Recheck::Rebuilt(Did::Rebuild(stale::rebuild(state, hub, &[(root, Vec::new())])?)))
}

/// What `recheck` found about a red.
enum Recheck {
    /// It was read on the base as it is.
    Current,
    /// It was read on an older base and the batch is built again on the present one.
    Rebuilt(Did),
    /// It was read on an older base, and the batch was built again on a present one as often as it may be.
    Spent,
}

const STALE_RED: &str = "CI failed on a base that was not the base any more, and the base moved again every time it was tested on the present one";

/// Read every batch under test and act on the one `decide` names. None: all of them wait.
pub(super) fn judge(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, queued: &[Pr], rules: &Rules) -> Result<Option<Did>, String> {
    let builds: Vec<Build> = state.builds().cloned().collect();
    let (mut views, mut failures) = (Vec::new(), Vec::new());
    // While a landing waits for the base to move to its merge commit nothing lands, and what it is made of is
    // not read (it is the landing's); the others are, and a red among them is resolved as ever.
    let (landing, stack) = (state.prepared.is_some(), state.landing_stack());
    for b in &builds {
        let (reading, failure, did) = if stack.contains(&b.tip) { (Reading::Wait, None, None) } else { read(state, hub, lim, now, b)? };
        if did.is_some() {
            return Ok(did);
        }
        let reading = if landing && reading == Reading::Green { Reading::Wait } else { reading };
        let on = builds.iter().position(|o| o.tip == b.base_sha);
        views.push(View { root: on.is_none(), reading, scopes: b.scopes.clone(), on });
        failures.push(failure);
    }
    // A green batch that a freeze or a closed window holds back does not stand in the way of the batches beside it that land.
    let mut held: Option<Did> = None;
    loop {
        match decide(&views, lim.plan.skip_intermediate) {
        Decision::Wait => return Ok(held),
        Decision::Resolve(i) => {
            let b = builds[i].clone();
            let f = failures[i].take().unwrap_or(Failure { why: FAILED, red: true, remember: false });
            // A red on a base that holds a merge nothing tested together may be the base's: nobody is
            // blamed, and the content is not remembered as red, before that is known (`doubt`). Nor is a
            // red on a base known to be red: it says nothing of the content.
            let on_red = f.red && state.on_red_base(&b);
            // A red on a base a landing that waits may hold blames nobody yet: the answer is read again when it is settled.
            if f.red && !on_red && state.unsettled(&b) {
                return Ok(None);
            }
            if f.red && !on_red {
                match recheck(state, hub, lim, &b)? {
                    Recheck::Current => {}
                    Recheck::Rebuilt(d) => return Ok(Some(d)),
                    Recheck::Spent => {
                        let above = state.above(&b.tip);
                        for a in &above {
                            hub.call_off(&a.tip)?;
                        }
                        return stuck::note(state, hub, &b, &above, STALE_RED, now).map(Some);
                    }
                }
            }
            if f.red && !on_red && state.doubts(&b) {
                return doubt::hold(state, hub, &b, now).map(Some);
            }
            if f.remember && !on_red {
                state.remember(&b.tree, false, &b.tip);
            }
            return split::fail(state, hub, lim, b, f.why, f.red, queued, now).map(Some);
        }
        Decision::Land(k) => {
            // The batch and every one it was tested on top of, from the one on the base.
            let (mut chain, mut at, mut root) = (vec![builds[k].clone()], views[k].on, k);
            while let Some(i) = at {
                chain.insert(0, builds[i].clone());
                (at, root) = (views[i].on, i);
            }
            let top = builds[k].clone();
            state.remember(&top.tree, true, &top.tip);
            // Asked again just before the base moves: a review taken back since this step began stops the landing.
            // A commit pushed to a member, or a member that left, is what the landing's own look at GitHub finds
            // (`land::move_base`); what lands is still the tested tip.
            if let Some(d) = gate::recheck(state, hub, queued)? {
                return Ok(Some(d));
            }
            // Read when the answer is in, minutes after the branch was pushed: an answer GitHub has not caught up on
            // is not taken for someone else's push. Every batch of the chain was tested on a test branch of its own.
            for b in &chain {
                if let Some(d) = guard::test_branch(state, hub, b)? {
                    return Ok(Some(d));
                }
            }
            // The batch members are the pull requests that wait, so they are the ones told why.
            // Only their words are touched: other pull requests may be held for their own reasons.
            if let Some(d) = freeze::hold_batch(state, hub, rules, &chain, now)? {
                if matches!(d, Did::Frozen(_) | Did::Scheduled(..)) {
                    held.get_or_insert(d);
                    views[root].root = false;
                    continue;
                }
                return Ok(Some(d));
            }
            return land::merge(state, hub, lim, chain, now, queued).map(Some);
        }
        }
    }
}
