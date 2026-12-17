//! Filling the facts of one pull request for the requirements, from what GitHub says: the one
//! place that does. Only what the settings in use read is fetched (`Needs`), and what could not be
//! read is marked `unread` on the facts so a requirement on it waits and says so instead of being
//! quietly false. Everything is read through the `Api` trait, so the whole of it is tested on a
//! fake GitHub.
//!
//! Facts are split by what moves them, and each part has the memory it deserves:
//! - the pull request itself (title, body, labels, base, files, the reviews as submitted): kept for
//!   its head and its `updated_at` (`FactsMemo`, also on disk);
//! - the checks of its head: never by `updated_at`; read again on a timer that is short while
//!   something runs or is missing and backs off while nothing changes (`ChecksMemo`);
//! - who a person is (may write, member of a team): its own memory of ten minutes shared by all
//!   pull requests (`People`), never copied into a pull request's part;
//! - landing reads everything fresh (`Mode::fresh`).
use super::wire::Path;
use super::Reader;
use crate::rules::Needs;
use crate::rules::facts::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// What the caller already knows about the pull request.
pub struct Known<'a> {
    pub number: u64,
    pub head_sha: &'a str,
    /// When GitHub last changed the pull request (from the listing that named it); empty: not known.
    pub updated_at: &'a str,
}

/// How a read is made: `fresh` ignores every memory (landing: every fact is read as of now, a
/// conditional request that is answered "not modified" is an answer from now); `front` says the
/// pull request is in the front window (the ones the next batches can take): its checks are read
/// on their timer and an unmet one soon; further back they are read when the head is new or has
/// changed and then when it comes into the window.
#[derive(Clone, Copy, Default)]
pub struct Mode {
    pub fresh: bool,
    pub front: bool,
}

/// What a scope can ask of each of these pull requests: its labels, author and base branch, the
/// fields of `Labelled` in the pass's one listing, so it costs no request of its own. A pull
/// request absent from this listing may be known to the stack walk. The caller
/// joins those rows before judging scopes. No listing order is assumed.
pub fn facts_in(listing: &[crate::core::Labelled], prs: &[crate::core::Pr]) -> std::collections::BTreeMap<u64, Facts> {
    let asked: std::collections::HashSet<u64> = prs.iter().map(|p| p.number).collect();
    listing.iter().filter(|l| asked.contains(&l.number)).map(|l| (l.number, Facts { base: l.base.clone(), author: l.author.clone(), labels: l.labels.clone(), ..Default::default() })).collect()
}

/// The reads of GitHub that facts need.
pub trait Api {
    fn get(&mut self, path: &Path) -> Result<Value, String>;
    fn repo(&self) -> String;
    fn base(&self) -> String;
    fn now(&self) -> i64;
    /// Whether the pass may still look at a pull request it has not seen before: the first look
    /// at many is spread over passes.
    fn allow_new_look(&mut self) -> bool {
        true
    }
    /// GitHub said "too many requests" lately: nothing is asked until it is over.
    fn limited(&self) -> bool {
        false
    }
    /// Requests made so far, and a look's requests taken out of the process's budget.
    fn calls(&self) -> u64 {
        0
    }
    fn spend(&mut self, _requests: u64) {}
}

impl Api for Reader {
    fn get(&mut self, path: &Path) -> Result<Value, String> {
        Reader::get(self, path)
    }
    fn repo(&self) -> String {
        self.names.repo.clone()
    }
    fn base(&self) -> String {
        self.names.base.clone()
    }
    fn now(&self) -> i64 {
        crate::now() as i64
    }
    fn allow_new_look(&mut self) -> bool {
        super::budget::may_look()
    }
    fn limited(&self) -> bool {
        self.waiting_words().is_some()
    }
    fn calls(&self) -> u64 {
        self.calls
    }
    fn spend(&mut self, requests: u64) {
        super::budget::spend(requests);
    }
}

/// The state of one check run.
pub fn run_status(status: &str, conclusion: &str) -> CheckState {
    if status != "completed" {
        return CheckState::Pending;
    }
    match conclusion {
        "success" => CheckState::Success,
        "skipped" => CheckState::Skipped,
        "neutral" => CheckState::Neutral,
        "cancelled" => CheckState::Cancelled,
        "timed_out" => CheckState::TimedOut,
        "stale" => CheckState::Stale,
        _ => CheckState::Failure,
    }
}

/// Check runs and commit statuses as checks. Each conclusion that is not a success is its own
/// state (skipped, neutral, cancelled, timed out, stale), so a requirement says which one it met.
pub fn checks_from(runs: &[Value], statuses: &[Value]) -> Vec<Check> {
    let mut out: Vec<Check> = runs
        .iter()
        .filter_map(|r| Some(Check { name: r["name"].as_str()?.to_string(), state: run_status(r["status"].as_str().unwrap_or(""), r["conclusion"].as_str().unwrap_or("")), app_id: r["app"]["id"].as_u64() }))
        .collect();
    for s in statuses {
        let Some(name) = s["context"].as_str() else { continue };
        let state = match s["state"].as_str().unwrap_or("") {
            "success" => CheckState::Success,
            "pending" => CheckState::Pending,
            _ => CheckState::Failure,
        };
        out.push(Check { name: name.to_string(), state, app_id: None });
    }
    out
}

/// The paths a pull request changed; a rename counts as the old path and the new one.
pub fn files_from(list: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for x in list {
        if let Some(p) = x["filename"].as_str() {
            out.push(p.to_string());
        }
        if let Some(p) = x["previous_filename"].as_str() {
            out.push(p.to_string());
        }
    }
    out
}

/// GitHub lists at most this many files of a pull request, however many it changes.
pub const FILES_LISTED_AT_MOST: usize = 3000;

/// Each reviewer's latest word. A dismissed review counts for nothing; an approval counts as
/// given on the current head only when its commit is the head.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reviews {
    pub approved: Vec<String>,
    pub approved_stale: Vec<String>,
    pub changes_requested: Vec<String>,
}

pub fn reviews_from(list: &[Value], head: &str) -> Reviews {
    let mut last: Vec<(String, String, bool)> = Vec::new();
    for r in list {
        let (Some(who), Some(state)) = (r["user"]["login"].as_str(), r["state"].as_str()) else { continue };
        if matches!(state, "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED") {
            last.retain(|l| l.0 != who);
            last.push((who.to_string(), state.to_string(), r["commit_id"].as_str() == Some(head)));
        }
    }
    let by = |s: &str, current: Option<bool>| last.iter().filter(|l| l.1 == s && current.is_none_or(|c| l.2 == c)).map(|l| l.0.clone()).collect::<Vec<_>>();
    Reviews { approved: by("APPROVED", Some(true)), approved_stale: by("APPROVED", Some(false)), changes_requested: by("CHANGES_REQUESTED", None) }
}

/// Whether GitHub's answer about a person's permission says they may write: the permission
/// itself is read, whatever the role is called (a custom role has its own name).
pub fn can_write(v: &Value) -> Option<bool> {
    let p = &v["user"]["permissions"];
    if p.is_object() {
        return Some(["push", "maintain", "admin"].iter().any(|k| p[*k].as_bool() == Some(true)));
    }
    v["permission"].as_str().map(|s| matches!(s, "admin" | "write" | "maintain"))
}

/// The most pages of one kind of list: GitHub lists at most 3000 files, so a list longer than
/// this is not one it would give.
pub const FILE_PAGES: u32 = 31;
pub const REVIEW_PAGES: u32 = 30;
/// GitHub lists at most 250 commits of a pull request, 100 to a page.
pub const COMMIT_PAGES: u32 = 3;
pub const MEMBER_PAGES: u32 = 100;

/// Every page of a list, 100 entries a page, up to `max_pages`. A repeated page
/// or a list longer than the ceiling is an error for that read
/// alone. `key`: where the list is in the answer (empty: the answer is the list).
pub fn list_all(api: &mut dyn Api, path: &Path, key: &str, max_pages: u32) -> Result<Vec<Value>, String> {
    let mut all: Vec<Value> = Vec::new();
    use super::paging::{walk, Cut, Step};
    enum Error { Read(String), Cut(Cut) }
    walk(max_pages, |n| {
        let mut v = api.get(&path.clone().query("per_page", "100").query_num("page", u64::from(n))).map_err(Error::Read)?;
        let total = v.get("total_count").and_then(Value::as_u64);
        let page = if key.is_empty() { Some(v) } else { v.get_mut(key).map(Value::take) };
        let Some(Value::Array(list)) = page else {
            return Err(Error::Read(format!("{path}: missing list {key}")));
        };
        let read = (all.len() + list.len()) as u64;
        let done = total.map_or(list.len() < 100, |count| read >= count);
        let step = Step::page(&list, done.then_some(()));
        all.extend(list);
        Ok(step)
    }, Error::Cut).map_err(|e| match e {
        Error::Read(why) => why,
        Error::Cut(cut) => cut.why(path.as_str(), || {
            let fix = match key {
                "check_runs" | "statuses" | "workflow_runs" => super::runs::RUN_LIST_FIX,
                _ => "reduce the number of entries and retry",
            };
            format!("read {} entries of {path}, the ceiling of this read | {fix}", all.len())
        }),
    })?;
    Ok(all)
}

