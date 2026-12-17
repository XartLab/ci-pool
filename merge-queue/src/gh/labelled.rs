//! Which pull requests carry the queue's label: the one read every queue of a repository shares.
//!
//! One read per repository per pass (`Shared::read`, memoised by pass), whatever the number of
//! queues (bases) in the repository and the number of times the pass asks. What it costs does not
//! depend on how many pull requests are open, only on how many carry the label, and an unchanged
//! pass costs two conditional requests that GitHub answers 304.
//!
//! The two questions, asked before anything is read (so a change in between is seen next time).
//! Which of them sees what:
//!
//! 1. `GET /repos/{repo}/issues?labels={label}&state=open&sort=updated&direction=desc&per_page=1`:
//!    the most recently updated open item with the label. Its ETag is a hash of that one answer's body,
//!    so it moves when that item changes or another becomes the most recently updated one. It SEES
//!    anything that touches a member: a label added, a push (no event feed has one), an edit, a
//!    comment, a review, a draft toggle, a base change: the member is then the top. It does not see a
//!    member that is not the top leaving the set (label taken off, closed, merged). Its body is kept
//!    too: GraphQL and it must agree about there being nothing (see `fetch`).
//! 2. `GET /repos/{repo}/issues/events?per_page=10` (`feed`): the newest events of the repository's
//!    issue event feed (issues and pull requests, any label). It SEES a member leaving, wherever it
//!    was in the order of updates (`unlabeled`, `closed`, `merged`), a label put on, a reopening, a
//!    force push, a retarget, a draft toggle, a rename. It does not see a plain push, a comment or a
//!    review (question 1 does). On a busy repository it moves almost every pass (measured on a large
//!    public one: about 6 events a minute, mostly `subscribed` and `mentioned`), so it moving does
//!    not read the listing: the new events on the page are judged (`feed::judge`) and the listing is
//!    read only when one of them can change it. New is "not among the ids of the last page", not "a
//!    higher id" (ids are not in the order of time). More than a page of new events (none of the ids of
//!    the last page is on this one) reads it as well. Measured sizes of a page: see `feed`.
//!
//! What neither sees: a label deleted or renamed (nothing says which pull requests lost it; GitHub then
//! answers 200 with an empty list, which is what `doubt` is for) and anything GitHub shows late; for
//! those `FULL_READ_EVERY`.
//!
//! When nothing relevant happened the last listing is used. When something did, only what changed is read
//! (`list_changed`: the labelled pull requests most recently updated first, as far as the newest one
//! already read from GitHub, `Entry::mark`: `fresh` moves no mark), merged into the listing, and the result
//! is checked against the `totalCount` GitHub gives in the same answer: if the sizes differ something
//! left the set that the read of changes cannot show, and the listing is read in full. A full read also
//! happens for the first read of a repository, every `FULL_READ_EVERY` seconds whatever the questions
//! say, after an error, and when a doubt (see `doubt`) is due. The queue's own writes that leave the set
//! (it takes the label off when it ejects a pull request; a landing merges the pull requests) are noted
//! at once with `took_out`: the pull request is left out of what the pass is told until GitHub's listing
//! agrees (or `OWN_HOLD` seconds pass: then it counts again, and the loop says so).
//!
//! A read that fails never changes what was known: the previous listing stays (it is what keeps a
//! queue open while GitHub does not answer), and the pass gets the error, not a list that might be
//! partial. A full read whose count and list differ (the set moved while it was read) is such a failure,
//! not a listing that is told with a flag; the third one in a row is said in words. Nothing in this
//! file closes a queue; the loop closes one only from a listing that was read without error in the same
//! pass. A listing that says the labelled pull requests are all gone, or fewer by more than 5 and a fifth,
//! is not believed at once either (`doubt`), and neither is the first read after a restart: what the queue's
//! saved state lists is what it is held against (`Shared::seed`), and with no listing at all the pass gets
//! an error, never an empty list. Which pull requests are missing counts as well as how many: a read that
//! lacks one the queue has in a batch under test or waiting (`Shared::in_flight`, told by each queue at
//! the end of its pass) that the listing before had is held like a drop. A repository that cannot be
//! reached (404, or a 301 for a rename: the agents do not follow redirects) is an error in words with
//! the time it was found, asked again every `FULL_READ_EVERY`, and after `MISSING_FOR` treated as gone
//! with nothing written to it (`Shared::lost`): see `doubt`.
//!
//! What a pass learns is not what an action may act on: `fresh` asks GitHub for the members of a
//! batch by number, never from this memory, just before a commit is built and just before landing.
//! It answers for every number that exists, whatever its label, base and state (`Labelled::state`):
//! a pull request of a stack's lower part is such a one. The caller judges (`core::gate::fresh_split`
//! holds the label, the base and the draft against the queue's own).
//!
//! The facts of a pull request are the fields of `Labelled`. To add one, five places:
//! 1. the field in `core::Labelled`;
//! 2. the name in the query (`list::fields!`);
//! 3. its line in `list::parse`;
//! 4. the fake: the field in its `Pull` and its value in `node()` (`gh/fake.rs`);
//! 5. the one test that spells a `Labelled` out in full, in `tests.rs` (the others use
//!    `..Labelled::default()`).
//!
//! A branch that reads another fact needs those five places and nothing else, and no field is worth a
//! request of its own: all of them come with the one listing and the one `fresh`. What a field costs is
//! in the rate limit, not in requests: a scalar or a single object (`milestone{title}`) is free, a
//! connection is not (`labels(first:100)` is in the page and the page still costs 1 point per 100; but
//! `assignees(first:100)` made a page cost 2 points instead of 1, measured with `rateLimit { cost }`):
//! measure the cost of a full page after adding anything that is a list.
//!
//! Times are `Mono` (a clock that cannot be set): a wall clock set back cannot stop the full read
//! or lengthen a hold.
use crate::core::{fold, same_label, Labelled, PrState};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use super::cache::Lru;
use super::wire::Path;
use super::clock::Mono;
use super::limit::{Decision, Limits, Wait};

