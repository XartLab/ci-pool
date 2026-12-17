//! Landing: moving the base branch to a tested commit, what to do when GitHub says the base moved
//! or refuses, and landing without a test when CI has already seen the content.
use super::*;

/// A landing by merge, between the step that made its commit and the one that moves the base to it. The
/// commit is made off to the side on the base the queue looked at and judged, so the base is never
/// merged into whatever it is at that moment; this record is on disk before the base moves, so that a stop
/// right after the move, an answer that never came or a later write that failed cannot make the
/// landing something nobody knows of: whoever finds the base at `merge` tells it and counts it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prepared {
    /// The base the commit was made on (and which the move needs to still be the base).
    pub base: String,
    /// The merge commit: `base` and the tip of the batch that passed.
    pub merge: String,
    /// The batches that land with it, the one standing on the base first.
    pub chain: Vec<Build>,
    /// What reached the base between the chain's own base and `base`, by scope.
    pub touched: Vec<String>,
    /// When the commit was made, in the time the steps are given: a landing that has not happened
    /// after `prepared_max` is given up and said.
    #[serde(default)]
    pub at: u64,
}

/// The proof that `move_base` is asking `Hub::fast_forward`: nothing else can make one (the field and the
/// constructor are private to this module), so the base moves in one place and the compiler says so (the type can
/// be named, which the first example checks, so that the two that must not compile do not fail for a wrong path):
///
/// ```
/// fn _asked_for(_: merge_queue::core::MoveToken) {}
/// ```
///
/// ```compile_fail
/// let _ = merge_queue::core::MoveToken(());
/// ```
///
/// ```compile_fail
/// let _ = merge_queue::core::MoveToken::new();
/// ```
pub struct MoveToken(());

impl MoveToken {
    fn new() -> MoveToken {
        MoveToken(())
    }

    /// What the tests of a `Hub` that is not driven by the core (the GitHub one) ask `fast_forward` with.
    #[cfg(test)]
    pub(crate) fn for_test() -> MoveToken {
        MoveToken(())
    }
}

/// The merge commit of a landing that is open: its commit and the pull requests its message names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandRef {
    pub commit: String,
    pub members: Vec<u64>,
}

/// How many pull requests a merge commit's message names at most: every member of every batch that can land in one
/// merge (`batch_max` and `max_parallel_checks` are each at most 128, which `queue_settings` checks).
const MEMBERS_MAX: usize = 128 * 128;

/// The last line of a merge commit's message: `Queue-Members: 12 15 19`.
pub fn members_line(prs: &[u64]) -> String {
    let shown: Vec<String> = prs.iter().take(MEMBERS_MAX).map(u64::to_string).collect();
    format!("Queue-Members: {}", shown.join(" "))
}

/// The pull requests the last line of a message names, none when it has no such line.
pub fn members_from_message(message: &str) -> Vec<u64> {
    let line = message.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
    let Some(rest) = line.trim().strip_prefix("Queue-Members:") else { return Vec::new() };
    rest.split_whitespace().take(MEMBERS_MAX).filter_map(|n| n.parse().ok()).collect()
}

enum Landing {
    Done,
    /// The base is not where the batch was built, and what reached it since shares no scope with the
    /// batch: the merge commit is made and noted, and the base moves to it in the next step (only
    /// in the modes where batches do not wait for each other).
    Prepared,
    /// The base moved under the batch while it was landing: it is built again.
    Moved,
    /// What reached the base since the batch was built may share files with it (the scopes of
    /// that, `*` for what the queue cannot account for): it was tested without it, and is built again.
    Stale(Vec<String>),
    Wait(Did),
    /// GitHub says some members, or what the stack of one stands on, changed since the batch was built (or
    /// a rule holds them): (still as built, changed), each told why. Nothing moved.
    Changed(Vec<u64>, Vec<u64>),
}

/// What the one place that moves the base found.
enum Moved {
    /// The base is at the commit.
    Done,
    /// The base is not where the move needs it to be: nothing moved.
    Behind,
    /// The commit is not there for GitHub (a fast-forward answered 422 "object does not exist"): nothing moved.
    Gone,
    /// Nothing moved, and the words say why and for how long.
    Wait(Did),
    /// Some members are not what the commit was made of (as GitHub says now) or are held: (still
    /// fit, not). Nothing moved.
    Changed(Vec<u64>, Vec<u64>),
}

/// How long a merge commit that is made waits to be moved to before it is given up, in seen time: twice
/// the longest refusal wait (`Limits::backoff`), so that GitHub is asked at least twice after the longest one.
fn prepared_max(lim: &Limits) -> u64 {
    lim.backoff.cap_secs.saturating_mul(2)
}

