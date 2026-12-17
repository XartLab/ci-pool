//! A GitHub in memory for the tests: just enough of what the reader asks (the two questions it probes
//! with, the GraphQL listing, the listing of changes, the pull requests by number, and the search,
//! the label itself, and the REST pull request list the old reader used), with a log of every
//! request, so a test can count them. It answers the way GitHub does where that matters here: the
//! label filter ignores case, a listing is by creation time (or by update, newest first) and paged by
//! a cursor of 100, a search shows 1000 results at most, an ETag is a hash of the answer's body, a
//! label that does not exist matches nothing with status 200 and is a 404 on its own page, and the
//! event feed has an event for what GitHub makes one of (a label added or taken off, a close, a
//! reopening, a force push, a draft toggle) and none for a comment or an ordinary push, newest
//! first, as many as `per_page` asks for, with the ETag of its body; `noise` adds the events a busy
//! repository has all day (somebody subscribed, somebody was mentioned) that change nothing here.
//!
//! The scripted GitHub of the queue's writes is `gh/scripted.rs`; it is named from here too.
use super::labelled::{Net, Reply, CHANGED_QUERY, LIST_QUERY, SEARCH_QUERY};
use super::wire::Path;
use crate::core::same_label;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub use super::scripted::{cut_everywhere, files, writer, GitHub, Shared, REPO};

pub const LABEL: &str = "ready-to-merge";

#[derive(Clone, Debug)]
pub struct Pull {
    pub repo: String,
    pub number: u64,
    pub base: String,
    pub draft: bool,
    pub labels: Vec<String>,
    /// Seconds after `EPOCH`.
    pub created: u64,
    pub updated: u64,
    pub head: String,
    pub open: bool,
    /// Closed because it was merged (`open` is false too).
    pub merged: bool,
    /// GitHub's `reviewDecision` and the milestone's title, when there are any.
    pub review: Option<String>,
    pub milestone: Option<String>,
    /// The commit it was merged as, when GitHub says (`mergeCommit.oid`).
    pub merge_commit: Option<String>,
    pub title: String,
    /// The description and the head branch, when a test needs them to be something (`Depends-On: #n`, a stack).
    pub body: Option<String>,
    pub branch: Option<String>,
    pub author: String,
    /// When the queue's label was last put on (RFC 3339), empty when it never was.
    pub labelled_at: String,
}

const EPOCH: u64 = 1_800_000_000;

pub fn stamp(secs: u64) -> String {
    humantime::format_rfc3339_seconds(std::time::UNIX_EPOCH + std::time::Duration::from_secs(EPOCH + secs)).to_string()
}

fn unstamp(t: &str) -> u64 {
    humantime::parse_rfc3339(t).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs().saturating_sub(EPOCH)).unwrap_or(0)
}

#[derive(Clone, Default)]
pub struct Gh {
    pub pulls: Vec<Pull>,
    pub clock: u64,
    /// One entry per request: "probe", "events", "list", "changed", "fresh", "label", "search" or "pulls".
    pub log: Vec<String>,
    /// The repository's issue event feed: (id, kind, repo, number, label name or empty), the newest last.
    pub events: Vec<(u64, String, String, u64, String)>,
    /// Labels that no longer exist, as (repo, lower-case name).
    pub deleted: HashSet<(String, String)>,
    /// Every GraphQL request: its query text and its variables.
    pub sent: Vec<(String, Value)>,
    /// Requests of this kind get this status and a body that says "boom" instead.
    pub fail: HashMap<String, u16>,
    /// Repositories whose listing never ends: GitHub sends the same cursor for ever.
    pub endless: HashSet<String>,
    /// Repositories whose listing answers with data and an error together.
    pub partial: HashSet<String>,
    /// Repositories whose search index is behind: the search still names their open pull requests
    /// as labelled after the label was taken off.
    pub lagging: HashSet<String>,
    /// Repositories that answer 404 to everything under `/repos/{repo}` (gone, or no access: GitHub
    /// says the same for both).
    pub hidden: HashSet<String>,
    /// Repositories that were renamed: the old name answers 301 with the new address of the repository
    /// (by its id), as GitHub does; the new name is `repo`'s answer to `/repositories/{id}`.
    pub renamed: HashMap<String, (u64, String)>,
}

