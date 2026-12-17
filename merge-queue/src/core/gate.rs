//! What keeps a ready pull request out of the queue, or takes it out of a batch under test:
//! facts GitHub already holds in, a reason that says how to fix it out; labels and new commits
//! that changed while a batch ran. What stops a pull request from landing (freeze, merge window)
//! is `freeze`; it is told here, with the rest.
use super::*;
use crate::depends;

/// What keeps a ready pull request out of the queue: facts GitHub already holds in, a reason that
/// says how to fix it out.
pub struct Facts<'a> {
    /// GitHub's `reviewDecision` for the pull request; empty when GitHub reports none.
    pub review: &'a str,
}

pub fn hold(f: &Facts) -> Option<String> {
    match f.review {
        "CHANGES_REQUESTED" => Some("changes requested: fix them, then ask the reviewer to approve again".into()),
        "REVIEW_REQUIRED" => Some("review required: GitHub still wants an approving review before this can merge".into()),
        _ => None,
    }
}

/// What one step says beyond the holds of each pull request: to every pull request that waits and has nothing of
/// its own told, why nothing lands (a landing that waits), what a base in question means, and what a pause or a
/// freeze read from the copy kept before says. The writes come out of the one budget of the step
/// (`State::telling`, `Round::charge`): whatever tells spends from the same one.
#[derive(Debug, Default)]
pub struct Telling {
    /// Something was told (or put right) in this step: `admit` ran.
    pub spoke: bool,
    /// Why nothing lands now, when a landing waits for the base to move to its merge commit.
    pub landing: Option<String>,
    /// What a pause or a freeze read from the copy kept before says to every pull request that has nothing else
    /// to be told, until the file is read again (`Rules::notice`).
    pub notice: Option<String>,
}

impl Telling {
    pub fn new() -> Telling {
        Telling::default()
    }

    /// Whether the words need looking at in a step that did not look at them (every other path of the step):
    /// something is said of the base or of the landing, or something told earlier is still on a pull request.
    pub(super) fn wanted(&self, state: &State) -> bool {
        !self.spoke && (state.doubt.calm() || self.landing.is_some() || self.notice.is_some() || state.no_land.is_some() || !state.shown.is_empty())
    }
}

/// Tell a held pull request why, on its current head commit, unless it was already told exactly
/// that for this commit. The one telling of `core::telling`: a write GitHub refuses is kept with its
/// wait and tried again by it, not at every pass.
pub(super) fn tell(state: &mut State, hub: &mut dyn Hub, p: &Pr, why: &str) {
    if state.cur.is_some() {
        telling::want(state, p, why);
    } else {
        telling::tell(state, hub, p, why);
    }
}

/// Tell each held pull request why, once per (head, reason); and tell the ones no longer held
/// where they stand. `ready` is every pull request still carrying the label. At most `Limits::told`
/// pull requests are written on in one pass, whoever spends the budget (a pause or a freeze changes
/// the words of all of them at once, and thousands of writes together are what GitHub's secondary
/// limit refuses; a write that was refused is one of them): the ones not reached stay unrecorded in
/// `state.shown`, so the next pass goes on with them. They are taken in `in_turn` order (the ones
/// refused least first, never by number), and one waiting out a refusal costs no write. A pull request let go of
/// is not left waiting behind a long list of the untold: half of what is left of the budget (at least one write)
/// goes to the ones let go of first, and what they do not use goes on with the rest.
pub(super) fn announce(state: &mut State, hub: &mut dyn Hub, ready_prs: &[Pr], held: &[(u64, String)], unread: &HashMap<u64, &str>) {
    let numbers: Vec<u64> = ready_prs.iter().map(|p| p.number).collect();
    let wanted: Vec<u64> = held.iter().map(|(n, _)| *n).chain(unread.keys().copied()).collect();
    drop_unheld(state, &numbers, &wanted);
    let still_held: HashSet<u64> = wanted.into_iter().collect();
    let ready: HashSet<u64> = numbers.into_iter().collect();
    // A member of the batch under test that the merge gate holds is told by the gate (`merge_gate`), not
    // by this: it is not lifted here only to be told again at the next step.
    let busy = state.flight_prs();
    let mut lifted: Vec<u64> = state.shown.keys().filter(|n| !still_held.contains(n) && !busy.contains(n)).copied().collect();
    let first = state.telling.left.div_ceil(2).min(lifted.len());
    let later = lifted.split_off(first);
    let let_go = |state: &mut State, hub: &mut dyn Hub, list: Vec<u64>| {
        for n in list {
            let why = if ready.contains(&n) { "in the merge queue" } else { "not in the merge queue" };
            if state.telling.pending(hub, n, why) {
                state.shown.remove(&n);
            }
        }
    };
    let_go(state, hub, lifted);
    order::announce(state, hub, ready_prs, held, unread);
    let_go(state, hub, later);
}

