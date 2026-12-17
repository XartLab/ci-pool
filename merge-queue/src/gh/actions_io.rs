//! The GitHub calls behind `crate::actions`: reading the facts of a pull request, sending the
//! calls an action planned, and the three actions that need answers between their steps
//! (`squash`, `backport`, `copy`). Every list is read to its end (`all_pages`); a list that is
//! too long or cannot be read is an error, never a shorter list.
use super::fail::{Act, Fail, Kind};
use super::labelled::Net;
use super::wire::Path;
use super::{Names, Reader};
use crate::core::{Labelled, PrState};
use crate::actions::{self, Call, Ctx, Plan, PrFacts, Review};
use queue_settings::ActionSpec;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub struct Io {
    pub r: Reader,
    /// False for a dry run: facts are read, no call that changes anything is sent.
    pub write: bool,
    pub ctx: Ctx,
    /// What each commenter was allowed to do, kept ten minutes.
    pub perms: std::collections::HashMap<String, (crate::commands::Perm, u64)>,
    /// A stand-in for GitHub (method, path, body) -> (status, answer), used by tests.
    /// The stand-in for GitHub in `Io::stand_in` (tests): what is behind the wire.
    stood_in: bool,
    /// The queue these commands act for (`Io::serving`): what the holds and requirements are judged by.
    pub(super) queue: Option<(queue_settings::Settings, String)>,
    /// Seconds added to the clock (tests move time forward without waiting).
    pub skew: u64,
    /// Whether a pull request is from a fork, and who wrote it: read once, kept ten minutes.
    /// The most writes a minute and an hour (`writes_per_minute`, `writes_per_hour`), and the hour so far.
    pub per_min: u32,
    pub per_hour: u32,
    pub budget: crate::owed::Budget,
    /// The acknowledgements among them: they may use half of it, never the other half.
    pub ack_budget: crate::owed::Budget,
    /// The other half: actions and notices. While acknowledgements wait (`ack_waiting`) they are
    /// held to it, so the acknowledgements of a busy pass are not starved.
    pub act_budget: crate::owed::Budget,
    pub ack_waiting: bool,
    /// The write being made is an acknowledgement (a reaction).
    pub ack: bool,
    /// Requests read in this pass (the commands' share of them is limited).
    pub reads: usize,
    /// This Io advances its own pass of the shared list (no loop does it for it).
    pub own_pass: bool,
    /// Writes wait until this time (seconds): GitHub said it is being asked too often. Kept in the
    /// memory file, so a restart does not go on at once.
    pub paused_until: u64,
    /// The key of the action being run: what its comment is marked with.
    pub key: String,
    /// When an earlier try of that action may have posted its comment (0: none did): the search
    /// for the comment reads only what was written since.
    pub sending_since: u64,
    /// Refs made to keep the old head of a squashed pull request, with their time; the caller keeps them.
    pub backups: Vec<(String, u64)>,
    /// Whether a pull request is a fork's, and who made it, as asked in this pass.
    pub fork_memo: BTreeMap<u64, (bool, String, String)>,
    /// The comments whose command was judged in this pass (what they say, who wrote them and what the
    /// head was are as fresh as the pass: no second read of the comment).
    pub judged_now: std::collections::BTreeSet<u64>,
    /// When this pass began (seconds): a permission read since then is as fresh as a command needs.
    pub pass_at: u64,
    /// The id of the queue's own account (0: not known).
    pub own_id: u64,
    /// Requests that change something sent so far (what a pass wrote, to tell a command that wrote from one that did not).
    pub sent: usize,
    /// Whether the account of the token was read from GitHub in this pass (and is to be kept in the memory).
    pub read_login: bool,
    /// Commits made for a branch that is not made yet, by what they are made from (see `Memory::made`).
    pub made: BTreeMap<String, String>,
    /// `copy_fork_pull_requests`.
    pub fork_copy: bool,
}

/// The id of the comment in `list` that the queue wrote and that carries `mark`. With the account's
/// login known it is the one by that account. When the token's login cannot be read (an app's
/// installation token) the marker alone is not enough, since anybody can write words: the comment
/// must come from a bot or a GitHub App, which a person's comment never does.
pub fn ours(list: &[Value], login: &str, mark: &str) -> Option<u64> {
    use crate::who::{find_own, Author, Found};
    // Nobody's comment is ours while the account of the token is not known: the answer waits.
    if login.is_empty() {
        return None;
    }
    // An app is `name[bot]` for GitHub and `name` in a config.
    [login.to_string(), format!("{login}[bot]")].iter().find_map(|l| match find_own(list, Some(&Author { login: l.clone(), id: 0 }), mark, &mut || None) {
        Found::Ours(id) => Some(id),
        _ => None,
    })
}

/// Whether `author` is the account `login` names (an app is `name[bot]` for GitHub and `name` in a config).
pub fn is_account(author: &str, login: &str) -> bool {
    !login.is_empty() && (author.eq_ignore_ascii_case(login) || author.strip_suffix("[bot]").is_some_and(|a| a.eq_ignore_ascii_case(login)))
}

/// How many entries the permission and fork caches hold: the one used longest ago goes first.
const CACHE_MAX: usize = 500;

