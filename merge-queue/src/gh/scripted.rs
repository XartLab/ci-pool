//! A scripted GitHub for tests, put in place of the network (`transport::Wire`): the parts of the API
//! the queue's writes use, kept in memory. It records every write and can stop answering before
//! the Nth one, as a process that died there would; the next pass is a new `Writer` over the same
//! state (`cut_everywhere`). The shared reader's questions it hands to the GitHub of `gh/fake.rs`
//! (`Gh`), kept in step with its pull requests (`GitHub::sync`).
use super::fake::{stamp, Gh, Pull, LABEL};
use super::labelled::{Net, Reply, CHANGED_QUERY, LIST_QUERY, SEARCH_QUERY};
use super::transport::{Reply as WireReply, Wire};
use super::{Names, Reader, Writer};
use super::wire::Path;
use crate::method::How;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

pub type Files = BTreeMap<String, String>;
pub type Shared = Arc<Mutex<GitHub>>;

pub const REPO: &str = "o/r";

#[derive(Clone, Debug, Default)]
pub struct Commit {
    pub files: Files,
    pub parents: Vec<String>,
    pub message: String,
    pub author: Value,
    pub committer: Value,
}

#[derive(Clone, Default)]
pub struct GitHub {
    /// Branch name to commit.
    pub refs: BTreeMap<String, String>,
    pub commits: BTreeMap<String, Commit>,
    /// Each pull request as `GET /pulls/{n}` answers, plus `closing` (`[[repo, number]]`) and
    /// `commits` (as `GET /pulls/{n}/commits` lists them).
    pub pulls: BTreeMap<u64, Value>,
    /// (repository, number) to its state.
    pub issues: BTreeMap<(String, u64), String>,
    pub default_branch: String,
    pub users: BTreeMap<String, Value>,
    /// Who the token is (`viewer`); Null: GraphQL will not say.
    pub viewer: Value,
    /// Every write, `METHOD path`, in order.
    pub writes: Vec<String>,
    /// Every request, read or write, `METHOD path` (no query), in order: what a pass costs.
    pub requests: Vec<String>,
    pub comments: Vec<(u64, String)>,
    /// The write before which the process dies: it and everything after get no answer.
    pub die_at: Option<usize>,
    pub dead: bool,
    /// (request, status): that request (its place in `requests`) is not served and answered with
    /// the status instead, as an overloaded GitHub would (502, 429); 0: no answer at all.
    pub fail_at: Option<(usize, u16)>,
    /// Writes GitHub refuses with 403, as `METHOD path`: a token that lacks a permission there.
    pub refuse: BTreeSet<String>,
    next: u64,
    /// What answers the shared reader's questions (the probe, the event feed, the GraphQL listing,
    /// the pull requests by number), kept in step with `pulls` before every request (`sync`).
    pub listing: Gh,
}

impl GitHub {
    /// A repository whose `main` holds one file, at commit `base0`.
    pub fn new() -> GitHub {
        let mut g = GitHub { default_branch: "main".into(), ..GitHub::default() };
        g.commits.insert("base0".into(), Commit { files: files(&[("README", "0")]), ..Commit::default() });
        g.refs.insert("main".into(), "base0".into());
        g.users.insert("octo".into(), json!({"login": "octo", "id": 11, "name": "Octo Cat"}));
        g.viewer = json!({"login": "queue-bot", "databaseId": 99});
        g
    }