impl Gh {
    /// `n` open pull requests of `repo` on `main`, numbered after the ones already there, none labelled.
    pub fn open(&mut self, repo: &str, n: usize) {
        for _ in 0..n {
            self.add(repo, "main", false);
        }
    }

    /// A new open pull request (the next number, created now); returns its number.
    pub fn add(&mut self, repo: &str, base: &str, labelled: bool) -> u64 {
        self.clock += 1;
        let number = self.pulls.iter().filter(|p| p.repo == repo).map(|p| p.number).max().unwrap_or(0) + 1;
        let labels = if labelled { vec!["bug".to_string(), LABEL.to_string()] } else { vec!["bug".to_string()] };
        let labelled_at = if labelled { stamp(self.clock) } else { String::new() };
        let (title, author) = (format!("PR {number}"), "someone".to_string());
        self.pulls.push(Pull { repo: repo.into(), number, base: base.into(), draft: false, labels, created: self.clock, updated: self.clock, head: format!("sha{number}"), open: true, merged: false, review: None, milestone: None, title, body: None, branch: None, author, labelled_at, merge_commit: None });
        if labelled {
            self.event("labeled", repo, number, LABEL);
        }
        number
    }

    pub fn event(&mut self, kind: &str, repo: &str, number: u64, label: &str) {
        let id = self.events.iter().map(|e| e.0).max().unwrap_or(0) + 10;
        self.events.push((id, kind.into(), repo.into(), number, label.into()));
    }

    /// The newest event takes an id lower than the one before it: ids are not in the order of time
    /// (one inversion was seen in 100 real events), and the page is in the order of time.
    pub fn backdate(&mut self) {
        let n = self.events.len();
        if n >= 2 {
            self.events[n - 1].0 = self.events[n - 2].0 - 5;
        }
    }

    /// `n` events of the kind a busy repository has all day and nothing here cares about (somebody
    /// subscribed, somebody was mentioned), on the pull requests that are there.
    pub fn noise(&mut self, repo: &str, n: usize) {
        for i in 0..n {
            self.event(if i % 3 == 2 { "mentioned" } else { "subscribed" }, repo, 1, "");
        }
    }

    /// Another label (not the queue's) put on a pull request: an event, and it is touched.
    pub fn tag(&mut self, repo: &str, number: u64, label: &str) {
        self.change(repo, number, |p| p.labels.push(label.to_string()));
        self.event("labeled", repo, number, label);
    }

    /// Merged: closed, with the two events GitHub makes of it.
    pub fn merge(&mut self, repo: &str, number: u64) {
        self.change(repo, number, |p| {
            p.open = false;
            p.merged = true;
        });
        self.event("merged", repo, number, "");
        self.event("closed", repo, number, "");
    }

    /// The queue's label put on a pull request (an event of the feed, and the pull request is touched).
    pub fn label(&mut self, repo: &str, number: u64) {
        let at = stamp(self.clock + 1);
        self.change(repo, number, |p| {
            p.labels.push(LABEL.to_string());
            p.labelled_at = at;
        });
        self.event("labeled", repo, number, LABEL);
    }

    /// The queue's label taken off (an event, and the pull request is touched).
    pub fn unlabel(&mut self, repo: &str, number: u64) {
        self.change(repo, number, |p| p.labels.retain(|l| !same_label(l, LABEL)));
        self.event("unlabeled", repo, number, LABEL);
    }

    /// Closed or merged (an event, and the pull request is touched).
    pub fn close(&mut self, repo: &str, number: u64) {
        self.change(repo, number, |p| p.open = false);
        self.event("closed", repo, number, "");
    }

