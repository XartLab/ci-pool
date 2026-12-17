//! Choosing the pull requests of the next batch, building it on the base or on the batch ahead of
//! it, and starting its test.
use super::shape::{Cand, EVERYTHING};
use super::speculate::Place;
use super::*;
use crate::scopes::Picture;

/// How many pull requests `pick` asks GitHub about in one pass, whatever is queued: the first
/// `PICK_FRONT` of a list, which are what the next batch is made of when they are ready, and
/// `PICK_ROTATE` more, taken from where the last pass stopped (wrapping round at the end), so that
/// none is left unasked for ever. A pass asks about `PICK_LOOK` pull requests of the ones nothing
/// stops and, when none of those can land, `PICK_LOOK` of the ones a freeze or a window holds
/// back: at most `2 * PICK_LOOK` questions, with ten queued or with ten thousand (the members of a
/// stack below one that is looked at come with it, and are asked about too). A green pull request
/// far back is found when the rotation reaches it, `PICK_ROTATE` pull requests a pass.
pub(crate) const PICK_FRONT: usize = 10;
pub(crate) const PICK_ROTATE: usize = 20;
#[cfg(test)]
pub(crate) const PICK_LOOK: usize = PICK_FRONT + PICK_ROTATE;

/// The pull requests of `list` (in the order they are taken: `order::sorted`, highest priority
/// first) that a pass asks about, and where the next pass goes on: the number of the last one of the
/// rotation, or 0 once the end of the list has been reached (the next pass starts after the front
/// again). A rotation whose last pull request is no longer in the list, or has moved up into the
/// front, starts after the front again. The front is `PICK_FRONT` or, when the batch to fill is larger (or
/// what pull requests touch decides who goes in), as many as it asks for.
fn window<'a>(list: &[&'a Pr], after: u64, front: usize) -> (Vec<&'a Pr>, u64) {
    let front = list.len().min(front);
    let rest = &list[front..];
    let start = rest.iter().position(|p| p.number == after).map_or(0, |i| i + 1);
    let rotation = &rest[start..rest.len().min(start + PICK_ROTATE)];
    let next = if start + rotation.len() >= rest.len() { 0 } else { rotation.last().map_or(0, |p| p.number) };
    let mut look = Vec::with_capacity(front + PICK_ROTATE);
    look.extend(list[..front].iter().chain(rotation).copied());
    (look, next)
}

/// What one pass has asked so far: whether the checks of a commit are green (once for each
/// commit), and the scopes of the pull requests it looks at (once for each pull request), so that
/// the cost of a pass is bounded by what it looks at and not by what is queued.
pub(super) struct Asked {
    checks: HashMap<String, bool>,
    scopes: crate::scopes::Picture,
    scoped: HashSet<u64>,
}
impl Asked {
    pub(super) fn new() -> Asked {
        Asked { checks: HashMap::new(), scopes: Default::default(), scoped: HashSet::new() }
    }
    pub(super) fn green(&mut self, hub: &mut dyn Hub, p: &Pr) -> Result<bool, String> {
        if let Some(g) = self.checks.get(&p.head_sha) {
            return Ok(*g);
        }
        let g = hub.checks(&p.head_sha)? == Verdict::Green;
        self.checks.insert(p.head_sha.clone(), g);
        Ok(g)
    }
    /// Whether the scopes let this pull request begin a batch (`scopes::may_join` of nothing): one waiting
    /// for the scopes CI uploads cannot, whatever its checks say. Learn its scopes first.
    pub(super) fn startable(&self, p: &Pr) -> bool {
        crate::scopes::next_pick(&self.scopes, &[], &[p]).is_some()
    }
    /// Learn the scopes of these pull requests, those not known yet only.
    pub(super) fn learn(&mut self, hub: &mut dyn Hub, prs: &[&Pr]) -> Result<(), String> {
        let new: Vec<Pr> = prs.iter().filter(|p| !self.scoped.contains(&p.number)).map(|p| (*p).clone()).collect();
        if !new.is_empty() {
            self.scopes.by_pr.extend(hub.scopes(&new)?.by_pr);
            self.scoped.extend(new.iter().map(|p| p.number));
        }
        Ok(())
    }
}

