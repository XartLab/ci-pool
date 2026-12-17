//! Stacked pull requests: a chain where each one's base branch is the head branch of the one
//! below it. What makes a chain a stack, who is queued with whom, in which order a batch is made
//! of them, and what happens to the rest of a stack when one leaves. No network in here.
//!
//! Two kinds are recognised, as Mergify does (docs.mergify.com/merge-queue/stacks):
//! - written down: every pull request above the bottom one has `Depends-On: #n` for the one below
//!   it in its description, its base is that one's head branch, and no head branch is in a fork.
//!   A chain of branches alone (`dev` -> `staging` -> `prod`) is not a stack;
//! - kept by GitHub: its own stacks (`GET /repos/{owner}/{repo}/stacks`), read as given.
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// A stack longer than this is not queued from its top: each pull request needs its own label.
pub const MAX_DEPTH: usize = 20;
/// What a pull request says while it waits for another member of its stack.
pub const WAIT: &str = "waiting for the rest of the stack";
/// The reason a pull request is taken out because one below it in its stack was.
pub const CASCADE: &str = "stack-predecessor-dequeued";

/// An open pull request as the list gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raw {
    pub number: u64,
    pub head_sha: String,
    pub head_ref: String,
    pub base_ref: String,
    pub draft: bool,
    /// Its head branch is in another repository.
    pub fork: bool,
    /// The pull requests of this repository its description says it depends on.
    pub deps: Vec<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    Open,
    Draft,
    Merged,
    /// Closed without being merged.
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub number: u64,
    pub head_sha: String,
    pub head_ref: String,
    pub base_ref: String,
    pub standing: Standing,
}

/// What GitHub says about one of its own stacks: bottom first, merged members included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeStack {
    pub base: String,
    pub open: bool,
    pub members: Vec<Member>,
}

/// Every stack of a repository's queue: who is in one, and who is the member below whom. A pull
/// request that is in no chain is in none of these maps.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stacks {
    /// The branch the queue lands on, which the bottom of each stack is based on.
    pub root: String,
    pub members: BTreeMap<u64, Member>,
    /// Each member's parent: the member right below it.
    pub parent: BTreeMap<u64, u64>,
    /// The members of stacks GitHub keeps (it retargets those itself when one lands).
    pub native: BTreeSet<u64>,
}

impl Stacks {
    /// The stacks written down with `Depends-On` among these open pull requests.
    pub fn detect(raws: &[Raw], root: &str) -> Stacks {
        let by: BTreeMap<u64, &Raw> = raws.iter().map(|r| (r.number, r)).collect();
        let mut parent: BTreeMap<u64, u64> = BTreeMap::new();
        for p in raws.iter().filter(|p| !p.fork && p.base_ref != root) {
            let below = p.deps.iter().filter_map(|d| by.get(d)).find(|q| !q.fork && q.number != p.number && q.head_ref == p.base_ref);
            if let Some(q) = below {
                parent.insert(p.number, q.number);
            }
        }
        // A chain counts only if it ends, at the bottom, on the branch the queue lands on.
        let reaches = |mut n: u64| {
            let mut seen = BTreeSet::new();
            loop {
                if !seen.insert(n) {
                    return false;
                }
                match parent.get(&n) {
                    Some(q) => n = *q,
                    None => return by[&n].base_ref == root,
                }
            }
        };
        let keep: Vec<u64> = parent.keys().copied().filter(|c| reaches(*c)).collect();
        let parent: BTreeMap<u64, u64> = keep.iter().map(|c| (*c, parent[c])).collect();
        let mut members = BTreeMap::new();
        for n in parent.iter().flat_map(|(c, p)| [*c, *p]) {
            let r = by[&n];
            let standing = if r.draft { Standing::Draft } else { Standing::Open };
            members.insert(n, Member { number: n, head_sha: r.head_sha.clone(), head_ref: r.head_ref.clone(), base_ref: r.base_ref.clone(), standing });
        }
        Stacks { root: root.to_string(), members, parent, native: BTreeSet::new() }
    }

