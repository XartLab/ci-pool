//! GitHub over REST. Merges are made on the server, so the bot keeps no clone and no worktree.
use crate::core::{Hold, Hub, Labelled, Layout, Move, Pr, Retarget, State, Verdict};
use crate::depends::{self, Dep, Found};
use crate::protect::{self, Answer};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use clock::Mono;
use labelled::Reply;
use wire::Path;
pub use queue_http::{budget, clock, epoch, limit};
pub use http::token;

pub mod schedule;
mod answers;
mod branches_io;
mod readonly;
pub use answers::{decisions_from, failure_of, found_from, review_query};

const API: &str = "https://api.github.com";
const STATUS_CONTEXT: &str = "merge-queue";

pub struct Names {
    pub repo: String,
    pub base: String,
    pub label: String,
    pub build_branch: String,
    pub test_branch: String,
    /// The private ref a merge commit is made on and kept on until the base holds it (`merge-queue/land/<base>`):
    /// under a prefix of its own, so no other base's build or test branch can be that name.
    pub land_branch: String,
}

/// Read access to one repository. It has no method that changes anything.
pub struct Reader {
    pub names: Names,
    /// What carries every request (`transport`): the network, or a scripted GitHub in tests.
    wire: Box<dyn transport::Wire>,
    /// The API root: GitHub's, except in the tests that run it against a local server.
    api: String,
    /// Whose answers these are in the process's one cache of conditional answers (a hash of the token:
    /// what one token may read another may not).
    id: u64,
    pub calls: u64,
    pub not_modified: u64,
    /// What a best-effort write could not do; handed over once.
    pub note: Option<String>,
    /// Runs whose bad ending someone else is about to run again (see `crate::Held`).
    pub held: Option<crate::Held>,
    /// What every reader of the process shares: the repository's labelled pull requests of this
    /// pass, and the rate-limit waits. A reader made alone has its own.
    shared: labelled::Shared,
    /// The labelled pull requests `ready` used last, by number: `Depends-On` is read from their
    /// descriptions, so it costs no call of its own.
    seen: Arc<Vec<Labelled>>,
    /// Descriptions of pull requests that are not in the labelled listing (read one by one for the
    /// merge protections' auto-queue), each with the `updated_at` it was read at: an edited one is read
    /// again. At most `BODIES_MAX`; only those of pull requests `opens` still knows are kept.
    pub(super) bodies: HashMap<u64, (String, String, u64)>,
    /// The number of the pass the reader is in (counted by `prune_bodies`): what a description was
    /// kept in, so the oldest are the ones that go.
    pub(super) body_pass: u64,
    /// The last `fresh` answer of this pass: what GitHub said a moment ago about the pull requests
    /// being built or landed.
    asked: Vec<Labelled>,
    /// Where the queue's state is kept, when it keeps one: `checkpoint` writes it there.
    pub state_path: Option<String>,
    /// What the stacks and the order keep between two reads: the chains, the pull requests that were
    /// looked at again, the files a rule reads.
    pub stack: stack_io::StackIo,
    /// Post the one-sentence comment when a pull request is taken out. Off when `surface` writes
    /// the comment (one per pull request, edited in place).
    pub legacy_comment: bool,
    /// Every pull request `eject` took out, with the reason, until `surface` has shown it.
    pub ejections: std::sync::Arc<std::sync::Mutex<Vec<(u64, String)>>>,
    /// What the base branch demands, read at this time: the answers themselves are asked with ETags.
    demands_memo: Option<(Instant, protect::Protection, Vec<String>)>,
    /// The unreadable parts of the base branch's rules and what stops the queue, last said, so each is said once.
    unread_said: Vec<String>,
    blocked_said: Vec<String>,
    actor_memo: Option<protect::Actor>,
    /// Pull requests that left a batch for something that could not be read, with the tested commit
    /// when it was its checks: they do not enter another batch before it has been read once.
    pub(super) unread_pending: BTreeMap<u64, crate::core::UnreadPending>,
    /// `unread_pending` was loaded from the state once.
    pub(super) unread_loaded: bool,
    /// The time of the step in progress (what its clocks are read from).
    pub(super) step_now: Option<u64>,
    /// The conditions and protections in use (`rules.rs`); None: today's behaviour, the label alone.
    pub rules: Option<std::sync::Arc<crate::rules::Rules>>,
    /// Whether the queue lands pull requests itself (`[queue] enabled`): an open `Depends-On` waits then and fails otherwise.
    pub queue_on: bool,
    /// What the protections last learned of each open pull request they judge that carries no label
    /// (labelled ones come from the shared listing): head, labels, `updated_at`.
    pub opens: opens::Opens,
    /// What facts are remembered (the pull request's part, the checks, who people are) and where the
    /// pull requests' part is kept on disk.
    pub memos: facts::Memos,
    pub memo_path: Option<String>,
    memo_saved: Option<Instant>,
    /// How many pull requests at the front of a list the next batches can take: their checks are read
    /// on a timer, those further back when they come near.
    pub window: usize,
    /// Pull requests `eject` took the label from since the protections last looked.
    pub ejected: Vec<u64>,
    /// What protections could not do, last said.
    pub prot_said: String,
    /// The merge method and templates, and what the last build left (`land_io`).
    pub way: land_io::Way,
    /// What the last build's rebases did to each pull request (`rebase_io`), for `Hub::rebased`.
    rebase_told: Vec<(u64, crate::core::Rebase)>,
    /// The account the queue writes its comments as, once known (see `author`): from `GET /user`, from what was
    /// kept of the first comment it wrote, or from the answer to a comment it writes.
    pub me: Option<crate::who::Author>,
    /// `GET /user` was answered, or refused for good (an App installation has no such account): not asked again.
    pub(super) user_asked: bool,
    /// What the writer that builds batches needs to settle a conflict by rule (empty rules: none).
    pub conflicts: conflict_io::Shared,
    /// What stops the queue besides GitHub: where the pause, the freezes and the schedules are read from.
    pub rulebook: freeze::Rulebook,
}

