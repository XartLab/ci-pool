//! Several batches under test at once: how many may be, which one a new batch is built on, and
//! which one lands or is resolved next. The state's own bookkeeping of the batches in test is
//! here too. Pure: the readings of CI come in as values.
use super::shape::EVERYTHING;
use super::*;

impl State {
    /// Every batch under test, in the order they were started.
    pub fn builds(&self) -> impl Iterator<Item = &Build> {
        self.cur.iter().chain(self.spec.iter())
    }

    /// How many batches are under test.
    pub fn in_flight(&self) -> usize {
        self.cur.is_some() as usize + self.spec.len()
    }

    /// The members of every batch under test.
    pub fn flight_prs(&self) -> Vec<u64> {
        self.builds().flat_map(|b| b.prs.iter().copied()).collect()
    }

    /// Every pull request the queue has in hand: in a batch under test, in a landing by merge that is
    /// half done, waiting in a part of a split, set aside by one or left out by its last round. What
    /// the reader of the repository is told, so that a listing that lacks one of them is held.
    pub fn in_hand(&self) -> Vec<u64> {
        let mut v: Vec<u64> = self.flight_prs();
        v.extend(self.prepared.iter().flat_map(|p| p.chain.iter().flat_map(|b| b.prs.iter().copied())));
        v.extend(self.pending.iter().flat_map(|p| p.prs.iter().chain(p.drop_after.iter()).copied()));
        v.extend(self.builds().flat_map(|b| b.drop_after.iter().copied()));
        v.extend(self.aside());
        v.sort_unstable();
        v.dedup();
        v
    }

    /// The pull requests that are being worked on and so are not "waiting": the members of batches under test
    /// and of a landing by merge that waits for the base to move to it.
    pub fn in_hand_flight(&self) -> Vec<u64> {
        let mut v = self.flight_prs();
        v.extend(self.prepared.iter().flat_map(|p| p.chain.iter().flat_map(|b| b.prs.iter().copied())));
        v
    }

    /// The tips of the batches a landing by merge that waits is made of, and of those built on them: nothing
    /// of them is read or built on while the landing waits (it is the landing's, and moves them all).
    pub fn landing_stack(&self) -> Vec<String> {
        let Some(root) = self.prepared.as_ref().and_then(|p| p.chain.first()) else { return Vec::new() };
        std::iter::once(root.tip.clone()).chain(self.above(&root.tip).into_iter().map(|b| b.tip)).collect()
    }

    /// The batch under test that holds every one of these pull requests.
    pub fn build_with(&self, prs: &[u64]) -> Option<&Build> {
        self.builds().find(|b| !prs.is_empty() && prs.iter().all(|p| b.prs.contains(p)))
    }

    /// The batch under test that is exactly these pull requests.
    pub fn build_of(&self, prs: &[u64]) -> Option<&Build> {
        self.builds().find(|b| b.prs == prs)
    }

    pub(super) fn add(&mut self, b: Build) {
        if self.cur.is_none() {
            self.cur = Some(b);
        } else {
            self.spec.push(b);
        }
    }

    /// Take a batch out of those under test; the next one in line becomes `cur`.
    pub(super) fn take(&mut self, tip: &str) -> Option<Build> {
        if self.cur.as_ref().is_some_and(|b| b.tip == tip) {
            let b = self.cur.take();
            self.cur = (!self.spec.is_empty()).then(|| self.spec.remove(0));
            return b;
        }
        let i = self.spec.iter().position(|b| b.tip == tip)?;
        Some(self.spec.remove(i))
    }

    pub(super) fn update(&mut self, tip: &str, f: impl FnOnce(&mut Build)) {
        if let Some(b) = self.cur.iter_mut().chain(self.spec.iter_mut()).find(|b| b.tip == tip) {
            f(b);
        }
    }