mod doubt;
mod feed;
mod fetch;
mod list;
use fetch::{Fetched, Snap, Tags};
pub use doubt::{suspicious, Doubt, Plan, CONFIRM_AFTER, MISSING_FOR};
#[cfg(test)]
pub use list::parse;
pub use list::{fresh_query, search_repos, CHANGED_QUERY, LIST_QUERY, SEARCH_LIMIT, SEARCH_QUERY};

/// How old the last full listing may get while the questions keep saying 304. Five minutes: what the
/// questions cannot see (see above) is rare, and what an action does is asked again at the moment
/// of the action (`fresh`), so a late listing costs a late start, never a wrong landing. A full read
/// is 1 + labelled/100 requests of two GraphQL points each (one is the label events, `list::fields!`):
/// 12 an hour is 24 points at 5 labelled pull requests and 240 at 1000, of the 5000 an hour GitHub
/// allows.
pub const FULL_READ_EVERY: u64 = 300;

/// How often the owner-wide search for repositories that have labelled pull requests runs (see
/// `Shared::discover`). A repository that gets its first labelled pull request is found within
/// this. (REST search has no ETag, so this cannot be a conditional request.)
pub const DISCOVER_EVERY: u64 = 60;

/// A repository that had a labelled pull request within this many seconds is asked about at every
/// pass; one that did not is looked at only when the owner-wide search names it.
pub const HOT_FOR: u64 = 3600;

/// How long the queue's own record that it took a pull request out stands against a listing that
/// still has it. GitHub marks a landed pull request merged within seconds; ten minutes is far past
/// that, so a pull request still listed then was not really taken out.
pub const OWN_HOLD: u64 = 600;

/// What is kept of GitHub's answers to conditional requests, one cache for the process (every
/// queue has two readers): entries and bytes, the bytes being what is held (the text, its key and
/// ETag, and `CACHE_ENTRY_OVERHEAD` for the map slots), not just the text.
pub const CACHE_ENTRIES: usize = 2000;
pub const CACHE_BYTES: usize = 32 << 20;
const CACHE_ENTRY_OVERHEAD: usize = 160;

/// What an answer from GitHub amounts to. Status 0: none came (or the request was not sent because
/// the queue is waiting out a rate limit); the body then says why in `message`.
#[derive(Clone, Debug)]
pub struct Reply {
    pub status: u16,
    pub etag: Option<String>,
    pub body: Value,
    /// The size of the answer's text.
    pub bytes: usize,
}

impl Reply {
    pub fn none(why: impl Into<String>) -> Reply {
        Reply { status: 0, etag: None, body: json!({"message": why.into()}), bytes: 0 }
    }