    /// An open, labelled pull request `n` onto `main` by `octo`, whose head `h<n>` changes `changes`
    /// on top of `base0`. Its `events` are the labelling, at one time for all, so the label order is
    /// the number's: what GitHub's label events give the listing (`sync`).
    pub fn pr(&mut self, n: u64, changes: &[(&str, &str)]) -> &mut Value {
        let head = format!("h{n}");
        let mut f = self.commits["base0"].files.clone();
        f.extend(changes.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        self.commits.insert(head.clone(), Commit { files: f, parents: vec!["base0".into()], message: format!("change {n}"), ..Commit::default() });
        let labelled = json!({"id": n, "event": "labeled", "label": {"name": LABEL}, "created_at": "2026-12-14T08:00:00Z"});
        let v = json!({"number": n, "node_id": format!("PR_{n}"), "state": "open", "title": format!("Change {n}"), "body": format!("Body of {n}."), "draft": false, "changed_files": changes.len(),
            "user": {"login": "octo", "id": 11}, "head": {"sha": head}, "base": {"ref": "main"}, "labels": [{"name": LABEL}], "closing": [], "commits": [], "events": [labelled]});
        self.pulls.insert(n, v);
        self.pulls.get_mut(&n).unwrap()
    }

    /// Bring `listing` up to what `pulls` says now, with the events GitHub makes of each change (a
    /// label on or off, a close, a merge, a reopening, a retarget, a draft toggle, a rename; none for
    /// a push) and the pull request touched. The tests change `pulls` directly; this runs before
    /// every request, and asks nothing of its own.
    pub fn sync(&mut self) {
        let wanted: Vec<Pull> = self.pulls.values().map(pull_of).collect();
        for mut w in wanted {
            let l = &mut self.listing;
            let Some(i) = l.pulls.iter().position(|p| p.repo == w.repo && p.number == w.number) else {
                l.clock += 1;
                (w.created, w.updated) = (l.clock, l.clock);
                let on = w.labels.iter().any(|x| x.eq_ignore_ascii_case(LABEL));
                if on && w.labelled_at.is_empty() {
                    w.labelled_at = stamp(l.clock);
                }
                l.pulls.push(w.clone());
                if on {
                    l.event("labeled", REPO, w.number, LABEL);
                }
                continue;
            };
            let old = l.pulls[i].clone();
            let has = |list: &[String], x: &str| list.iter().any(|y| y.eq_ignore_ascii_case(x));
            let mut evs: Vec<(&str, String)> = Vec::new();
            evs.extend(w.labels.iter().filter(|x| !has(&old.labels, x)).map(|x| ("labeled", x.clone())));
            evs.extend(old.labels.iter().filter(|x| !has(&w.labels, x)).map(|x| ("unlabeled", x.clone())));
            if old.open && !w.open {
                evs.push((if w.merged { "merged" } else { "closed" }, String::new()));
            }
            if !old.open && w.open {
                evs.push(("reopened", String::new()));
            }
            if old.base != w.base {
                evs.push(("base_ref_changed", String::new()));
            }
            if old.draft != w.draft {
                evs.push((if w.draft { "convert_to_draft" } else { "ready_for_review" }, String::new()));
            }
            if old.title != w.title {
                evs.push(("renamed", String::new()));
            }
            if w.labelled_at.is_empty() {
                w.labelled_at = if !has(&w.labels, LABEL) { String::new() } else if has(&old.labels, LABEL) { old.labelled_at.clone() } else { stamp(l.clock + 1) };
            } else if has(&old.labels, LABEL) && has(&w.labels, LABEL) && w.labelled_at != old.labelled_at {
                // Taken off and put on again between two looks: GitHub keeps the newer label event.
                evs.push(("labeled", LABEL.to_string()));
            }
            let same = old.labels == w.labels && old.open == w.open && old.merged == w.merged && old.base == w.base && old.draft == w.draft && old.head == w.head && old.title == w.title && old.body == w.body && old.labelled_at == w.labelled_at;
            if same {
                continue;
            }
            l.clock += 1;
            (w.created, w.updated) = (old.created, l.clock);
            l.pulls[i] = w;
            for (kind, label) in evs {
                l.event(kind, REPO, old.number, &label);
            }
        }
    }

    /// A new commit on `main` that changes `changes`, as someone else's push would.
    pub fn push_main(&mut self, changes: &[(&str, &str)]) -> String {
        let tip = self.refs["main"].clone();
        let mut f = self.commits[&tip].files.clone();
        f.extend(changes.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        let sha = self.add(Commit { files: f, parents: vec![tip], message: "pushed".into(), ..Commit::default() });
        self.refs.insert("main".into(), sha.clone());
        sha
    }

    fn ancestors(&self, sha: &str) -> Vec<String> {
        let (mut out, mut todo) = (Vec::new(), vec![sha.to_string()]);
        while let Some(s) = todo.pop() {
            if out.contains(&s) {
                continue;
            }
            if let Some(c) = self.commits.get(&s) {
                todo.extend(c.parents.iter().rev().cloned());
            }
            out.push(s);
        }
        out
    }

    fn add(&mut self, c: Commit) -> String {
        self.next += 1;
        let sha = format!("c{:03}", self.next);
        self.commits.insert(sha.clone(), c);
        sha
    }

    /// The files of `head` merged into `tip`, three ways from their merge base; None: a conflict.
    fn three_way(&self, tip: &str, head: &str) -> Option<Files> {
        let ours = self.ancestors(tip);
        let mb = self.ancestors(head).into_iter().find(|a| ours.contains(a))?;
        let (b, o, t) = (&self.commits[&mb].files, &self.commits[tip].files, &self.commits[head].files);
        let mut out = Files::new();
        for k in b.keys().chain(o.keys()).chain(t.keys()).collect::<BTreeSet<_>>() {
            let (bv, ov, tv) = (b.get(k), o.get(k), t.get(k));
            let v = if ov == tv || tv == bv { ov } else if ov == bv { tv } else { return None };
            if let Some(v) = v {
                out.insert(k.clone(), v.clone());
            }
        }
        Some(out)
    }

    fn merge(&mut self, branch: &str, head: &str, message: &str) -> (u16, Value) {
        let Some(tip) = self.refs.get(branch).cloned() else { return (404, json!({"message": "Base does not exist"})) };
        if self.ancestors(&tip).iter().any(|a| a == head) {
            return (204, Value::Null);
        }
        let Some(out) = self.three_way(&tip, head) else { return (409, json!({"message": "Merge conflict"})) };
        let sha = self.add(Commit { files: out.clone(), parents: vec![tip, head.to_string()], message: message.to_string(), ..Commit::default() });
        self.refs.insert(branch.to_string(), sha.clone());
        (201, json!({"sha": sha, "commit": {"tree": {"sha": tree_id(&out)}}}))
    }

    fn route(&mut self, method: &str, path: &str, query: &BTreeMap<String, String>, body: &Value) -> (u16, Value) {
        let rest = match path.strip_prefix(&format!("/repos/{REPO}")) {
            Some(r) => r.to_string(),
            None => return self.route_other(method, path, body),
        };
        let seg: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
        match (method, seg.as_slice()) {
            ("GET", [""]) => (200, json!({"full_name": REPO, "default_branch": self.default_branch, "permissions": {"admin": false}})),
            (_, ["git", ..]) => self.route_git(method, &seg[1..], query, body),
            ("POST", ["merges"]) => {
                let (b, h, m) = (body["base"].as_str().unwrap_or(""), body["head"].as_str().unwrap_or(""), body["commit_message"].as_str().unwrap_or(""));
                self.merge(b, h, m)
            }
            ("GET", ["commits"]) => {
                let from = query.get("sha").map(|s| self.refs.get(s).cloned().unwrap_or(s.clone())).unwrap_or_default();
                let per: usize = query.get("per_page").and_then(|p| p.parse().ok()).unwrap_or(30);
                let list: Vec<Value> = self.ancestors(&from).into_iter().take(per).map(|s| json!({"sha": s, "commit": {"message": self.commits[&s].message}})).collect();
                (200, json!(list))
            }
            ("GET", ["pulls"]) => {
                let base = query.get("base").cloned().unwrap_or_default();
                let per: usize = query.get("per_page").and_then(|p| p.parse().ok()).unwrap_or(30);
                let page: usize = query.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let open: Vec<Value> = self.pulls.values().filter(|p| p["state"] == "open" && (base.is_empty() || p["base"]["ref"] == base.as_str())).cloned().collect();
                (200, json!(open.into_iter().skip((page - 1) * per).take(per).collect::<Vec<_>>()))
            }
            ("GET", ["pulls", n]) => self.pulls.get(&n.parse().unwrap_or(0)).map(|p| (200, p.clone())).unwrap_or((404, json!({"message": "Not Found"}))),
            ("GET", ["pulls", n, "commits"]) => (200, self.pulls[&n.parse::<u64>().unwrap()]["commits"].clone()),
            ("GET", ["pulls", _, "reviews"]) => (200, json!([])),
            // CI is green on every commit here.
            ("GET", ["commits", sha, "check-runs"]) => (200, json!({"total_count": 1, "check_runs": [{"name": "ci", "head_sha": sha, "status": "completed", "conclusion": "success"}]})),
            // The run of a commit is the push of the branch it is at (the queue's test branch, for a batch): that is
            // what the queue reads as its test.
            ("GET", ["actions", "runs"]) => {
                let sha = query.get("head_sha").cloned().unwrap_or_default();
                let at = self.refs.iter().find(|(b, s)| **s == sha && b.contains("/test/")).map(|(b, _)| b.clone()).unwrap_or_default();
                (200, json!({"total_count": 1, "workflow_runs": [{"id": 1, "name": "ci", "head_sha": sha, "head_branch": at, "event": "push", "status": "completed", "conclusion": "success"}]}))
            }
            ("PATCH", ["pulls", n]) => match self.pulls.get_mut(&n.parse().unwrap_or(0)) {
                Some(p) => {
                    p["state"] = body["state"].clone();
                    (200, p.clone())
                }
                None => (404, json!({"message": "Not Found"})),
            },
            ("PATCH", ["issues", n]) => match self.issues.get_mut(&(REPO.to_string(), n.parse().unwrap_or(0))) {
                Some(s) => {
                    *s = body["state"].as_str().unwrap_or("").to_string();
                    (200, json!({}))
                }
                None => (404, json!({"message": "Not Found"})),
            },
            ("POST", ["issues", n, "comments"]) => {
                self.comments.push((n.parse().unwrap_or(0), body["body"].as_str().unwrap_or("").to_string()));
                (201, json!({"id": self.comments.len()}))
            }
            ("DELETE", ["issues", n, "labels", l]) => {
                if let Some(p) = self.pulls.get_mut(&n.parse().unwrap_or(0)) {
                    p["labels"] = json!(p["labels"].as_array().cloned().unwrap_or_default().into_iter().filter(|x| x["name"].as_str() != Some(l)).collect::<Vec<_>>());
                }
                (200, json!([]))
            }
            ("POST", ["statuses", _]) => (201, json!({})),
            ("GET", ["compare", spec]) => {
                let (base, head) = spec.split_once("...").unwrap_or(("", ""));
                let theirs = self.ancestors(head);
                (200, json!({"behind_by": self.ancestors(base).iter().filter(|a| !theirs.contains(a)).count()}))
            }
            _ => (404, json!({"message": format!("not served by the fake: {method} {path}")})),
        }
    }

    fn route_git(&mut self, method: &str, seg: &[&str], query: &BTreeMap<String, String>, body: &Value) -> (u16, Value) {
        let name = |from: usize| seg[from..].join("/");
        match (method, seg) {
            ("GET", ["ref", "heads", ..]) => match self.refs.get(&name(2)) {
                Some(s) => (200, json!({"object": {"sha": s}})),
                None => (404, json!({"message": "Not Found"})),
            },
            ("GET", ["matching-refs", "heads", ..]) => {
                let prefix = name(2);
                let all: Vec<Value> = self.refs.keys().filter(|b| b.starts_with(&prefix)).map(|b| json!({"ref": format!("refs/heads/{b}")})).collect();
                let per: usize = query.get("per_page").and_then(|p| p.parse().ok()).unwrap_or(30);
                let page: usize = query.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                (200, json!(all.into_iter().skip((page - 1) * per).take(per).collect::<Vec<_>>()))
            }
            ("PATCH", ["refs", "heads", ..]) => {
                let (b, to) = (name(2), body["sha"].as_str().unwrap_or("").to_string());
                let Some(now) = self.refs.get(&b).cloned() else { return (422, json!({"message": "Reference does not exist"})) };
                if body["force"] != json!(true) && !self.ancestors(&to).contains(&now) {
                    return (422, json!({"message": "Update is not a fast forward"}));
                }
                self.refs.insert(b, to.clone());
                (200, json!({"object": {"sha": to}}))
            }
            ("POST", ["refs"]) => {
                let b = body["ref"].as_str().unwrap_or("").trim_start_matches("refs/heads/").to_string();
                if self.refs.contains_key(&b) {
                    return (422, json!({"message": "Reference already exists"}));
                }
                self.refs.insert(b, body["sha"].as_str().unwrap_or("").to_string());
                (201, json!({}))
            }
            ("DELETE", ["refs", "heads", ..]) => match self.refs.remove(&name(2)) {
                Some(_) => (204, Value::Null),
                None => (422, json!({"message": "Reference does not exist"})),
            },
            ("POST", ["commits"]) => {
                let tree = body["tree"].as_str().unwrap_or("");
                let Some(files) = self.commits.values().find(|c| tree_id(&c.files) == tree).map(|c| c.files.clone()) else { return (422, json!({"message": "tree not found"})) };
                let parents = body["parents"].as_array().cloned().unwrap_or_default().iter().filter_map(|p| p.as_str().map(str::to_string)).collect();
                let c = Commit { files, parents, message: body["message"].as_str().unwrap_or("").to_string(), author: body["author"].clone(), committer: body["committer"].clone() };
                (201, json!({"sha": self.add(c)}))
            }
            ("GET", ["commits", sha]) => match self.commits.get(*sha) {
                Some(c) => (200, json!({"sha": sha, "tree": {"sha": tree_id(&c.files)}, "message": c.message})),
                None => (404, json!({"message": "Not Found"})),
            },
            _ => (404, json!({"message": format!("not served by the fake: {method} git/{}", seg.join("/"))})),
        }
    }

    fn route_other(&mut self, method: &str, path: &str, body: &Value) -> (u16, Value) {
        match (method, path) {
            ("POST", "/graphql") => (200, self.graphql(body)),
            ("GET", "/user") => (403, json!({"message": "Resource not accessible by integration"})),
            ("GET", p) if p.starts_with("/users/") => self.users.get(&p["/users/".len()..]).map(|u| (200, u.clone())).unwrap_or((404, json!({"message": "Not Found"}))),
            ("PATCH", p) if p.starts_with("/repos/") && p.contains("/issues/") => {
                let (repo, n) = p["/repos/".len()..].split_once("/issues/").unwrap_or(("", ""));
                match self.issues.get_mut(&(repo.to_string(), n.parse().unwrap_or(0))) {
                    Some(s) => {
                        *s = body["state"].as_str().unwrap_or("").to_string();
                        (200, json!({}))
                    }
                    None => (404, json!({"message": "Not Found"})),
                }
            }
            _ => (404, json!({"message": format!("not served by the fake: {method} {path}")})),
        }
    }

    fn graphql(&mut self, body: &Value) -> Value {
        let (q, vars) = (body["query"].as_str().unwrap_or(""), &body["variables"]);
        if q.contains("viewer") {
            return if self.viewer.is_null() { json!({"errors": [{"message": "no viewer"}]}) } else { json!({"data": {"viewer": self.viewer}}) };
        }
        if q == super::freeze::FREEZE_QUERY {
            return json!({"data": {"repository": {"issues": {"nodes": []}}}});
        }
        // The reviews of a batch's candidates, one alias each: none given, no conversation open.
        if q.contains("latestOpinionatedReviews") {
            let mut repo = serde_json::Map::new();
            for part in q.split(":pullRequest(number:").skip(1) {
                let n: u64 = part.split(')').next().and_then(|x| x.parse().ok()).unwrap_or(0);
                let login = self.pulls.get(&n).map(|p| p["user"]["login"].clone()).unwrap_or(Value::Null);
                repo.insert(format!("p{n}"), json!({"reviewDecision": null, "author": {"login": login}, "latestOpinionatedReviews": {"nodes": []}, "reviewThreads": {"totalCount": 0, "nodes": []}}));
            }
            return json!({"data": {"repository": repo}});
        }
        if q.contains("closingIssuesReferences") {
            let n = vars["n"].as_u64().unwrap_or(0);
            let nodes: Vec<Value> = self.pulls.get(&n).and_then(|p| p["closing"].as_array().cloned()).unwrap_or_default().iter().map(|x| {
                let (repo, num) = (x[0].as_str().unwrap_or(REPO).to_string(), x[1].as_u64().unwrap_or(0));
                let state = self.issues.get(&(repo.clone(), num)).map(|s| s.to_uppercase()).unwrap_or("OPEN".into());
                json!({"number": num, "state": state, "repository": {"nameWithOwner": repo}})
            }).collect();
            return json!({"data": {"repository": {"pullRequest": {"closingIssuesReferences": {"nodes": nodes}}}}});
        }
        if q.contains("updatePullRequestBranch") {
            return self.rebase(vars["pr"].as_str().unwrap_or(""), vars["head"].as_str().unwrap_or(""));
        }
        json!({"errors": [{"message": "query not served by the fake"}]})
    }

    /// `updatePullRequestBranch` with REBASE: the head's change put on `main`'s tip. A refusal is
    /// an error of the mutation's own field, as GitHub gives one.
    fn rebase(&mut self, node: &str, expected: &str) -> Value {
        let refuse = |kind: &str, why: &str| json!({"data": {"updatePullRequestBranch": null}, "errors": [{"type": kind, "path": ["updatePullRequestBranch"], "message": why}]});
        let Some(n) = self.pulls.values().find(|p| p["node_id"] == node).and_then(|p| p["number"].as_u64()) else { return refuse("NOT_FOUND", "no such pull request") };
        let head = self.pulls[&n]["head"]["sha"].as_str().unwrap_or("").to_string();
        if head != expected {
            return refuse("UNPROCESSABLE", "head moved");
        }
        let tip = self.refs["main"].clone();
        let Some(files) = self.three_way(&tip, &head) else { return refuse("UNPROCESSABLE", "conflict") };
        let new = self.add(Commit { files, parents: vec![tip], message: self.commits[&head].message.clone(), ..Commit::default() });
        self.pulls.get_mut(&n).unwrap()["head"]["sha"] = json!(new);
        json!({"data": {"updatePullRequestBranch": {"pullRequest": {"headRefOid": new}}}})
    }
}

/// One of the scripted pull requests as the listing's GitHub holds it: its label time is that of its
/// latest `labeled` event of the queue's label, when it has one.
fn pull_of(v: &Value) -> Pull {
    let text = |x: &Value| x.as_str().unwrap_or("").to_string();
    let labels: Vec<String> = v["labels"].as_array().map(|l| l.iter().filter_map(|x| x["name"].as_str().map(str::to_string)).collect()).unwrap_or_default();
    let labelled_at = v["events"].as_array().into_iter().flatten().filter(|e| e["event"] == "labeled" && e["label"]["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(LABEL))).filter_map(|e| e["created_at"].as_str()).max().unwrap_or("").to_string();
    let state = v["state"].as_str().unwrap_or("open");
    Pull {
        repo: REPO.into(),
        number: v["number"].as_u64().unwrap_or(0),
        base: text(&v["base"]["ref"]),
        draft: v["draft"].as_bool().unwrap_or(false),
        labels,
        created: 0,
        updated: 0,
        head: text(&v["head"]["sha"]),
        open: state == "open",
        merged: v["merged"].as_bool().unwrap_or(false),
        review: None,
        milestone: None,
        title: text(&v["title"]),
        body: v["body"].as_str().map(str::to_string),
        branch: v["head"]["ref"].as_str().map(str::to_string),
        author: text(&v["user"]["login"]),
        labelled_at,
        merge_commit: v["merge_commit_sha"].as_str().filter(|_| v["merged"].as_bool().unwrap_or(false)).map(str::to_string),
    }
}

/// An answer of the listing's GitHub, as the wire carries it.
fn carried(r: Reply) -> WireReply {
    let text = if r.body.is_null() { String::new() } else { r.body.to_string() };
    WireReply { status: r.status, text, heads: super::limit::Heads { etag: r.etag, ..Default::default() } }
}

pub fn files(pairs: &[(&str, &str)]) -> Files {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn tree_id(f: &Files) -> String {
    format!("tree[{}]", f.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(";"))
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(x) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(x);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The wire to a scripted GitHub: what HTTP does to a path (a `#` ends it, a `?` starts the query,
/// each segment is percent-decoded), then the request.
pub struct Line(pub Shared);

impl Wire for Line {
    fn call(&mut self, method: &str, path: &Path, body: Option<&Value>, etag: Option<&str>, _version: Option<&str>) -> super::transport::Outcome {
        use super::transport::Outcome::{Sent, NotSent, MaybeSent};
        let (whole, path) = (path, path.as_str());
        let mut g = self.0.lock().unwrap();
        let body = body.cloned().unwrap_or(Value::Null);
        let write = method != "GET" && !(path == "/graphql" && !body["query"].as_str().unwrap_or("").trim_start().starts_with("mutation"));
        if write && !g.dead && g.die_at == Some(g.writes.len()) {
            g.dead = true;
        }
        if g.dead {
            return NotSent("connection lost: the process died".into());
        }
        let raw = path.split('#').next().unwrap_or("");
        let (p, q) = raw.split_once('?').unwrap_or((raw, ""));
        let p = p.split('/').map(decode).collect::<Vec<_>>().join("/");
        let query: BTreeMap<String, String> = q.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), decode(v))).collect();
        g.requests.push(format!("{method} {p}"));
        match g.fail_at {
            Some((at, 0)) if at + 1 == g.requests.len() => return MaybeSent("connection reset".into()),
            Some((at, status)) if at + 1 == g.requests.len() => return Sent(WireReply { status, text: json!({"message": format!("failed by the fake: {status}")}).to_string(), heads: Default::default() }),
            _ => {}
        }
        if write {
            g.writes.push(format!("{method} {p}"));
            if g.refuse.contains(&format!("{method} {p}")) {
                return Sent(WireReply { status: 403, text: json!({"message": "Resource not accessible by integration"}).to_string(), heads: Default::default() });
            }
        }
        // The shared reader's questions go to the listing's GitHub, brought up to date first.
        let repo = format!("/repos/{REPO}");
        let reader_get = method == "GET" && (p == format!("{repo}/issues") || p == format!("{repo}/issues/events") || p.starts_with(&format!("{repo}/labels/")));
        let q = body["query"].as_str().unwrap_or("");
        let reader_post = method == "POST" && p == "/graphql" && (q == LIST_QUERY || q == CHANGED_QUERY || q == SEARCH_QUERY || q.contains(" p0:pullRequest(number:$n0)"));
        if reader_get || reader_post {
            g.sync();
            let r = if reader_get { g.listing.get(whole, etag) } else { g.listing.graphql(q, &body["variables"]) };
            return Sent(carried(r));
        }
        let (status, v) = g.route(method, &p, &query, &body);
        Sent(WireReply { status, text: if v.is_null() { String::new() } else { v.to_string() }, heads: Default::default() })
    }
}

pub fn writer(g: &Shared, how: How) -> Writer {
    let names = Names { repo: REPO.into(), base: "main".into(), label: LABEL.into(), build_branch: "merge-queue/build/main".into(), test_branch: "merge-queue/test/main".into(), land_branch: "merge-queue/land/main".into() };
    let mut w = Writer(Reader::over(names, Box::new(Line(g.clone())), 0));
    w.0.way.how = how;
    w
}

/// Run `step` once to count its writes; then, for every place between two of them, run it on a
/// fresh GitHub that dies there, run `next` (the next pass) on what was left, and hand the end
/// state to `check` with the place. Returns how many writes the step makes.
pub fn cut_everywhere(fresh: impl Fn() -> GitHub, how: How, step: impl Fn(&mut Writer), next: impl Fn(&mut Writer), check: impl Fn(&GitHub, usize)) -> usize {
    let g: Shared = Arc::new(Mutex::new(fresh()));
    step(&mut writer(&g, how.clone()));
    let n = g.lock().unwrap().writes.len();
    assert!(n > 1, "the step made {n} writes: nothing to cut");
    for k in 1..n {
        let mut g = fresh();
        g.die_at = Some(k);
        let g: Shared = Arc::new(Mutex::new(g));
        step(&mut writer(&g, how.clone()));
        {
            let mut s = g.lock().unwrap();
            assert!(s.dead && s.writes.len() == k, "died before write {k}: {:?}", s.writes);
            (s.dead, s.die_at) = (false, None);
        }
        next(&mut writer(&g, how.clone()));
        check(&g.lock().unwrap(), k);
    }
    n
}
