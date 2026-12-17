//! What reached the base branch since a batch was built on it, and what that makes of the batch.
//!
//! Where batches do not wait for each other (`parallel` and `isolated`) the base moves under the
//! batches in test, each landing moving it. A batch tested on a base that has since taken something
//! it shares a scope with was tested without it: it is built again on the base as it is, and is
//! never landed as it was. What reached the base is worked out from the base itself, not from the
//! moment of a landing: the queue keeps what it moved the base by (each move names the commit it
//! moved the base from, the one it made and what it touched) and follows them back from the base
//! as it is now. A base commit the record does not explain (an outside push, a landing whose record
//! was lost with the process, a record that was cut) counts as touching every scope.
use super::shape::EVERYTHING;
use super::*;

/// How many moves of the base are kept at most, whatever is in flight: a batch built on a base older
/// than that is built again (what the record cannot explain counts as everything). Each is a few
/// dozen bytes of state.
const MOVES_CAP: usize = 2048;

/// How many of the latest moves are kept when no batch in flight stands on a base older than them.
const MOVES_KEEP: usize = 16;

/// One move of the base branch that the queue made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseMove {
    /// What the base was.
    pub before: String,
    /// What the base became: the commit the queue made.
    pub after: String,
    /// What the batches that landed touch (empty: the queue was told nothing, so everything).
    pub scopes: Vec<String>,
    /// The pull requests that landed by it.
    #[serde(default)]
    pub prs: Vec<u64>,
}

/// Whether two sets of scopes may touch the same files: they share a scope, or one of them says
/// nothing of what it touches or touches everything.
pub(super) fn may_overlap(a: &[String], b: &[String]) -> bool {
    a.is_empty() || b.is_empty() || a.iter().chain(b).any(|s| s == EVERYTHING) || a.iter().any(|s| b.contains(s))
}

/// What a set of batches touches together; empty when any of them says nothing.
pub(super) fn scopes_of<'a>(builds: impl IntoIterator<Item = &'a Build>) -> Vec<String> {
    let mut out = BTreeSet::new();
    for b in builds {
        if b.scopes.is_empty() {
            return Vec::new();
        }
        out.extend(b.scopes.iter().cloned());
    }
    out.into_iter().collect()
}

impl State {
    /// What reached the base between the commit `from` and the base as it is now (`now`), by scope:
    /// nothing when they are the same; `*` where the record does not explain the way from one to the other.
    pub fn touched_since(&self, from: &str, now: &str) -> Vec<String> {
        let (mut at, mut out) = (now, BTreeSet::new());
        for _ in 0..=self.moves.len() {
            if at == from {
                return out.into_iter().collect();
            }
            let Some(m) = self.moves.iter().rev().find(|m| m.after == at) else { break };
            if m.scopes.is_empty() {
                out.insert(EVERYTHING.to_string());
            }
            out.extend(m.scopes.iter().cloned());
            at = &m.before;
        }
        vec![EVERYTHING.to_string()]
    }

    /// The pull requests the queue landed between the commit `from` and the base as it is now (`now`), as far as the record goes.
    pub fn landed_since(&self, from: &str, now: &str) -> Vec<u64> {
        let (mut at, mut out) = (now, Vec::new());
        for _ in 0..=self.moves.len() {
            if at == from {
                break;
            }
            let Some(m) = self.moves.iter().rev().find(|m| m.after == at) else { break };
            out.extend(m.prs.iter().copied());
            at = &m.before;
        }
        out.sort_unstable();
        out
    }

    /// What reached the base since a batch that touches `scopes` was built on `from`, when that is
    /// something it may share files with: the batch was tested without it.
    pub fn stale(&self, scopes: &[String], from: &str, now: &str) -> Option<Vec<String>> {
        let touched = self.touched_since(from, now);
        (!touched.is_empty() && may_overlap(scopes, &touched)).then_some(touched)
    }

    /// The queue moved the base from `before` to `after`, landing the pull requests `prs` that touch `scopes`.
    pub(super) fn moved(&mut self, before: &str, after: &str, scopes: &[String], prs: &[u64]) {
        self.moves.push_back(BaseMove { before: before.to_string(), after: after.to_string(), scopes: scopes.to_vec(), prs: prs.to_vec() });
        self.trim_moves();
    }

