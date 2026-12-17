use crate::config::Config;
use crate::log;
use crate::sched::{self, QueuedJob};
use crate::ratelimit::{Bucket, Seen};
use crate::util::{fmt_iso, mono, now, parse_iso};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

pub use crate::lru::Fifo;
pub use crate::paging::{walk, Cut, Next, Page};
pub use crate::ratelimit::Class;

thread_local! {
    static CLASS: std::cell::Cell<Class> = const { std::cell::Cell::new(Class::First) };
}

/// Which kind of caller this thread is (`Class`): the first kind unless it said otherwise.
fn class() -> Class {
    CLASS.with(|c| c.get())
}

/// Held by a thread while it does background work (the health report, discovery, run-again rounds,
/// comments, cancelling replaced runs): such calls stop before the allowance is used up, so
/// that starting jobs never waits for them.
pub struct Background(Class);

impl Drop for Background {
    fn drop(&mut self) {
        CLASS.with(|c| c.set(self.0));
    }
}

pub fn background() -> Background {
    Background(CLASS.with(|c| c.replace(Class::Background)))
}

const API: &str = "https://api.github.com";
const NO_WINDOW: u32 = 0x0800_0000;
/// Pages a list is read for at most (a hundred items a page, GraphQL 25): a bound against a list
/// that never ends, not against a long one. Reaching it is said in the log and in `doctor`.
pub use crate::paging::PAGE_BOUND;
const FETCH_PAR: usize = 8;
/// What the client keeps of GitHub's answers to ask again with their ETag.
const CACHE_BYTES: usize = 48 * 1024 * 1024;
/// Runs whose head repository and workflow file are kept.
const FACTS_RUNS: usize = 20_000;
/// Lists not read to their end that `status.json` names (the log names every one).
const MAX_CUTS: usize = 200;

struct RunEntry {
    repo: String,
    stamp: String,
    at: u64,
    queued: Vec<QueuedJob>,
    paths: Vec<String>,
}

mod poll;
pub use poll::Assignment;
mod sso;
mod eval;
mod cancel;
pub use sso::{sso_note, take_sso};

pub struct Gh {
    agent: ureq::Agent,
    /// Read again from its source when GitHub refuses it (`token::Token`).
    pub token: crate::token::Token,
    /// The address of the API: GitHub's, or a listener of a test's own.
    base: String,
    cache: Mutex<crate::lru::Lru>,
    facts: Mutex<Fifo<(String, u64), crate::lru::RunFacts>>,
    limit: Mutex<crate::ratelimit::Limit>,
    /// Lists that were not read to their end, by what they are: said in the log when one starts
    /// to be cut, kept in `status.json` for `doctor` for as long as it is.
    cuts: Mutex<crate::paging::Cuts>,
    runs: Mutex<HashMap<u64, RunEntry>>,
    pub calls: AtomicU64,
    pub not_modified: AtomicU64,
    pub call_ms: AtomicU64,
    pub stale: Mutex<std::collections::BTreeMap<String, usize>>,
    /// The address an answer's `X-GitHub-SSO: required; url=...` header gave (a token that must be
    /// authorized for an organization), read from the header itself.
    sso: Mutex<Option<String>>,
    /// The organizations (by id) an answer left out because the token is not authorized for them.
    sso_partial: Mutex<Vec<String>>,
    /// Per repository, the id of the last run whose pull requests were asked about to find it
    /// closed: the next look goes on after it (`crate::supersede::in_turn`).
    closed_after: Mutex<HashMap<String, u64>>,
}

pub enum Got {
    Fresh(Arc<Vec<u8>>),
    Same(Arc<Vec<u8>>),
}