/// Every reason one of these pull requests may not land now: GitHub's own rules (`Hub::holds`)
/// and what its description says it depends on. Asked wherever a pull request is about to be
/// built or landed, so a line added or a dependency reopened while a batch is under test counts.
/// A `Depends-On` for the member right below it in a stack is not a reason of its own: the stack
/// has it (`stack::waits`).
pub(super) fn holds_of(hub: &mut dyn Hub, prs: &[Pr], layout: &Layout) -> Result<Vec<(u64, String)>, String> {
    let mut held = hub.holds(prs)?;
    for (n, why) in dependency_holds(hub, prs, layout)? {
        held.retain(|(m, _)| *m != n);
        held.push((n, why));
    }
    held.sort();
    Ok(held)
}

/// Those of these pull requests that name something open (or unread) with `Depends-On:`, and why: what is read
/// of their descriptions now.
fn dependency_holds(hub: &mut dyn Hub, prs: &[Pr], layout: &Layout) -> Result<Vec<(u64, String)>, String> {
    let mut deps = hub.depends(prs)?;
    for (n, list) in deps.iter_mut() {
        let below = layout.stacks.below(*n);
        omit_stack_dependencies(list, &below);
    }
    Ok(prs.iter().filter_map(|p| depends::reason(p.number, &deps).map(|why| (p.number, why))).collect())
}

pub(crate) fn omit_stack_dependencies(list: &mut Vec<(depends::Dep, Found)>, below: &[u64]) {
    list.retain(|(d, f)| !(d.repo.is_none() && *f == Found::Open && below.contains(&d.number)));
}

/// Those of these pull requests that nothing keeps out: not GitHub's rules, not a dependency, not
/// another member of their stack. Says nothing to anyone.
pub(super) fn open_ones(hub: &mut dyn Hub, prs: &[Pr], layout: &Layout) -> Result<Vec<Pr>, String> {
    let held = holds_of(hub, prs, layout)?;
    let held = stack::add_waits(held.clone(), stack::waits(layout, prs, &held));
    Ok(prs.iter().filter(|p| !held.iter().any(|(n, _)| *n == p.number)).cloned().collect())
}

