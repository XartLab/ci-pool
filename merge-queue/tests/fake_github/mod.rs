//! A small GitHub in memory for tests: pull requests, a git graph (commits, trees, branches,
//! compare with a real merge base), comments, reviews and labels; every request is counted and
//! recorded, and one can be made to fail (before it is applied, or after, with the answer lost),
//! to run a hook (another person pushes) or to panic.
#![allow(dead_code)]
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

pub type Shared = Arc<Mutex<World>>;

#[derive(Clone, Default)]
pub struct Pr {
    pub number: u64,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    pub state: String,
    pub merged: bool,
    pub labels: Vec<String>,
    pub author: String,
    pub mergeable: Option<bool>,
    pub updated: u64,
    pub created: u64,
    /// The head is in another repository (a fork), and whether maintainers may push to it.
    pub fork: bool,
    pub maintainer: bool,
    pub requested: Vec<String>,
}

#[derive(Clone, Default)]
pub struct Commit {
    pub parents: Vec<String>,
    pub tree: String,
    pub message: String,
    pub depth: u64,
}

pub type Hook = Box<dyn FnMut(&mut World) + Send>;

#[derive(Default)]
pub struct World {
    pub prs: BTreeMap<u64, Pr>,
    pub commits: BTreeMap<String, Commit>,
    pub trees: BTreeMap<String, BTreeMap<String, String>>,
    pub refs: BTreeMap<String, String>,
    pub reviews: BTreeMap<u64, Vec<(u64, String, String, String)>>,
    pub comments: Vec<(u64, u64, String, String, u64)>,
    /// When each comment was made (`comments` keeps when it was last edited).
    pub created: BTreeMap<u64, u64>,
    /// Logins whose comments say `type: Bot`.
    pub bots: std::collections::BTreeSet<String>,
    pub perms: BTreeMap<String, String>,
    pub events: BTreeMap<u64, Vec<Value>>,
    pub writes: Vec<String>,
    /// The writes that took effect (answered or not), by "METHOD path".
    pub applied: Vec<String>,
    pub reads: Vec<String>,
    pub n: usize,
    /// (request number, applied before the answer is lost)
    pub fail: Option<(usize, bool)>,
    /// Every write whose path holds this fails.
    pub fail_all: Option<String>,
    /// Every request whose path holds this fails (reads too).
    pub fail_reads: Option<String>,
    pub hook: Option<(usize, Hook)>,
    /// Runs right after that request took effect and was answered (a stop at that point).
    pub after: Option<(usize, Hook)>,
    pub panic_at: Option<String>,
    pub graphql_error: bool,
    /// An open issue with the freezing label (the number): the repository is frozen by it.
    pub freezing_issue: Option<u64>,
    /// The queue is an ordinary user account, not a bot or an app: its comments and reactions say so.
    pub user_account: bool,
    pub clock: u64,
    pub next_id: u64,
    pub reactions: Vec<(u64, String)>,
    /// Refs outside `refs/heads` (the queue's backups of squashed heads).
    pub hidden: BTreeMap<String, String>,
    pub dispatches: Vec<String>,
    /// (request number, seconds GitHub asks to wait): that request is answered 429.
    pub limit_at: Option<(usize, u64)>,
    /// The process stops (panics) right after this request was applied.
    pub crash_after: Option<usize>,
    /// The next write whose path holds this is answered 429 with this many seconds to wait.
    pub limit_on: Option<(String, u64)>,
    /// Trees come back cut short.
    pub truncated: bool,
    /// The process is dead: no request has any effect (what is left of its run is lost).
    pub dead: bool,
    /// Reactions come back from GET as made by this user.
    pub reaction_by: String,
    /// Every request that comes in, with whether it changed anything: (method, path).
    pub log: Vec<(String, String)>,
}

pub const T0: u64 = 1_700_000_000;

pub fn rfc(t: u64) -> String {
    merge_queue::commands::rfc(t as i64)
}

pub fn shared() -> Shared {
    let mut w = World { clock: T0 + 1000, next_id: 100, ..Default::default() };
    w.perms.insert("alice".into(), "write".into());
    w.perms.insert("admin".into(), "admin".into());
    w.perms.insert("bob".into(), "read".into());
    Arc::new(Mutex::new(w))
}

pub fn lock(w: &Shared) -> std::sync::MutexGuard<'_, World> {
    w.lock().unwrap_or_else(|e| e.into_inner())
}

