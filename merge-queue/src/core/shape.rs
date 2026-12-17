//! What a pull request touches and what that decides: which pull requests go into a batch
//! together, which batches may be tested at the same time, how many batches a scope may have in
//! test. Paths and numbers in, answers out; the files of a pull request are read elsewhere.
use super::{Build, Plan};
use std::collections::{BTreeMap, BTreeSet};

/// The scope name of a pull request that touches every scope (a barrier).
pub const EVERYTHING: &str = "*";

/// What a pull request touches, as the hub read it from its changed files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shape {
    pub scopes: BTreeSet<String>,
    /// The top directory of each changed file (`.` for one in the root).
    pub dirs: BTreeSet<String>,
    /// Touches every scope: tested alone in parallel mode, with all the others ahead of it landed.
    pub barrier: bool,
    /// A higher rank is taken first and never waits behind a lower one.
    pub rank: u32,
    /// The stack a pull request is in; its members go into one batch.
    pub stack: Option<u64>,
}

impl Shape {
    /// The scope names a batch holding this pull request takes a place in.
    pub fn names(&self) -> BTreeSet<String> {
        if self.barrier {
            BTreeSet::from([EVERYTHING.to_string()])
        } else {
            self.scopes.clone()
        }
    }
}

/// What each of the pull requests of a picture touches. The scopes are `Hub::scopes`' (the one source):
/// a pull request that is not in the picture, or whose scopes are not known, has none, which the
/// queue reads as touching what it cannot tell. One that changes a file affecting every scope, a
/// file no scope names (with no `outside_scope` to put it in), or one whose scopes CI has still to
/// upload touches everything.
pub fn of_picture(pic: &crate::scopes::Picture) -> BTreeMap<u64, Shape> {
    pic.by_pr.iter().map(|(n, s)| (*n, Shape { scopes: s.names.clone(), barrier: s.barrier || s.outside || s.waiting.is_some(), ..Shape::default() })).collect()
}

/// A pull request that may go into the next batch.
#[derive(Clone, Debug)]
pub struct Cand {
    pub number: u64,
    pub shape: Shape,
}

/// How close two shapes are: 2 share a scope, 1 share a directory, 0 nothing.
fn closeness(a: &Shape, b: &Shape) -> u8 {
    if a.scopes.intersection(&b.scopes).next().is_some() || (a.barrier && b.barrier) {
        2
    } else if a.dirs.intersection(&b.dirs).next().is_some() {
        1
    } else {
        0
    }
}

/// The pull requests of the next batch of up to `size`, out of the candidates in queue order. The
/// oldest of the highest rank starts it, the rest of its stack comes with it, and the others are
/// taken by closeness to what is in it (same scope, else same directory, else queue order);
/// a pull request of a lower rank is never taken while one of a higher rank is left. The batch is
/// in queue order. With `group` off it is the first `size` candidates, as it always was.
pub fn choose(cands: &[Cand], size: usize, group: bool) -> Vec<u64> {
    let size = size.max(1);
    if !group {
        return cands.iter().take(size).map(|c| c.number).collect();
    }
    let top = cands.iter().map(|c| c.shape.rank).max().unwrap_or(0);
    let Some(seed) = cands.iter().position(|c| c.shape.rank == top) else { return Vec::new() };
    let mut taken: Vec<usize> = vec![seed];
    if let Some(stack) = cands[seed].shape.stack {
        taken.extend(cands.iter().enumerate().filter(|(i, c)| *i != seed && c.shape.stack == Some(stack)).map(|(i, _)| i));
    }
    let mut ranks: Vec<u32> = cands.iter().map(|c| c.shape.rank).collect();
    ranks.sort_unstable_by(|a, b| b.cmp(a));
    ranks.dedup();
    for rank in ranks {
        while taken.len() < size {
            let best = cands.iter().enumerate().filter(|(i, c)| c.shape.rank == rank && !taken.contains(i)).max_by_key(|(i, c)| (taken.iter().map(|t| closeness(&cands[*t].shape, &c.shape)).max().unwrap_or(0), std::cmp::Reverse(*i)));
            match best {
                Some((i, _)) => taken.push(i),
                None => break,
            }
        }
        if taken.len() >= size {
            break;
        }
    }
    taken.sort_unstable();
    taken.into_iter().map(|i| cands[i].number).collect()
}