/// GitHub's last refusal, while nothing asks again.
fn waiting(state: &State, prs: &[u64], now: u64) -> Option<Did> {
    state.refusal.as_ref().filter(|r| now < r.until).map(|r| Did::Refused(prs.to_vec(), r.why.clone(), r.tries, r.until - now))
}

/// GitHub refused to move the base for a reason other than "it moved": kept in the state with a time
/// before which nothing asks again (`Limits::backoff`), and said on each pull request waiting for it.
fn refused(state: &mut State, hub: &mut dyn Hub, lim: &Limits, members: &[Pr], now: u64, e: String) -> Did {
    let tries = state.refusal.as_ref().map_or(0, |r| r.tries) + 1;
    let wait = lim.backoff.wait(tries);
    let when = if wait == 0 { "at the next pass".to_string() } else { format!("in {wait}s") };
    for p in members {
        state.telling.pending(hub, p.number, &format!("GitHub refused to merge this: {e}; asking again {when} (refused {tries} times)"));
    }
    state.refusal = Some(Refusal { why: e.clone(), tries, until: now + wait });
    Did::Refused(members.iter().map(|p| p.number).collect(), e, tries, wait)
}

/// Whether the base is the commit a write was to set, read again after the write failed: GitHub may have moved
/// it and lost the answer. A hub that only reads never moved anything.
fn is_there(hub: &mut dyn Hub, sha: &str) -> bool {
    hub.writes() && hub.base_sha().is_ok_and(|b| b == sha)
}

/// Whether an answer to a fast-forward says the commit is not there for GitHub (it never was, or it
/// was cleaned up): nothing will ever move the base to it.
pub(super) fn object_gone(e: &str) -> bool {
    e.to_lowercase().contains("object does not exist")
}

