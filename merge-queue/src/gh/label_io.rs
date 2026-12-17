//! Which queue a pull request that carries the queue's label belongs to: the branch it is queued on. A
//! pull request in a stack is based on the branch of the one below it; the queue it joins is the one of the
//! bottom of the stack, on the branch that bottom is based on, so the stack is never landed into the head
//! branch of one of its own members. A pull request belongs to exactly one queue: the one `walk` gives, for
//! the queue that discovers it and for the queue that reads it. Which pull requests carry the label is the
//! shared reader's (`labelled`); what is read here are the links of the chains, through the same reader and
//! the same hold on GitHub's rate limits.
use super::labelled::{Net, Shared};
use super::wire::Path;
use crate::core::Labelled;
use crate::depends;
use crate::protect::Answer;
use crate::stacks::{self, Move};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::time::{Duration, Instant};

/// How long the answer for a pull request's queue is kept, and how long a failure to tell is.
const ROOT_FOR: Duration = Duration::from_secs(120);
const FAILED_FOR: Duration = Duration::from_secs(30);
/// What one pass may spend finding out the queues of pull requests: requests and time. What is not
/// found out in that is found out in the next pass.
const PASS_REQUESTS: u32 = 120;
const PASS_TIME: Duration = Duration::from_secs(25);

pub fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// A pull request carrying the label, as `walk` needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub repo: String,
    pub number: u64,
    pub base: String,
    pub body: String,
    pub default_branch: String,
    /// Its head branch is in another repository.
    pub fork: bool,
    /// When GitHub last changed it.
    pub updated: String,
}

impl Found {
    /// A pull request of the shared listing of `repo`, whose default branch is `default_branch`.
    pub fn of(repo: &str, p: &Labelled, default_branch: &str) -> Found {
        Found { repo: repo.to_string(), number: p.number, base: p.base.clone(), body: p.body.clone(), default_branch: default_branch.to_string(), fork: p.fork, updated: p.updated.clone() }
    }
}

/// What a pull request is stacked on: the one its description names with `Depends-On` (in the same
/// repository) whose head branch is its base branch.
pub enum Parent {
    /// It is stacked on nothing (no such line, or no such pull request).
    No,
    Open(Value),
    /// The one below was merged: this one is left on a branch that no longer matters.
    Merged(Value),
    Closed(Value),
}

/// The parent of a pull request whose description is `body` and whose base branch is `base`. A
/// description that names nothing in this repository costs no request.
pub fn parent_of(get: &mut dyn FnMut(&Path) -> Answer, repo: &str, body: &str, base: &str) -> Result<Parent, String> {
    let named: BTreeSet<u64> = depends::parse(body, repo).into_iter().filter(|d| d.repo.is_none()).map(|d| d.number).collect();
    if named.is_empty() {
        return Ok(Parent::No);
    }
    let owner = repo.split('/').next().unwrap_or("");
    let path = Path::repo(repo).then("/pulls").query("state", "all").query("head", &format!("{owner}:{base}")).query("per_page", "10");
    let a = get(&path);
    if a.status != 200 {
        return Err(format!("GET {path}: {} {}", a.status, a.body["message"].as_str().unwrap_or("")));
    }
    let found = a.body.as_array().map(Vec::as_slice).unwrap_or(&[]).iter().find(|p| {
        p["number"].as_u64().is_some_and(|n| named.contains(&n)) && p["head"]["ref"].as_str() == Some(base) && p["head"]["repo"]["full_name"].as_str().is_some_and(|h| h.eq_ignore_ascii_case(repo))
    });
    Ok(match found {
        None => Parent::No,
        Some(p) if p["merged_at"].is_string() => Parent::Merged(p.clone()),
        Some(p) if p["state"].as_str() == Some("open") => Parent::Open(p.clone()),
        Some(p) => Parent::Closed(p.clone()),
    })
}

/// A pull request the walk starts from.
pub struct Start<'a> {
    pub number: u64,
    pub base: &'a str,
    pub body: &'a str,
    /// Its head branch is in another repository: it is never a member of a stack.
    pub fork: bool,
}