/// How many batches a scope may have in test at the same time: the exact name, else the smallest
/// number of the patterns that match it, else the default. None: no limit.
pub fn capacity_of(scope: &str, caps: &BTreeMap<String, u32>, default: u32) -> Option<u32> {
    if let Some(n) = caps.get(scope) {
        return Some(*n);
    }
    caps.iter().filter(|(k, _)| crate::scopes::Glob::new(k).is_ok_and(|g| g.matches(scope))).map(|(_, n)| *n).min().or((default > 0).then_some(default))
}

/// How many more batches that take a place in each of `names` can start while `flight` is in
/// test: the fewest places left in any scope it touches. A batch touching everything takes a place
/// in each scope that has a limit, here or already in use. `usize::MAX`: nothing limits it.
pub fn free_places(plan: &Plan, names: &BTreeSet<String>, flight: &[&Build]) -> usize {
    let used = |s: &str| flight.iter().filter(|b| b.scopes.iter().any(|x| x == s || x == EVERYTHING)).count();
    let limited: BTreeSet<String> = if names.contains(EVERYTHING) {
        plan.caps.keys().filter(|k| !k.contains(['*', '?', '[', '{'])).cloned().chain(flight.iter().flat_map(|b| b.scopes.iter().cloned())).filter(|s| s != EVERYTHING).collect()
    } else {
        names.clone()
    };
    limited.iter().filter_map(|s| capacity_of(s, &plan.caps, plan.default_cap).map(|cap| (cap as usize).saturating_sub(used(s)))).min().unwrap_or(usize::MAX)
}