    /// The failure in words, for a message: what was asked, the status and what GitHub said.
    pub fn failure(&self, what: &str) -> String {
        let said = self.body["message"].as_str().map(str::to_string).unwrap_or_else(|| self.body.to_string());
        let said: String = said.chars().take(200).collect();
        if self.status == 0 { format!("{what}: {said}") } else { format!("{what}: {} {said}", self.status) }
    }
}

/// The two ways the reader talks to GitHub. The real one is `gh::Reader`; the tests have a fake
/// that counts requests.
pub trait Net {
    /// GET `path` (under the API root) with `If-None-Match: etag` when there is one.
    fn get(&mut self, path: &Path, etag: Option<&str>) -> Reply;
    /// POST a GraphQL query with its variables.
    fn graphql(&mut self, query: &str, vars: &Value) -> Reply;
}

/// What the loop learns about one owner: the repositories that had labelled pull requests the last
/// time the search ran, and what stopped the search from seeing all of them, if anything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Discovery {
    pub repos: Vec<String>,
    pub problem: Option<String>,
    /// The search ran in this call (it is not the last answer being handed out again).
    pub ran: bool,
}

#[derive(Default)]
struct Entry {
    /// The pass this repository was last read in, and the error that read ended in (if any).
    asked: Option<(u64, Option<String>)>,
    tags: Tags,
    /// When `data` was last read in full.
    at: Mono,
    /// The last listing that was read without error, whatever its age.
    data: Option<Arc<Vec<Labelled>>>,
    /// The greatest `updated` of the last listing GitHub gave (never of what `fresh` wrote into
    /// `data`): where the next read of changes stops.
    mark: String,
    /// The last read failed: read in full next time.
    stale: bool,
    /// Reads in a row whose count and list differed.
    uneven: u32,
    /// A read that is not believed yet, a label that does not exist, or one treated as gone.
    doubt: Option<Doubt>,
    /// Pull requests the queue took out itself, or `fresh` found out of the set (number, when), left
    /// out of what is returned until the listing agrees.
    gone: BTreeMap<u64, Mono>,
    /// The last time the listing had a pull request in it.
    labelled: Option<Mono>,
    /// What the queues' saved states say they hold, until the first read: what that read is
    /// compared with when there is no listing.
    seeded: BTreeSet<u64>,
    /// What each queue of the repository (by its base) has in a batch under test or waiting, as it
    /// last told (`Shared::in_flight`): a read that lacks one of these is not believed at once.
    inflight: BTreeMap<String, BTreeSet<u64>>,
    /// Why the last read failed, when it is one of the causes that are known (see `Shared::cause`).
    cause: Option<crate::core::failing::Cause>,
}

impl Entry {
    /// What the pass is told: the listing without what the queue has itself just taken out.
    fn view(&self) -> Arc<Vec<Labelled>> {
        match &self.data {
            None => Arc::default(),
            Some(d) if self.gone.is_empty() => d.clone(),
            Some(d) => Arc::new(d.iter().filter(|p| !self.gone.contains_key(&p.number)).cloned().collect()),
        }
    }

    /// What a read starts from, taken under the lock so the network is asked without it.
    fn snap(&self) -> Snap {
        let told = if self.data.is_none() { self.seeded.len() } else { self.view().len() };
        let inflight = self.inflight.values().flatten().copied().filter(|n| !self.gone.contains_key(n)).collect();
        Snap { tags: self.tags.clone(), prev: self.data.clone(), told, doubt: self.doubt.clone(), mark: self.mark.clone(), inflight }
    }

    /// What a pass that holds (a drop waits for its confirming read, the label is missing or gone, the
    /// repository cannot be reached) is told: the listing there is, or the error when there is none:
    /// never an empty list that is not one.
    fn held(&self, repo: &str, label: &str) -> Result<Arc<Vec<Labelled>>, String> {
        match (&self.doubt, &self.data) {
            (Some(Doubt::Missing { why, .. } | Doubt::Lost { why, .. }), _) => Err(why.clone()),
            (Some(Doubt::Suspect { was, now, lost, .. }), None) => Err(doubt::suspect_text(repo, label, *was, *now, lost)),
            (_, None) => Err(format!("{repo}: no listing of the pull requests with the label `{label}` has been read yet")),
            (_, Some(_)) => Ok(self.view()),
        }
    }
}

#[derive(Default)]
struct Search {
    tried: Option<Mono>,
    found: Discovery,
}