/// The one place the base branch moves: no other function of the core calls `Hub::fast_forward`
/// (`the_base_moves_in_one_place_only` holds that), whatever the merge method, so every landing meets the same
/// looks here, in this order: a refusal GitHub gave and the time before it is asked again (`Limits::backoff`),
/// GitHub's own rules for the members (`Hub::holds`), whether the members are still what the commit was made of,
/// asked of GitHub just now, every time and whatever was asked a moment ago (`gate::fresh_members`: a push or a label
/// taken off after the last read must not land), what the pull requests have to meet to land (`gate::merge_gate`,
/// `[queue.land]` and the merge protections, judged by `rules::` on the commit that was tested: said to them whatever
/// else holds, a dependency added since included), what the members name with `Depends-On:`, what the landing leaves to do
/// (written down before the base moves and finished right after, `owe`), and last, with no remote read or
/// checkpoint after it, a pause, a freeze or a closed window that came since the step began (`freeze::held_now`:
/// it stops this move, not the next one, and is no refusal of GitHub's, so nothing is kept of it, and what was
/// written down is put back as it was).
/// A move whose answer was lost is read back (the base is the commit: it moved).
#[allow(clippy::too_many_arguments)]
fn move_base(state: &mut State, hub: &mut dyn Hub, lim: &Limits, to: &str, members: &[Pr], tested: Option<(&str, u64)>, now: u64) -> Result<Moved, String> {
    let original = members;
    if let Some(d) = waiting(state, &original.iter().map(|p| p.number).collect::<Vec<_>>(), now) {
        return Ok(Moved::Wait(d));
    }
    let layout = hub.layout(&[])?;
    // GitHub's own rules for the members come before the read that corrects the listing, as they always did: what
    // asks for the listing's rows afterwards (the merge gate) finds the ones just read.
    let rule_held: Vec<u64> = hub.holds(original)?.into_iter().map(|(n, _)| n).collect();
    let (members, changed) = gate::fresh_members(state, hub, &layout, original)?;
    if !changed.is_empty() || !rule_held.is_empty() {
        for (n, why) in &changed {
            if let Some(p) = original.iter().find(|p| p.number == *n) {
                gate::tell(state, hub, p, why);
            }
        }
        let mut gone: Vec<u64> = rule_held.into_iter().chain(changed.into_iter().map(|(n, _)| n)).collect();
        gone.sort_unstable();
        gone.dedup();
        return Ok(Moved::Changed(original.iter().map(|p| p.number).filter(|n| !gone.contains(n)).collect(), gone));
    }
    // What the pull requests have to meet (`[queue.land]` and the merge protections, judged by `rules::`) is
    // asked next, and said to them whatever else holds, even when a local hold applies too: a dependency added since
    // the batch was built is a wait of its own there.
    match gate::merge_gate(state, hub, lim, tested.map(|t| t.0), &members, now)? {
        Some(gate::Gated::Hold(d)) => return Ok(Moved::Wait(d)),
        Some(gate::Gated::Changed(kept, gone)) => return Ok(Moved::Changed(kept, gone)),
        None => {}
    }
    // What the members name with `Depends-On:`, read from the description the answers above put in the listing: a
    // member that depends on something open is told so and left out, the others go on without it.
    let (members, open) = gate::without_open_dependencies(hub, &layout, members)?;
    if !open.is_empty() {
        for (n, why) in &open {
            if let Some(p) = original.iter().find(|p| p.number == *n) {
                gate::tell(state, hub, p, why);
            }
        }
        return Ok(Moved::Changed(members.iter().map(|p| p.number).collect(), open.into_iter().map(|(n, _)| n).collect()));
    }
    // What the pull requests and the rules say now is read once, and the squash commits and what is written down for
    // them come after it (`owe::before`): the last look is then made on that answer alone.
    let facts = hub.facts(&members)?;
    let prepared = owe::before(state, hub, to, &members, now)?;
    if let owe::Preparation::Full(why) = prepared {
        for p in &members {
            gate::tell(state, hub, p, &why);
        }
        return Ok(Moved::Wait(Did::Held(members.iter().map(|p| (p.number, why.clone())).collect())));
    }
    // The last look, right before the request, with no remote read or checkpoint after it: a pause, a freeze or a
    // closed window that came since the step began stops this move, not the next one, and what was written down
    // for the landing is put back as it was (nothing landed).
    if let Some(d) = freeze::held_now(hub, &members, &facts) {
        if let owe::Preparation::Checkpointed(was) = prepared {
            state.closing = was;
            hub.checkpoint(state)?;
        }
        return Ok(Moved::Wait(d));
    }
    // An error leaves what was written down as landing: the next pass asks the base.
    let moved = match hub.fast_forward(to, MoveToken::new()) {
        Err(_) if is_there(hub, to) => Ok(true),
        other => other,
    };
    match moved {
        Ok(true) => {
            state.refusal = None;
            state.no_land = None;
            owe::moved(state, &members, true);
            hub.landed(&members, to);
            owe::settle(state, hub, now);
            Ok(Moved::Done)
        }
        Ok(false) => {
            state.refusal = None;
            owe::moved(state, &members, false);
            Ok(Moved::Behind)
        }
        Err(e) if object_gone(&e) => {
            owe::moved(state, &members, false);
            Ok(Moved::Gone)
        }
        // A stop of the rate limit is no refusal: nothing is recorded, no wait doubles, the next pass asks again.
        Err(_) if hub.stopped().is_some() => {
            let why = hub.stopped().unwrap_or_default();
            for p in &members {
                state.telling.pending(hub, p.number, &why);
            }
            Err(why)
        }
        Err(e) if hub.writes() => Ok(Moved::Wait(refused(state, hub, lim, &members, now, e))),
        Err(e) => Err(e),
    }
}