/// The function an `Io` is given to talk to this world.
pub fn fake_for(w: &Shared) -> merge_queue::gh::actions_io::Fake {
    let w = w.clone();
    Box::new(move |method, path, body| {
        let mut g = lock(&w);
        g.n += 1;
        let i = g.n;
        let write = method != "GET";
        // The rebase mutation is named in the log and in the applied writes like the REST route that merges.
        let tagged = if body.is_some_and(|b| b["query"].as_str().is_some_and(|q| q.contains("updatePullRequestBranch"))) { format!("{path}?update-branch") } else { path.to_string() };
        let path = tagged.as_str();
        if let Some(pat) = g.panic_at.clone() {
            if path.contains(&pat) {
                drop(g);
                panic!("injected panic at {path}");
            }
        }
        if g.hook.as_ref().is_some_and(|(k, _)| *k == i) {
            if let Some((_, mut h)) = g.hook.take() {
                h(&mut g);
            }
        }
        if g.dead {
            return (500, json!({"message": "the process is dead"}));
        }
        g.log.push((method.to_string(), path.to_string()));
        if g.limit_at.is_some_and(|(k, _)| k == i) {
            let wait = g.limit_at.map(|(_, w)| w).unwrap_or(60);
            return (429, json!({"message": "You have exceeded a secondary rate limit", "retry_after": wait}));
        }
        if write && g.limit_on.as_ref().is_some_and(|(p, _)| path.contains(p.as_str())) {
            let wait = g.limit_on.take().map(|(_, w)| w).unwrap_or(60);
            g.writes.push(format!("{method} {path}"));
            return (429, json!({"message": "You have exceeded a secondary rate limit", "retry_after": wait}));
        }
        if write && !reads_only(body) {
            g.writes.push(format!("{method} {path}"));
        } else if !write || reads_only(body) {
            g.reads.push(path.to_string());
        }
        if g.fail_reads.as_ref().is_some_and(|p| path.contains(p.as_str())) {
            return (500, json!({"message": "injected"}));
        }
        if write && g.fail_all.as_ref().is_some_and(|p| path.contains(p.as_str())) {
            return (500, json!({"message": "injected"}));
        }
        if let Some((k, after)) = g.fail {
            if k == i {
                if write && after {
                    g.go(method, path, body);
                }
                return (500, json!({"message": "injected"}));
            }
        }
        let out = g.go(method, path, body);
        if g.after.as_ref().is_some_and(|(k, _)| *k == i) {
            if let Some((_, mut h)) = g.after.take() {
                h(&mut g);
            }
        }
        if g.crash_after == Some(i) {
            drop(g);
            panic!("injected crash after request {i}");
        }
        out
    })
}