/// What is known of a pull request itself, apart from checks and people: kept for its head and
/// its `updated_at`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub title: String,
    /// The description is not written to disk (it is the one private text of a pull request kept
    /// here): a part read back from disk has `body_pending` and the description is read again once.
    #[serde(skip)]
    pub body: String,
    #[serde(skip, default = "yes")]
    pub body_pending: bool,
    pub base: String,
    pub author: String,
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
    pub labels: Vec<String>,
    pub from_fork: bool,
    #[serde(default)]
    pub head: String,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub milestone: String,
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default)]
    pub review_requested: Vec<String>,
    /// Counted by GitHub; only read into a part that is kept for `Needs::size` (an older record has none).
    #[serde(default)]
    pub changed_files: u64,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    /// The first line of each commit and how many there are; only read for `Needs::commits`.
    #[serde(default)]
    pub commit_subjects: Vec<String>,
    #[serde(default)]
    pub commit_people: Vec<crate::core::facts::CommitPeople>,
    #[serde(default)]
    pub commits_total: u64,
    pub files: Vec<String>,
    pub files_truncated: bool,
    pub reviews: Reviews,
    /// What could not be read (`pull`, `files`, `reviews`): such a part is never kept.
    pub unread: std::collections::BTreeSet<String>,
}

fn yes() -> bool {
    true
}

/// The git author and committer of one commit of the commit list (the names in the commit, not the logins).
fn commit_people(c: &Value) -> crate::core::facts::CommitPeople {
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    crate::core::facts::CommitPeople { author: s(&c["commit"]["author"]["name"]), author_email: s(&c["commit"]["author"]["email"]), committer: s(&c["commit"]["committer"]["name"]), committer_email: s(&c["commit"]["committer"]["email"]) }
}

/// The pull request's own part, read from GitHub.
pub fn read_part(api: &mut dyn Api, k: &Known, needs: &Needs) -> Part {
    let repo = api.repo();
    let mut p = Part { base: api.base(), ..Part::default() };
    let v = match api.get(&Path::repo(&repo).then("/pulls").num(k.number)) {
        Ok(v) => v,
        Err(_) => {
            // Nothing about it is known: every requirement that reads anything waits.
            p.unread.extend(["pull", "files", "reviews", "checks", "author"].map(String::from));
            return p;
        }
    };
    let s = |p: &Value| p.as_str().unwrap_or("").to_string();
    p.title = s(&v["title"]);
    p.body = s(&v["body"]);
    p.base = s(&v["base"]["ref"]);
    p.author = s(&v["user"]["login"]);
    p.created_at = v["created_at"].as_str().and_then(parse_time);
    p.updated_at = v["updated_at"].as_str().and_then(parse_time);
    p.labels = v["labels"].as_array().map(|l| l.iter().filter_map(|x| x["name"].as_str().map(str::to_string)).collect()).unwrap_or_default();
    p.from_fork = v["head"]["repo"]["full_name"].as_str() != v["base"]["repo"]["full_name"].as_str() || v["head"]["repo"].is_null();
    p.head = s(&v["head"]["ref"]);
    p.locked = v["locked"].as_bool().unwrap_or(false);
    p.milestone = s(&v["milestone"]["title"]);
    p.assignees = v["assignees"].as_array().map(|l| l.iter().filter_map(|x| x["login"].as_str().map(str::to_string)).collect()).unwrap_or_default();
    p.review_requested = v["requested_reviewers"].as_array().into_iter().flatten().filter_map(|x| x["login"].as_str().map(str::to_string)).chain(v["requested_teams"].as_array().into_iter().flatten().filter_map(|x| x["slug"].as_str().map(|t| format!("@{}/{t}", repo.split('/').next().unwrap_or(""))))).collect();
    (p.changed_files, p.additions, p.deletions) = (v["changed_files"].as_u64().unwrap_or(0), v["additions"].as_u64().unwrap_or(0), v["deletions"].as_u64().unwrap_or(0));
    if needs.files {
        match list_all(api, &Path::repo(&repo).then("/pulls").num(k.number).then("/files"), "", FILE_PAGES) {
            Ok(l) => {
                p.files_truncated = l.len() >= FILES_LISTED_AT_MOST || v["changed_files"].as_u64().is_some_and(|n| n as usize > l.len());
                p.files = files_from(&l);
            }
            Err(_) => {
                p.unread.insert("files".into());
            }
        }
    }
    if needs.commits {
        p.commits_total = v["commits"].as_u64().unwrap_or(0);
        match list_all(api, &Path::repo(&repo).then("/pulls").num(k.number).then("/commits"), "", COMMIT_PAGES) {
            Ok(l) => {
                p.commit_subjects = l.iter().map(|c| c["commit"]["message"].as_str().unwrap_or("").lines().next().unwrap_or("").to_string()).collect();
                p.commit_people = l.iter().map(commit_people).collect();
            }
            Err(_) => {
                p.unread.insert("commits".into());
            }
        }
    }
    if needs.reviews {
        match list_all(api, &Path::repo(&repo).then("/pulls").num(k.number).then("/reviews"), "", REVIEW_PAGES) {
            Ok(l) => p.reviews = reviews_from(&l, k.head_sha),
            Err(_) => {
                p.unread.insert("reviews".into());
            }
        }
    }
    p
}

/// How long a good read of a person is kept, and how many bad reads of a team in a row make the
/// answer "the token cannot read it".
pub const PEOPLE_TTL_SECS: i64 = 600;
pub const TEAM_TRIES: u32 = 5;

struct TeamEntry {
    members: Vec<String>,
    read_at: Option<i64>,
    fails: u32,
    retry_at: i64,
}

/// Who a person is: whether they may write, and the members of a team. Shared by all pull
/// requests, kept ten minutes, never part of a pull request's memory. Only a good read is kept as
/// an answer; a bad read of a team is retried with a growing wait (a minute, doubling, at most an
/// hour) and until then the team is unknown without asking again.
#[derive(Default)]
pub struct People {
    teams: HashMap<String, TeamEntry>,
    writes: HashMap<String, (bool, i64)>,
}

pub type TeamMemo = People;

impl People {
    /// Whether the person may write to the repository; None when GitHub could not say. A person it
    /// does not know is not a collaborator.
    pub fn may_write(&mut self, api: &mut dyn Api, who: &str, fresh: bool) -> Option<bool> {
        let now = api.now();
        if let Some((w, at)) = self.writes.get(who) {
            if !fresh && now - at < PEOPLE_TTL_SECS {
                return Some(*w);
            }
        }
        let r = match api.get(&Path::repo(&api.repo()).then("/collaborators").seg(who).then("/permission")) {
            Ok(v) => can_write(&v),
            Err(e) if e.contains(": 404 ") => Some(false),
            Err(_) => None,
        };
        if let Some(w) = r {
            self.writes.insert(who.to_string(), (w, now));
        }
        r
    }

    /// The members, or Err(denied): unknown, and whether it has failed so often that the token is
    /// taken not to be allowed to read it.
    pub fn members(&mut self, api: &mut dyn Api, team: &str, fresh: bool) -> Result<Vec<String>, bool> {
        let now = api.now();
        let e = self.teams.entry(team.to_string()).or_insert(TeamEntry { members: Vec::new(), read_at: None, fails: 0, retry_at: 0 });
        if !fresh && e.read_at.is_some_and(|t| now - t < PEOPLE_TTL_SECS) {
            return Ok(e.members.clone());
        }
        if !fresh && e.fails > 0 && now < e.retry_at {
            return Err(e.fails >= TEAM_TRIES);
        }
        match team_members(api, team) {
            Some(m) => {
                *e = TeamEntry { members: m.clone(), read_at: Some(now), fails: 0, retry_at: 0 };
                Ok(m)
            }
            None => {
                e.fails += 1;
                e.read_at = None;
                e.members.clear();
                e.retry_at = now + (60i64 << e.fails.min(6)).min(3600);
                Err(e.fails >= TEAM_TRIES)
            }
        }
    }
}