/// Move the base branch to the tip of `chain`. Where batches do not wait for each other and the base
/// has moved since the chain was built, what reached it meanwhile is worked out from the base itself
/// (`State::stale`): when it may share files with the chain, the chain is stale (`Landing::Stale`) and is
/// built again, never merged; when it shares none (and the batch was tested: `may_merge`), the merge
/// commit is made off to the side on the base as it was read (`Landing::Prepared`) and the base is moved
/// to it by `settle`, so there is one way the base moves (`move_base`), a fast-forward that GitHub
/// refuses when the base is no longer what was read. After a write that failed the base is read before
/// anything is decided: GitHub may have moved it and lost the answer.
fn land(state: &mut State, hub: &mut dyn Hub, lim: &Limits, chain: &[Build], members: &[Pr], tested: Option<(&str, u64)>, now: u64, may_merge: bool) -> Result<Landing, String> {
    let nums = || members.iter().map(|p| p.number).collect::<Vec<_>>();
    if let Some(d) = waiting(state, &nums(), now) {
        return Ok(Landing::Wait(d));
    }
    let tip = chain.last().map(|b| b.tip.clone()).unwrap_or_default();
    let independent = lim.plan.independent();
    let (root_base, scopes) = (chain.first().map(|b| b.base_sha.clone()).unwrap_or_default(), stale::scopes_of(chain));
    // The base the landing is made against, and what landed since the chain was built on it.
    let base = if independent { hub.base_sha()? } else { root_base.clone() };
    if base != root_base {
        let touched = state.touched_since(&root_base, &base);
        if stale::may_overlap(&scopes, &touched) {
            return Ok(Landing::Stale(touched));
        }
        // A merge commit that joins the tested tip to a base that moved is a commit CI never saw, and a merge
        // commit: only the methods that land merge commits (`merge`, `merge-batch`) may land it. Squash,
        // rebase and fast-forward only ever move the base to a commit that was tested, so a base that moved
        // has the batch built again.
        if !may_merge || !lim.plan.merge_commits || state.no_merge.as_ref().is_some_and(|n| !n.over(now)) {
            return Ok(Landing::Moved);
        }
        return match hub.merge_commit(&base, &tip, &members.iter().map(|p| p.number).collect::<Vec<_>>()) {
            // Its content is in the base already: nothing to move.
            Ok(Some(m)) if m == base => {
                hub.landed(members, &base);
                Ok(Landing::Done)
            }
            Ok(Some(merge)) => {
                state.refusal = None;
                state.prepared = Some(Prepared { base, merge, chain: chain.to_vec(), touched, at: now });
                Ok(Landing::Prepared)
            }
            // It conflicts with what landed meanwhile.
            Ok(None) => Ok(Landing::Moved),
            Err(e) if hub.writes() => Ok(Landing::Wait(refused(state, hub, lim, members, now, e))),
            Err(e) => Err(e),
        };
    }
    Ok(match move_base(state, hub, lim, &tip, members, tested, now)? {
        Moved::Done => {
            // What the base became, and from what: the way back from it for the batches built since, and for a split
            // that says what its parts were tested on (`Inference::explains`).
            state.moved(&base, &tip, &scopes, &chain.iter().flat_map(|b| b.prs.iter().copied()).collect::<Vec<_>>());
            Landing::Done
        }
        Moved::Behind | Moved::Gone => Landing::Moved,
        // Even the fast-forward of the base is refused, in words that name the repository: nothing lands here.
        Moved::Wait(d) => {
            if let Did::Refused(_, why, ..) = &d {
                if refuse::is_property(why) {
                    state.no_land = Some(refuse::NoMerge::new(why.clone(), now));
                }
            }
            Landing::Wait(d)
        }
        Moved::Changed(kept, gone) => Landing::Changed(kept, gone),
    })
}

/// What `settle` found.
pub(super) enum Settled {
    /// Nothing is prepared, or what was is dropped: the step goes on.
    Free,
    /// The merge is made and the base cannot be moved to it yet. The step goes on with everything but
    /// landing (what is in test goes on being read, built and started; what passes waits), and the words
    /// say why nothing lands.
    Waits(Did),
    /// The step is over with this.
    Ended(Did),
}

/// What every other pull request that waits is told while a landing waits.
pub(super) fn waiting_words(d: &Did) -> Option<String> {
    let named = |prs: &[u64]| prs.iter().take(6).map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ");
    match d {
        Did::Refused(prs, why, tries, _) => Some(format!("nothing lands now: GitHub refused to move the base to the merge of {} ({why}; refused {tries} time{}), and it is asked again later; what else is in the queue goes on being tested", named(prs), if *tries == 1 { "" } else { "s" })),
        Did::Preparing(prs) => Some(format!("nothing lands now: the merge of {} is made and the base has not been moved to it yet; what else is in the queue goes on being tested", named(prs))),
        _ => None,
    }
}

/// Whether GitHub shows every one of these pull requests merged: the landing happened, whatever the base's
/// history says now (a push on top, a force push that took the merge commit out). An error is "not known".
/// One that GitHub says was merged as a commit that is not one of `ours` (the merge commit the queue made, the
/// tips and heads it tested) was merged by someone else: that is not the queue's landing.
pub(super) fn all_merged(hub: &mut dyn Hub, prs: &[u64], ours: &[String]) -> Result<bool, String> {
    let shown = hub.fresh(prs)?;
    let ours_or_unsaid = |l: &Labelled| l.merge_commit.is_empty() || ours.contains(&l.merge_commit);
    Ok(!prs.is_empty() && prs.iter().all(|n| shown.iter().any(|l| l.number == *n && l.state == PrState::Merged && ours_or_unsaid(l))))
}