/// A hash of the token, to tell whose answers are whose in the cache: what one token may read
/// another may not.
fn token_id(token: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    token.hash(&mut h);
    h.finish()
}

impl Reader {
    pub fn new(names: Names, token: &str) -> Reader {
        Reader::over(names, Box::new(transport::Net::new(token)), token_id(token))
    }

    /// A reader whose requests go through `wire`; `id` says whose answers they are in the cache of
    /// conditional answers (`token_id` of the token).
    pub fn over(names: Names, wire: Box<dyn transport::Wire>, id: u64) -> Reader {
        Reader { names, wire, api: API.to_string(), id, calls: 0, not_modified: 0, note: None, held: None, shared: Default::default(), seen: Default::default(), asked: Vec::new(), state_path: None, stack: Default::default(), legacy_comment: true, ejections: Default::default(), demands_memo: None, unread_said: Vec::new(), blocked_said: Vec::new(), actor_memo: None, way: Default::default(), rebase_told: Vec::new(), me: None, user_asked: false, rulebook: Default::default(), conflicts: Default::default(), bodies: HashMap::new(), body_pass: 0, unread_pending: BTreeMap::new(), unread_loaded: false, step_now: None, rules: None, queue_on: false, opens: Default::default(), memos: Default::default(), memo_path: None, memo_saved: None, window: 20, ejected: Vec::new(), prot_said: String::new() }
    }

    /// Share what the readers of one process share (see `labelled::Shared`).
    pub fn sharing(mut self, shared: &labelled::Shared) -> Reader {
        self.shared = shared.clone();
        self
    }

    pub fn shared(&self) -> &labelled::Shared {
        &self.shared
    }

    /// The same reader against another API root (a local server in the tests).
    #[cfg(test)]
    fn at(mut self, api: &str) -> Reader {
        self.api = api.to_string();
        self.wire.at(api);
        self
    }

    /// What the queue says while GitHub's rate limit holds it (the one hold: `limit.rs` decides it,
    /// `shared` keeps it): none when requests may go.
    pub(super) fn waiting_words(&self) -> Option<String> {
        self.shared.waiting(Mono::now()).map(|w| w.why)
    }

    /// Hand what an answer said about the rate limits to whoever waits for them (see `limit`).
    fn watch(&self, signals: limit::Signals) {
        if let Some(d) = limit::decide(&signals, epoch()) {
            self.shared.observe(&signals.resource, d, Mono::now());
        }
    }

    /// Why a request is not sent: the queue is waiting for GitHub's rate limit to end.
    fn held_back(&self, resource: &str) -> Option<Reply> {
        self.shared.blocks(resource, Mono::now()).map(|w| Reply::none(format!("not sent, {}", w.why)))
    }

    /// One GET, with `etag` as `If-None-Match` when there is one, whatever it answers. A redirect is
    /// not followed (the agents have `max_redirects(0)`): GitHub answers 301 for a repository that was
    /// renamed, and following it would send the request on without the token (a redirected request
    /// never carries it); the 301 is the answer, and the reader says where the repository went.
    fn fetch(&mut self, path: &Path, etag: Option<&str>) -> Reply {
        self.fetch_as(path, etag, None)
    }

    /// `fetch`, for an endpoint that is asked for in a version of GitHub's API.
    fn fetch_as(&mut self, path: &Path, etag: Option<&str>, version: Option<&str>) -> Reply {
        if let Some(r) = self.held_back(limit::resource_of(path.as_str())) {
            return r;
        }
        self.calls += 1;
        let r = match self.wire.call("GET", path, None, etag, version) {
            transport::Outcome::Sent(r) => r,
            transport::Outcome::NotSent(e) | transport::Outcome::MaybeSent(e) => return Reply::none(e),
        };
        let (status, t) = (r.status, &r.text);
        let (body, bytes) = match status {
            304 => (Value::Null, 0),
            200 => match serde_json::from_str::<Value>(t) {
                Ok(v) => (v, t.len()),
                Err(e) => return Reply::none(e.to_string()),
            },
            _ => (serde_json::from_str(t).unwrap_or_else(|_| json!({"message": t})), t.len()),
        };
        if !r.heads.heard {
            self.watch(r.heads.signals(status, limit::resource_of(path.as_str()), t));
        }
        Reply { status, etag: r.heads.etag, body, bytes }
    }

