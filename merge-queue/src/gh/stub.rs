//! A GitHub for the tests: a socket on the loopback address answering from an in-memory model of
//! the repository's git objects, so what the queue sends is a real HTTP request that can be read
//! (the line as the server received it) and counted.
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
pub struct Model {
    /// commit -> (tree, parents)
    pub commits: HashMap<String, (String, Vec<String>)>,
    /// tree -> every file below it: path -> (mode, blob)
    pub trees: HashMap<String, BTreeMap<String, (String, String)>>,
    pub blobs: HashMap<String, Vec<u8>>,
    /// branch name (decoded) -> commit
    pub refs: BTreeMap<String, String>,
    /// The pull requests of the repository, each as GitHub's pull request node (see `node`): what
    /// `pullRequest(number:)` answers, by number, for the question about `mergeable` and for the one
    /// that reads a pull request again. The listing of the labelled ones is not served here: the pass
    /// is handed its list (`labelled::parse` of these nodes, `listed` in the tests).
    pub prs: Vec<Value>,
    /// The body of every GraphQL request, as it was received.
    pub graphql: Vec<Value>,
    /// What the labels of a pull request are, when more than the answer lists (`issues/{n}/labels`).
    pub labels: HashMap<u64, Vec<String>>,
    /// Check runs: id -> (head sha, status, conclusion).
    pub checks: BTreeMap<u64, (String, String, Option<String>)>,
    /// The name of a check run that is not the queue's own (the queue's has none written here).
    pub check_names: BTreeMap<u64, String>,
    /// Comments: (id, pull request, author, body).
    pub comments: Vec<(u64, u64, String, String)>,
    /// Commit statuses written: (commit, context, author).
    pub statuses: Vec<(String, String, String)>,
    /// What `rules/branches/..` answers and the rulesets by id.
    pub rules: Value,
    pub rulesets: HashMap<u64, Value>,
    /// What writing a check run is answered with instead of success.
    pub check_answer: Option<(u16, Value)>,
    /// A request whose target starts with the text is answered with this status and body, whatever it asked.
    pub refuse: Vec<(String, u16, Value)>,
    pub login: String,
    /// Who the token is, as the comments it writes say: the account's id and whether it is a `User` or a `Bot`.
    pub user_id: u64,
    pub user_type: String,
    /// `GET /user` answers 403, as it does for the token of a GitHub App's installation.
    pub user_denied: bool,
    /// The token may edit only the comments it wrote (another account's answer 403).
    pub edits_only_own: bool,
    next: u64,
    /// "METHOD path" of every request, as the server received it.
    pub log: Vec<String>,
}

impl Model {
    fn sha(&mut self) -> String {
        self.next += 1;
        format!("{:040x}", self.next)
    }

    pub fn blob(&mut self, text: &str) -> String {
        let sha = self.sha();
        self.blobs.insert(sha.clone(), text.as_bytes().to_vec());
        sha
    }

    /// A commit of these files on these parents.
    pub fn commit(&mut self, files: &[(&str, &str)], parents: &[&str]) -> String {
        let mut tree = BTreeMap::new();
        for (p, text) in files {
            let b = self.blob(text);
            tree.insert(p.to_string(), ("100644".to_string(), b));
        }
        let (t, c) = (self.sha(), self.sha());
        self.trees.insert(t.clone(), tree);
        self.commits.insert(c.clone(), (t, parents.iter().map(|p| p.to_string()).collect()));
        c
    }

    fn ancestors(&self, c: &str) -> Vec<String> {
        let (mut seen, mut todo) = (Vec::new(), vec![c.to_string()]);
        while let Some(x) = todo.pop() {
            if seen.contains(&x) {
                continue;
            }
            if let Some((_, ps)) = self.commits.get(&x) {
                todo.extend(ps.iter().cloned());
            }
            seen.push(x);
        }
        seen
    }