/// A landing by merge that an earlier step prepared (`Prepared`): the base moves to the commit that was
/// made, or is found to be that commit already or to hold it (the process stopped right after the move, the
/// answer never came, a later write of that step failed, and someone pushed on top meanwhile): either way
/// the landing is recorded as a move of the base, told on each pull request and counted. Nothing is
/// merged into a base that is not the one the commit was made on: when the base went elsewhere without
/// the commit, or a member is not what it was, nothing landed and the batches are judged as they stand.
/// The commit stays on its helper branch until then, so it is never a commit nothing refers to; what
/// cannot be settled in twice the longest refusal wait (`prepared_max`) is given up and said, after GitHub was asked whether the members
/// are merged all the same (a commit that cannot be found in the base may still have landed). A refusal that
/// is a property of the repository ends the merging here (`refuse`), and is not retried.
pub(super) fn settle(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, queued: &[Pr], rules: &Result<Rules, String>) -> Result<Settled, String> {
    let Some(p) = state.prepared.clone() else { return Ok(Settled::Free) };
    let prs: Vec<u64> = p.chain.iter().flat_map(|b| b.prs.iter().copied()).collect();
    let base = hub.base_sha()?;
    if base == p.merge {
        return Ok(Settled::Ended(finish(state, hub, &p, prs, queued, false)?));
    }
    let aged = now.saturating_sub(p.at) > prepared_max(lim);
    if base != p.base {
        // Not at the merge, and not where it was made. The merge may still be in the base's history
        // (the move applied, its answer was lost, someone pushed on top since): one compare says.
        let in_base = hub.is_ancestor(&p.merge, &base);
        let gone = match &in_base {
            Ok(true) => return Ok(Settled::Ended(finish(state, hub, &p, prs, queued, false)?)),
            Ok(false) => None,
            Err(e) if !aged => {
                let _ = e;
                return Ok(Settled::Waits(Did::Preparing(prs)));
            }
            Err(e) => Some(e.clone()),
        };
        // The history does not hold it, or cannot be read in time: GitHub's own word for the members decides.
        let ours: Vec<String> = std::iter::once(p.merge.clone()).chain(p.chain.iter().flat_map(|b| std::iter::once(b.tip.clone()).chain(b.heads.iter().cloned()))).collect();
        match all_merged(hub, &prs, &ours) {
            Ok(true) => return Ok(Settled::Ended(finish(state, hub, &p, prs, queued, false)?)),
            Err(_) if gone.is_some() => return Ok(Settled::Waits(Did::Preparing(prs))),
            _ => {}
        }
        return Ok(match gone {
            Some(e) => Settled::Ended(give_up_late(state, hub, prs, &format!("the base moved and whether it holds the merge could not be read ({e})"), now)),
            None => {
                unprepare(state, hub);
                Settled::Free
            }
        });
    }
    if !hub.writes() {
        return Ok(Settled::Waits(Did::Preparing(prs)));
    }
    if aged {
        return Ok(Settled::Ended(give_up_late(state, hub, prs, "it was not moved to in time", now)));
    }
    // What made the merge possible is asked again now, from the settings as they are: a queue that has gone serial, a
    // method that lands what was tested, a merge that GitHub refused as a property of the repository, or scopes of
    // the chain that meet what reached the base since it was made, leave a commit CI never saw that may not land.
    let members: Vec<Pr> = p.chain.iter().flat_map(members_of).collect();
    let may_join = lim.plan.independent() && lim.plan.merge_commits && state.no_merge.as_ref().is_none_or(|n| n.over(now));
    if !may_join || stale::may_overlap(&batch::members_touch(&prs, &hub.shape(&members)?), &p.touched) {
        unprepare(state, hub);
        return Ok(Settled::Ended(rebuild_chain(state, hub, &p.chain, p.touched.clone())?));
    }
    // A pause (or rules that cannot be read) is asked at the top of the step: what happened is settled above, and the
    // base is not moved here while it lasts.
    match rules {
        Ok(rules) => {
            if let Some(d) = freeze::hold_prepared(state, hub, rules, &members, now)? {
                return Ok(Settled::Waits(d));
            }
        }
        Err(why) => return Ok(Settled::Waits(Did::Paused(why.clone()))),
    }
    Ok(match move_base(state, hub, lim, &p.merge, &members, p.chain.last().map(|b| (b.tip.as_str(), b.started)), now)? {
        Moved::Done => Settled::Ended(finish(state, hub, &p, prs, queued, true)?),
        // The base moved after it was read: nothing landed, and what is in test is judged on the base as it is.
        Moved::Behind => {
            unprepare(state, hub);
            Settled::Free
        }
        // The commit is not there for GitHub (cleaned up, or never kept): nothing will move the base to it,
        // and merging again would ask the same of a commit that may be gone again. The chain is built again.
        Moved::Gone => {
            unprepare(state, hub);
            Settled::Ended(rebuild_chain(state, hub, &p.chain, p.touched.clone())?)
        }
        // A member is not what the commit was made of or is held: nothing landed, and the batch that
        // holds it is called off as it is when the merge is first tried.
        Moved::Changed(kept, gone) => {
            unprepare(state, hub);
            Settled::Ended(call_off_changed(state, hub, &p.chain, &kept, &gone)?)
        }
        // The repository refuses a commit like this one: asking again is asking for the same. The queue stops
        // landing by merge here, says so, and the chain lands the way a batch does where nothing merges.
        Moved::Wait(Did::Refused(_, why, _, _)) if refuse::is_property(&why) => {
            let no = refuse::NoMerge::new(why, now);
            let words = no.words();
            state.no_merge = Some(no);
            Settled::Ended(give_up(state, hub, prs, &words))
        }
        Moved::Wait(d) => Settled::Waits(d),
    })
}