/// Batches are under test: every pull request of each still in the queue, at the commit that was
/// merged into the batch, and not held. A batch with members that left is taken out of the test
/// and so is everything built on top of it (it was tested as part of it); the members that stayed
/// are tested again first, those of the batches on top go back to the queue.
pub(super) fn recheck(state: &mut State, hub: &mut dyn Hub, ready: &[Pr]) -> Result<Option<Did>, String> {
    // What is being tested must still be what would land. A batch kept by a version that did not record
    // heads is read as far as it can be: who is still queued is known, which commit each had is not.
    // What stands in a landing that waits is looked at by the landing itself, just before the base moves.
    let landing = state.landing_stack();
    let flight: Vec<Build> = state.builds().filter(|b| !landing.contains(&b.tip)).cloned().collect();
    if flight.is_empty() {
        return Ok(None);
    }
    state.release_aside(ready);
    // GitHub's review rules do not apply to a queue that lands by moving the base itself,
    // so they are asked again here: a review taken back while the batch ran keeps it out.
    let members: Vec<Pr> = ready.iter().filter(|p| flight.iter().any(|b| b.prs.contains(&p.number))).cloned().collect();
    let layout = hub.layout(&members)?;
    let held = holds_of(hub, &members, &layout)?;
    let waits: Vec<(u64, String)> = stack::waits(&layout, ready, &held).into_iter().filter(|(n, _)| members.iter().any(|p| p.number == *n)).collect();
    let held = stack::add_waits(held, waits);
    // What a person may have changed below them while they ran: read fresh, every step the test goes on.
    let held = stack::add_waits(held, stack::changed(state, hub, &members)?);
    for (n, why) in &held {
        if let Some(p) = members.iter().find(|p| p.number == *n) {
            tell(state, hub, p, why);
        }
    }
    for b in &flight {
        let heads_known = b.heads.len() == b.prs.len();
        let heads: Vec<Option<&String>> = if heads_known { b.heads.iter().map(Some).collect() } else { vec![None; b.prs.len()] };
        // A member at another commit than the one that was built in is not what is being tested, whatever the
        // files of the two: the same tree on another base is another change (a revert of what the base took in
        // reads the same as a head that never had it), so the commit that was tested is no proof of it.
        let still = |n: &u64, h: Option<&String>| ready.iter().any(|p| p.number == *n && h.is_none_or(|h| p.head_sha == *h)) && !held.iter().any(|(m, _)| m == n);
        let (kept, gone): (Vec<_>, Vec<_>) = b.prs.iter().zip(heads).partition(|(n, h)| still(n, *h));
        if gone.is_empty() {
            continue;
        }
        let (kept, gone): (Vec<u64>, Vec<u64>) = (kept.into_iter().map(|x| *x.0).collect(), gone.into_iter().map(|x| *x.0).collect());
        return call_off(state, hub, b, kept, gone).map(Some);
    }
    Ok(None)
}

/// A batch with members that left or changed is taken out of the test, and so is everything built on
/// it (it was tested as part of it): its runs are stopped, the members that are fit are tested again
/// first, those of the batches on top go back to the queue.
pub(super) fn call_off(state: &mut State, hub: &mut dyn Hub, b: &Build, kept: Vec<u64>, gone: Vec<u64>) -> Result<Did, String> {
    let above = state.above(&b.tip);
    hub.call_off(&b.tip)?;
    for a in &above {
        hub.call_off(&a.tip)?;
    }
    for a in &above {
        state.take(&a.tip);
    }
    state.take(&b.tip);
    // A refusal was about the batch that is gone: the one built next asks GitHub at once (a landing by merge that
    // waits keeps its own).
    if state.prepared.is_none() {
        state.refusal = None;
    }
    // A member of a part left: the split no longer tests what it was cut from, so it cannot
    // name the pull request it set aside the culprit (`again` says so).
    let again = state.again(b);
    if !kept.is_empty() {
        state.pending.push_front(Part { prs: kept.clone(), ..again });
    }
    Ok(Did::CalledOff(kept, gone))
}