/// Keep `m` to `CACHE_MAX` entries by dropping the oldest.
pub fn trim<K: Clone + Eq + std::hash::Hash, V>(m: &mut std::collections::HashMap<K, V>, at: impl Fn(&V) -> u64) {
    while m.len() > CACHE_MAX {
        let Some(k) = m.iter().min_by_key(|(_, v)| at(v)).map(|(k, _)| k.clone()) else { return };
        m.remove(&k);
    }
}

pub type Fake = Box<dyn FnMut(&str, &str, Option<&Value>) -> (u16, Value) + Send>;

/// A stand-in for GitHub, put behind the reader's wire in a test: every request, the commands' own and the
/// reader's (the shared list, the requirements, the holds), goes to it through the one transport seam.
struct Stand(Fake);

impl super::transport::Wire for Stand {
    fn call(&mut self, method: &str, path: &Path, body: Option<&Value>, _etag: Option<&str>, _version: Option<&str>) -> super::transport::Outcome {
        let (status, v) = (self.0)(method, path.as_str(), body);
        super::transport::Outcome::Sent(super::transport::Reply { status, text: v.to_string(), heads: super::limit::Heads::default() })
    }
}

/// Text that came from a person or from GitHub, made safe to show in a reply: no markup, no
/// control characters, short.
pub fn plain(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() && !"`<>[]|&@".contains(*c)).take(120).collect()
}

pub(super) fn owner(repo: &str) -> &str {
    repo.split('/').next().unwrap_or("")
}

/// Commits of an unfinished `copy` or `backport` kept in the memory at most.
pub const MADE_KEPT: usize = 200;
/// The most pages (of 100) a list of the commands' pass is read for: a longer one is an error that names the list.
pub const LIST_PAGES_MAX: u32 = 10_000;

impl Io {
    pub fn new(repo: &str, token: &str, write: bool, bot: &str, queue_label: &str) -> Io {
        let names = Names { repo: repo.to_string(), base: String::new(), label: queue_label.to_string(), build_branch: String::new(), test_branch: String::new(), land_branch: String::new() };
        Io { r: Reader::new(names, token), write, ctx: Ctx { repo: repo.to_string(), queue_label: queue_label.to_string(), bot: bot.to_string(), head_ref: String::new() }, perms: Default::default(), stood_in: false, queue: None, skew: 0, per_min: 20, per_hour: 400, budget: Default::default(), ack_budget: Default::default(), act_budget: Default::default(), ack_waiting: false, ack: false, reads: 0, own_pass: true, paused_until: 0, key: String::new(), sending_since: 0, backups: Vec::new(), made: BTreeMap::new(), read_login: false, sent: 0, fork_memo: BTreeMap::new(), judged_now: Default::default(), pass_at: 0, own_id: 0, fork_copy: false }
    }

    /// Put a stand-in for GitHub behind the reader's wire (tests): nothing else changes, so what the
    /// reader asks of GitHub (the shared list, the requirements, the holds) goes to it too.
    pub fn stand_in(&mut self, fake: Fake) {
        self.r.wire = Box::new(Stand(fake));
        self.stood_in = true;
    }

    /// Seconds since 1970, by this account's clock.
    /// Read the pull requests' facts from the process's shared list.
    pub fn sharing(mut self, shared: &super::labelled::Shared) -> Io {
        self.r = self.r.sharing(shared);
        self.own_pass = false;
        self
    }