/// A landing by merge is not going to happen: forget the commit and its helper branch.
fn unprepare(state: &mut State, hub: &mut dyn Hub) {
    state.prepared = None;
    state.refusal = None;
    // A branch that stays is forced to where the next merge needs it, and removed when the queue closes.
    let _ = hub.release_merge();
}

/// `unprepare`, said (in the log and on each pull request): they are judged again on the base as it is.
fn give_up(state: &mut State, hub: &mut dyn Hub, prs: Vec<u64>, why: &str) -> Did {
    unprepare(state, hub);
    for n in &prs {
        state.telling.pending(hub, *n, &format!("not landed by the merge that was made for it: {why}; it is judged again on the base as it is"));
    }
    Did::Unprepared(prs, why.to_string())
}

/// `give_up` for a merge that the base was not moved to in time, in words the queue does not know as a property of the
/// repository: the same merge made again and given up again an hour later would go on for ever, so after
/// `GIVE_UPS_MAX` in a row it is treated as one (one batch at a time by fast-forward), the refusal's own text kept
/// for `doctor`, and the members told so.
fn give_up_late(state: &mut State, hub: &mut dyn Hub, prs: Vec<u64>, why: &str, now: u64) -> Did {
    let raw = state.refusal.as_ref().map_or_else(|| why.to_string(), |r| r.why.clone());
    state.gave_up += 1;
    if state.gave_up >= refuse::GIVE_UPS_MAX && state.no_merge.is_none() {
        let no = refuse::NoMerge { why: raw, since: now, counted: true };
        let words = format!("{why}; {}", no.words());
        state.no_merge = Some(no);
        return give_up(state, hub, prs, &words);
    }
    give_up(state, hub, prs, why)
}

/// A landing that was found after the state was lost (`recover`): told and counted, there is no batch to take.
pub(super) fn landed_without_chain(state: &mut State, hub: &mut dyn Hub, prs: &[u64], tip: &str) {
    let members: Vec<Pr> = prs.iter().map(|n| Pr { number: *n, head_sha: String::new() }).collect();
    hub.landed(&members, tip);
    for n in prs {
        state.telling.write(*n, || hub.show_ok(*n, "success", "merged by the queue, with others in one merge that was not tested together (the queue that made it stopped before it could say so)"));
    }
}

/// The base is at the merge commit, or holds it: record the move, and tell and count what landed.
fn finish(state: &mut State, hub: &mut dyn Hub, p: &Prepared, prs: Vec<u64>, queued: &[Pr], moved_now: bool) -> Result<Did, String> {
    // The hub heard of the move when this step made it (`move_base`); a landing found in the base is heard of now.
    if !moved_now {
        let members: Vec<Pr> = p.chain.iter().flat_map(members_of).collect();
        hub.landed(&members, &p.merge);
    }
    unprepare(state, hub);
    state.gave_up = 0;
    // What the batch passed on is what it was built on: the merges that base held have been seen pass; this one has not.
    let root = p.chain.first().cloned().unwrap_or_default();
    let with = state.landed_since(&root.base_sha, &p.base);
    state.proven_by(&root);
    state.moved(&p.base, &p.merge, &stale::scopes_of(&p.chain), &prs);
    state.doubt_landing(p.merge.clone(), prs.clone(), with);
    landed(state, hub, &p.chain, &prs, Some(&p.touched), true, queued)?;
    Ok(Did::MergedCombined(prs))
}

/// Why a pull request leaves untested when the last round of a split was left out.
pub(super) const DROPPED: &str = "dropped by bisection elimination: the last round of splitting a failed batch had no check left to test it";

/// The pull requests a last round of a split left untested leave, those that still have the commit they had then: one
/// that was pushed to since is new content, which nothing was said of and nothing is done to.
pub(super) fn eject_dropped(state: &mut State, hub: &mut dyn Hub, numbers: &[u64]) -> Result<(), String> {
    let about: Vec<(u64, String)> = numbers.iter().map(|n| (*n, state.dropped.get(n).cloned().unwrap_or_default())).collect();
    for n in inference::still_at(hub, &about)? {
        stack::eject(state, hub, n, DROPPED)?;
    }
    for n in numbers {
        state.dropped.remove(n);
    }
    Ok(())
}