    /// Add the stacks GitHub keeps whose base is the queue's. Where both know a member, GitHub's
    /// order is the one that counts.
    pub fn with_native(mut self, native: &[NativeStack]) -> Stacks {
        for s in native.iter().filter(|s| s.open && s.base == self.root) {
            let mut below: Option<(u64, String)> = None;
            for m in &s.members {
                let mut m = m.clone();
                m.base_ref = below.as_ref().map(|b| b.1.clone()).unwrap_or_else(|| s.base.clone());
                match &below {
                    Some(b) => {
                        self.parent.insert(m.number, b.0);
                    }
                    None => {
                        self.parent.remove(&m.number);
                    }
                }
                below = Some((m.number, m.head_ref.clone()));
                self.native.insert(m.number);
                self.members.insert(m.number, m);
            }
        }
        self
    }

    pub fn is_member(&self, n: u64) -> bool {
        self.members.contains_key(&n)
    }

    /// The members below `n` that have not landed, the bottom one first.
    pub fn below(&self, n: u64) -> Vec<u64> {
        let (mut out, mut at, mut seen) = (Vec::new(), n, BTreeSet::from([n]));
        while let Some(&q) = self.parent.get(&at) {
            if !seen.insert(q) {
                break;
            }
            out.push(q);
            at = q;
        }
        out.reverse();
        out.retain(|k| self.members.get(k).is_some_and(|m| m.standing != Standing::Merged));
        out
    }

    /// Every member above `n`, the nearest first.
    pub fn above(&self, n: u64) -> Vec<u64> {
        let (mut out, mut frontier) = (Vec::new(), vec![n]);
        while !frontier.is_empty() {
            let mut next: Vec<u64> = self.parent.iter().filter(|(c, p)| frontier.contains(p) && **c != n && !out.contains(*c)).map(|(c, _)| *c).collect();
            next.sort();
            out.extend(&next);
            frontier = next;
        }
        out
    }

    /// The pull requests that join the queue because one above them is queued: the members below
    /// each queued one, when the stack up to it has at most `MAX_DEPTH` members. A pull request
    /// that is not open and ready (a draft) is not among them; `waiting` says that it holds the
    /// rest back.
    pub fn propagate(&self, labelled: &BTreeSet<u64>) -> BTreeSet<u64> {
        let mut out = BTreeSet::new();
        for n in labelled {
            let below = self.below(*n);
            if below.len() + 1 > MAX_DEPTH {
                continue;
            }
            out.extend(below.into_iter().filter(|k| !labelled.contains(k) && self.members[k].standing == Standing::Open));
        }
        out
    }

    /// Why `n` has to wait for the rest of its stack, if it does. `queued` holds every pull request
    /// in the queue, `held` the reason GitHub's rules or its description keep one of them out.
    pub fn waiting(&self, n: u64, queued: &BTreeSet<u64>, held: &BTreeMap<u64, String>) -> Option<String> {
        let below = self.below(n);
        let long = below.len() + 1 > MAX_DEPTH;
        let parts: Vec<String> = below
            .iter()
            .filter_map(|k| match self.members[k].standing {
                Standing::Draft => Some(format!("#{k} is a draft")),
                Standing::Closed => Some(format!("#{k} was closed without being merged")),
                _ if long && !queued.contains(k) => Some(format!("#{k} is not queued (a stack of more than {MAX_DEPTH} is not queued from its top: it needs its own label)")),
                _ if !queued.contains(k) => Some(format!("#{k} is not queued")),
                _ => held.get(k).map(|why| format!("#{k} is held: {why}")),
            })
            .collect();
        (!parts.is_empty()).then(|| format!("{WAIT}: {}", parts.join("; ")))
    }