    /// What explains the way from a batch's base to the base now is the moves from the one that left that
    /// base on: those before the oldest base a batch in flight stands on, or a split that is not over
    /// rests on (`Inference::explains`), explain nothing any more.
    fn trim_moves(&mut self) {
        let bases = self.builds().filter(|b| self.is_root(b)).map(|r| r.base_sha.as_str()).chain(self.splits.iter().filter(|i| !i.base.is_empty()).map(|i| i.base.as_str()));
        let oldest = bases.filter_map(|base| self.moves.iter().position(|m| m.before == base)).min();
        let from = oldest.unwrap_or_else(|| self.moves.len().saturating_sub(MOVES_KEEP)).max(self.moves.len().saturating_sub(MOVES_CAP));
        self.moves.drain(..from);
    }

    /// The batch under test that stands on the base and has this one, directly or not, on top of it.
    pub fn root_of(&self, tip: &str) -> Option<&Build> {
        let mut at = self.builds().find(|b| b.tip == tip)?;
        for _ in 0..=self.in_flight() {
            match self.builds().find(|o| o.tip == at.base_sha) {
                Some(under) => at = under,
                None => return Some(at),
            }
        }
        Some(at)
    }
}

/// What a pull request waiting for a new test is told when the base moved under its batch.
fn told(state: &mut State, hub: &mut dyn Hub, b: &Build, touched: &[String]) {
    let text = if touched.is_empty() {
        "the base moved while this was landing: it is tested again on the base as it is".to_string()
    } else if touched.iter().any(|s| s == EVERYTHING) {
        "the base branch moved in a way the queue cannot account for: this is tested again on the base as it is".to_string()
    } else {
        format!("what landed meanwhile ({}) touches what this touches: it is tested again on the base as it is", touched.join(", "))
    };
    for n in &b.prs {
        state.telling.pending(hub, *n, &text);
    }
}

/// Stop the batches `roots` and what is built on them and build them again on the base as it is:
/// the members of each root first, in the order they were, then those on top of it.
pub(super) fn rebuild(state: &mut State, hub: &mut dyn Hub, roots: &[(Build, Vec<String>)]) -> Result<Vec<u64>, String> {
    let stacks: Vec<Vec<Build>> = roots.iter().map(|(r, _)| state.above(&r.tip)).collect();
    for ((r, _), stack) in roots.iter().zip(&stacks) {
        for x in std::iter::once(r).chain(stack) {
            hub.call_off(&x.tip)?;
        }
    }
    let mut prs = Vec::new();
    for ((r, touched), stack) in roots.iter().zip(&stacks) {
        for x in std::iter::once(r).chain(stack) {
            state.take(&x.tip);
            told(state, hub, x, touched);
            prs.extend(x.prs.iter().copied());
        }
    }
    // Back at the front of the queue in the order they were: each root first, then what was on it.
    for ((r, _), stack) in roots.iter().zip(&stacks).rev() {
        for x in stack.iter().rev().chain(std::iter::once(r)) {
            let part = state.again(x);
            state.pending.push_front(part);
        }
    }
    Ok(prs)
}