/// The members of `@org/team`.
fn team_members(api: &mut dyn Api, team: &str) -> Option<Vec<String>> {
    let (org, slug) = team.trim_start_matches('@').split_once('/')?;
    let l = list_all(api, &Path::org(&org).then("/teams").seg(&slug).then("/members"), "", MEMBER_PAGES).ok()?;
    Some(l.iter().filter_map(|m| m["login"].as_str().map(str::to_string)).collect())
}

/// The facts from the pull request's part and what people are now. Only reviewers who may write
/// count; one whose permission cannot be read makes the reviews unknown (a "changes requested" is
/// never dropped by a failed read).
pub fn assemble(api: &mut dyn Api, people: &mut People, part: &Part, needs: &Needs, fresh: bool) -> Facts {
    let mut f = Facts {
        number: 0,
        title: part.title.clone(),
        body: part.body.clone(),
        base: part.base.clone(),
        author: part.author.clone(),
        created_at: part.created_at,
        updated_at: part.updated_at,
        labels: part.labels.clone(),
        from_fork: part.from_fork,
        head: part.head.clone(),
        locked: part.locked,
        milestone: part.milestone.clone(),
        assignees: part.assignees.clone(),
        review_requested: part.review_requested.clone(),
        changed_files: part.changed_files,
        additions: part.additions,
        deletions: part.deletions,
        commit_subjects: part.commit_subjects.clone(),
        commit_people: part.commit_people.clone(),
        commits_total: part.commits_total,
        files: part.files.clone(),
        files_truncated: part.files_truncated,
        unread: part.unread.clone(),
        now: api.now(),
        ..Facts::default()
    };
    if needs.reviews && !f.unread.contains("reviews") && !f.unread.contains("pull") {
        let mut keep = |names: &[String]| -> Option<Vec<String>> {
            let mut out = Vec::new();
            for n in names {
                if people.may_write(api, n, fresh)? {
                    out.push(n.clone());
                }
            }
            Some(out)
        };
        match (keep(&part.reviews.approved), keep(&part.reviews.approved_stale), keep(&part.reviews.changes_requested)) {
            (Some(a), Some(s), Some(c)) => (f.approved_by, f.approved_stale, f.changes_requested_by) = (a, s, c),
            _ => {
                f.unread.insert("reviews".into());
            }
        }
    }
    if needs.author && !f.unread.contains("pull") {
        match people.may_write(api, &part.author, fresh) {
            Some(w) => f.author_can_write = Some(w),
            None => {
                f.unread.insert("author".into());
            }
        }
    }
    for team in &needs.teams {
        match people.members(api, team, fresh) {
            Ok(m) => {
                f.teams.insert(team.clone(), m);
            }
            Err(denied) => {
                f.unread.insert(format!("team:{team}"));
                if denied {
                    f.unread.insert("team-denied".into());
                }
            }
        }
    }
    f
}

/// The checks of a commit: check runs and commit statuses, every page of both.
pub(super) fn read_checks(api: &mut dyn Api, sha: &str) -> Result<Vec<Check>, String> {
    let commit = Path::repo(&api.repo()).then("/commits").seg(sha);
    let runs = list_all(api, &commit.clone().then("/check-runs"), "check_runs", super::runs::PAGE_LIMIT)?;
    let statuses = list_all(api, &commit.then("/status"), "statuses", super::runs::PAGE_LIMIT)?;
    Ok(checks_from(&runs, &statuses))
}

pub fn fill_checks(api: &mut dyn Api, f: &mut Facts, sha: &str) {
    match read_checks(api, sha) {
        Ok(checks) => f.checks = checks,
        Err(why) => {
            f.unread.insert(format!("checks: {why}"));
            f.unread.insert("checks".into());
        }
    }
}

/// The file is written at most this often (seconds): a changed memory is at worst re-read once.
pub const MEMO_SAVE_SECS: u64 = 300;

/// What the pull requests' part may weigh (in memory and on disk).
pub const MEMO_BYTES: usize = 8 << 20;

fn weigh(p: &Part) -> usize {
    256 + p.title.len() + p.body.len() + p.commit_subjects.iter().map(|x| x.len() + 24).sum::<usize>() + p.commit_people.iter().map(|x| x.author.len() + x.author_email.len() + x.committer.len() + x.committer_email.len() + 32).sum::<usize>() + p.files.iter().map(|x| x.len() + 24).sum::<usize>() + p.labels.iter().map(String::len).sum::<usize>()
}

#[derive(Serialize, Deserialize)]
struct MemoEntry {
    head: String,
    updated: String,
    needs: Needs,
    part: Part,
    bytes: usize,
    seen: u64,
}

/// The pull request's own part, for its head and its `updated_at`. Bounded by an estimate of
/// bytes (files and descriptions are the big part), the least recently seen go first; kept on
/// disk (`save`/`load`) so a restart does not look at everything again.
#[derive(Default, Serialize, Deserialize)]
pub struct FactsMemo {
    map: HashMap<u64, MemoEntry>,
    bytes: usize,
    tick: u64,
    #[serde(skip)]
    pub dirty: bool,
}

impl FactsMemo {
    fn get(&mut self, n: u64, head: &str, updated: &str, needs: &Needs) -> Option<Part> {
        self.tick += 1;
        let t = self.tick;
        let e = self.map.get_mut(&n).filter(|e| e.head == head && e.updated == updated && e.needs == *needs && e.part.commit_people.len() == e.part.commit_subjects.len())?;
        e.seen = t;
        Some(e.part.clone())
    }

    fn put(&mut self, n: u64, head: &str, updated: &str, needs: &Needs, part: &Part) {
        self.tick += 1;
        let bytes = weigh(part);
        if let Some(old) = self.map.insert(n, MemoEntry { head: head.into(), updated: updated.into(), needs: needs.clone(), part: part.clone(), bytes, seen: self.tick }) {
            self.bytes -= old.bytes;
        }
        self.bytes += bytes;
        self.dirty = true;
        while self.bytes > MEMO_BYTES {
            let Some(oldest) = self.map.iter().min_by_key(|(_, e)| e.seen).map(|(k, _)| *k) else { break };
            self.bytes -= self.map.remove(&oldest).map_or(0, |e| e.bytes);
        }
    }

    /// Forget every pull request not in `keep` (the labelled ones and the ones judged this pass).
    pub fn keep_only(&mut self, keep: &HashSet<u64>) {
        let before = self.map.len();
        self.map.retain(|n, _| keep.contains(n));
        self.bytes = self.map.values().map(|e| e.bytes).sum();
        self.dirty |= self.map.len() != before;
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Written whole to a temporary file and renamed, so a crash leaves the old one.
    pub fn save(&mut self, path: &str) -> Result<(), String> {
        write_atomic(path, serde_json::to_string(self).map_err(|e| e.to_string())?.as_bytes())?;
        self.dirty = false;
        Ok(())
    }

    /// What `save` wrote, and what to say about it: nothing when there is no file yet; a file that
    /// cannot be read or is over the bound is an empty memory, said once by the caller.
    pub fn load(path: &str) -> (FactsMemo, Option<String>) {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (FactsMemo::default(), None),
            Err(e) => return (FactsMemo::default(), Some(format!("{path}: {e}: the queue looks at every pull request again"))),
        };
        let mut m: FactsMemo = match serde_json::from_str(&text) {
            Ok(m) => m,
            Err(e) => return (FactsMemo::default(), Some(format!("{path} is not readable ({e}): the queue looks at every pull request again; delete the file to stop this message"))),
        };
        m.bytes = m.map.values().map(|e| e.bytes).sum();
        if m.bytes > MEMO_BYTES {
            return (FactsMemo::default(), Some(format!("{path} is larger than the bound of {MEMO_BYTES} bytes: ignored")));
        }
        (m, None)
    }
}