    /// Open again (an event, and the pull request is touched).
    pub fn reopen(&mut self, repo: &str, number: u64) {
        self.change(repo, number, |p| {
            p.open = true;
            p.merged = false;
        });
        self.event("reopened", repo, number, "");
    }

    /// A force push: the head moves, and unlike an ordinary push GitHub makes an event of it.
    pub fn force_push(&mut self, repo: &str, number: u64) {
        self.push(repo, number);
        self.event("head_ref_force_pushed", repo, number, "");
    }

    /// The label is deleted from the repository: it matches nothing any more and its page is a 404.
    /// GitHub makes no event of it per pull request and does not touch them.
    pub fn delete_label(&mut self, repo: &str, label: &str) {
        self.deleted.insert((repo.into(), label.to_lowercase()));
        for p in self.pulls.iter_mut().filter(|p| p.repo == repo) {
            p.labels.retain(|l| !same_label(l, label));
        }
    }

    pub fn change(&mut self, repo: &str, number: u64, f: impl FnOnce(&mut Pull)) {
        self.clock += 1;
        let at = self.clock;
        let p = self.pulls.iter_mut().find(|p| p.repo == repo && p.number == number).expect("no such pull request");
        f(p);
        p.updated = at;
    }

    /// A push: the head moves and the pull request is touched.
    pub fn push(&mut self, repo: &str, number: u64) {
        self.change(repo, number, |p| p.head = format!("{}x", p.head));
    }

    pub fn count(&self, kind: &str) -> usize {
        self.log.iter().filter(|k| *k == kind).count()
    }

    fn has_label(p: &Pull, label: &str) -> bool {
        p.labels.iter().any(|l| same_label(l, label))
    }

    fn node(p: &Pull) -> Value {
        let times: Vec<Value> = if p.labelled_at.is_empty() { Vec::new() } else { vec![json!({"createdAt": p.labelled_at, "label": {"name": LABEL}})] };
        json!({"number": p.number, "title": p.title, "body": p.body.clone().unwrap_or_else(|| format!("body of {}", p.number)), "isDraft": p.draft, "baseRefName": p.base, "headRefName": p.branch.clone().unwrap_or_else(|| format!("branch{}", p.number)), "headRefOid": p.head, "updatedAt": stamp(p.updated), "createdAt": stamp(p.created), "author": {"login": p.author}, "isCrossRepository": false, "headRepository": {"nameWithOwner": p.repo}, "maintainerCanModify": true, "reviewDecision": p.review, "milestone": p.milestone.as_ref().map(|m| json!({"title": m})), "mergeCommit": p.merge_commit.as_ref().map(|m| json!({"oid": m})), "labels": {"totalCount": p.labels.len(), "nodes": p.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>()}, "timelineItems": {"nodes": times}})
    }

    fn reply(status: u16, etag: Option<String>, body: Value) -> Reply {
        let bytes = body.to_string().len();
        Reply { status, etag, body, bytes }
    }

    /// A request of this kind is answered with an error status: for every repository (`probe`), or
    /// for one (`probe o/r`).
    fn failed(&self, kind: &str, repo: &str) -> Option<Reply> {
        self.fail.get(kind).or_else(|| self.fail.get(&format!("{kind} {repo}"))).map(|s| Gh::reply(*s, None, json!({"message": "boom"})))
    }