/// A limit in words: `1 hour`, `10 minutes`, `90 seconds`.
fn words(secs: u64) -> String {
    let (n, unit) = if secs % 3600 == 0 { (secs / 3600, "hour") } else if secs % 60 == 0 { (secs / 60, "minute") } else { (secs, "second") };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// The queue's own limit for CI to finish, which also bounds a wait at the gate: 0 is none.
pub(super) fn wait_limit(lim: &Limits) -> u64 {
    if lim.timeout_secs > 0 { lim.timeout_secs } else { lim.no_ci_secs }
}

/// About to land: a member that does not meet what `[queue.land]` and the merge protections ask is
/// told why. One that waits for something that comes by itself (a check not yet reported on the
/// tested commit) holds the batch until the wait, counted from when it was first found waiting,
/// passes the CI time limit; any other is taken out with the reason and the batch is built again
/// without it, the others keeping their place. `tested`: the commit the batch was tested on (None:
/// no test).
/// What could not be read from GitHub waits this many times as long as a check does.
const UNREAD_WAITS: u64 = 4;

pub(super) fn merge_gate(state: &mut State, hub: &mut dyn Hub, lim: &Limits, tested: Option<&str>, members: &[Pr], now: u64) -> Result<Option<Gated>, String> {
    let holds = hub.merge_holds(members, tested)?;
    let limit = wait_limit(lim);
    let waiting_now: Vec<u64> = holds.iter().filter(|h| h.waiting).map(|h| h.number).collect();
    state.wait_since.retain(|n, _| waiting_now.contains(n));
    if holds.is_empty() {
        return Ok(None);
    }
    let over = |state: &mut State, h: &Hold, limit: u64| h.waiting && limit > 0 && now.saturating_sub(*state.wait_since.entry(h.number).or_insert(now)) > limit;
    let (mut out, mut waiting, mut left): (Vec<&Hold>, Vec<&Hold>, Vec<&Hold>) = (Vec::new(), Vec::new(), Vec::new());
    for h in &holds {
        if h.timed {
            // A moment that has not come: not bounded by the CI limit.
            left.push(h);
        } else if h.unread {
            // Something GitHub did not give is not the pull request's fault: it waits longer than a
            // check does, and when that is over it leaves the batch, it is not ejected.
            if over(state, h, limit.saturating_mul(UNREAD_WAITS)) { left.push(h) } else { waiting.push(h) }
        } else if !h.waiting || over(state, h, limit) {
            out.push(h);
        } else {
            waiting.push(h);
        }
    }
    if out.is_empty() && left.is_empty() {
        for h in &waiting {
            if let Some(p) = members.iter().find(|p| p.number == h.number) {
                tell(state, hub, p, &h.why);
            }
        }
        return Ok(Some(Gated::Hold(Did::Held(holds.iter().map(|h| (h.number, h.why.clone())).collect()))));
    }
    for h in &out {
        let why = if h.waiting { format!("{}: it did not come within the CI time limit of {}", h.why, words(limit)) } else { h.why.clone() };
        let p = members.iter().find(|p| p.number == h.number).expect("a hold names a batch member");
        guard::eject(state, hub, p, &why)?;
        state.shown.remove(&h.number);
        state.wait_since.remove(&h.number);
    }
    // A member left out of the batch keeps its label: the entry check holds it outside until what
    // it waits for is there, and the others go on.
    let mut tired: Vec<u64> = Vec::new();
    for h in &left {
        if let Some(p) = members.iter().find(|p| p.number == h.number) {
            if h.unread && unread::leave_once(state, p) {
                tired.push(h.number);
                continue;
            }
            tell(state, hub, p, &h.why);
        }
        state.wait_since.remove(&h.number);
    }
    // One that left the batch for what could not be read as often as allowed leaves the queue.
    for n in &tired {
        let why = format!("{}: this was not readable from GitHub {} times in a row, each time costing a test; push a commit or put the label on again once GitHub can be read", left.iter().find(|h| h.number == *n).map_or("", |h| h.why.as_str()), UNREAD_LEAVES_MAX);
        let p = members.iter().find(|p| p.number == *n).expect("a tired member came from this batch");
        guard::eject(state, hub, p, &why)?;
        state.shown.remove(n);
        state.wait_since.remove(n);
        state.unread_left.remove(n);
        state.unread_pending.remove(n);
    }
    let gone: Vec<u64> = out.iter().map(|h| h.number).chain(left.iter().map(|h| h.number)).collect();
    let kept: Vec<u64> = members.iter().map(|p| p.number).filter(|n| !gone.contains(n)).collect();
    Ok(Some(Gated::Changed(kept, gone)))
}

/// What the merge gate says of the members of a landing: they wait for something that comes by itself, or some
/// are out of it (ejected, or left out of the batch with their label) and the batch is called off by whoever lands
/// (`land::call_off_changed`): the first is the kept ones, the second the ones gone.
pub(super) enum Gated {
    Hold(Did),
    Changed(Vec<u64>, Vec<u64>),
}

/// Why a batch that goes ahead of the usual order may not go now, if it may not: GitHub refused to
/// move the base branch and the wait is not over, so nothing could land meanwhile. This is the one
/// place that answers it for whatever starts a batch ahead of the usual order (see
/// `order::interrupt`). What a pause, a freeze and a closed merge window stop is `freeze`'s: a pause
/// is decided before any of that is reached, and a freeze or a window leaves out of the candidates
/// the pull requests it holds back.
pub(super) fn may_start(state: &State, now: u64) -> Option<String> {
    state.refusal.as_ref().filter(|r| now < r.until).map(|r| format!("GitHub refuses to move the base branch: {}", r.why))
}

/// The members of a batch about to be built or landed, asked of GitHub by number at this moment
/// (never from the pass's listing, which can be minutes old): `(kept, changed and why)`. A member is
/// kept when GitHub still has it open, not a draft, at the commit it was chosen at (an empty head, from a
/// state written before heads were kept, is not compared, and it is kept with the head GitHub gives
/// now), with the queue's label and on the queue's base
/// branch. A member of a stack stands on its parent's branch, not on the queue's (`Stacks::members`
/// holds the one it was read on), and carries the label only when it was labelled itself: the ones queued
/// for the pull requests above them have none. What a stack stands on is asked in the same request: the
/// pull requests below a member, which a person may have closed, pointed elsewhere or pushed to (see
/// `stack::judge`). The hub answers with the facts and this is where they are judged. One request.
/// The asked hub's answer also corrects the listing it keeps.
pub(super) fn fresh_split(state: &State, hub: &mut dyn Hub, members: &[Pr]) -> Result<(Vec<Pr>, Vec<(u64, String)>), String> {
    let layout = hub.layout(&[])?;
    let (kept, mut changed) = fresh_members(state, hub, &layout, members)?;
    // What a member names with `Depends-On:` is read from the description the answer above has just put in
    // the listing: a line added after the pull request was listed is one it did not land with.
    let (kept, open) = without_open_dependencies(hub, &layout, kept)?;
    changed.extend(open);
    Ok((kept, changed))
}

/// The members of a batch asked of GitHub by number, as `fresh_split` judges them, without what they depend on:
/// a landing asks that of the merge gate (`merge_gate`), which says it as a wait, and then of `holds_of`.
pub(super) fn fresh_members(state: &State, hub: &mut dyn Hub, layout: &Layout, members: &[Pr]) -> Result<(Vec<Pr>, Vec<(u64, String)>), String> {
    let (queue_base, label) = (hub.base_branch(), hub.queue_label());
    let numbers: Vec<u64> = members.iter().map(|p| p.number).collect();
    let mut ask: BTreeSet<u64> = numbers.iter().copied().collect();
    for n in &numbers {
        ask.extend(layout.stacks.below(*n));
    }
    let now: BTreeMap<u64, Labelled> = hub.fresh(&ask.into_iter().collect::<Vec<_>>())?.into_iter().map(|f| (f.number, f)).collect();
    let own = stack::own_of(state, &label, &layout);
    let below = stack::judge(&layout.stacks, &own, &label, &numbers, &now);
    let (mut kept, mut changed) = (Vec::new(), Vec::new());
    for p in members {
        let n = p.number;
        let stacked = layout.stacks.members.get(&n);
        let expect = stack::Expect { base: stacked.map_or(queue_base.as_str(), |m| m.base_ref.as_str()), head: &p.head_sha, label: (stacked.is_none() || own.contains(&n)).then_some(label.as_str()) };
        let why = match (below.iter().find(|(k, _)| *k == n), now.get(&n)) {
            (_, None) => Some(format!("could not read #{n} on GitHub, so it is left out of this batch")),
            (Some((_, why)), Some(_)) => Some(why.clone()),
            (None, Some(f)) => stack::differs(f, &expect).map(|w| if stacked.is_some() { format!("its stack changed since the queue read it: #{n} {w}") } else { CHANGED.to_string() }),
        };
        match why {
            // An empty head is not compared: it is kept with the head GitHub gives now.
            None => kept.push(match now.get(&n) {
                Some(f) if p.head_sha.is_empty() => Pr { number: n, head_sha: f.head.clone() },
                _ => p.clone(),
            }),
            Some(why) => changed.push((n, why)),
        }
    }
    Ok((kept, changed))
}

/// `kept` without the members that name something open (or unread) with `Depends-On:`, and why they are out.
pub(super) fn without_open_dependencies(hub: &mut dyn Hub, layout: &Layout, mut kept: Vec<Pr>) -> Result<(Vec<Pr>, Vec<(u64, String)>), String> {
    let open = dependency_holds(hub, &kept, layout)?;
    kept.retain(|p| !open.iter().any(|(n, _)| *n == p.number));
    Ok((kept, open))
}

/// What a pull request that is not in a stack is told when GitHub says it is not what was listed.
const CHANGED: &str = "it changed on GitHub (a new commit, the label taken off, closed, a draft or moved to another base) after it was listed, so it is left out of this batch";

type Held = Vec<(u64, String)>;

/// Tell the held ones why, and those a freeze or a closed window will not let land, and return the
/// queued pull requests that are not held (the held ones too, and why each is stopped from landing).
/// A member of a stack that waits for the rest of it is held with the reason (`stack::waits`). What waits
/// and is not held is told what everyone waits for: a pause or a freeze read from a copy kept before, a base
/// known red or unanswered (and that the queue goes one at a time), a landing that waits (`Telling`).
/// A pull request that could not be rebased stays told why (the step puts it after the others); one whose rebase
/// GitHub gave no answer about is held until its wait is over.
pub(super) fn admit(state: &mut State, hub: &mut dyn Hub, tell: &mut Telling, rules: &Rules, now: u64, queued: Vec<Pr>, layout: &Layout, lim: &Limits) -> Result<(Vec<Pr>, Held, Stops), String> {
    let mut held = holds_of(hub, &queued, layout)?;
    held = stack::add_waits(held.clone(), stack::waits(layout, &queued, &held));
    let heads: BTreeMap<u64, &str> = queued.iter().map(|p| (p.number, p.head_sha.as_str())).collect();
    state.unrebased.retain(|n, u| heads.get(n) == Some(&u.head.as_str()));
    let unrebased: Held = state.unrebased.iter().filter(|(n, _)| !held.iter().any(|(h, _)| h == *n)).map(|(n, u)| (*n, u.told.clone())).collect();
    held.extend(state.unrebased.iter().filter(|(n, u)| u.until > now && !held.iter().any(|(h, _)| h == *n)).map(|(n, u)| (*n, u.told.clone())).collect::<Held>());
    // Red on the base as it is, at the commit they are at now: they wait for the base or themselves to change.
    for (n, why) in doubt::tried_held(state, &queued) {
        if !held.iter().any(|(m, _)| *m == n) {
            held.push((n, why));
        }
    }
    // Tested alone and the test said nothing: they wait out the time the count of their tests gives, or for a new commit.
    for (n, why) in stuck::held(state, &queued, now) {
        if !held.iter().any(|(m, _)| *m == n) {
            held.push((n, why));
        }
    }
    held.sort();
    let ready: Vec<Pr> = queued.iter().filter(|p| !held.iter().any(|(n, _)| *n == p.number)).cloned().collect();
    let stops = freeze::stops_for(hub, rules, &ready, now)?;
    let mut told: Held = held.iter().cloned().chain(stops.iter().map(|(n, s)| (*n, s.why().to_string()))).collect();
    told.extend(unrebased.into_iter().filter(|(n, _)| !held.iter().any(|(h, _)| h == n) && !stops.contains_key(n)));
    let notice: Vec<String> = state.doubt.notice().into_iter().chain(tell.landing.clone()).chain(tell.notice.clone()).collect();
    if !notice.is_empty() {
        let busy = state.in_hand_flight();
        let words = notice.join("; ");
        let said: BTreeSet<u64> = told.iter().map(|(n, _)| *n).collect();
        told.extend(queued.iter().filter(|p| !busy.contains(&p.number) && !said.contains(&p.number)).map(|p| (p.number, words.clone())));
    }
    let unread = order::unread(state, lim, layout);
    tell.spoke = true;
    announce(state, hub, &queued, &told, &unread);
    Ok((ready, held, stops))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_github_says_is_unsatisfied_holds_a_pull_request() {
        let h = |r: &str| hold(&Facts { review: r });
        assert_eq!(h("APPROVED"), None);
        assert_eq!(h(""), None);
        assert!(h("REVIEW_REQUIRED").unwrap().starts_with("review required"));
        assert!(h("CHANGES_REQUESTED").unwrap().starts_with("changes requested"));
        assert_eq!(h("SOMETHING_NEW"), None);
    }
}