    /// The batches built on this one, directly or on those built on it, in the order they started.
    pub fn above(&self, tip: &str) -> Vec<Build> {
        let mut tips = vec![tip.to_string()];
        let mut out = Vec::new();
        for b in self.builds() {
            if tips.contains(&b.base_sha) {
                tips.push(b.tip.clone());
                out.push(b.clone());
            }
        }
        out
    }

    /// Nothing is built on a batch ahead of it: it stands on the base, and may land.
    pub fn is_root(&self, b: &Build) -> bool {
        !self.builds().any(|o| o.tip == b.base_sha)
    }

    /// The free test branch of lowest number.
    pub fn free_slot(&self) -> usize {
        (0..).find(|s| !self.builds().any(|b| b.slot == *s) && self.doubt.probe.as_ref().is_none_or(|p| p.slot != *s)).unwrap_or(0)
    }
}

/// How many batches may be under test now, with `running` already so: `max_parallel_checks`, or
/// fewer when the pool says it has fewer runners free (one runner for each batch).
pub fn checks(plan: &Plan, running: usize) -> usize {
    let max = plan.parallel.clamp(1, 128);
    match (plan.follow_pool, plan.pool_free) {
        (true, Some(free)) => (running + free).clamp(1, max),
        _ => max,
    }
}

/// Where a new batch that touches `names` is built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// On the base branch itself.
    Base,
    /// On top of the batch with this tip, which it lands behind.
    On(String),
    /// Not yet: it would have to stand behind more than one batch, or behind everything.
    Wait,
}

fn overlap(a: &[String], b: &BTreeSet<String>) -> bool {
    a.iter().any(|x| x == EVERYTHING) || b.contains(EVERYTHING) || a.iter().any(|x| b.contains(x))
}

/// Which batch a new one that touches `names` stands on, by the mode: serial puts it behind the
/// last batch in test; isolated on the base; parallel behind the one batch whose scopes it shares,
/// on the base when it shares none, and later when it shares those of several lanes.
pub fn place(plan: &Plan, state: &State, names: &BTreeSet<String>) -> Place {
    match place_by_mode(plan, state, names) {
        // Not on what a landing that waits is about to move under it: it would be built again after.
        Place::On(tip) if state.landing_stack().contains(&tip) => Place::Wait,
        p => p,
    }
}

fn place_by_mode(plan: &Plan, state: &State, names: &BTreeSet<String>) -> Place {
    use queue_settings::Mode;
    let last = state.builds().last();
    match plan.mode {
        Mode::Serial => last.map_or(Place::Base, |b| Place::On(b.tip.clone())),
        Mode::Isolated => Place::Base,
        Mode::Parallel => {
            if names.contains(EVERYTHING) {
                return if state.in_flight() == 0 { Place::Base } else { Place::Wait };
            }
            let hits: Vec<&Build> = state.builds().filter(|b| overlap(&b.scopes, names)).collect();
            // One that is under another hit is already behind it: only the lanes' last batches count.
            let lanes: Vec<&&Build> = hits.iter().filter(|h| !hits.iter().any(|o| o.tip != h.tip && state.above(&h.tip).iter().any(|a| a.tip == o.tip))).collect();
            match lanes.as_slice() {
                [] => Place::Base,
                [one] => Place::On(one.tip.clone()),
                _ => Place::Wait,
            }
        }
    }
}

/// What CI said about one batch under test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    Green,
    Red,
    /// Not finished, or being run again.
    Wait,
}

/// A batch under test as the decision sees it.
#[derive(Clone, Debug)]
pub struct View {
    /// Stands on the base: may land.
    pub root: bool,
    pub reading: Reading,
    pub scopes: Vec<String>,
    /// The batch it is built on (its tip), if one is in test.
    pub on: Option<usize>,
}

/// What to do next with the batches under test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Land the batch of this index, with every batch under it.
    Land(usize),
    /// The batch of this index failed on the base: cut it or take it out.
    Resolve(usize),
    Wait,
}

/// The batches stacked on the batch of index `i`, in order.
fn chain(views: &[View], i: usize) -> Vec<usize> {
    let mut out = vec![i];
    for (j, v) in views.iter().enumerate().skip(i + 1) {
        if v.on.is_some_and(|p| out.contains(&p)) {
            out.push(j);
        }
    }
    out
}