/// Where a pull request stands in the chain of pull requests below it.
#[derive(Clone, Debug)]
pub struct Walk {
    /// The branch the queue of the pull request lands on: what the bottom of its chain is based on.
    pub root: String,
    /// The open pull requests below it, nearest first.
    pub open: Vec<Value>,
    /// A pull request of the chain (this one or one below it) whose base branch is the head branch of a
    /// pull request that merged into `root`, and the move that points it at `root`.
    pub stranded: Option<(u64, Move)>,
}

/// Walk down the chain a pull request is stacked on: each link is the pull request its description
/// names whose head branch is the base branch of the one above (see `parent_of`). `known` is asked
/// before a request is made for a link. This is the one place that says which queue a pull request
/// belongs to; the queue that finds it and the queue that reads it both ask it. An error is a request
/// that did not go through: nothing can be said then.
pub fn walk(get: &mut dyn FnMut(&Path) -> Answer, repo: &str, default_branch: &str, start: &Start, known: &dyn Fn(&str, &BTreeSet<u64>) -> Option<Value>) -> Result<Walk, String> {
    let (mut child, mut at, mut body) = (start.number, start.base.to_string(), start.body.to_string());
    let (mut open, mut stranded, mut seen) = (Vec::new(), None, BTreeSet::new());
    if !start.fork {
        for _ in 0..=stacks::MAX_DEPTH + 1 {
            if at == default_branch || !seen.insert(at.clone()) {
                break;
            }
            let named: BTreeSet<u64> = depends::parse(&body, repo).into_iter().filter(|d| d.repo.is_none()).map(|d| d.number).collect();
            let parent = match known(&at, &named) {
                Some(p) => Parent::Open(p),
                None => parent_of(get, repo, &body, &at)?,
            };
            match parent {
                Parent::Open(p) => {
                    child = p["number"].as_u64().unwrap_or(0);
                    at = p["base"]["ref"].as_str().unwrap_or(&at).to_string();
                    body = p["body"].as_str().unwrap_or("").to_string();
                    open.push(p);
                }
                Parent::Merged(p) => {
                    stranded.get_or_insert((child, Move { from: p["head"]["ref"].as_str().unwrap_or("").to_string(), to: p["base"]["ref"].as_str().unwrap_or("").to_string() }));
                    at = p["base"]["ref"].as_str().unwrap_or(&at).to_string();
                    body = p["body"].as_str().unwrap_or("").to_string();
                }
                _ => break,
            }
        }
    }
    // Only a branch that is where the chain ends is somewhere to move a pull request to.
    let stranded = stranded.filter(|(_, mv)| mv.to == at);
    Ok(Walk { root: at, open, stranded })
}

/// The branch the queue of a pull request lands on.
pub fn root_of(get: &mut dyn FnMut(&Path) -> Answer, f: &Found) -> Result<String, String> {
    walk(get, &f.repo, &f.default_branch, &Start { number: f.number, base: &f.base, body: &f.body, fork: f.fork }, &|_, _| None).map(|w| w.root)
}

/// A map of at most `cap` entries: when it is full, the entry written first goes.
pub struct Bounded<K, V> {
    cap: usize,
    map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K: Hash + Eq + Clone, V> Bounded<K, V> {
    pub fn new(cap: usize) -> Bounded<K, V> {
        Bounded { cap, map: HashMap::new(), order: VecDeque::new() }
    }
    pub fn get(&self, k: &K) -> Option<&V> {
        self.map.get(k)
    }
    pub fn put(&mut self, k: K, v: V) {
        if self.map.insert(k.clone(), v).is_none() {
            self.order.push_back(k);
        }
        while self.map.len() > self.cap {
            let Some(old) = self.order.pop_front() else { break };
            self.map.remove(&old);
        }
    }
    pub fn len(&self) -> usize {
        self.map.len()
    }
    /// Every entry, in no order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.map.iter()
    }
    /// Change every entry in place.
    pub fn for_each_mut(&mut self, mut f: impl FnMut(&K, &mut V)) {
        self.map.iter_mut().for_each(|(k, v)| f(k, v));
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }
    /// Keep only the entries `keep` says yes to.
    pub fn retain(&mut self, mut keep: impl FnMut(&K) -> bool) {
        self.map.retain(|k, _| keep(k));
        self.order.retain(|k| self.map.contains_key(k));
    }
}