/// The pull requests that begin a batch with `p`, or none: `p` and the members of its stack below
/// it that have not landed (bottom first, `p` last), when every one is queued (`ready`), may share
/// a batch with what is in `batch` and with the ones before it by what they touch (`scopes::may_join`:
/// one waiting for the scopes CI uploads cannot, whatever its checks say) and has green checks of its
/// own. The scopes are asked first, so that one they keep out costs no question about its checks.
/// A pull request nothing stops (`stops`: a freeze or a closed window) does not begin a batch with a
/// member below it that something stops: the batch would be held back for that one. The one question
/// for `pick` and for `freeze::can_go_first`, so that a pull request that cannot begin a batch is
/// never taken for one that could land.
pub(super) fn unit_of(hub: &mut dyn Hub, asked: &mut Asked, ready: &[Pr], layout: &Layout, stops: &Stops, batch: &[Pr], p: &Pr) -> Result<Option<Vec<Pr>>, String> {
    let mut need: Vec<u64> = layout.stacks.below(p.number).into_iter().filter(|k| !batch.iter().any(|b| b.number == *k)).collect();
    need.push(p.number);
    let members: Vec<&Pr> = need.iter().filter_map(|n| ready.iter().find(|q| q.number == *n)).collect();
    if members.len() != need.len() || (!stops.contains_key(&p.number) && members.iter().any(|q| stops.contains_key(&q.number))) {
        return Ok(None);
    }
    asked.learn(hub, &members)?;
    let scopes_of = |asked: &Asked, n: u64| asked.scopes.by_pr.get(&n).cloned().unwrap_or_default();
    let mut have: Vec<crate::scopes::PrScopes> = batch.iter().map(|b| scopes_of(asked, b.number)).collect();
    let mut unit: Vec<Pr> = Vec::new();
    for q in members {
        let mine = scopes_of(asked, q.number);
        if !crate::scopes::may_join(&have.iter().collect::<Vec<_>>(), &mine) || !asked.green(hub, q)? {
            return Ok(None);
        }
        have.push(mine);
        unit.push(q.clone());
    }
    Ok(Some(unit))
}

/// What `pick` found.
pub(super) enum Picked {
    /// Nothing that may start now.
    Nothing,
    /// Fewer are ready than the batch should hold, and the wait for more is not over.
    Filling { have: Vec<u64>, want: usize, left: u64 },
    /// The members of the next batch; `part` when they are a part of a failed batch: its place
    /// in `state.pending` and what it holds.
    Batch { prs: Vec<Pr>, part: Option<(usize, Part)>, shapes: BTreeMap<u64, Shape> },
}

/// Whether the settings ask what a pull request touches before it is placed.
fn wants_shapes(plan: &Plan) -> bool {
    plan.group || plan.independent() || !plan.caps.is_empty() || plan.default_cap > 0 || plan.skip_intermediate
}

/// Where the next pass looks, when this one found nothing (a batch that starts changes the queue, so the
/// rotation goes on only while nothing was found): `next` is where the window of the list asked about went
/// on to, `free_next` where that of the ones nothing stops did.
fn rotate(state: &mut State, can_land: bool, stops: &Stops, next: u64, free_next: u64, found: bool) {
    if can_land {
        if !found {
            state.look_after = if stops.is_empty() { next } else { free_next };
        }
    } else {
        state.held_look_after = next;
        state.look_after = free_next;
    }
}