/// The batches that land with the batch of index `k`: the ones it stands on, from the one on the base, and
/// itself. A batch that stands on the same one as `k` does not land with it, so it covers nothing.
fn path_to(views: &[View], k: usize) -> Vec<usize> {
    let mut out = vec![k];
    while let Some(p) = views[*out.last().unwrap_or(&k)].on {
        out.push(p);
    }
    out.reverse();
    out
}

/// With `skip_intermediate_results`: the last batch of the chain from `root` that may land together
/// with all those under it. Each of those has passed, or is covered by the passes between it and the
/// one that lands (those that land with it, no others):
/// - one still being tested is covered by any pass above it when it touches no scope, else by passes
///   that between them name every scope it touches (`*` names all);
/// - one that failed is covered only by passes that name every scope it touches. A failed batch with
///   no scope is never covered: nothing says which of the passes tested what failed in it, so it is red.
///
/// Only the batches that land together count: the ones the passing batch stands on and itself (`path_to`).
/// A batch built on the same one as the passing batch is not part of what lands, so a pass of it covers
/// nothing of what failed below, and a batch beside the landing one is neither asked to have passed.
fn land_through(views: &[View], root: usize) -> Option<usize> {
    let c = chain(views, root);
    c.iter().skip(1).rev().filter(|k| views[**k].reading == Reading::Green).find_map(|k| {
        let path = path_to(views, *k);
        let covered = |at: usize| {
            let above: Vec<&View> = path[at + 1..].iter().map(|i| &views[*i]).filter(|v| v.reading == Reading::Green).collect();
            let mine = &views[path[at]];
            let named = !mine.scopes.is_empty() && mine.scopes.iter().all(|s| above.iter().any(|v| v.scopes.iter().any(|x| x == s || x == EVERYTHING)));
            !above.is_empty() && if mine.reading == Reading::Red { named } else { mine.scopes.is_empty() || named }
        };
        (0..path.len() - 1).all(|at| views[path[at]].reading == Reading::Green || covered(at)).then_some(*k)
    })
}

/// Which batch lands or is resolved next, if any. A batch lands when it has passed and stands on
/// the base; it is resolved when it failed there. A failure of a batch that stands on another says
/// nothing yet: it may be the other's. With `skip_intermediate`, a pass above may land the batches
/// under it, and a failure under a batch that has not finished waits for it.
pub fn decide(views: &[View], skip_intermediate: bool) -> Decision {
    for (i, v) in views.iter().enumerate().filter(|(_, v)| v.root) {
        if skip_intermediate {
            if let Some(k) = land_through(views, i) {
                return Decision::Land(k);
            }
        }
        match v.reading {
            Reading::Green => return Decision::Land(i),
            Reading::Red => {
                let unfinished = skip_intermediate && chain(views, i).iter().skip(1).any(|j| views[*j].reading == Reading::Wait);
                if !unfinished {
                    return Decision::Resolve(i);
                }
            }
            Reading::Wait => {}
        }
    }
    Decision::Wait
}

#[cfg(test)]
mod tests {
    use super::*;
    use queue_settings::Mode;