impl<K: Hash + Eq + Clone, V> Default for Bounded<K, V> {
    fn default() -> Self {
        Bounded::new(KEPT)
    }
}

/// GET `path` through the process's cache of conditional answers (the reader's `Shared`): a 304 comes back
/// as the kept answer, status 200. Status 0: no answer at all (or the request was held back by a rate limit).
fn get_conditional(shared: &Shared, id: u64, net: &mut dyn Net, path: &Path) -> Answer {
    let key = format!("walk {id:x} {path}");
    let tag = shared.cached_tag(&key);
    let r = net.get(path, tag.as_deref());
    match r.status {
        304 => shared.cached_text(&key).and_then(|t| serde_json::from_str(&t).ok()).map_or_else(|| Answer::new(0, json!({"message": "304 without cache"})), |b| Answer::new(200, b)),
        200 => {
            if let Some(e) = r.etag {
                shared.keep(key, e, r.body.to_string());
            }
            Answer::new(200, r.body)
        }
        s => Answer::new(s, r.body),
    }
}

/// What a pass may spend on finding out queues.
pub struct Budget {
    max: u32,
    window: Duration,
    left: u32,
    began: Instant,
    /// A request was refused for want of budget in this pass.
    pub out: bool,
}

impl Budget {
    pub fn new(max: u32, window: Duration) -> Budget {
        Budget { max, window, left: max, began: Instant::now(), out: false }
    }

    /// A new pass: the budget is whole again.
    pub fn begin(&mut self) {
        self.left = self.max;
        self.began = Instant::now();
        self.out = false;
    }

    /// Whether one more request may be made.
    pub fn take(&mut self) -> bool {
        if self.left == 0 || self.began.elapsed() >= self.window {
            self.out = true;
            return false;
        }
        self.left -= 1;
        true
    }

    pub fn spent(&self) -> bool {
        self.out
    }
}

/// What finding out the queue of a pull request came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolved {
    Root(String),
    /// A request did not go through: asked again in a while.
    Failed(String),
    /// The pass had no more to spend: the next pass does it.
    Later,
}

type Memo = Bounded<(String, u64, String, String), (Result<String, String>, Instant)>;
/// How many pull requests' queues, and how many answers, are kept between passes.
const KEPT: usize = 4096;

/// How long the default branch of a repository is not asked for again.
const DEFAULT_FOR: Duration = Duration::from_secs(600);

/// The queue each labelled pull request belongs to, with a memory between passes of what was asked and what
/// was said.
pub struct Roots {
    /// Whose answers these are in the cache of conditional answers (a hash of the token).
    id: u64,
    token: String,
    memo: Memo,
    said: HashSet<String>,
    budget: Budget,
    defaults: HashMap<String, (String, Instant)>,
    /// How many requests were made.
    pub requests: u64,
}

impl Roots {
    pub fn new(token: &str) -> Roots {
        Roots { id: super::token_id(token), token: token.to_string(), memo: Bounded::new(KEPT), said: HashSet::new(), budget: Budget::new(PASS_REQUESTS, PASS_TIME), defaults: HashMap::new(), requests: 0 }
    }

    /// True the first time it is asked about `what`: what is said about a case is said once.
    pub fn first(&mut self, what: &str) -> bool {
        self.said.insert(what.to_string())
    }

    /// A new pass: what may be spent on it is whole again.
    pub fn begin(&mut self) {
        self.budget.begin();
    }

    /// Whether the pass ran out of what it may spend.
    pub fn spent(&self) -> bool {
        self.budget.spent()
    }

    /// The default branch of the repository, asked again after a while.
    pub fn default_branch(&mut self, shared: &Shared, net: &mut dyn Net, repo: &str) -> Result<String, String> {
        if let Some((b, at)) = self.defaults.get(repo) {
            if at.elapsed() < DEFAULT_FOR {
                return Ok(b.clone());
            }
        }
        let path = Path::repo(repo);
        self.requests += 1;
        let a = get_conditional(shared, self.id, net, &path);
        if a.status != 200 {
            return Err(format!("GET {path}: {} {}", a.status, a.body["message"].as_str().unwrap_or("")));
        }
        let b = a.body["default_branch"].as_str().ok_or_else(|| format!("{repo} has no default branch"))?.to_string();
        self.defaults.insert(repo.to_string(), (b.clone(), Instant::now()));
        Ok(b)
    }