/// Why a pull request a split set aside leaves: the batch failed with it and passed without it.
pub(super) const CULPRIT: &str = "CI failed on the batch this was in, and every part of its split passed without it";

/// What a pull request that landed is told. A landing the base had moved under (`combined`, with what
/// landed meanwhile) says so: the batch passed on the base as it was, and was never tested together
/// with what landed meanwhile.
fn merged_status(state: &mut State, hub: &mut dyn Hub, prs: &[u64], combined: Option<&[String]>) {
    let text = match combined {
        Some(t) => format!("merged by the queue, not tested together with what landed meanwhile ({}): that shares no scope with it, which is all the queue's mode asks", t.join(", ")),
        None => "merged by the queue".to_string(),
    };
    for n in prs {
        state.telling.write(*n, || hub.show_ok(*n, "success", &text));
    }
}

/// What follows a landing: the batches that landed leave the test (the runs of those that were not
/// waited for are stopped), the pull requests a split left untested leave, a split whose every part
/// has landed names what it set aside the culprit (if the commits it rests on are still what they
/// were), and a batch cut from the queue is a result that sizes the next.
fn landed(state: &mut State, hub: &mut dyn Hub, chain: &[Build], prs: &[u64], combined: Option<&[String]>, independent: bool, queued: &[Pr]) -> Result<(), String> {
    let dropped: Vec<u64> = chain.iter().flat_map(|b| b.drop_after.iter().copied()).collect();
    eject_dropped(state, hub, &dropped)?;
    state.note_landed(chain, independent);
    state.conclude(hub, CULPRIT, queued)?;
    let top = chain.last().map(|b| b.tip.clone()).unwrap_or_default();
    for b in chain {
        state.take(&b.tip);
        if b.tip != top {
            // Landed without waiting for its own answer: its runs are of no use now, and a failure to say so changes nothing.
            let _ = hub.call_off(&b.tip);
        }
        if b.round == 0 {
            state.recent.note(b.prs.len(), true);
        }
    }
    merged_status(state, hub, prs, combined);
    stack::landed(state, hub, prs);
    Ok(())
}

/// The chain that was to land is built again with what is stacked on it, and nothing else is: it
/// alone was tested on a base that is gone (`touched`: what reached it since, empty when it moved
/// under the landing itself).
fn rebuild_chain(state: &mut State, hub: &mut dyn Hub, chain: &[Build], touched: Vec<String>) -> Result<Did, String> {
    let root = chain.first().cloned().unwrap_or_default();
    Ok(Did::Rebuild(stale::rebuild(state, hub, &[(root, touched)])?))
}

/// A batch whose test went green lands, with the batches it was tested on top of (`chain`, from the
/// one on the base to the one that passed). What is built on top of the batch goes on.
pub(super) fn merge(state: &mut State, hub: &mut dyn Hub, lim: &Limits, chain: Vec<Build>, now: u64, queued: &[Pr]) -> Result<Did, String> {
    let members: Vec<Pr> = chain.iter().flat_map(members_of).collect();
    let prs: Vec<u64> = chain.iter().flat_map(|b| b.prs.iter().copied()).collect();
    match land(state, hub, lim, &chain, &members, chain.last().map(|b| (b.tip.as_str(), b.started)), now, true)? {
        Landing::Done => {
            if let Some(root) = chain.first() {
                state.proven_by(root);
            }
            landed(state, hub, &chain, &prs, None, lim.plan.independent(), queued)?;
            Ok(Did::Merged(prs))
        }
        Landing::Prepared => Ok(Did::Preparing(prs)),
        Landing::Stale(touched) => rebuild_chain(state, hub, &chain, touched),
        Landing::Moved if lim.plan.independent() => rebuild_chain(state, hub, &chain, Vec::new()),
        Landing::Moved => {
            // Everything in test was built on a base that is gone: stop it, the members of what
            // was to land are built again first, the others wait in the queue (but not the ones
            // that settle other pull requests: those are built again too).
            let all: Vec<Build> = state.builds().cloned().collect();
            // The batch that passed has no run going: there is nothing to stop of it.
            let passed = chain.last().map(|b| b.tip.clone()).unwrap_or_default();
            for x in all.iter().filter(|x| x.tip != passed) {
                hub.call_off(&x.tip)?;
            }
            for x in &all {
                state.take(&x.tip);
            }
            state.void_all_inferences();
            for x in all.iter().rev().filter(|x| !chain.iter().any(|b| b.tip == x.tip) && !x.drop_after.is_empty()) {
                let part = state.again(x);
                state.pending.push_front(part);
            }
            for b in chain.iter().rev() {
                let part = state.again(b);
                state.pending.push_front(part);
            }
            Ok(Did::Rebuild(prs))
        }
        Landing::Wait(d) => Ok(d),
        Landing::Changed(kept, gone) => call_off_changed(state, hub, &chain, &kept, &gone),
    }
}