    /// GET with a conditional request: an unchanged answer costs no rate limit. Any status is an
    /// answer (status 0: none came); `get` is the one that turns a refusal into an error.
    fn answer(&mut self, path: &Path) -> Answer {
        self.answer_as(path, None)
    }

    /// `answer`, for an endpoint that is asked for in a version of GitHub's API.
    fn answer_as(&mut self, path: &Path, version: Option<&str>) -> Answer {
        // What is kept is the answer's text, parsed again on use: a parsed value is several times
        // the size of its text, and the cache is bounded by what it holds.
        let key = format!("{:x} {} {version:?} {path}", self.id, self.api);
        let tag = self.shared.cached_tag(&key);
        let r = self.fetch_as(path, tag.as_deref(), version);
        match r.status {
            304 => match self.shared.cached_text(&key).and_then(|t| serde_json::from_str(&t).ok()) {
                Some(body) => {
                    self.not_modified += 1;
                    Answer::new(200, body)
                }
                None => Answer::new(0, json!({"message": "304 without cache"})),
            },
            200 => {
                if let Some(e) = r.etag {
                    self.shared.keep(key, e, r.body.to_string());
                }
                Answer::new(200, r.body)
            }
            s => Answer::new(s, r.body),
        }
    }

    fn get(&mut self, path: &Path) -> Result<Value, String> {
        let a = self.answer(path);
        match a.status {
            200 => Ok(a.body),
            0 => Err(format!("GET {path}: {}", a.body["message"].as_str().unwrap_or(""))),
            s => Err(format!("GET {path}: {s} {}", a.body.to_string().chars().take(200).collect::<String>())),
        }
    }