    fn merge_base(&self, a: &str, b: &str) -> Option<String> {
        let of_a = self.ancestors(a);
        self.ancestors(b).into_iter().find(|x| of_a.contains(x))
    }
}

pub struct Stub {
    pub url: String,
    pub model: Arc<Mutex<Model>>,
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn b64(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            if k <= c.len() {
                out.push(T[(n >> (18 - 6 * k) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// What `commits/{sha}/check-runs` answers: the check runs on the commit, the ones named by `check_name` when it is given.
/// An account as GitHub names it in an answer: the token's own, or another with an id of its own.
fn account(m: &Model, login: &str) -> Value {
    if login == m.login {
        json!({"login": login, "id": m.user_id, "type": m.user_type})
    } else {
        json!({"login": login, "id": 1_000_000 + login.len() as u64, "type": if login.ends_with("[bot]") { "Bot" } else { "User" }})
    }
}

fn check_runs_of(m: &Model, sha: &str, query: &str) -> Value {
    let name = query.split('&').find_map(|kv| kv.strip_prefix("check_name=")).map(|v| v.replace("%20", " "));
    let runs: Vec<Value> = m
        .checks
        .iter()
        .filter(|(_, (s, ..))| s == sha)
        .map(|(id, (_, status, conclusion))| json!({"id": id, "name": m.check_names.get(id).cloned().unwrap_or_else(|| crate::conflict::report::CHECK_NAME.to_string()), "status": status, "conclusion": conclusion}))
        .filter(|r| name.as_deref().is_none_or(|n| r["name"] == n))
        .collect();
    json!({"total_count": runs.len(), "check_runs": runs})
}

/// One pull request as GitHub's `pullRequest` returns it: the fields the queue asks for (those of
/// `labelled::fields!`), and `mergeable`, which only the question about it asks for.
pub fn node(mergeable: &str, extra: Value) -> Value {
    let mut n = json!({"number": 7, "title": "t", "body": "", "isDraft": false, "mergeable": mergeable, "headRefOid": "h1", "headRefName": "feature", "baseRefName": "main", "isCrossRepository": false, "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-02T00:00:00Z", "author": {"login": "alice"}, "headRepository": {"nameWithOwner": "o/r"}, "maintainerCanModify": false, "state": "OPEN", "labels": {"totalCount": 1, "nodes": [{"name": "ready-to-merge"}]}});
    for (k, v) in extra.as_object().cloned().unwrap_or_default() {
        n[k] = v;
    }
    n
}

/// What `pullRequest(number: $n0) ... pullRequest(number: $n1)` answers: each asked number as `p0`, `p1`,
/// the node of that number as it stands (a question that does not ask for the title gets the three
/// fields of the one about `mergeable`), and GitHub's error for one that is not there.
fn pull_requests_by_number(m: &Model, vars: &Value, whole: bool) -> Value {
    let (mut repo, mut errors, mut i) = (serde_json::Map::new(), Vec::new(), 0);
    while let Some(n) = vars[format!("n{i}")].as_u64() {
        match m.prs.iter().find(|p| p["number"] == n) {
            Some(p) if whole => repo.insert(format!("p{i}"), p.clone()),
            Some(p) => repo.insert(format!("p{i}"), json!({"state": p["state"], "headRefOid": p["headRefOid"], "mergeable": p["mergeable"]})),
            None => {
                errors.push(json!({"type": "NOT_FOUND", "path": ["repository", format!("p{i}")], "message": "Could not resolve to a PullRequest"}));
                repo.insert(format!("p{i}"), Value::Null)
            }
        };
        i += 1;
    }
    let mut answer = json!({"data": {"repository": repo}});
    if !errors.is_empty() {
        answer["errors"] = json!(errors);
    }
    answer
}

/// What is asked of GitHub outside `/repos/o/r/...`: GraphQL, who the token is, the repository itself.
fn outside_the_repository(m: &mut Model, method: &str, path: &str, body: &Value, etag: Option<&str>) -> (u16, Value, Option<String>) {
    match (method, path) {
        ("POST", "/graphql") => {
            m.graphql.push(body.clone());
            let query = body["query"].as_str().unwrap_or("");
            if query.contains("pullRequest(number:") {
                (200, pull_requests_by_number(m, &body["variables"], query.contains("title")), None)
            } else if query.contains("issues(first:20") {
                (200, json!({"data": {"repository": {"issues": {"nodes": []}}}}), None)
            } else {
                (200, json!({"errors": [{"message": "this server answers no listing: the pass is handed its list"}]}), None)
            }
        }
        ("GET", "/user") if m.user_denied => (403, json!({"message": "Resource not accessible by integration"}), None),
        ("GET", "/user") => (200, json!({"login": m.login, "id": m.user_id, "type": m.user_type}), None),
        ("GET", "/repos/o/r") => {
            // The repository's own facts, with a tag: asked again with it, it is answered "not modified".
            let tag = "\"repo-1\"".to_string();
            if etag == Some(tag.as_str()) {
                (304, Value::Null, Some(tag))
            } else {
                (200, json!({"permissions": {"admin": false}, "default_branch": "main", "allow_merge_commit": true, "allow_squash_merge": true, "allow_rebase_merge": false}), Some(tag))
            }
        }
        _ => (404, json!({"message": format!("no route {method} {path}")}), None),
    }
}

/// The answer to one request: (status, body, etag).
fn route(m: &mut Model, method: &str, target: &str, body: &Value, etag: Option<&str>) -> (u16, Value, Option<String>) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if let Some((_, status, answer)) = m.refuse.iter().find(|(prefix, ..)| target.starts_with(prefix.as_str())).cloned() {
        return (status, answer, None);
    }
    let Some(rest) = path.strip_prefix("/repos/o/r/") else { return outside_the_repository(m, method, path, body, etag) };
    let part: Vec<&str> = rest.split('/').collect();
    match (method, part.as_slice()) {
        ("GET", ["git", "ref", "heads", name @ ..]) | ("GET", ["git", "refs", "heads", name @ ..]) => match m.refs.get(&decode(&name.join("/"))) {
            Some(sha) => {
                let tag = format!("\"{sha}\"");
                if etag == Some(tag.as_str()) {
                    (304, Value::Null, Some(tag))
                } else {
                    (200, json!({"object": {"sha": sha}}), Some(tag))
                }
            }
            None => (404, json!({"message": "Not Found"}), None),
        },
        ("PATCH", ["git", "refs", "heads", name @ ..]) => {
            let (name, to) = (decode(&name.join("/")), body["sha"].as_str().unwrap_or("").to_string());
            match m.refs.get(&name).cloned() {
                None => (404, json!({"message": "Reference does not exist"}), None),
                Some(at) if body["force"].as_bool() != Some(true) && !m.ancestors(&to).contains(&at) => (422, json!({"message": "Update is not a fast forward"}), None),
                Some(_) => {
                    m.refs.insert(name, to.clone());
                    (200, json!({"object": {"sha": to}}), None)
                }
            }
        }
        ("GET", ["compare", range]) => {
            let (a, b) = range.split_once("...").unwrap_or(("", ""));
            match m.merge_base(a, b) {
                Some(base) => (200, json!({"merge_base_commit": {"sha": base}}), None),
                None => (404, json!({"message": "Not Found"}), None),
            }
        }
        ("GET", ["git", "commits", sha]) => match m.commits.get(*sha) {
            Some((t, _)) => (200, json!({"tree": {"sha": t}}), None),
            None => (404, json!({"message": "Not Found"}), None),
        },
        ("GET", ["git", "trees", sha]) => match m.trees.get(*sha) {
            Some(files) => {
                let list: Vec<Value> = files.iter().map(|(p, (mode, b))| json!({"path": p, "mode": mode, "type": "blob", "sha": b, "size": m.blobs[b].len()})).collect();
                (200, json!({"sha": sha, "truncated": false, "tree": list}), None)
            }
            None => (404, json!({"message": "Not Found"}), None),
        },
        ("GET", ["git", "blobs", sha]) => match m.blobs.get(*sha) {
            Some(b) => (200, json!({"encoding": "base64", "content": b64(b), "size": b.len()}), None),
            None => (404, json!({"message": "Not Found"}), None),
        },
        ("POST", ["git", "trees"]) => {
            let mut files = m.trees.get(body["base_tree"].as_str().unwrap_or("")).cloned().unwrap_or_default();
            for e in body["tree"].as_array().into_iter().flatten() {
                let path = e["path"].as_str().unwrap_or("").to_string();
                if let Some(text) = e["content"].as_str() {
                    let b = m.blob(text);
                    files.insert(path, (e["mode"].as_str().unwrap_or("100644").to_string(), b));
                } else if let Some(sha) = e["sha"].as_str() {
                    files.insert(path, (e["mode"].as_str().unwrap_or("100644").to_string(), sha.to_string()));
                } else {
                    files.remove(&path);
                }
            }
            let t = m.sha();
            m.trees.insert(t.clone(), files);
            (201, json!({"sha": t}), None)
        }
        ("POST", ["git", "commits"]) => {
            let c = m.sha();
            let parents = body["parents"].as_array().into_iter().flatten().filter_map(|p| p.as_str().map(str::to_string)).collect();
            m.commits.insert(c.clone(), (body["tree"].as_str().unwrap_or("").to_string(), parents));
            (201, json!({"sha": c}), None)
        }
        ("POST" | "PATCH", ["check-runs", ..]) if m.check_answer.is_some() => {
            let (s, v) = m.check_answer.clone().unwrap();
            (s, v, None)
        }
        ("POST", ["check-runs"]) => {
            let id = m.log.len() as u64;
            let (sha, status) = (body["head_sha"].as_str().unwrap_or("").to_string(), body["status"].as_str().unwrap_or("").to_string());
            m.checks.insert(id, (sha, status, body["conclusion"].as_str().map(str::to_string)));
            (201, json!({"id": id}), None)
        }
        ("PATCH", ["check-runs", id]) => {
            let id = id.parse::<u64>().unwrap_or(0);
            if let Some(c) = m.checks.get_mut(&id) {
                (c.1, c.2) = (body["status"].as_str().unwrap_or("").to_string(), body["conclusion"].as_str().map(str::to_string));
            }
            (200, json!({"id": id}), None)
        }
        ("GET", ["commits", sha, "check-runs"]) => (200, check_runs_of(&m, sha, query), None),
        ("GET", ["check-runs", id]) => match m.checks.get(&id.parse::<u64>().unwrap_or(0)) {
            Some((sha, status, conclusion)) => (200, json!({"id": id.parse::<u64>().unwrap_or(0), "head_sha": sha, "status": status, "conclusion": conclusion}), None),
            None => (404, json!({"message": "Not Found"}), None),
        },
        ("GET", ["issues", n, "labels"]) => {
            let page: usize = query.split('&').find_map(|kv| kv.strip_prefix("page=")).and_then(|v| v.parse().ok()).unwrap_or(1);
            let all = m.labels.get(&n.parse().unwrap_or(0)).cloned().unwrap_or_default();
            (200, json!(all.iter().skip((page - 1) * 100).take(100).map(|l| json!({"name": l})).collect::<Vec<_>>()), None)
        }
        ("POST", ["statuses", sha]) => {
            let login = m.login.clone();
            m.statuses.push((sha.to_string(), body["context"].as_str().unwrap_or("").to_string(), login));
            (201, json!({}), None)
        }
        ("GET", ["commits", sha, "statuses"]) => (200, json!(m.statuses.iter().filter(|s| s.0 == *sha).map(|s| json!({"context": s.1, "creator": account(&m, &s.2)})).collect::<Vec<_>>()), None),
        ("GET", ["pulls", _]) => (200, json!({"head": {"sha": "h1"}}), None),
        ("GET", ["issues", _]) => (200, json!({"labels": []}), None),
        ("GET", ["issues", n, "comments"]) => {
            let n: u64 = n.parse().unwrap_or(0);
            (200, json!(m.comments.iter().filter(|c| c.1 == n).map(|c| json!({"id": c.0, "user": account(&m, &c.2), "body": c.3})).collect::<Vec<_>>()), None)
        }
        ("POST", ["issues", n, "comments"]) => {
            let id = 1000 + m.comments.len() as u64;
            let login = m.login.clone();
            m.comments.push((id, n.parse().unwrap_or(0), login, body["body"].as_str().unwrap_or("").to_string()));
            (201, json!({"id": id, "user": {"login": m.login, "id": m.user_id, "type": m.user_type}}), None)
        }
        ("PATCH", ["issues", "comments", id]) => {
            let id: u64 = id.parse().unwrap_or(0);
            let (me, only_own) = (m.login.clone(), m.edits_only_own);
            match m.comments.iter_mut().find(|c| c.0 == id) {
                Some(c) if only_own && c.2 != me => (403, json!({"message": "Resource not accessible by integration"}), None),
                Some(c) => {
                    c.3 = body["body"].as_str().unwrap_or("").to_string();
                    (200, json!({"id": id}), None)
                }
                None => (404, json!({"message": "Not Found"}), None),
            }
        }
        ("GET", ["branches", .., "protection"]) => (404, json!({"message": "Branch not protected"}), None),
        ("GET", ["rules", "branches", ..]) => (200, m.rules.clone(), None),
        ("GET", ["rulesets", id]) => match m.rulesets.get(&id.parse().unwrap_or(0)) {
            Some(v) => (200, v.clone(), None),
            None => (404, json!({"message": "Not Found"}), None),
        },
        ("GET", ["actions", "runs"]) => (200, json!({"workflow_runs": []}), None),
        _ => (404, json!({"message": format!("no route {method} {path}")}), None),
    }
}

fn serve(model: Arc<Mutex<Model>>, listener: TcpListener, read_timeout: Duration) {
    for conn in listener.incoming() {
        let Ok(mut s) = conn else { continue };
        // A client that stops in the middle of a request does not stop the server for the rest of the test.
        let _ = s.set_read_timeout(Some(read_timeout));
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            let n = s.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break Some(i + 4);
            }
        };
        let Some(head_end) = head_end else { continue };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let mut lines = head.lines();
        let mut first = lines.next().unwrap_or("").split(' ');
        let (method, target) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
        let header = |name: &str| lines.clone().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string()));
        let want: usize = header("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        while buf.len() < head_end + want {
            let n = s.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body: Value = serde_json::from_slice(&buf[head_end..]).unwrap_or(Value::Null);
        let tag = header("if-none-match");
        let (status, answer, etag) = {
            let mut m = model.lock().unwrap();
            m.log.push(format!("{method} {target}"));
            route(&mut m, &method, &target, &body, tag.as_deref())
        };
        let text = if status == 304 { String::new() } else { answer.to_string() };
        let etag = etag.map(|t| format!("ETag: {t}\r\n")).unwrap_or_default();
        let reply = format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{etag}Content-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
        let _ = s.write_all(reply.as_bytes());
    }
}

impl Stub {
    /// A server that lives until the test process ends.
    pub fn start() -> Stub {
        Stub::start_reading_for(Duration::from_secs(5))
    }

    /// A server that gives up on a client that sends nothing for `read_timeout`, and goes on to the next.
    pub fn start_reading_for(read_timeout: Duration) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let model = Arc::new(Mutex::new(Model { login: "queue-bot".into(), user_id: 77, user_type: "User".into(), rules: json!([]), ..Model::default() }));
        let served = model.clone();
        std::thread::spawn(move || serve(served, listener, read_timeout));
        Stub { url, model }
    }

    pub fn log(&self) -> Vec<String> {
        self.model.lock().unwrap().log.clone()
    }

    /// The comments of pull request 7: (id, author, body).
    pub fn comments_on_7(&self) -> Vec<(u64, String, String)> {
        self.model.lock().unwrap().comments.iter().filter(|c| c.1 == 7).map(|c| (c.0, c.2.clone(), c.3.clone())).collect()
    }

    /// The requests that were made after the first `from` (the path without its query).
    pub fn log_since(&self, from: usize) -> Vec<String> {
        self.log()[from..].iter().map(|l| l.split('?').next().unwrap_or(l).to_string()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_that_stops_in_the_middle_of_a_request_does_not_stop_the_server_for_the_next_one() {
        let stub = Stub::start_reading_for(Duration::from_millis(200));
        // Half a request: the head promises a body that never comes (and the connection is not closed).
        let mut stalled = std::net::TcpStream::connect(stub.url.trim_start_matches("http://")).unwrap();
        stalled.write_all(b"POST /graphql HTTP/1.1\r\nContent-Length: 100\r\n\r\n{").unwrap();
        // A client that sends not even that.
        let _silent = std::net::TcpStream::connect(stub.url.trim_start_matches("http://")).unwrap();
        let t = std::time::Instant::now();
        let mut ok = std::net::TcpStream::connect(stub.url.trim_start_matches("http://")).unwrap();
        ok.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        ok.write_all(b"GET /user HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let mut answer = String::new();
        let _ = ok.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 200") && answer.contains("queue-bot"), "{answer}");
        assert!(t.elapsed() < Duration::from_secs(5), "answered after {:?}", t.elapsed());
    }
}

/// Whose comment is the queue's own, whatever the token: the cases a place that keeps one comment per pull
/// request has to keep to one. `put(stub, me, id, text)` is one run of the place on a reader made afresh (the
/// process was restarted) that was told `me` and the comment `id` it remembered, and says the comment it holds
/// afterwards; `mark` is what its comment carries, `context` the status it writes.
pub fn one_comment_whatever_the_token(mark: &str, context: &str, put: &mut dyn FnMut(&Stub, Option<crate::who::Author>, Option<u64>, &str) -> Option<u64>) {
    use crate::who::Author;
    let text = |t: &str| format!("{t} {mark}");
    let body_of = |s: &Stub, id: u64| s.comments_on_7().into_iter().find(|c| c.0 == id).map(|c| c.2).unwrap_or_default();
    let (reads_of_user, reads_of_repo) = (|s: &Stub| s.log().iter().filter(|l| *l == "GET /user").count(), |s: &Stub| s.log().iter().filter(|l| *l == "GET /repos/o/r").count());

    // A personal token: GET /user answers. The comment is found again when the id and the memory are lost, and a
    // comment of somebody else that carries the same words is neither edited nor a reason not to write.
    let s = Stub::start();
    s.model.lock().unwrap().comments.push((1, 7, "mallory".into(), text("look")));
    let first = put(&s, None, None, &text("one")).unwrap();
    assert_eq!(put(&s, None, None, &text("two")), Some(first), "found again by its author");
    assert_eq!(s.comments_on_7().len(), 2, "{:?}", s.comments_on_7());
    assert_eq!((body_of(&s, 1), body_of(&s, first)), (text("look"), text("two")));

    // An App's token: GET /user answers 403 and the token edits only its own comments. The first comment says who
    // wrote it; with that forgotten too, its comment is a bot's and is tried, never a second one written.
    let s = Stub::start();
    {
        let mut m = s.model.lock().unwrap();
        (m.login, m.user_id, m.user_type, m.user_denied, m.edits_only_own) = ("ci-pool[bot]".into(), 99, "Bot".into(), true, true);
        m.comments.push((1, 7, "mallory".into(), text("look")));
    }
    let first = put(&s, None, None, &text("one")).unwrap();
    assert_eq!(s.comments_on_7().len(), 2, "mallory's comment is tried, refused, and left: {:?}", s.comments_on_7());
    assert_eq!(body_of(&s, 1), text("look"));
    assert_eq!(put(&s, None, None, &text("two")), Some(first), "the id and who it is were lost: its comment is a bot's");
    let me = Some(Author { login: "ci-pool[bot]".into(), id: 99 });
    let before = s.log().len();
    assert_eq!(put(&s, me, None, &text("three")), Some(first), "the id was lost, who it is was kept");
    assert_eq!(s.log_since(before), ["GET /user".to_string(), "GET /repos/o/r/issues/7/comments".to_string(), format!("PATCH /repos/o/r/issues/comments/{first}")], "three requests: who, the comments, the edit");
    assert_eq!((s.comments_on_7().len(), body_of(&s, first)), (2, text("three")));
    assert_eq!(reads_of_user(&s), 3, "once for each run, never for each comment");
    assert_eq!(reads_of_repo(&s), 0, "the repository is not read to tell who writes");

    // GET /user answers 403 and the token is a user: the author of the queue's own status says which is its own.
    let s = Stub::start();
    {
        let mut m = s.model.lock().unwrap();
        m.user_denied = true;
        m.comments.push((1, 7, "mallory".into(), text("look")));
        m.comments.push((2, 7, "queue-bot".into(), text("mine")));
        m.statuses.push(("h1".into(), context.into(), "queue-bot".into()));
    }
    assert_eq!(put(&s, None, None, &text("one")), Some(2), "its own status was written by the account that wrote it");
    assert_eq!((s.comments_on_7().len(), body_of(&s, 1), body_of(&s, 2)), (2, text("look"), text("one")));

    // The token's account changes: the comment it cannot edit any more is left as it is, one new one is written, once.
    let s = Stub::start();
    {
        let mut m = s.model.lock().unwrap();
        (m.login, m.user_id, m.user_type, m.user_denied) = ("old-bot[bot]".into(), 50, "Bot".into(), true);
    }
    let old = put(&s, None, None, &text("v1")).unwrap();
    {
        let mut m = s.model.lock().unwrap();
        (m.login, m.user_id, m.edits_only_own) = ("new-bot[bot]".into(), 51, true);
    }
    let old_me = Some(Author { login: "old-bot[bot]".into(), id: 50 });
    let new = put(&s, old_me, Some(old), &text("v2")).unwrap();
    assert_ne!(new, old);
    assert_eq!((s.comments_on_7().len(), body_of(&s, old), body_of(&s, new)), (2, text("v1"), text("v2")));
    assert_eq!(put(&s, None, Some(new), &text("v3")), Some(new), "the new one is remembered");
    assert_eq!(put(&s, None, None, &text("v4")), Some(new), "and found again: the old one is refused, the new one edited");
    assert_eq!((s.comments_on_7().len(), body_of(&s, old), body_of(&s, new)), (2, text("v1"), text("v4")));

    // The same with a token that can say who it is: the old account's comment is another's, and is not tried.
    let s = Stub::start();
    {
        let mut m = s.model.lock().unwrap();
        (m.login, m.user_id) = ("old-user".into(), 60);
    }
    let old = put(&s, None, None, &text("v1")).unwrap();
    {
        let mut m = s.model.lock().unwrap();
        (m.login, m.user_id, m.edits_only_own) = ("new-user".into(), 61, true);
    }
    let old_me = Some(Author { login: "old-user".into(), id: 60 });
    let new = put(&s, old_me.clone(), Some(old), &text("v2")).unwrap();
    assert_ne!(new, old);
    let before = s.log().len();
    assert_eq!(put(&s, old_me, None, &text("v3")), Some(new), "who it is now comes from GET /user, not from what was kept");
    assert!(!s.log_since(before).iter().any(|l| l.contains(&format!("comments/{old}"))), "the old comment is not even tried: {:?}", s.log_since(before));
    assert_eq!((s.comments_on_7().len(), body_of(&s, old), body_of(&s, new)), (2, text("v1"), text("v3")));
}