/// A file written whole beside it and renamed over it: a crash leaves the old one or the new one.
fn write_atomic(path: &str, bytes: &[u8]) -> Result<(), String> {
    let tmp = format!("{path}.tmp");
    if let Some(dir) = std::path::Path::new(path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(&tmp, bytes).map_err(|e| format!("write {tmp}: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {tmp}: {e}"))
}

/// The file of one queue's facts in the state directory: `owner/name` and the base branch with
/// their separators encoded, so two queues never share a name (`a-b/c` and `a/b-c`).
pub fn memo_file(dir: &str, repo: &str, base: &str) -> String {
    let enc = |s: &str| s.replace('%', "%25").replace('/', "%2F").replace('\\', "%5C").replace(':', "%3A");
    format!("{dir}/facts/{}@{}.json", enc(repo), enc(base))
}

pub const CHECKS_FAST_SECS: i64 = 20;
pub const CHECKS_SLOW_SECS: i64 = 300;

struct CheckEntry {
    head: String,
    checks: Vec<Check>,
    interval: i64,
    next: i64,
    read_at: i64,
}

/// A few seconds by pull request number, so the reads of many pull requests do not all fall in
/// one pass.
pub fn stagger(number: u64, wait: i64) -> i64 {
    (number % (wait as u64 / 4 + 1)) as i64
}

/// The checks of each pull request's head. Never by `updated_at` (a check run changes nothing on
/// the pull request): read again when `next` has come. `next` is `CHECKS_FAST_SECS` away while a
/// check runs, a required one has not reported, or (at the front of the queue) a required one is
/// not green; otherwise the wait doubles each time nothing changed, up to `CHECKS_SLOW_SECS`.
#[derive(Default)]
pub struct ChecksMemo(HashMap<u64, CheckEntry>);

impl ChecksMemo {
    pub fn keep_only(&mut self, keep: &HashSet<u64>) {
        self.0.retain(|n, _| keep.contains(n));
    }
}

/// Whether the checks may still change soon: one runs, a required one has not appeared, or at the
/// front of the queue a required one is not green.
fn unsettled(checks: &[Check], needs: &Needs, front: bool) -> bool {
    checks.is_empty()
        || checks.iter().any(|c| c.state == CheckState::Pending)
        || needs.check_names.iter().any(|n| {
            let mine: Vec<&Check> = checks.iter().filter(|c| &c.name == n).collect();
            mine.is_empty() || (front && mine.iter().any(|c| c.state != CheckState::Success))
        })
}

/// The memories of one queue's reads.
#[derive(Default)]
pub struct Memos {
    pub parts: FactsMemo,
    pub checks: ChecksMemo,
    pub people: People,
}

impl Memos {
    pub fn keep_only(&mut self, keep: &HashSet<u64>) {
        self.parts.keep_only(keep);
        self.checks.keep_only(keep);
    }
}

/// Facts of a pull request nothing could be read for now: every requirement on them waits.
pub fn stub(number: u64, why: &str) -> Facts {
    let mut f = Facts { number, ..Facts::default() };
    f.unread.extend(["pull", "files", "reviews", "checks", "author"].map(String::from));
    f.unread.insert(why.to_string());
    f
}

/// The facts of one pull request. Nothing is read again that is known: the pull request's part
/// for its head and `updated_at`, the checks on their timer, people for ten minutes; `fresh`
/// reads all of it as of now. A pull request not looked at before waits ("budget") when the pass
/// has spent its share; a rate-limit answer stops the reads of the pass ("limit"). Neither is
/// kept as an answer.
pub fn facts_memoised(api: &mut dyn Api, memos: &mut Memos, k: &Known, needs: &Needs, mode: Mode) -> Facts {
    if api.limited() {
        return stub(k.number, "limit");
    }
    let calls0 = api.calls();
    let f = facts_read(api, memos, k, needs, mode);
    if !mode.fresh {
        let spent = api.calls().saturating_sub(calls0);
        api.spend(spent);
    }
    f
}

fn facts_read(api: &mut dyn Api, memos: &mut Memos, k: &Known, needs: &Needs, mode: Mode) -> Facts {
    let keyed = !k.updated_at.is_empty() && !mode.fresh;
    let part_needs = Needs { check_names: Default::default(), checks: false, ..needs.clone() };
    let part = match keyed.then(|| memos.parts.get(k.number, k.head_sha, k.updated_at, &part_needs)).flatten() {
        Some(mut p) => {
            if p.body_pending {
                // Read back from disk without its description: one read of the pull request gives it,
                // under the same budget as any first look (a restart is not one burst of reads).
                if !mode.fresh && !api.allow_new_look() {
                    return stub(k.number, "budget");
                }
                match api.get(&Path::repo(&api.repo()).then("/pulls").num(k.number)) {
                    Ok(v) => {
                        p.body = v["body"].as_str().unwrap_or("").to_string();
                        p.body_pending = false;
                        memos.parts.put(k.number, k.head_sha, k.updated_at, &part_needs, &p);
                    }
                    Err(_) => {
                        p.unread.insert("pull".into());
                    }
                }
            }
            p
        }
        None => {
            if !mode.fresh && !api.allow_new_look() {
                return stub(k.number, "budget");
            }
            let p = read_part(api, k, needs);
            if p.unread.is_empty() && !k.updated_at.is_empty() {
                memos.parts.put(k.number, k.head_sha, k.updated_at, &part_needs, &p);
            }
            p
        }
    };
    let mut f = assemble(api, &mut memos.people, &part, needs, mode.fresh);
    f.number = k.number;
    if api.limited() {
        f.unread.insert("limit".into());
    }
    if !needs.deployments.is_empty() {
        super::deployments::fill_deployments(api, &mut f, k.head_sha, &needs.deployments);
    }
    if needs.checks && !f.unread.contains("pull") {
        let now = api.now();
        let held = memos.checks.0.get(&k.number).filter(|e| e.head == k.head_sha && !mode.fresh);
        match held {
            // Not due, or far back in the queue where nothing judges them before they come near.
            Some(e) if now < e.next || !mode.front => {
                f.checks = e.checks.clone();
                if now >= e.next {
                    f.checks_at = Some(e.read_at);
                }
            }
            _ => {
                fill_checks(api, &mut f, k.head_sha);
                if !f.unread.contains("checks") {
                    let old = memos.checks.0.get(&k.number).filter(|e| e.head == k.head_sha);
                    let changed = old.is_none_or(|e| e.checks != f.checks);
                    let wait = if changed || unsettled(&f.checks, needs, mode.front) { CHECKS_FAST_SECS } else { (old.map_or(CHECKS_FAST_SECS, |e| e.interval) * 2).min(CHECKS_SLOW_SECS) };
                    memos.checks.0.insert(k.number, CheckEntry { head: k.head_sha.to_string(), checks: f.checks.clone(), interval: wait, next: now + wait + stagger(k.number, wait), read_at: now });
                }
            }
        }
    }
    f
}

impl Reader {
    /// The facts of one pull request, for what `needs` asks (see `facts_memoised`).
    pub fn facts_of(&mut self, k: &Known, needs: &Needs, mode: Mode) -> Facts {
        let mut memos = std::mem::take(&mut self.memos);
        let f = facts_memoised(self, &mut memos, k, needs, mode);
        self.memos = memos;
        self.save_memo_if_due();
        f
    }

    /// The pull requests' part goes to disk when it changed, at most every half minute.
    pub(super) fn save_memo_if_due(&mut self) {
        let Some(path) = self.memo_path.clone() else { return };
        if self.memos.parts.dirty && self.memo_saved.is_none_or(|t| t.elapsed().as_secs() >= MEMO_SAVE_SECS) {
            self.memo_saved = Some(std::time::Instant::now());
            if let Err(e) = self.memos.parts.save(&path) {
                self.said(&e);
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    /// A GitHub in memory: the first answer whose path starts with the key; none: an error.
    #[derive(Default)]
    pub struct FakeApi {
        pub answers: Vec<(String, Result<Value, String>)>,
        pub asked: Vec<String>,
        /// Seconds the clock has run since the start.
        pub clock: i64,
        /// How many requests the pass may still spend on looks at pull requests not seen before
        /// (None: any); a look may overdraw it.
        pub new_looks: Option<i64>,
        /// GitHub is answering "too many requests".
        pub limited: bool,
    }

    impl FakeApi {
        pub fn on(mut self, prefix: &str, v: Value) -> Self {
            self.answers.push((prefix.to_string(), Ok(v)));
            self
        }
        pub fn failing(mut self, prefix: &str, e: &str) -> Self {
            self.answers.push((prefix.to_string(), Err(e.to_string())));
            self
        }
    }

    impl Api for FakeApi {
        fn get(&mut self, path: &Path) -> Result<Value, String> {
            let path = path.as_str();
            self.asked.push(path.to_string());
            match self.answers.iter().find(|(p, _)| match p.strip_prefix('*') {
                Some(suffix) => path.contains(suffix),
                None => path.starts_with(p.as_str()),
            }) {
                Some((_, r)) => r.clone(),
                None => Err(format!("GET {path}: 404 not here")),
            }
        }
        fn repo(&self) -> String {
            "o/r".into()
        }
        fn base(&self) -> String {
            "main".into()
        }
        fn now(&self) -> i64 {
            1_000_000 + self.clock
        }
        fn allow_new_look(&mut self) -> bool {
            self.new_looks.is_none_or(|n| n > 0)
        }
        fn calls(&self) -> u64 {
            self.asked.len() as u64
        }
        fn spend(&mut self, requests: u64) {
            if let Some(n) = self.new_looks.as_mut() {
                *n -= requests as i64;
            }
        }
        fn limited(&self) -> bool {
            self.limited
        }
    }

    /// The pull request's facts without checks, as one read of them.
    fn base_facts(api: &mut dyn Api, people: &mut People, k: &Known, needs: &Needs) -> Facts {
        let p = read_part(api, k, needs);
        let mut f = assemble(api, people, &p, needs, false);
        f.number = k.number;
        f
    }

    fn pull() -> Value {
        json!({"title": "t", "body": "b", "user": {"login": "alice"}, "base": {"ref": "main", "repo": {"full_name": "o/r"}}, "head": {"repo": {"full_name": "o/r"}}, "created_at": "2026-01-01T00:00:00Z", "labels": [{"name": "ready-to-merge"}], "changed_files": 1})
    }

    fn review(u: &str, s: &str, c: &str) -> Value {
        json!({"user": {"login": u}, "state": s, "commit_id": c})
    }

    fn known<'a>(head: &'a str) -> Known<'a> {
        Known { number: 7, head_sha: head, updated_at: "" }
    }

    fn reviews_needed() -> Needs {
        Needs { reviews: true, ..Needs::default() }
    }

    fn writer(login: &str) -> (String, Value) {
        (format!("/repos/o/r/collaborators/{login}/permission"), json!({"permission": "write", "role_name": "triage-plus", "user": {"permissions": {"push": true}}}))
    }


    #[test]
    fn the_pull_request_part_carries_head_lock_milestone_assignees_and_asked_reviews() {
        let mut v = pull();
        v["head"] = json!({"ref": "feature", "repo": {"full_name": "o/r"}});
        v["locked"] = json!(true);
        v["milestone"] = json!({"title": "v2"});
        v["assignees"] = json!([{"login": "dana"}]);
        v["requested_reviewers"] = json!([{"login": "erin"}]);
        v["requested_teams"] = json!([{"slug": "core"}]);
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7", v);
        let p = read_part(&mut api, &known("h"), &Needs::default());
        assert_eq!((p.head.as_str(), p.locked, p.milestone.as_str()), ("feature", true, "v2"));
        assert_eq!((p.assignees, p.review_requested), (vec!["dana".to_string()], vec!["erin".to_string(), "@o/core".to_string()]));
    }

    #[test]
    fn the_part_and_the_facts_carry_the_counts_github_gives() {
        let mut v = pull();
        (v["changed_files"], v["additions"], v["deletions"]) = (json!(4), json!(120), json!(30));
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7", v);
        let p = read_part(&mut api, &known("h"), &Needs { size: true, ..Needs::default() });
        assert_eq!((p.changed_files, p.additions, p.deletions), (4, 120, 30));
        let f = assemble(&mut api, &mut People::default(), &p, &Needs::default(), false);
        assert_eq!((f.changed_files, f.additions, f.deletions), (4, 120, 30));
    }

    #[test]
    fn a_part_keeps_the_git_author_and_committer_of_each_commit_by_name_and_email() {
        let mut v = pull();
        v["commits"] = json!(1);
        let list = json!([{"commit": {"message": "feat: a", "author": {"name": "Ann Lee", "email": "ann@x.org"}, "committer": {"name": "GitHub", "email": "noreply@github.com"}}}]);
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7/commits", list).on("/repos/o/r/pulls/7", v);
        let p = read_part(&mut api, &known("h"), &Needs { commits: true, ..Needs::default() });
        let w = &p.commit_people[0];
        assert_eq!((w.author.as_str(), w.author_email.as_str(), w.committer.as_str(), w.committer_email.as_str()), ("Ann Lee", "ann@x.org", "GitHub", "noreply@github.com"));
    }

    #[test]
    fn a_part_that_needs_commits_keeps_each_first_line_and_the_total() {
        let mut v = pull();
        v["commits"] = json!(2);
        let list = json!([{"commit": {"message": "feat: a\n\nbody"}}, {"commit": {"message": "fixup! feat: a"}}]);
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7/commits", list).on("/repos/o/r/pulls/7", v.clone());
        let p = read_part(&mut api, &known("h"), &Needs { commits: true, ..Needs::default() });
        assert_eq!((p.commit_subjects, p.commits_total), (vec!["feat: a".to_string(), "fixup! feat: a".to_string()], 2));
        let mut none = FakeApi::default().on("/repos/o/r/pulls/7", v);
        assert!(read_part(&mut none, &known("h"), &Needs { commits: true, ..Needs::default() }).unread.contains("commits"));
        assert!(read_part(&mut none, &known("h"), &Needs::default()).commit_subjects.is_empty(), "not read unless asked");
    }

    #[test]
    fn check_state_distinguishes_every_conclusion() {
        let state = |c: &str| run_status("completed", c);
        assert_eq!((state("success"), state("skipped"), state("neutral")), (CheckState::Success, CheckState::Skipped, CheckState::Neutral));
        assert_eq!((state("cancelled"), state("timed_out"), state("stale")), (CheckState::Cancelled, CheckState::TimedOut, CheckState::Stale));
        assert_eq!((state("failure"), state("action_required"), run_status("queued", "")), (CheckState::Failure, CheckState::Failure, CheckState::Pending));
    }

    #[test]
    fn check_runs_and_statuses_become_checks() {
        let runs = [json!({"name": "pep8", "status": "completed", "conclusion": "success", "app": {"id": 15368}}), json!({"name": "lint", "status": "in_progress", "conclusion": null}), json!({"name": "b", "status": "completed", "conclusion": "failure"}), json!({"name": "s", "status": "completed", "conclusion": "skipped"}), json!({"name": "n", "status": "completed", "conclusion": "neutral"})];
        let statuses = [json!({"context": "ci/x", "state": "success"}), json!({"context": "ci/y", "state": "error"}), json!({"context": "ci/z", "state": "pending"})];
        let c = checks_from(&runs, &statuses);
        let at = |n: &str| c.iter().find(|r| r.name == n).unwrap().state;
        assert_eq!((at("pep8"), at("lint"), at("b"), at("s"), at("n")), (CheckState::Success, CheckState::Pending, CheckState::Failure, CheckState::Skipped, CheckState::Neutral));
        assert_eq!((at("ci/x"), at("ci/y"), at("ci/z")), (CheckState::Success, CheckState::Failure, CheckState::Pending));
        assert_eq!(c[0].app_id, Some(15368));
    }


    #[test]
    fn files_keep_a_renames_old_path() {
        let l = files_from(&[json!({"filename": "b.txt", "status": "renamed", "previous_filename": "a.txt"}), json!({"filename": "c", "status": "added"})]);
        assert_eq!(l, ["b.txt", "a.txt", "c"]);
    }


    #[test]
    fn each_reviewers_latest_word_counts() {
        let list = [review("alice", "CHANGES_REQUESTED", "h"), review("alice", "APPROVED", "h"), review("bob", "APPROVED", "h"), review("bob", "COMMENTED", "x"), review("carol", "CHANGES_REQUESTED", "h"), review("dan", "APPROVED", "h"), review("dan", "DISMISSED", "h"), review("erin", "APPROVED", "old")];
        let r = reviews_from(&list, "h");
        assert_eq!((r.approved, r.approved_stale, r.changes_requested), (vec!["alice".to_string(), "bob".to_string()], vec!["erin".to_string()], vec!["carol".to_string()]));
    }


    #[test]
    fn a_permission_is_read_not_the_name_of_the_role() {
        assert_eq!(can_write(&json!({"role_name": "release-managers", "permission": "write", "user": {"permissions": {"push": true, "pull": true}}})), Some(true));
        assert_eq!(can_write(&json!({"role_name": "write-sounding", "permission": "read", "user": {"permissions": {"push": false, "pull": true}}})), Some(false));
        assert_eq!(can_write(&json!({"permission": "maintain"})), Some(true));
        assert_eq!(can_write(&json!({})), None);
    }


    #[test]
    fn an_approval_given_before_the_push_is_stale_on_the_fake_github() {
        // Approve, push, label: the approval names the old commit.
        let (p, w) = writer("bob");
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7/reviews", json!([review("bob", "APPROVED", "old")])).on(&p, w).on("/repos/o/r/pulls/7", pull());
        let f = base_facts(&mut api, &mut TeamMemo::default(), &known("new"), &reviews_needed());
        assert_eq!((f.approved_by.len(), f.approved_stale, f.unread.len()), (0, vec!["bob".to_string()], 0));
        let f = base_facts(&mut api, &mut TeamMemo::default(), &known("old"), &reviews_needed());
        assert_eq!(f.approved_by, vec!["bob".to_string()]);
    }


    #[test]
    fn a_reviewer_whose_permission_cannot_be_read_makes_the_reviews_unknown() {
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7/reviews", json!([review("bob", "CHANGES_REQUESTED", "h")])).failing("/repos/o/r/collaborators/bob", "GET: 502 bad gateway").on("/repos/o/r/pulls/7", pull());
        let f = base_facts(&mut api, &mut TeamMemo::default(), &known("h"), &reviews_needed());
        assert!(f.unread.contains("reviews") && f.changes_requested_by.is_empty(), "never dropped silently: {:?}", f.unread);
        let r = crate::rules::compile(&toml::from_str("[enter]\napprovals = 1\nno_changes_requested = true\n").map(|e: queue_settings::Settings| e).unwrap()).unwrap();
        assert!(r.entry(&f).waiting);
    }


    #[test]
    fn a_pull_request_that_cannot_be_read_is_unknown_for_every_requirement() {
        let mut api = FakeApi::default().failing("/repos/o/r/pulls/7", "GET: 502");
        let f = base_facts(&mut api, &mut TeamMemo::default(), &known("h"), &Needs { files: true, reviews: true, checks: true, ..Needs::default() });
        assert!(f.unread.contains("pull"));
        let r = crate::rules::compile(&toml::from_str("[enter]\nblocking_labels = [\"wip\"]\n[protections]\nmerge_after = true\n").unwrap()).unwrap();
        assert!(r.entry(&f).waiting && r.protections(&f, None, true).conclusion().is_none(), "neither met");
    }


    #[test]
    fn files_are_read_to_the_last_page_and_a_cut_list_is_said() {
        let page = |from: usize, n: usize| Value::Array((from..from + n).map(|i| json!({"filename": format!("f{i}")})).collect());
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7/files?per_page=100&page=1", page(0, 100)).on("/repos/o/r/pulls/7/files?per_page=100&page=2", page(100, 100)).on("/repos/o/r/pulls/7/files?per_page=100&page=3", page(200, 30)).on("/repos/o/r/pulls/7", json!({"base": {"ref": "main", "repo": {"full_name": "o/r"}}, "head": {"repo": {"full_name": "o/r"}}, "changed_files": 230}));
        let f = base_facts(&mut api, &mut TeamMemo::default(), &known("h"), &Needs { files: true, ..Needs::default() });
        assert_eq!((f.files.len(), f.files_truncated, f.unread.len()), (230, false, 0), "more than 500 would be read as well");
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7/files?per_page=100&page=1", page(0, 30)).on("/repos/o/r/pulls/7", json!({"changed_files": 5000, "base": {"ref": "main", "repo": {"full_name": "o/r"}}, "head": {"repo": {"full_name": "o/r"}}}));
        let f = base_facts(&mut api, &mut TeamMemo::default(), &known("h"), &Needs { files: true, ..Needs::default() });
        assert!(f.files_truncated, "GitHub says 5000 and lists 30");
    }


    #[test]
    fn every_page_of_the_combined_status_is_read() {
        let st = |from: usize, n: usize| json!({"statuses": (from..from + n).map(|i| json!({"context": format!("c{i}"), "state": "success"})).collect::<Vec<_>>()});
        let mut api = FakeApi::default().on("/repos/o/r/commits/h/check-runs", json!({"check_runs": []})).on("/repos/o/r/commits/h/status?per_page=100&page=1", st(0, 100)).on("/repos/o/r/commits/h/status?per_page=100&page=2", st(100, 5));
        let mut f = Facts::default();
        fill_checks(&mut api, &mut f, "h");
        assert_eq!((f.checks.len(), f.unread.len()), (105, 0));
        let mut api = FakeApi::default().on("/repos/o/r/commits/h/check-runs", json!({"check_runs": []})).failing("/repos/o/r/commits/h/status", "GET: 500");
        let mut f = Facts::default();
        fill_checks(&mut api, &mut f, "h");
        assert!(f.unread.contains("checks"));
    }

    fn check_pages(total: usize) -> (Facts, usize) {
        let mut api = FakeApi::default().on("/repos/o/r/commits/tip/status", json!({"statuses": []}));
        // FakeApi matches prefixes, so register page 100 before page 10 and page 1.
        for page in (1..=total.div_ceil(100)).rev() {
            let runs: Vec<_> = ((page - 1) * 100 + 1..=total.min(page * 100)).map(|i| {
                let name = if i == total { "required" } else { "other" };
                json!({"id":i, "name":name, "status":"completed", "conclusion":"success"})
            }).collect();
            api = api.on(&format!("/repos/o/r/commits/tip/check-runs?per_page=100&page={page}"), json!({"total_count": total, "check_runs": runs}));
        }
        let mut f = Facts::default();
        fill_checks(&mut api, &mut f, "tip");
        (f, api.asked.iter().filter(|p| p.contains("/check-runs?")).count())
    }

    #[test]
    fn a_required_success_on_page_31_or_the_last_full_page_counts() {
        let rules = crate::rules::compile(&toml::from_str("[enter]\nchecks = ['required']").unwrap()).unwrap();
        for total in [3001, 10_000] {
            let (f, pages) = check_pages(total);
            assert_eq!(pages, total.div_ceil(100));
            assert!(f.unread.is_empty() && rules.entry(&f).holds());
        }
    }

    #[test]
    fn an_overlong_check_list_waits_and_says_how_many_were_read() {
        let rules = crate::rules::compile(&toml::from_str("[enter]\nchecks = ['other']").unwrap()).unwrap();
        let (f, pages) = check_pages(10_001);
        let entry = rules.entry(&f);
        assert!(f.unread.contains("checks") && f.checks.is_empty() && entry.waiting);
        assert!(entry.why.contains("10000") && entry.why.contains("tip"), "{}", entry.why);
        assert_eq!(pages, 100);
    }


    #[test]
    fn a_fork_and_an_author_without_write_access_are_read() {
        let mut p = pull();
        p["head"]["repo"]["full_name"] = json!("someone/r");
        let (path, _) = writer("alice");
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7", p).on(&path, json!({"permission": "read", "user": {"permissions": {"push": false}}}));
        let f = base_facts(&mut api, &mut TeamMemo::default(), &known("h"), &Needs { author: true, ..Needs::default() });
        assert_eq!((f.from_fork, f.author_can_write), (true, Some(false)));
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7", pull()).failing("/repos/o/r/collaborators/alice", "GET: 500");
        let f = base_facts(&mut api, &mut TeamMemo::default(), &known("h"), &Needs { author: true, ..Needs::default() });
        assert!(f.author_can_write.is_none() && f.unread.contains("author"));
    }


    #[test]
    fn an_unreadable_team_is_unknown_and_is_not_kept_as_an_answer() {
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7", pull()).failing("/orgs/org/teams/core/members", "GET: 502");
        let mut teams = TeamMemo::default();
        let needs = Needs { teams: BTreeSet::from(["@org/core".to_string()]), ..Needs::default() };
        let f = base_facts(&mut api, &mut teams, &known("h"), &needs);
        assert!(!f.teams.contains_key("@org/core") && f.unread.contains("team:@org/core"), "{:?}", f.unread);
        // Not asked again at once (a wait that doubles), and a later good read is used.
        let asked = api.asked.len();
        base_facts(&mut api, &mut teams, &known("h"), &needs);
        assert_eq!(api.asked.iter().filter(|p| p.contains("/members")).count(), 1, "one bad read, then a wait: {asked}");
        api.clock = 200;
        api.answers.insert(0, ("/orgs/org/teams/core/members".into(), Ok(json!([{"login": "alice"}]))));
        let f = base_facts(&mut api, &mut teams, &known("h"), &needs);
        assert_eq!(f.teams["@org/core"], vec!["alice".to_string()]);
        assert!(!f.unread.contains("team:@org/core"));
    }


    #[test]
    fn a_team_that_keeps_failing_is_said_to_be_unreadable_by_the_token() {
        let mut api = FakeApi::default().on("/repos/o/r/pulls/7", pull()).failing("/orgs/org/teams/core/members", "GET: 404");
        let mut teams = TeamMemo::default();
        let needs = Needs { teams: BTreeSet::from(["@org/core".to_string()]), ..Needs::default() };
        let mut denied = Vec::new();
        for i in 0..8 {
            api.clock = i * 4000;
            denied.push(base_facts(&mut api, &mut teams, &known("h"), &needs).unread.contains("team-denied"));
        }
        assert_eq!(denied, [false, false, false, false, true, true, true, true], "after five bad reads in a row");
    }

    fn front() -> Mode {
        Mode { fresh: false, front: true }
    }

    fn ok_checks() -> Value {
        json!({"check_runs": [{"name": "ci", "status": "completed", "conclusion": "success"}], "statuses": []})
    }

    fn at<'a>(n: u64, head: &'a str, updated: &'a str) -> Known<'a> {
        Known { number: n, head_sha: head, updated_at: updated }
    }

    fn needs_all() -> Needs {
        Needs { files: true, reviews: true, checks: true, check_names: BTreeSet::from(["ci".to_string()]), ..Needs::default() }
    }

    fn api_with_checks(checks: Value) -> FakeApi {
        api_with_pull(checks, pull())
    }

    fn api_with_pull(checks: Value, pr: Value) -> FakeApi {
        let (p, w) = writer("bob");
        FakeApi::default().on("*/files?", json!([])).on("*/reviews?", json!([])).on("/repos/o/r/commits/", checks).on("/repos/o/r/pulls/", pr).on(&p, w)
    }

    #[test]
    fn an_unchanged_pass_at_a_thousand_labelled_reads_none_of_their_facts() {
        let mut api = api_with_checks(ok_checks());
        let mut memos = Memos::default();
        let mut pass = |api: &mut FakeApi, updated: &dyn Fn(u64) -> String| {
            api.asked.clear();
            for n in 1..=1000 {
                facts_memoised(api, &mut memos, &at(n, "h", &updated(n)), &needs_all(), front());
            }
            api.asked.len()
        };
        assert!(pass(&mut api, &|_| "t1".into()) >= 4000, "the first pass reads files, reviews and checks of each");
        assert_eq!(pass(&mut api, &|_| "t1".into()), 0, "an unchanged pass reads none of them");
        assert_eq!(pass(&mut api, &|n| if n == 5 { "t2".into() } else { "t1".into() }), 3, "one changed pull request: its pull request, files and reviews (the checks are on their timer)");
    }

    #[test]
    fn a_required_check_that_starts_later_on_the_same_head_is_seen() {
        // (A) nothing reported at first: the check is looked for on the short timer, not by updated_at.
        let mut api = api_with_checks(json!({"check_runs": [], "statuses": []}));
        let mut memos = Memos::default();
        let k = at(7, "h", "t1");
        let f = facts_memoised(&mut api, &mut memos, &k, &needs_all(), front());
        assert!(f.checks.is_empty());
        api.answers.insert(0, ("/repos/o/r/commits/".into(), Ok(ok_checks())));
        api.clock = CHECKS_FAST_SECS - 1;
        assert!(facts_memoised(&mut api, &mut memos, &k, &needs_all(), front()).checks.is_empty(), "not before the timer");
        api.clock = CHECKS_FAST_SECS + stagger(7, CHECKS_FAST_SECS);
        assert_eq!(facts_memoised(&mut api, &mut memos, &k, &needs_all(), front()).checks[0].state, CheckState::Success);
    }

    #[test]
    fn a_failed_check_run_again_green_is_seen_soon_at_the_front_and_at_landing_at_once() {
        // (B)
        let failed = json!({"check_runs": [{"name": "ci", "status": "completed", "conclusion": "failure"}], "statuses": []});
        let mut api = api_with_checks(failed);
        let mut memos = Memos::default();
        let k = at(7, "h", "t1");
        let at_front = Mode { front: true, fresh: false };
        assert_eq!(facts_memoised(&mut api, &mut memos, &k, &needs_all(), at_front).checks[0].state, CheckState::Failure);
        api.answers.insert(0, ("/repos/o/r/commits/".into(), Ok(ok_checks())));
        api.clock = CHECKS_FAST_SECS + stagger(7, CHECKS_FAST_SECS);
        assert_eq!(facts_memoised(&mut api, &mut memos, &k, &needs_all(), at_front).checks[0].state, CheckState::Success, "at the front: after the short wait");
        // Settled green, backing off: a later failure is seen at landing at once.
        api.clock = 40;
        facts_memoised(&mut api, &mut memos, &k, &needs_all(), at_front);
        api.answers.insert(0, ("/repos/o/r/commits/".into(), Ok(json!({"check_runs": [{"name": "ci", "status": "completed", "conclusion": "failure"}], "statuses": []}))));
        api.clock = 41;
        assert_eq!(facts_memoised(&mut api, &mut memos, &k, &needs_all(), at_front).checks[0].state, CheckState::Success, "the timer has not come: the old answer");
        let fresh = Mode { fresh: true, front: false };
        assert_eq!(facts_memoised(&mut api, &mut memos, &k, &needs_all(), fresh).checks[0].state, CheckState::Failure, "at landing it is read as of now");
    }

    #[test]
    fn the_wait_between_reads_of_settled_checks_doubles_up_to_five_minutes() {
        let mut api = api_with_checks(ok_checks());
        let mut memos = Memos::default();
        let k = at(7, "h", "t1");
        let mut reads = Vec::new();
        for t in 0..1000 {
            api.clock = t;
            api.asked.clear();
            facts_memoised(&mut api, &mut memos, &k, &needs_all(), front());
            if api.asked.iter().any(|p| p.contains("check-runs")) {
                reads.push(t);
            }
        }
        let gaps: Vec<i64> = reads.windows(2).map(|w| w[1] - w[0]).collect();
        assert!((20..=26).contains(&gaps[0]) && (40..=51).contains(&gaps[1]) && (80..=101).contains(&gaps[2]), "{reads:?}");
        assert!(gaps.iter().all(|g| *g <= CHECKS_SLOW_SECS + CHECKS_SLOW_SECS / 4), "never more than five minutes and a stagger: {reads:?}");
    }

    #[test]
    fn people_are_not_in_a_pull_requests_memory_so_a_demoted_reviewer_and_an_emptied_team_show() {
        // (C) 27 hours later, the team emptied and the reviewer demoted to read.
        let (p, w) = writer("bob");
        let mut api = FakeApi::default().on("/repos/o/r/commits/", ok_checks()).on("/orgs/org/teams/core/members", json!([{"login": "alice"}])).on(&p, w).on("/repos/o/r/pulls/7/reviews", json!([review("bob", "APPROVED", "h")])).on("/repos/o/r/pulls/", pull());
        let needs = Needs { reviews: true, teams: BTreeSet::from(["@org/core".to_string()]), ..Needs::default() };
        let mut memos = Memos::default();
        let k = at(7, "h", "t1");
        let f = facts_memoised(&mut api, &mut memos, &k, &needs, front());
        assert_eq!((f.approved_by.clone(), f.teams["@org/core"].clone()), (vec!["bob".to_string()], vec!["alice".to_string()]));
        api.answers.insert(0, (p.clone(), Ok(json!({"permission": "read", "user": {"permissions": {"push": false}}}))));
        api.answers.insert(0, ("/orgs/org/teams/core/members".into(), Ok(json!([]))));
        api.clock = 27 * 3600;
        let f = facts_memoised(&mut api, &mut memos, &k, &needs, front());
        assert!(f.approved_by.is_empty() && f.teams["@org/core"].is_empty(), "the pull request's part is the same, the people are read again: {f:?}");
        assert_eq!(f.approved_stale.len() + f.changes_requested_by.len(), 0);
    }

    #[test]
    fn landing_reads_everything_as_of_now_even_what_is_memoised() {
        let (p, w) = writer("bob");
        let mut api = FakeApi::default().on("/repos/o/r/commits/", ok_checks()).on(&p, w).on("/repos/o/r/pulls/7/reviews", json!([review("bob", "APPROVED", "h")])).on("/repos/o/r/pulls/", pull());
        let needs = Needs { reviews: true, checks: true, check_names: BTreeSet::from(["ci".to_string()]), ..Needs::default() };
        let mut memos = Memos::default();
        let k = at(7, "h", "t1");
        facts_memoised(&mut api, &mut memos, &k, &needs, front());
        // Within the timers and the ten minutes: everything changed, nothing was told by `updated_at`.
        api.answers.insert(0, (p, Ok(json!({"permission": "read", "user": {"permissions": {"push": false}}}))));
        api.answers.insert(0, ("/repos/o/r/pulls/7/reviews".into(), Ok(json!([review("bob", "CHANGES_REQUESTED", "h")]))));
        api.answers.insert(0, ("/repos/o/r/commits/".into(), Ok(json!({"check_runs": [{"name": "ci", "status": "completed", "conclusion": "failure"}], "statuses": []}))));
        api.clock = 5;
        let old = facts_memoised(&mut api, &mut memos, &k, &needs, front());
        assert_eq!((old.approved_by.len(), old.checks[0].state), (1, CheckState::Success), "the memory still says so");
        let now = facts_memoised(&mut api, &mut memos, &k, &needs, Mode { fresh: true, front: false });
        assert_eq!((now.approved_by.len(), now.changes_requested_by.len(), now.checks[0].state), (0, 0, CheckState::Failure), "fresh: the new review by someone who can no longer write counts for nothing, the check failed");
    }

    #[test]
    fn the_first_look_is_spread_over_passes_and_a_limit_answer_stops_the_pass() {
        let mut api = api_with_checks(ok_checks());
        api.new_looks = Some(12);
        let mut memos = Memos::default();
        let mut got = Vec::new();
        for n in 1..=6 {
            got.push(facts_memoised(&mut api, &mut memos, &at(n, "h", "t1"), &needs_all(), front()).unread.contains("budget"));
        }
        assert_eq!(got, [false, false, false, true, true, true], "the front first, the rest not looked at yet");
        assert!(!memos.parts.map.contains_key(&4), "a pull request not looked at is not remembered as unread");
        api.new_looks = None;
        assert!(!facts_memoised(&mut api, &mut memos, &at(4, "h", "t1"), &needs_all(), front()).unread.contains("budget"));
        api.limited = true;
        api.asked.clear();
        let f = facts_memoised(&mut api, &mut memos, &at(9, "h", "t1"), &needs_all(), front());
        assert!(f.unread.contains("limit") && api.asked.is_empty(), "nothing is asked while GitHub says wait");
        let again = facts_memoised(&mut api, &mut memos, &at(9, "h", "t1"), &needs_all(), front());
        assert!(again.unread.contains("limit") && !memos.parts.map.contains_key(&9));
        api.asked.clear();
        let landing = facts_memoised(&mut api, &mut memos, &at(9, "h", "t1"), &needs_all(), Mode { fresh: true, front: false });
        assert!(landing.unread.contains("limit") && api.asked.is_empty(), "landing keeps to the stop too, and asks nothing: {landing:?} {:?}", api.asked);

    }

    #[test]
    fn the_pull_requests_part_survives_a_restart_on_disk_and_stays_bounded() {
        let dir = std::env::temp_dir().join(format!("cp-facts-{}", std::process::id()));
        let path = dir.join("facts.json").to_string_lossy().to_string();
        let mut with_body = pull();
        with_body["body"] = json!("the body of the pull request");
        let mut api = api_with_pull(ok_checks(), with_body);
        let mut memos = Memos::default();
        facts_memoised(&mut api, &mut memos, &at(7, "h", "t1"), &needs_all(), front());
        memos.parts.save(&path).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("the body of the pull request"), "the description is not written to disk");
        let mut again = Memos { parts: FactsMemo::load(&path).0, ..Memos::default() };
        api.asked.clear();
        let f = facts_memoised(&mut api, &mut again, &at(7, "h", "t1"), &needs_all(), front());
        assert_eq!(f.body, "the body of the pull request", "the description is read again, once");
        assert!(api.asked.iter().filter(|p| p.ends_with("/pulls/7")).count() == 1 && !api.asked.iter().any(|p| p.contains("/files") || p.contains("/reviews") || p.contains("collaborators")), "after a restart only the description is read again: {:?}", api.asked);
        api.asked.clear();
        facts_memoised(&mut api, &mut again, &at(7, "h", "t1"), &needs_all(), front());
        assert!(!api.asked.iter().any(|p| p.contains("/pulls/")), "and not a second time: {:?}", api.asked);
        assert_eq!(FactsMemo::load("/nowhere/at/all").0.len(), 0);
        std::fs::write(&path, "{ not json").unwrap();
        let (m, said) = FactsMemo::load(&path);
        assert!(m.len() == 0 && said.is_some_and(|s| s.contains("not readable")), "a corrupt file is an empty memory and says so");
        let _ = std::fs::remove_dir_all(dir);
        let mut memo = FactsMemo::default();
        let big = Part { body: "x".repeat(MEMO_BYTES / 4), ..Part::default() };
        for n in 0..10 {
            memo.put(n, "h", "t", &Needs::default(), &big);
        }
        assert!(memo.len() <= 4 && memo.bytes <= MEMO_BYTES, "{} entries, {} bytes", memo.len(), memo.bytes);
        memo.keep_only(&[9u64].into());
        assert_eq!(memo.len(), 1);
    }

    #[test]
    fn after_a_restart_the_descriptions_are_read_under_the_look_budget() {
        let dir = std::env::temp_dir().join(format!("cp-facts-b-{}", std::process::id()));
        let path = dir.join("facts.json").to_string_lossy().to_string();
        let mut api = api_with_checks(ok_checks());
        let mut memos = Memos::default();
        for n in 1..=5 {
            facts_memoised(&mut api, &mut memos, &at(n, "h", "t1"), &needs_all(), front());
        }
        memos.parts.save(&path).unwrap();
        let mut again = Memos { parts: FactsMemo::load(&path).0, ..Memos::default() };
        api.asked.clear();
        api.new_looks = Some(4);
        let waiting: Vec<bool> = (1..=5).map(|n| facts_memoised(&mut api, &mut again, &at(n, "h", "t1"), &needs_all(), front()).unread.contains("budget")).collect();
        assert_eq!(waiting, [false, false, true, true, true], "two descriptions this pass, the rest wait: {:?}", api.asked);
        assert_eq!(api.asked.iter().filter(|p| p.contains("/pulls/")).count(), 2, "{:?}", api.asked);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_timer_is_staggered_by_pull_request_number() {
        let spread: std::collections::BTreeSet<i64> = (1..=1000).map(|n| stagger(n, CHECKS_FAST_SECS)).collect();
        assert!(spread.len() > 3 && spread.iter().all(|s| *s <= CHECKS_FAST_SECS / 4), "{spread:?}");
        assert_eq!(stagger(5, 300) , 5);
    }

    #[test]
    fn two_queues_never_share_a_facts_file() {
        assert_ne!(memo_file("s", "a-b/c", "main"), memo_file("s", "a/b-c", "main"));
        assert_ne!(memo_file("s", "o/r", "feature/x"), memo_file("s", "o/r-feature", "x"));
        assert_eq!(memo_file("s", "o/r", "main"), "s/facts/o%2Fr@main.json");
    }

    #[test]
    fn missing_check_lists_are_unread_and_a_status_cut_counts_actual_entries() {
        use crate::gh::runs::{PAGE_LIMIT, RUN_LIST_FIX};
        for key in ["check_runs", "statuses"] {
            let mut api = FakeApi::default().on("/x", json!({}));
            assert!(list_all(&mut api, &Path::lit("/x"), key, 1).unwrap_err().contains("missing list"));
        }
        let mut api = FakeApi::default();
        for page in (1..=PAGE_LIMIT).rev() {
            api = api.on(&format!("/x?per_page=100&page={page}"), json!({"total_count": 101, "statuses": [{"id": page}]}));
        }
        let why = list_all(&mut api, &Path::lit("/x"), "statuses", PAGE_LIMIT).unwrap_err();
        assert!(why.contains("read 100 entries") && why.ends_with(RUN_LIST_FIX), "{why}");
        assert_eq!(api.asked.len(), 100);
    }

    #[test]
    fn a_full_last_page_needs_the_right_count_and_new_entries() {
        let page = |start: u64| json!({"total_count": 200, "items": (start..start+100).map(|id| json!({"id": id})).collect::<Vec<_>>()});
        let mut api = FakeApi::default().on("/x?per_page=100&page=1", page(0)).on("/x?per_page=100&page=2", page(100));
        assert_eq!(list_all(&mut api, &Path::lit("/x"), "items", 2).unwrap().len(), 200);
        assert_eq!(api.asked.len(), 2);
        let mut repeat = FakeApi::default().on("/x", page(0));
        assert!(list_all(&mut repeat, &Path::lit("/x"), "items", 2).unwrap_err().contains("repeats page 1"));
    }

    #[test]
    fn a_list_stops_on_a_repeated_page_and_at_its_ceiling() {
        let full = |n: u32| Value::Array((0..100).map(|i| json!({"n": n * 1000 + i})).collect());
        let mut api = FakeApi::default();
        for n in 1..=4 {
            api.answers.push((format!("/x?per_page=100&page={n}"), Ok(if n < 4 { full(n) } else { json!([{"n": "last"}]) })));
        }
        assert_eq!(list_all(&mut api, &Path::lit("/x"), "", 10).unwrap().len(), 301);
        let e = list_all(&mut api, &Path::lit("/x"), "", 3).unwrap_err();
        assert!(e.contains("ceiling"), "{e}");
        let mut same = FakeApi::default().on("/y", full(1));
        assert!(list_all(&mut same, &Path::lit("/y"), "", 10).unwrap_err().contains("repeats page 1"));
    }
}