    /// One GraphQL POST, whatever it answers (status 0: none came or it was not sent).
    fn post_graphql(&mut self, query: &str, vars: &Value) -> Reply {
        if let Some(r) = self.held_back("graphql") {
            return r;
        }
        let body = json!({"query": query, "variables": vars});
        self.calls += 1;
        let r = match self.wire.call("POST", &Path::lit("/graphql"), Some(&body), None, None) {
            transport::Outcome::Sent(r) => r,
            transport::Outcome::NotSent(e) | transport::Outcome::MaybeSent(e) => return Reply::none(format!("graphql: {e}")),
        };
        let (status, heads, text) = (r.status, r.heads, r.text);
        let parsed: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"message": text.chars().take(200).collect::<String>()}));
        if !heads.heard {
            self.watch(heads.signals(status, "graphql", &text));
        }
        Reply { status, etag: None, body: parsed, bytes: text.len() }
    }

    fn graphql(&mut self, query: &str, vars: Value) -> Result<Value, String> {
        let r = self.post_graphql(query, &vars);
        if r.status != 200 {
            return Err(r.failure("graphql"));
        }
        if !r.body["errors"].is_null() {
            return Err(format!("graphql: {}", r.body["errors"].to_string().chars().take(200).collect::<String>()));
        }
        Ok(r.body)
    }

    /// One request that changes something, through the same transport and the same record of limits
    /// as every read (a request held by a limit is not sent). The answer, and whether it was GitHub
    /// asking to wait (a rate limit: a 403 does not say it by its status).
    pub(super) fn write(&mut self, method: &str, path: &Path, body: Option<&Value>, record: bool) -> Result<(u16, Value, bool), String> {
        let resource = limit::resource_of(path.as_str());
        if let Some(w) = self.shared.blocks(resource, Mono::now()) {
            return Err(format!("{method} {path}: not sent, {}", w.why));
        }
        self.calls += 1;
        let r = self.wire.call(method, path, body, None, None).write_result().map_err(|e| format!("{method} {path}: {e}"))?;
        let parsed = serde_json::from_str(&r.text).unwrap_or(Value::Null);
        let signals = r.heads.signals(r.status, resource, &r.text);
        let limited = limit::decide(&signals, epoch()).is_some();
        // `record` is false only behind a stand-in for GitHub (tests), whose answers carry no clock of GitHub's.
        if record && !r.heads.heard {
            self.watch(signals);
        }
        Ok((r.status, parsed, limited))
    }

    /// Who this repository is, beyond its name (a name can be taken by another repository after it was
    /// deleted or renamed): GitHub's node id and the time it was created.
    pub fn identity(&mut self) -> Result<String, String> {
        let v = self.get(&Path::repo(&self.names.repo))?;
        match (v["node_id"].as_str(), v["created_at"].as_str()) {
            (Some(n), Some(c)) => Ok(format!("{n} {c}")),
            _ => Err("GitHub's answer for the repository has no node id".into()),
        }
    }

    pub fn default_branch(&mut self) -> Result<String, String> {
        self.get(&Path::repo(&self.names.repo))?["default_branch"].as_str().map(str::to_string).ok_or_else(|| "repository has no default branch".into())
    }

    /// Every open pull request of the repository that carries the label, whatever its base: the
    /// repository's one read of this pass, shared with every other reader of the process (see
    /// `labelled`). A read that failed is an error here, never an empty list.
    pub fn labelled_all(&mut self) -> Result<Arc<Vec<Labelled>>, String> {
        let (shared, repo, label) = (self.shared.clone(), self.names.repo.clone(), self.names.label.clone());
        let all = shared.read(&repo, &label, self, Mono::now())?;
        self.seen = all.clone();
        self.asked.clear();
        Ok(all)
    }

    /// The same, those on this queue's base branch (drafts included).
    pub fn labelled_base(&mut self) -> Result<Vec<Labelled>, String> {
        let base = self.names.base.clone();
        Ok(self.labelled_all()?.iter().filter(|p| p.base == base).cloned().collect())
    }

    /// What the last read (the pass's listing, or a `fresh` ask since) says about a pull request:
    /// commit messages and the queue's views take its title, description, author and labels from
    /// here, never from a read of their own.
    pub fn listed(&self, number: u64) -> Option<&Labelled> {
        self.asked.iter().find(|p| p.number == number).or_else(|| self.seen.binary_search_by_key(&number, |p| p.number).ok().map(|i| &self.seen[i]))
    }

    /// The queue merged pull requests (it does not know which here; `landed` says): the next pass
    /// asks GitHub without the ETags it kept.
    fn changed_labelled(&self) {
        self.shared.forget(&self.names.repo, &self.names.label);
    }

    /// These pull requests are not queued any more, by the queue's own doing: they are left out of
    /// what the pass is told until GitHub's listing agrees.
    fn took_out(&self, numbers: &[u64]) {
        self.shared.took_out(&self.names.repo, &self.names.label, numbers, Mono::now());
    }

    /// What GitHub says about these pull requests now, asked for by number in one request and never
    /// from memory: the facts of every one that exists, whatever its label, base or state. The
    /// pass's listing takes the answer in.
    pub fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<Labelled>, String> {
        let (shared, repo, label) = (self.shared.clone(), self.names.repo.clone(), self.names.label.clone());
        let found = shared.fresh(&repo, &label, numbers, self, Mono::now())?;
        // A chain that remembers one of them as something else is found out again before anything else.
        self.stack.saw(&found, numbers);
        self.asked = found.clone();
        Ok(found)
    }

    pub fn checks(&mut self, sha: &str) -> Result<Verdict, String> {
        let path = Path::repo(&self.names.repo).then("/commits").seg(sha).then("/check-runs");
        Ok(verdict_of(&facts::list_all(self, &path, "check_runs", PAGE_LIMIT)?))
    }

    /// The workflow runs of a commit, as GitHub lists them.
    pub fn run_list(&mut self, sha: &str) -> Result<Vec<Value>, String> {
        let path = Path::repo(&self.names.repo).then("/actions/runs").query("head_sha", sha);
        facts::list_all(self, &path, "workflow_runs", PAGE_LIMIT)
    }

    /// The runs of a commit that are the queue's test of it: pushes to one of its test branches. Other workflows
    /// ran on the same commit when it was pushed elsewhere (a deploy on the base's own tip): they are not its test.
    pub fn test_runs(&mut self, sha: &str) -> Result<Vec<Value>, String> {
        let branch = self.names.test_branch.clone();
        Ok(self.run_list(sha)?.into_iter().filter(|r| runs::is_test_run(r, &branch)).collect())
    }

    pub fn going(&mut self, sha: &str) -> Result<bool, String> {
        let list = self.test_runs(sha)?;
        let (repo, held) = (self.names.repo.clone(), self.held.clone());
        Ok(going_with(&list, &|id| held.as_ref().map(|h| h(&repo, id)).unwrap_or(false)))
    }

    /// What the queue's test of a commit says: its own runs only, so that a workflow that ran on the same commit for
    /// another reason (a deploy of the base's own tip, a feature workflow of a pull request) neither passes nor fails it.
    pub fn runs(&mut self, sha: &str) -> Result<Verdict, String> {
        let list = self.test_runs(sha)?;
        let (repo, held) = (self.names.repo.clone(), self.held.clone());
        Ok(verdict_with(&list, &|id| held.as_ref().map(|h| h(&repo, id)).unwrap_or(false)))
    }

    pub fn tree(&mut self, sha: &str) -> Result<String, String> {
        let path = Path::repo(&self.names.repo).then("/git/commits").seg(sha);
        self.get(&path)?["tree"]["sha"].as_str().map(str::to_string).ok_or_else(|| format!("commit {sha} has no tree"))
    }

    pub fn branch_sha(&mut self, branch: &str) -> Result<String, String> {
        let path = wire::ref_url(&self.names.repo, wire::Ref::Read, branch)?;
        self.get(&path)?["object"]["sha"].as_str().map(str::to_string).ok_or_else(|| format!("branch {branch} has no sha"))
    }
}