/// Whether any of these pull requests, which nothing stops, may begin a batch. With nothing stopped every pull
/// request may land, and the question is not asked.
fn any_can_land(hub: &mut dyn Hub, asked: &mut Asked, ready: &[Pr], layout: &Layout, stops: &Stops, free: &[&Pr]) -> Result<bool, String> {
    if stops.is_empty() {
        return Ok(true);
    }
    asked.learn(hub, free)?;
    for p in free {
        if unit_of(hub, asked, ready, layout, stops, &[], p)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The pull requests of the next batch: the front part of an earlier split whose members are still
/// ready and green, else the first ready ones (`ready` is in the order they are taken: highest priority
/// first), as many as the size asks for, grouped by what they touch when the settings say so. A batch that
/// is not full waits for more up to the time allowed. Pull requests a freeze or a closed merge window holds
/// back (`stops`) are tested ahead only when nothing else can land: a batch of ones that can land goes first,
/// and a part that is all held back waits behind it. A member of a stack comes with the members below it that
/// have not landed, bottom first, or not at all. What is asked of GitHub in one pass is bounded (`PICK_LOOK`
/// or what the batch holds), whatever is queued.
#[allow(clippy::too_many_arguments)]
pub(super) fn pick(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, ready: &[Pr], stops: &Stops, layout: &Layout) -> Result<Picked, String> {
    let plan = &lim.plan;
    let mut asked = Asked::new();
    // How many it looks at first: the batch to fill, or more where what they touch decides who goes in.
    let front = if wants_shapes(plan) { 64usize.max(lim.batch_max) } else { lim.batch_max }.max(PICK_FRONT);
    let free: Vec<&Pr> = ready.iter().filter(|p| !stops.contains_key(&p.number)).collect();
    let (free_window, free_next) = window(&free, state.look_after, front);
    let can_land = any_can_land(hub, &mut asked, ready, layout, stops, &free_window)?;
    // A part waits for the batches ahead of it: in a serial queue for every batch under test, else
    // for the parts of its own split that are; one tested on top of the others does not wait. One that is
    // all held back waits behind a batch that can land. One whose members are all gone or no longer green
    // is dropped.
    let serial = !plan.independent();
    let mut at = 0;
    while at < state.pending.len() {
        let want = state.pending[at].clone();
        let waits = !want.stacked && if serial { state.in_flight() > 0 } else { !want.from.is_empty() && state.builds().any(|b| b.from == want.from) };
        if waits {
            if serial {
                return Ok(Picked::Nothing);
            }
            at += 1;
            continue;
        }
        if can_land && want.prs.iter().all(|n| stops.contains_key(n)) {
            at += 1;
            continue;
        }
        let (go, wait): (Vec<u64>, Vec<u64>) = want.prs.iter().partition(|n| !can_land || !stops.contains_key(*n));
        // A member that got a new commit meanwhile comes back through the front door, once its own checks are green again.
        let mut batch: Vec<Pr> = Vec::new();
        for p in go.iter().filter_map(|n| ready.iter().find(|p| p.number == *n)) {
            if asked.green(hub, p)? {
                batch.push(p.clone());
            }
        }
        // A half split off under a larger `batch_max` keeps to the one in force; the rest come back
        // through the front door. A stack is not cut: what it stands on comes with it.
        batch.truncate(lim.batch_max.max(1));
        let batch = stack::complete(batch, layout);
        if !wait.is_empty() {
            state.pending[at].prs = go;
            state.pending.push_back(Part { prs: wait, drop_after: Vec::new(), ..want.clone() });
        }
        if !batch.is_empty() {
            let shapes = if wants_shapes(plan) { hub.shape(&batch)? } else { BTreeMap::new() };
            let want = state.pending[at].clone();
            return Ok(Picked::Batch { prs: batch, part: Some((at, want)), shapes });
        }
        // Nothing of the part is left to test: it never passes, so the split cannot vouch for what it set aside.
        state.pending.remove(at);
    }
    // No new batch while a split runs in a serial queue: what it sends back would sit under the batch.
    if serial && state.builds().any(|b| b.round > 0) {
        return Ok(Picked::Nothing);
    }
    // With no split left to test, the batches that failed earlier are no one's parents any more.
    if state.pending.is_empty() && !state.builds().any(|b| b.round > 0) {
        state.trail.clear();
    }
    // Where other batches go on, what a split holds back or has set aside is not taken into a new one.
    // The ones a last round of a split leaves out wait for their ejection, so they are not tested either.
    let settled = state.pending.iter().flat_map(|p| p.drop_after.iter()).chain(state.builds().flat_map(|b| b.drop_after.iter()));
    let held_back: Vec<u64> = state.pending.iter().flat_map(|p| p.prs.iter()).chain(state.aside().iter()).chain(settled).copied().collect();
    let running = state.in_flight();
    let free_places = speculate::checks(plan, running).saturating_sub(running).max(1);
    let want = sizing::size(plan, lim.batch_max, &state.recent, ready.iter().filter(|p| !held_back.contains(&p.number)).count(), free_places);
    // The ones nothing stops, or (when none of those can land) the ones that are held back, tested ahead.
    let list: Vec<&Pr> = ready.iter().filter(|p| can_land != stops.contains_key(&p.number) && !held_back.contains(&p.number)).collect();
    let (look, next) = window(&list, if can_land { state.look_after } else { state.held_look_after }, front.max(want));
    // What scopes say about who may share a batch (`scopes::next_pick`), for every pull request looked at
    // (the hub reads each head commit's once); nothing declared, nothing said.
    // One that waits for the scopes CI uploads cannot begin a batch, so no question about its checks is spent
    // on it; it is looked at again by the next batch, and at once when its scopes are known.
    asked.learn(hub, &look)?;
    let look_prs: Vec<Pr> = look.iter().filter(|p| asked.startable(p)).map(|p| (*p).clone()).collect();
    let pic: Picture = asked.scopes.clone();
    let scoped = !pic.by_pr.is_empty();
    let mut cands: Vec<Pr> = Vec::new();
    for p in &look_prs {
        if asked.green(hub, p)? {
            cands.push(p.clone());
        }
    }
    let mut shapes = if (wants_shapes(plan) || scoped) && !cands.is_empty() { hub.shape(&cands)? } else { BTreeMap::new() };
    rank_by_priority(lim, layout, ready, &mut shapes);
    // One whose scopes are still to be uploaded waits for them, and nothing waits behind it for that.
    cands.retain(|p| pic.by_pr.get(&p.number).is_none_or(|s| s.waiting.is_none()));
    let shape_of = |n: u64| shapes.get(&n).cloned().unwrap_or_default();
    // A scope that has no place for another batch holds the pull requests that touch it back, and
    // the ones after them that touch it: nobody is taken ahead of one that waits for a place.
    let (mut reserved, flight): (BTreeSet<String>, Vec<&Build>) = (BTreeSet::new(), state.builds().collect());
    cands.retain(|p| {
        let names = shape_of(p.number).names();
        if names.iter().any(|n| reserved.contains(n) || reserved.contains(EVERYTHING)) {
            return false;
        }
        let room = shape::has_room(plan, &names, &flight);
        if !room {
            reserved.extend(names);
        }
        room
    });
    keep_whole_stacks(hub, &mut asked, ready, layout, stops, &mut cands)?;
    let all: Vec<Cand> = cands.iter().map(|p| Cand { number: p.number, shape: shape_of(p.number) }).collect();
    let mut chosen = if plan.group { shape::choose(&all, want, true) } else { by_scope(&pic, &cands, want) };
    // A barrier is tested with other barriers only; the rest wait their turn behind it.
    if let Some(first) = chosen.first() {
        let barrier = shape_of(*first).barrier;
        chosen.retain(|n| shape_of(*n).barrier == barrier);
    }
    // A member of a stack comes with the members below it that have not landed, bottom first, or not at all.
    if chosen.iter().any(|n| !layout.stacks.below(*n).is_empty()) {
        let mut batch: Vec<Pr> = Vec::new();
        for p in chosen.iter().filter_map(|n| cands.iter().find(|p| p.number == *n)) {
            if batch.iter().any(|b| b.number == p.number) {
                continue;
            }
            let Some(unit) = unit_of(hub, &mut asked, ready, layout, stops, &batch, p)? else { continue };
            let room = want.max(1).saturating_sub(batch.len());
            if unit.len() <= room {
                batch.extend(unit);
            } else if batch.is_empty() {
                batch.extend(unit.into_iter().take(want.max(1)));
            }
        }
        let fresh: Vec<Pr> = batch.iter().filter(|b| !cands.iter().any(|c| c.number == b.number)).cloned().collect();
        cands.extend(fresh);
        chosen = batch.iter().map(|p| p.number).collect();
    }
    if chosen.is_empty() {
        state.forming = None;
        rotate(state, can_land, stops, next, free_next, false);
        return Ok(Picked::Nothing);
    }
    rotate(state, can_land, stops, next, free_next, true);
    if plan.wait_secs > 0 && chosen.len() < want {
        let since = *state.forming.get_or_insert(now);
        let waited = now.saturating_sub(since);
        if waited < plan.wait_secs {
            return Ok(Picked::Filling { have: chosen, want, left: plan.wait_secs - waited });
        }
    }
    state.forming = None;
    let prs: Vec<Pr> = chosen.iter().filter_map(|n| cands.iter().find(|p| p.number == *n).cloned()).collect();
    Ok(Picked::Batch { prs, part: None, shapes })
}

/// What a pull request touches decides who is close to whom, never who goes before a higher priority:
/// the rank the priority rules give it (`order::ranks`) is what `shape::choose` keeps to. The ranks are those of
/// every ready pull request, so one a stack stands on keeps the priority of what is above it while that waits for its checks.
fn rank_by_priority(lim: &Limits, layout: &Layout, ready: &[Pr], shapes: &mut BTreeMap<u64, Shape>) {
    let by_priority = order::ranks(lim, layout, ready);
    for (n, shape) in shapes.iter_mut() {
        shape.rank = by_priority.get(n).map_or(0, |r| r.value);
    }
}

/// A member of a stack whose parent is still under test (or is not ready) cannot begin a batch yet, and does not
/// keep the pull requests behind it from beginning theirs: it is looked at again when the parent has landed.
fn keep_whole_stacks(hub: &mut dyn Hub, asked: &mut Asked, ready: &[Pr], layout: &Layout, stops: &Stops, cands: &mut Vec<Pr>) -> Result<(), String> {
    let mut whole: Vec<u64> = Vec::new();
    for p in cands.iter().filter(|p| !layout.stacks.below(p.number).is_empty()) {
        if unit_of(hub, asked, ready, layout, stops, &[], p)?.is_some() {
            whole.push(p.number);
        }
    }
    cands.retain(|p| layout.stacks.below(p.number).is_empty() || whole.contains(&p.number));
    Ok(())
}

/// The pull requests of a batch filled the way scopes ask: the oldest, then each time the one closest
/// in scope to what is in it, a barrier only with barriers (`scopes::next_pick`). With no scope
/// declared it is the oldest `want`, as it always was.
fn by_scope(pic: &Picture, cands: &[Pr], want: usize) -> Vec<u64> {
    let mut batch: Vec<Pr> = Vec::new();
    let mut rest: Vec<&Pr> = cands.iter().collect();
    while batch.len() < want {
        let Some(i) = crate::scopes::next_pick(pic, &batch, &rest) else { break };
        batch.push(rest.remove(i).clone());
    }
    batch.iter().map(|p| p.number).collect()
}

/// Build the batch on the base, or on the batch ahead of it. The pull requests that did not merge
/// are taken out, or told to wait. Then land it without a test when the content is already known,
/// else start its test on a test branch of its own.
#[allow(clippy::too_many_arguments)]
pub(super) fn start(state: &mut State, hub: &mut dyn Hub, lim: &Limits, now: u64, batch: Vec<Pr>, part: Option<(usize, Part)>, shapes: &BTreeMap<u64, Shape>, queued: &[Pr], stops: &Stops) -> Result<Did, String> {
    // A pause made since the step began is looked for again before anything is written on the
    // repository (a local read, so it comes first), and once more before the test branch is pushed.
    if let Some(why) = freeze::paused_now(hub) {
        return Ok(Did::Paused(why));
    }
    // The batch was chosen from the pass's listing, which can be minutes old: a member that got a new
    // commit, lost the label, was closed or became a draft since is not built in, nor is one whose stack
    // a person changed below it (closed, pointed elsewhere, a new commit): told why, and read again by the
    // next step.
    let (kept, changed) = gate::fresh_split(state, hub, &batch)?;
    for (n, why) in &changed {
        if let Some(p) = batch.iter().find(|p| p.number == *n) {
            gate::tell(state, hub, p, why);
        }
    }
    let batch = kept;
    if batch.is_empty() {
        if let Some((at, _)) = &part {
            state.pending.remove(*at);
        }
        return Ok(Did::Held(changed));
    }
    let base_sha = hub.base_sha()?;
    let names: BTreeSet<String> = batch.iter().flat_map(|p| shapes.get(&p.number).map(Shape::names).unwrap_or_default()).collect();
    // A part tested stacked goes on top of the part of the same split before it, whatever the mode.
    let before = part.as_ref().map(|(_, p)| p).filter(|p| p.stacked).and_then(|p| state.builds().filter(|b| b.from == p.from).last());
    let place = before.map_or_else(|| speculate::place(&lim.plan, state, &names), |b| Place::On(b.tip.clone()));
    let on = match place {
        Place::Wait => return Ok(Did::Waiting(state.flight_prs())),
        Place::Base => base_sha.clone(),
        Place::On(tip) => tip,
    };
    // A batch stacked on another lands with it, on the base the lane was built on: when something that may
    // share files with it reached the base since, that lane was tested without it, so it waits for the lane.
    if lim.plan.independent() && on != base_sha {
        let scopes: Vec<String> = names.iter().cloned().collect();
        if state.root_of(&on).is_some_and(|root| state.stale(&scopes, &root.base_sha, &base_sha).is_some()) {
            return Ok(Did::Waiting(state.flight_prs()));
        }
    }
    let (mut tip, mut merged) = hub.build(&on, &batch)?;
    let (mut rebased, mut out) = (hub.rebased(), hub.left_out());
    // A pull request rebased onto the base was merged at its new head: that head is what a later
    // commit to it is compared with, and what may be landed as it is.
    let at_head = |batch: Vec<Pr>, rebased: &[(u64, Rebase)]| -> Vec<Pr> {
        batch.into_iter().map(|p| match rebased.iter().find(|(n, _)| *n == p.number) {
            Some((_, Rebase::Head(head))) => Pr { head_sha: head.clone(), ..p },
            _ => p,
        }).collect()
    };
    let mut batch = at_head(batch, &rebased);
    // A member of a stack that merged although one below it did not has the other's changes in
    // with its own: build again with only what is whole.
    let whole: Vec<Pr> = stack::complete(batch.iter().filter(|p| merged.contains(&p.number)).cloned().collect(), &hub.layout(&[])?);
    if whole.len() != merged.len() {
        (tip, merged) = hub.build(&on, &whole)?;
        let (again, left) = (hub.rebased(), hub.left_out());
        batch = at_head(batch, &again);
        rebased.retain(|(n, _)| !again.iter().any(|(m, _)| m == n));
        rebased.extend(again);
        out.extend(left);
    }
    leave_out(state, hub, (&base_sha, now), &batch, &merged, (&rebased, &out))?;
    for n in &merged {
        state.unrebased.remove(n);
    }
    // A member that left, was not green or did not merge never passes as part of this part: the split
    // then does not test what it was cut from, and `Inference` sees it by the part never landing whole.
    let kept_part = part.as_ref().map(|(_, p)| p.clone());
    if let Some((at, _)) = &part {
        state.pending.remove(*at);
    }
    if merged.is_empty() {
        return Ok(Did::Idle);
    }
    let tip_tree = hub.tree(&tip)?;
    let heads = merged.iter().filter_map(|n| batch.iter().find(|p| p.number == *n).map(|p| p.head_sha.clone())).collect();
    let p = part.map(|(_, p)| p).unwrap_or_else(|| Part::of(Vec::new()));
    // A landing by merge that waits is recorded in the step that finds the base at it: a batch built on a base
    // that is not the one it was made on may be built on it, and counts it (`seen`).
    let landing = u64::from(state.prepared.as_ref().is_some_and(|p| p.base != base_sha));
    let b = Build { base_sha: on.clone(), tip, prs: merged.clone(), heads, started: now, tree: tip_tree, slot: state.free_slot(), round: p.round, from: p.from, suspects: p.suspects, scopes: members_touch(&merged, shapes), by_scope: members_by_scope(&merged, shapes), drop_after: p.drop_after, seen: state.doubt.seq + landing, started_under: state.prepared.as_ref().map(|p| p.merge.clone()), ..Build::default() };
    // Only a batch that stands on the base can land without a test: one built on another is not
    // the content of any pull request's own checks, and landing it would land what is under it.
    if lim.skip_identical && on == base_sha && freeze::none_held(stops, &merged) {
        if let Some(d) = land::untested(state, hub, lim, now, &b, &batch, queued)? {
            return Ok(d);
        }
    }
    let meta = crate::scopes::Meta::of(&merged, &hub.scopes(&batch)?.by_pr, &base_sha, &state.trail);
    // The second look comes before anything is published, so that nothing is published for a test that does
    // not start: the part the batch was cut from goes back where it was.
    if let Some(why) = freeze::paused_now(hub) {
        if let Some(p) = kept_part {
            state.pending.push_front(p);
        }
        return Ok(Did::Paused(why));
    }
    hub.publish(&b.tip, &meta);
    if let Err(e) = hub.start_test(&b.tip, b.slot) {
        // Nothing is under test, so no step will see this batch end: its note is owed a removal now.
        hub.ended(&b.tip);
        return Err(e);
    }
    state.add(b);
    state.yielded.retain(|n| !merged.contains(n));
    state.ahead_failed.retain(|n| !merged.contains(n));
    Ok(Did::Started(merged))
}

/// What a batch touches: what all its members touch, as built (a stack brings members the choice did not
/// name). One of them that says nothing (no scope known, or none uploaded) makes the batch say nothing, which
/// the queue reads as touching what it cannot tell (`stale::may_overlap`): the names of the others are never
/// all of what the batch touches.
pub(super) fn members_touch(merged: &[u64], shapes: &BTreeMap<u64, Shape>) -> Vec<String> {
    let mut out = BTreeSet::new();
    for n in merged {
        let names = shapes.get(n).map(Shape::names).unwrap_or_default();
        if names.is_empty() {
            return Vec::new();
        }
        out.extend(names);
    }
    out.into_iter().collect()
}

/// For each scope the members of a batch are in, which of them touch it, in batch order. A member whose
/// scopes are not known is in none.
pub(super) fn members_by_scope(merged: &[u64], shapes: &BTreeMap<u64, Shape>) -> BTreeMap<String, Vec<u64>> {
    let mut out: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for n in merged {
        for name in shapes.get(n).map(Shape::names).unwrap_or_default() {
            out.entry(name).or_default().push(*n);
        }
    }
    out
}

/// Deal with the members `build` could not merge. One the hub said was not rebased is held with
/// the reason (`not_rebased`); one it left out to leave the queue (`Hub::left_out`) is taken out, and
/// what stands on it in a stack with it.
fn leave_out(state: &mut State, hub: &mut dyn Hub, (base_sha, now): (&str, u64), batch: &[Pr], merged: &[u64], (rebased, out): (&[(u64, Rebase)], &[(u64, String)])) -> Result<(), String> {
    // Asked for all of them before any is changed, so a failed call leaves the queue as it was.
    let mut left_out = Vec::new();
    for p in batch.iter().filter(|p| !merged.contains(&p.number)) {
        let not = rebased.iter().find(|(n, r)| *n == p.number && !matches!(r, Rebase::Head(_))).map(|(_, r)| r);
        let leaves = out.iter().find(|(n, _)| *n == p.number).map(|(_, why)| why);
        let with_base = match (not, leaves) {
            (None, None) => hub.conflicts_with_base(base_sha, p)?,
            _ => true,
        };
        left_out.push((p, with_base, not, leaves));
    }
    let layout = hub.layout(&[])?;
    let mut gone: Vec<u64> = Vec::new();
    for (p, with_base, not, leaves) in left_out {
        if gone.contains(&p.number) {
            continue;
        }
        let why = match (leaves, not) {
            (Some(why), _) => Some(why.clone()),
            (None, Some(r)) => not_rebased(state, hub, p, r, now),
            (None, None) => with_base.then(|| "merge conflict with the base branch".to_string()),
        };
        if let Some(why) = why {
            if state.telling.charge(p.number) {
                stack::eject(state, hub, p.number, &why)?;
            }
            gone.extend(layout.stacks.above(p.number));
        } else if not.is_none() {
            // It conflicts only with a pull request ahead of it in this batch: it keeps its place
            // and is built again once that one has landed or left.
            super::tell(state, hub, p, "conflicts with a pull request ahead of it in the queue: waiting for that one to land or leave");
        }
    }
    // What the members above them need is paid now, or by the next step when this fails.
    if !gone.is_empty() {
        stack::finish_now(state, hub, now);
    }
    Ok(())
}

/// A member that was not rebased stays queued, told why, and is tried again after the others
/// (`gate::admit`). GitHub's refusal at one head counts, and the `REBASE_TRIES`-th takes it out with
/// a sentence that says so; no answer from GitHub does not count and waits (`REBASE_BACKOFF`).
///
/// Some(why): it leaves the queue now (the caller takes it out, with what stands on it).
fn not_rebased(state: &mut State, hub: &mut dyn Hub, p: &Pr, r: &Rebase, now: u64) -> Option<String> {
    let (tries, waits) = state.unrebased.get(&p.number).filter(|u| u.head == p.head_sha).map_or((0, 0), |u| (u.tries, u.waits));
    let u = match r {
        Rebase::Head(_) => return None,
        Rebase::Refused(why) if tries + 1 >= REBASE_TRIES => {
            state.unrebased.remove(&p.number);
            return Some(format!("{why}; tried {} times, so it leaves the queue until that is fixed", tries + 1));
        }
        Rebase::Refused(why) => {
            let told = format!("{why}; tried {} of {REBASE_TRIES} times, it is tried again after the others", tries + 1);
            Unrebased { head: p.head_sha.clone(), tries: tries + 1, told, waits: 0, until: 0 }
        }
        Rebase::Later(why) => {
            let wait = REBASE_BACKOFF.wait(waits + 1);
            let counted = if tries > 0 { format!(" (tried {tries} of {REBASE_TRIES} times)") } else { String::new() };
            let told = format!("{why}; that is not a try{counted}, it is tried again after the others in {wait}s");
            Unrebased { head: p.head_sha.clone(), tries, told, waits: waits + 1, until: now + wait }
        }
    };
    gate::tell(state, hub, p, &u.told);
    state.unrebased.insert(p.number, u);
    None
}
