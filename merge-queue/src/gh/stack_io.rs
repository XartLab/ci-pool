//! The GitHub calls behind the order and the stacks. What a pass reads follows the pull requests that
//! carry the label and the chains they stand on, never the open pull requests of the repository, and
//! of those only what changed: the issues listing by label (every page; it says when each pull request
//! last changed), one read of each pull request that is new or changed since it was read, and one
//! lookup per link of a stack. The stacks GitHub keeps are asked for only when a labelled pull
//! request is in a chain. What priority rules look at (the files a pull request changes) is read once
//! per head commit. Pointing a pull request at another base branch is here too.
use super::label_io::{self, Start};
use super::wire::Path;
use super::{Reader, Writer};
use super::verify_io::{failed_note, Seen};
use crate::core::{Labelled, Layout, Move, PrState, Pr, Retarget};
use crate::depends;
use crate::priority::Attrs;
use crate::protect::Answer;
use crate::stacks::{self, NativeStack, Raw, Stacks};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The version of GitHub's API that has the stacks endpoint.
const STACKS_VERSION: &str = "2026-03-10";
/// How long a repository that answered "no stacks here" is not asked again.
const NO_STACKS_FOR: Duration = Duration::from_secs(600);
/// GitHub lists at most 3000 files of a pull request: 30 pages of 100.
const FILE_PAGES: u32 = 30;
/// How long a file list that could not be read, for a reason that may pass, is not asked for again.
const UNREAD_FOR: Duration = Duration::from_secs(60);
/// How long the default branch of the repository is not asked for again.
const DEFAULT_FOR: Duration = Duration::from_secs(600);

/// Whether a pull request carries the label (spelled in any case).
fn has_label(p: &Labelled, label: &str) -> bool {
    p.labels.iter().any(|l| crate::core::same_label(l, label))
}

/// One pull request as `GET /repos/{r}/pulls/{n}` gives it (the ones a chain runs through are read that
/// way). None: it lacks what the queue cannot do without.
pub fn from_pull(p: &Value) -> Option<Labelled> {
    let text = |v: &Value| v.as_str().unwrap_or("").to_string();
    let (head, base) = (p["head"]["repo"]["full_name"].as_str(), p["base"]["repo"]["full_name"].as_str());
    Some(Labelled {
        number: p["number"].as_u64()?,
        title: text(&p["title"]),
        body: text(&p["body"]),
        head: p["head"]["sha"].as_str()?.to_string(),
        head_ref: p["head"]["ref"].as_str()?.to_string(),
        base: p["base"]["ref"].as_str()?.to_string(),
        author: text(&p["user"]["login"]),
        fork: head.is_none_or(|h| base.is_some_and(|b| !h.eq_ignore_ascii_case(b))),
        head_repo: head.unwrap_or("").to_string(),
        maintainer_can_modify: p["maintainer_can_modify"].as_bool() == Some(true),
        draft: p["draft"].as_bool() == Some(true),
        created: text(&p["created_at"]),
        updated: text(&p["updated_at"]),
        labels: p["labels"].as_array().map(|l| l.iter().filter_map(|x| x["name"].as_str().map(str::to_string)).collect()).unwrap_or_default(),
        state: match (p["state"].as_str(), p["merged_at"].is_string()) {
            (_, true) => PrState::Merged,
            (Some("closed"), _) => PrState::Closed,
            _ => PrState::Open,
        },
        ..Labelled::default()
    })
}

/// A pull request as the chain walker (`label_io::walk`) asks for it: its number, base, head branch and description.
fn link_of(p: &Labelled) -> Value {
    json!({"number": p.number, "body": p.body, "base": {"ref": p.base}, "head": {"ref": p.head_ref}})
}

/// What one read of GitHub gave: the pull requests of the queue and of the chains they stand on,
/// the queue each labelled pull request belongs to, the stacks GitHub keeps, whether every request of
/// the read was answered "not modified" or left out (the answers are then the ones of the read before),
/// and the pull requests left on a merged branch.
pub struct Listing {
    pub pulls: Vec<Labelled>,
    pub roots: BTreeMap<u64, String>,
    pub native: Vec<NativeStack>,
    pub same: bool,
    pub stranded: BTreeMap<u64, Move>,
}

/// What a listing came to: the queue, the stacks among the pull requests, and what each pull
/// request is to the priority rules. Worked out once per change of the listing.
struct Decided {
    ready: Vec<Pr>,
    stacks: Stacks,
    bodies: HashMap<u64, String>,
    attrs: BTreeMap<u64, Attrs>,
    stranded: BTreeMap<u64, Move>,
    /// The queued pull requests that carry the label themselves.
    own: BTreeSet<u64>,
}

/// What is known of the files of a pull request at one head commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Known {
    Files(Vec<String>),
    /// The list could not be read in full, and why.
    Unread(String),
}

/// Why a file list could not be read, and whether asking again could help.
#[derive(Debug, PartialEq, Eq)]
pub struct Unread {
    pub why: String,
    pub permanent: bool,
}

/// The files each pull request changes, read once per head commit.
#[derive(Default)]
pub struct Files {
    by_head: HashMap<(u64, String), (Known, Option<Instant>)>,
    /// How many pull requests' files were read from GitHub.
    pub reads: u64,
}

impl Files {
    pub fn get(&self, number: u64, sha: &str) -> Option<Known> {
        match self.by_head.get(&(number, sha.to_string())) {
            Some((k, Some(until))) if Instant::now() >= *until && matches!(k, Known::Unread(_)) => None,
            Some((k, _)) => Some(k.clone()),
            None => None,
        }
    }
    pub fn put(&mut self, number: u64, sha: &str, known: Known, retry_after: Option<Duration>) {
        self.reads += 1;
        self.by_head.insert((number, sha.to_string()), (known, retry_after.map(|d| Instant::now() + d)));
    }
    /// Forget the pull requests that are no longer open at the commit they were read at.
    pub fn keep(&mut self, open: &BTreeMap<u64, String>) {
        self.by_head.retain(|(n, sha), _| open.get(n) == Some(sha));
    }
}

/// What the reader keeps for the stacks and the order between two reads.
#[derive(Default)]
pub struct StackIo {
    /// Read stacks (and the chains of the labelled pull requests).
    pub on: bool,
    /// A rule looks at the files a pull request changes.
    pub files: bool,
    /// The files read so far, by pull request and head commit.
    pub cache: Files,
    /// How many times a listing was worked out (it is not when GitHub says nothing changed).
    pub decisions: u64,

    decided: Option<Decided>,
    native: Vec<NativeStack>,
    off_until: Option<Instant>,
    default_branch: Option<(String, Instant)>,
    /// What was last said about the stacks lookup failing, so it is said once.
    said: Option<String>,
    /// What was last said about a change of base that did not go through, so it is said once.
    said_base: Option<String>,
    /// What was last said about chains left for the next pass, so it is said once.
    said_later: Option<String>,
    /// What was found about the chain below each labelled pull request (see `chains`).
    pub walks: label_io::Bounded<u64, Walked>,
    /// The last member number read in rotation (see `next_members`).
    pub(super) cursor: u64,
    /// What was last said about the verification failing, so it is said once.
    pub(super) said_look: Option<String>,
    /// The listing the last decision was worked out from, and the pass the rotation last ran in.
    listed: Option<Arc<Vec<Labelled>>>,
    pub(super) rotated: Option<u64>,
}

/// Whether `what` is news: true the first time and again once something else was said in between.
fn news(last: &mut Option<String>, what: &str) -> bool {
    let new = last.as_deref() != Some(what);
    if new {
        *last = Some(what.to_string());
    }
    new
}

impl StackIo {
    /// What the settings say of the queue: whether it reads stacks, and whether a rule looks at the files.
    pub fn from_settings(q: &queue_settings::Settings) -> StackIo {
        StackIo { on: q.stacks, files: crate::priority::rules(&q.priority_rules).map(|r| crate::priority::wants_files(&r)).unwrap_or(false), ..StackIo::default() }
    }

    /// Work a listing out into the queue, the stacks and the attributes the rules read, unless
    /// GitHub said nothing changed since the last one: then the last answer stands. Says whether
    /// it was worked out.
    pub fn settle(&mut self, read: Listing, base: &str, label: &str, repo: &str) -> bool {
        if read.same && self.decided.is_some() {
            return false;
        }
        let (ready, stacks, own) = queue_of(&read.pulls, base, label, repo, self.on, &read.native, Some(&read.roots));
        let bodies = read.pulls.iter().map(|p| (p.number, p.body.clone())).collect();
        let attrs = read.pulls.iter().map(|p| (p.number, attrs_of(p))).collect();
        let open = read.pulls.iter().map(|p| (p.number, p.head.clone())).collect();
        self.cache.keep(&open);
        self.decisions += 1;
        self.decided = Some(Decided { ready, stacks, bodies, attrs, stranded: read.stranded, own });
        true
    }

    /// The description of a pull request of the last listing, a chain member's too (what `Depends-On:` is
    /// read from); empty for one it does not know.
    pub fn body_of(&self, number: u64) -> &str {
        self.decided.as_ref().and_then(|d| d.bodies.get(&number)).map_or("", String::as_str)
    }

    pub(super) fn below(&self, number: u64) -> Vec<u64> {
        self.decided.as_ref().map_or_else(Vec::new, |d| d.stacks.below(number))
    }

    /// Members queued by the label above them are known to the stack walk only.
    pub(super) fn member_facts(&self, number: u64) -> Option<crate::core::Facts> {
        let d = self.decided.as_ref()?;
        let member = d.stacks.members.get(&number)?;
        let a = d.attrs.get(&number)?;
        Some(crate::core::Facts { number, base: member.base_ref.clone(), author: a.author.clone(), labels: a.labels.clone(), ..Default::default() })
    }

    /// The queue as of the last listing.
    pub fn ready(&self) -> Vec<Pr> {
        self.decided.as_ref().map(|d| d.ready.clone()).unwrap_or_default()
    }
}