impl labelled::Net for Reader {
    fn get(&mut self, path: &Path, etag: Option<&str>) -> Reply {
        self.fetch(path, etag)
    }
    fn graphql(&mut self, query: &str, vars: &Value) -> Reply {
        self.post_graphql(query, vars)
    }
}

/// Dry run: the queue can look but every change is refused, so nothing is half done.
pub struct ReadOnly(pub Reader);

/// The only type that can change a repository. It is built in one place, behind `--write`.
pub struct Writer(pub Reader);

impl Writer {
    fn send(&mut self, method: &str, path: &Path, body: Option<Value>) -> Result<(u16, Value), String> {
        self.send_heard(method, path, body).map(|(s, v, _)| (s, v))
    }

    /// `send`, and whether the answer was GitHub asking to wait (a rate limit: the third value), which a
    /// 403 does not say by its status.
    fn send_heard(&mut self, method: &str, path: &Path, body: Option<Value>) -> Result<(u16, Value, bool), String> {
        self.0.write(method, path, body.as_ref(), true)
    }

    /// Write a status on a pull request's head; whether it was written (a pull request that has no
    /// head any more has nothing to tell).
    fn say_on(&mut self, pr: u64, state: &str, text: &str) -> crate::core::Wrote {
        use crate::core::Wrote;
        let repo = self.0.names.repo.clone();
        // Not sent (held by a limit) is not a refusal; a 401 or 403 on the read is the token's, and is said
        // as such (it holds every telling on the repository); anything else on the read is status 0.
        let a = self.0.answer(&Path::repo(&repo).then("/pulls").num(pr));
        let sha = match a.status {
            200 => a.body["head"]["sha"].as_str().map(str::to_string),
            0 if a.body["message"].as_str().is_some_and(|m| m.starts_with(queue_http::NOT_SENT)) => return Wrote::Held,
            s => {
                let why = format!("GET pull request #{pr}: {} (the token needs read access to pull requests)", if s == 0 { a.body["message"].as_str().unwrap_or("no answer").to_string() } else { s.to_string() });
                self.0.note = Some(why.clone());
                // A 403 that comes with a limit is the limit's (429); a 404 or a 403 without one is doubtful.
                let status = match s {
                    403 if self.0.waiting_words().is_some() => 429,
                    401 | 403 | 404 => s,
                    _ => 0,
                };
                return Wrote::Refused { status, why };
            }
        };
        let Some(sha) = sha else { return Wrote::Done };
        let body = json!({"state": state, "context": STATUS_CONTEXT, "description": text.chars().take(140).collect::<String>()});
        match self.send("POST", &Path::repo(&repo).then("/statuses").seg(&sha), Some(body)) {
            Ok((201, _)) => Wrote::Done,
            Ok((s, v)) => {
                // A 403 that comes with a limit says the limit, and holds the repository at once.
                let s = if s == 403 && self.0.waiting_words().is_some() { 429 } else { s };
                let why = format!("status on #{pr}: {s} {} (the token needs commit statuses: write)", v["message"]);
                self.0.note = Some(why.clone());
                Wrote::Refused { status: s, why }
            }
            Err(e) if e.contains(queue_http::NOT_SENT) => Wrote::Held,
            Err(e) => {
                self.0.note = Some(e.clone());
                Wrote::Refused { status: 0, why: e }
            }
        }
    }
}