    /// The member below `n` that `n` cannot go in without and that nothing brings along: it was closed, it is a
    /// draft (until a person marks it ready), or it is open and not in the queue (nobody labelled it, and the
    /// stack is too long to queue from its top, or a person took its label off). The bottom one first, with the
    /// words for it, and whether it is a draft.
    pub fn missing(&self, n: u64, queued: &BTreeSet<u64>) -> Option<(u64, String, bool)> {
        self.below(n).into_iter().find_map(|k| match self.members[&k].standing {
            Standing::Closed => Some((k, format!("#{k} was closed without being merged"), false)),
            Standing::Draft => Some((k, format!("#{k} is a draft"), true)),
            Standing::Open if !queued.contains(&k) => Some((k, format!("#{k} is not queued"), false)),
            _ => None,
        })
    }

    /// The pull requests whose base branch is the head branch of one that just landed, with the
    /// branch to point them at. A member that landed with it (in the same batch) is not one of them:
    /// it is merged and has no base to change. GitHub does this itself for the stacks it keeps.
    pub fn to_retarget(&self, landed: &[u64]) -> Vec<(u64, Move)> {
        self.parent
            .iter()
            .filter(|(c, p)| landed.contains(p) && !landed.contains(c) && !self.native.contains(*c))
            .filter(|(c, p)| matches!(self.members[*c].standing, Standing::Open | Standing::Draft) && self.members[*c].base_ref == self.members[*p].head_ref)
            .map(|(c, p)| (*c, Move { from: self.members[p].head_ref.clone(), to: self.root.clone() }))
            .collect()
    }
}

/// A pull request to be pointed at another base branch: it stands on `from` (the head branch of the
/// pull request that landed) and is to stand on `to`. A pull request found to stand on anything else,
/// or no longer open, is not touched: a person has done it, or it needs nothing.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Move {
    pub from: String,
    pub to: String,
}

/// The stacks GitHub keeps, from the answer of `GET /repos/{owner}/{repo}/stacks`.
pub fn native_from(v: &Value) -> Vec<NativeStack> {
    let standing = |p: &Value| match (p["state"].as_str(), p["merged_at"].is_string(), p["draft"].as_bool()) {
        (Some("open"), _, Some(true)) => Standing::Draft,
        (Some("open"), _, _) => Standing::Open,
        (_, true, _) => Standing::Merged,
        _ => Standing::Closed,
    };
    v.as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .filter_map(|s| {
            let base = s["base"]["ref"].as_str()?.to_string();
            let members: Option<Vec<Member>> = s["pull_requests"]
                .as_array()?
                .iter()
                .map(|p| Some(Member { number: p["number"].as_u64()?, head_sha: p["head"]["sha"].as_str()?.to_string(), head_ref: p["head"]["ref"].as_str()?.to_string(), base_ref: String::new(), standing: standing(p) }))
                .collect();
            Some(NativeStack { base, open: s["open"].as_bool().unwrap_or(true), members: members? })
        })
        .collect()
}

/// The batch to build: pull requests in the order they are taken (`order`), each with the members
/// below it that have not landed, bottom first, so a stack goes in whole when there is room and
/// otherwise bottom first over consecutive batches. A pull request is taken only with everything
/// it needs, and only when all of that has green checks of its own (`ok`); one that does not fit
/// beside what is chosen is left for a later batch, and the first one always goes in, as far as
/// `cap` reaches.
pub fn choose<E>(order: &[u64], stacks: &Stacks, cap: usize, ok: &mut dyn FnMut(u64) -> Result<bool, E>) -> Result<Vec<u64>, E> {
    let cap = cap.max(1);
    let mut chosen: Vec<u64> = Vec::new();
    for c in order {
        if chosen.contains(c) {
            continue;
        }
        let mut need: Vec<u64> = stacks.below(*c).into_iter().filter(|k| !chosen.contains(k)).collect();
        need.push(*c);
        let mut green = true;
        for k in &need {
            if !ok(*k)? {
                green = false;
                break;
            }
        }
        if !green {
            continue;
        }
        if need.len() <= cap - chosen.len() {
            chosen.extend(need);
        } else if chosen.is_empty() {
            chosen.extend(need.into_iter().take(cap));
        }
        if chosen.len() >= cap {
            break;
        }
    }
    Ok(chosen)
}