    fn query_of(path: &str, key: &str) -> String {
        let q = path.split_once('?').map(|x| x.1).unwrap_or("");
        let v = q.split('&').find_map(|kv| kv.strip_prefix(&format!("{key}="))).unwrap_or("");
        let (mut out, b) = (Vec::new(), v.as_bytes());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                out.push(u8::from_str_radix(&v[i + 1..i + 3], 16).unwrap_or(b'?'));
                i += 3;
            } else {
                out.push(b[i]);
                i += 1;
            }
        }
        String::from_utf8_lossy(&out).to_string()
    }

    /// `GET /repos/{repo}/issues?labels=..`: the most recently updated open one, as GitHub's list is.
    fn probe(&mut self, path: &str, etag: Option<&str>) -> Reply {
        self.log.push("probe".into());
        let repo = path.trim_start_matches("/repos/").split("/issues").next().unwrap_or("").to_string();
        if let Some(r) = self.failed("probe", &repo) {
            return r;
        }
        let label = Gh::query_of(path, "labels");
        let top = self.pulls.iter().filter(|p| p.repo == repo && p.open && Gh::has_label(p, &label)).max_by_key(|p| (p.updated, p.number));
        let body = match top {
            Some(p) => json!([{"number": p.number, "updated_at": stamp(p.updated), "labels": p.labels, "state": "open", "title": format!("PR {}", p.number), "pull_request": {}}]),
            None => json!([]),
        };
        let tag = format!("W/\"{:x}\"", body.to_string().bytes().fold(14695981039346656037u64, |h, b| (h ^ b as u64).wrapping_mul(1099511628211)));
        if etag == Some(tag.as_str()) {
            return Gh::reply(304, Some(tag), Value::Null);
        }
        Gh::reply(200, Some(tag), body)
    }

    /// `GET /repos/{repo}/issues/events?per_page=N`: the newest N events of the repository, newest first.
    fn feed(&mut self, path: &str, etag: Option<&str>) -> Reply {
        self.log.push("events".into());
        let repo = path.trim_start_matches("/repos/").split("/issues").next().unwrap_or("").to_string();
        if let Some(r) = self.failed("events", &repo) {
            return r;
        }
        let per_page: usize = Gh::query_of(path, "per_page").parse().unwrap_or(30);
        let body: Vec<Value> = self
            .events
            .iter()
            .rev()
            .filter(|e| e.2 == repo)
            .take(per_page)
            .map(|(id, kind, _, n, label)| {
                let mut e = json!({"id": id, "event": kind, "issue": {"number": n, "pull_request": {}}});
                if !label.is_empty() {
                    e["label"] = json!({"name": label});
                }
                e
            })
            .collect();
        let body = Value::Array(body);
        let tag = format!("W/\"{:x}\"", body.to_string().bytes().fold(14695981039346656037u64, |h, b| (h ^ b as u64).wrapping_mul(1099511628211)));
        if etag == Some(tag.as_str()) {
            return Gh::reply(304, Some(tag), Value::Null);
        }
        Gh::reply(200, Some(tag), body)
    }

    /// `GET /repos/{repo}/labels/{name}`: 200, or 404 for a label that does not exist.
    fn label_page(&mut self, path: &str) -> Reply {
        self.log.push("label".into());
        let repo = path.trim_start_matches("/repos/").split("/labels/").next().unwrap_or("").to_string();
        if let Some(r) = self.failed("label", &repo) {
            return r;
        }
        let name = Gh::query_of(&format!("?x={}", path.rsplit('/').next().unwrap_or("")), "x").to_lowercase();
        if self.deleted.contains(&(repo, name)) {
            return Gh::reply(404, None, json!({"message": "Not Found"}));
        }
        Gh::reply(200, None, json!({"name": "label"}))
    }

    /// The listing: by creation, oldest first (`LIST_QUERY`), or by update, newest first
    /// (`CHANGED_QUERY`), 100 a page, with GitHub's count of the whole set.
    fn list(&mut self, vars: &Value, by_update: bool) -> Reply {
        self.log.push(if by_update { "changed" } else { "list" }.into());
        let repo = format!("{}/{}", vars["o"].as_str().unwrap_or(""), vars["r"].as_str().unwrap_or(""));
        if let Some(r) = self.failed(if by_update { "changed" } else { "list" }, &repo) {
            return r;
        }
        let label = vars["l"].as_str().unwrap_or("");
        let mut mine: Vec<&Pull> = self.pulls.iter().filter(|p| p.repo == repo && p.open && Gh::has_label(p, label)).collect();
        if by_update {
            mine.sort_by_key(|p| std::cmp::Reverse((p.updated, p.number)));
        } else {
            mine.sort_by_key(|p| (p.created, p.number));
        }
        let skip: usize = vars["after"].as_str().and_then(|c| c.strip_prefix('c')).and_then(|n| n.parse().ok()).unwrap_or(0);
        let page: Vec<Value> = mine.iter().skip(skip).take(100).map(|p| Gh::node(p)).collect();
        let end = skip + page.len();
        let (more, cursor) = if self.endless.contains(&repo) { (true, "c-same".to_string()) } else { (end < mine.len(), format!("c{end}")) };
        let mut body = json!({"data": {"repository": {"pullRequests": {"totalCount": mine.len(), "pageInfo": {"hasNextPage": more, "endCursor": cursor}, "nodes": page}}}});
        if self.partial.contains(&repo) {
            body["errors"] = json!([{"message": "Something went wrong while executing your query"}]);
        }
        Gh::reply(200, None, body)
    }

    /// The pull requests by number (`fresh_query`): what is there now, as `pullRequest(number:)` says it.
    fn fresh(&mut self, vars: &Value) -> Reply {
        self.log.push("fresh".into());
        let repo = format!("{}/{}", vars["o"].as_str().unwrap_or(""), vars["r"].as_str().unwrap_or(""));
        if let Some(r) = self.failed("fresh", &repo) {
            return r;
        }
        let (mut data, mut errors) = (json!({}), Vec::new());
        for i in 0.. {
            let Some(n) = vars[format!("n{i}")].as_u64() else { break };
            match self.pulls.iter().find(|p| p.repo == repo && p.number == n) {
                Some(p) => {
                    let mut node = Gh::node(p);
                    node["state"] = json!(if p.open { "OPEN" } else if p.merged { "MERGED" } else { "CLOSED" });
                    data[format!("p{i}")] = node;
                }
                None => {
                    data[format!("p{i}")] = Value::Null;
                    errors.push(json!({"type": "NOT_FOUND", "path": ["repository", format!("p{i}")], "message": format!("Could not resolve to a PullRequest with the number of {n}.")}));
                }
            }
        }
        let mut body = json!({"data": {"repository": data}});
        if !errors.is_empty() {
            body["errors"] = json!(errors);
        }
        Gh::reply(200, None, body)
    }

    fn search(&mut self, vars: &Value) -> Reply {
        self.log.push("search".into());
        if let Some(r) = self.failed("search", "") {
            return r;
        }
        let q = vars["q"].as_str().unwrap_or("");
        let label = q.split("label:\"").nth(1).and_then(|s| s.split('"').next()).unwrap_or("");
        let owner = q.split("user:").nth(1).and_then(|s| s.split(' ').next()).unwrap_or("");
        let from = q.split("created:>=").nth(1).map(|s| unstamp(s.split(' ').next().unwrap_or("")));
        let mut hits: Vec<&Pull> = self.pulls.iter().filter(|p| p.open && !p.draft && (Gh::has_label(p, label) || self.lagging.contains(&p.repo)) && p.repo.starts_with(&format!("{owner}/")) && from.is_none_or(|f| p.created >= f)).collect();
        hits.sort_by_key(|p| (p.created, p.number));
        let shown: &[&Pull] = &hits[..hits.len().min(1000)];
        let skip: usize = vars["after"].as_str().and_then(|c| c.strip_prefix('c')).and_then(|n| n.parse().ok()).unwrap_or(0);
        let page: Vec<Value> = shown.iter().skip(skip).take(100).map(|p| json!({"id": format!("{}#{}", p.repo, p.number), "createdAt": stamp(p.created), "repository": {"nameWithOwner": p.repo}})).collect();
        let end = skip + page.len();
        Gh::reply(200, None, json!({"data": {"search": {"issueCount": hits.len(), "pageInfo": {"hasNextPage": end < shown.len(), "endCursor": format!("c{end}")}, "nodes": page}}}))
    }

    /// What the reader on `main` listed: `GET /repos/{repo}/pulls`, open, one base, by creation, 100 a page.
    fn pulls_page(&mut self, path: &str) -> Reply {
        self.log.push("pulls".into());
        let repo = path.trim_start_matches("/repos/").split("/pulls").next().unwrap_or("").to_string();
        let base = Gh::query_of(path, "base");
        let page: usize = Gh::query_of(path, "page").parse().unwrap_or(1);
        let mut mine: Vec<&Pull> = self.pulls.iter().filter(|p| p.repo == repo && p.open && p.base == base).collect();
        mine.sort_by_key(|p| (p.created, p.number));
        let list: Vec<Value> = mine.iter().skip((page - 1) * 100).take(100).map(|p| json!({"number": p.number, "draft": p.draft, "base": {"ref": p.base}, "head": {"sha": p.head}, "labels": p.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(), "body": ""})).collect();
        Gh::reply(200, None, json!(list))
    }
}