/// An open pull request of the list as the stacks look at it.
fn raw_of(p: &Labelled, repo: &str) -> Raw {
    Raw {
        number: p.number,
        head_sha: p.head.clone(),
        head_ref: p.head_ref.clone(),
        base_ref: p.base.clone(),
        draft: p.draft,
        fork: p.fork,
        deps: depends::parse(&p.body, repo).into_iter().filter(|d| d.repo.is_none()).map(|d| d.number).collect(),
    }
}

/// Whether a pull request of GitHub's own answer carries the label.
fn labelled(p: &Value, label: &str) -> bool {
    p["labels"].as_array().is_some_and(|l| l.iter().any(|x| x["name"].as_str().is_some_and(|n| crate::core::same_label(n, label))))
}

/// The pull requests in the queue and the stacks among the listed ones. In the queue: open, not a
/// draft, carrying the label, and based on the queue's branch or a member of a stack that ends
/// on it; and, when `stacks` is on, the members below one of those that are open (labelling the
/// top of a stack queues all of it). Lowest number first.
pub fn ready_from(pulls: &[Labelled], base: &str, label: &str, repo: &str, on: bool, native: &[NativeStack]) -> (Vec<Pr>, Stacks) {
    ready_with(pulls, base, label, repo, on, native, None)
}

/// `ready_from`, with the queue each labelled pull request belongs to (see `label_io::walk`): a labelled
/// pull request is in this queue only if `roots` says this queue is the one it belongs to, so it is in
/// exactly one queue. One that is not in `roots` (its chain could not be followed) is in none.
pub fn ready_with(pulls: &[Labelled], base: &str, label: &str, repo: &str, on: bool, native: &[NativeStack], roots: Option<&BTreeMap<u64, String>>) -> (Vec<Pr>, Stacks) {
    let (prs, stacks, _) = queue_of(pulls, base, label, repo, on, native, roots);
    (prs, stacks)
}

/// `ready_with`, and which of the queued pull requests carry the label themselves (the others are queued
/// for the ones above them).
fn queue_of(pulls: &[Labelled], base: &str, label: &str, repo: &str, on: bool, native: &[NativeStack], roots: Option<&BTreeMap<u64, String>>) -> (Vec<Pr>, Stacks, BTreeSet<u64>) {
    let raws: Vec<Raw> = pulls.iter().map(|p| raw_of(p, repo)).collect();
    let stacks = if on { Stacks::detect(&raws, base).with_native(native) } else { Stacks { root: base.to_string(), ..Stacks::default() } };
    let own: BTreeSet<u64> = pulls
        .iter()
        .filter(|p| has_label(p, label) && !p.draft)
        .filter(|p| (p.base == base || stacks.is_member(p.number)) && roots.is_none_or(|r| r.get(&p.number).is_some_and(|r| r == base)))
        .map(|p| p.number)
        .collect();
    let queued: BTreeSet<u64> = own.iter().copied().chain(stacks.propagate(&own)).collect();
    let prs = queued.iter().filter_map(|n| raws.iter().find(|r| r.number == *n)).map(|r| Pr { number: r.number, head_sha: r.head_sha.clone() }).collect();
    (prs, stacks, own)
}

fn attrs_of(p: &Labelled) -> Attrs {
    Attrs { labels: p.labels.clone(), author: p.author.clone(), title: p.title.clone(), files: None, updated: p.updated.clone() }
}

/// What the shared reader gives (`Reader::labelled_all`), for the tests of the chain code: the issues listing of
/// the label and one read of each pull request, over the fake REST of a test.
#[cfg(test)]
pub(crate) fn labelled_all(get: &mut dyn FnMut(&Path) -> Answer, repo: &str, label: &str) -> Result<Vec<Labelled>, String> {
    let mut ask = |path: &Path| -> Result<Value, String> {
        let a = get(path);
        match a.status {
            200 => Ok(a.body),
            s => Err(format!("GET {path}: {s} {}", a.body["message"].as_str().unwrap_or(""))),
        }
    };
    let mut numbers: BTreeSet<u64> = BTreeSet::new();
    super::walk("labelled issues", "reduce the listing", |page| {
        let list = ask(&Path::repo(repo).then("/issues").query("state", "open").query("labels", label).query("sort", "created").query("direction", "asc").query("per_page", "100").query_num("page", u64::from(page)))?;
        let items = list.as_array().ok_or("missing issues list")?;
        numbers.extend(items.iter().filter(|i| i.get("pull_request").is_some()).filter_map(|i| i["number"].as_u64()));
        Ok(if items.len() < 100 { super::paging::Step::Done(()) } else { super::paging::Step::more(items) })
    })?;
    let mut pulls = Vec::new();
    for n in &numbers {
        let p = ask(&Path::repo(repo).then("/pulls").num(*n))?;
        if p["state"].as_str().is_none_or(|s| s == "open") {
            pulls.extend(from_pull(&p));
        }
    }
    Ok(pulls)
}

/// What the chains below the labelled pull requests came to.
pub struct Fetched {
    /// The labelled pull requests and the open ones of the chains below them.
    pub pulls: Vec<Labelled>,
    /// The queue each labelled pull request belongs to: the branch the bottom of its chain stands on.
    /// One whose chain could not be followed this pass (a request failed, or the pass spent what it may)
    /// is not here, and is in no queue until it is.
    pub roots: BTreeMap<u64, String>,
    /// Some labelled pull request stands on another (the stacks GitHub keeps are then worth asking for).
    pub chain: bool,
    /// Pull requests (a labelled one, or one of a chain) left on the branch of one that merged into the
    /// queue they belong to, with what to do about it.
    pub stranded: BTreeMap<u64, Move>,
    /// The labelled pull requests whose chain was left for the next pass, and why.
    pub later: BTreeMap<u64, String>,
    /// How many requests the chains took.
    pub requests: u64,
}

/// What a pass may spend on following chains: requests and time. Chains are followed by
/// conditional requests (the reader's `answer`), a link is asked once per pass whatever number of
/// pull requests stand on it, and what is not followed within the budget waits for the next pass.
const LINK_REQUESTS: u32 = 120;
const LINK_TIME: Duration = Duration::from_secs(25);
/// How long what was found about a chain is believed without asking again (and unless the pull
/// request changed or something the queue wrote touched it): a lower member may have merged meanwhile.
pub const WALK_FOR: Duration = Duration::from_secs(1800);
/// How many passes in a row a chain that could not be followed (a request failed) is tried before a
/// person is told.
pub const NEED_AFTER: u32 = 3;

/// What was found about the chain below a labelled pull request, and when, for the pull request as it
/// then was (its base branch and the stamp GitHub gave it).
pub struct Walked {
    pub(super) stamp: String,
    /// When the chain was last asked about (found out, or tried).
    pub(super) at: Instant,
    /// What was found, the last time it could be: None, nothing yet.
    pub(super) walk: Option<label_io::Walk>,
    /// Something the queue wrote touched the pull request or what its chain runs through: what was found is
    /// asked again, but stands until it is.
    pub(super) dirty: bool,
    /// How many passes in a row asking failed (not: had no budget for it), and what the last one said.
    pub(super) fails: u32,
    pub(super) why: String,
    /// The open pull requests the chain runs through, as they were when it was found: what a person's change
    /// to one of them is compared with (`StackIo::saw`).
    pub(super) members: Vec<Seen>,
}

impl StackIo {
    /// What the queue wrote has changed these pull requests (one was taken out, pointed at another base,
    /// landed): the chains found for them, and for the pull requests whose chain runs through them, are
    /// asked again before anything else that was found, and stand until they are. Nothing else is touched.
    pub fn touched(&mut self, prs: &[u64]) {
        self.walks.for_each_mut(|n, w| {
            let through = w.walk.as_ref().is_some_and(|k| k.open.iter().any(|q| q["number"].as_u64().is_some_and(|m| prs.contains(&m))) || k.stranded.as_ref().is_some_and(|(c, _)| prs.contains(c)));
            if prs.contains(n) || through {
                w.dirty = true;
            }
        });
    }

    /// The chains that keep failing to be followed, for a person.
    pub fn walk_needs(&self) -> Vec<crate::core::stack::Need> {
        let mut out: Vec<(u64, crate::core::stack::Need)> = self
            .walks
            .iter()
            .filter(|(_, w)| w.fails >= NEED_AFTER)
            .map(|(n, w)| {
                let meanwhile = if w.walk.is_some() { "the last answer found stands" } else { "it is in no queue until it is" };
                (*n, crate::core::stack::Need {
                    pr: Some(*n),
                    what: format!("the chain below #{n} could not be followed {} passes in a row ({}): {meanwhile}", w.fails, w.why),
                    fix: "the queue asks again every pass; if it stays, check that GitHub answers and that the token can read the repository's pull requests".to_string(),
                })
            })
            .collect();
        out.sort_by_key(|(n, _)| *n);
        out.into_iter().map(|(_, n)| n).collect()
    }
}

/// Who is asked about first: what was never found (those never tried before those that were tried and
/// failed, the one tried longest ago first), then what the pull request's change or a write left stale, then
/// what was found out longest ago.
fn ask_order(w: Option<&Walked>, stamp: &str) -> (u8, Option<Instant>) {
    match w {
        None => (0, None),
        Some(w) if w.walk.is_none() => (0, Some(w.at)),
        Some(w) if w.dirty || w.stamp != stamp => (1, Some(w.at)),
        Some(w) => (2, Some(w.at)),
    }
}