    fn v(root: bool, reading: Reading, scopes: &[&str], on: Option<usize>) -> View {
        View { root, reading, scopes: scopes.iter().map(|s| s.to_string()).collect(), on }
    }
    fn b(tip: &str, on: &str, scopes: &[&str]) -> Build {
        Build { tip: tip.into(), base_sha: on.into(), prs: vec![1], scopes: scopes.iter().map(|s| s.to_string()).collect(), ..Build::default() }
    }
    fn names(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_number_of_batches_is_the_setting_or_what_the_pool_has_free() {
        let p = Plan { parallel: 4, ..Plan::TODAY };
        assert_eq!((checks(&p, 0), checks(&p, 3)), (4, 4));
        let follow = Plan { follow_pool: true, pool_free: Some(2), ..p.clone() };
        assert_eq!((checks(&follow, 0), checks(&follow, 1), checks(&follow, 3)), (2, 3, 4), "running ones plus the free runners, never above the setting");
        assert_eq!(checks(&Plan { pool_free: Some(0), ..follow.clone() }, 0), 1, "never below one, or nothing would be tested");
        assert_eq!(checks(&Plan { pool_free: None, ..follow }, 0), 4, "nothing said: the setting");
        assert_eq!(checks(&Plan::TODAY, 0), 1);
        assert_eq!(checks(&Plan { parallel: 500, ..Plan::TODAY }, 0), 128);
    }

    #[test]
    fn a_serial_queue_stacks_each_batch_on_the_last_and_an_isolated_one_on_the_base() {
        let st = State { cur: Some(b("t1", "base", &[])), spec: vec![b("t2", "t1", &[])], ..State::default() };
        assert_eq!(place(&Plan::TODAY, &State::default(), &names(&[])), Place::Base);
        assert_eq!(place(&Plan::TODAY, &st, &names(&[])), Place::On("t2".into()));
        assert_eq!(place(&Plan { mode: Mode::Isolated, ..Plan::TODAY }, &st, &names(&[])), Place::Base);
    }

    #[test]
    fn a_parallel_queue_stacks_behind_the_lane_it_shares_and_waits_between_two_lanes() {
        let p = Plan { mode: Mode::Parallel, ..Plan::TODAY };
        let st = State { cur: Some(b("w1", "base", &["web"])), spec: vec![b("a1", "base", &["api"]), b("w2", "w1", &["web"])], ..State::default() };
        assert_eq!(place(&p, &st, &names(&["docs"])), Place::Base, "no scope in common");
        assert_eq!(place(&p, &st, &names(&["web"])), Place::On("w2".into()), "behind the last of its lane, not the first");
        assert_eq!(place(&p, &st, &names(&["api"])), Place::On("a1".into()));
        assert_eq!(place(&p, &st, &names(&["web", "api"])), Place::Wait, "behind two lanes at once");
        assert_eq!(place(&p, &st, &names(&[EVERYTHING])), Place::Wait, "a barrier waits for everything ahead to land");
        assert_eq!(place(&p, &State::default(), &names(&[EVERYTHING])), Place::Base);
        // Everything is behind a barrier in test.
        let bar = State { cur: Some(b("bar", "base", &[EVERYTHING])), ..State::default() };
        assert_eq!(place(&p, &bar, &names(&["web"])), Place::On("bar".into()));
    }

    #[test]
    fn the_state_knows_what_is_built_on_what_and_promotes_the_next_batch_when_one_leaves() {
        let mut st = State::default();
        for (tip, on) in [("t1", "base"), ("t2", "t1"), ("t3", "t2"), ("x1", "base")] {
            st.add(b(tip, on, &[]));
        }
        assert_eq!(st.in_flight(), 4);
        assert_eq!(st.above("t1").iter().map(|b| b.tip.as_str()).collect::<Vec<_>>(), vec!["t2", "t3"]);
        assert!(st.is_root(st.cur.as_ref().unwrap()) && !st.is_root(&st.spec[0]) && st.is_root(&st.spec[2]));
        assert_eq!(st.free_slot(), 1, "every test is on the first branch so far");
        for (i, tip) in ["t1", "t2", "t3", "x1"].iter().enumerate() {
            st.update(tip, |b| b.slot = i);
        }
        assert_eq!(st.free_slot(), 4);
        assert_eq!(st.take("t1").unwrap().tip, "t1");
        assert_eq!(st.free_slot(), 0, "the branch of the one that left is free again");
        assert_eq!(st.cur.as_ref().unwrap().tip, "t2", "the next in line is the front now");
        assert!(st.take("nope").is_none());
        assert_eq!(st.take("x1").unwrap().tip, "x1");
        assert_eq!(st.in_flight(), 2);
    }

    #[test]
    fn a_pass_on_the_base_lands_and_a_failure_there_is_resolved_but_one_above_waits() {
        let g = |root, on| v(root, Reading::Green, &[], on);
        assert_eq!(decide(&[g(true, None), g(false, Some(0))], false), Decision::Land(0), "the one on the base first");
        assert_eq!(decide(&[v(true, Reading::Wait, &[], None), g(false, Some(0))], false), Decision::Wait, "a pass above waits for the one under it");
        assert_eq!(decide(&[v(true, Reading::Red, &[], None), g(false, Some(0))], false), Decision::Resolve(0));
        assert_eq!(decide(&[v(true, Reading::Wait, &[], None), v(false, Reading::Red, &[], Some(0))], false), Decision::Wait, "the failure may be the one under it");
        // Batches that stand on the base lane by lane: the first that has an answer.
        assert_eq!(decide(&[v(true, Reading::Wait, &[], None), g(true, None)], false), Decision::Land(1));
        assert_eq!(decide(&[], false), Decision::Wait);
    }

    #[test]
    fn with_skip_intermediate_results_a_pass_above_lands_what_is_under_it() {
        let w = |root, on| v(root, Reading::Wait, &[], on);
        let g = |root, on| v(root, Reading::Green, &[], on);
        assert_eq!(decide(&[w(true, None), g(false, Some(0))], true), Decision::Land(1));
        assert_eq!(decide(&[w(true, None), w(false, Some(0)), g(false, Some(1))], true), Decision::Land(2));
        // A failure under a batch that has not finished waits for it; a pass above clears it.
        assert_eq!(decide(&[v(true, Reading::Red, &[], None), w(false, Some(0))], true), Decision::Wait);
        // With no scope named anywhere, a failed batch is red whatever passed above it: nothing says what the pass tested.
        assert_eq!(decide(&[v(true, Reading::Red, &[], None), g(false, Some(0))], true), Decision::Resolve(0));
        assert_eq!(decide(&[v(true, Reading::Red, &[], None), v(false, Reading::Red, &[], Some(0))], true), Decision::Resolve(0), "everything above failed too: cut the first");
    }

    #[test]
    fn a_pass_that_does_not_land_covers_nothing_below_it() {
        // A failed on x; B passes y; C is not finished; D passes x. D cannot land (C is not covered),
        // and B alone does not cover x: nothing lands, A is not resolved while C waits.
        let views = [v(true, Reading::Red, &["x"], None), v(false, Reading::Green, &["y"], Some(0)), v(false, Reading::Wait, &["z"], Some(1)), v(false, Reading::Green, &["x"], Some(2))];
        assert_eq!(decide(&views, true), Decision::Wait);
        // Once C is covered too, D lands with all under it.
        let views = [v(true, Reading::Red, &["x"], None), v(false, Reading::Green, &["y"], Some(0)), v(false, Reading::Green, &["z"], Some(1)), v(false, Reading::Green, &["x"], Some(2))];
        assert_eq!(decide(&views, true), Decision::Land(3));
        // A pass with no scope names nothing, so a failed batch with scopes is not covered by it.
        assert_eq!(decide(&[v(true, Reading::Red, &["x"], None), v(false, Reading::Green, &[], Some(0))], true), Decision::Resolve(0));
    }

    #[test]
    fn with_scopes_an_earlier_batch_lands_only_once_the_passes_above_cover_every_scope_it_touches() {
        // Batch 1 touches frontend and api; batch 2 passes on frontend only, batch 3 on api.
        let b1 = v(true, Reading::Wait, &["frontend", "api"], None);
        let b2 = v(false, Reading::Green, &["frontend"], Some(0));
        let b3 = |r| v(false, r, &["api"], Some(1));
        assert_eq!(decide(&[b1.clone(), b2.clone(), b3(Reading::Wait)], true), Decision::Wait, "api is not covered yet");
        assert_eq!(decide(&[b1, b2, b3(Reading::Green)], true), Decision::Land(2), "between them the passes cover both scopes");
    }
}