impl Got {
    pub fn body(&self) -> &[u8] {
        match self {
            Got::Fresh(b) | Got::Same(b) => b,
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct RepoRef {
    pub full_name: String,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Run {
    pub id: u64,
    pub head_repository: Option<RepoRef>,
    pub repository: RepoRef,
    #[serde(default)]
    pub event: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub run_attempt: u64,
    #[serde(default)]
    pub run_number: u64,
    #[serde(default)]
    pub workflow_id: u64,
    #[serde(default)]
    pub pull_requests: Vec<PrRef>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub head_branch: Option<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub head_sha: String,
}

#[derive(Deserialize, Clone, Debug)]
pub struct PrRef {
    pub number: u64,
}

#[derive(Deserialize)]
struct RunsPage {
    #[serde(default)]
    total_count: u64,
    workflow_runs: Vec<Run>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Job {
    pub id: u64,
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub labels: Vec<String>,
    pub created_at: String,
    pub runner_id: Option<u64>,
    pub runner_name: Option<String>,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct JobsPage {
    jobs: Vec<Job>,
}

#[derive(Deserialize)]
struct RunnerRef {
    id: u64,
}

#[derive(Deserialize)]
struct JitResp {
    runner: RunnerRef,
    encoded_jit_config: String,
}

pub struct Jit {
    pub runner_id: u64,
    pub encoded: String,
}

#[derive(Debug)]
pub struct JitErr {
    pub transient: bool,
    pub msg: String,
}

#[derive(Deserialize, Clone, Debug)]
pub struct RunnerInfo {
    pub id: u64,
    pub name: String,
    pub status: String,
    pub busy: bool,
}

#[derive(Deserialize)]
struct RunnersPage {
    runners: Vec<RunnerInfo>,
}

/// The most `gh auth token` may take. It reads a file or asks the system's store; one that takes
/// longer is stuck, and it is read from the main loop, which nothing may hang.
pub const TOKEN_READ_SECS: u64 = 10;

/// The token of the `gh` named by `program` (`[host] gh` of the config the caller holds: a full
/// path, or empty for the one on `PATH`). The program is a value the caller passes; nothing is kept.
pub fn token(program: &str) -> Result<String, String> {
    if let Ok(t) = std::env::var("GH_TOKEN") {
        if !t.trim().is_empty() {
            return Ok(t.trim().to_string());
        }
    }
    let mut c = command(program);
    c.args(["auth", "token"]).creation_flags(NO_WINDOW);
    read_token(c, Duration::from_secs(TOKEN_READ_SECS))
}

/// The `gh` a config names: the one on `PATH` (`gh`), or the file at that path.
pub fn command(program: &str) -> Command {
    match program.trim() {
        "" | "gh" => crate::prog::gh(),
        path => crate::prog::other(path),
    }
}

/// What `c` prints as the token, run for at most `limit` (killed after that).
fn read_token(c: Command, limit: Duration) -> Result<String, String> {
    let out = crate::util::run_limited(c, None, limit).map_err(|e| format!("gh auth token: {e}"))?;
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.code != Some(0) || t.is_empty() {
        return Err("gh auth token returned nothing".into());
    }
    Ok(t)
}

fn clip(s: &str) -> String {
    s.chars().take(300).collect()
}

/// What was read of a run's jobs less than this many seconds after the run's `updated_at` is not
/// trusted: that time has a resolution of one second, so a job that queued in the same second
/// after the read leaves the record as it was, and the next poll asks again.
const JOBS_TRUST_AFTER_SECS: i64 = 2;
/// A local clock this far behind GitHub's (the run was "updated" in the future) is a wrong clock,
/// not a recent update: what was read is trusted, or the run would be asked about at every poll.
const JOBS_CLOCK_SKEW_SECS: i64 = 120;

/// Whether the jobs of a run are asked for: it was never seen, its record changed (`stamp`: the
/// time it was updated and its attempt), what was read of it is not to be trusted (it was read
/// within `JOBS_TRUST_AFTER_SECS` of the update), or, for a run that is not completed, what was
/// read is `recheck` seconds old (a backstop for a job that queued without the record changing),
/// a little more for some runs (up to half as long again, by the run's number) so that the runs
/// read together are not all due together. A completed run's record does not change again: once
/// read (and trusted), its jobs are not asked for.
fn needs_fetch(e: Option<&RunEntry>, run: &Run, stamp: &str, t: u64, recheck: u64) -> bool {
    let Some(e) = e else { return true };
    if e.stamp != stamp {
        return true;
    }
    let settled = parse_iso(&run.updated_at).map_or(true, |u| {
        let lag = e.at as i64 - u as i64;
        lag >= JOBS_TRUST_AFTER_SECS || lag <= -JOBS_CLOCK_SKEW_SECS
    });
    if !settled {
        return true;
    }
    if run.status == "completed" {
        return false;
    }
    t.saturating_sub(e.at) >= recheck + run.id % (recheck / 2 + 1)
}

fn pr_event(r: &Run) -> bool {
    r.event == "pull_request" || r.event == "pull_request_target"
}

fn groupable(r: &Run) -> bool {
    pr_event(r) && r.workflow_id != 0 && r.run_number != 0 && !r.pull_requests.is_empty()
}

pub fn obsolete(runs: &[Run]) -> HashSet<u64> {
    let mut newest: HashMap<(u64, u64), (u64, u64)> = HashMap::new();
    for r in runs.iter().filter(|r| groupable(r)) {
        let e = newest.entry((r.workflow_id, r.pull_requests[0].number)).or_insert((r.run_number, r.id));
        if r.run_number > e.0 {
            *e = (r.run_number, r.id);
        }
    }
    runs.iter()
        .filter(|r| pr_event(r) && (r.pull_requests.is_empty() || (groupable(r) && newest[&(r.workflow_id, r.pull_requests[0].number)].1 != r.id)))
        .map(|r| r.id)
        .collect()
}

impl Gh {
    #[cfg(test)]
    pub fn local_server(addr: std::net::SocketAddr) -> Gh {
        let mut gh = Self::for_program("t".into(), "gh");
        gh.base = format!("http://{addr}");
        gh
    }

    /// A client whose token is read again from the `gh` named by `program` (`[host] gh`; empty: the one on `PATH`) when GitHub refuses it.
    pub fn for_program(token: String, program: &str) -> Gh {
        let program = program.to_string();
        let tls = TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build();
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .max_idle_connections(32)
            .max_idle_connections_per_host(16)
            .max_idle_age(Duration::from_secs(50))
            .user_agent("ci-pool")
            .build()
            .into();
        Gh {
            agent,
            token: crate::token::Token::new(token, move || self::token(&program)),
            base: API.to_string(),
            cache: Mutex::new(crate::lru::Lru::new(CACHE_BYTES)),
            facts: Mutex::new(Fifo::new(FACTS_RUNS)),
            limit: Mutex::new(crate::ratelimit::Limit::default()),
            cuts: Mutex::new(crate::paging::Cuts::new(MAX_CUTS)),
            runs: Mutex::new(HashMap::new()),
            calls: AtomicU64::new(0),
            not_modified: AtomicU64::new(0),
            call_ms: AtomicU64::new(0),
            stale: Mutex::new(std::collections::BTreeMap::new()),
            sso: Mutex::new(None),
            sso_partial: Mutex::new(Vec::new()),
            closed_after: Mutex::new(HashMap::new()),
        }
    }

    /// A client that talks to `base` instead of GitHub (plain http is fine): for tests.
    #[cfg(test)]
    pub fn with_base(token: String, base: &str) -> Gh {
        Gh { base: base.trim_end_matches('/').to_string(), ..Gh::for_program(token, "gh") }
    }

    /// Release assets leave the API on redirect. The caller validates each destination separately.
    pub fn release_asset(&self, url: &str, authenticated: bool, timeout: Duration) -> Result<ureq::http::Response<ureq::Body>, String> {
        let mut req = self.agent.get(url).config().max_redirects(0).max_redirects_will_error(false).timeout_global(Some(timeout)).build().header("Accept", "application/octet-stream");
        if authenticated {
            req = req.header("Authorization", format!("Bearer {}", self.token.get()));
        }
        let resp = req.call().map_err(|e| format!("GET {url}: {e}"))?;
        if authenticated {
            self.note_limits(&resp, url);
        }
        Ok(resp)
    }

    /// The authorization address the last single-sign-on refusal carried, if there was one.
    pub fn sso_address(&self) -> Option<String> {
        self.sso.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The organizations (by id) the answers so far left out for want of single-sign-on authorization.
    pub fn sso_partial(&self) -> Vec<String> {
        self.sso_partial.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn hdr<B>(&self, rb: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        rb.header("Authorization", format!("Bearer {}", self.token.get()))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
    }

    /// Takes the limits an answer reports: the quota it counted against (`x-ratelimit-resource`,
    /// or the one `path` is in), what is left of it, and a `Retry-After`.
    fn note_limits(&self, resp: &ureq::http::Response<ureq::Body>, path: &str) {
        self.token.saw(resp.status().as_u16(), now());
        let h = resp.headers();
        if let Some(v) = h.get("x-github-sso").and_then(|v| v.to_str().ok()) {
            let mut stored = self.sso.lock().unwrap_or_else(|e| e.into_inner());
            let mut left_out = self.sso_partial.lock().unwrap_or_else(|e| e.into_inner());
            take_sso(sso_note(v), &mut stored, &mut left_out);
        }
        let num = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<i64>().ok());
        let bucket = h.get("x-ratelimit-resource").and_then(|v| v.to_str().ok()).map(Bucket::of_resource).unwrap_or_else(|| Bucket::of_path(path));
        let mut seen = Seen::new(resp.status().as_u16(), bucket);
        seen.remaining = num("x-ratelimit-remaining");
        seen.limit = num("x-ratelimit-limit");
        seen.reset = num("x-ratelimit-reset");
        seen.retry_after = num("retry-after");
        self.observe(seen);
    }

    /// For the tests of what the pool does around calls: from now on no request leaves (each is
    /// refused as a wait for a limit), so a test that reaches a call makes none.
    #[cfg(test)]
    pub fn hold_every_request(&self) {
        self.note_text("/repos/o/a/issues", 403, "You have exceeded a secondary rate limit");
    }

    /// A refusal whose text says "secondary rate limit" is one even when its headers do not:
    /// called with the text of an error answer.
    fn note_text(&self, path: &str, status: u16, text: &str) {
        let t = text.to_ascii_lowercase();
        if (status == 403 || status == 429) && (t.contains("secondary rate limit") || t.contains("abuse")) {
            let mut seen = Seen::new(status, Bucket::of_path(path));
            seen.secondary_text = true;
            self.observe(seen);
        }
    }

    /// For tests of what is done while a limit holds requests back: REST requests are refused
    /// for `secs` seconds.
    #[cfg(test)]
    pub(crate) fn hold_rest_for_test(&self, secs: i64) {
        let mut s = Seen::new(403, Bucket::Core);
        s.remaining = Some(0);
        s.limit = Some(5000);
        s.reset = Some(now() as i64 + secs);
        self.observe(s);
    }

    fn observe(&self, seen: Seen) {
        self.limit.lock().unwrap_or_else(|e| e.into_inner()).observe(&seen, class(), now() as i64, mono() as i64);
    }

    /// Asked before every request to GitHub: while the quota it counts against is used up (or,
    /// for background work, down to what jobs need), or GitHub has asked for fewer requests,
    /// nothing is sent, and the wait ends by itself.
    fn gate(&self, path: &str) -> Result<(), String> {
        let (wall, at) = (now() as i64, mono() as i64);
        let iso = |t: i64| fmt_iso((wall + (t - at)).max(0) as u64);
        let (wait, lines) = self.limit.lock().unwrap_or_else(|e| e.into_inner()).gate(class(), Bucket::of_path(path), at, &iso);
        for l in lines {
            log!("{l}");
        }
        match wait {
            None => Ok(()),
            Some(w) => Err(crate::ratelimit::wait_error(&iso(w.until))),
        }
    }

    /// Whether a call of this kind to `path` would be held now.
    fn held(&self, path: &str) -> bool {
        crate::ratelimit::verdict(&self.limit.lock().unwrap_or_else(|e| e.into_inner()), class(), Bucket::of_path(path), mono() as i64).is_some()
    }

    /// Whether `e` (an error of this client) is the wait for a limit and not a failure.
    pub fn is_limit_wait(e: &str) -> bool {
        crate::ratelimit::is_wait(e)
    }

    /// What the answer cache holds, for the status: bytes and entries (it is bounded by bytes).
    pub fn cache_bytes(&self) -> usize {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).bytes()
    }

    pub fn cache_entries(&self) -> usize {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// What a waiting job says while the first kind of call (starting runners, seeing what waits)
    /// is held on the REST quota.
    pub fn waiting(&self) -> Option<String> {
        let (wall, at) = (now() as i64, mono() as i64);
        self.limit.lock().unwrap_or_else(|e| e.into_inner()).why_first(at, &|t| fmt_iso((wall + (t - at)).max(0) as u64))
    }

    /// Every wait in force, for the overview and `doctor`: who is held and why.
    pub fn waits(&self) -> Vec<String> {
        let (wall, at) = (now() as i64, mono() as i64);
        self.limit.lock().unwrap_or_else(|e| e.into_inner()).why(at, &|t| fmt_iso((wall + (t - at)).max(0) as u64))
    }

    /// For how long (seconds) background work has been turned away to keep the reserve for the
    /// first kind and has had no call through: `None` when it is not held for that now.
    pub fn starved(&self) -> Option<u64> {
        self.limit.lock().unwrap_or_else(|e| e.into_inner()).starved(mono() as i64).map(|s| s.max(0) as u64)
    }

    /// What is left of the REST allowance, as the last answer said.
    pub fn remaining(&self) -> i64 {
        self.limit.lock().unwrap_or_else(|e| e.into_inner()).remaining(Bucket::Core).unwrap_or(-1)
    }

    /// A list was read to its end (`None`) or not (`Some`): said once in the log when it starts
    /// to be cut, and kept for `status.json` and `doctor` while it is.
    pub fn cut(&self, what: &str, cut: Option<&Cut>) {
        let line = self.cuts.lock().unwrap_or_else(|e| e.into_inner()).note(what, cut);
        if let Some(line) = line {
            log!("{line}");
        }
    }

    /// The lists not read to their end now, by what they are.
    pub fn cuts(&self) -> BTreeMap<String, String> {
        self.cuts.lock().unwrap_or_else(|e| e.into_inner()).list()
    }

    /// Fetch a public file (a release asset) into `path`. The token is not sent.
    pub fn download(&self, url: &str, path: &std::path::Path) -> Result<u64, String> {
        let mut resp = self.agent.get(url).config().timeout_global(Some(Duration::from_secs(900))).build().call().map_err(|e| format!("GET {url}: {e}"))?;
        if resp.status().as_u16() != 200 {
            return Err(format!("GET {url}: status {}", resp.status().as_u16()));
        }
        let mut f = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
        std::io::copy(&mut resp.body_mut().as_reader(), &mut f).map_err(|e| format!("GET {url}: {e}"))
    }

    /// `get` that never answers from what was remembered, and remembers nothing. For what decides
    /// an action on a run: GitHub's lists and run records lag, and a remembered answer adds to that.
    pub fn fresh(&self, path: &str) -> Result<Got, String> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).remove(path);
        self.fetch(path, false).map(|x| x.0)
    }

    pub fn get(&self, path: &str) -> Result<Got, String> {
        self.fetch(path, true).map(|x| x.0)
    }

    /// The base commit of the pull request of `repo` whose head branch is `branch` and which holds
    /// commit `sha` (open or closed: a run keeps its pull request's number only while it is open).
    /// `None` when no such pull request is found.
    pub fn pull_base_of_commit(&self, repo: &str, sha: &str, branch: &str) -> Result<Option<String>, String> {
        let g = self.get(&format!("/repos/{repo}/commits/{sha}/pulls?per_page=100"))?;
        let prs: serde_json::Value = serde_json::from_slice(g.body()).map_err(|e| e.to_string())?;
        Ok(prs
            .as_array()
            .into_iter()
            .flatten()
            .filter(|pr| pr["head"]["ref"].as_str() == Some(branch) && pr["base"]["repo"]["full_name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(repo)))
            .find_map(|pr| pr["base"]["sha"].as_str().filter(|s| crate::flaky::is_sha(s)).map(str::to_string)))
    }

    /// `get`, and where the next page of the list is (`None` for the last page, and for what is
    /// no list). A page that GitHub says is unchanged (304) has its next address from what was
    /// remembered with it.
    pub fn get_page(&self, path: &str) -> Result<(Got, Next), String> {
        self.fetch(path, true)
    }

    /// `keep`: ask with the ETag of what was remembered, and remember the answer.
    fn fetch(&self, path: &str, keep: bool) -> Result<(Got, Next), String> {
        self.gate(path)?;
        let prev = if keep { self.cache.lock().unwrap_or_else(|e| e.into_inner()).get(path) } else { None };
        let mut rb = self.hdr(self.agent.get(format!("{}{path}", self.base)));
        if let Some(e) = &prev {
            rb = rb.header("If-None-Match", e.etag.as_str());
        }
        let t0 = Instant::now();
        let mut resp = rb.call().map_err(|e| format!("GET {path}: {e}"))?;
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.call_ms.fetch_add(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
        self.note_limits(&resp, path);
        match resp.status().as_u16() {
            304 => {
                self.not_modified.fetch_add(1, Ordering::Relaxed);
                prev.map(|e| (Got::Same(e.body), Next::from_raw(e.next))).ok_or_else(|| format!("GET {path}: 304 without cache"))
            }
            200 => {
                let etag = resp.headers().get("etag").and_then(|v| v.to_str().ok()).map(str::to_string);
                let next = Next::of_header(resp.headers().get("link").and_then(|v| v.to_str().ok()), &self.base);
                let body = Arc::new(resp.body_mut().read_to_vec().map_err(|e| format!("GET {path}: {e}"))?);
                if let (true, Some(etag)) = (keep, etag) {
                    self.cache.lock().unwrap_or_else(|e| e.into_inner()).put(path, crate::lru::Entry { etag, body: body.clone(), next: next.raw() });
                }
                Ok((Got::Fresh(body), next))
            }
            s => {
                let msg = resp.body_mut().read_to_string().unwrap_or_default();
                self.note_text(path, s, &msg);
                Err(format!("GET {path}: {s} {}", clip(&msg)))
            }
        }
    }

    /// Reads a list to its end through its `Link` headers: `each` gets the body of every page
    /// and says whether to stop (a search that found what it looks for). Returns why the walk
    /// ended before the list did, if it did (`PAGE_BOUND`): the caller says it with `cut`.
    pub fn each_page(&self, first: &str, mut each: impl FnMut(&[u8]) -> Result<bool, String>) -> Result<Option<Cut>, String> {
        let mut elsewhere = None;
        let w = crate::paging::walk::<()>(PAGE_BOUND, |cursor| {
            let path = cursor.unwrap_or(first);
            let (got, next) = self.get_page(path)?;
            let stop = each(got.body()).map_err(|e| format!("{path}: {e}"))?;
            let next = match next {
                Next::Path(p) if !stop => Some(p),
                Next::Elsewhere(url) if !stop => {
                    elsewhere = Some(url);
                    None
                }
                _ => None,
            };
            Ok(crate::paging::Page { items: Vec::new(), next })
        })?;
        Ok(w.cut.or(elsewhere.map(Cut::Elsewhere)))
    }

    /// Every item of a list, whatever its length: `parse` turns a page's body into its items.
    pub fn list<T>(&self, first: &str, mut parse: impl FnMut(&[u8]) -> Result<Vec<T>, String>) -> Result<(Vec<T>, Option<Cut>), String> {
        let mut out = Vec::new();
        let cut = self.each_page(first, |body| {
            out.extend(parse(body)?);
            Ok(false)
        })?;
        Ok((out, cut))
    }

    fn prune(&self, repo: &str, live: &HashSet<u64>) {
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let dead: Vec<u64> = runs.iter().filter(|(id, e)| e.repo == repo && !live.contains(id)).map(|(id, _)| *id).collect();
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        for id in dead {
            if let Some(e) = runs.remove(&id) {
                for p in e.paths {
                    cache.remove(&p);
                }
            }
        }
    }

    /// The runs of `repo` in `status` (and of `event`, when given), to the end of the list.
    /// GitHub lists at most 1000 runs of one filtered list: a repository with more waiting says
    /// so (`cut`), it is not read as if it had 1000.
    fn list_runs(&self, repo: &str, status: &str, event: Option<&str>) -> Result<Vec<Run>, String> {
        let what = format!("runs {status} of {repo}");
        let first = format!("/repos/{repo}/actions/runs?status={status}{}&per_page=100", event.map(|e| format!("&event={e}")).unwrap_or_default());
        let mut total = 0;
        let (runs, cut) = self.list(&first, |body| {
            let page: RunsPage = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            total = page.total_count as usize;
            Ok(page.workflow_runs)
        })?;
        self.cut(&what, cut.or_else(|| crate::paging::capped(runs.len(), total)).as_ref());
        Ok(runs)
    }

    pub fn demand(&self, cfg: &Config, repo: &str, observe: &(dyn Fn(&Run, Job) + Sync)) -> Result<Vec<QueuedJob>, String> {
        let (queued, running) = std::thread::scope(|s| {
            let q = s.spawn(|| self.list_runs(repo, "queued", None));
            let r = self.list_runs(repo, "in_progress", None);
            (q.join().unwrap_or_else(|_| Err("list thread panicked".into())), r)
        });
        let mut seen = HashSet::new();
        let runs: Vec<Run> = queued?.into_iter().chain(running?).filter(|r| seen.insert(r.id)).collect();
        self.demand_of(cfg, repo, runs, &|run| self.fetch_jobs(repo, run, observe), now())
    }

    /// The queued jobs of `runs` at time `t`. What was read of a run's jobs stays as it was while
    /// the run's record does not change (`updated_at`, attempt): only a run never seen, a changed
    /// one, one read too close to its update to be trusted, or one not completed and not asked
    /// about for `jobs_refresh_secs` (see `needs_fetch`) costs requests, through `fetch`.
    fn demand_of(&self, cfg: &Config, repo: &str, runs: Vec<Run>, fetch: &(dyn Fn(&Run) -> Result<(Vec<QueuedJob>, Vec<String>), String> + Sync), t: u64) -> Result<Vec<QueuedJob>, String> {
        let live: HashSet<u64> = runs.iter().map(|r| r.id).collect();
        let stale = obsolete(&runs);
        self.stale.lock().unwrap_or_else(|e| e.into_inner()).insert(repo.to_string(), stale.len());
        let mut out = Vec::new();
        let mut todo: Vec<(&Run, String)> = Vec::new();
        for run in &runs {
            let head = run.head_repository.as_ref().map(|h| h.full_name.as_str());
            if stale.contains(&run.id) || !sched::run_allowed(cfg, repo, &run.event, head, &run.repository.full_name) {
                continue;
            }
            let stamp = format!("{}#{}", run.updated_at, run.run_attempt);
            let cached = {
                let g = self.runs.lock().unwrap_or_else(|e| e.into_inner());
                g.get(&run.id).filter(|e| !needs_fetch(Some(e), run, &stamp, t, cfg.host.jobs_refresh_secs)).map(|e| e.queued.clone())
            };
            match cached {
                Some(q) => out.extend(q),
                None => todo.push((run, stamp)),
            }
        }
        for chunk in todo.chunks(FETCH_PAR) {
            let fetched: Vec<Result<(Vec<QueuedJob>, Vec<String>), String>> = std::thread::scope(|s| {
                let handles: Vec<_> = chunk.iter().map(|(run, _)| s.spawn(move || fetch(run))).collect();
                handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err("fetch thread panicked".into()))).collect()
            });
            for ((run, stamp), res) in chunk.iter().zip(fetched) {
                match res {
                    Ok((q, paths)) => {
                        out.extend(q.iter().cloned());
                        self.runs.lock().unwrap_or_else(|e| e.into_inner()).insert(run.id, RunEntry { repo: repo.to_string(), stamp: stamp.clone(), at: t, queued: q, paths });
                    }
                    // The wait for a limit is said once by the client, not once for each run.
                    Err(e) if Gh::is_limit_wait(&e) => {}
                    Err(e) => log!("jobs repo={repo} run={}: {e}", run.id),
                }
            }
        }
        self.prune(repo, &live);
        Ok(out)
    }

    /// What never changes about a run (the repository its head commit is in, its workflow file),
    /// read once: the run's whole record is not kept, only these.
    fn run_facts(&self, repo: &str, run_id: u64) -> Result<crate::lru::RunFacts, String> {
        if let Some(f) = self.facts.lock().unwrap_or_else(|e| e.into_inner()).get(&(repo.to_string(), run_id)) {
            return Ok(f.clone());
        }
        let path = format!("/repos/{repo}/actions/runs/{run_id}");
        let run: serde_json::Value = serde_json::from_slice(self.fetch(&path, false)?.0.body()).map_err(|e| format!("{path}: {e}"))?;
        let f = crate::lru::RunFacts { head: run["head_repository"]["full_name"].as_str().map(str::to_string), workflow: run["path"].as_str().map(str::to_string) };
        self.facts.lock().unwrap_or_else(|e| e.into_inner()).put((repo.to_string(), run_id), f.clone());
        Ok(f)
    }

    /// The repository a run's head commit is in: for a pull request from a fork, the fork.
    pub fn run_head(&self, repo: &str, run_id: u64) -> Result<String, String> {
        self.run_facts(repo, run_id)?.head.ok_or_else(|| format!("/repos/{repo}/actions/runs/{run_id}: the head repository is gone"))
    }

    /// The workflow file a run belongs to (".github/workflows/ci.yml"). A run's record does
    /// not change in this, so the remembered answer is as good as a new one.
    pub fn run_workflow(&self, repo: &str, run_id: u64) -> Result<String, String> {
        self.run_facts(repo, run_id)?.workflow.ok_or_else(|| format!("/repos/{repo}/actions/runs/{run_id}: no workflow path"))
    }

    pub fn jit(&self, repo: &str, name: &str, labels: &[String], group: u64) -> Result<Jit, JitErr> {
        let fail = |transient: bool, msg: String| JitErr { transient, msg };
        let path = format!("/repos/{repo}/actions/runners/generate-jitconfig");
        self.gate(&path).map_err(|e| fail(true, e))?;
        let body = serde_json::json!({"name": name, "runner_group_id": group, "labels": labels, "work_folder": "_work"}).to_string();
        let mut resp = self
            .hdr(self.agent.post(format!("{}{path}", self.base)))
            .header("Content-Type", "application/json")
            .send(body)
            .map_err(|e| fail(true, format!("POST {path}: {e}")))?;
        self.note_limits(&resp, &path);
        let status = resp.status().as_u16();
        if status != 201 && status != 200 {
            let msg = resp.body_mut().read_to_string().unwrap_or_default();
            self.note_text(&path, status, &msg);
            let limited = self.held(&path);
            return Err(fail(limited || status == 408 || status == 429 || status >= 500, format!("POST {path}: {status} {}", clip(&msg))));
        }
        let raw = resp.body_mut().read_to_vec().map_err(|e| fail(true, e.to_string()))?;
        let parsed: JitResp = serde_json::from_slice(&raw).map_err(|e| fail(false, format!("POST {path}: {e}")))?;
        Ok(Jit { runner_id: parsed.runner.id, encoded: parsed.encoded_jit_config })
    }

    /// A write with a JSON body. Returns the status and the response body.
    pub fn send(&self, method: &str, path: &str, body: &serde_json::Value) -> Result<(u16, Vec<u8>), String> {
        self.gate(path)?;
        let url = format!("{}{path}", self.base);
        let rb = match method {
            "PATCH" => self.agent.patch(url),
            "PUT" => self.agent.put(url),
            _ => self.agent.post(url),
        };
        let mut resp = self.hdr(rb).header("Content-Type", "application/json").send(body.to_string()).map_err(|e| format!("{method} {path}: {e}"))?;
        self.note_limits(&resp, path);
        let status = resp.status().as_u16();
        let body = resp.body_mut().read_to_vec().map_err(|e| format!("{method} {path}: {e}"))?;
        if status == 403 || status == 429 {
            self.note_text(path, status, &String::from_utf8_lossy(&body));
        }
        Ok((status, body))
    }

    pub fn delete_runner(&self, repo: &str, id: u64) -> Result<(), String> {
        let path = format!("/repos/{repo}/actions/runners/{id}");
        self.gate(&path)?;
        let resp = self.hdr(self.agent.delete(format!("{}{path}", self.base))).call().map_err(|e| format!("DELETE {path}: {e}"))?;
        self.note_limits(&resp, &path);
        match resp.status().as_u16() {
            204 | 404 => Ok(()),
            s => Err(format!("DELETE {path}: {s}")),
        }
    }

    pub fn runners(&self, repo: &str) -> Result<Vec<RunnerInfo>, String> {
        let (runners, cut) = self.list(&format!("/repos/{repo}/actions/runners?per_page=100"), |body| Ok(serde_json::from_slice::<RunnersPage>(body).map_err(|e| e.to_string())?.runners))?;
        self.cut(&format!("runners of {repo}"), cut.as_ref());
        Ok(runners)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_gh_that_hangs_is_stopped_after_its_limit_and_one_that_answers_is_read() {
        let t0 = Instant::now();
        let mut stuck = crate::prog::other(crate::prog::system_tool("ping.exe"));
        stuck.args(["-n", "60", "127.0.0.1"]).creation_flags(NO_WINDOW);
        // Before: `.output()` waited for ever, on the main thread.
        let e = read_token(stuck, Duration::from_millis(500)).unwrap_err();
        assert!(e.starts_with("gh auth token: timed out"), "{e}");
        assert!(t0.elapsed() < Duration::from_secs(15), "it was stopped, not waited for: {:?}", t0.elapsed());
        let mut fine = crate::prog::other(crate::prog::system_tool("cmd.exe"));
        fine.args(["/C", "echo tok-123"]).creation_flags(NO_WINDOW);
        assert_eq!(read_token(fine, Duration::from_secs(20)), Ok("tok-123".to_string()));
        let mut empty = crate::prog::other(crate::prog::system_tool("cmd.exe"));
        empty.args(["/C", "exit 1"]).creation_flags(NO_WINDOW);
        assert_eq!(read_token(empty, Duration::from_secs(20)), Err("gh auth token returned nothing".to_string()));
        assert_eq!(TOKEN_READ_SECS, 10);
    }

    use super::*;

    fn entry(stamp: &str, at: u64, queued: usize) -> RunEntry {
        let q = (0..queued).map(|i| QueuedJob { repo: "o/a".into(), job_id: i as u64, name: String::new(), labels: Vec::new(), queued_at: 0, outside: false, urgent: false, size_key: String::new() }).collect();
        RunEntry { repo: "o/a".into(), stamp: stamp.into(), at, queued: q, paths: vec![format!("/p{stamp}")] }
    }

    fn entry_of(etag: &str, n: usize) -> crate::lru::Entry {
        crate::lru::Entry { etag: etag.into(), body: Arc::new(vec![0; n]), next: None }
    }

    fn seen_of(status: u16, bucket: Bucket, remaining: i64, reset_in: i64) -> Seen {
        let mut s = Seen::new(status, bucket);
        s.remaining = Some(remaining);
        s.limit = Some(5000);
        s.reset = Some(now() as i64 + reset_in);
        s
    }

    #[test]
    fn while_the_allowance_is_gone_no_request_leaves_and_the_overview_says_why() {
        let g = Gh::for_program("t".into(), "gh");
        assert!(g.waiting().is_none() && g.waits().is_empty());
        g.observe(seen_of(403, Bucket::Core, 0, 1800));
        let (a, b, c) = (g.get("/repos/o/a/actions/runs"), g.send("POST", "/repos/o/a/issues", &serde_json::json!({})), g.delete_runner("o/a", 7));
        for e in [a.err().unwrap(), b.err().unwrap(), c.err().unwrap()] {
            assert!(Gh::is_limit_wait(&e), "{e}");
        }
        assert_eq!(g.calls.load(Ordering::Relaxed), 0, "nothing was sent");
        assert!(g.jit("o/a", "r", &[], 1).err().unwrap().transient);
        let why = g.waiting().expect("the overview says why jobs wait");
        assert!(why.contains("REST requests is used up") && why.contains("by itself"), "{why}");
        assert!(g.gate("/graphql").is_ok() && g.gate("/search/code?q=x").is_ok(), "GraphQL and search are other allowances");
        assert_eq!(g.remaining(), 0);
    }

    #[test]
    fn background_work_stops_at_the_reserve_and_jobs_go_on() {
        let g = Gh::for_program("t".into(), "gh");
        g.observe(seen_of(200, Bucket::Core, 800, 1800));
        assert!(g.gate("/repos/o/a/actions/runs").is_ok(), "the first kind goes on");
        assert!(g.waiting().is_none(), "no job waits");
        {
            let _bg = background();
            let e = g.gate("/repos/o/a/actions/runs").err().unwrap();
            assert!(Gh::is_limit_wait(&e), "{e}");
            assert!(g.gate("/graphql").is_ok(), "another allowance");
        }
        assert!(g.gate("/repos/o/a/actions/runs").is_ok(), "the scope ended with its guard");
        let waits = g.waits();
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert!(waits[0].contains("kept for starting jobs") && waits[0].contains("background work"), "{waits:?}");
    }

    #[test]
    fn a_secondary_limit_in_an_error_text_holds_requests_too() {
        let g = Gh::for_program("t".into(), "gh");
        g.observe(seen_of(200, Bucket::Core, 4000, 1800));
        g.note_text("/repos/o/a/issues", 403, "You have exceeded a secondary rate limit. Please wait a few minutes");
        assert!(g.waiting().unwrap().contains("fewer requests"));
        let g = Gh::for_program("t".into(), "gh");
        g.note_text("/repos/o/a/issues", 403, "Resource not accessible by integration");
        g.note_text("/repos/o/a/issues", 404, "abuse");
        assert!(g.waiting().is_none(), "a permission error is not a limit");
    }

    #[test]
    fn a_list_that_was_cut_is_kept_for_the_overview_until_it_reads_to_its_end_again() {
        let g = Gh::for_program("t".into(), "gh");
        g.cut("runs queued of o/a", Some(&Cut::Capped { got: 1000, total: 5000 }));
        g.cut("runs queued of o/a", Some(&Cut::Capped { got: 1000, total: 5000 }));
        assert_eq!(g.cuts().len(), 1);
        assert!(g.cuts()["runs queued of o/a"].contains("1000 of its 5000"));
        g.cut("runs queued of o/a", None);
        assert!(g.cuts().is_empty());
    }

    const UPDATED: &str = "2026-12-15T00:00:00Z";

    fn updated() -> u64 {
        parse_iso(UPDATED).unwrap()
    }

    #[test]
    fn unknown_run_is_fetched() {
        assert!(needs_fetch(None, &run_of(1, UPDATED), "s", 100, 60));
    }

    #[test]
    fn a_run_is_asked_about_again_only_when_its_record_changed_or_a_minute_passed() {
        let u = updated();
        let (run, e) = (run_of(0, UPDATED), entry("s", u + 10, 0));
        assert!(!needs_fetch(Some(&e), &run, "s", u + 69, 60));
        assert!(needs_fetch(Some(&e), &run, "s", u + 70, 60), "the backstop for a run that is not completed is a minute, not ten");
        assert!(needs_fetch(Some(&e), &run, "t", u + 11, 60), "a changed record");
        // Some runs wait up to half as long again, so that those read together are not due together.
        let later = run_of(30, UPDATED);
        assert!(!needs_fetch(Some(&e), &later, "s", u + 99, 60) && needs_fetch(Some(&e), &later, "s", u + 100, 60));
        // A run with a job waiting was once asked about at every poll, changed or not.
        assert!(!needs_fetch(Some(&entry("s", u + 10, 3)), &run, "s", u + 10, 60), "waiting jobs of an unchanged run are not asked for again");
    }

    #[test]
    fn what_was_read_within_two_seconds_of_the_update_is_not_trusted_and_a_completed_run_is_not_asked_again() {
        let u = updated();
        let run = run_of(0, UPDATED);
        // `updated_at` has a resolution of one second: a job that queued in that second after the read leaves it as it was.
        assert!(needs_fetch(Some(&entry("s", u, 0)), &run, "s", u + 1, 60), "read in the second of the update");
        assert!(needs_fetch(Some(&entry("s", u + 1, 0)), &run, "s", u + 2, 60), "one second after it");
        assert!(!needs_fetch(Some(&entry("s", u + 2, 0)), &run, "s", u + 3, 60), "two seconds after it: trusted");
        // A local clock minutes behind GitHub's does not make every poll ask again.
        assert!(!needs_fetch(Some(&entry("s", u - 300, 0)), &run, "s", u - 299, 60));
        assert!(needs_fetch(Some(&entry("s", u - 5, 0)), &run, "s", u - 4, 60), "a clock a few seconds behind is a recent update");
        // A completed run does not change again: read and trusted, it is not asked for however long ago.
        let mut done = run_of(0, UPDATED);
        done.status = "completed".into();
        assert!(!needs_fetch(Some(&entry("s", u + 10, 0)), &done, "s", u + 1_000_000, 60));
        assert!(needs_fetch(Some(&entry("s", u + 1, 0)), &done, "s", u + 1_000_000, 60), "unless it was read too close to its last update");
        assert!(needs_fetch(Some(&entry("s", u + 10, 0)), &done, "t", u + 11, 60), "or its record changed");
    }

    fn run_of(id: u64, updated: &str) -> Run {
        Run {
                    id,
                    head_repository: Some(RepoRef { full_name: "o/a".into() }),
                    repository: RepoRef { full_name: "o/a".into() },
                    event: "push".into(),
                    path: String::new(),
                    updated_at: updated.into(),
                    run_attempt: 1,
                    run_number: id,
                    workflow_id: id,
                    pull_requests: Vec::new(),
                    status: "queued".into(),
                    head_branch: None,
                    head_sha: String::new(),
                }
    }

    #[test]
    fn five_hundred_queued_runs_that_did_not_change_cost_the_lists_and_no_job_request() {
        let g = Gh::for_program("t".into(), "gh");
        let cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let fetch = |run: &Run| -> Result<(Vec<QueuedJob>, Vec<String>), String> {
                    let id = run.id;
                    asked.fetch_add(1, Ordering::Relaxed);
                    let job = QueuedJob { repo: "o/a".into(), job_id: id, name: "t".into(), labels: vec!["self-hosted".into()], queued_at: 0, outside: false, urgent: false, size_key: String::new() };
                    Ok((vec![job], vec![format!("/runs/{id}/jobs")]))
                };
        let runs = || (1..=500).map(|i| run_of(i, UPDATED)).collect::<Vec<_>>();
        let t0 = updated() + 100;
        assert_eq!(g.demand_of(&cfg, "o/a", runs(), &fetch, t0).unwrap().len(), 500);
        assert_eq!(asked.load(Ordering::Relaxed), 500, "each run is read once, when it is first seen");
        for k in 1..=3 {
            assert_eq!(g.demand_of(&cfg, "o/a", runs(), &fetch, t0 + 3 * k).unwrap().len(), 500, "and the demand is the same");
        }
        assert_eq!(asked.load(Ordering::Relaxed), 500, "polls of runs that did not change ask for no job");
        // One run changes: that one is read again, no other.
        let mut changed = runs();
        changed[41].updated_at = "2026-12-15T00:01:40Z".into();
        g.demand_of(&cfg, "o/a", changed, &fetch, t0 + 12).unwrap();
        assert_eq!(asked.load(Ordering::Relaxed), 501);
    }

    #[test]
    fn five_hundred_queued_runs_that_did_not_change_cost_at_most_five_hundred_job_requests_a_minute_spread_over_the_polls() {
        let g = Gh::for_program("t".into(), "gh");
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.host.jobs_refresh_secs = 60;
        let at: std::sync::Mutex<Vec<u64>> = Default::default();
        let now = std::sync::atomic::AtomicU64::new(0);
        let fetch = |run: &Run| -> Result<(Vec<QueuedJob>, Vec<String>), String> {
                    let id = run.id;
                    at.lock().unwrap().push(now.load(Ordering::Relaxed));
                    let job = QueuedJob { repo: "o/a".into(), job_id: id, name: "t".into(), labels: vec!["self-hosted".into()], queued_at: 0, outside: false, urgent: false, size_key: String::new() };
                    Ok((vec![job], vec![format!("/runs/{id}/jobs")]))
                };
        let defaults: toml::Table = crate::config::DEFAULTS.parse().unwrap();
        assert_eq!(defaults["host"]["jobs_refresh_secs"].as_integer(), Some(60), "the published default of the backstop is a minute");
        let t0 = updated() + 100;
        // A poll every 3 seconds (poll_active_ms) for ten minutes, 500 queued runs that never change.
        let mut per_poll = Vec::new();
        for k in 0..200u64 {
            now.store(t0 + 3 * k, Ordering::Relaxed);
            let before = at.lock().unwrap().len();
            let runs: Vec<Run> = (1..=500).map(|i| run_of(i, UPDATED)).collect();
            assert_eq!(g.demand_of(&cfg, "o/a", runs, &fetch, t0 + 3 * k).unwrap().len(), 500, "the demand is always the same");
            per_poll.push(at.lock().unwrap().len() - before);
        }
        assert_eq!(per_poll[0], 500, "each run is read once when first seen");
        let asked = at.lock().unwrap().clone();
        for minute in 0..10u64 {
            let n = asked.iter().filter(|&&t| t >= t0 + minute * 60 && t < t0 + (minute + 1) * 60).count();
            assert!(n <= 500, "minute {minute}: {n} job requests");
        }
        assert!(per_poll[1..].iter().all(|&n| n <= 150), "spread over the polls, not all in one: {:?}", per_poll.iter().max());
        assert!(asked.len() > 2500, "the backstop does read them again: {} requests in ten minutes", asked.len());
        assert!(asked.len() <= 500 * 11, "{} requests in ten minutes", asked.len());
    }

    #[test]
    fn prune_drops_dead_runs_and_their_etags() {
        let g = Gh::for_program("t".into(), "gh");
        g.runs.lock().unwrap_or_else(|e| e.into_inner()).insert(1, entry("a", 0, 0));
        g.runs.lock().unwrap_or_else(|e| e.into_inner()).insert(2, entry("b", 0, 0));
        g.cache.lock().unwrap_or_else(|e| e.into_inner()).put("/pa", entry_of("e", 0));
        g.cache.lock().unwrap_or_else(|e| e.into_inner()).put("/pb", entry_of("e", 0));
        g.prune("o/a", &HashSet::from([2]));
        assert!(!g.runs.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&1));
        assert!(g.runs.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&2));
        assert!(!g.cache.lock().unwrap_or_else(|e| e.into_inner()).contains("/pa"));
        assert!(g.cache.lock().unwrap_or_else(|e| e.into_inner()).contains("/pb"));
    }

    #[test]
    fn prune_leaves_other_repos_alone() {
        let g = Gh::for_program("t".into(), "gh");
        let mut e = entry("a", 0, 0);
        e.repo = "o/other".into();
        g.runs.lock().unwrap_or_else(|e| e.into_inner()).insert(1, e);
        g.prune("o/a", &HashSet::new());
        assert!(g.runs.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&1));
    }

    fn pr_run(id: u64, wf: u64, n: u64, pr: Option<u64>, _branch: &str, event: &str) -> Run {
        Run {
                    id,
                    head_repository: None,
                    repository: RepoRef { full_name: "o/a".into() },
                    event: event.into(),
                    path: String::new(),
                    updated_at: String::new(),
                    run_attempt: 1,
                    run_number: n,
                    workflow_id: wf,
                    pull_requests: pr.map(|number| PrRef { number }).into_iter().collect(),
                    status: String::new(),
                    head_branch: None,
                    head_sha: String::new(),
                }
    }

    #[test]
    fn older_pr_run_is_obsolete() {
        let runs = [pr_run(1, 7, 10, Some(5), "b", "pull_request"), pr_run(2, 7, 11, Some(5), "b", "pull_request"), pr_run(3, 7, 9, Some(5), "b", "pull_request")];
        assert_eq!(obsolete(&runs), HashSet::from([1, 3]));
    }

    #[test]
    fn different_prs_and_workflows_do_not_obsolete_each_other() {
        let runs = [pr_run(1, 7, 10, Some(5), "b", "pull_request"), pr_run(2, 7, 11, Some(6), "b2", "pull_request"), pr_run(3, 8, 12, Some(5), "b", "pull_request")];
        assert!(obsolete(&runs).is_empty());
    }

    #[test]
    fn run_of_closed_pr_is_obsolete() {
        let runs = [pr_run(1, 7, 10, None, "b", "pull_request"), pr_run(2, 7, 11, Some(6), "c", "pull_request"), pr_run(3, 7, 12, None, "d", "pull_request_target")];
        assert_eq!(obsolete(&runs), HashSet::from([1, 3]));
    }

    #[test]
    fn push_schedule_and_dispatch_runs_are_never_obsolete() {
        let runs = [pr_run(1, 7, 10, None, "m", "push"), pr_run(2, 7, 11, None, "m", "push"), pr_run(3, 7, 12, None, "m", "workflow_dispatch"), pr_run(4, 7, 13, None, "m", "schedule"), pr_run(5, 7, 14, None, "m", "merge_group")];
        assert!(obsolete(&runs).is_empty());
    }

    #[test]
    fn open_pr_runs_without_ids_are_kept() {
        let runs = [pr_run(1, 0, 10, Some(5), "b", "pull_request"), pr_run(2, 0, 11, Some(5), "b", "pull_request"), pr_run(3, 7, 0, Some(5), "b", "pull_request"), pr_run(4, 7, 0, Some(5), "b", "pull_request")];
        assert!(obsolete(&runs).is_empty());
    }

    #[test]
    fn runs_page_parses_pr_fields() {
        let j = r#"{"total_count":2,"workflow_runs":[{"id":5,"event":"pull_request","run_number":4,"workflow_id":9,"head_branch":"x","pull_requests":[{"id":1,"number":42,"url":"u"}],"repository":{"full_name":"o/a"}}]}"#;
        let p: RunsPage = serde_json::from_str(j).unwrap();
        assert_eq!((p.total_count, p.workflow_runs[0].run_number, p.workflow_runs[0].workflow_id), (2, 4, 9));
        assert_eq!(p.workflow_runs[0].pull_requests[0].number, 42);
    }

    #[test]
    fn runs_page_parses_null_head_and_unknown_fields() {
        let j = r#"{"total_count":1,"workflow_runs":[{"id":5,"event":"pull_request","updated_at":"2026-12-14T00:00:00Z","run_attempt":2,"head_repository":null,"repository":{"full_name":"o/a"},"extra":1}]}"#;
        let p: RunsPage = serde_json::from_str(j).unwrap();
        assert_eq!(p.workflow_runs[0].event, "pull_request");
        assert!(p.workflow_runs[0].head_repository.is_none());
        assert_eq!(p.workflow_runs[0].run_attempt, 2);
    }

    #[test]
    fn jobs_page_parses_queued_job() {
        let j = r#"{"total_count":1,"jobs":[{"id":9,"name":"gate","status":"queued","labels":["self-hosted","alpha"],"created_at":"2026-12-14T00:00:00Z","runner_id":0,"steps":[]}]}"#;
        let p: JobsPage = serde_json::from_str(j).unwrap();
        assert_eq!(p.jobs[0].labels, vec!["self-hosted", "alpha"]);
        assert_eq!(p.jobs[0].status, "queued");
    }

    #[test]
    fn jit_response_parses() {
        let j = r#"{"runner":{"id":7,"name":"x","labels":[]},"encoded_jit_config":"abc"}"#;
        let p: JitResp = serde_json::from_str(j).unwrap();
        assert_eq!((p.runner.id, p.encoded_jit_config.as_str()), (7, "abc"));
    }
}