/// Where batches do not wait for each other: every batch that stands on the base and has been
/// tested without something that reached it since, which it may share files with, is built again.
/// Asked on every pass for every batch under test, before anything is read of CI's answer: a
/// batch that is stale and red says nothing about the pull requests in it.
pub(super) fn rebuild_stale(state: &mut State, hub: &mut dyn Hub) -> Result<Option<Did>, String> {
    // What a landing that waits is made of is not built again under it: it lands or is judged when it ends.
    let landing = state.landing_stack();
    let roots: Vec<Build> = state.builds().filter(|b| state.is_root(b) && !landing.contains(&b.tip)).cloned().collect();
    if roots.is_empty() {
        return Ok(None);
    }
    let now = hub.base_sha()?;
    let mut stale = Vec::new();
    for r in roots.into_iter().filter(|r| r.base_sha != now) {
        let stack = state.above(&r.tip);
        let scopes = scopes_of(std::iter::once(&r).chain(&stack));
        if let Some(touched) = state.stale(&scopes, &r.base_sha, &now) {
            stale.push((r, touched));
        }
    }
    if stale.is_empty() {
        return Ok(None);
    }
    Ok(Some(Did::Rebuild(rebuild(state, hub, &stale)?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(moves: &[(&str, &str, &[&str])]) -> State {
        State { moves: moves.iter().map(|(b, a, s)| BaseMove { before: b.to_string(), after: a.to_string(), scopes: s.iter().map(|x| x.to_string()).collect(), prs: Vec::new() }).collect(), ..State::default() }
    }
    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn what_reached_the_base_is_followed_back_from_the_base_itself() {
        let s = st(&[("b0", "b1", &["x"]), ("b1", "b2", &["y"])]);
        assert_eq!(s.touched_since("b2", "b2"), Vec::<String>::new());
        assert_eq!(s.touched_since("b1", "b2"), names(&["y"]));
        assert_eq!(s.touched_since("b0", "b2"), names(&["x", "y"]));
    }

    #[test]
    fn a_base_the_record_does_not_explain_touches_everything() {
        let s = st(&[("b0", "b1", &["x"])]);
        assert_eq!(s.touched_since("b0", "outside"), names(&["*"]), "an outside push: nothing says what it touched");
        assert_eq!(s.touched_since("older", "b1"), names(&["*"]), "a record that does not reach the commit the batch was built on");
        assert_eq!(st(&[("b0", "b1", &[])]).touched_since("b0", "b1"), names(&["*"]), "a landing the queue was told nothing of");
        assert_eq!(s.touched_since("b0", "b1"), names(&["x"]));
    }

    #[test]
    fn a_batch_is_stale_when_what_reached_the_base_may_share_files_with_it() {
        let s = st(&[("b0", "b1", &["x"])]);
        assert_eq!(s.stale(&names(&["y"]), "b0", "b1"), None, "another scope: tested together by trust");
        assert_eq!(s.stale(&names(&["x", "y"]), "b0", "b1"), Some(names(&["x"])));
        assert_eq!(s.stale(&[], "b0", "b1"), Some(names(&["x"])), "a batch that says nothing of what it touches may touch it");
        assert_eq!(s.stale(&names(&["x"]), "b1", "b1"), None, "nothing reached the base");
        assert_eq!(s.stale(&names(&["y"]), "b0", "outside"), Some(names(&["*"])));
    }

    fn standing_on(base: &str) -> State {
        State { cur: Some(Build { tip: "t".into(), base_sha: base.into(), prs: vec![1], scopes: names(&["y"]), ..Build::default() }), ..State::default() }
    }

    #[test]
    fn with_nothing_in_flight_only_the_latest_moves_are_kept() {
        let mut s = State::default();
        for i in 0..(MOVES_KEEP + 10) {
            s.moved(&format!("b{i}"), &format!("b{}", i + 1), &names(&["x"]), &[]);
        }
        assert_eq!(s.moves.len(), MOVES_KEEP);
        assert_eq!(s.touched_since("b10", &format!("b{}", MOVES_KEEP + 10)), names(&["x"]), "the latest are explained");
    }

    #[test]
    fn the_record_reaches_back_as_far_as_the_oldest_base_a_batch_in_flight_stands_on() {
        // A slow batch stands on b0 while far more moves than any fixed number are made: all of them are kept.
        let mut s = standing_on("b0");
        let n = 5 * MOVES_KEEP + 300;
        for i in 0..n {
            s.moved(&format!("b{i}"), &format!("b{}", i + 1), &names(&["x"]), &[]);
        }
        assert_eq!(s.moves.len(), n);
        assert_eq!(s.stale(&names(&["y"]), "b0", &format!("b{n}")), None, "explained, another scope: it still lands");
        // It lands and leaves: what only it needed goes with the next move.
        s.cur = None;
        s.moved(&format!("b{n}"), &format!("b{}", n + 1), &names(&["x"]), &[]);
        assert_eq!(s.moves.len(), MOVES_KEEP);
    }

    #[test]
    fn the_record_is_bounded_whatever_is_in_flight_and_what_it_cannot_explain_counts_as_everything() {
        let mut s = standing_on("b0");
        for i in 0..(MOVES_CAP + 1) {
            s.moved(&format!("b{i}"), &format!("b{}", i + 1), &names(&["x"]), &[]);
        }
        assert_eq!(s.moves.len(), MOVES_CAP);
        assert_eq!(s.touched_since("b0", &format!("b{}", MOVES_CAP + 1)), names(&["*"]), "older than the record: unknown, so everything");
        // The batch is rebuilt then: the record keeps no more for a base it can no longer explain.
        s.moved(&format!("b{}", MOVES_CAP + 1), "next", &names(&["x"]), &[]);
        assert_eq!(s.moves.len(), MOVES_KEEP);
    }
}