struct Inner {
    pass: AtomicU64,
    repos: Mutex<HashMap<String, Entry>>,
    owners: Mutex<HashMap<String, Search>>,
    cache: Mutex<Lru<(String, String)>>,
    /// What the loop should say once: a drop that is not believed, a hold that ran out.
    notes: Mutex<Vec<String>>,
}

impl Default for Inner {
    fn default() -> Self {
        Inner { pass: AtomicU64::new(0), repos: Default::default(), owners: Default::default(), cache: Mutex::new(Lru::new(CACHE_ENTRIES, CACHE_BYTES)), notes: Default::default() }
    }
}

/// What every reader of one process (one token) shares: the reads of this pass, what was last read
/// of each repository, who is waiting for a rate limit to end, and the answers kept for conditional
/// requests.
#[derive(Clone, Default)]
pub struct Shared(Arc<Inner>);

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn key(repo: &str, label: &str) -> String {
    format!("{}\n{}", repo.to_lowercase(), fold(label))
}

/// What is said of a repository that could not be reached for `MISSING_FOR` and is treated as gone.
fn abandoned_words(repo: &str) -> String {
    format!("{repo}: it could not be reached for {} hours and is treated as gone: nothing is written to it; it is asked about again every {} minutes", MISSING_FOR / 3600, FULL_READ_EVERY / 60)
}

/// Question 1: the most recently updated open issue or pull request with the label.
pub fn probe_path(repo: &str, label: &str) -> Path {
    Path::repo(repo).then("/issues").query("labels", label).query("state", "open").query("sort", "updated").query("direction", "desc").query("per_page", "1")
}

/// Question 2: the newest page of the repository's issue event feed.
pub fn events_path(repo: &str) -> Path {
    Path::repo(repo).then("/issues/events").query_num("per_page", feed::FEED_PAGE as u64)
}

/// The label itself: 200, or 404 when it does not exist (GitHub ignores case here too).
pub fn label_path(repo: &str, label: &str) -> Path {
    Path::repo(repo).then("/labels").seg(label)
}

impl Shared {
    /// A new pass starts: what was read before is read again if asked for. Called by the loop.
    pub fn begin_pass(&self) {
        self.0.pass.fetch_add(1, Ordering::SeqCst);
    }

    /// The last listing of a repository that was read without error, however old.
    pub fn known(&self, repo: &str, label: &str) -> Option<Arc<Vec<Labelled>>> {
        locked(&self.0.repos).get(&key(repo, label)).filter(|e| e.data.is_some()).map(Entry::view)
    }

    /// Whether the repository had a labelled pull request within `HOT_FOR` seconds.
    pub fn hot(&self, repo: &str, label: &str, now: Mono) -> bool {
        locked(&self.0.repos).get(&key(repo, label)).and_then(|e| e.labelled).is_some_and(|t| now.since(t) < HOT_FOR)
    }

    /// The queue changed what the questions can say (it merged pull requests, took a label off): the
    /// next pass asks without the ETags, so it reads at once what changed.
    pub fn forget(&self, repo: &str, label: &str) {
        if let Some(e) = locked(&self.0.repos).get_mut(&key(repo, label)) {
            e.tags = Tags::default();
            e.asked = None;
        }
    }

    /// The queue itself took these pull requests out of the set (landed them, or took the label
    /// off): they are left out of what the pass is told until GitHub's listing agrees, and the next
    /// pass reads at once.
    pub fn took_out(&self, repo: &str, label: &str, numbers: &[u64], now: Mono) {
        if let Some(e) = locked(&self.0.repos).get_mut(&key(repo, label)) {
            for n in numbers {
                e.gone.insert(*n, now);
            }
            e.tags = Tags::default();
            e.asked = None;
        }
    }

    /// The number of the pass the loop is in (`begin_pass` counts them): what is done once a pass keeps this.
    pub fn pass(&self) -> u64 {
        self.0.pass.load(Ordering::SeqCst)
    }