    /// The branch the queue of this pull request lands on (see `walk`). What was found out for the pull
    /// request as GitHub last changed it is kept for a while; what a pass may spend is bounded.
    pub fn resolve(&mut self, shared: &Shared, net: &mut dyn Net, f: &Found) -> Resolved {
        let (id, requests) = (self.id, &mut self.requests);
        resolve_with(&mut self.memo, &mut self.budget, f, &mut |p| {
            *requests += 1;
            get_conditional(shared, id, net, p)
        })
    }

    /// The branches the queues of one repository land on: the base of each labelled pull request that is not a
    /// draft or, for one that stands on another pull request of the repository (it names it with `Depends-On` and
    /// its base is that one's head branch), the branch the bottom of its chain stands on, so a stack is never landed
    /// into the head branch of one of its own members. Says whether every one was told: what could not be (a request
    /// failed, the pass spent what it may on chains) is in `problems`, waits for the next pass, and keeps the
    /// repository from being `settled`.
    pub fn bases(&mut self, shared: &Shared, net: &mut dyn Net, repo: &str, list: &[Labelled], problems: &mut Vec<String>) -> (BTreeSet<String>, bool) {
        let (mut bases, mut complete) = (BTreeSet::new(), true);
        let mut default: Option<Result<String, String>> = None;
        for p in list.iter().filter(|p| !p.draft) {
            // A pull request that names no other pull request of the repository is queued on its own base, at no cost.
            if !depends::parse(&p.body, repo).iter().any(|d| d.repo.is_none()) {
                bases.insert(p.base.clone());
                continue;
            }
            let d = default.get_or_insert_with(|| self.default_branch(shared, net, repo)).clone();
            let found = match d {
                Ok(d) => self.resolve(shared, net, &Found::of(repo, p, &d)),
                Err(e) => Resolved::Failed(e),
            };
            match found {
                Resolved::Root(b) => {
                    bases.insert(b);
                }
                Resolved::Failed(e) => {
                    complete = false;
                    if self.first(&format!("no queue: {repo} #{} {e}", p.number)) {
                        problems.push(format!("{repo} #{}: could not tell which branch its queue lands on, so it waits for the next pass: {e}", p.number));
                    }
                }
                Resolved::Later => complete = false,
            }
        }
        (bases, complete)
    }

    /// The branch the queue of an existing pull request lands on, asked of GitHub with a reader of its own
    /// (`config simulate` has no queue's).
    pub fn queue_base(&mut self, repo: &str, number: u64) -> Result<String, String> {
        let names = super::Names { repo: repo.to_string(), base: String::new(), label: String::new(), build_branch: String::new(), test_branch: String::new(), land_branch: String::new() };
        let (shared, mut reader) = (Shared::default(), super::Reader::new(names, &self.token));
        let path = Path::repo(repo).then("/pulls").num(number);
        let a = get_conditional(&shared, self.id, &mut reader, &path);
        if a.status != 200 {
            return Err(format!("GET {path}: {} {}", a.status, a.body["message"].as_str().unwrap_or("")));
        }
        let pr = a.body;
        let default_branch = self.default_branch(&shared, &mut reader, repo)?;
        let f = Found {
            repo: repo.to_string(),
            number,
            base: pr["base"]["ref"].as_str().unwrap_or("").to_string(),
            body: pr["body"].as_str().unwrap_or("").to_string(),
            default_branch,
            fork: pr["head"]["repo"]["full_name"].as_str().is_none_or(|h| !h.eq_ignore_ascii_case(repo)),
            updated: pr["updated_at"].as_str().unwrap_or("").to_string(),
        };
        match self.resolve(&shared, &mut reader, &f) {
            Resolved::Root(r) => Ok(r),
            Resolved::Failed(e) => Err(e),
            Resolved::Later => Err("too many requests for one pass".to_string()),
        }
    }
}