impl Gh {
    /// What a repository that is renamed, or that cannot be seen, answers to any request about it:
    /// 301 with the address by id, or 404. `/repositories/{id}` is the renamed repository itself.
    fn repository(&mut self, path: &str) -> Option<Reply> {
        if let Some(id) = path.strip_prefix("/repositories/") {
            let found = self.renamed.values().find(|(i, _)| *i == id.split('/').next().and_then(|x| x.parse().ok()).unwrap_or(0));
            self.log.push("repository".into());
            if let Some(s) = self.fail.get("repository") {
                return Some(Gh::reply(*s, None, json!({"message": "boom"})));
            }
            return Some(match found {
                Some((_, new)) => Gh::reply(200, None, json!({"full_name": new})),
                None => Gh::reply(404, None, json!({"message": "Not Found"})),
            });
        }
        let rest = path.strip_prefix("/repos/")?;
        let mut parts = rest.splitn(3, '/');
        let repo = format!("{}/{}", parts.next()?, parts.next()?.split('?').next()?);
        let tail = parts.next().map(|t| format!("/{t}")).unwrap_or_default();
        let kind = if tail.is_empty() {
            "repo"
        } else if tail.starts_with("/issues/events") {
            "events"
        } else if tail.starts_with("/issues?") {
            "probe"
        } else if tail.starts_with("/labels/") {
            "label"
        } else {
            "other"
        };
        if self.hidden.contains(&repo) {
            self.log.push(kind.into());
            return Some(Gh::reply(404, None, json!({"message": "Not Found"})));
        }
        if let Some((id, _)) = self.renamed.get(&repo) {
            self.log.push(kind.into());
            return Some(Gh::reply(301, None, json!({"message": "Moved Permanently", "url": format!("https://api.github.com/repositories/{id}{tail}")})));
        }
        if tail.is_empty() {
            self.log.push("repo".into());
            return Some(Gh::reply(200, None, json!({"full_name": repo, "default_branch": "trunk"})));
        }
        None
    }
}

impl Net for Gh {
    fn get(&mut self, path: &Path, etag: Option<&str>) -> Reply {
        let path = path.as_str();
        if let Some(r) = self.repository(path) {
            r
        } else if path.contains("/issues/events") {
            self.feed(path, etag)
        } else if path.contains("/issues?") {
            self.probe(path, etag)
        } else if path.contains("/labels/") {
            self.label_page(path)
        } else {
            self.pulls_page(path)
        }
    }

    fn graphql(&mut self, query: &str, vars: &Value) -> Reply {
        self.sent.push((query.to_string(), vars.clone()));
        if query == LIST_QUERY {
            self.list(vars, false)
        } else if query == CHANGED_QUERY {
            self.list(vars, true)
        } else if query.contains(" p0:pullRequest(number:$n0)") {
            self.fresh(vars)
        } else if query == SEARCH_QUERY {
            self.search(vars)
        } else {
            Gh::reply(200, None, json!({"errors": [{"message": "unknown query"}]}))
        }
    }
}