    /// What the loop should say once (and is not asked again): drained.
    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut *locked(&self.0.notes))
    }

    fn note(&self, text: String) {
        locked(&self.0.notes).push(text);
    }

    /// What the queues of a repository hold according to their saved states, told before the first
    /// read: with no listing yet the read is held against this, so that a first read that says "none"
    /// after a restart is doubted like any other drop. Only before the first read.
    pub fn seed(&self, repo: &str, label: &str, numbers: &[u64]) {
        let mut m = locked(&self.0.repos);
        let e = m.entry(key(repo, label)).or_default();
        if e.data.is_none() {
            e.seeded.extend(numbers.iter().copied());
        }
    }

    /// What one queue of the repository (by its base) has in a batch under test or waiting, told at
    /// the end of each of its passes and when it opens: a read that lacks one of these that the listing
    /// before had is held and confirmed like a drop, however small (see `doubt`). A pull request the
    /// queue itself took out is not counted missing.
    pub fn in_flight(&self, repo: &str, label: &str, queue: &str, numbers: &[u64]) {
        let mut m = locked(&self.0.repos);
        let e = m.entry(key(repo, label)).or_default();
        if numbers.is_empty() {
            e.inflight.remove(queue);
        } else {
            e.inflight.insert(queue.to_string(), numbers.iter().copied().collect());
        }
    }

    /// Why the last read of this repository's labelled pull requests failed, when it is known
    /// (the label does not exist, the repository cannot be reached): None after a read that worked and
    /// for any other failure.
    pub fn cause(&self, repo: &str, label: &str) -> Option<crate::core::failing::Cause> {
        locked(&self.0.repos).get(&key(repo, label)).and_then(|e| e.cause.clone())
    }

    /// The label did not exist for `MISSING_FOR` and is treated as gone: the listing is empty.
    pub fn gone(&self, repo: &str, label: &str) -> bool {
        locked(&self.0.repos).get(&key(repo, label)).is_some_and(|e| matches!(e.doubt, Some(Doubt::Gone { .. })))
    }

    /// The repository could not be reached for `MISSING_FOR` and is treated as gone: nothing is written
    /// to it any more, and its queues are closed here.
    pub fn lost(&self, repo: &str, label: &str) -> bool {
        locked(&self.0.repos).get(&key(repo, label)).is_some_and(|e| matches!(e.doubt, Some(Doubt::Abandoned { .. })))
    }

    /// The words that were said of a repository found unreachable, as long as it is (given up or not).
    fn unreachable_words(&self, repo: &str, label: &str) -> Option<String> {
        match &locked(&self.0.repos).get(&key(repo, label))?.doubt {
            Some(Doubt::Lost { why, .. }) => Some(why.clone()),
            Some(Doubt::Abandoned { .. }) => Some(abandoned_words(repo)),
            _ => None,
        }
    }

    /// Whether the error of opening a queue is still to be said: not when it is the words of a repository
    /// found unreachable, which the notes said when it was found and when it was given up (it comes back
    /// as the error at every pass while the repository is held).
    pub fn unsaid(&self, repo: &str, label: &str, error: &str) -> bool {
        self.unreachable_words(repo, label).as_deref() != Some(error)
    }

    /// The default branch of a repository whose queue is being opened without a configured base. A
    /// repository that cannot be reached (404, or moved) is in the same state as one a read finds so:
    /// said with since-when, asked about again every `FULL_READ_EVERY` and not at every pass (the read
    /// and the opening share that state), and given up after `MISSING_FOR`; the error is the words in
    /// every case, without a request while it waits. Any other failure is an error of this call only.
    pub fn default_branch(&self, repo: &str, label: &str, net: &mut dyn Net, now: Mono) -> Result<String, String> {
        let k = key(repo, label);
        if let Some(e) = locked(&self.0.repos).get(&k) {
            match &e.doubt {
                Some(Doubt::Lost { since, why, .. }) if now.since(*since) < FULL_READ_EVERY => return Err(why.clone()),
                Some(Doubt::Abandoned { since }) if now.since(*since) < FULL_READ_EVERY => return Err(abandoned_words(repo)),
                _ => {}
            }
        }
        let own = net.get(&Path::repo(repo), None);
        if own.status == 200 {
            return own.body["default_branch"].as_str().filter(|b| !b.is_empty()).map(str::to_string).ok_or_else(|| format!("{repo}: the repository has no default branch"));
        }
        let Some(bare) = fetch::repository_words(net, repo, &own) else { return Err(own.failure(&format!("{repo}: asking for its default branch"))) };
        let mut m = locked(&self.0.repos);
        let e = m.entry(k).or_default();
        Err(self.unreachable(e, repo, bare, now).err().unwrap_or_else(|| abandoned_words(repo)))
    }

    /// A repository that is treated as lost and is not due to be asked about again (every
    /// `FULL_READ_EVERY`): its queue is not opened again until it is.
    pub fn lost_and_waiting(&self, repo: &str, label: &str, now: Mono) -> bool {
        locked(&self.0.repos).get(&key(repo, label)).is_some_and(|e| matches!(e.doubt, Some(Doubt::Abandoned { since }) if now.since(since) < FULL_READ_EVERY))
    }

    /// Every open pull request of `repo` that carries `label`, on any base: read at most once a pass
    /// (a second ask in the same pass gets the same answer, the same error too, without a request),
    /// and when nothing relevant happened since the last read, for two conditional requests.
    pub fn read(&self, repo: &str, label: &str, net: &mut dyn Net, now: Mono) -> Result<Arc<Vec<Labelled>>, String> {
        let (k, pass) = (key(repo, label), self.0.pass.load(Ordering::SeqCst));
        let (snap, plan) = {
            let mut m = locked(&self.0.repos);
            let e = m.entry(k.clone()).or_default();
            if let Some((p, err)) = &e.asked {
                if *p == pass {
                    return match (err, &e.data) {
                        (Some(err), _) => Err(err.clone()),
                        (None, Some(_)) => Ok(e.view()),
                        (None, None) => Err(format!("{repo}: no listing")),
                    };
                }
            }
            let plan = doubt::plan(e.data.is_some(), e.stale, now.since(e.at), e.doubt.as_ref(), now);
            if plan == Plan::Hold {
                let held = e.held(repo, label);
                e.asked = Some((pass, held.as_ref().err().cloned()));
                return held;
            }
            (e.snap(), plan)
        };
        let got = fetch::fetch(net, repo, label, &snap, plan);
        let mut m = locked(&self.0.repos);
        let e = m.entry(k).or_default();
        let told = self.apply(e, (repo, label), now, got);
        e.asked = Some((pass, told.as_ref().err().cloned()));
        told
    }

    /// What a read's result does to what is kept, and what the pass is told of it.
    fn apply(&self, e: &mut Entry, (repo, label): (&str, &str), now: Mono, got: Result<Fetched, String>) -> Result<Arc<Vec<Labelled>>, String> {
        e.cause = None;
        match got {
            Ok(Fetched::Same { tags }) => {
                e.tags = tags;
                Ok(e.view())
            }
            Ok(Fetched::New { tags, list, full, mark }) => {
                let held: HashSet<u64> = list.iter().map(|p| p.number).collect();
                let mut late = Vec::new();
                e.gone.retain(|n, t| {
                    let keep = held.contains(n) && now.since(*t) < OWN_HOLD;
                    if held.contains(n) && !keep {
                        late.push(*n);
                    }
                    keep
                });
                for n in late {
                    self.note(format!("{repo}: #{n} was taken out by the queue {OWN_HOLD} s ago and GitHub still lists it open with the label `{label}`: it counts as queued again"));
                }
                if !list.is_empty() {
                    e.labelled = Some(now);
                }
                if full {
                    e.at = now;
                }
                match e.doubt.take() {
                    Some(Doubt::Gone { .. }) => self.note(format!("{repo}: the label `{label}` exists again: the pull requests that carry it ({} now) enter as new", list.len())),
                    Some(Doubt::Lost { .. } | Doubt::Abandoned { .. }) => self.note(format!("{repo}: can be reached again: the pull requests with the label `{label}` ({} now) enter as new", list.len())),
                    Some(_) => self.note(format!("{repo}: the listing of pull requests with the label `{label}` is believed again: {} now", list.len())),
                    None => {}
                }
                (e.tags, e.data, e.mark, e.stale, e.uneven) = (tags, Some(Arc::new(list)), mark, false, 0);
                e.seeded.clear();
                Ok(e.view())
            }
            Ok(Fetched::Uneven { listed, total }) => {
                e.uneven += 1;
                e.stale = true;
                let n = e.uneven;
                let said = format!("{repo}: GitHub counts {total} pull requests with the label `{label}` and the read listed {listed}: the set moved while it was read, so this read is not used and the listing from before stands");
                if n < 3 {
                    return Err(said);
                }
                let said = format!("{said} ({n} reads in a row)");
                if n == 3 {
                    self.note(said.clone());
                }
                Err(said)
            }
            Ok(Fetched::Suspect { was, now: n, lost }) => {
                self.note(doubt::suspect_text(repo, label, was, n, &lost));
                e.doubt = Some(Doubt::Suspect { since: now, was, now: n, lost });
                e.held(repo, label)
            }
            Ok(Fetched::Missing(f)) => {
                e.cause = Some(f.cause);
                self.missing(e, repo, label, f.words, now)
            }
            Ok(Fetched::Lost(f)) => {
                e.cause = Some(f.cause);
                self.unreachable(e, repo, f.words, now)
            }
            Ok(Fetched::StillGone) => {
                e.doubt = Some(Doubt::Gone { since: now });
                Ok(e.view())
            }
            // The previous listing stays as it was; this pass has the error.
            Err(err) => {
                e.stale = true;
                Err(err)
            }
        }
    }

    /// The label does not exist (the confirming read found it so): the queue holds what it has until
    /// `MISSING_FOR` is out, then the label is treated as gone: the listing is empty, which the loop
    /// answers as it does when the last pull request leaves.
    fn missing(&self, e: &mut Entry, repo: &str, label: &str, bare: String, now: Mono) -> Result<Arc<Vec<Labelled>>, String> {
        let (first, why) = match &e.doubt {
            Some(Doubt::Missing { first, why, .. }) => (*first, why.clone()),
            _ => {
                let until = crate::stamp(crate::now() + MISSING_FOR);
                let why = format!("{bare}; if it is still missing at {until} ({} hours from when this was found) it is treated as gone: batches called off, test branches deleted, the queue closed, each pull request told why (a restart of the program counts the time again)", MISSING_FOR / 3600);
                self.note(format!("{repo}: {why}"));
                (now, why)
            }
        };
        if now.since(first) < MISSING_FOR {
            e.doubt = Some(Doubt::Missing { since: now, first, why: why.clone() });
            return Err(why);
        }
        self.note(format!("{repo}: the label `{label}` has not existed for {} hours: it is treated as gone, and the pull requests that carried it are dequeued; if it is created again, those that carry it enter as new", MISSING_FOR / 3600));
        e.doubt = Some(Doubt::Gone { since: now });
        (e.data, e.tags, e.mark, e.at, e.stale) = (Some(Arc::default()), Tags::default(), String::new(), now, false);
        e.gone.clear();
        e.seeded.clear();
        Ok(e.view())
    }

    /// The repository cannot be reached (404, or moved): the queue holds what it has, and the pass has
    /// the words (with when it was found and when it is given up), until `MISSING_FOR` is out; then the
    /// repository is treated as gone: the listing is empty and nothing is written to it (`lost`).
    fn unreachable(&self, e: &mut Entry, repo: &str, bare: String, now: Mono) -> Result<Arc<Vec<Labelled>>, String> {
        let (first, why) = match &e.doubt {
            Some(Doubt::Lost { first, why, .. }) => (*first, why.clone()),
            Some(Doubt::Abandoned { .. }) => {
                e.doubt = Some(Doubt::Abandoned { since: now });
                return Ok(e.view());
            }
            _ => {
                let (found, until) = (crate::stamp(crate::now()), crate::stamp(crate::now() + MISSING_FOR));
                let why = format!("{repo}: {bare} (found at {found}); the queue holds what it has and does nothing on it, asks again every {} minutes, and if it is still so at {until} ({} hours from when this was found) the queue is closed here without writing anything to the repository, its saved state kept aside (a restart of the program counts the time again)", FULL_READ_EVERY / 60, MISSING_FOR / 3600);
                self.note(why.clone());
                (now, why)
            }
        };
        if now.since(first) < MISSING_FOR {
            e.doubt = Some(Doubt::Lost { since: now, first, why: why.clone() });
            return Err(why);
        }
        self.note(format!("{repo}: could not be reached for {} hours: it is treated as gone, the queue for it is closed here and nothing is written to it", MISSING_FOR / 3600));
        e.doubt = Some(Doubt::Abandoned { since: now });
        (e.data, e.tags, e.mark, e.at, e.stale) = (Some(Arc::default()), Tags::default(), String::new(), now, false);
        e.gone.clear();
        e.seeded.clear();
        e.inflight.clear();
        Ok(e.view())
    }

    /// What GitHub says now about these pull requests, in one request per 50, never from what this
    /// has read before: every one that exists, whatever its label, base or state. The listing takes
    /// the answer in: a pull request that is open and carries the label has its entry replaced (or
    /// added); one that is not open, no longer carries the label or does not exist is out of the
    /// listing and counted like one the queue took out (it is left out of what the pass is told until
    /// the listing agrees, and a drop being confirmed is held against it).
    pub fn fresh(&self, repo: &str, label: &str, numbers: &[u64], net: &mut dyn Net, now: Mono) -> Result<Vec<Labelled>, String> {
        let mut found = Vec::new();
        for chunk in numbers.chunks(50) {
            found.extend(list::fresh(net, repo, chunk)?);
        }
        if let Some(e) = locked(&self.0.repos).get_mut(&key(repo, label)) {
            if let Some(d) = &e.data {
                let queued = |p: &&Labelled| p.state == PrState::Open && p.labels.iter().any(|l| same_label(l, label));
                let mut v: Vec<Labelled> = d.iter().filter(|p| !numbers.contains(&p.number)).cloned().collect();
                v.extend(found.iter().filter(queued).cloned());
                v.sort_by_key(|p| p.number);
                for n in numbers {
                    if found.iter().filter(queued).any(|p| p.number == *n) {
                        e.gone.remove(n);
                    } else if d.iter().any(|p| p.number == *n) {
                        e.gone.insert(*n, now);
                    }
                }
                e.data = Some(Arc::new(v));
            }
        }
        Ok(found)
    }

    /// The repositories under `owner` that have open, non-draft pull requests with the label: one
    /// search, at most once in `DISCOVER_EVERY` seconds, cursor to the end, and past the 1000 results
    /// GitHub's search shows of one query by asking again from the creation time of the last one seen
    /// (see `search_repos`). A search that fails or is cut by its bound returns what the last good
    /// one found, with the reason: nothing is dropped because the search did not answer.
    pub fn discover(&self, owner: &str, label: &str, net: &mut dyn Net, now: Mono) -> Discovery {
        let k = owner.to_lowercase();
        {
            let m = locked(&self.0.owners);
            if let Some(s) = m.get(&k) {
                if s.tried.is_some_and(|t| now.since(t) < DISCOVER_EVERY) {
                    return Discovery { ran: false, ..s.found.clone() };
                }
            }
        }
        let got = list::search_repos(net, owner, label);
        let mut m = locked(&self.0.owners);
        let s = m.entry(k).or_default();
        s.tried = Some(now);
        match got {
            Ok((repos, problem)) => s.found = Discovery { repos: repos.into_iter().collect(), problem, ran: true },
            Err(e) => s.found.problem = Some(e),
        }
        Discovery { ran: true, ..s.found.clone() }
    }

    /// Remember what an answer said about the rate limits (the readers call this on every answer).
    pub fn observe(&self, resource: &str, d: Decision, now: Mono) {
        Limits::of_process().observe(resource, d, now);
    }

    /// The wait that stops requests of this resource.
    pub fn blocks(&self, resource: &str, now: Mono) -> Option<Wait> {
        Limits::of_process().blocks(resource, now)
    }

    /// The wait that holds the whole pass, if there is one.
    pub fn waiting(&self, now: Mono) -> Option<Wait> {
        Limits::of_process().waiting(now)
    }

    /// The ETag kept for a request of this key, if any.
    pub fn cached_tag(&self, key: &str) -> Option<String> {
        locked(&self.0.cache).peek(key).map(|c| c.0.clone())
    }

    /// The text kept for a request of this key (the answer to a 304); it counts as used.
    pub fn cached_text(&self, key: &str) -> Option<String> {
        locked(&self.0.cache).get(key).map(|c| c.1.clone())
    }

    pub fn keep(&self, key: String, etag: String, text: String) {
        let bytes = text.len() + key.len() + etag.len() + CACHE_ENTRY_OVERHEAD;
        locked(&self.0.cache).put(key, (etag, text), bytes);
    }

    /// How much the cache holds: entries and bytes.
    pub fn cache_size(&self) -> (usize, usize) {
        let c = locked(&self.0.cache);
        (c.len(), c.bytes())
    }
}

/// For the live test in `http_tests.rs`: the page of what changed, as the read asks for it.
#[cfg(test)]
pub(super) fn list_changed_for_test(net: &mut dyn Net, repo: &str, label: &str, mark: &str) -> Result<(Vec<Labelled>, usize), String> {
    list::list_changed(net, repo, label, mark)
}

#[cfg(test)]
mod access_tests;
#[cfg(test)]
mod doubt_tests;
#[cfg(test)]
mod feed_tests;
#[cfg(test)]
mod fresh_tests;
#[cfg(test)]
mod members_tests;
#[cfg(test)]
mod restart_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tick_tests;