/// `Roots::resolve` with the requests made by `get`: the memory is keyed by the pull request as GitHub last
/// changed it; a pass that has spent its budget leaves the rest for the next.
fn resolve_with(memo: &mut Memo, budget: &mut Budget, f: &Found, get: &mut dyn FnMut(&Path) -> Answer) -> Resolved {
    let key = (f.repo.clone(), f.number, f.base.clone(), f.updated.clone());
    if let Some((r, at)) = memo.get(&key) {
        let ttl = if r.is_ok() { ROOT_FOR } else { FAILED_FOR };
        if at.elapsed() < ttl {
            return match r {
                Ok(root) => Resolved::Root(root.clone()),
                Err(e) => Resolved::Failed(e.clone()),
            };
        }
    }
    let mut spent = false;
    let r = root_of(
        &mut |p| {
            if budget.take() {
                get(p)
            } else {
                spent = true;
                Answer::new(0, json!({"message": "the pass has no more requests to spend"}))
            }
        },
        f,
    );
    if spent {
        return Resolved::Later;
    }
    memo.put(key, (r.clone(), Instant::now()));
    match r {
        Ok(root) => Resolved::Root(root),
        Err(e) => Resolved::Failed(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(n: u64, base: &str, body: &str) -> Found {
        Found { repo: "o/r".into(), number: n, base: base.into(), body: body.into(), default_branch: "main".into(), fork: false, updated: "2026-01-01T00:00:00Z".into() }
    }
    fn pr(n: u64, head: &str, base: &str, state: &str, merged: bool, body: &str) -> Value {
        json!({"number": n, "state": state, "merged_at": if merged { json!("2026-01-01T00:00:00Z") } else { Value::Null }, "body": body,
               "head": {"ref": head, "repo": {"full_name": "o/r"}}, "base": {"ref": base}})
    }
    /// A repository whose pull requests are these; answers `pulls?...head=o:<branch>` and counts the asks.
    fn repo(prs: Vec<Value>) -> impl FnMut(&Path) -> (Answer, usize) {
        let mut asked = 0;
        move |path: &Path| {
            asked += 1;
            let head = path.as_str().split("head=o%3A").nth(1).and_then(|s| s.split('&').next()).unwrap_or("");
            let list: Vec<Value> = prs.iter().filter(|p| p["head"]["ref"].as_str() == Some(head)).cloned().collect();
            (Answer::new(200, Value::Array(list)), asked)
        }
    }

    #[test]
    fn a_pull_request_of_the_listing_is_found_by_its_branch_and_description() {
        let p = Labelled { number: 4, base: "b2".into(), body: "Depends-On: #3".into(), updated: "2026-02-02T10:00:00Z".into(), fork: true, ..Labelled::default() };
        let f = Found::of("o/a", &p, "main");
        assert_eq!((f.repo.as_str(), f.number, f.base.as_str(), f.body.as_str(), f.default_branch.as_str(), f.fork, f.updated.as_str()), ("o/a", 4, "b2", "Depends-On: #3", "main", true, "2026-02-02T10:00:00Z"));
    }

    #[test]
    fn the_top_of_a_stack_is_queued_on_the_branch_the_bottom_is_based_on_not_on_its_parents_branch() {
        // #1 on main (branch b1), #2 on b1 (branch b2), #3 on b2 (labelled), each naming the one below.
        let mut r = repo(vec![pr(1, "b1", "main", "open", false, ""), pr(2, "b2", "b1", "open", false, "Depends-On: #1")]);
        let top = found(3, "b2", "Depends-On: #2");
        assert_eq!(root_of(&mut |p| r(p).0, &top), Ok("main".to_string()));
        // Two lookups for two links; the default branch ends the walk, which asks nothing more.
        assert_eq!(r(&Path::lit("/x?head=o%3Ab1")).1, 3);
    }

    #[test]
    fn nothing_is_asked_for_a_pull_request_on_the_default_branch_or_naming_no_other_pull_request() {
        let mut r = repo(vec![pr(1, "dev", "main", "open", false, "")]);
        assert_eq!(root_of(&mut |p| r(p).0, &found(5, "main", "Depends-On: #1")), Ok("main".into()));
        // A queue of its own on a branch that merely is another pull request's head: no marker, no stack.
        assert_eq!(root_of(&mut |p| r(p).0, &found(6, "dev", "no marker here")), Ok("dev".into()));
        assert_eq!(r(&Path::lit("/x?head=o%3Adev")).1, 1);
        // A fork's pull request is never a member of a stack.
        let fork = Found { fork: true, ..found(7, "b9", "Depends-On: #1") };
        assert_eq!(root_of(&mut |p| r(p).0, &fork), Ok("b9".into()));
    }

    #[test]
    fn a_pull_request_left_on_the_branch_of_a_merged_one_belongs_to_the_queue_the_merge_went_into() {
        let mut r = repo(vec![pr(1, "b1", "main", "closed", true, "")]);
        assert_eq!(root_of(&mut |p| r(p).0, &found(2, "b1", "Depends-On: #1")), Ok("main".into()));
        // The one below was closed without merging: nothing says where this one belongs.
        let mut r = repo(vec![pr(1, "b1", "main", "closed", false, "")]);
        assert_eq!(root_of(&mut |p| r(p).0, &found(2, "b1", "Depends-On: #1")), Ok("b1".into()));
    }

    #[test]
    fn a_pull_request_whose_queue_could_not_be_told_is_not_queued_on_a_guess() {
        let mut get = |_: &Path| Answer::new(502, json!({"message": "Bad Gateway"}));
        assert!(root_of(&mut get, &found(2, "b1", "Depends-On: #1")).is_err());
    }

    #[test]
    fn a_pull_request_of_a_chain_left_on_a_merged_branch_is_named_with_the_branch_to_point_it_at() {
        let mut r = repo(vec![pr(1, "b1", "main", "closed", true, ""), pr(2, "b2", "b1", "open", false, "Depends-On: #1")]);
        let w = walk(&mut |p| r(p).0, "o/r", "main", &Start { number: 3, base: "b2", body: "Depends-On: #2", fork: false }, &|_, _| None).unwrap();
        // The pull request that stands on the merged one is #2, not the one that was asked about.
        assert_eq!((w.root.as_str(), w.stranded, w.open.len()), ("main", Some((2, Move { from: "b1".into(), to: "main".into() })), 1));
        // A merged branch that is not where the chain ends is not somewhere to move a pull request to.
        let mut r = repo(vec![pr(1, "b1", "dev", "closed", true, "")]);
        let w = walk(&mut |p| r(p).0, "o/r", "main", &Start { number: 2, base: "b1", body: "Depends-On: #1", fork: false }, &|_, _| None).unwrap();
        assert_eq!((w.root.as_str(), w.stranded), ("dev", Some((2, Move { from: "b1".into(), to: "dev".into() }))));
    }

    #[test]
    fn a_link_that_is_known_costs_no_request() {
        let known = |at: &str, named: &BTreeSet<u64>| (at == "b1" && named.contains(&1)).then(|| pr(1, "b1", "main", "open", false, ""));
        let mut asked = 0;
        let w = walk(&mut |_| { asked += 1; Answer::new(200, json!([])) }, "o/r", "main", &Start { number: 2, base: "b1", body: "Depends-On: #1", fork: false }, &known).unwrap();
        assert_eq!((w.root.as_str(), asked, w.open.len()), ("main", 0, 1));
    }

    #[test]
    fn what_was_found_out_is_kept_for_the_pull_request_as_github_last_changed_it() {
        let mut memo: Memo = Bounded::new(10);
        let mut budget = Budget::new(100, Duration::from_secs(60));
        let mut asked = 0;
        let mut gh = repo(vec![pr(1, "b1", "main", "open", false, "")]);
        let f = found(2, "b1", "Depends-On: #1");
        for _ in 0..3 {
            assert_eq!(resolve_with(&mut memo, &mut budget, &f, &mut |p| { asked += 1; gh(p).0 }), Resolved::Root("main".into()));
        }
        assert_eq!(asked, 1);
        // GitHub changed it (a new description may name another pull request): it is found out again.
        let again = Found { updated: "2026-03-03T00:00:00Z".into(), ..f.clone() };
        resolve_with(&mut memo, &mut budget, &again, &mut |p| { asked += 1; gh(p).0 });
        assert_eq!(asked, 2);
    }

    #[test]
    fn a_pass_that_has_spent_its_requests_leaves_the_rest_for_the_next_pass() {
        let mut memo: Memo = Bounded::new(10);
        let mut budget = Budget::new(2, Duration::from_secs(60));
        let mut asked = 0;
        let mut gh = repo(vec![pr(1, "b1", "main", "open", false, ""), pr(2, "b2", "b1", "open", false, "Depends-On: #1"), pr(3, "b3", "b2", "open", false, "Depends-On: #2")]);
        // Two links: both requests fit. A pull request on the default branch costs nothing, whenever it is asked.
        let r = resolve_with(&mut memo, &mut budget, &found(4, "b3", "Depends-On: #3"), &mut |p| { asked += 1; gh(p).0 });
        assert_eq!(r, Resolved::Later);
        assert!(budget.spent());
        let free = resolve_with(&mut memo, &mut budget, &found(9, "main", ""), &mut |_| panic!("no request"));
        assert_eq!(free, Resolved::Root("main".into()));
        // A new pass: the walk is not kept half done, it starts again with a whole budget.
        budget.begin();
        let mut wide = Budget::new(10, Duration::from_secs(60));
        assert_eq!(resolve_with(&mut memo, &mut wide, &found(4, "b3", "Depends-On: #3"), &mut |p| { asked += 1; gh(p).0 }), Resolved::Root("main".into()));
        assert_eq!(asked, 2 + 3);
        // The time of a pass is bounded too.
        let mut late = Budget::new(10, Duration::ZERO);
        assert!(!late.take() && late.spent());
    }

    #[test]
    fn a_failure_to_tell_is_kept_for_a_short_while_so_it_is_not_asked_on_every_pass() {
        let mut memo: Memo = Bounded::new(10);
        let mut budget = Budget::new(100, Duration::from_secs(60));
        let mut asked = 0;
        let f = found(2, "b1", "Depends-On: #1");
        for _ in 0..3 {
            let r = resolve_with(&mut memo, &mut budget, &f, &mut |_: &Path| { asked += 1; Answer::new(502, json!({"message": "Bad Gateway"})) });
            assert!(matches!(r, Resolved::Failed(_)));
        }
        assert_eq!(asked, 1);
    }

    /// A reader that answers what it is told to, in order, and says which ETag each ask carried.
    struct Told(Vec<super::super::labelled::Reply>, Vec<Option<String>>);
    impl Net for Told {
        fn get(&mut self, _path: &Path, etag: Option<&str>) -> super::super::labelled::Reply {
            self.1.push(etag.map(str::to_string));
            self.0.remove(0)
        }
        fn graphql(&mut self, _query: &str, _vars: &Value) -> super::super::labelled::Reply {
            unreachable!("the links of a chain are read over REST")
        }
    }

    #[test]
    fn a_link_is_asked_with_the_etag_the_shared_cache_kept_and_a_304_is_the_kept_answer() {
        use super::super::labelled::Reply;
        let shared = Shared::default();
        let first = Reply { status: 200, etag: Some("\"e1\"".into()), body: json!([{"number": 3}]), bytes: 10 };
        let unchanged = Reply { status: 304, etag: None, body: Value::Null, bytes: 0 };
        let mut net = Told(vec![first, unchanged, Reply::none("down")], Vec::new());
        let (a, b) = (get_conditional(&shared, 7, &mut net, &Path::lit("/repos/o/r/pulls?x")), get_conditional(&shared, 7, &mut net, &Path::lit("/repos/o/r/pulls?x")));
        assert_eq!((a.status, b.status, &b.body), (200, 200, &json!([{"number": 3}])));
        assert_eq!(net.1, vec![None, Some("\"e1\"".to_string())]);
        // Another token's answers are not this one's.
        let c = get_conditional(&shared, 8, &mut net, &Path::lit("/repos/o/r/pulls?x"));
        assert_eq!(c.status, 0);
        assert_eq!(net.1[2], None);
    }

    #[test]
    fn a_map_with_a_bound_forgets_the_oldest_first() {
        let mut m: Bounded<u32, &str> = Bounded::new(2);
        m.put(1, "a");
        m.put(2, "b");
        m.put(2, "b2");
        m.put(3, "c");
        assert_eq!((m.get(&1).copied(), m.get(&2).copied(), m.get(&3).copied(), m.len(), m.is_empty()), (None, Some("b2"), Some("c"), 2, false));
    }
}