/// The queue each of `labelled` belongs to, and the open pull requests below them (see
/// `label_io::walk`, which says which queue a pull request is in for the queue that finds it as well as
/// for the one that reads it). With `on` off nothing is below anything. What is found stands until the
/// pull request changes, something the queue wrote touches it (`StackIo::touched`), or `fresh_for`
/// (`WALK_FOR`) has passed, so a pass that nothing changed asks nothing, and a write asks again only
/// for what it touched. What has to be asked costs the links of the chains that are not themselves
/// labelled, at most `LINK_REQUESTS` a pass: first what was never found, then what changed or was touched,
/// then what was found out longest ago. A chain that cannot be followed this pass (a request failed, or
/// the budget is spent) keeps what was last found, if anything was; a labelled pull request with nothing
/// found yet is in no queue until it is.
pub fn chains(get: &mut dyn FnMut(&Path) -> Answer, labelled: &[Labelled], repo: &str, default_branch: &str, on: bool, walks: &mut label_io::Bounded<u64, Walked>, fresh_for: Duration) -> Fetched {
    let mut all: BTreeMap<u64, Labelled> = labelled.iter().map(|p| (p.number, p.clone())).collect();
    let stamps: BTreeMap<u64, String> = all.values().map(|p| (p.number, format!("{}\n{}", p.base, p.updated))).collect();
    let mut tops: Vec<u64> = all.keys().copied().collect();
    walks.retain(|n| all.contains_key(n));
    tops.sort_by_key(|n| ask_order(walks.get(n), &stamps[n]));
    let (mut chain, mut roots, mut stranded, mut later) = (false, BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    let (mut budget, mut asked, mut requests) = (label_io::Budget::new(LINK_REQUESTS, LINK_TIME), HashMap::<String, Answer>::new(), 0u64);
    for n in tops {
        let (base, body, fork) = (all[&n].base.clone(), all[&n].body.clone(), all[&n].fork);
        if !on {
            roots.insert(n, base);
            continue;
        }
        let stamp = stamps[&n].clone();
        let kept = walks.get(&n).map(|w| (w.walk.is_some() && !w.dirty && w.stamp == stamp && w.at.elapsed() < fresh_for, w.walk.clone()));
        let walk = match kept {
            Some((true, Some(w))) => Ok(w),
            _ => {
                let known = |at: &str, named: &BTreeSet<u64>| all.values().find(|q| q.number != n && named.contains(&q.number) && q.head_ref == at).map(link_of);
                let mut out_of_budget = false;
                let got = label_io::walk(
                    &mut |p| {
                        if let Some(a) = asked.get(p.as_str()) {
                            return a.clone();
                        }
                        if !budget.take() {
                            out_of_budget = true;
                            return Answer::new(0, json!({"message": "the pass has no more requests to spend on chains"}));
                        }
                        requests += 1;
                        let a = get(p);
                        asked.insert(p.to_string(), a.clone());
                        a
                    },
                    repo,
                    default_branch,
                    &Start { number: n, base: &base, body: &body, fork },
                    &known,
                );
                match got {
                    Ok(w) => {
                        let members = w
                            .open
                            .iter()
                            .filter_map(|q| {
                                let k = q["number"].as_u64()?;
                                let l = all.get(&k).cloned().or_else(|| from_pull(q))?;
                                Some(Seen { number: k, base: l.base, head: l.head })
                            })
                            .collect();
                        walks.put(n, Walked { stamp: stamp.clone(), at: Instant::now(), walk: Some(w.clone()), dirty: false, fails: 0, why: String::new(), members });
                        Ok(w)
                    }
                    Err(e) => {
                        let old = kept.and_then(|(_, w)| w);
                        if !out_of_budget {
                            // A request failed: that is a try, counted, and the next pass asks others first.
                            let (was, dirty, fails, members) = walks.get(&n).map_or((stamp.clone(), false, 0, Vec::new()), |w| (w.stamp.clone(), w.dirty, w.fails, w.members.clone()));
                            walks.put(n, Walked { stamp: was, at: Instant::now(), walk: old.clone(), dirty, fails: fails + 1, why: e.clone(), members });
                        }
                        // What was last found stands until the chain can be followed again.
                        old.ok_or(if out_of_budget { "the pass spent what it may on chains".to_string() } else { e })
                    }
                }
            }
        };
        match walk {
            Ok(w) => {
                chain |= !w.open.is_empty();
                for q in w.open {
                    if let Some(k) = q["number"].as_u64() {
                        if let (std::collections::btree_map::Entry::Vacant(v), Some(l)) = (all.entry(k), from_pull(&q)) {
                            v.insert(l);
                        }
                    }
                }
                if let Some((child, mv)) = w.stranded {
                    stranded.insert(child, mv);
                }
                roots.insert(n, w.root);
            }
            Err(why) => {
                later.insert(n, why);
            }
        }
    }
    Fetched { pulls: all.into_values().collect(), roots, chain, stranded, later, requests }
}

/// The files a pull request changes: every page GitHub lists (3000 files at most). Not an error
/// for the queue: what is returned says why the list is not whole.
pub fn read_files(get: &mut dyn FnMut(&Path) -> Answer, repo: &str, number: u64) -> Result<Vec<String>, Unread> {
    let mut all = Vec::new();
    use super::paging::{walk, Cut, Step};
    walk(FILE_PAGES, |page| {
        let path = Path::repo(repo).then("/pulls").num(number).then("/files").query("per_page", "100").query_num("page", u64::from(page));
        let a = get(&path);
        if a.status != 200 {
            return Err(Unread { why: format!("its changed files could not be read ({} {})", a.status, a.body["message"].as_str().unwrap_or("")), permanent: false });
        }
        let list = a.body.as_array().ok_or_else(|| Unread { why: "missing changed files list".into(), permanent: false })?;
        all.extend(list.iter().filter_map(|f| f["filename"].as_str().map(str::to_string)));
        Ok(if list.len() < 100 { Step::Done(()) } else { Step::more(list) })
    }, |cut| Unread {
        permanent: matches!(cut, Cut::Ceiling),
        why: cut.why("changed files", || format!("it changes more than {} files, which is more than GitHub lists", FILE_PAGES * 100)),
    })?;
    Ok(all)
}

/// What the file lists of these pull requests are: from the cache by head commit, else read.
fn layout_of(st: &mut StackIo, get: &mut dyn FnMut(&Path) -> Answer, repo: &str, prs: &[Pr]) -> Layout {
    let Some(d) = st.decided.as_ref() else { return Layout::default() };
    let (mut attrs, stacks, stranded) = (d.attrs.clone(), d.stacks.clone(), d.stranded.clone());
    let mut unread = BTreeMap::new();
    if st.files {
        for p in prs {
            let known = match st.cache.get(p.number, &p.head_sha) {
                Some(k) => k,
                None => {
                    let (k, retry) = match read_files(get, repo, p.number) {
                        Ok(f) => (Known::Files(f), None),
                        Err(u) => (Known::Unread(u.why), (!u.permanent).then_some(UNREAD_FOR)),
                    };
                    st.cache.put(p.number, &p.head_sha, k.clone(), retry);
                    k
                }
            };
            match known {
                Known::Files(f) => attrs.entry(p.number).or_default().files = Some(f),
                Known::Unread(why) => {
                    unread.insert(p.number, why);
                }
            }
        }
    }
    Layout { attrs, stacks, stranded, unread, own: d.own.clone(), labelled: BTreeMap::new() }
}

/// What the stacks lookup came to.
pub struct Native {
    pub stacks: Vec<NativeStack>,
    /// The repository has no such endpoint: it is not asked again for a while.
    pub off: bool,
    /// What to tell a person: the last answer stands, and why it could not be renewed.
    pub report: Option<String>,
}

/// Read GitHub's answer to the stacks lookup. Only "no such endpoint" (404, 400) means there are no
/// stacks; a refusal (401, 403), a rate limit (429), a server failure or no answer keeps what was
/// known and is reported.
pub fn native_outcome(status: u16, body: &Value, known: &[NativeStack]) -> Native {
    match status {
        200 => Native { stacks: stacks::native_from(body), off: false, report: None },
        400 | 404 => Native { stacks: Vec::new(), off: true, report: None },
        s => Native {
            stacks: known.to_vec(),
            off: false,
            report: Some(format!("GitHub's stacks could not be read ({}{}): the last answer stands", if s == 0 { "no answer".to_string() } else { s.to_string() }, body["message"].as_str().map(|m| format!(", {m}")).unwrap_or_default())),
        },
    }
}


impl Reader {
    /// The default branch of the repository, asked again after a while.
    fn default_branch_known(&mut self) -> Result<String, String> {
        if let Some((b, at)) = &self.stack.default_branch {
            if at.elapsed() < DEFAULT_FOR {
                return Ok(b.clone());
            }
        }
        let b = self.default_branch()?;
        self.stack.default_branch = Some((b.clone(), Instant::now()));
        Ok(b)
    }

    /// The pull requests in the queue: the labelled ones of the repository's one read (`labelled_all`), the
    /// chains below them (`chains`) and what they make of the queue (`ready_with`). The answers are asked with
    /// ETags: when every one is "not modified", what was worked out from them last time stands and nothing
    /// is worked out again.
    pub fn ready(&mut self) -> Result<Vec<Pr>, String> {
        self.prune_bodies();
        let default = if self.stack.on { self.default_branch_known()? } else { String::new() };
        let (repo, base, label, on) = (self.names.repo.clone(), self.names.base.clone(), self.names.label.clone(), self.stack.on);
        let all = self.labelled_all()?;
        // The listing is the same as the last one worked out from (a change of it is a change of the queue).
        let same_listing = self.stack.listed.as_ref().is_some_and(|p| Arc::ptr_eq(p, &all) || **p == *all);
        self.stack.listed = Some(all.clone());
        if on && self.stack.rotated != Some(self.shared.pass()) {
            self.stack.rotated = Some(self.shared.pass());
            self.verify_rotation();
        }
        let (calls, unchanged) = (self.calls, self.not_modified);
        let mut walks = std::mem::take(&mut self.stack.walks);
        let f = chains(&mut |p| self.answer(p), &all, &repo, &default, on, &mut walks, WALK_FOR);
        self.stack.walks = walks;
        let said: Vec<String> = f.later.iter().map(|(n, why)| format!("#{n}: {why}")).collect();
        if !said.is_empty() && news(&mut self.stack.said_later, &said.join("; ")) {
            self.note = Some(format!("the chain below a labelled pull request could not be followed, so it is in no queue for now and is tried again next pass: {}", said.join("; ")));
        }
        if said.is_empty() {
            self.stack.said_later = None;
        }
        let native = if on && f.chain { self.native_stacks() } else { Vec::new() };
        let asked = self.calls - calls;
        let same = same_listing && asked == self.not_modified - unchanged;
        self.stack.settle(Listing { pulls: f.pulls, roots: f.roots, native, same, stranded: f.stranded }, &base, &label, &repo);
        Ok(self.stack.ready())
    }

    /// Write the state where the queue keeps it (a dry run keeps none).
    pub fn checkpoint(&self, state: &crate::core::State) -> Result<(), String> {
        match &self.state_path {
            Some(p) => crate::keep::Keep::state(&crate::keep::Disk, p, state),
            None => Ok(()),
        }
    }

    /// The stacks GitHub keeps, as of the last good answer (see `native_outcome`).
    fn native_stacks(&mut self) -> Vec<NativeStack> {
        if self.stack.off_until.is_some_and(|t| Instant::now() < t) {
            return Vec::new();
        }
        let a = self.answer_as(&Path::repo(&self.names.repo).then("/stacks").query("per_page", "100"), Some(STACKS_VERSION));
        let o = native_outcome(a.status, &a.body, &self.stack.native);
        self.stack.native = o.stacks;
        if o.off {
            self.stack.off_until = Some(Instant::now() + NO_STACKS_FOR);
        }
        match o.report {
            Some(r) if self.stack.said.as_deref() != Some(r.as_str()) => {
                self.note = Some(r.clone());
                self.stack.said = Some(r);
            }
            Some(_) => {}
            None => self.stack.said = None,
        }
        self.stack.native.clone()
    }

    /// What the priority rules look at in the pull requests of the last read (the files of `prs`
    /// only when a rule asks for them, and each pull request's once per head commit), the stacks
    /// among them, and the pull requests left on a merged branch. Never an error: a file list that
    /// cannot be read in full is said in `unread`.
    pub fn layout(&mut self, prs: &[Pr]) -> Result<Layout, String> {
        let repo = self.names.repo.clone();
        let mut st = std::mem::take(&mut self.stack);
        let mut l = layout_of(&mut st, &mut |p| self.answer(p), &repo, prs);
        self.stack = st;
        // When the queue's label was put on, from the listing that was read anyway: no request.
        let label = self.names.label.clone();
        l.labelled = prs.iter().filter_map(|p| Some((p.number, self.listed(p.number)?.label_time(&label)?.to_string()))).collect();
        Ok(l)
    }
}

impl Reader {
    /// A GraphQL request whose answer is given whole, `errors` included (a pull request that does not exist
    /// is one), sent through the same hold on GitHub's rate limits as every other request of the reader.
    fn graphql_whole(&mut self, query: &str, vars: &Value) -> Result<Value, String> {
        let r = self.post_graphql(query, vars);
        if r.status != 200 {
            return Err(r.failure("graphql"));
        }
        Ok(r.body)
    }

    /// The rotation of this pass (see `StackIo::rotate`). A failed read is said once and does not stop the pass.
    pub(super) fn verify_rotation(&mut self) {
        let repo = self.names.repo.clone();
        let mut st = std::mem::take(&mut self.stack);
        let rotated = st.rotate(&mut |q, v| self.graphql_whole(q, v), &repo);
        self.stack = st;
        match rotated {
            Ok(r) => match failed_note(&r) {
                None => self.stack.said_look = None,
                Some(said) => {
                    if news(&mut self.stack.said_look, &said) {
                        self.note = Some(said);
                    }
                }
            },
            Err(e) => {
                if news(&mut self.stack.said_look, &e) {
                    self.note = Some(format!("the pull requests chains run through could not be read to see whether a person changed them, tried again next pass: {e}"));
                }
            }
        }
    }

    /// Whether the pull request is open and carries the queue's label, read from GitHub (a conditional
    /// request, so an unchanged answer costs nothing). A pull request GitHub does not know has none.
    pub fn carries_label(&mut self, pr: u64) -> Result<bool, String> {
        let path = Path::repo(&self.names.repo).then("/pulls").num(pr);
        let now = self.answer(&path);
        carries(now.status, &now.body, &self.names.label).map_err(|e| format!("GET {path}: {e}"))
    }
}

/// What GitHub's answer for one pull request says about the label: open and labelled. A pull request
/// GitHub does not know has none; any other answer says nothing.
fn carries(status: u16, body: &Value, label: &str) -> Result<bool, String> {
    match status {
        200 => Ok(body["state"].as_str() == Some("open") && labelled(body, label)),
        404 => Ok(false),
        s => Err(format!("{s} {}", body["message"].as_str().unwrap_or(""))),
    }
}

/// Whether a pull request still needs to be moved from `mv.from` to `mv.to`: it is open and still on
/// the branch of the pull request that landed. One that merged, was closed, or was moved by a person
/// needs nothing: what was owed for it is dropped.
pub fn still_owed(pr: &Value, mv: &Move) -> bool {
    pr["state"].as_str() == Some("open") && !pr["merged_at"].is_string() && pr["base"]["ref"].as_str() == Some(mv.from.as_str())
}

impl Writer {
    /// Point a pull request at another base branch. The pull request is read first: if it merged, was
    /// closed, or no longer stands on `mv.from`, there is nothing to do (`Retarget::Gone`). A refusal
    /// of GitHub's (the pull request or the branch is not there, or the change is not allowed) is an
    /// answer; a call that did not go through (no answer, a failure on GitHub's side, a rate limit) is
    /// an error to try again.
    pub fn set_base(&mut self, pr: u64, mv: &Move) -> Result<Retarget, String> {
        let path = Path::repo(&self.0.names.repo).then("/pulls").num(pr);
        self.0.stack.touched(&[pr]);
        let now = self.0.answer(&path);
        if now.status != 200 {
            return Err(format!("GET {path}: {} {}", now.status, now.body["message"].as_str().unwrap_or("")));
        }
        if !still_owed(&now.body, mv) {
            return Ok(Retarget::Gone);
        }
        let done = match self.send("PATCH", &path, Some(json!({"base": mv.to}))) {
            Ok((200, _)) => Ok(Retarget::Done),
            Ok((s @ (400 | 404 | 409 | 422), v)) => Ok(Retarget::Refused(format!("{s} {}", v["message"].as_str().unwrap_or("")))),
            Ok((s, v)) => Err(format!("PATCH {path}: {s} {}", v["message"].as_str().unwrap_or(""))),
            Err(e) => Err(e),
        };
        // A change that keeps failing is said once, not every pass: the queue tries again by itself.
        match &done {
            Err(e) if news(&mut self.0.stack.said_base, e) => self.0.note = Some(format!("pointing #{pr} at {} did not go through, it is tried again every pass: {e}", mv.to)),
            Err(_) => {}
            Ok(_) => self.0.stack.said_base = None,
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr(n: u64, base: &str, head: &str, draft: bool, labels: &[&str], body: &str) -> Value {
        json!({"number": n, "state": "open", "draft": draft, "title": format!("title {n}"), "user": {"login": "alice"}, "body": body,
               "base": {"ref": base, "repo": {"full_name": "o/r"}}, "head": {"sha": format!("s{n}"), "ref": head, "repo": {"full_name": "o/r"}},
               "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>()})
    }
    fn numbers(v: &[Pr]) -> Vec<u64> {
        v.iter().map(|p| p.number).collect()
    }
    /// The pull requests of these answers of GitHub's, as the list of labelled ones gives them.
    fn lab(pulls: &[Value]) -> Vec<Labelled> {
        pulls.iter().filter_map(from_pull).collect()
    }
    fn ready_from(pulls: &[Value], base: &str, label: &str, repo: &str, on: bool, native: &[NativeStack]) -> (Vec<Pr>, Stacks) {
        super::ready_from(&lab(pulls), base, label, repo, on, native)
    }
    fn attrs_of(p: &Value) -> Attrs {
        super::attrs_of(&from_pull(p).unwrap())
    }

    fn stack_pulls() -> Vec<Value> {
        vec![pr(1, "main", "b1", false, &[], ""), pr(2, "b1", "b2", false, &[], "Depends-On: #1"), pr(3, "b2", "b3", false, &["ready-to-merge"], "text\nDepends-On: #2\n"), pr(4, "main", "b4", false, &[], "")]
    }

    #[test]
    fn the_label_of_one_pull_request_is_read_as_present_gone_or_unknown() {
        let on = pr(3, "main", "b3", false, &["Ready-To-Merge"], "");
        assert_eq!(carries(200, &on, "ready-to-merge"), Ok(true));
        assert_eq!(carries(200, &pr(3, "main", "b3", false, &["bug"], ""), "ready-to-merge"), Ok(false));
        let mut closed = on.clone();
        closed["state"] = json!("closed");
        assert_eq!(carries(200, &closed, "ready-to-merge"), Ok(false));
        assert_eq!(carries(404, &json!({"message": "Not Found"}), "ready-to-merge"), Ok(false));
        // An answer that is not an answer says nothing, so the debt is neither dropped nor paid on it.
        assert_eq!(carries(502, &json!({"message": "Bad Gateway"}), "ready-to-merge"), Err("502 Bad Gateway".to_string()));
        assert!(carries(0, &json!({"message": "timed out"}), "ready-to-merge").is_err());
    }

    #[test]
    fn ready_needs_the_label_the_base_and_no_draft() {
        let pulls = vec![pr(9, "main", "b9", false, &["Ready-To-Merge"], ""), pr(3, "main", "b3", false, &["bug", "ready-to-merge"], ""), pr(4, "main", "b4", true, &["ready-to-merge"], ""), pr(5, "dev", "b5", false, &["ready-to-merge"], ""), pr(6, "main", "b6", false, &["bug"], "")];
        let (got, _) = ready_from(&pulls, "main", "ready-to-merge", "o/r", true, &[]);
        assert_eq!(numbers(&got), vec![3, 9]);
        assert_eq!(got[0].head_sha, "s3");
        let (off, _) = ready_from(&pulls, "main", "ready-to-merge", "o/r", false, &[]);
        assert_eq!(numbers(&off), vec![3, 9]);
    }

    #[test]
    fn labelling_the_top_of_a_stack_queues_all_of_it_and_nothing_above_or_beside() {
        let (got, stacks) = ready_from(&stack_pulls(), "main", "ready-to-merge", "o/r", true, &[]);
        assert_eq!(numbers(&got), vec![1, 2, 3]);
        assert_eq!(stacks.below(3), vec![1, 2]);
        // The same list with the stack switched off: #3 is based on another branch and is not seen.
        let (off, none) = ready_from(&stack_pulls(), "main", "ready-to-merge", "o/r", false, &[]);
        assert!(off.is_empty() && none.members.is_empty());
        // Labelling the middle one queues it and what is below, not the top.
        let mut v = stack_pulls();
        v[2] = pr(3, "b2", "b3", false, &[], "Depends-On: #2");
        v[1] = pr(2, "b1", "b2", false, &["ready-to-merge"], "Depends-On: #1");
        assert_eq!(numbers(&ready_from(&v, "main", "ready-to-merge", "o/r", true, &[]).0), vec![1, 2]);
    }

    #[test]
    fn the_pull_requests_that_carry_the_label_themselves_are_told_apart_from_the_ones_queued_for_those_above() {
        let top = pr(2, "b1", "b2", false, &["ready-to-merge"], "Depends-On: #1");
        // Only the top is labelled: #1 is queued for it and has no label of its own to lose.
        let (ready, _, own) = queue_of(&lab(&[pr(1, "main", "b1", false, &[], ""), top.clone()]), "main", "ready-to-merge", "o/r", true, &[], None);
        assert_eq!((numbers(&ready), own), (vec![1, 2], BTreeSet::from([2])));
        // Both are: a person who takes the label off #1 leaves it queued through #2, and `own` is what says it was taken off.
        let (ready, _, own) = queue_of(&lab(&[pr(1, "main", "b1", false, &["ready-to-merge"], ""), top.clone()]), "main", "ready-to-merge", "o/r", true, &[], None);
        assert_eq!((numbers(&ready), own), (vec![1, 2], BTreeSet::from([1, 2])));
        // With the stacks off nothing is brought along, and a pull request that is not queued carries it for nobody.
        let (ready, _, own) = queue_of(&lab(&[pr(1, "main", "b1", false, &["ready-to-merge"], "")]), "main", "other-label", "o/r", true, &[], None);
        assert!(ready.is_empty() && own.is_empty());
    }

    #[test]
    fn a_draft_below_is_not_queued_and_a_fork_or_a_branch_chain_is_not_a_stack() {
        let mut v = stack_pulls();
        v[0] = pr(1, "main", "b1", true, &[], "");
        let (got, stacks) = ready_from(&v, "main", "ready-to-merge", "o/r", true, &[]);
        assert_eq!(numbers(&got), vec![2, 3]);
        assert_eq!(stacks.waiting(3, &[2, 3].into_iter().collect(), &Default::default()).unwrap(), "waiting for the rest of the stack: #1 is a draft");
        let mut forked = stack_pulls();
        forked[1]["head"]["repo"]["full_name"] = json!("someone/r");
        assert!(ready_from(&forked, "main", "ready-to-merge", "o/r", true, &[]).0.is_empty());
        let mut gitflow = stack_pulls();
        gitflow[1]["body"] = json!("");
        assert!(ready_from(&gitflow, "main", "ready-to-merge", "o/r", true, &[]).0.is_empty());
        // A head branch whose repository is gone is a fork's.
        let mut gone = stack_pulls();
        gone[1]["head"]["repo"] = Value::Null;
        assert!(ready_from(&gone, "main", "ready-to-merge", "o/r", true, &[]).0.is_empty());
    }

    #[test]
    fn a_stack_github_keeps_is_queued_from_its_top_without_any_marker() {
        let pulls = vec![pr(5, "main", "s1", false, &[], ""), pr(6, "s1", "s2", false, &["ready-to-merge"], "")];
        let answer = json!([{"number": 1, "open": true, "base": {"ref": "main"}, "pull_requests": [
            {"number": 5, "state": "open", "merged_at": null, "draft": false, "head": {"ref": "s1", "sha": "s5"}},
            {"number": 6, "state": "open", "merged_at": null, "draft": false, "head": {"ref": "s2", "sha": "s6"}}]}]);
        let (got, stacks) = ready_from(&pulls, "main", "ready-to-merge", "o/r", true, &stacks::native_from(&answer));
        assert_eq!(numbers(&got), vec![5, 6]);
        assert!(stacks.native.contains(&5) && stacks.native.contains(&6));
        assert!(ready_from(&pulls, "main", "ready-to-merge", "o/r", true, &[]).0.is_empty());
    }

    #[test]
    fn the_rules_read_the_labels_the_author_the_title() {
        let a = attrs_of(&pr(7, "main", "b", false, &["urgent", "bug"], ""));
        assert_eq!((a.labels, a.author.as_str(), a.title.as_str(), a.files), (vec!["urgent".to_string(), "bug".to_string()], "alice", "title 7", None));
    }

    fn listing(pulls: Vec<Value>, same: bool) -> Listing {
        let roots = pulls.iter().filter_map(|p| p["number"].as_u64()).map(|n| (n, "main".to_string())).collect();
        Listing { pulls: lab(&pulls), roots, native: Vec::new(), same, stranded: BTreeMap::new() }
    }
    const WORK: (&str, &str, &str) = ("main", "ready-to-merge", "o/r");

    #[test]
    fn a_read_where_nothing_changed_is_not_worked_out_again_and_gives_the_answer_of_the_one_before() {
        let mut s = StackIo { on: true, ..StackIo::default() };
        // The first read is worked out whatever GitHub said.
        assert!(s.settle(listing(stack_pulls(), true), WORK.0, WORK.1, WORK.2));
        let first = s.ready();
        assert_eq!((numbers(&first), s.decisions), (vec![1, 2, 3], 1));
        // Every answer was "not modified": the body is the cached one, nothing is worked out.
        assert!(!s.settle(listing(stack_pulls(), true), WORK.0, WORK.1, WORK.2));
        assert!(!s.settle(listing(Vec::new(), true), WORK.0, WORK.1, WORK.2));
        assert_eq!((s.ready(), s.decisions), (first, 1));
        // Something changed: it is.
        let mut v = stack_pulls();
        v[3] = pr(4, "main", "b4", false, &["ready-to-merge"], "");
        assert!(s.settle(listing(v, false), WORK.0, WORK.1, WORK.2));
        assert_eq!((numbers(&s.ready()), s.decisions), (vec![1, 2, 3, 4], 2));
    }

    #[test]
    fn the_changed_files_of_a_pull_request_are_read_once_per_head_commit_and_dropped_when_it_leaves() {
        let mut f = Files::default();
        assert_eq!(f.get(7, "a1"), None);
        f.put(7, "a1", Known::Files(vec!["src/a.rs".into()]), None);
        assert_eq!((f.get(7, "a1"), f.reads), (Some(Known::Files(vec!["src/a.rs".to_string()])), 1));
        // A new commit is read again; the old one is still the old one's.
        assert_eq!(f.get(7, "b2"), None);
        f.put(7, "b2", Known::Files(vec!["docs/b.md".into()]), None);
        assert_eq!(f.reads, 2);
        // What left, or moved to another head, is dropped.
        f.keep(&BTreeMap::from([(7, "b2".to_string())]));
        assert_eq!((f.get(7, "a1"), f.get(7, "b2").is_some()), (None, true));
        f.keep(&BTreeMap::new());
        assert_eq!(f.get(7, "b2"), None);
    }

    /// A GitHub that answers the files of every pull request with `files` entries per page, and counts.
    fn files_gh(per_page_total: usize, status: u16) -> impl FnMut(&Path) -> Answer {
        move |path: &Path| {
            if status != 200 {
                return Answer::new(status, json!({"message": "Bad Gateway"}));
            }
            let page: usize = path.as_str().rsplit("page=").next().and_then(|p| p.parse().ok()).unwrap_or(1);
            let from = (page - 1) * 100;
            let list: Vec<Value> = (from..per_page_total.min(from + 100)).map(|i| json!({"filename": format!("f{i}")})).collect();
            Answer::new(200, Value::Array(list))
        }
    }

    #[test]
    fn a_file_list_is_read_to_its_end_and_one_that_cannot_be_read_in_full_says_why() {
        let mut ok = files_gh(250, 200);
        assert_eq!(read_files(&mut ok, "o/r", 1).unwrap().len(), 250);
        let mut huge = files_gh(100_000, 200);
        let u = read_files(&mut huge, "o/r", 1).unwrap_err();
        assert!(u.permanent && u.why.contains("more than 3000 files"), "{u:?}");
        let mut down = files_gh(0, 502);
        let u = read_files(&mut down, "o/r", 1).unwrap_err();
        assert!(!u.permanent && u.why.contains("502"), "{u:?}");
    }

    #[test]
    fn a_file_list_that_cannot_be_read_never_stops_the_queue_and_is_not_asked_for_again() {
        let mut s = StackIo { on: true, files: true, ..StackIo::default() };
        s.settle(listing(stack_pulls(), false), WORK.0, WORK.1, WORK.2);
        let prs = s.ready();
        let (mut asked, mut inner) = (0, files_gh(100_000, 200));
        let l = layout_of(&mut s, &mut |p| { asked += 1; inner(p) }, "o/r", &prs);
        // No error, no files for any of them (so no rule on files raises a priority), and each says why.
        assert!(l.attrs.values().all(|a| a.files.is_none()));
        assert_eq!(l.unread.keys().copied().collect::<Vec<_>>(), vec![1, 2, 3]);
        assert!(l.unread[&1].contains("more than 3000 files"));
        let first = asked;
        assert_eq!(first, 3 * 30);
        // The next pass (and the next call of the same pass) does not read them again.
        let mut inner = files_gh(100_000, 200);
        let again = layout_of(&mut s, &mut |p| { asked += 1; inner(p) }, "o/r", &prs);
        assert_eq!((asked, again.unread.len()), (first, 3));
        // A failure that may pass is not asked again at once either, but is not kept for ever.
        let mut t = StackIo { on: true, files: true, ..StackIo::default() };
        t.settle(listing(stack_pulls(), false), WORK.0, WORK.1, WORK.2);
        let (mut calls, mut down) = (0, files_gh(0, 502));
        let l = layout_of(&mut t, &mut |p| { calls += 1; down(p) }, "o/r", &prs);
        assert_eq!((l.unread.len(), calls), (3, 3));
        layout_of(&mut t, &mut |p| { calls += 1; down(p) }, "o/r", &prs);
        assert_eq!(calls, 3);
    }

    #[test]
    fn no_file_is_read_when_no_rule_looks_at_them_and_a_known_head_is_not_read_again() {
        let mut s = StackIo { on: true, ..StackIo::default() };
        s.settle(listing(stack_pulls(), false), WORK.0, WORK.1, WORK.2);
        let ready = s.ready();
        let mut asked = 0;
        // No rule has a `files` condition: not one request, and the answer has no files.
        s.files = false;
        let l = layout_of(&mut s, &mut |_| { asked += 1; Answer::new(500, Value::Null) }, "o/r", &ready);
        assert!(l.attrs.values().all(|a| a.files.is_none()) && l.unread.is_empty());
        assert_eq!((asked, s.cache.reads), (0, 0));
        // A rule has one, and the files of each of these heads are known: still not one request.
        s.files = true;
        for p in &ready {
            s.cache.put(p.number, &p.head_sha, Known::Files(vec![format!("f{}", p.number)]), None);
        }
        let l = layout_of(&mut s, &mut |_| { asked += 1; Answer::new(500, Value::Null) }, "o/r", &ready);
        assert_eq!((l.attrs[&2].files.clone(), asked, s.cache.reads), (Some(vec!["f2".to_string()]), 0, 3));
    }

    #[test]
    fn a_pull_request_that_left_or_got_a_new_commit_loses_its_files() {
        let mut s = StackIo { on: true, ..StackIo::default() };
        s.cache.put(1, "s1", Known::Files(vec!["a".into()]), None);
        s.cache.put(2, "old", Known::Files(vec!["b".into()]), None);
        s.cache.put(9, "s9", Known::Files(vec!["c".into()]), None);
        // #1 is open at the commit it was read at, #2 has a new one, #9 is gone.
        s.settle(listing(stack_pulls(), false), WORK.0, WORK.1, WORK.2);
        assert_eq!((s.cache.get(1, "s1").is_some(), s.cache.get(2, "old"), s.cache.get(9, "s9")), (true, None, None));
    }

    /// A repository with `open` pull requests of which these are labelled; each `pulls/N`, the issues
    /// listing of the label and the lookup of a head branch are answered, and anything else is a failure
    /// of the test (in particular a listing of the open pull requests).
    fn github(open: usize, labelled: &[u64], extra: Vec<Value>) -> (impl FnMut(&Path) -> Answer, std::rc::Rc<std::cell::RefCell<Vec<String>>>) {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut prs: Vec<Value> = (1..=open as u64).map(|n| pr(n, "main", &format!("b{n}"), false, if labelled.contains(&n) { &["ready-to-merge"] } else { &[] }, "")).collect();
        prs.extend(extra);
        let (seen, labelled) = (log.clone(), labelled.to_vec());
        let f = move |path: &Path| {
            seen.borrow_mut().push(path.to_string());
            let path = path.as_str();
            if let Some(rest) = path.strip_prefix("/repos/o/r/issues?") {
                assert!(rest.contains("labels=ready-to-merge") && rest.contains("state=open"), "{path}");
                let page: usize = rest.rsplit("page=").next().unwrap().parse().unwrap();
                let items: Vec<Value> = labelled.iter().skip((page - 1) * 100).take(100).map(|n| json!({"number": n, "pull_request": {}})).collect();
                return Answer::new(200, Value::Array(items));
            }
            if let Some(n) = path.strip_prefix("/repos/o/r/pulls/").and_then(|n| n.parse::<u64>().ok()) {
                return Answer::new(200, prs.iter().find(|p| p["number"] == n).cloned().unwrap_or(Value::Null));
            }
            if let Some(head) = path.strip_prefix("/repos/o/r/pulls?state=all&head=o%3A").and_then(|r| r.split('&').next()) {
                return Answer::new(200, Value::Array(prs.iter().filter(|p| p["head"]["ref"].as_str() == Some(head)).cloned().collect()));
            }
            panic!("the queue asked for {path}")
        };
        (f, log)
    }

    /// What the seam fills and what this file adds: the labelled pull requests, then their chains.
    fn fetch(get: &mut dyn FnMut(&Path) -> Answer, on: bool) -> Result<Fetched, String> {
        fetch_with(get, on, &mut label_io::Bounded::default(), WALK_FOR)
    }
    fn fetch_with(get: &mut dyn FnMut(&Path) -> Answer, on: bool, walks: &mut label_io::Bounded<u64, Walked>, fresh_for: Duration) -> Result<Fetched, String> {
        let all = labelled_all(get, "o/r", "ready-to-merge")?;
        Ok(chains(get, &all, "o/r", "main", on, walks, fresh_for))
    }
    fn links(log: &std::rc::Rc<std::cell::RefCell<Vec<String>>>) -> usize {
        log.borrow().iter().filter(|p| p.contains("pulls?state=all")).count()
    }

    #[test]
    fn what_this_file_adds_to_the_list_is_the_links_of_chains_never_the_labelled_or_the_open_ones() {
        // The list of labelled pull requests is the seam (another reader fills it); the chains cost
        // requests only for links that are not labelled themselves, whatever number are labelled or open.
        for (open, labelled) in [(10usize, 5usize), (1000, 5), (10_000, 5), (200, 100), (1000, 1000)] {
            let nums: Vec<u64> = (1..=labelled as u64).collect();
            let (mut gh, log) = github(open.max(labelled), &nums, Vec::new());
            let f = fetch(&mut gh, true).unwrap();
            assert_eq!((f.pulls.len(), f.requests, f.chain, links(&log)), (labelled, 0, false, 0), "{open} open, {labelled} labelled");
            assert_eq!(f.roots.len(), labelled);
        }
    }

    #[test]
    fn one_unlabelled_link_below_many_labelled_pull_requests_is_asked_once_and_the_pass_spends_what_it_may() {
        // 1000 labelled, each on the branch of an unlabelled pull request of its own: one request each
        // would be 1000 a pass; the pass follows 120 chains and leaves the rest for the next pass.
        let mut extra = Vec::new();
        for n in 1..=1000u64 {
            extra.push(pr(2000 + n, "main", &format!("lo{n}"), false, &[], ""));
            extra.push(pr(n, &format!("lo{n}"), &format!("hi{n}"), false, &["ready-to-merge"], &format!("Depends-On: #{}", 2000 + n)));
        }
        let nums: Vec<u64> = (1..=1000).collect();
        let (mut gh, log) = github(0, &nums, extra);
        let f = fetch(&mut gh, true).unwrap();
        assert_eq!((f.requests, links(&log), f.roots.len(), f.later.len()), (120, 120, 120, 880));
        // A pull request left for the next pass is in no queue meanwhile, and says why.
        let (ready, _) = ready_with(&f.pulls, "main", "ready-to-merge", "o/r", true, &[], Some(&f.roots));
        assert_eq!(ready.len(), 240);
        assert!(f.later.values().all(|why| why.contains("spent")));
        // Two on the same unlabelled link ask for it once.
        let two = vec![pr(11, "main", "b11", false, &[], ""), pr(12, "b11", "b12", false, &["ready-to-merge"], "Depends-On: #11"), pr(13, "b11", "b13", false, &["ready-to-merge"], "Depends-On: #11")];
        let (mut gh, log) = github(0, &[12, 13], two);
        let f = fetch(&mut gh, true).unwrap();
        assert_eq!((links(&log), f.roots.get(&12).map(String::as_str), f.roots.get(&13).map(String::as_str)), (1, Some("main"), Some("main")));
    }

    /// 1000 labelled pull requests, each on the branch of an unlabelled one of its own.
    fn thousand_chains() -> Vec<Value> {
        chains_of(1000)
    }
    fn chains_of(count: u64) -> Vec<Value> {
        let mut extra = Vec::new();
        for n in 1..=count {
            extra.push(pr(2000 + n, "main", &format!("lo{n}"), false, &[], ""));
            extra.push(pr(n, &format!("lo{n}"), &format!("hi{n}"), false, &["ready-to-merge"], &format!("Depends-On: #{}", 2000 + n)));
        }
        extra
    }

    #[test]
    fn a_pass_that_nothing_changed_for_asks_nothing_about_chains_and_the_budget_moves_on_to_the_rest() {
        let nums: Vec<u64> = (1..=1000).collect();
        let (mut gh, log) = github(0, &nums, thousand_chains());
        let mut walks = label_io::Bounded::default();
        // Each pass follows the 120 chains found out longest ago, so nobody starves: nine passes cover all.
        let mut resolved = Vec::new();
        for _ in 0..9 {
            let before = links(&log);
            let f = fetch_with(&mut gh, true, &mut walks, WALK_FOR).unwrap();
            assert!(links(&log) - before <= 120);
            resolved.push(f.roots.len());
        }
        assert_eq!(resolved, vec![120, 240, 360, 480, 600, 720, 840, 960, 1000]);
        // Everything is known now and nothing changed: the next pass asks nothing, and every one is in its queue.
        let before = links(&log);
        let f = fetch_with(&mut gh, true, &mut walks, WALK_FOR).unwrap();
        assert_eq!((links(&log) - before, f.requests, f.roots.len(), f.later.len()), (0, 0, 1000, 0));
    }

    #[test]
    fn the_first_pass_over_labelled_pull_requests_with_a_link_each_costs_one_request_each_up_to_the_budget() {
        for (labelled, first, second) in [(5u64, 5, 0), (100, 100, 0), (1000, 120, 120)] {
            let nums: Vec<u64> = (1..=labelled).collect();
            let (mut gh, log) = github(0, &nums, chains_of(labelled));
            let mut walks = label_io::Bounded::default();
            let a = fetch_with(&mut gh, true, &mut walks, WALK_FOR).unwrap();
            let b = fetch_with(&mut gh, true, &mut walks, WALK_FOR).unwrap();
            assert_eq!((a.requests, b.requests, links(&log)), (first, second, (first + second) as usize), "{labelled} labelled");
        }
    }

    #[test]
    fn when_everything_has_to_be_asked_again_the_ones_found_out_longest_ago_go_first() {
        let nums: Vec<u64> = (1..=1000).collect();
        let (mut gh, log) = github(0, &nums, thousand_chains());
        let mut walks = label_io::Bounded::default();
        // Believed for no time: every pass has 1000 to ask and 120 to spend.
        for _ in 0..10 {
            fetch_with(&mut gh, true, &mut walks, Duration::ZERO).unwrap();
        }
        let before = log.borrow().len();
        fetch_with(&mut gh, true, &mut walks, Duration::ZERO).unwrap();
        let asked: Vec<String> = log.borrow()[before..].iter().filter(|p| p.contains("pulls?state=all")).cloned().collect();
        // The ninth pass ran out of new ones after 40 and went back to the oldest (1 to 80), the tenth took 81
        // to 200: the eleventh asks about 201 to 320, not the first 120 again.
        assert_eq!((asked.len(), asked.first().map(|p| p.contains("head=o%3Alo201&")), asked.last().map(|p| p.contains("head=o%3Alo320&"))), (120, Some(true), Some(true)), "{:?}", &asked[..2]);
    }

    #[test]
    fn a_chain_that_cannot_be_followed_this_pass_keeps_what_was_last_found_so_the_pull_request_stays_queued() {
        let extra = vec![pr(11, "main", "b11", false, &[], ""), pr(12, "b11", "b12", false, &["ready-to-merge"], "Depends-On: #11")];
        let (mut gh, _) = github(0, &[12], extra);
        let mut walks = label_io::Bounded::default();
        // Believed for no time at all: every pass asks again.
        let first = fetch_with(&mut gh, true, &mut walks, Duration::ZERO).unwrap();
        assert_eq!((first.roots.get(&12).map(String::as_str), first.pulls.len()), (Some("main"), 2));
        let mut down = |p: &Path| if p.as_str().contains("pulls?state=all") { Answer::new(502, json!({"message": "Bad Gateway"})) } else { gh(p) };
        let again = fetch_with(&mut down, true, &mut walks, Duration::ZERO).unwrap();
        assert_eq!((again.roots.get(&12).map(String::as_str), again.pulls.len(), again.later.len()), (Some("main"), 2, 0));
        // A pull request that changed is not believed: the stale answer is only for a failure to ask.
        walks.clear();
        assert_eq!(fetch_with(&mut down, true, &mut walks, Duration::ZERO).unwrap().later.len(), 1);
    }

    fn labelled_in_queue(f: &Fetched) -> BTreeSet<u64> {
        let (ready, _) = ready_with(&f.pulls, "main", "ready-to-merge", "o/r", true, &[], Some(&f.roots));
        ready.iter().map(|p| p.number).filter(|n| *n <= 1000).collect()
    }
    fn fetch_io(get: &mut dyn FnMut(&Path) -> Answer, io: &mut StackIo, fresh_for: Duration) -> Fetched {
        let all = labelled_all(get, "o/r", "ready-to-merge").unwrap();
        chains(get, &all, "o/r", "main", true, &mut io.walks, fresh_for)
    }
    fn head_lookups(log: &std::rc::Rc<std::cell::RefCell<Vec<String>>>, from: usize) -> Vec<String> {
        log.borrow()[from..].iter().filter(|p| p.contains("pulls?state=all")).filter_map(|p| p.split("head=o%3A").nth(1)).map(|h| h.split('&').next().unwrap().to_string()).collect()
    }

    #[test]
    fn a_write_on_every_pass_never_drops_a_pull_request_whose_chain_was_found_from_the_queue() {
        // 1000 labelled, each on an unlabelled pull request of its own, and the queue writes on every pass
        // (a landing, a pull request taken out): what a write touches is asked again, and the rest stands.
        // A batch under test has its members in the queue as long as they were found, so it is not called
        // off (`gate::recheck`) because a pass ran out of what it may spend.
        let nums: Vec<u64> = (1..=1000).collect();
        let (mut gh, _) = github(0, &nums, thousand_chains());
        let mut io = StackIo { on: true, ..StackIo::default() };
        let mut before = BTreeSet::new();
        let mut counts = Vec::new();
        for pass in 1..=12u64 {
            // The write of the pass: the unlabelled pull request below #pass merged.
            io.touched(&[2000 + pass]);
            let f = fetch_io(&mut gh, &mut io, WALK_FOR);
            let now = labelled_in_queue(&f);
            assert!(before.is_subset(&now), "pass {pass}: {:?} left the queue", before.difference(&now).collect::<Vec<_>>());
            counts.push(now.len());
            before = now;
        }
        assert_eq!(counts, vec![120, 240, 360, 480, 600, 720, 840, 960, 1000, 1000, 1000, 1000]);
    }

    #[test]
    fn a_write_marks_what_it_touched_and_what_runs_through_it_and_nothing_else() {
        let mut extra = chains_of(5);
        extra.push(pr(11, "main", "b11", false, &[], ""));
        extra.push(pr(12, "b11", "b12", false, &["ready-to-merge"], "Depends-On: #11"));
        let nums = vec![1, 2, 3, 4, 5, 12];
        let (mut gh, log) = github(0, &nums, extra);
        let mut io = StackIo { on: true, ..StackIo::default() };
        assert_eq!(fetch_io(&mut gh, &mut io, WALK_FOR).requests, 6);
        // Nothing was written: nothing is asked.
        let at = log.borrow().len();
        assert_eq!(fetch_io(&mut gh, &mut io, WALK_FOR).requests, 0);
        // The unlabelled pull request below #3 landed, and #4 was taken out: those two, nothing else.
        io.touched(&[2003, 4]);
        let at2 = log.borrow().len();
        let f = fetch_io(&mut gh, &mut io, WALK_FOR);
        assert_eq!((f.requests, head_lookups(&log, at2)), (2, vec!["lo3".to_string(), "lo4".to_string()]), "{:?}", &log.borrow()[at..]);
        // What a chain runs through: #12 stands on #11, which is not labelled.
        io.touched(&[11]);
        let at3 = log.borrow().len();
        let f = fetch_io(&mut gh, &mut io, WALK_FOR);
        assert_eq!((f.requests, head_lookups(&log, at3)), (1, vec!["b11".to_string()]));
        // Something no chain runs through and no pull request is: nothing.
        io.touched(&[777]);
        assert_eq!(fetch_io(&mut gh, &mut io, WALK_FOR).requests, 0);
        // Asked again once, and found: it is not asked again.
        assert_eq!(fetch_io(&mut gh, &mut io, WALK_FOR).requests, 0);
    }

    #[test]
    fn what_was_never_found_is_asked_first_then_what_a_write_touched_then_what_was_found_out_longest_ago() {
        let nums: Vec<u64> = (1..=130).collect();
        let (mut gh, log) = github(0, &nums, chains_of(130));
        let mut io = StackIo { on: true, ..StackIo::default() };
        assert_eq!(fetch_io(&mut gh, &mut io, WALK_FOR).requests, 120);
        // #5 and #7 are touched, and ten were never found: the ten first, then the two.
        io.touched(&[5, 7]);
        let at = log.borrow().len();
        let f = fetch_io(&mut gh, &mut io, WALK_FOR);
        let asked = head_lookups(&log, at);
        let wanted: Vec<String> = (121..=130).chain([5, 7]).map(|n| format!("lo{n}")).collect();
        assert_eq!((f.requests, asked), (12, wanted));
        // Everything touched and 120 to spend: the ten that are left keep what they were found to be.
        let all: Vec<u64> = (1..=130).collect();
        io.touched(&all);
        let at = log.borrow().len();
        let f = fetch_io(&mut gh, &mut io, WALK_FOR);
        let asked = head_lookups(&log, at);
        assert_eq!((f.requests, f.roots.len(), f.later.len()), (120, 130, 0));
        // The ones asked about last pass are the last to be asked about again.
        assert!(asked.contains(&"lo1".to_string()) && !asked.contains(&"lo5".to_string()) && !asked.contains(&"lo7".to_string()) && !asked.contains(&"lo130".to_string()), "{asked:?}");
    }

    #[test]
    fn who_is_asked_about_first_is_never_found_then_changed_or_touched_then_oldest_whatever_the_times() {
        let (t0, t1) = (Instant::now(), Instant::now() + Duration::from_secs(5));
        let walked = |at, dirty, found: bool, stamp: &str| Walked { stamp: stamp.to_string(), at, walk: found.then(|| label_io::Walk { root: "main".into(), open: Vec::new(), stranded: None }), dirty, fails: 0, why: String::new(), members: Vec::new() };
        let order = |w: Option<Walked>, stamp: &str| ask_order(w.as_ref(), stamp);
        let never = order(None, "s");
        // Tried and failed a moment ago, nothing found: still before any that was found, even one touched long ago.
        let failed_lately = order(Some(walked(t1, false, false, "s")), "s");
        let touched_long_ago = order(Some(walked(t0, true, true, "s")), "s");
        let changed_long_ago = order(Some(walked(t0, false, true, "old")), "s");
        let stale_lately = order(Some(walked(t1, false, true, "s")), "s");
        let stale_long_ago = order(Some(walked(t0, false, true, "s")), "s");
        assert!(never < failed_lately && failed_lately < touched_long_ago);
        // Touched or changed pull requests come before any that was only found longest ago, whatever the times.
        assert!(touched_long_ago < stale_long_ago && changed_long_ago < stale_long_ago && touched_long_ago < stale_lately);
        assert!(stale_long_ago < stale_lately);
        // Between two that are touched, the one asked about longest ago is first.
        assert!(order(Some(walked(t0, true, true, "s")), "s") < order(Some(walked(t1, true, true, "s")), "s"));
    }

    #[test]
    fn a_chain_that_keeps_failing_to_be_followed_is_a_need_and_one_that_has_no_budget_is_not() {
        let extra = vec![pr(11, "main", "b11", false, &[], ""), pr(12, "b11", "b12", false, &["ready-to-merge"], "Depends-On: #11")];
        let (mut gh, _) = github(0, &[12], extra);
        let mut io = StackIo { on: true, ..StackIo::default() };
        fetch_io(&mut gh, &mut io, Duration::ZERO);
        assert!(io.walk_needs().is_empty());
        let mut down = |p: &Path| if p.as_str().contains("pulls?state=all") { Answer::new(502, json!({"message": "Bad Gateway"})) } else { gh(p) };
        for pass in 1..=NEED_AFTER {
            assert_eq!(io.walk_needs().len(), 0, "after {} passes", pass - 1);
            fetch_io(&mut down, &mut io, Duration::ZERO);
        }
        let needs = io.walk_needs();
        assert_eq!(needs.len(), 1);
        assert!(needs[0].pr == Some(12) && needs[0].what.contains("#12") && needs[0].what.contains("502 Bad Gateway") && needs[0].what.contains("the last answer found stands"), "{needs:?}");
        // It is found again: nothing is left to say.
        let extra = vec![pr(11, "main", "b11", false, &[], ""), pr(12, "b11", "b12", false, &["ready-to-merge"], "Depends-On: #11")];
        let (mut gh2, _) = github(0, &[12], extra);
        fetch_io(&mut gh2, &mut io, Duration::ZERO);
        assert!(io.walk_needs().is_empty());
        // Never found, and failing: it says it is in no queue.
        let extra = vec![pr(11, "main", "b11", false, &[], ""), pr(12, "b11", "b12", false, &["ready-to-merge"], "Depends-On: #11")];
        let (mut gh3, _) = github(0, &[12], extra);
        let mut down3 = |p: &Path| if p.as_str().contains("pulls?state=all") { Answer::new(502, json!({"message": "Bad Gateway"})) } else { gh3(p) };
        let mut fresh = StackIo { on: true, ..StackIo::default() };
        for _ in 0..NEED_AFTER {
            fetch_io(&mut down3, &mut fresh, WALK_FOR);
        }
        assert!(fresh.walk_needs()[0].what.contains("no queue until"), "{:?}", fresh.walk_needs());
        // A pass that had no requests left for a chain is not a failure of it, however often it happens.
        let nums: Vec<u64> = (1..=1000).collect();
        let (mut big, _) = github(0, &nums, thousand_chains());
        let mut busy = StackIo { on: true, ..StackIo::default() };
        for _ in 0..5 {
            fetch_io(&mut big, &mut busy, WALK_FOR);
        }
        assert!(busy.walk_needs().is_empty());
    }

    #[test]
    fn labelled_pull_requests_past_any_page_cap_are_all_read() {
        let labelled: Vec<u64> = (1..=650).collect();
        let (mut gh, log) = github(700, &labelled, Vec::new());
        let f = fetch(&mut gh, true).unwrap();
        assert_eq!(f.pulls.len(), 650);
        assert_eq!(log.borrow().iter().filter(|p| p.contains("/issues?")).count(), 7);
        // A listing that fails is an error, not a shorter list.
        let mut broken = |_: &Path| Answer::new(502, json!({"message": "Bad Gateway"}));
        assert!(fetch(&mut broken, true).is_err());
    }

    #[test]
    fn the_chain_below_a_labelled_pull_request_is_read_link_by_link_and_only_then_are_the_stacks_asked_for() {
        // #12 on b11 (branch b12) names #11; #11 on main (branch b11) is not labelled.
        let extra = vec![pr(11, "main", "b11", false, &[], ""), pr(12, "b11", "b12", false, &["ready-to-merge"], "Depends-On: #11")];
        let (mut gh, log) = github(0, &[12], extra.clone());
        let f = fetch(&mut gh, true).unwrap();
        assert_eq!((f.pulls.len(), f.chain, links(&log)), (2, true, 1), "{:?}", log.borrow());
        assert_eq!(f.roots, BTreeMap::from([(12, "main".to_string())]));
        let (ready, stacks) = ready_with(&f.pulls, "main", "ready-to-merge", "o/r", true, &[], Some(&f.roots));
        assert_eq!((numbers(&ready), stacks.below(12)), (vec![11, 12], vec![11]));
        // With stacks off the chain is not looked for, and the queue is the branch it stands on.
        let (mut gh, log) = github(0, &[12], extra);
        let off = fetch(&mut gh, false).unwrap();
        assert_eq!((off.pulls.len(), off.chain, links(&log), off.roots), (1, false, 0, BTreeMap::from([(12, "b11".to_string())])));
    }

    #[test]
    fn a_failing_link_leaves_that_pull_request_out_of_every_queue_for_the_pass_and_not_the_rest() {
        let extra = vec![pr(11, "main", "b11", false, &[], ""), pr(12, "b11", "b12", false, &["ready-to-merge"], "Depends-On: #11"), pr(5, "main", "b5", false, &["ready-to-merge"], "")];
        let (gh, _) = github(0, &[5, 12], extra);
        let mut gh = gh;
        let mut down = |p: &Path| if p.as_str().contains("pulls?state=all") { Answer::new(502, json!({"message": "Bad Gateway"})) } else { gh(p) };
        let f = fetch(&mut down, true).unwrap();
        assert_eq!((f.roots.keys().copied().collect::<Vec<_>>(), f.later.keys().copied().collect::<Vec<_>>()), (vec![5], vec![12]));
        let (ready, _) = ready_with(&f.pulls, "main", "ready-to-merge", "o/r", true, &[], Some(&f.roots));
        assert_eq!(numbers(&ready), vec![5]);
    }

    #[test]
    fn a_pull_request_belongs_to_one_queue_the_one_its_chain_ends_in() {
        // #1 main<-b1 (not labelled), #2 b1<-b2 labelled and naming #1, #3 b1<-bx labelled and naming nothing:
        // the queue of main takes #1 and #2; the queue of b1 takes #3 only and never lands #2 into #1's branch.
        let extra = vec![pr(1, "main", "b1", false, &[], ""), pr(2, "b1", "b2", false, &["ready-to-merge"], "Depends-On: #1"), pr(3, "b1", "bx", false, &["ready-to-merge"], "")];
        let (mut gh, _) = github(0, &[2, 3], extra);
        let f = fetch(&mut gh, true).unwrap();
        assert_eq!(f.roots, BTreeMap::from([(2, "main".to_string()), (3, "b1".to_string())]));
        let queue = |base: &str| numbers(&ready_with(&f.pulls, base, "ready-to-merge", "o/r", true, &[], Some(&f.roots)).0);
        assert_eq!((queue("main"), queue("b1")), (vec![1, 2], vec![3]));
        // Before the fix each queue took what stood on its branch: b1 took #2 and #3.
        assert_eq!(numbers(&super::ready_from(&f.pulls, "b1", "ready-to-merge", "o/r", true, &[]).0), vec![2, 3]);
    }

    #[test]
    fn a_labelled_pull_request_left_on_the_branch_of_one_that_merged_is_found_without_listing_anything_else() {
        let mut merged = pr(11, "main", "b11", false, &[], "");
        merged["state"] = json!("closed");
        merged["merged_at"] = json!("2026-01-01T00:00:00Z");
        let (mut gh, _) = github(0, &[12], vec![merged, pr(12, "b11", "b12", false, &["ready-to-merge"], "Depends-On: #11")]);
        let f = fetch(&mut gh, true).unwrap();
        assert_eq!(f.stranded, BTreeMap::from([(12, Move { from: "b11".into(), to: "main".into() })]));
        // It is in the queue of main, but not queued as it stands: its base is not the queue's, and it is in no stack.
        assert!(ready_with(&f.pulls, "main", "ready-to-merge", "o/r", true, &[], Some(&f.roots)).0.is_empty());
    }

    #[test]
    fn a_change_of_base_is_owed_only_to_a_pull_request_that_is_open_and_still_on_the_landed_branch() {
        let mv = Move { from: "b1".into(), to: "main".into() };
        let open = pr(2, "b1", "b2", false, &[], "");
        assert!(still_owed(&open, &mv));
        // A person pointed it somewhere else.
        assert!(!still_owed(&pr(2, "dev", "b2", false, &[], ""), &mv));
        // Already on the queue's base (the change was made, or made by hand).
        assert!(!still_owed(&pr(2, "main", "b2", false, &[], ""), &mv));
        // Merged, or closed.
        let mut merged = open.clone();
        merged["state"] = json!("closed");
        merged["merged_at"] = json!("2026-01-01T00:00:00Z");
        assert!(!still_owed(&merged, &mv));
        let mut closed = open.clone();
        closed["state"] = json!("closed");
        assert!(!still_owed(&closed, &mv));
    }

    #[test]
    fn a_failure_that_repeats_is_news_once() {
        let mut last = None;
        assert!(news(&mut last, "502"));
        assert!(!news(&mut last, "502"));
        assert!(news(&mut last, "503"));
        assert!(news(&mut last, "502"));
    }

    #[test]
    fn only_a_missing_stacks_endpoint_means_there_are_none_and_any_other_failure_keeps_the_last_answer() {
        let known = native_outcome(200, &json!([{"number": 1, "open": true, "base": {"ref": "main"}, "pull_requests": [
            {"number": 5, "state": "open", "merged_at": null, "draft": false, "head": {"ref": "s1", "sha": "s5"}}]}]), &[]).stacks;
        assert_eq!(known.len(), 1);
        for s in [404u16, 400] {
            let o = native_outcome(s, &json!({"message": "Not Found"}), &known);
            assert!(o.stacks.is_empty() && o.off && o.report.is_none(), "{s}");
        }
        for s in [401u16, 403, 429, 500, 502, 0] {
            let o = native_outcome(s, &json!({"message": "nope"}), &known);
            assert_eq!((o.stacks.len(), o.off), (1, false), "{s}");
            assert!(o.report.as_deref().unwrap().contains("the last answer stands"), "{s}");
        }
    }
}