/// What a pull request is told when one below it in its stack was taken out.
pub fn cascade_why(gone: u64, why: &str) -> String {
    format!("{CASCADE}: #{gone} below it in its stack left the queue ({why})")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(n: u64, base: &str, deps: &[u64]) -> Raw {
        Raw { number: n, head_sha: format!("h{n}"), head_ref: format!("b{n}"), base_ref: base.into(), draft: false, fork: false, deps: deps.to_vec() }
    }
    /// 1 on main, 2 on 1's branch, 3 on 2's branch, each naming the one below.
    fn chain() -> Vec<Raw> {
        vec![raw(1, "main", &[]), raw(2, "b1", &[1]), raw(3, "b2", &[2])]
    }
    fn set(v: &[u64]) -> BTreeSet<u64> {
        v.iter().copied().collect()
    }
    fn found(r: &[Raw]) -> Stacks {
        Stacks::detect(r, "main")
    }

    #[test]
    fn a_chain_with_the_marker_and_head_branches_in_the_repository_is_a_stack() {
        let s = found(&chain());
        assert_eq!((s.below(3), s.below(2), s.below(1)), (vec![1, 2], vec![1], vec![]));
        assert_eq!((s.above(1), s.above(3)), (vec![2, 3], vec![]));
        assert_eq!(s.members.keys().copied().collect::<Vec<_>>(), vec![1, 2, 3]);
        assert!(s.is_member(1) && !s.is_member(4));
    }

    #[test]
    fn a_chain_of_branches_alone_or_a_marker_alone_or_a_fork_is_not_a_stack() {
        // dev -> staging -> prod: the branches chain but nothing says they depend on each other.
        let gitflow = vec![raw(1, "main", &[]), raw(2, "b1", &[]), raw(3, "b2", &[])];
        assert!(found(&gitflow).members.is_empty());
        // A marker on a pull request whose base is not the other's branch.
        let loose = vec![raw(1, "main", &[]), raw(2, "main", &[1])];
        assert!(found(&loose).members.is_empty());
        // The middle one comes from a fork: its branch name means nothing here.
        let mut forked = chain();
        forked[1].fork = true;
        assert!(found(&forked).members.is_empty());
        // The bottom one is not based on the branch the queue lands on.
        let mut up = chain();
        up[0].base_ref = "release".into();
        assert!(found(&up).members.is_empty());
        // A pull request that names itself or a loop makes no stack.
        let looped = vec![raw(1, "b2", &[2]), raw(2, "b1", &[1])];
        assert!(found(&looped).members.is_empty());
        assert!(found(&[raw(5, "b5", &[5])]).members.is_empty());
    }

    #[test]
    fn queueing_the_top_queues_what_is_below_and_only_that() {
        let s = found(&chain());
        assert_eq!(s.propagate(&set(&[3])), set(&[1, 2]));
        assert_eq!(s.propagate(&set(&[2])), set(&[1]));
        assert_eq!(s.propagate(&set(&[1])), set(&[]));
        // What has its own label is not "pulled in".
        assert_eq!(s.propagate(&set(&[1, 3])), set(&[2]));
    }

    #[test]
    fn a_stack_longer_than_twenty_is_not_queued_from_its_top() {
        let mut v = vec![raw(1, "main", &[])];
        for n in 2..=21u64 {
            v.push(raw(n, &format!("b{}", n - 1), &[n - 1]));
        }
        let s = found(&v);
        assert_eq!(s.propagate(&set(&[20])).len(), 19);
        assert!(s.propagate(&set(&[21])).is_empty());
        // The member that would have been pulled in has to be queued itself, and says so.
        let why = s.waiting(21, &set(&[21]), &BTreeMap::new()).unwrap();
        assert!(why.starts_with(WAIT) && why.contains("#1 is not queued") && why.contains("more than 20"), "{why}");
    }

    #[test]
    fn a_draft_or_a_held_or_an_unqueued_member_makes_the_ones_above_wait() {
        let mut v = chain();
        v[0].draft = true;
        let s = found(&v);
        assert!(s.propagate(&set(&[3])) == set(&[2]));
        let why = s.waiting(3, &set(&[2, 3]), &BTreeMap::new()).unwrap();
        assert_eq!(why, "waiting for the rest of the stack: #1 is a draft");
        let s = found(&chain());
        let held = BTreeMap::from([(2, "review required".to_string())]);
        assert_eq!(s.waiting(3, &set(&[1, 2, 3]), &held).unwrap(), "waiting for the rest of the stack: #2 is held: review required");
        assert_eq!(s.waiting(3, &set(&[3]), &BTreeMap::new()).unwrap(), "waiting for the rest of the stack: #1 is not queued; #2 is not queued");
        assert_eq!(s.waiting(1, &set(&[1]), &held), None);
        assert_eq!(s.waiting(3, &set(&[1, 2, 3]), &BTreeMap::new()), None);
    }

    #[test]
    fn members_that_landed_do_not_wait_and_ones_closed_unmerged_do() {
        let mut s = found(&chain());
        s.members.get_mut(&1).unwrap().standing = Standing::Merged;
        assert_eq!(s.below(3), vec![2]);
        assert_eq!(s.waiting(3, &set(&[2, 3]), &BTreeMap::new()), None);
        s.members.get_mut(&2).unwrap().standing = Standing::Closed;
        assert_eq!(s.waiting(3, &set(&[3]), &BTreeMap::new()).unwrap(), "waiting for the rest of the stack: #2 was closed without being merged");
        assert!(s.propagate(&set(&[3])).is_empty());
    }

    fn pick(order: &[u64], s: &Stacks, cap: usize, red: &[u64]) -> Vec<u64> {
        choose::<()>(order, s, cap, &mut |n| Ok(!red.contains(&n))).unwrap()
    }

    #[test]
    fn a_stack_goes_into_one_batch_bottom_first_when_there_is_room() {
        let s = found(&chain());
        assert_eq!(pick(&[3, 1, 2], &s, 4, &[]), vec![1, 2, 3]);
        assert_eq!(pick(&[1, 2, 3], &s, 4, &[]), vec![1, 2, 3]);
    }

    #[test]
    fn a_stack_longer_than_the_batch_goes_over_consecutive_batches_bottom_first() {
        let s = found(&chain());
        assert_eq!(pick(&[1, 2, 3], &s, 2, &[]), vec![1, 2]);
        // After those landed, the rest is a batch of its own.
        let mut after = s.clone();
        for n in [1, 2] {
            after.members.get_mut(&n).unwrap().standing = Standing::Merged;
        }
        assert_eq!(pick(&[3], &after, 2, &[]), vec![3]);
    }

    #[test]
    fn what_does_not_fit_beside_the_first_waits_and_what_fits_goes_in() {
        let mut v = chain();
        v.push(raw(7, "main", &[]));
        v.push(raw(8, "main", &[]));
        let s = found(&v);
        // The stack (3 members) does not fit in the room left by #7; #8 does.
        assert_eq!(pick(&[7, 3, 8], &s, 2, &[]), vec![7, 8]);
        // A high-priority stack first fills the batch as far as it reaches; nothing is put before it.
        assert_eq!(pick(&[3, 7], &s, 2, &[]), vec![1, 2]);
    }

    #[test]
    fn a_stack_whose_member_is_not_green_enters_whole_or_not_at_all() {
        let mut v = chain();
        v.push(raw(7, "main", &[]));
        let s = found(&v);
        assert_eq!(pick(&[3, 7], &s, 4, &[2]), vec![7]);
        assert_eq!(pick(&[3, 7], &s, 4, &[3]), vec![7]);
        assert_eq!(pick(&[1, 7], &s, 4, &[2]), vec![1, 7]);
    }

    #[test]
    fn what_has_to_be_asked_is_asked_bottom_first_and_an_error_is_passed_on() {
        let s = found(&chain());
        let mut asked = Vec::new();
        let got = choose::<String>(&[3], &s, 4, &mut |n| {
            asked.push(n);
            Ok(n != 2)
        });
        assert_eq!((got, asked), (Ok(vec![]), vec![1, 2]));
        assert_eq!(choose::<String>(&[3], &s, 4, &mut |_| Err("down".into())), Err("down".to_string()));
    }

    #[test]
    fn the_pull_requests_of_the_next_member_are_pointed_at_the_root_after_one_landed() {
        let s = found(&chain());
        assert_eq!(s.to_retarget(&[1]), vec![(2, Move { from: "b1".to_string(), to: "main".to_string() })]);
        // #2 landed in the same batch as #1: it is merged, there is nothing to point at the base.
        assert_eq!(s.to_retarget(&[1, 2]), vec![(3, Move { from: "b2".to_string(), to: "main".to_string() })]);
        assert!(s.to_retarget(&[3]).is_empty());
        // One that is already based elsewhere, or that GitHub keeps, is left alone.
        let mut moved = s.clone();
        moved.members.get_mut(&2).unwrap().base_ref = "main".into();
        assert!(moved.to_retarget(&[1]).is_empty());
        let mut native = s;
        native.native.insert(2);
        assert!(native.to_retarget(&[1]).is_empty());
    }

    #[test]
    fn the_words_for_a_member_taken_out_with_the_one_below_it() {
        assert_eq!(cascade_why(4, "CI failed on the merged result"), "stack-predecessor-dequeued: #4 below it in its stack left the queue (CI failed on the merged result)");
    }

    fn github_answer() -> Value {
        serde_json::json!([
            {"number": 11, "open": true, "base": {"ref": "main"}, "pull_requests": [
                {"number": 5, "state": "closed", "merged_at": "2026-03-01T00:00:00Z", "draft": false, "head": {"ref": "s1", "sha": "a"}},
                {"number": 6, "state": "open", "merged_at": null, "draft": false, "head": {"ref": "s2", "sha": "b"}},
                {"number": 7, "state": "open", "merged_at": null, "draft": true, "head": {"ref": "s3", "sha": "c"}}]},
            {"number": 12, "open": true, "base": {"ref": "release"}, "pull_requests": [
                {"number": 20, "state": "open", "merged_at": null, "draft": false, "head": {"ref": "r1", "sha": "d"}}]},
            {"number": 13, "open": false, "base": {"ref": "main"}, "pull_requests": [
                {"number": 30, "state": "open", "merged_at": null, "draft": false, "head": {"ref": "x1", "sha": "e"}}]},
            {"number": 14, "base": {"ref": "main"}, "pull_requests": [{"number": 40}]}
        ])
    }

    #[test]
    fn the_stacks_github_keeps_are_read_as_it_gives_them() {
        let list = native_from(&github_answer());
        assert_eq!(list.len(), 3);
        let s = Stacks { root: "main".into(), ..Stacks::default() }.with_native(&list);
        assert_eq!(s.members.keys().copied().collect::<Vec<_>>(), vec![5, 6, 7]);
        assert_eq!((s.members[&5].standing, s.members[&6].standing, s.members[&7].standing), (Standing::Merged, Standing::Open, Standing::Draft));
        assert_eq!((s.below(7), s.below(6)), (vec![6], vec![]));
        assert_eq!((s.members[&6].base_ref.as_str(), s.members[&7].base_ref.as_str()), ("s1", "s2"));
        assert_eq!(s.native, set(&[5, 6, 7]));
        // A stack on another base, a closed one and one that cannot be read are not ours.
        assert!(!s.is_member(20) && !s.is_member(30) && !s.is_member(40));
        assert_eq!(native_from(&serde_json::json!({"message": "Not Found"})), vec![]);
    }

    #[test]
    fn where_github_and_the_descriptions_both_know_a_member_github_decides() {
        let ours = found(&[raw(6, "main", &[]), raw(7, "b6", &[6])]);
        assert_eq!(ours.below(7), vec![6]);
        let s = ours.with_native(&native_from(&github_answer()));
        assert_eq!(s.below(7), vec![6]);
        assert_eq!(s.members[&6].head_ref, "s2");
    }
}