/// Whether a batch that takes a place in each of `names` can start while `flight` is in test:
/// every scope it touches has fewer batches than its capacity.
pub fn has_room(plan: &Plan, names: &BTreeSet<String>, flight: &[&Build]) -> bool {
    free_places(plan, names, flight) > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(scopes: &[&str], dirs: &[&str], rank: u32) -> Shape {
        Shape { scopes: scopes.iter().map(|s| s.to_string()).collect(), dirs: dirs.iter().map(|s| s.to_string()).collect(), rank, ..Shape::default() }
    }
    fn cand(n: u64, s: Shape) -> Cand {
        Cand { number: n, shape: s }
    }

    #[test]
    fn the_places_left_are_the_fewest_in_any_scope_a_batch_touches() {
        let plan = Plan { caps: BTreeMap::from([("web".to_string(), 3), ("api".to_string(), 1)]), ..Plan::TODAY };
        let on = |scopes: &[&str]| Build { scopes: scopes.iter().map(|s| s.to_string()).collect(), ..Build::default() };
        let (a, b) = (on(&["web"]), on(&["web", "api"]));
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<String>>();
        assert_eq!(free_places(&plan, &names(&["web"]), &[&a, &b]), 1);
        assert_eq!(free_places(&plan, &names(&["web", "api"]), &[&a, &b]), 0, "api has one place and it is taken");
        assert_eq!(free_places(&plan, &names(&["docs"]), &[&a, &b]), usize::MAX, "a scope with no limit");
        assert!(!has_room(&plan, &names(&["api"]), &[&b]) && has_room(&plan, &names(&["api"]), &[&a]));
        assert_eq!(free_places(&plan, &names(&[EVERYTHING]), &[&a]), 1, "a barrier needs a place in every limited scope: web has two left, api one");
        assert_eq!(free_places(&plan, &names(&[EVERYTHING]), &[&b]), 0, "and api's one is taken");
    }

    #[test]
    fn what_a_pull_request_touches_is_what_the_scopes_say_and_what_is_not_known_is_everything() {
        use crate::scopes::{Picture, PrScopes};
        let set = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<BTreeSet<String>>();
        let pic = Picture {
            by_pr: BTreeMap::from([
                (1, PrScopes { names: set(&["web"]), ..PrScopes::default() }),
                (2, PrScopes { barrier: true, ..PrScopes::default() }),
                (3, PrScopes { names: set(&["web"]), waiting: Some("upload".into()), ..PrScopes::default() }),
                (4, PrScopes { outside: true, ..PrScopes::default() }),
            ]),
        };
        let shapes = of_picture(&pic);
        assert_eq!(shapes[&1].names(), set(&["web"]));
        assert_eq!((shapes[&2].names(), shapes[&3].names(), shapes[&4].names()), (set(&[EVERYTHING]), set(&[EVERYTHING]), set(&[EVERYTHING])), "a barrier, one whose upload has not come and one with a file no scope names touch everything");
        assert!(!shapes.contains_key(&5), "a pull request nothing is said of has no shape: the queue treats it as unknown");
    }

    #[test]
    fn a_batch_is_filled_with_what_touches_the_same_scope_then_the_same_directory() {
        let c = [cand(1, sh(&["api"], &["api"], 0)), cand(2, sh(&["docs"], &["docs"], 0)), cand(3, sh(&["api"], &["api"], 0)), cand(4, sh(&[], &["web"], 0))];
        assert_eq!(choose(&c, 2, true), vec![1, 3]);
        assert_eq!(choose(&c, 3, true), vec![1, 2, 3]);
        // Without grouping: the first ones, as before.
        assert_eq!(choose(&c, 2, false), vec![1, 2]);
        // No scopes: the same top directory.
        let d = [cand(1, sh(&[], &["api"], 0)), cand(2, sh(&[], &["docs"], 0)), cand(3, sh(&[], &["api"], 0))];
        assert_eq!(choose(&d, 2, true), vec![1, 3]);
    }

    #[test]
    fn a_pull_request_is_never_taken_ahead_of_a_higher_priority_and_a_stack_stays_in_one_batch() {
        let c = [cand(1, sh(&["a"], &[], 0)), cand(2, sh(&["b"], &[], 5)), cand(3, sh(&["a"], &[], 0)), cand(4, sh(&["b"], &[], 0))];
        // 2 outranks the others and starts the batch; 1 and 3 share a scope but are lower than nothing left of rank 5.
        assert_eq!(choose(&c, 2, true), vec![2, 4]);
        let ranked = [cand(1, sh(&[], &[], 3)), cand(2, sh(&[], &[], 3)), cand(3, sh(&["z"], &[], 9))];
        assert_eq!(choose(&ranked, 2, true), vec![1, 3], "the top rank first, then the oldest of the next");
        let stack = Shape { stack: Some(7), ..Shape::default() };
        let s = [cand(1, stack.clone()), cand(2, Shape::default()), cand(3, stack.clone()), cand(4, stack)];
        assert_eq!(choose(&s, 2, true), vec![1, 3, 4], "the whole stack, even past the size");
    }

    #[test]
    fn capacity_is_the_exact_name_else_the_smallest_matching_pattern_else_the_default() {
        let caps = BTreeMap::from([("frontend".to_string(), 1), ("front*".to_string(), 3), ("*end".to_string(), 2), ("db-{a,b}".to_string(), 4)]);
        assert_eq!(capacity_of("frontend", &caps, 9), Some(1));
        assert_eq!(capacity_of("frontdoor", &caps, 9), Some(3));
        assert_eq!(capacity_of("backend", &caps, 9), Some(2));
        assert_eq!(capacity_of("db-b", &caps, 9), Some(4));
        assert_eq!(capacity_of("other", &caps, 9), Some(9));
        assert_eq!(capacity_of("other", &caps, 0), None);
        // Two patterns match this name: the smaller wins.
        assert_eq!(capacity_of("frontsend", &caps, 0), Some(2));
    }

    fn flying(scopes: &[&str]) -> Build {
        Build { scopes: scopes.iter().map(|s| s.to_string()).collect(), ..Build::default() }
    }

    #[test]
    fn a_batch_needs_a_place_in_every_scope_it_touches_and_a_barrier_in_every_limited_scope() {
        let plan = Plan { caps: BTreeMap::from([("web".to_string(), 1), ("api".to_string(), 2)]), ..Plan::TODAY };
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<String>>();
        let (w, a1) = (flying(&["web"]), flying(&["api"]));
        assert!(has_room(&plan, &names(&["api"]), &[&w, &a1]));
        assert!(!has_room(&plan, &names(&["web"]), &[&w]));
        assert!(!has_room(&plan, &names(&["web", "api"]), &[&w]), "a batch in two scopes needs room in both");
        assert!(has_room(&plan, &names(&["docs"]), &[&w, &a1]), "a scope with no limit never blocks");
        assert!(!has_room(&plan, &names(&[EVERYTHING]), &[&a1, &flying(&["api"])]), "api is full");
        assert!(has_room(&plan, &names(&[EVERYTHING]), &[]));
        // A barrier in test takes a place in every scope.
        assert!(!has_room(&plan, &names(&["web"]), &[&flying(&[EVERYTHING])]));
    }
}