    pub fn now(&self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) + self.skew
    }

    pub fn get(&mut self, path: &Path) -> Result<Value, Fail> {
        self.reads += 1;
        if let Some(r) = self.r.held_back(super::limit::resource_of(path.as_str())) {
            return Err(Fail::new(Kind::RateLimited(60), format!("GET {path}: {}", r.body["message"].as_str().unwrap_or("not sent"))));
        }
        let a = self.r.answer(path);
        match a.status {
            200 => Ok(a.body),
            0 => Err(Fail::new(Kind::Network, format!("GET {path}: {}", a.body["message"].as_str().unwrap_or("")))),
            s => Err(Fail::of_status(s, format!("GET {path}: {s} {}", a.body.to_string().chars().take(200).collect::<String>()))),
        }
    }

    /// The bot's own comment on pull request `n` that carries `mark`: only when an earlier try
    /// may have posted it (`since` > 0), and then only the comments written since (a few minutes
    /// before, for clocks that differ), not the whole list. 0: this is the first try, none is there.
    pub fn marked_comment(&mut self, n: u64, mark: &str, since: u64) -> Result<Option<u64>, Fail> {
        if since == 0 {
            return Ok(None);
        }
        let repo = self.ctx.repo.clone();
        let from = crate::commands::rfc(since.saturating_sub(300) as i64);
        let list = self.pages("comments of the pull request", &Path::repo(&repo).then("/issues").num(n).then("/comments").query("since", &from))?;
        Ok(ours(&list, &self.ctx.bot, mark))
    }

    /// Every entry of a list, 100 a page, until a short page, to at most `LIST_PAGES_MAX` pages: a list that is
    /// longer is an error that names itself, not a shorter list.
    pub fn pages(&mut self, what: &str, path: &Path) -> Result<Vec<Value>, Fail> {
        self.pages_while(what, path, |p| (p, false))
    }

    /// Like `pages`, but `take` sees each page and says which entries to keep and whether to stop
    /// (a listing sorted by time is read only as far as it is needed).
    pub fn pages_while(&mut self, what: &str, path: &Path, take: impl FnMut(Vec<Value>) -> (Vec<Value>, bool)) -> Result<Vec<Value>, Fail> {
        match self.pages_upto(what, path, LIST_PAGES_MAX, take)? {
            (list, false) => Ok(list),
            (_, true) => Err(Fail::other(format!("{what}: more than {LIST_PAGES_MAX} pages"))),
        }
    }

    /// `pages_while` for at most `max` pages: the list and whether there was more (`max` full pages and a next one
    /// that is not empty).
    pub fn pages_upto(&mut self, what: &str, path: &Path, max: u32, mut take: impl FnMut(Vec<Value>) -> (Vec<Value>, bool)) -> Result<(Vec<Value>, bool), Fail> {
        let mut out = Vec::new();
        super::paging::walk(
            max.saturating_add(1),
            |n| {
                let answer = self.get(&path.clone().query_num("per_page", 100).query_num("page", u64::from(n)))?;
                let Value::Array(page) = answer else { return Err(Fail::other(format!("{what}: expected a list on page {n}"))) };
                if n > max {
                    return Ok(super::paging::Step::Done((std::mem::take(&mut out), !page.is_empty())));
                }
                let more = super::paging::Step::<(Vec<Value>, bool)>::more(&page);
                let full = page.len() >= 100;
                let (kept, stop) = take(page);
                out.extend(kept);
                Ok(if stop || !full { super::paging::Step::Done((std::mem::take(&mut out), false)) } else { more })
            },
            |cut| Fail::other(cut.why(what, || format!("{what}: more than {max} pages"))),
        )
    }

    /// Any request with a body that changes something. Refused in a dry run.
    pub fn send(&mut self, method: &str, path: &Path, body: Option<Value>) -> Result<(u16, Value), Fail> {
        if !self.write {
            return Err(Fail::new(Kind::Dry, format!("dry run: {method} {path} not sent")));
        }
        // An answer (a comment or a reaction) is not written while the account of the token is unknown:
        // it could not be told from somebody else's if the answer to the request was lost.
        if self.ctx.bot.is_empty() && method == "POST" && (path.as_str().ends_with("/comments") || path.as_str().ends_with("/reactions")) {
            return Err(Fail::new(Kind::Identity, format!("{method} {path} waits until the account of the token is known: set `queue.bot_name`")));
        }
        let left = self.paused_until.saturating_sub(self.now());
        if left > 0 {
            return Err(Fail::new(Kind::RateLimited(left), format!("{method} {path}: rate limited, writes wait {left}s")));
        }
        let now = self.now();
        // Acknowledgements have half the budget; the other half is for actions and notices. No write is
        // exempt: a `dequeue` goes first in the order, not past the ceiling.
        if self.ack && self.ack_budget.room(now, (self.per_min / 2).max(1), (self.per_hour / 2).max(1)) == 0 {
            return Err(Fail::new(Kind::Budget, format!("{method} {path} waits for the acknowledgements' half of the write budget")));
        }
        if !self.ack && self.action_room(now) == 0 {
            return Err(Fail::new(Kind::Budget, format!("{method} {path} waits for the actions' half of the write budget")));
        }
        if !self.budget.take(now, self.per_min, self.per_hour) {
            return Err(Fail::new(Kind::Budget, format!("{method} {path} waits for the write budget of the minute or the hour")));
        }
        self.sent += 1;
        if self.ack {
            self.ack_budget.note(now);
        } else if self.ack_waiting {
            self.act_budget.note(now);
        }
        // The same transport and the same record of limits as every read: a request a wait holds is not sent.
        let (status, v, limited) = self.r.write(method, path, body.as_ref(), !self.stood_in).map_err(|e| Fail::new(if e.contains("not sent") { Kind::RateLimited(self.waits()) } else { Kind::Network }, e))?;
        if limited {
            self.paused_until = self.paused_until.max(self.now() + self.waits());
        }
        self.noted(status, &v);
        Ok((status, v))
    }

    /// Seconds the process's record of limits says the writes wait (a minute when it names none).
    fn waits(&self) -> u64 {
        let now = super::clock::Mono::now();
        self.r.shared().blocks("core", now).map(|w| w.secs_left(now)).unwrap_or(60).clamp(1, 3600)
    }

    /// Whether an answer says GitHub is being asked too often: a 429, or a 403 that says so
    /// (the secondary limit).
    pub fn limited(s: u16, v: &Value) -> bool {
        s == 429 || (s == 403 && v["message"].as_str().is_some_and(|m| m.to_lowercase().contains("rate limit")))
    }

    /// An answer that says "too often" stops every write until the time GitHub names (a minute
    /// when it names none, an hour at most). Nothing is lost: what was not written is owed.
    fn noted(&mut self, s: u16, v: &Value) {
        if Self::limited(s, v) {
            let wait = v["retry_after"].as_u64().unwrap_or_else(|| self.waits()).clamp(1, 3600);
            self.paused_until = self.now() + wait;
        }
    }

    /// Whether `n` more writes fit in the minute and the hour now, and writes are not paused. Asked
    /// before an action starts, so one that needs several does not stop half way for want of room.
    pub fn room(&mut self, n: usize) -> bool {
        let now = self.now();
        now >= self.paused_until && self.budget.room(now, self.per_min, self.per_hour) >= n && if self.ack { self.ack_budget.room(now, (self.per_min / 2).max(1), (self.per_hour / 2).max(1)) >= n } else { self.action_room(now) >= n }
    }

    /// The most writes one unit of work may ask room for at once: what a minute and an hour (or their
    /// halves, while acknowledgements wait) can hold, whichever is less. More than that could never be asked
    /// for in one go, so the work starts when that much fits and, stopped by the budget half way, resumes
    /// from what exists (the work that asks for room keeps what it made: `made`, the ref of a squash).
    fn capacity(&self) -> usize {
        let (m, h) = (self.per_min.max(1) as usize, self.per_hour.max(1) as usize);
        if self.ack_waiting { (m / 2).min(h / 2).max(1) } else { m.min(h) }
    }

    /// `room(n)` for work of `n` writes, with `n` cut to what could ever fit.
    pub fn room_for(&mut self, n: usize) -> bool {
        let cap = self.capacity();
        self.room(n.min(cap))
    }

    /// How many actions fit: all that is left, or half of the budget while acknowledgements wait.
    fn action_room(&mut self, now: u64) -> usize {
        if self.ack_waiting {
            self.act_budget.room(now, (self.per_min / 2).max(1), (self.per_hour / 2).max(1))
        } else {
            usize::MAX
        }
    }

    pub(super) fn ok(&mut self, method: &str, path: &Path, body: Option<Value>, also: &[u16]) -> Result<Value, Fail> {
        let (s, v) = self.send(method, path, body)?;
        if Self::limited(s, &v) {
            let left = self.paused_until.saturating_sub(self.now());
            return Err(Fail::new(Kind::RateLimited(left), format!("{method} {path}: rate limited, writes wait {left}s")));
        }
        // GraphQL answers 200 with its errors in the body.
        if path.as_str() == "/graphql" && v["errors"].as_array().is_some_and(|e| !e.is_empty()) {
            return Err(Fail::other(format!("{method} {path}: {}", v["errors"].to_string().chars().take(200).collect::<String>())));
        }
        if (200..300).contains(&s) || also.contains(&s) {
            Ok(v)
        } else {
            Err(Fail::of_status(s, format!("{method} {path}: {s} {}", v["message"].as_str().unwrap_or(""))))
        }
    }

    /// The typed path of what a planned call names.
    pub fn route(&self, r: &actions::Route) -> Result<Path, Fail> {
        use actions::Route as R;
        let repo = Path::repo(&self.ctx.repo);
        let issues = |n: u64| Path::repo(&self.ctx.repo).then("/issues").num(n);
        let pulls = |n: u64| Path::repo(&self.ctx.repo).then("/pulls").num(n);
        Ok(match r {
            R::Labels(n) => issues(*n).then("/labels"),
            R::Label(n, l) => issues(*n).then("/labels").seg(l),
            R::Assignees(n) => issues(*n).then("/assignees"),
            R::Requested(n) => pulls(*n).then("/requested_reviewers"),
            R::Comments(n) => issues(*n).then("/comments"),
            R::Graphql => Path::lit("/graphql"),
            R::HeadRef(b) => super::wire::ref_url(&self.ctx.repo, super::wire::Ref::Write, b).map_err(Fail::other)?,
            R::Dismissal(n, id) => pulls(*n).then("/reviews").num(*id).then("/dismissals"),
            R::Dispatch(w) => repo.then("/actions/workflows").seg(w).then("/dispatches"),
            R::UpdateBranch(n) => pulls(*n).then("/update-branch"),
        })
    }

    /// Send what an action planned. Only the statuses a call names are tolerated: a refusal is an error.
    pub fn run(&mut self, calls: &[Call]) -> Result<(), Fail> {
        for c in calls {
            let path = self.route(&c.route)?;
            self.ok(c.method, &path, c.body.clone(), c.tolerate)?;
        }
        Ok(())
    }

    /// A read of the pass's shared reader that failed, as a failure of its kind: when the process is being held back
    /// by a limit it is one (`Kind::RateLimited`: put off, no try counted), whatever words the reader gave.
    fn read_error(&self, msg: String) -> Fail {
        let (shared, now) = (self.r.shared(), super::clock::Mono::now());
        match ["core", "graphql"].into_iter().find_map(|r| shared.blocks(r, now)) {
            Some(w) => Fail::new(Kind::RateLimited(w.secs_left(now)), msg),
            None => Fail::other(msg),
        }
    }

    /// What GitHub says about pull request `n`, from the pass's one shared list when it carries the
    /// queue's label, and by number (`Shared::fresh`, which says the true state of any number) when it
    /// does not: author, fork, head, base, labels, draft, state. A number that does not exist is a 404.
    pub fn labelled_of(&mut self, n: u64) -> Result<Labelled, Fail> {
        let (shared, repo, label) = (self.r.shared().clone(), self.ctx.repo.clone(), self.ctx.queue_label.clone());
        let now = super::clock::Mono::now();
        let net: &mut dyn Net = &mut self.r;
        self.reads += 1;
        let all = shared.read(&repo, &label, net, now).map_err(|e| self.read_error(e))?;
        if let Some(p) = all.iter().find(|p| p.number == n) {
            return Ok(p.clone());
        }
        let net: &mut dyn Net = &mut self.r;
        self.reads += 1;
        shared.fresh(&repo, &label, &[n], net, now).map_err(|e| self.read_error(e))?.into_iter().next().ok_or_else(|| Fail::new(Kind::Refused(404), format!("pull request #{n}: 404 Not Found")))
    }

    /// The same, asked of GitHub right now whatever the listing says: for a write that must not act on
    /// what was true a pass ago.
    pub fn fresh_of(&mut self, n: u64) -> Result<Labelled, Fail> {
        let (shared, repo, label) = (self.r.shared().clone(), self.ctx.repo.clone(), self.ctx.queue_label.clone());
        let net: &mut dyn Net = &mut self.r;
        self.reads += 1;
        shared.fresh(&repo, &label, &[n], net, super::clock::Mono::now()).map_err(|e| self.read_error(e))?.into_iter().next().ok_or_else(|| Fail::new(Kind::Refused(404), format!("pull request #{n}: 404 Not Found")))
    }

    /// What most actions need to know about pull request `n`: what `labelled_of` says.
    pub fn facts(&mut self, n: u64) -> Result<PrFacts, Fail> {
        let p = self.labelled_of(n)?;
        let repo = self.ctx.repo.clone();
        Ok(PrFacts {
            number: n,
            title: p.title,
            body: p.body,
            author: p.author,
            open: p.state == PrState::Open,
            merged: p.state == PrState::Merged,
            draft: p.draft,
            fork: p.fork || (!p.head_repo.is_empty() && !p.head_repo.eq_ignore_ascii_case(&repo)),
            maintainer_can_modify: p.maintainer_can_modify,
            head_sha: p.head,
            head_ref: p.head_ref,
            base_ref: p.base,
            labels: p.labels,
            linear: true,
            ..Default::default()
        })
    }

    /// `facts`, and what the switches' actions need that the list does not carry: the node id,
    /// assignees, requested reviewers, reviews and whether it conflicts.
    pub fn facts_full(&mut self, n: u64) -> Result<PrFacts, Fail> {
        let mut f = self.facts(n)?;
        let repo = self.ctx.repo.clone();
        let p = self.get(&Path::repo(&repo).then("/pulls").num(n))?;
        let names = |v: &Value, key: &str| -> Vec<String> { v.as_array().map(|a| a.iter().filter_map(|x| x[key].as_str().map(str::to_string)).collect()).unwrap_or_default() };
        f.reviews = self
            .pages("reviews", &Path::repo(&repo).then("/pulls").num(n).then("/reviews"))?
            .iter()
            .map(|r| Review { id: r["id"].as_u64().unwrap_or(0), user: r["user"]["login"].as_str().unwrap_or("").into(), state: r["state"].as_str().unwrap_or("").into(), body: r["body"].as_str().unwrap_or("").into(), commit: r["commit_id"].as_str().unwrap_or("").into() })
            .collect();
        f.node_id = p["node_id"].as_str().unwrap_or("").into();
        f.assignees = names(&p["assignees"], "login");
        f.merged_by = p["merged_by"]["login"].as_str().unwrap_or_default().into();
        f.requested_users = names(&p["requested_reviewers"], "login");
        f.conflicting = p["mergeable"] == false || p["mergeable_state"] == "dirty";
        f.mergeable_unknown = p["mergeable"].is_null();
        Ok(f)
    }

    /// Behind and linear: read for `update`, `rebase` and `squash` only.
    pub(super) fn with_compare(&mut self, f: &mut PrFacts) -> Result<(), Fail> {
        let repo = self.ctx.repo.clone();
        let cmp = self.get(&Path::repo(&repo).then("/compare").seg(&format!("{}...{}", f.base_ref, f.head_sha)))?;
        f.behind = cmp["behind_by"].as_u64().unwrap_or(0) > 0;
        f.linear = cmp["commits"].as_array().map(|c| c.iter().all(|x| x["parents"].as_array().map(|p| p.len() == 1).unwrap_or(true))).unwrap_or(true);
        Ok(())
    }

    /// Read for `delete_head_branch` only. A read that fails is an error (the action is tried
    /// again), never a "nothing to do": the branch is left alone, and that is said as a failure.
    fn with_delete_state(&mut self, f: &mut PrFacts) -> Result<(), Fail> {
        let repo = self.ctx.repo.clone();
        let own = owner(&repo).to_string();
        let based = self.pages("pull requests based on the branch", &Path::repo(&repo).then("/pulls").query("state", "open").query("base", &f.head_ref))?;
        let same = self.pages("pull requests from the branch", &Path::repo(&repo).then("/pulls").query("state", "open").query("head", &format!("{own}:{}", f.head_ref)))?;
        f.dependents_known = true;
        let nums = |v: Vec<Value>| -> Vec<u64> { v.iter().filter_map(|x| x["number"].as_u64()).filter(|n| *n != f.number).collect() };
        f.dependents = nums(based);
        f.same_head = nums(same);
        f.branch_sha = match self.get(&super::wire::ref_url(&repo, super::wire::Ref::Read, &f.head_ref)?) {
            Ok(v) => v["object"]["sha"].as_str().unwrap_or("").to_string(),
            Err(e) if e.not_found() => String::new(),
            Err(e) => return Err(e),
        };
        let default = self.get(&Path::repo(&repo))?["default_branch"].as_str().map(str::to_string);
        let protected = match self.get(&Path::repo(&repo).then("/branches").branch(&f.head_ref)?) {
            Ok(v) => Some(v["protected"] == true),
            Err(e) if e.not_found() => None,
            Err(e) => return Err(e),
        };
        f.protected_head = default.as_deref().is_none_or(|d| d == f.head_ref) || protected != Some(false);
        Ok(())
    }

    /// Whether the pull request is from a fork and who wrote it, for deciding what a commenter
    /// without permission may still do.
    pub fn basics(&mut self, n: u64) -> Result<(bool, String, String), Fail> {
        // One look at a pull request a pass, however many comments ask about it.
        if let Some(v) = self.fork_memo.get(&n) {
            return Ok(v.clone());
        }
        let p = self.labelled_of(n)?;
        self.fork_memo.insert(n, (p.fork, p.author.clone(), p.head.clone()));
        Ok((p.fork, p.author, p.head))
    }

    /// The entries of a tree, recursive: path -> (mode, sha), every kind (files, links, submodules).
    /// `Err` when GitHub says the list is cut short.
    pub(super) fn entries(&mut self, tree: &str) -> Result<BTreeMap<String, String>, Fail> {
        let repo = self.ctx.repo.clone();
        let v = self.get(&Path::repo(&repo).then("/git/trees").seg(&tree).query("recursive", "1"))?;
        if v["truncated"] == true {
            return Err("the tree is too large to read in one request".into());
        }
        let list = v["tree"].as_array().ok_or("a tree without a list")?;
        list.iter().filter(|e| e["type"] != "tree").map(|e| Ok((e["path"].as_str().ok_or("an entry without a path")?.to_string(), format!("{} {}", e["mode"].as_str().ok_or("an entry without a mode")?, e["sha"].as_str().ok_or("an entry without a sha")?)))).collect()
    }

    /// What the pull request changes at commit `sha`: every (path, mode, blob) of the commit's tree
    /// that differs from the tree of its merge base with `base`, and every path the merge base has
    /// and the commit does not. Two commits make the same change only when these sets are equal.
    fn change_at(&mut self, base: &str, sha: &str) -> Result<std::collections::BTreeSet<String>, Fail> {
        let repo = self.ctx.repo.clone();
        let cmp = self.get(&Path::repo(&repo).then("/compare").seg(&format!("{base}...{sha}")))?;
        let mb = cmp["merge_base_commit"]["sha"].as_str().filter(|m| !m.is_empty()).ok_or("no merge base")?.to_string();
        let (t0, t1) = (self.tree_sha(&mb)?, self.tree_sha(sha)?);
        let (a, b) = (self.entries(&t0)?, self.entries(&t1)?);
        let mut out = std::collections::BTreeSet::new();
        for p in a.keys().chain(b.keys()) {
            if a.get(p) != b.get(p) {
                out.insert(format!("{p}\0{}", b.get(p).map(String::as_str).unwrap_or("deleted")));
            }
        }
        Ok(out)
    }

    /// Whether the pull request changes the same things at `new` as at `old`, whoever pushed it.
    /// The rule: the sets of (path, mode, blob) that differ from the merge base are equal. Equal
    /// sets mean that applied to the base, both commits leave the same bytes and the same modes
    /// at every path they touch, and every other path is the base's own; a mode changed, a line
    /// moved, a file added or dropped makes the sets differ. A base merged in or a rebase onto it
    /// leaves the sets equal as long as the pull request's own files were not touched by the base;
    /// when they were, the blob differs and the answer is "no" (the safe one). Anything that cannot
    /// be read, a cut tree included, is "no".
    pub fn same_change(&mut self, base: &str, old: &str, new: &str) -> bool {
        if old == new {
            return true;
        }
        match (self.change_at(base, old), self.change_at(base, new)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }

    /// Which stale reviews stay: those given on a commit at which the pull request changed the
    /// same things as it does now (decided by content, not by who pushed).
    fn with_kept(&mut self, a: &ActionSpec, f: &mut PrFacts) {
        let mut by_commit: BTreeMap<String, bool> = BTreeMap::new();
        for r in f.reviews.iter().filter(|r| actions::selected_review(a, r) && r.commit != f.head_sha && !r.commit.is_empty()) {
            let kept = match by_commit.get(&r.commit) {
                Some(k) => *k,
                None => {
                    let k = self.same_change(&f.base_ref, &r.commit, &f.head_sha);
                    by_commit.insert(r.commit.clone(), k);
                    k
                }
            };
            if kept {
                f.kept.push(r.id);
            }
        }
    }

    /// Run one action and say, in a sentence, what came of it.
    pub fn act(&mut self, a: &ActionSpec, pr: &PrFacts) -> String {
        self.act_result(a, pr).text()
    }

    /// Labels the actions are about to add are made first when the repository has none of that name.
    fn ensure_labels(&mut self, calls: &[Call]) -> Result<(), Fail> {
        let path = Path::repo(&self.ctx.repo).then("/labels");
        for name in calls.iter().filter_map(|c| c.body.as_ref()?.get("labels")?.as_array()).flatten().filter_map(Value::as_str) {
            let item = path.clone().seg(name);
            if let Err(e) = self.get(&item) {
                if !e.not_found() { return Err(e); }
                let body = json!({"name": name, "color": actions::label_color(name)});
                if let Err(e) = self.ok("POST", &path, Some(body), &[]) {
                    if e.kind != Kind::Refused(422) { return Err(e); }
                    self.get(&item)?; // A concurrent creator may have won.
                }
            }
        }
        Ok(())
    }

    fn team_members(&mut self, teams: &[String], pr: &mut PrFacts) -> Result<(), Fail> {
        for team in teams {
            let (org, slug) = match team.split_once('/') {
                Some(pair) => pair,
                None => (owner(&self.ctx.repo), team.as_str()),
            };
            let path = Path::org(org).then("/teams").seg(slug).then("/members");
            for member in self.pages("team members", &path)? {
                let login = member["login"].as_str().filter(|s| !s.is_empty())
                    .ok_or_else(|| Fail::other(format!("{path}: team member without a login")))?;
                pr.team_members.push(login.to_string());
            }
        }
        Ok(())
    }

    /// Like `act`, and what came of it as a value: done, put off by a limit (nothing consumed), or failed.
    pub fn act_result(&mut self, a: &ActionSpec, pr: &PrFacts) -> Act {
        Act::of(self.act_inner(a, pr))
    }

    fn act_inner(&mut self, a: &ActionSpec, pr: &PrFacts) -> Result<String, Fail> {
        let mut ctx = self.ctx.clone();
        let mut pr = pr.clone();
        let name = a.action.as_str();
        // What writes into a pull request's branch waits as the queue's own pushes do.
        if self.write && matches!(name, "update" | "rebase" | "squash") {
            self.before_branch_write(&pr)?;
        }
        if name == "delete_head_branch" {
            ctx.head_ref = super::wire::ref_url(&ctx.repo, super::wire::Ref::Write, &pr.head_ref).map(|_| pr.head_ref.clone()).unwrap_or_default();
        }
        if name == "squash" {
            return self.squash(a, &pr);
        }
        if name == "backport" || name == "copy" {
            return self.pick(a, &pr);
        }
        match name {
            "request_reviews" => self.team_members(&a.member_teams, &mut pr)?,
            "update" | "rebase" => self.with_compare(&mut pr)?,
            "delete_head_branch" => self.with_delete_state(&mut pr)?,
            "dismiss_reviews" if a.dismiss_when == queue_settings::DismissWhen::ContentChanged => self.with_kept(a, &mut pr),
            _ => {}
        }
        match actions::plan(a, &ctx, &pr) {
            Plan::Skip(why) => Err(Fail::declined(format!("nothing to do: {why}"))),
            Plan::Do(calls) if !self.write => Ok(format!("would send {} call(s): {}", calls.len(), calls.iter().map(|c| format!("{} {}", c.method, self.route(&c.route).map(|p| p.to_string()).unwrap_or_else(|e| e.msg))).collect::<Vec<_>>().join(", "))),
            Plan::Do(mut calls) => {
                if name == "comment" && !self.key.is_empty() {
                    // A comment that is there already (the answer to the first try was lost) is not posted twice.
                    let mark = crate::owed::mark("action", &self.key);
                    if self.marked_comment(pr.number, &mark, self.sending_since)?.is_some() {
                        return Ok("already posted".into());
                    }
                    for b in calls.iter_mut().filter_map(|c| c.body.as_mut()) {
                        if let Some(t) = b["body"].as_str().map(str::to_string) {
                            b["body"] = json!(format!("{t}\n\n{mark}"));
                        }
                    }
                }
                if !self.room_for(calls.len()) {
                    return Err(Fail::new(Kind::Budget, "the write budget of the minute or the hour is used up, or GitHub asked for a pause"));
                }
                if name == "label" { self.ensure_labels(&calls)?; }
                // The branch is read again right before it is deleted: a push in between is not thrown away.
                if name == "delete_head_branch" {
                    let tip = self.get(&super::wire::ref_url(&ctx.repo, super::wire::Ref::Read, &pr.head_ref)?)?;
                    if tip["object"]["sha"].as_str().unwrap_or("") != pr.head_sha {
                        return Err(Fail::declined("not done: the branch moved just before it was deleted; it is left alone"));
                    }
                }
                if matches!(name, "update" | "rebase") {
                    self.before_branch_write(&pr)?;
                }
                self.run(&calls).map(|()| "done".to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_sampling_reads_whole_teams_and_never_sends_a_partial_pool() {
        use crate::switches::{active, actions_for, Event};
        let s: queue_settings::Settings = toml::from_str("review_member_teams=['core','org/docs']\nreview_random_count=2").unwrap();
        s.check_actions().unwrap();
        assert!(active(&s));
        let p = PrFacts { number: 9, author: "author".into(), requested_users: vec!["prior".into()], ..Default::default() };
        let a = actions_for(&s, &[Event::Opened], &p).remove(0);
        for status in [200, 503] {
            let mut io = Io::new("o/r", "t", true, "bot", "ready");
            io.stand_in(Box::new(move |method, path, body| match (method, path) {
                ("GET", "/orgs/o/teams/core/members?per_page=100&page=1") => (200, Value::Array(vec![json!({"login":"author"}); 100])),
                ("GET", "/orgs/o/teams/core/members?per_page=100&page=2") => (200, json!([{"login":"prior"},{"login":"new"}])),
                ("GET", "/orgs/org/teams/docs/members?per_page=100&page=1") => (status, json!([{"login":"PRIOR"},{"login":"second"}])),
                ("POST", "/repos/o/r/pulls/9/requested_reviewers") => {
                    let users = body.unwrap()["reviewers"].as_array().unwrap();
                    assert_eq!(users.len(), 1);
                    assert!(users[0] == "new" || users[0] == "second");
                    (201, Value::Null)
                }
                _ => panic!("{method} {path}"),
            }));
            let result = io.act_result(&a, &p);
            if status == 200 {
                assert!(matches!(result, Act::Done(_)));
                assert_eq!(io.sent, 1);
            } else {
                assert!(matches!(result, Act::Failed(Fail { kind: Kind::Server(503), .. })));
                assert_eq!(io.sent, 0);
            }
        }
    }

    #[test]
    fn a_list_is_read_to_its_page_limit_and_one_page_past_it_is_said_not_cut_short() {
        let full = |page: u64| Value::Array((0..100).map(|i| json!({"id": page * 1000 + i})).collect());
        for (third, cut, entries) in [(Value::Array(vec![]), false, 200), (Value::Array(vec![json!({"id": 9001})]), true, 200)] {
            let mut io = Io::new("o/r", "t", true, "bot", "ready");
            io.stand_in(Box::new(move |_, path, _| match path {
                p if p.ends_with("page=1") => (200, full(1)),
                p if p.ends_with("page=2") => (200, full(2)),
                p if p.ends_with("page=3") => (200, third.clone()),
                p => panic!("{p}"),
            }));
            let (list, was_cut) = io.pages_upto("things", &Path::lit("/repos/o/r/things"), 2, |p| (p, false)).unwrap();
            assert_eq!((was_cut, list.len()), (cut, entries), "two full pages and a third of {entries}");
        }
        assert_eq!(LIST_PAGES_MAX, 10_000, "the ceiling `pages` reads to is the named one");
    }

    #[test]
    fn missing_label_is_created_before_assignment_with_a_stable_color() {
        let mut io = Io::new("o/r", "t", true, "bot", "ready");
        let mut step = 0;
        io.stand_in(Box::new(move |method, path, body| {
            step += 1;
            match (step, method, path) {
                (1, "GET", "/repos/o/r/labels/new") => (404, Value::Null),
                (2, "POST", "/repos/o/r/labels") => {
                    assert_eq!(body.unwrap()["name"], "new");
                    assert_eq!(body.unwrap()["color"], actions::label_color("NEW"));
                    (201, Value::Null)
                }
                (3, "POST", "/repos/o/r/issues/1/labels") => (200, Value::Null),
                _ => panic!("{method} {path}"),
            }
        }));
        let a = ActionSpec { action: "label".into(), add: vec!["new".into()], ..Default::default() };
        assert!(io.act_result(&a, &PrFacts { number: 1, ..Default::default() }).went());
        assert_eq!(io.sent, 2);
        assert_ne!(actions::label_color("new"), actions::label_color("old"));
    }

    #[test]
    fn a_dry_run_sends_nothing_and_text_from_outside_is_made_plain() {
        let mut io = Io::new("o/r", "t", false, "bot", "ready-to-merge");
        assert!(io.send("POST", &Path::lit("/repos/o/r/issues/1/comments"), Some(json!({"body": "x"}))).unwrap_err().kind == Kind::Dry);
        assert!(io.run(&[Call { method: "POST", route: actions::Route::Graphql, body: None, tolerate: &[] }]).is_err());
        assert_eq!(plain("a`b<c>[d](e)|@x\nz"), "abcd(e)xz");
        assert_eq!(plain(&"a".repeat(500)).len(), 120);
        assert!(Fail::of_status(404, "x").not_found() && !Fail::of_status(500, "x").not_found());
        assert!(Fail::of_status(404, "x").nothing_sent() && Fail::of_status(422, "x").nothing_sent() && !Fail::of_status(500, "x").nothing_sent() && !Fail::new(Kind::Network, "x").nothing_sent());
        assert!(Io::limited(429, &json!({})) && Io::limited(403, &json!({"message": "You have exceeded a secondary rate limit"})) && !Io::limited(403, &json!({"message": "Resource not accessible"})));
        let mut m: std::collections::HashMap<u32, u64> = (0..600u32).map(|i| (i, i as u64)).collect();
        trim(&mut m, |t| *t);
        assert_eq!((m.len(), m.contains_key(&0), m.contains_key(&599)), (500, false, true), "the oldest go first");
    }
}