impl Hub for Writer {
    fn stopped(&self) -> Option<String> {
        self.0.waiting_words()
    }
    fn sync_unread(&mut self, state: &mut crate::core::State, ready: Option<&[Pr]>, now: u64) {
        self.0.sync_unread(state, ready, now)
    }
    fn stepping(&mut self, now: u64) {
        self.0.step_now = Some(now);
    }
    fn clocks_forward(&mut self, by: u64) {
        for u in self.0.unread_pending.values_mut() {
            u.since = u.since.saturating_add(by);
        }
    }
    fn protections_on(&self) -> bool {
        self.0.rules.as_ref().is_some_and(|r| r.reports())
    }
    fn merge_holds(&mut self, prs: &[Pr], tested: Option<&str>) -> Result<Vec<Hold>, String> {
        self.0.merge_holds(prs, tested)
    }
    fn skip_test_hold(&mut self, p: &Pr) -> Result<Option<String>, String> {
        self.0.skip_test_hold_of(p)
    }
    fn protections(&mut self, state: &mut State, ready: &[Pr]) -> Vec<String> {
        self.protections_pass(state, ready)
    }
    fn tidy(&mut self) -> Result<(), String> {
        let repo = self.0.names.repo.clone();
        // The land ref kept the name `<build branch>-land` before it had its own prefix: a queue that was running then
        // may have left one.
        let old_land = format!("{}-land", self.0.names.build_branch);
        for b in [self.0.names.build_branch.clone(), self.0.names.test_branch.clone(), self.land_branch(), old_land] {
            let (s, v) = self.send("DELETE", &wire::ref_url(&repo, wire::Ref::Write, &b)?, None)?;
            if !matches!(s, 204 | 404 | 422) {
                return Err(format!("delete {b}: {s} {}", v["message"]));
            }
        }
        self.tidy_slots()
    }
    fn ready(&mut self) -> Result<Vec<Pr>, String> {
        self.0.ready()
    }
    fn checkpoint(&mut self, state: &State) -> Result<(), String> {
        self.0.checkpoint(state)
    }
    fn labelled_all(&mut self) -> Result<Arc<Vec<Labelled>>, String> {
        self.0.labelled_all()
    }
    fn labelled_base(&mut self) -> Result<Vec<Labelled>, String> {
        self.0.labelled_base()
    }
    fn base_branch(&self) -> String {
        self.0.names.base.clone()
    }
    fn queue_label(&self) -> String {
        self.0.names.label.clone()
    }
    fn label_gone(&mut self) -> bool {
        self.0.shared.gone(&self.0.names.repo, &self.0.names.label)
    }
    fn in_flight(&mut self, numbers: &[u64]) {
        self.0.shared.in_flight(&self.0.names.repo, &self.0.names.label, &self.0.names.base, numbers);
    }
    fn cause(&mut self) -> Option<crate::core::failing::Cause> {
        self.0.shared.cause(&self.0.names.repo, &self.0.names.label)
    }
    fn repo_lost(&mut self) -> bool {
        self.0.shared.lost(&self.0.names.repo, &self.0.names.label)
    }
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<Labelled>, String> {
        self.0.fresh(numbers)
    }
    fn landed(&mut self, members: &[Pr], _tip: &str) {
        let numbers: Vec<u64> = members.iter().map(|p| p.number).collect();
        // What landed is no longer open: the chains that ran through it are asked again.
        self.0.stack.touched(&numbers);
        self.0.took_out(&numbers);
    }
    fn owes(&mut self, members: &[Pr], tip: &str) -> Result<Vec<(u64, String)>, String> {
        self.squashes_of(members, tip)
    }
    fn contains(&mut self, tip: &str, commit: &str) -> Result<bool, String> {
        self.has_commit(tip, commit)
    }
    fn finish(&mut self, pr: &Pr, commit: &str) -> Result<(), String> {
        self.finish_squash(pr, commit)
    }
    fn checks(&mut self, sha: &str) -> Result<Verdict, String> {
        self.0.checks(sha)
    }
    fn runs(&mut self, sha: &str) -> Result<Verdict, String> {
        self.0.runs(sha)
    }
    fn going(&mut self, sha: &str) -> Result<bool, String> {
        self.0.going(sha)
    }
    fn base_sha(&mut self) -> Result<String, String> {
        let b = self.0.names.base.clone();
        self.0.branch_sha(&b)
    }
    fn tree(&mut self, sha: &str) -> Result<String, String> {
        self.0.tree(sha)
    }
    fn build(&mut self, base_sha: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String> {
        self.build_as(base_sha, prs)
    }
    fn rebased(&mut self) -> Vec<(u64, crate::core::Rebase)> {
        std::mem::take(&mut self.0.rebase_told)
    }
    fn left_out(&mut self) -> Vec<(u64, String)> {
        std::mem::take(&mut self.0.way.left_out)
    }
    fn test_tip(&mut self, slot: usize) -> Result<Option<String>, String> {
        self.test_branch_tip(slot)
    }
    fn start_test(&mut self, sha: &str, slot: usize) -> Result<(), String> {
        let b = schedule::slot_branch(&self.0.names.test_branch, slot);
        // A branch that is at the commit already starts nothing when it is pointed there again.
        if self.0.branch_sha(&b).is_ok_and(|at| at == sha) {
            return self.test_again(&b, sha);
        }
        self.point(&b, sha)
    }
    fn failures(&mut self, sha: &str) -> Result<Vec<String>, String> {
        self.0.failures(sha)
    }
    fn merge_commit(&mut self, base_sha: &str, tip: &str, members: &[u64]) -> Result<Option<String>, String> {
        self.merge_off_to_the_side(base_sha, tip, members)
    }
    fn land_ref(&mut self) -> Result<Option<crate::core::LandRef>, String> {
        self.0.land_ref_of()
    }
    fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Result<bool, String> {
        self.0.is_ancestor_of(ancestor, descendant)
    }
    fn release_merge(&mut self) -> Result<(), String> {
        self.release_merge_branch()
    }
    fn fast_forward(&mut self, sha: &str, _: crate::core::MoveToken) -> Result<bool, String> {
        let (s, v) = self.send("PATCH", &wire::ref_url(&self.0.names.repo, wire::Ref::Write, &self.0.names.base)?, Some(json!({"sha": sha, "force": false})))?;
        match s {
            200 => {
                // The pull requests that landed are closed now: the cheap check may not see that.
                self.0.changed_labelled();
                Ok(true)
            }
            422 if v["message"].as_str().unwrap_or("").contains("fast forward") => Ok(false),
            _ => Err(format!("fast-forward {}: {s} {}", self.0.names.base, v["message"])),
        }
    }
    fn conflicts_with_base(&mut self, base_sha: &str, pr: &Pr) -> Result<bool, String> {
        let (repo, probe) = (self.0.names.repo.clone(), format!("{}-probe", self.0.names.build_branch));
        self.point(&probe, base_sha)?;
        let body = json!({"base": probe, "head": pr.head_sha, "commit_message": format!("Probe #{}", pr.number)});
        let sent = self.send("POST", &Path::repo(&repo).then("/merges"), Some(body));
        // The probe branch is gone again whatever the merge said.
        let gone = wire::ref_url(&repo, wire::Ref::Write, &probe).and_then(|u| self.send("DELETE", &u, None));
        let (s, v) = sent?;
        gone?;
        match s {
            201 | 204 => Ok(false),
            409 => Ok(true),
            _ => Err(format!("probe merge of #{}: {s} {}", pr.number, v["message"])),
        }
    }
    fn eject(&mut self, pr: u64, why: &str) -> Result<(), String> {
        let (repo, label) = (self.0.names.repo.clone(), self.0.names.label.clone());
        // What was found about its chain, and about the chains that run through it, is asked again.
        self.0.stack.touched(&[pr]);
        let (s, v) = self.send("DELETE", &Path::repo(&repo).then("/issues").num(pr).then("/labels").seg(&label), None)?;
        if s != 200 && s != 404 {
            return Err(format!("remove label from #{pr}: {s} {}", v["message"]));
        }
        self.0.took_out(&[pr]);
        self.0.ejected.push(pr);
        if let Ok(mut l) = self.0.ejections.lock() {
            l.push((pr, why.to_string()));
        }
        if self.0.legacy_comment {
            let body = format!("Taken out of the merge queue: {why}. Fix it and add the `{label}` label again.");
            let (s, v) = self.send("POST", &Path::repo(&repo).then("/issues").num(pr).then("/comments"), Some(json!({"body": body})))?;
            if s != 201 {
                return Err(format!("comment on #{pr}: {s} {}", v["message"]));
            }
        }
        self.say_on(pr, "failure", &format!("taken out: {why}"));
        Ok(())
    }
    fn holds(&mut self, prs: &[Pr]) -> Result<Vec<(u64, String)>, String> {
        self.0.holds(prs)
    }
    fn depends(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Vec<(Dep, Found)>>, String> {
        self.0.depends(prs)
    }
    freeze::stops_of_reader!();
    fn layout(&mut self, prs: &[Pr]) -> Result<Layout, String> {
        self.0.layout(prs)
    }
    fn needs(&self) -> Vec<crate::core::stack::Need> {
        self.0.stack.walk_needs()
    }
    fn carries_label(&mut self, pr: u64) -> Result<bool, String> {
        self.0.carries_label(pr)
    }
    fn retarget(&mut self, pr: u64, mv: &Move) -> Result<Retarget, String> {
        self.set_base(pr, mv)
    }
    fn show(&mut self, pr: u64, state: &str, text: &str) {
        self.say_on(pr, state, text);
    }
    /// A telling that can be refused: it spends from the request budget of the process (2 requests)
    /// and is not tried at all when the budget is used up (`Wrote::Held`, tried again later).
    fn show_ok(&mut self, pr: u64, state: &str, text: &str) -> crate::core::Wrote {
        if !budget::may_look() {
            return crate::core::Wrote::Held;
        }
        let c0 = self.0.calls;
        let r = self.say_on(pr, state, text);
        budget::spend(self.0.calls.saturating_sub(c0));
        r
    }
    fn note(&mut self) -> Option<String> {
        self.0.note.take()
    }
    fn retry(&mut self, sha: &str) -> Result<bool, String> {
        let repo = self.0.names.repo.clone();
        let Some(ids) = retry_plan(&self.0.test_runs(sha)?) else { return Ok(false) };
        for id in ids {
            let (s, v) = self.send("POST", &Path::repo(&repo).then("/actions/runs").num(id).then("/rerun-failed-jobs"), Some(json!({})))?;
            if s != 201 {
                return Err(format!("run {id} again: {s} {}", v["message"]));
            }
        }
        Ok(true)
    }
    fn call_off(&mut self, sha: &str) -> Result<(), String> {
        let repo = self.0.names.repo.clone();
        for r in self.0.test_runs(sha)?.iter().filter(|r| r["status"].as_str() != Some("completed")) {
            let Some(id) = r["id"].as_u64() else { continue };
            let (s, v) = self.send("POST", &Path::repo(&repo).then("/actions/runs").num(id).then("/cancel"), Some(json!({})))?;
            // 409: the run ended by itself in the meantime, which is what was wanted.
            if s != 202 && s != 409 {
                return Err(format!("cancel run {id}: {s} {}", v["message"]));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dependency_is_done_only_when_merged_or_a_closed_issue() {
        let f = |v: Value| found_from(&v);
        assert_eq!(f(json!({"state": "open", "pull_request": {"merged_at": null}})), Found::Open);
        assert_eq!(f(json!({"state": "open"})), Found::Open);
        assert_eq!(f(json!({"state": "closed", "pull_request": {"merged_at": "2026-01-01T00:00:00Z"}})), Found::Done);
        assert_eq!(f(json!({"state": "closed", "pull_request": {"merged_at": null}})), Found::ClosedUnmerged);
        assert_eq!(f(json!({"state": "closed", "pull_request": {}})), Found::ClosedUnmerged);
        assert_eq!(f(json!({"state": "closed"})), Found::Done);
        assert!(matches!(f(json!({})), Found::Unreadable(_)));
    }

    #[test]
    fn a_failed_read_names_its_status() {
        assert_eq!(failure_of("GET /repos/o/x/issues/1: 404 {\"message\":\"Not Found\"}"), "404");
        assert_eq!(failure_of("GET /repos/o/x/issues/1: io: timed out"), "GitHub did not answer");
    }

    #[test]
    fn one_query_asks_for_every_decision_and_the_answer_maps_back() {
        let prs = [Pr { number: 4, head_sha: "a".into() }, Pr { number: 9, head_sha: "b".into() }];
        let q = review_query(&prs);
        assert!(q.contains("p4:pullRequest(number:4){reviewDecision ") && q.contains("p9:pullRequest(number:9){reviewDecision ") && q.contains("latestOpinionatedReviews") && q.contains("reviewThreads"));
        let v = json!({"data": {"repository": {"p4": {"reviewDecision": "REVIEW_REQUIRED"}, "p9": {"reviewDecision": null}}}});
        assert_eq!(decisions_from(&v, &prs), vec![(4, "REVIEW_REQUIRED".to_string())]);
        assert!(decisions_from(&json!({}), &prs).is_empty());
    }

}
/// What the queue shows on a pull request (`surface_io`), and its scopes and batch metadata (`scoped`).
pub mod surface_io;
pub mod fail;
pub mod gate_io;
pub mod pick_io;
pub mod serve_io;
pub mod actions_io;
pub mod commands_io;
pub mod switch_io;
pub mod outbox_io;
pub mod waiting_io;
/// Which queue a pull request belongs to: the chain of pull requests it stands on.
pub mod label_io;
/// The stacks and the order: what is read of the chains, the files and the stacks GitHub keeps.
pub mod stack_io;
/// What a person changed in a chain: the pull requests it runs through, asked again in rotation.
pub mod verify_io;
pub mod scoped;
/// What the protections and merge requirements need of a pull request (`rules.rs`).
pub mod conditions;
mod http;
/// What is known of open pull requests that carry no label.
pub mod opens;
pub mod deps;
pub mod facts;
pub mod protections_io;
pub mod repo_policy;
mod deployments;
/// What the base branch demands, and whether the queue can land under it.
mod base;
/// A cache bounded by entries and bytes.
pub mod cache;
/// The one read of the labelled pull requests per repository per pass, and the owner-wide search.
pub mod labelled;
/// What stops a queue: the freezing issue, and the facts the rules of freezes and schedules read.
pub mod freeze;
mod paging;
/// What the runs and check runs of a commit say.
pub mod runs;
pub use runs::*;
/// What carries the requests: the network, or a scripted GitHub in the tests.
pub mod transport;
/// How a batch is built per merge method, and the sweep of the queue's old branches.
pub mod land_io;
#[cfg(test)]
mod order_tests;
mod facts_io;
mod rebase_io;
mod finish_io;
#[cfg(test)]
pub(crate) mod fake;
/// The reader's own HTTP against a server on this machine (conditional requests, the rate-limit headers).
#[cfg(test)]
mod boundary_tests;
#[cfg(test)]
mod reader_http;
#[cfg(test)]
mod requests_tests;
/// Settles conflicts by rule and shows what it did.
pub mod conflict_io;
/// The one place a request path is built (`Path`), and the one place the queue's own comments are told from others'.
pub mod wire;
/// A scripted GitHub behind the transport: every write sequence cut between two writes.
#[cfg(test)]
pub(crate) mod scripted;
#[cfg(test)]
mod cut_tests;
#[cfg(test)]
mod owed_tests;
#[cfg(test)]
mod held_tests;
/// A GitHub on this machine that keeps a repository's git objects, for the tests that settle conflicts.
#[cfg(test)]
mod stub;