fn dec(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len() + 0 && hex(b[i + 1]).is_some() && hex(b[i + 2]).is_some() {
            out.push((hex(b[i + 1]).unwrap() * 16 + hex(b[i + 2]).unwrap()) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A GraphQL question that only reads (the shared reader's): not a write.
fn reads_only(body: Option<&Value>) -> bool {
    body.and_then(|b| b["query"].as_str()).is_some_and(|q| !q.contains("mutation"))
}

fn q(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| kv.strip_prefix(&format!("{key}=")).map(dec))
}

impl World {
    pub fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// A commit on top of `parents` whose tree is the first parent's with these changes.
    pub fn mk(&mut self, parents: &[&str], set: &[(&str, &str)], del: &[&str], msg: &str) -> String {
        let mut files = parents.first().map(|p| self.tree_of(p)).unwrap_or_default();
        for (p, c) in set {
            files.insert(p.to_string(), c.to_string());
        }
        for p in del {
            files.remove(*p);
        }
        self.commit_with(parents, files, msg)
    }

    pub fn commit_with(&mut self, parents: &[&str], files: BTreeMap<String, String>, msg: &str) -> String {
        let tree = format!("tree:{}", files.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(";"));
        self.trees.insert(tree.clone(), files);
        let depth = parents.iter().filter_map(|p| self.commits.get(*p)).map(|c| c.depth).max().unwrap_or(0) + 1;
        let sha = format!("c{}", self.commits.len() + 1);
        self.commits.insert(sha.clone(), Commit { parents: parents.iter().map(|p| p.to_string()).collect(), tree, message: msg.into(), depth });
        sha
    }

    pub fn tree_of(&self, sha: &str) -> BTreeMap<String, String> {
        self.commits.get(sha).and_then(|c| self.trees.get(&c.tree)).cloned().unwrap_or_default()
    }

    pub fn branch(&mut self, name: &str, sha: &str) {
        self.refs.insert(name.into(), sha.into());
    }

    pub fn open_pr(&mut self, n: u64, head_ref: &str, base_ref: &str, author: &str) {
        let sha = self.refs[head_ref].clone();
        let t = self.tick();
        self.prs.insert(n, Pr { number: n, head_ref: head_ref.into(), head_sha: sha, base_ref: base_ref.into(), state: "open".into(), author: author.into(), mergeable: Some(true), updated: t, created: t, ..Default::default() });
    }

    /// Someone pushes a commit onto a pull request's branch.
    pub fn push(&mut self, n: u64, set: &[(&str, &str)], msg: &str) -> String {
        let head = self.prs[&n].head_sha.clone();
        let sha = self.mk(&[&head], set, &[], msg);
        self.move_head(n, &sha);
        sha
    }

    pub fn move_head(&mut self, n: u64, sha: &str) {
        let t = self.tick();
        let hr = self.prs[&n].head_ref.clone();
        self.refs.insert(hr, sha.into());
        let p = self.prs.get_mut(&n).unwrap();
        p.head_sha = sha.into();
        p.updated = t;
    }

    pub fn touch(&mut self, n: u64) {
        let t = self.tick();
        self.prs.get_mut(&n).unwrap().updated = t;
    }

    pub fn merge(&mut self, n: u64) {
        let t = self.tick();
        let p = self.prs.get_mut(&n).unwrap();
        p.state = "closed".into();
        p.merged = true;
        p.updated = t;
    }

    pub fn comment(&mut self, pr: u64, user: &str, body: &str) -> u64 {
        let t = self.tick();
        self.next_id += 1;
        let id = self.next_id;
        self.comments.push((id, pr, user.into(), body.into(), t));
        self.created.insert(id, t);
        id
    }

    /// The author changes a comment's text (its `updated_at` moves, its `created_at` does not).
    pub fn edit_comment(&mut self, id: u64, body: &str) {
        let t = self.tick();
        if let Some(c) = self.comments.iter_mut().find(|c| c.0 == id) {
            c.3 = body.into();
            c.4 = t;
        }
    }

    /// A comment as GitHub shows it.
    fn comment_json(&self, c: &(u64, u64, String, String, u64)) -> Value {
        let ty = if self.bots.contains(&c.2) { "Bot" } else { "User" };
        let uid = 5000 + c.2.bytes().map(u64::from).sum::<u64>();
        json!({"id": c.0, "issue_url": format!("https://api.github.com/repos/o/r/issues/{}", c.1), "user": {"login": c.2, "id": uid, "type": ty}, "body": c.3, "created_at": rfc(self.created.get(&c.0).copied().unwrap_or(c.4)), "updated_at": rfc(c.4)})
    }

    /// `route`, and a note of the writes that took effect.
    fn go(&mut self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let out = self.route(method, path, body);
        if method != "GET" && out.0 < 300 && !reads_only(body) {
            self.applied.push(format!("{method} {path}"));
        }
        out
    }

    pub fn did(&self, what: &str) -> usize {
        self.applied.iter().filter(|w| w.contains(what)).count()
    }

    pub fn wrote(&self, what: &str) -> usize {
        self.writes.iter().filter(|w| w.contains(what)).count()
    }

    pub fn labels(&self, n: u64) -> Vec<String> {
        self.prs[&n].labels.clone()
    }

    pub fn comment_bodies(&self, pr: u64) -> Vec<String> {
        self.comments.iter().filter(|c| c.1 == pr).map(|c| c.3.clone()).collect()
    }

    fn anc(&self, sha: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut todo = vec![sha.to_string()];
        while let Some(s) = todo.pop() {
            if out.insert(s.clone()) {
                if let Some(c) = self.commits.get(&s) {
                    todo.extend(c.parents.iter().cloned());
                }
            }
        }
        out
    }

    fn resolve(&self, name: &str) -> String {
        self.refs.get(name).cloned().unwrap_or_else(|| name.to_string())
    }

    pub fn merge_base(&self, a: &str, b: &str) -> String {
        let (x, y) = (self.anc(a), self.anc(b));
        let common: Vec<String> = x.intersection(&y).cloned().collect();
        common.iter().max_by_key(|c| self.commits.get(*c).map(|c| c.depth).unwrap_or(0)).cloned().unwrap_or_default()
    }

    fn pr_json(&self, p: &Pr, full: bool) -> Value {
        let mut v = json!({
            "number": p.number, "node_id": format!("PR_{}", p.number), "title": format!("pr {}", p.number), "body": "", "user": {"login": p.author},
            "state": p.state, "merged": p.merged, "merged_at": if p.merged { json!(rfc(p.updated)) } else { Value::Null }, "draft": false,
            "head": {"sha": p.head_sha, "ref": p.head_ref, "repo": {"full_name": if p.fork { "fork/r" } else { "o/r" }}}, "base": {"ref": p.base_ref},
            "labels": p.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>(), "assignees": [], "requested_reviewers": p.requested.iter().map(|u| json!({"login": u})).collect::<Vec<_>>(),
            "updated_at": rfc(p.updated), "created_at": rfc(p.created), "maintainer_can_modify": p.maintainer,
        });
        if full {
            v["mergeable"] = p.mergeable.map(Value::Bool).unwrap_or(Value::Null);
            v["mergeable_state"] = json!(if p.mergeable == Some(false) { "dirty" } else { "clean" });
        }
        v
    }

    /// One pull request as the reader's GraphQL asks for it.
    fn node(&self, p: &Pr) -> Value {
        json!({
            "number": p.number, "title": format!("pr {}", p.number), "body": "", "isDraft": false, "baseRefName": p.base_ref, "headRefName": p.head_ref,
            "headRefOid": p.head_sha, "updatedAt": rfc(p.updated), "createdAt": rfc(p.created), "author": {"login": p.author},
            "isCrossRepository": p.fork, "headRepository": {"nameWithOwner": if p.fork { "fork/r" } else { "o/r" }}, "maintainerCanModify": p.maintainer,
            "reviewDecision": null, "milestone": null,
            "labels": {"totalCount": p.labels.len(), "nodes": p.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>()},
            "state": if p.merged { "MERGED" } else if p.state == "closed" { "CLOSED" } else { "OPEN" },
        })
    }

    /// The two GraphQL questions the shared reader asks: the labelled list, and pull requests by number.
    fn labelled_graphql(&self, body: Option<&Value>) -> Option<Value> {
        let b = body?;
        let (query, vars) = (b["query"].as_str()?, &b["variables"]);
        if query.contains("issues(first:20,states:OPEN") {
            let nodes: Vec<Value> = self.freezing_issue.map(|n| json!({"number": n, "title": "incident"})).into_iter().collect();
            return Some(json!({"data": {"repository": {"issues": {"nodes": nodes}}}}));
        }
        if query.contains("pullRequests(states:OPEN") {
            let label = vars["l"].as_str()?.to_lowercase();
            let mut v: Vec<&Pr> = self.prs.values().filter(|p| p.state == "open" && p.labels.iter().any(|l| l.to_lowercase() == label)).collect();
            if query.contains("UPDATED_AT") {
                v.sort_by_key(|p| std::cmp::Reverse((p.updated, p.number)));
            } else {
                v.sort_by_key(|p| (p.created, p.number));
            }
            return Some(json!({"data": {"repository": {"pullRequests": {"totalCount": v.len(), "pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": v.iter().map(|p| self.node(p)).collect::<Vec<_>>()}}}}));
        }
        if query.contains("p0:pullRequest") {
            let mut repo = serde_json::Map::new();
            let mut i = 0;
            while let Some(n) = vars[format!("n{i}")].as_u64() {
                repo.insert(format!("p{i}"), self.prs.get(&n).map(|p| self.node(p)).unwrap_or(Value::Null));
                i += 1;
            }
            return Some(json!({"data": {"repository": repo}}));
        }
        None
    }

    fn compare(&self, a: &str, b: &str) -> Value {
        let (sa, sb) = (self.resolve(a), self.resolve(b));
        let mb = self.merge_base(&sa, &sb);
        let (xa, xb) = (self.anc(&sa), self.anc(&sb));
        let mut ahead: Vec<&String> = xb.difference(&xa).collect();
        ahead.sort_by_key(|s| self.commits[*s].depth);
        let behind = xa.difference(&xb).count();
        let (t0, t1) = (self.tree_of(&mb), self.tree_of(&sb));
        let depth = self.commits.get(&sb).map(|c| c.depth).unwrap_or(0);
        let mut files = Vec::new();
        for path in t0.keys().chain(t1.keys()).collect::<BTreeSet<_>>() {
            let (o, n) = (t0.get(path), t1.get(path));
            if o == n {
                continue;
            }
            // A mode is part of the entry, not of the patch: a change of mode alone has no patch.
            let text = |c: &String| c.split('\u{1}').next().unwrap_or("").to_string();
            let (status, patch) = match (o.map(text), n.map(text)) {
                (None, Some(n)) => ("added", Some(format!("@@ -0,0 +{depth} @@\n+{n}"))),
                (Some(o), None) => ("removed", Some(format!("@@ -{depth} +0,0 @@\n-{o}"))),
                (Some(o), Some(n)) if o == n => ("modified", None),
                (Some(o), Some(n)) => ("modified", Some(format!("@@ -{depth} +{depth} @@\n-{o}\n+{n}"))),
                _ => continue,
            };
            let mut f = json!({"filename": path, "status": status, "sha": n.map(|c| format!("blob:{}", text(c)))});
            if let Some(p) = patch {
                f["patch"] = json!(p);
            }
            files.push(f);
        }
        json!({"merge_base_commit": {"sha": mb}, "behind_by": behind, "ahead_by": ahead.len(), "status": if behind > 0 { "diverged" } else { "ahead" }, "total_commits": ahead.len(),
            "commits": ahead.iter().map(|s| json!({"sha": s, "parents": self.commits[*s].parents.iter().map(|p| json!({"sha": p})).collect::<Vec<_>>(), "commit": {"message": self.commits[*s].message}})).collect::<Vec<_>>(),
            "files": files})
    }

    fn three_way(&self, mb: &str, ours: &str, theirs: &str) -> BTreeMap<String, String> {
        let (m, o, t) = (self.tree_of(mb), self.tree_of(ours), self.tree_of(theirs));
        let mut out = BTreeMap::new();
        for p in m.keys().chain(o.keys()).chain(t.keys()).collect::<BTreeSet<_>>() {
            let pick = if t.get(p) != m.get(p) { t.get(p) } else { o.get(p) };
            if let Some(c) = pick {
                out.insert(p.clone(), c.clone());
            }
        }
        out
    }

    /// Lists come a page at a time, as on GitHub.
    pub fn route(&mut self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let (s, v) = self.route_whole(method, path, body);
        let query = path.split_once('?').map(|x| x.1).unwrap_or("");
        match (v.as_array(), q(query, "page"), q(query, "per_page")) {
            (Some(a), Some(page), Some(per)) => {
                let (page, per): (usize, usize) = (page.parse().unwrap_or(1), per.parse().unwrap_or(100));
                (s, json!(a.iter().skip((page - 1) * per).take(per).cloned().collect::<Vec<_>>()))
            }
            _ => (s, v),
        }
    }

    fn route_whole(&mut self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let Some(rest) = path.strip_prefix("/repos/o/r") else {
            if path == "/graphql" {
                // `updatePullRequestBranch` with REBASE: the only way to rebase a pull request's branch.
                if let Some(v) = body.filter(|b| b["query"].as_str().is_some_and(|q| q.contains("updatePullRequestBranch") && q.contains("updateMethod: REBASE"))) {
                    let n: u64 = v["variables"]["pr"].as_str().and_then(|s| s.strip_prefix("PR_")).and_then(|s| s.parse().ok()).unwrap_or(0);
                    let Some(p) = self.prs.get(&n).cloned() else { return (200, json!({"errors": [{"type": "NOT_FOUND", "message": "no such pull request"}]})) };
                    if v["variables"]["head"] != p.head_sha {
                        return (200, json!({"errors": [{"type": "UNPROCESSABLE", "message": "the head moved"}]}));
                    }
                    let base = self.refs[&p.base_ref].clone();
                    let mb = self.merge_base(&p.head_sha, &base);
                    let files = self.three_way(&mb, &p.head_sha, &base);
                    let sha = self.commit_with(&[&base], files, "rebased");
                    self.move_head(n, &sha);
                    return (200, json!({"data": {"updatePullRequestBranch": {"pullRequest": {"headRefOid": sha}}}}));
                }
                if let Some(answer) = self.labelled_graphql(body) {
                    return (200, answer);
                }
                return if self.graphql_error { (200, json!({"errors": [{"message": "boom"}]})) } else { (200, json!({"data": {}})) };
            }
            return (404, json!({"message": "no such route"}));
        };
        let seg: Vec<String> = rest.split('/').skip(1).map(dec).collect();
        let s: Vec<&str> = seg.iter().map(String::as_str).collect();
        let b = body.cloned().unwrap_or(Value::Null);
        match (method, s.as_slice()) {
            ("GET", []) => (200, json!({"default_branch": "main"})),
            ("GET", ["labels", _]) => (200, json!({"name": s[1]})),
            ("GET", ["issues", "events"]) => (200, json!([])),
            ("GET", ["issues"]) if q(query, "labels").is_some() => {
                let label = q(query, "labels").unwrap_or_default().to_lowercase();
                let top = self.prs.values().filter(|p| p.state == "open" && p.labels.iter().any(|l| l.to_lowercase() == label)).max_by_key(|p| (p.updated, p.number));
                (200, json!(top.map(|p| json!({"number": p.number, "pull_request": {}, "updated_at": rfc(p.updated)})).into_iter().collect::<Vec<_>>()))
            }
            ("GET", ["branches"]) => (200, json!(self.refs.keys().map(|k| json!({"name": k})).collect::<Vec<_>>())),
            ("GET", ["branches", ..]) => (200, json!({"protected": s[1..].join("/") == "main"})),
            ("GET", ["pulls"]) => {
                let state = q(query, "state").unwrap_or("open".into());
                let mut v: Vec<&Pr> = self.prs.values().filter(|p| state == "all" || p.state == state).collect();
                if let Some(h) = q(query, "head") {
                    v.retain(|p| format!("o:{}", p.head_ref) == h);
                }
                if let Some(bb) = q(query, "base") {
                    v.retain(|p| p.base_ref == bb);
                }
                v.sort_by_key(|p| std::cmp::Reverse((p.updated, p.number)));
                (200, json!(v.iter().map(|p| self.pr_json(p, false)).collect::<Vec<_>>()))
            }
            ("GET", ["pulls", n]) => match n.parse().ok().and_then(|n: u64| self.prs.get(&n)) {
                Some(p) => (200, self.pr_json(p, true)),
                None => (404, json!({"message": "Not Found"})),
            },
            ("GET", ["pulls", n, "reviews"]) => {
                let n: u64 = n.parse().unwrap_or(0);
                (200, json!(self.reviews.get(&n).cloned().unwrap_or_default().iter().map(|(id, u, st, c)| json!({"id": id, "user": {"login": u}, "state": st, "body": "", "commit_id": c})).collect::<Vec<_>>()))
            }
            ("GET", ["pulls", n, "commits"]) => {
                let p = &self.prs[&n.parse::<u64>().unwrap_or(0)];
                let c = self.compare(&p.base_ref, &p.head_sha);
                (200, c["commits"].clone())
            }
            ("GET", ["compare", r]) => {
                let (a, b) = r.split_once("...").unwrap_or((r, r));
                (200, self.compare(a, b))
            }
            // GitHub finds a branch whatever the case of the name asked for, and answers with the name it has.
            ("GET", ["git", "ref", "heads", ..]) => match {
                let asked = s[3..].join("/");
                self.refs.get_key_value(&asked).or_else(|| self.refs.iter().find(|(k, _)| k.eq_ignore_ascii_case(&asked)))
            } {
                Some((name, sha)) => (200, json!({"ref": format!("refs/heads/{name}"), "object": {"sha": sha}})),
                None => (404, json!({"message": "Not Found"})),
            },
            ("GET", ["git", "commits", sha]) => match self.commits.get(*sha) {
                Some(c) => (200, json!({"sha": sha, "message": c.message, "tree": {"sha": c.tree}, "parents": c.parents.iter().map(|p| json!({"sha": p})).collect::<Vec<_>>()})),
                None => (404, json!({"message": "Not Found"})),
            },
            ("GET", ["git", "trees", id]) => match self.trees.get(*id) {
                Some(t) => (200, json!({"truncated": self.truncated, "tree": t.iter().map(|(p, c)| { let (text, exec) = c.split_once('\u{1}').map(|(a, _)| (a, true)).unwrap_or((c.as_str(), false)); json!({"path": p, "type": "blob", "mode": if exec { "100755" } else { "100644" }, "sha": format!("blob:{text}")}) }).collect::<Vec<_>>()})),
                None => (404, json!({"message": "Not Found"})),
            },
            ("GET", ["collaborators", u, "permission"]) => match self.perms.get(*u) {
                Some(p) => (200, json!({"role_name": p, "permission": p})),
                None => (404, json!({"message": "Not Found"})),
            },
            ("GET", ["issues", n, "events"]) => (200, json!(self.events.get(&n.parse().unwrap_or(0)).cloned().unwrap_or_default())),
            ("GET", ["issues", "comments"]) => {
                // GitHub's `since` is exclusive: only comments updated after it.
                let since = q(query, "since").unwrap_or_default();
                let mut v: Vec<&(u64, u64, String, String, u64)> = self.comments.iter().filter(|c| rfc(c.4) > since).collect();
                v.sort_by_key(|c| c.4);
                (200, json!(v.iter().map(|c| self.comment_json(c)).collect::<Vec<_>>()))
            }
            ("GET", ["issues", "comments", id]) => match self.comments.iter().find(|c| c.0.to_string() == *id) {
                Some(c) => (200, self.comment_json(c)),
                None => (404, json!({"message": "Not Found"})),
            },
            ("POST", ["git", "commits"]) => {
                let parents: Vec<String> = b["parents"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
                let tree = b["tree"].as_str().unwrap_or("").to_string();
                let files = self.trees.get(&tree).cloned().unwrap_or_default();
                let pr: Vec<&str> = parents.iter().map(String::as_str).collect();
                let sha = self.commit_with(&pr, files, b["message"].as_str().unwrap_or(""));
                (201, json!({"sha": sha}))
            }
            ("POST", ["git", "trees"]) => {
                let mut files = b["base_tree"].as_str().and_then(|t| self.trees.get(t)).cloned().unwrap_or_default();
                for e in b["tree"].as_array().cloned().unwrap_or_default() {
                    let path = e["path"].as_str().unwrap_or("").to_string();
                    match e["sha"].as_str() {
                        Some(sha) => {
                            files.insert(path, sha.trim_start_matches("blob:").to_string());
                        }
                        None => {
                            files.remove(&path);
                        }
                    }
                }
                let id = format!("tree:{}", files.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(";"));
                self.trees.insert(id.clone(), files);
                (201, json!({"sha": id}))
            }
            ("POST", ["git", "refs"]) => {
                if let Some(full) = b["ref"].as_str().filter(|r| !r.starts_with("refs/heads/")) {
                    if self.hidden.contains_key(full) {
                        return (422, json!({"message": "Reference already exists"}));
                    }
                    self.hidden.insert(full.to_string(), b["sha"].as_str().unwrap_or("").to_string());
                    return (201, json!({}));
                }
                let name = b["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/").to_string();
                if self.refs.contains_key(&name) {
                    return (422, json!({"message": "Reference already exists"}));
                }
                self.refs.insert(name, b["sha"].as_str().unwrap_or("").into());
                (201, json!({}))
            }
            ("PATCH", ["git", "refs", "heads", ..]) => {
                let name = s[3..].join("/");
                let sha = b["sha"].as_str().unwrap_or("").to_string();
                if !self.refs.contains_key(&name) {
                    return (404, json!({"message": "Not Found"}));
                }
                let old = self.refs[&name].clone();
                if b["force"] != true && !self.anc(&sha).contains(&old) {
                    return (422, json!({"message": "Update is not a fast forward"}));
                }
                self.refs.insert(name.clone(), sha.clone());
                let hit: Vec<u64> = self.prs.values().filter(|p| p.head_ref == name && p.state == "open").map(|p| p.number).collect();
                for n in hit {
                    self.move_head(n, &sha);
                }
                (200, json!({}))
            }
            ("DELETE", ["git", "refs", "ci-pool", ..]) => {
                let full = format!("refs/{}", s[2..].join("/"));
                match self.hidden.remove(&full) {
                    Some(_) => (204, Value::Null),
                    None => (404, json!({"message": "Not Found"})),
                }
            }
            ("DELETE", ["git", "refs", "heads", ..]) => {
                self.refs.remove(&s[3..].join("/"));
                (204, Value::Null)
            }
            ("POST", ["pulls"]) => {
                let (h, base) = (b["head"].as_str().unwrap_or("").to_string(), b["base"].as_str().unwrap_or("").to_string());
                let n = self.prs.keys().max().copied().unwrap_or(0) + 1;
                self.open_pr(n, &h, &base, "bot");
                (201, json!({"number": n}))
            }
            ("POST", ["issues", n, "comments"]) => {
                let n: u64 = n.parse().unwrap_or(0);
                let id = self.comment(n, "bot", b["body"].as_str().unwrap_or(""));
                // As on GitHub: a comment on a pull request is a change to it.
                if self.prs.contains_key(&n) {
                    self.touch(n);
                }
                (201, json!({"id": id}))
            }
            ("GET", ["git", "ref", "ci-pool", ..]) => match self.hidden.get(&format!("refs/{}", s[2..].join("/"))) {
                Some(sha) => (200, json!({"object": {"sha": sha}})),
                None => (404, json!({"message": "Not Found"})),
            },
            ("GET", ["git", "matching-refs", ..]) => {
                let prefix = format!("refs/{}", s[2..].iter().filter(|x| !x.is_empty()).cloned().collect::<Vec<_>>().join("/"));
                (200, json!(self.hidden.keys().filter(|k| k.starts_with(&prefix)).map(|k| json!({"ref": k})).collect::<Vec<_>>()))
            }
            ("GET", ["issues", "comments", id, "reactions"]) => {
                let id: u64 = id.parse().unwrap_or(0);
                let by = if self.reaction_by.is_empty() { "bot".to_string() } else { self.reaction_by.clone() };
                (200, json!(self.reactions.iter().filter(|r| r.0 == id).map(|r| json!({"content": r.1, "user": {"login": by, "type": if self.user_account { "User" } else { "Bot" }}})).collect::<Vec<_>>()))
            }
            ("GET", ["issues", n, "comments"]) => {
                // `since` is not applied: the fake's clock is not the machine's. A test that cares looks at the path.
                let n: u64 = n.parse().unwrap_or(0);
                (200, json!(self.comments.iter().filter(|c| c.1 == n).map(|c| json!({"id": c.0, "user": {"login": c.2, "type": if c.2 == "bot" && !self.user_account { "Bot" } else { "User" }}, "author_association": if c.2 == "bot" || self.perms.get(&c.2).is_some_and(|p| p == "write" || p == "admin") { "COLLABORATOR" } else { "NONE" }, "body": c.3, "updated_at": rfc(c.4)})).collect::<Vec<_>>()))
            }
            ("POST", ["pulls", n, "requested_reviewers"]) => {
                let n: u64 = n.parse().unwrap_or(0);
                let users: Vec<String> = b["reviewers"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
                if let Some(p) = self.prs.get_mut(&n) {
                    for u in users {
                        if !p.requested.contains(&u) {
                            p.requested.push(u);
                        }
                    }
                }
                self.touch(n);
                (201, json!({}))
            }
            ("POST", ["actions", "workflows", w, "dispatches"]) => {
                self.dispatches.push(w.to_string());
                (204, Value::Null)
            }
            ("PATCH", ["issues", "comments", id]) => {
                let id: u64 = id.parse().unwrap_or(0);
                let t = self.tick();
                match self.comments.iter_mut().find(|c| c.0 == id) {
                    Some(c) => {
                        c.3 = b["body"].as_str().unwrap_or("").into();
                        c.4 = t;
                        let pr = c.1;
                        if self.prs.contains_key(&pr) {
                            self.touch(pr);
                        }
                        (200, json!({}))
                    }
                    None => (404, json!({"message": "Not Found"})),
                }
            }
            ("POST", ["issues", "comments", id, "reactions"]) => {
                self.reactions.push((id.parse().unwrap_or(0), b["content"].as_str().unwrap_or("").into()));
                (201, json!({}))
            }
            ("POST", ["issues", n, "labels"]) => {
                let n: u64 = n.parse().unwrap_or(0);
                let t = self.tick();
                if let Some(p) = self.prs.get_mut(&n) {
                    let mut added = Vec::new();
                    for l in b["labels"].as_array().cloned().unwrap_or_default() {
                        let l = l.as_str().unwrap_or("").to_string();
                        if !p.labels.contains(&l) {
                            p.labels.push(l.clone());
                            added.push(l);
                        }
                    }
                    p.updated = t;
                    // GitHub makes an event of each label change, by whoever made it (here: the queue's account).
                    for l in added {
                        self.events.entry(n).or_default().push(json!({"event": "labeled", "label": {"name": l}, "actor": {"login": "bot"}, "created_at": rfc(t)}));
                    }
                }
                (200, json!([]))
            }
            ("DELETE", ["issues", n, "labels", l]) => {
                let n: u64 = n.parse().unwrap_or(0);
                let t = self.tick();
                match self.prs.get_mut(&n) {
                    Some(p) if p.labels.contains(&l.to_string()) => {
                        p.labels.retain(|x| x != l);
                        p.updated = t;
                        self.events.entry(n).or_default().push(json!({"event": "unlabeled", "label": {"name": l}, "actor": {"login": "bot"}, "created_at": rfc(t)}));
                        (200, json!([]))
                    }
                    _ => (404, json!({"message": "Label does not exist"})),
                }
            }
            ("PUT", ["pulls", n, "update-branch"]) => {
                let n: u64 = n.parse().unwrap_or(0);
                let p = self.prs[&n].clone();
                let base = self.refs[&p.base_ref].clone();
                let mb = self.merge_base(&p.head_sha, &base);
                let files = self.three_way(&mb, &p.head_sha, &base);
                let rebase = b["update_method"] == "rebase";
                let sha = if rebase { self.commit_with(&[&base], files, "rebased") } else { self.commit_with(&[&p.head_sha, &base], files, "merge base in") };
                self.move_head(n, &sha);
                (202, json!({}))
            }
            ("PUT", ["pulls", _, "reviews", id, "dismissals"]) => {
                let id: u64 = id.parse().unwrap_or(0);
                for rv in self.reviews.values_mut() {
                    for r in rv.iter_mut().filter(|r| r.0 == id) {
                        r.2 = "DISMISSED".into();
                    }
                }
                (200, json!({}))
            }
            _ => (200, json!({})),
        }
    }
}