/// The first batch of the chain that holds a member GitHub says changed (or that is held) is called
/// off as `gate::recheck` does it: its members that are fit are tested again first, what is built on
/// it goes back to the queue. What is below it in the chain lands in a later step.
fn call_off_changed(state: &mut State, hub: &mut dyn Hub, chain: &[Build], kept: &[u64], gone: &[u64]) -> Result<Did, String> {
    let Some(b) = chain.iter().find(|b| b.prs.iter().any(|n| gone.contains(n))) else { return Ok(Did::Waiting(chain.iter().flat_map(|b| b.prs.iter().copied()).collect())) };
    let (keep, go): (Vec<u64>, Vec<u64>) = b.prs.iter().copied().partition(|n| kept.contains(n));
    gate::call_off(state, hub, b, keep, go)
}

/// Land a built commit that needs no test of its own, reported with `done`.
#[allow(clippy::too_many_arguments)]
fn land_untested(state: &mut State, hub: &mut dyn Hub, lim: &Limits, b: &Build, members: &[Pr], proof: Option<&str>, now: u64, queued: &[Pr], done: impl FnOnce(Vec<u64>) -> Did) -> Result<Did, String> {
    // `proof`: the commit that proved this content green; the checks `[queue.land]` requires are judged on it.
    // Untested, it only fast-forwards: a base that moved since it was built has it built again.
    Ok(match land(state, hub, lim, std::slice::from_ref(b), members, proof.map(|c| (c, now)), now, false)? {
        Landing::Done => {
            landed(state, hub, std::slice::from_ref(b), &b.prs, None, lim.plan.independent(), queued)?;
            done(b.prs.clone())
        }
        Landing::Changed(kept, gone) => Did::CalledOff(kept, gone),
        Landing::Prepared | Landing::Moved | Landing::Stale(_) => {
            let part = state.again(b);
            state.pending.push_front(part);
            Did::Rebuild(b.prs.clone())
        }
        Landing::Wait(d) => d,
    })
}

/// Whether none of these pull requests has a landing requirement that its own head cannot show:
/// otherwise it is said on the pull request and the batch is tested instead of landing untested.
fn may_skip_test(state: &mut State, hub: &mut dyn Hub, members: &[Pr]) -> Result<bool, String> {
    let mut ok = true;
    for p in members {
        if let Some(why) = hub.skip_test_hold(p)? {
            state.telling.pending(hub, p.number, &why);
            ok = false;
        }
    }
    Ok(ok)
}

/// A freshly built batch whose content CI has already judged: land it when it passed (on the test
/// branch, or as exactly the files of one member whose own checks are green), treat it as failed
/// when it failed and `reuse_red` says so. None: CI has to look at it.
pub(super) fn untested(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, b: &Build, batch: &[Pr], queued: &[Pr]) -> Result<Option<Did>, String> {
    // Nothing lands while a landing waits for its move: what passes waits, and a batch that could land without a
    // test is no exception (the base would move under the merge that was made on it).
    if state.prepared.is_some() {
        return Ok(None);
    }
    let members: Vec<Pr> = batch.iter().filter(|p| b.prs.contains(&p.number)).cloned().collect();
    match state.recall(&b.tree) {
        Some(true) => {
            let proof = state.proof(&b.tree).map(str::to_string);
            // No commit known to have proved it (a state from before): the head's own checks would
            // have to meet `[queue.land]`, and a check only tested commits report never will.
            if proof.is_none() && !may_skip_test(state, hub, &members)? {
                return Ok(None);
            }
            return Ok(Some(land_untested(state, hub, lim, b, &members, proof.as_deref(), now, queued, Did::MergedKnown)?));
        }
        Some(false) if lim.reuse_red => return Ok(Some(split::fail(state, hub, lim, b.clone(), "CI already failed on exactly this content", true, queued, now)?)),
        _ => {}
    }
    for p in &members {
        if hub.tree(&p.head_sha)? == b.tree && hub.checks(&p.head_sha)? == Verdict::Green {
            if !may_skip_test(state, hub, std::slice::from_ref(p))? {
                continue;
            }
            let n = p.number;
            return Ok(Some(land_untested(state, hub, lim, b, &members, Some(&p.head_sha), now, queued, |m| Did::MergedAsTested(m, n))?));
        }
    }
    Ok(None)
}
