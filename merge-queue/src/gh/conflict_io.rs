//! The GitHub calls behind `crate::conflict`: the objects of a repository over REST (no clone),
//! the settling of a conflict while a batch is built, and the pass that merges the base branch
//! into pull requests GitHub says conflict. Every decision is in `crate::conflict`; what is here
//! is the requests, and the reading of the answers (those parts are tested on written-out answers).
use super::labelled;
use super::wire::{is_queue_branch, ref_url, same_branch, Path, Ref};
use super::{Names, Reader, Writer};
use crate::who::{Found, TRIED};
use crate::conflict::eligible::{Mergeable, Tried};
use crate::conflict::guard::Clock;
use crate::conflict::memory::{Memory, Owed, HOLD, VERSION};
use crate::conflict::report::{Attempt, Outcome, Say, Text, CHECK_NAME, KEPT_MARK};
use crate::conflict::run::{in_batch, Open, Pass, Port, Pushed, Run};
use crate::conflict::tree::{Caps, Change, Entry, Files, Objects};
use crate::conflict::{code, text, LeftCode};
use crate::core::{Hub, Labelled, Pr, PrState};
use crate::keep::{keeper, Keep};
use queue_settings::{Resolver, Settings};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod comments;
mod listing;

/// How often the scan of the labelled pull requests looks again.
const SCAN_EVERY: u64 = 60;

/// How long check runs are left alone after GitHub said the token may not write them (seconds).
const CHECKS_RETRY: u64 = 1800;

/// Settled conflicts of batches the writer remembers, by (the batch so far, the pull request's head).
const SETTLED_KEPT: usize = 64;

/// What the writer that builds batches needs to settle a conflict, and where it leaves what it did.
#[derive(Clone)]
pub struct Shared {
    pub rules: Vec<Resolver>,
    pub caps: Caps,
    /// A pull request that carries this label is left alone.
    pub skip_label: String,
    /// What was tried while a batch was built, until the runner has shown it.
    pub attempts: Arc<Mutex<Vec<Attempt>>>,
    /// What came of a conflict, by (the batch so far, the head of the pull request): the same
    /// two commits are worked out once, however often the batch is built again.
    pub settled: Arc<Mutex<HashMap<(String, String), (Attempt, Option<String>)>>>,
    /// The time the settling of files may take in a pass, batches and pushes together; the runner
    /// starts it again after each pass.
    pub clock: Arc<Clock>,
    /// The pull requests with a file that ran over its time while a batch was built, with the head and
    /// the batch it was settled in: kept in what the passes remember, so a restart does not pay again.
    pub slow: Arc<Mutex<BTreeMap<u64, Tried>>>,
    /// The places for the threads files are settled on: this repository's, under the process's (`guard::Stuck`),
    /// so the files stuck in one repository do not stop the settling of the others.
    pub stuck: Arc<crate::conflict::guard::Stuck>,
}

/// What a pass may spend settling files when nothing says otherwise (seconds).
const SECONDS_PER_PASS: u64 = 20;

impl Default for Shared {
    fn default() -> Shared {
        Shared { rules: Vec::new(), caps: Caps { max_files: 50, max_bytes: 1 << 20 }, skip_label: String::new(), attempts: Arc::default(), settled: Arc::default(), clock: Clock::new(Duration::from_secs(SECONDS_PER_PASS)), slow: Arc::default(), stuck: own_place("") }
    }
}

/// The places of a repository for the threads files are settled on (`""`: the one of a test).
fn own_place(repo: &str) -> Arc<crate::conflict::guard::Stuck> {
    crate::conflict::guard::Stuck::global().place(repo, crate::conflict::guard::STUCK_MAX)
}

impl Shared {
    /// This is the settling of repository `repo`: its files are settled on the places that repository has.
    pub fn placed(mut self, repo: &str) -> Shared {
        self.stuck = own_place(repo);
        self
    }

    pub fn new(rules: Vec<Resolver>, set: &Settings) -> Shared {
        let clock = Clock::new(Duration::from_secs(set.conflict_seconds_per_pass));
        Shared { rules, caps: Caps { max_files: set.conflict_max_files, max_bytes: set.conflict_max_bytes }, skip_label: set.conflict_skip_label.clone(), attempts: Arc::default(), settled: Arc::default(), clock, slow: Arc::default(), stuck: own_place("") }
    }
}

/// An answer without the cache `Reader::get` keeps: blobs and trees are read once and are big. It
/// goes through the reader's one request path, so that a rate limit GitHub said is heard by every
/// request of the pass and a request is not sent while the queue waits for it to end.
fn fetch(w: &mut Writer, path: &Path) -> Result<Value, String> {
    let r = w.0.fetch(path, None);
    if r.status != 200 {
        return Err(r.failure(&format!("GET {path}")));
    }
    Ok(r.body)
}

/// Base64 as GitHub writes it (lines of 60 characters), to bytes.
pub fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    let (mut out, mut acc, mut bits) = (Vec::with_capacity(s.len() * 3 / 4), 0u32, 0u32);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("not base64: {:?}", c as char)),
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

/// The files of a commit from the answer for its recursive tree.
pub fn entries_of(v: &Value) -> Result<Files, String> {
    if v["truncated"].as_bool() == Some(true) {
        return Err("the commit has more files than GitHub lists in one answer".into());
    }
    let mut out = Files::new();
    for e in v["tree"].as_array().ok_or("a tree answer without a list of entries")? {
        if !matches!(e["type"].as_str(), Some("blob" | "commit")) {
            continue;
        }
        let (Some(p), Some(m), Some(s)) = (e["path"].as_str(), e["mode"].as_str(), e["sha"].as_str()) else { continue };
        out.insert(p.to_string(), Entry { mode: m.to_string(), sha: s.to_string(), size: e["size"].as_u64().unwrap_or(0) });
    }
    Ok(out)
}

/// The request that makes a tree from another one and some changes.
pub fn tree_body(base_tree: &str, changes: &[Change]) -> Value {
    let kind = |mode: &str| if mode == "160000" { "commit" } else { "blob" };
    let entries: Vec<Value> = changes
        .iter()
        .map(|c| match c {
            Change::Blob { path, mode, sha } => json!({"path": path, "mode": mode, "type": kind(mode), "sha": sha}),
            Change::Text { path, mode, text } => json!({"path": path, "mode": mode, "type": "blob", "content": text}),
            Change::Delete { path } => json!({"path": path, "mode": "100644", "type": "blob", "sha": Value::Null}),
        })
        .collect();
    json!({"base_tree": base_tree, "tree": entries})
}

/// The state a check has as a commit status, where check runs are not written. An attempt that
/// failed is an error, never a success; an informational result (neutral) is nothing to flag.
pub fn status_state(t: &Text) -> &'static str {
    if t.failed {
        return "error";
    }
    match t.conclusion {
        None => "pending",
        Some("action_required" | "failure") => "failure",
        Some(_) => "success",
    }
}

/// Whether the answer to a request that changes a branch says "not now" and nothing of the branch: GitHub
/// failed (5xx), or asked to wait (429, or a 403 that is its rate limit, `limited`). Only a 403 that is
/// not that, a 404, a 409 and a 422 are about the branch itself.
pub fn for_now(status: u16, limited: bool) -> bool {
    status >= 500 || status == 429 || (status == 403 && limited)
}

/// Whether a refusal of check runs says the token may not write them. A 403 for the rate limit
/// says nothing of the kind: the next call is as good as this one.
pub fn refuses_checks(status: u16, message: &str) -> bool {
    let m = message.to_lowercase();
    status == 403 && !["rate limit", "abuse", "retry", "too many"].iter().any(|w| m.contains(w)) && ["not accessible by", "does not have permission", "insufficient permission", "must have", "only github apps"].iter().any(|w| m.contains(w))
}

/// The git objects of the repository the queue works in, and the writes of a pass.
struct RepoHandle<'a> {
    w: &'a mut Writer,
    trees: HashMap<String, String>,
    /// Check runs are not written until this time (seconds): GitHub said the token may not.
    checks_off: &'a mut u64,
    now: u64,
    /// Where what is remembered is written (none: nowhere, as in a dry run and in most tests).
    store: Option<&'a mut Store>,
    /// The queue's own hub: what its pause, its freezes and its merge windows say about a push
    /// (none: nothing holds a push back, as in most tests).
    hub: Option<&'a mut dyn Hub>,
}

/// Where what the conflict passes remember is kept: `<state_dir>/queue/conflicts/<queue>.json`, written
/// whole (and on the disk before it replaces the old one) and only when it differs from what was
/// written last.
pub struct Store {
    path: String,
    /// What was written or read last (none: nothing yet, so the next save writes).
    saved: Option<Memory>,
    /// There was nothing to read, or nothing that could be: what the queue left open is not known.
    from_nothing: bool,
    /// What the store is written with: a dry run is given the one that has nothing in it that can write.
    keep: &'static dyn Keep,
}

/// How many files of what could not be read are kept beside the store.
const UNREAD_KEPT: usize = 3;

/// What was remembered, from the text of the store, or why it is not that.
pub fn parse_memory(text: &str) -> Result<Memory, String> {
    let mut mem: Memory = serde_json::from_str(text).map_err(|e| if text.trim().is_empty() { "the file is empty".to_string() } else { format!("it is not what the queue writes: {e}") })?;
    if mem.version > VERSION {
        return Err(format!("it was written by a newer ci-pool (format {}; this one reads up to {VERSION})", mem.version));
    }
    mem.version = VERSION;
    Ok(mem)
}

/// The files kept beside `path` of what could not be read, newest first.
pub fn unread_files(path: &str) -> Vec<String> {
    let p = std::path::Path::new(path);
    let (Some(dir), Some(name)) = (p.parent(), p.file_name().and_then(|n| n.to_str())) else { return Vec::new() };
    let prefix = format!("{name}.unread.");
    let mut found: Vec<(u64, String)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().to_string();
            let rest = file.strip_prefix(&prefix)?;
            Some((rest.split('.').next()?.parse().ok()?, file))
        })
        .collect();
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, f)| f).collect()
}

/// Put a store that cannot be read beside itself, where a person finds it, and keep the newest few.
fn set_aside(keep: &dyn Keep, path: &str, now: u64) -> Result<String, String> {
    let mut aside = format!("{path}.unread.{now}");
    let mut n = 1;
    while std::path::Path::new(&aside).exists() {
        n += 1;
        aside = format!("{path}.unread.{now}.{n}");
    }
    let dir = std::path::Path::new(path).parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    let name = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    // The newest are kept, the one set aside now among them: what is older than that goes.
    let mut all: Vec<String> = unread_files(path).into_iter().chain(Some(name(&aside))).collect();
    all.sort_by_key(|f| std::cmp::Reverse(f.rsplit_once(".unread.").and_then(|(_, r)| r.split('.').next()?.parse::<u64>().ok()).unwrap_or(0)));
    let stale: Vec<String> = all.into_iter().skip(UNREAD_KEPT).map(|f| dir.join(f).to_string_lossy().to_string()).collect();
    keep.conflicts_aside(path, &aside, &stale)?;
    Ok(aside)
}

/// What a person is to know of what the conflict passes remember, by queue (the stem of its file):
/// `(queue, needs a look now, words)`. A store that cannot be read, and a hold on pushes that is still
/// running, need a look (the queue goes on by itself, and says so here until the hold is over); what
/// was set aside is only listed. `dir` is the queue's state directory.
pub fn memory_notes(dir: &str, now: u64) -> Vec<(String, bool, String)> {
    let folder = format!("{dir}/conflicts");
    let stems: std::collections::BTreeSet<String> = std::fs::read_dir(&folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            name.strip_suffix(".json").map(str::to_string).or_else(|| name.split_once(".json.unread.").map(|(s, _)| s.to_string()))
        })
        .collect();
    let mut out = Vec::new();
    for stem in stems {
        let path = format!("{folder}/{stem}.json");
        let aside = unread_files(&path);
        let held = match std::fs::read_to_string(&path) {
            Ok(text) => match parse_memory(&text) {
                Ok(m) if m.held(now) => Some(format!("its pushes into pull requests are held for another {} min: what the conflict passes remembered could not be read when it started, so what was pushed last is not known", (m.hold_until - now).div_ceil(60))),
                Ok(_) => None,
                Err(why) => Some(format!("what the conflict passes remember cannot be read ({why}): the next start sets it aside and holds its pushes for an hour")),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(format!("what the conflict passes remember cannot be read ({e})")),
        };
        let kept = (!aside.is_empty()).then(|| format!("what could not be read is kept beside it as {} (the newest {UNREAD_KEPT} are kept; delete them when seen)", aside.join(", ")));
        let urgent = held.is_some();
        let words: Vec<String> = held.into_iter().chain(kept).collect();
        if !words.is_empty() {
            out.push((stem, urgent, words.join("; ")));
        }
    }
    out
}

impl Store {
    /// The store at `path` and what it holds. Nothing there is a first start. What is there and cannot
    /// be read (not what the queue writes, empty, from a newer version) is set aside (a dry run leaves
    /// it where it is), the queue goes on from nothing, and pushes into pull requests are held for
    /// `HOLD` seconds: it is not known what was pushed last, and the caps bound what a start from
    /// nothing may do meanwhile. The third answer says so, once.
    pub fn open(path: String, now: u64, write: bool) -> (Store, Memory, Option<String>) {
        let keep = keeper(write);
        let why = match std::fs::read_to_string(&path) {
            Ok(text) => match parse_memory(&text) {
                Ok(mem) => return (Store { path, saved: Some(mem.clone()), from_nothing: false, keep }, mem, None),
                Err(why) => why,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Store { path, saved: Some(Memory::default()), from_nothing: true, keep }, Memory::default(), None),
            Err(e) => format!("it could not be read: {e}"),
        };
        let (kept, moved) = if !write {
            ("a dry run leaves it where it is".to_string(), false)
        } else {
            match set_aside(keep, &path, now) {
                Ok(aside) => (format!("it is set aside as {aside}"), true),
                Err(e) => (format!("it could not be set aside either ({e})"), false),
            }
        };
        let mem = Memory { hold_until: now + HOLD, ..Memory::default() };
        let mut store = Store { path, saved: None, from_nothing: true, keep };
        // The hold is written in the same step as the move: a restart before the first pass ends finds
        // the hold, not an empty place where the queue would push at once.
        let held = if moved { store.save(&mem).err().map(|e| format!("; the hold could not be written ({e}), so it lasts only until this process ends")) } else { None };
        let note = format!("what the conflict passes remembered could not be read ({why}); {kept}; they go on from nothing, and hold their pushes into pull requests for {} min (batches are still settled){}", HOLD / 60, held.unwrap_or_default());
        (store, mem, Some(note))
    }

    /// Whether this store started from nothing: there was no file, or it could not be read.
    pub fn from_nothing(&self) -> bool {
        self.from_nothing
    }

    pub fn save(&mut self, mem: &Memory) -> Result<(), String> {
        if self.saved.as_ref() == Some(mem) {
            return Ok(());
        }
        let text = serde_json::to_string(mem).map_err(|e| e.to_string())?;
        self.keep.conflicts(&self.path, &text)?;
        self.saved = Some(mem.clone());
        Ok(())
    }
}

impl<'a> RepoHandle<'a> {
    fn new(w: &'a mut Writer, checks_off: &'a mut u64, now: u64) -> RepoHandle<'a> {
        RepoHandle { w, trees: HashMap::new(), checks_off, now, store: None, hub: None }
    }

    fn under(mut self, hub: Option<&'a mut dyn Hub>) -> RepoHandle<'a> {
        self.hub = hub;
        self
    }

    fn saving(mut self, store: &'a mut Store) -> RepoHandle<'a> {
        self.store = Some(store);
        self
    }

    fn repo(&self) -> String {
        self.w.0.names.repo.clone()
    }

    fn tree_of(&mut self, commit: &str) -> Result<String, String> {
        if let Some(t) = self.trees.get(commit) {
            return Ok(t.clone());
        }
        let path = Path::repo(&self.repo()).then("/git/commits").seg(commit);
        let t = fetch(self.w, &path)?["tree"]["sha"].as_str().map(str::to_string).ok_or_else(|| format!("commit {commit} has no tree"))?;
        self.trees.insert(commit.to_string(), t.clone());
        Ok(t)
    }

    fn created(&mut self, what: &str, path: Path, body: Value) -> Result<String, String> {
        let (s, v) = self.w.send("POST", &path, Some(body))?;
        match (s, v["sha"].as_str()) {
            (201, Some(sha)) => Ok(sha.to_string()),
            _ => Err(format!("create {what}: {s} {}", v["message"])),
        }
    }
}

impl Objects for RepoHandle<'_> {
    fn merge_base(&mut self, a: &str, b: &str) -> Result<String, String> {
        let path = Path::repo(&self.repo()).then("/compare").seg(&format!("{a}...{b}")).query("per_page", "1");
        fetch(self.w, &path)?["merge_base_commit"]["sha"].as_str().map(str::to_string).ok_or_else(|| format!("{a} and {b} have no common ancestor"))
    }

    fn files(&mut self, commit: &str) -> Result<Files, String> {
        let tree = self.tree_of(commit)?;
        let path = Path::repo(&self.repo()).then("/git/trees").seg(&tree).query("recursive", "1");
        entries_of(&fetch(self.w, &path)?)
    }

    fn blob(&mut self, sha: &str) -> Result<Vec<u8>, String> {
        let path = Path::repo(&self.repo()).then("/git/blobs").seg(sha);
        let v = fetch(self.w, &path)?;
        let text = v["content"].as_str().ok_or("a blob without content")?;
        match v["encoding"].as_str() {
            Some("base64") => b64_decode(text),
            _ => Ok(text.as_bytes().to_vec()),
        }
    }

    fn tree(&mut self, on: &str, changes: &[Change]) -> Result<String, String> {
        let base = self.tree_of(on)?;
        let path = Path::repo(&self.repo()).then("/git/trees");
        self.created("a tree", path, tree_body(&base, changes))
    }

    fn commit(&mut self, tree: &str, parents: &[String], message: &str) -> Result<String, String> {
        let path = Path::repo(&self.repo()).then("/git/commits");
        self.created("a commit", path, json!({"message": message, "tree": tree, "parents": parents}))
    }

    fn clock(&self) -> Option<Arc<Clock>> {
        Some(self.w.0.conflicts.clock.clone())
    }

    fn stuck(&self) -> Arc<crate::conflict::guard::Stuck> {
        self.w.0.conflicts.stuck.clone()
    }
}

impl RepoHandle<'_> {
    /// The path of the reference the merge commit is written to, when the queue may write to it at
    /// all: never a fork's branch, never the base branch or the default branch (under any spelling).
    fn push_path(&self, pr: &Open) -> Result<Path, String> {
        let names = &self.w.0.names;
        if !pr.head_repo.eq_ignore_ascii_case(&names.repo) {
            return Err(format!("the queue never writes to a fork's branch ({})", code(&pr.head_repo)));
        }
        if pr.facts.head_is_base_or_default || same_branch(&pr.head_ref, &names.base) {
            return Err(format!("the queue never writes to the base or the default branch ({})", code(&pr.head_ref)));
        }
        if pr.facts.own_branch || is_queue_branch(&pr.head_ref, &names.build_branch, &names.test_branch) {
            return Err(format!("the queue never writes to its own build or test branches ({})", code(&pr.head_ref)));
        }
        ref_url(&pr.head_repo, Ref::Write, &pr.head_ref)
    }
}

impl Port for RepoHandle<'_> {
    fn base_sha(&mut self) -> Result<String, String> {
        let b = self.w.0.names.base.clone();
        self.w.0.branch_sha(&b)
    }

    fn guarded(&mut self, pr: &Open) -> Result<Option<String>, String> {
        self.push_path(pr)?;
        Ok(self.w.0.demands(&pr.head_ref, true).guarded())
    }

    fn running(&mut self, sha: &str) -> Result<Option<bool>, String> {
        let runs = self.w.0.run_list(sha)?;
        Ok((!runs.is_empty()).then(|| runs.iter().any(|r| r["status"].as_str() != Some("completed"))))
    }

    fn push(&mut self, pr: &Open, commit: &str) -> Result<Pushed, String> {
        let path = match self.push_path(pr) {
            Ok(p) => p,
            Err(e) => return Ok(Pushed::Refused(e)),
        };
        // The pull request is read again by number (`Hub::fresh`: GitHub's answer now, never what a
        // listing left): it is pushed into only while it is still open, still carries the label (and
        // not the one that opts it out), is still on the base and is at the head the merge was built
        // on. Anything else means the author or a person moved on since: nothing is pushed. A
        // reference update has no compare-and-swap, so a force-push to an ancestor of `commit` in
        // the moments between this read and the update is still undone.
        let (base, label, skip) = (self.w.0.names.base.clone(), self.w.0.names.label.clone(), self.w.0.conflicts.skip_label.clone());
        let has = |l: &Labelled, name: &str| !name.is_empty() && l.labels.iter().any(|n| n.eq_ignore_ascii_case(name));
        match self.w.0.fresh(&[pr.number]) {
            Ok(now) => match now.iter().find(|l| l.number == pr.number) {
                Some(l) if l.state == PrState::Open && l.head == pr.head && same_branch(&l.base, &base) && has(l, &label) && !has(l, &skip) => {}
                _ => return Ok(Pushed::Moved),
            },
            // A read that failed says nothing about the branch: GitHub did not answer, so it is tried again.
            Err(e) => return Err(format!("the pull request could not be read before the push: {}", text(&e))),
        }
        // The last look, right before the branch is updated and after every request this push made (a check
        // run, trees, a commit, the read above): a pause or a freeze made in the meantime holds it. It costs
        // no request (the rules are read from the queue's own file). What was made stays on no branch.
        if let Some(why) = self.held_now(pr) {
            return Ok(Pushed::Held(why));
        }
        let (s, v, limited) = self.w.send_heard("PATCH", &path, Some(json!({"sha": commit, "force": false})))?;
        let message = v["message"].as_str().unwrap_or("").to_string();
        Ok(match s {
            200 => Pushed::Done,
            422 if message.to_lowercase().contains("fast forward") || message.to_lowercase().contains("fast-forward") => Pushed::Moved,
            // GitHub failing or asking to wait is no answer about the branch: it is tried again, as a tree or a
            // commit that could not be made is (and ends as a failure for a person after the same few tries).
            _ if for_now(s, limited) => return Err(format!("update the branch of #{}: {s} {}", pr.number, text(&message))),
            _ => Pushed::Refused(format!("{s} {}", text(&message))),
        })
    }

    fn check(&mut self, sha: &str, t: &Text, replace: Option<u64>) -> Result<Option<u64>, String> {
        let repo = self.repo();
        if self.now >= *self.checks_off {
            let mut body = json!({"name": CHECK_NAME, "head_sha": sha, "output": {"title": t.title, "summary": t.summary}});
            match t.conclusion {
                Some(k) => {
                    body["status"] = json!("completed");
                    body["conclusion"] = json!(k);
                }
                None => body["status"] = json!("in_progress"),
            }
            let (s, v) = match replace {
                Some(id) => self.w.send("PATCH", &Path::repo(&repo).then("/check-runs").num(id), Some(body))?,
                None => self.w.send("POST", &Path::repo(&repo).then("/check-runs"), Some(body))?,
            };
            let message = v["message"].as_str().unwrap_or("");
            match s {
                200 | 201 => return Ok(v["id"].as_u64().or(replace)),
                // Only a refusal that says so turns check runs off, and only for a while.
                403 if refuses_checks(s, message) => *self.checks_off = self.now + CHECKS_RETRY,
                _ => return Err(format!("check run on {sha}: {s} {}", text(message))),
            }
        }
        let body = json!({"state": status_state(t), "context": CHECK_NAME, "description": t.title.chars().take(140).collect::<String>()});
        match self.w.send("POST", &Path::repo(&repo).then("/statuses").seg(sha), Some(body))? {
            (201, _) => Ok(None),
            (s, v) => Err(format!("status on {sha}: {s} {} (the token needs commit statuses: write)", text(v["message"].as_str().unwrap_or("")))),
        }
    }

    fn say(&mut self, pr: u64, s: &Say, kept: Option<u64>) -> Result<Option<u64>, String> {
        match s {
            Say::New(body) => self.write(pr, body).map(|_| None),
            Say::Kept(body) | Say::Collapse(body) => {
                let (mut known, mut maybe) = (kept, Vec::new());
                if known.is_none() {
                    match self.find_kept(pr)? {
                        Found::Ours(id) => known = Some(id),
                        Found::Maybe(others) => maybe = others,
                        Found::No => {}
                    }
                }
                if let Some(id) = known {
                    if self.edit(pr, id, body)? {
                        return Ok(Some(id));
                    }
                }
                if matches!(s, Say::Kept(_)) {
                    // Never a second comment while one that carries the mark can be edited by the token: it is the queue's.
                    for id in maybe.into_iter().take(TRIED) {
                        if self.edit(pr, id, body)? {
                            return Ok(Some(id));
                        }
                    }
                }
                match s {
                    Say::Kept(_) => self.write(pr, body).map(Some),
                    _ => Ok(None),
                }
            }
        }
    }

    fn requests(&self) -> u64 {
        self.w.0.calls
    }

    fn holds(&mut self, open: &[&Open]) -> BTreeMap<u64, String> {
        let Some(hub) = self.hub.as_deref_mut() else { return BTreeMap::new() };
        let prs: Vec<Pr> = open.iter().map(|o| Pr { number: o.number, head_sha: o.head.clone() }).collect();
        crate::core::pushes_held(hub, &prs, self.now)
    }

    fn held_now(&mut self, pr: &Open) -> Option<String> {
        let hub = self.hub.as_deref_mut()?;
        crate::core::push_held_now(hub, &Pr { number: pr.number, head_sha: pr.head.clone() })
    }

    fn persist(&mut self, mem: &Memory) -> Result<(), String> {
        // What was learnt of who writes the comments is kept with the rest.
        let me = self.w.0.me.as_ref().map(crate::who::Author::pair).or_else(|| mem.me.clone());
        self.store.as_mut().map_or(Ok(()), |s| s.save(&Memory { me, ..mem.clone() }))
    }

    fn mergeable(&mut self, open: &[&Open]) -> Result<BTreeMap<u64, Mergeable>, String> {
        self.mergeables(open)
    }

    fn open_checks(&mut self, sha: &str) -> Result<Vec<u64>, String> {
        let path = Path::repo(&self.repo()).then("/commits").seg(sha).then("/check-runs").query("check_name", CHECK_NAME);
        let runs = super::facts::list_all(&mut self.w.0, &path, "check_runs", super::PAGE_LIMIT)?;
        Ok(runs.iter().filter(|r| r["name"].as_str() == Some(CHECK_NAME) && r["status"].as_str() != Some("completed")).filter_map(|r| r["id"].as_u64()).collect())
    }

    fn close(&mut self, owed: &Owed, t: &Text) -> Result<(), String> {
        let path = Path::repo(&self.repo()).then("/check-runs").num(owed.id);
        let a = self.w.0.answer(&path);
        match a.status {
            // It ended in the meantime, or it is gone: nothing is owed.
            200 if a.body["status"].as_str() == Some("completed") => Ok(()),
            404 => Ok(()),
            200 => self.check(&owed.sha, t, Some(owed.id)).map(|_| ()),
            s => Err(format!("check run {}: {s} {}", owed.id, text(a.body["message"].as_str().unwrap_or("")))),
        }
    }
}

impl Writer {
    /// GitHub refused the merge of a pull request into the build branch. By the rules the queue is
    /// given, settle the conflict: the merge commit goes on the build branch and the pull request
    /// is in the batch. Anything it cannot settle stays what it was (the caller decides if the
    /// pull request leaves); what was tried is recorded for the runner to show.
    pub(super) fn on_conflict(&mut self, branch: &str, p: &Pr, tip: &mut String, merged: &mut Vec<u64>) -> Result<(), String> {
        let shared = self.0.conflicts.clone();
        if shared.rules.is_empty() || self.opted_out(p.number, &shared.skip_label) {
            return Ok(());
        }
        // The same two commits are worked out once: a batch built again for them finds the answer.
        let key = (tip.clone(), p.head_sha.clone());
        let known = shared.settled.lock().ok().and_then(|m| m.get(&key).cloned());
        let (a, commit) = match known {
            Some(done) => done,
            None => {
                let (mut gone, base) = (0, self.0.names.base.clone());
                // A file of this head ran over its time in this batch before: it is not settled again
                // (and not paid for again after a restart) until the head or the batch has a new commit.
                let slow = shared.slow.lock().ok().is_some_and(|m| m.get(&p.number).is_some_and(|t| t.head == p.head_sha && t.onto == *tip));
                let done = if slow {
                    let reason = format!("a file of it ran over the time the queue gives to settle one when it was tried on this head and this batch, so it is not tried again until the pull request or {} has a new commit", code(&base));
                    (Attempt { pr: p.number, head: p.head_sha.clone(), onto: tip.clone(), base, lands: crate::conflict::Lands::Batch, outcome: Outcome::Failed { reason, needs_person: true }, files: Vec::new() }, None)
                } else {
                    // Err: not now (the time of this pass is spent, or settlings that ran over are still
                    // running): the build ends here and is made again on a later pass.
                    in_batch(&mut RepoHandle::new(self, &mut gone, 0), &shared.rules, shared.caps, &base, p.number, &p.head_sha, tip)?
                };
                if done.0.files.iter().any(|f| f.left.as_ref().is_some_and(|l| l.code == LeftCode::TooSlow)) {
                    if let Ok(mut m) = shared.slow.lock() {
                        m.insert(p.number, Tried { head: p.head_sha.clone(), onto: tip.clone() });
                    }
                }
                if !matches!(done.0.outcome, Outcome::Failed { needs_person: false, .. }) {
                    if let Ok(mut m) = shared.settled.lock() {
                        if m.len() >= SETTLED_KEPT {
                            m.clear();
                        }
                        m.insert(key, done.clone());
                    }
                }
                done
            }
        };
        if let Some(c) = commit {
            self.point(branch, &c)?;
            *tip = c;
            merged.push(p.number);
        }
        if let Ok(mut list) = shared.attempts.lock() {
            list.push(a);
        }
        Ok(())
    }

    /// The pull request carries the label that keeps the queue's hands off it (unreadable: it does).
    /// Read by number (`Hub::fresh`: what GitHub says now, not what a listing held): one request, as
    /// before, and it answers a pull request the listing does not hold too.
    fn opted_out(&mut self, pr: u64, label: &str) -> bool {
        if label.is_empty() {
            return false;
        }
        let has = |l: &Labelled| l.labels.iter().any(|n| n.eq_ignore_ascii_case(label));
        match self.0.fresh(&[pr]) {
            Ok(v) => v.iter().find(|l| l.number == pr).is_none_or(has),
            Err(e) => {
                self.0.note = Some(e);
                true
            }
        }
    }
}

/// Shows what `on_conflict` tried and merges the base branch into conflicting pull requests, once
/// per tick of the queue it belongs to.
pub struct Runner {
    w: Writer,
    run: Run,
    sink: Arc<Mutex<Vec<Attempt>>>,
    store: Store,
    next_scan: u64,
    /// Check runs are left alone until then (seconds); see `refuses_checks`.
    checks_off: u64,
    /// What the first pass says: what was remembered could not be read.
    notes: Vec<String>,
    /// What the last pass said, so that a pass that says the same again is quiet.
    said: String,
    /// What the batches built since the last pass learned of files that ran over their time.
    slow: Arc<Mutex<BTreeMap<u64, Tried>>>,
    clock: Arc<Clock>,
}

impl Runner {
    /// None when no rule is in force for the repository: nothing is tried and nothing is shown.
    pub fn open(set: &Settings, shared: &Shared, names: Names, token: &str, write: bool, mem_path: String, reads: &labelled::Shared) -> Option<Runner> {
        if shared.rules.is_empty() {
            return None;
        }
        let mut run = Run::new(&names.base, &names.label, write);
        run.rules = shared.rules.clone();
        run.push = set.conflict_push;
        run.update = set.conflict_update_method;
        run.caps = shared.caps;
        (run.per_pass, run.per_hour, run.budget, run.ci_limit) = (set.conflict_push_per_pass, set.conflict_push_per_hour, set.conflict_requests_per_pass, set.timeout_secs);
        (run.per_pr_hour, run.per_pr_day) = (set.conflict_push_per_pr_per_hour, set.conflict_push_per_pr_per_day);
        let (store, mem, note) = Store::open(mem_path, crate::now(), write);
        let me = mem.me.as_ref().map(crate::who::Author::from_pair);
        run.mem = mem;
        // What an earlier run left in progress is not known: the pull requests are looked at for it.
        run.sweep = write && run.push && store.from_nothing();
        if let Ok(mut m) = shared.slow.lock() {
            m.extend(run.mem.slow.iter().map(|(n, t)| (*n, t.clone())));
        }
        // One reader of the process's: what GitHub said of a rate limit holds this part's requests too.
        let mut w = Writer(Reader::new(names, token).sharing(reads));
        // The label that opts a pull request out is read from the same settings the batches use.
        w.0.conflicts = shared.clone();
        w.0.me = me;
        Some(Runner { w, run, sink: shared.attempts.clone(), store, next_scan: 0, checks_off: 0, notes: note.into_iter().collect(), said: String::new(), slow: shared.slow.clone(), clock: shared.clock.clone() })
    }

    /// One pass of a queue's tick, on the labelled pull requests the pass's one shared read holds (the same
    /// read every queue of the repository uses, not a read of its own): what it said is said once, and
    /// what it settled is handed back for the event log.
    pub fn tick(&mut self, hub: &mut dyn crate::core::Hub, queue: &str, t: u64) -> Vec<crate::conflict::run::Done> {
        let list = hub.labelled_all();
        let pass = self.pass(t, list.as_ref().map(|l| l.as_slice()).map_err(Clone::clone), Some(hub));
        let text = pass.said.iter().chain(&pass.errors).cloned().collect::<Vec<_>>().join("\n");
        if !text.is_empty() && text != self.said {
            pass.said.iter().chain(&pass.errors).for_each(|l| crate::say(&format!("{queue}: conflicts: {l}")));
        }
        self.said = text;
        pass.done
    }

    /// One pass. The memory is written when it changed (and never by a dry run): at the points where
    /// losing it would cost a second push or a check left open, and at the end of the pass.
    ///
    /// `hub`: the queue's, which says whether its pause, a freeze or a closed merge window holds a push
    /// back (none: nothing does).
    pub fn pass(&mut self, t: u64, labelled: Result<&[Labelled], String>, hub: Option<&mut dyn Hub>) -> Pass {
        self.run.now = t;
        let mut pass = Pass::default();
        pass.errors.append(&mut self.notes);
        if let Ok(m) = self.slow.lock() {
            self.run.mem.slow.extend(m.iter().map(|(n, t)| (*n, t.clone())));
        }
        self.run.close_owed(&mut RepoHandle::new(&mut self.w, &mut self.checks_off, t).saving(&mut self.store), &mut pass);
        let attempts: Vec<Attempt> = self.sink.lock().map(|mut l| std::mem::take(&mut *l)).unwrap_or_default();
        pass.extend(self.run.batch(&mut RepoHandle::new(&mut self.w, &mut self.checks_off, t), &attempts));
        // What is kept for a pull request goes when it leaves the labelled set, so the set is looked at
        // whenever there is something kept or something to push, and only then. It is the pass's
        // shared list (`labelled`), read once for the whole queue: a list that could not be read is
        // not looked at, and nothing kept for a pull request goes.
        if t >= self.next_scan && (self.run.push || !self.run.mem.is_empty()) {
            self.next_scan = t + SCAN_EVERY;
            let mut gh = RepoHandle::new(&mut self.w, &mut self.checks_off, t).saving(&mut self.store).under(hub.map(|h| -> &mut dyn Hub { h }));
            match labelled.and_then(|list| gh.open_set(list)) {
                Ok(open) => pass.extend(self.run.scan(&mut gh, &open)),
                Err(e) => pass.errors.push(format!("the labelled pull requests could not be read, so the conflicts are not looked at this time: {e}")),
            }
        }
        if let Ok(mut m) = self.slow.lock() {
            *m = self.run.mem.slow.clone();
        }
        if self.run.write {
            if let Err(e) = self.store.save(&self.run.mem) {
                pass.errors.push(e);
            }
        }
        // The time for settling files is that of one pass.
        self.clock.reset();
        if let Some(n) = self.w.0.note.take() {
            pass.errors.push(n);
        }
        pass
    }
}

#[cfg(test)]
mod tests {
    use super::super::stub::node;
    use super::*;
    use crate::conflict::eligible::{Facts, Mergeable, Methods};

    #[test]
    fn base64_as_github_writes_it_is_read_back_and_a_bad_character_is_refused() {
        assert_eq!(b64_decode("aGVsbG8gd29ybGQ=").unwrap(), b"hello world");
        assert_eq!(b64_decode("aGVs\nbG8g\nd29y\nbGQ=\n").unwrap(), b"hello world");
        assert_eq!(b64_decode("").unwrap(), b"");
        assert_eq!(b64_decode("YQ==").unwrap(), b"a");
        assert_eq!(b64_decode("/+8=").unwrap(), vec![0xff, 0xef]);
        assert!(b64_decode("a$b").is_err());
    }

    #[test]
    fn a_recursive_tree_gives_files_with_modes_and_a_cut_list_is_refused() {
        let v = json!({"truncated": false, "tree": [
            {"path": "src", "mode": "040000", "type": "tree", "sha": "t1"},
            {"path": "src/a.rs", "mode": "100644", "type": "blob", "sha": "b1", "size": 12},
            {"path": "run.sh", "mode": "100755", "type": "blob", "sha": "b2"},
            {"path": "vendor/lib", "mode": "160000", "type": "commit", "sha": "c1"},
        ]});
        let f = entries_of(&v).unwrap();
        assert_eq!(f.keys().map(String::as_str).collect::<Vec<_>>(), ["run.sh", "src/a.rs", "vendor/lib"]);
        assert_eq!(f["vendor/lib"], Entry { mode: "160000".into(), sha: "c1".into(), size: 0 });
        assert_eq!(f["src/a.rs"].size, 12);
        assert!(entries_of(&json!({"truncated": true, "tree": []})).unwrap_err().contains("more files"));
        assert!(entries_of(&json!({"message": "Not Found"})).is_err());
    }

    #[test]
    fn a_tree_is_asked_for_by_text_or_blob_and_a_deletion_has_a_null_sha() {
        let body = tree_body("t0", &[Change::Text { path: "a".into(), mode: "100644".into(), text: "x\n".into() }, Change::Blob { path: "b".into(), mode: "100755".into(), sha: "s".into() }, Change::Blob { path: "m".into(), mode: "160000".into(), sha: "c".into() }, Change::Delete { path: "gone".into() }]);
        assert_eq!(
            body,
            json!({"base_tree": "t0", "tree": [
                {"path": "a", "mode": "100644", "type": "blob", "content": "x\n"},
                {"path": "b", "mode": "100755", "type": "blob", "sha": "s"},
                {"path": "m", "mode": "160000", "type": "commit", "sha": "c"},
                {"path": "gone", "mode": "100644", "type": "blob", "sha": null},
            ]})
        );
    }

    #[test]
    fn a_status_stands_in_for_a_check_run_that_is_refused_and_a_failure_is_never_a_success() {
        let t = |conclusion, failed| Text { title: String::new(), summary: String::new(), conclusion, failed };
        assert_eq!((status_state(&t(None, false)), status_state(&t(Some("success"), false)), status_state(&t(Some("neutral"), false)), status_state(&t(Some("action_required"), false))), ("pending", "success", "success", "failure"));
        assert_eq!(status_state(&t(Some("neutral"), true)), "error", "a failed attempt is not reported as a success");
        assert_eq!(status_state(&t(Some("success"), true)), "error");
    }

    #[test]
    fn check_runs_are_given_up_only_when_the_message_says_the_token_may_not_write_them() {
        assert!(refuses_checks(403, "Resource not accessible by integration"));
        assert!(refuses_checks(403, "Resource not accessible by personal access token"));
        assert!(!refuses_checks(403, "API rate limit exceeded for user ID 1"), "a rate limit is not a refusal");
        assert!(!refuses_checks(403, "You have exceeded a secondary rate limit. Please wait a few minutes before you try again."));
        assert!(!refuses_checks(403, "Resource not accessible by integration; retry after 60 seconds"));
        assert!(!refuses_checks(404, "Not Found") && !refuses_checks(401, "Bad credentials") && !refuses_checks(403, ""));
    }

    #[test]
    fn nothing_is_in_force_until_rules_are_given() {
        let s = Shared::default();
        assert!(s.rules.is_empty() && s.skip_label.is_empty() && s.attempts.lock().unwrap().is_empty());
        let set = Settings { conflict_max_files: 3, conflict_max_bytes: 9, conflict_skip_label: "x".into(), ..Settings::default() };
        let s = Shared::new(vec![Resolver { auto: Some(true), ..Resolver::default() }], &set);
        assert_eq!((s.caps.max_files, s.caps.max_bytes, s.skip_label.as_str(), s.rules.len()), (3, 9, "x", 1));
    }

    // The calls over a socket: what `RepoHandle` sends is read as the server received it.
    use super::super::stub::Stub;

    pub(super) fn names() -> Names {
        Names { repo: "o/r".into(), base: "main".into(), label: "ready-to-merge".into(), build_branch: "mq/build".into(), test_branch: "mq/test".into(), land_branch: "mq/land".into() }
    }

    pub(super) fn writer(stub: &Stub) -> Writer {
        Writer(Reader::new(names(), "t").at(&stub.url))
    }

    /// The runner's reader goes to the stub.
    fn aim(r: &mut Runner, stub: &Stub) {
        let (me, own) = (r.w.0.me.clone(), std::mem::replace(&mut r.w.0, Reader::new(names(), "t")));
        r.w.0 = own.at(&stub.url);
        r.w.0.me = me;
    }

    /// What the pass is handed: the pull requests of the model as the shared list holds them.
    fn listed(stub: &Stub) -> Vec<Labelled> {
        stub.model.lock().unwrap().prs.iter().map(|n| labelled::parse(n).unwrap()).collect()
    }

    /// One pass of the runner, handed the list the model holds.
    trait PassOf {
        fn pass_of(&mut self, stub: &Stub, t: u64) -> Pass;
    }

    impl PassOf for Runner {
        fn pass_of(&mut self, stub: &Stub, t: u64) -> Pass {
            let list = listed(stub);
            self.pass(t, Ok(&list), None)
        }
    }

    fn open_at(head: &str, head_ref: &str) -> Open {
        let facts = Facts { draft: false, opted_out: false, author: "alice".into(), fork: false, head_is_base_or_default: false, own_branch: false, methods: Methods { merge: true, squash: true, rebase: false }, mergeable: Mergeable::Conflicting };
        Open { number: 7, head: head.into(), base: "main".into(), labels: vec!["ready-to-merge".into()], head_ref: head_ref.into(), head_repo: "o/r".into(), facts }
    }

    /// base -> head (a branch of the pull request), and a merge commit of the two that is a fast-forward of the head.
    fn branch_world(stub: &Stub, head_ref: &str) -> (String, String, String) {
        let mut m = stub.model.lock().unwrap();
        let base = m.commit(&[("a.txt", "1\n")], &[]);
        let head = m.commit(&[("a.txt", "2\n")], &[&base]);
        let merge = m.commit(&[("a.txt", "3\n")], &[&head, &base]);
        m.refs.insert("main".into(), base.clone());
        m.refs.insert(head_ref.into(), head.clone());
        m.prs = vec![node("CONFLICTING", json!({"headRefOid": head, "headRefName": head_ref}))];
        (base, head, merge)
    }

    #[test]
    fn a_push_goes_to_the_branch_it_names_whatever_characters_the_name_has() {
        // What each name is on the wire: `#` would end the path, `?` start a query, `%` start an escape.
        for (name, on_the_wire) in [("main#x", "main%23x"), ("a?b", "a%3Fb"), ("100%", "100%25"), ("with space", "with%20space"), ("\u{fc}n\u{ef}/\u{e7}", "%C3%BCn%C3%AF/%C3%A7"), ("feature/x#y?z%20", "feature/x%23y%3Fz%2520")] {
            let stub = Stub::start();
            let (base, head, merge) = branch_world(&stub, name);
            let mut w = writer(&stub);
            let mut off = 0;
            let pushed = RepoHandle::new(&mut w, &mut off, 0).push(&open_at(&head, name), &merge).unwrap();
            assert_eq!(pushed, Pushed::Done, "{name}");
            let m = stub.model.lock().unwrap();
            assert_eq!(m.refs[name], merge, "{name}: the branch of the pull request moved");
            assert_eq!(m.refs["main"], base, "{name}: the base branch did not");
            assert_eq!(m.log, ["POST /graphql".to_string(), format!("PATCH /repos/o/r/git/refs/heads/{on_the_wire}")], "{name}: the pull request is read again, and the branch is moved");
        }
    }

    #[test]
    fn a_push_is_refused_before_any_call_for_a_fork_and_for_the_base_or_the_default_branch_under_any_spelling() {
        let stub = Stub::start();
        let (_, head, merge) = branch_world(&stub, "feature");
        let mut w = writer(&stub);
        let mut off = 0;
        let mut gh = RepoHandle::new(&mut w, &mut off, 0);
        let mut fork = open_at(&head, "feature");
        fork.head_repo = "alice/r".into();
        let mut default = open_at(&head, "trunk");
        default.facts.head_is_base_or_default = true;
        let queue_branches = ["merge-queue/build/main", "merge-queue/test/main", "Merge-Queue/Build/release", "merge-queue/build/main-probe", "refs/heads/merge-queue/test/main"];
        for pr in [fork, default, open_at(&head, "main"), open_at(&head, "Main"), open_at(&head, "./main"), open_at(&head, "refs/heads/main"), open_at(&head, "heads/main/")].into_iter().chain(queue_branches.map(|b| open_at(&head, b))) {
            let Pushed::Refused(why) = gh.push(&pr, &merge).unwrap() else { panic!("{} {}", pr.head_repo, pr.head_ref) };
            assert!(why.contains("never writes to"), "{why}");
        }
        assert!(stub.log().is_empty(), "no request was made: {:?}", stub.log());
    }

    #[test]
    fn a_pull_request_that_moved_since_the_merge_was_built_is_read_again_and_left_alone() {
        // What the pull request is now, by what changed since the scan: each is read as GitHub says it now,
        // and the branch is not written to.
        let author_pushed = |m: &mut crate::gh::stub::Model, head: &str| {
            let newer = m.commit(&[("a.txt", "4\n")], &[head]);
            m.prs[0]["headRefOid"] = json!(newer);
        };
        type Change = Box<dyn Fn(&mut crate::gh::stub::Model, &str)>;
        let changes: Vec<(&str, Change)> = vec![
            ("the author pushed", Box::new(author_pushed)),
            ("it was closed", Box::new(|m, _| m.prs[0]["state"] = json!("CLOSED"))),
            ("it was merged", Box::new(|m, _| m.prs[0]["state"] = json!("MERGED"))),
            ("the label was taken off", Box::new(|m, _| m.prs[0]["labels"] = json!({"totalCount": 0, "nodes": []}))),
            ("the label that opts it out was put on", Box::new(|m, _| m.prs[0]["labels"] = json!({"totalCount": 2, "nodes": [{"name": "ready-to-merge"}, {"name": "no-conflict-resolution"}]}))),
            ("its base was changed", Box::new(|m, _| m.prs[0]["baseRefName"] = json!("release"))),
            ("it is gone", Box::new(|m, _| m.prs.clear())),
        ];
        for (what, change) in changes {
            let stub = Stub::start();
            let (_, head, merge) = branch_world(&stub, "feature");
            change(&mut stub.model.lock().unwrap(), &head);
            let before = stub.model.lock().unwrap().refs["feature"].clone();
            let mut w = writer(&stub);
            w.0.conflicts = Shared::new(Vec::new(), &Settings::default());
            let mut off = 0;
            assert_eq!(RepoHandle::new(&mut w, &mut off, 0).push(&open_at(&head, "feature"), &merge).unwrap(), Pushed::Moved, "{what}");
            assert_eq!(stub.model.lock().unwrap().refs["feature"], before, "{what}");
            assert_eq!(stub.log(), ["POST /graphql"], "{what}: read, and no write");
        }
        // A merge that is not a fast-forward of the branch is refused by GitHub, and is a branch that moved too.
        let stub = Stub::start();
        let (base, head, _) = branch_world(&stub, "feature");
        let sideways = stub.model.lock().unwrap().commit(&[("a.txt", "5\n")], &[&base]);
        let mut w = writer(&stub);
        let mut off = 0;
        assert_eq!(RepoHandle::new(&mut w, &mut off, 0).push(&open_at(&head, "feature"), &sideways).unwrap(), Pushed::Moved);
        assert_eq!(stub.model.lock().unwrap().refs["feature"], head);
        // The read that fails is no answer about the branch, GitHub's failing is not a refusal: nothing is pushed, it is
        // a failure that may pass (tried again after a wait), and it is said why.
        let stub = Stub::start();
        let (_, head, merge) = branch_world(&stub, "feature");
        stub.model.lock().unwrap().refuse.push(("/graphql".into(), 500, json!({"message": "boom"})));
        let mut w = writer(&stub);
        let why = RepoHandle::new(&mut w, &mut off, 0).push(&open_at(&head, "feature"), &merge).unwrap_err();
        assert!(why.contains("could not be read before the push") && why.contains("boom"), "{why}");
        assert_eq!(stub.model.lock().unwrap().refs["feature"], head);
    }

    /// `files` conflicting changelogs: each began as one line and both sides added a line to each.
    fn conflicting(stub: &Stub, files: usize) -> (String, String) {
        let mut m = stub.model.lock().unwrap();
        let text = |extra: &str| -> Vec<(String, String)> { (0..files).map(|i| (format!("docs/n{i}.md"), format!("# n{i}\n\n- one\n{extra}"))).collect() };
        let make = |m: &mut crate::gh::stub::Model, v: Vec<(String, String)>, parents: &[&str]| {
            let refs: Vec<(&str, &str)> = v.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
            m.commit(&refs, parents)
        };
        let base = make(&mut m, text(""), &[]);
        let ours = make(&mut m, text("- ours\n"), &[&base]);
        let head = make(&mut m, text("- theirs\n"), &[&base]);
        m.refs.insert("main".into(), ours.clone());
        m.refs.insert("feature".into(), head.clone());
        m.prs = vec![node("CONFLICTING", json!({"headRefOid": head}))];
        (ours, head)
    }

    fn scan_once(stub: &Stub, w: &mut Writer, run: &mut Run) -> usize {
        let before = stub.log().len();
        let mut off = 0;
        let mut gh = RepoHandle::new(w, &mut off, run.now);
        let start = gh.requests();
        let open = gh.open_set(&listed(stub)).unwrap();
        let pass = run.scan(&mut gh, &open);
        assert!(pass.errors.is_empty(), "{:?}", pass.errors);
        assert!(gh.requests() >= start);
        stub.log().len() - before
    }

    #[test]
    fn the_requests_a_conflicting_pull_request_costs_follow_its_files_and_an_unchanged_pass_costs_two() {
        let mut counts = Vec::new();
        for files in [1usize, 10, 50] {
            let stub = Stub::start();
            let (_, head) = conflicting(&stub, files);
            let mut w = writer(&stub);
            let mut run = Run::new("main", "ready-to-merge", true);
            run.push = true;
            run.now = 1_000;
            run.rules = vec![Resolver { paths: Some(vec!["**/*.md".into()]), strategy: Some(queue_settings::Strategy::Union), ..Resolver::default() }];
            let first = scan_once(&stub, &mut w, &mut run);
            let m = stub.model.lock().unwrap();
            let pushed = m.refs["feature"].clone();
            assert_ne!(pushed, head, "{files} files: the merge was pushed");
            assert_eq!(m.commits[&pushed].1.len(), 2);
            let log = m.log.clone();
            drop(m);
            // GitHub now says the pull request is clean and at the pushed commit.
            stub.model.lock().unwrap().prs = vec![node("MERGEABLE", json!({"headRefOid": pushed}))];
            let settled = scan_once(&stub, &mut w, &mut run);
            let unchanged = scan_once(&stub, &mut w, &mut run);
            let blobs = log.iter().filter(|l| l.starts_with("GET /repos/o/r/git/blobs/")).count();
            assert_eq!(blobs, 3 * files, "base, ours and theirs of each file, once");
            counts.push((files, first, settled, unchanged));
            assert_eq!(unchanged, 2, "{files} files: the repository's facts and the base branch, both answered 304: {:?}", &stub.log()[stub.log().len() - 2..]);
        }
        println!("requests (files, the pass that pushes, the pass after it, an unchanged pass): {counts:?}");
        assert_eq!(counts, [(1, 23, 3, 2), (10, 50, 3, 2), (50, 170, 3, 2)], "the totals, without a hub (a real one adds the freezing question: see the next test)");
        assert_eq!(counts[1].1 - counts[0].1, 9 * 3, "each file adds its three blobs and nothing else");
        assert_eq!(counts[2].1 - counts[1].1, 40 * 3);
    }

    #[test]
    fn a_real_hub_adds_one_request_to_the_pass_that_pushes_and_it_is_the_question_whether_the_repository_is_frozen() {
        // The totals are the measured ones of `the_requests_a_conflicting_pull_request_costs_...`, plus that one.
        let mut counts = Vec::new();
        for files in [1usize, 10, 50] {
            let stub = Stub::start();
            conflicting(&stub, files);
            let mut w = writer(&stub);
            let mut run = Run::new("main", "ready-to-merge", true);
            run.push = true;
            run.now = 1_000;
            run.rules = vec![Resolver { paths: Some(vec!["**/*.md".into()]), strategy: Some(queue_settings::Strategy::Union), ..Resolver::default() }];
            let mut hub = ListOnly::of(Ok(std::sync::Arc::new(listed(&stub))));
            hub.asks = Some(Reader::new(names(), "t").at(&stub.url));
            let mut under = |stub: &Stub, w: &mut Writer, run: &mut Run| {
                let before = (stub.log().len(), stub.model.lock().unwrap().graphql.len());
                let mut off = 0;
                let mut gh = RepoHandle::new(w, &mut off, run.now).under(Some(&mut hub));
                let open = gh.open_set(&listed(stub)).unwrap();
                let pass = run.scan(&mut gh, &open);
                assert!(pass.errors.is_empty(), "{:?}", pass.errors);
                let asked = stub.model.lock().unwrap().graphql[before.1..].iter().filter(|g| g["query"].as_str().is_some_and(|q| q.contains("issues(first:20"))).count();
                (stub.log().len() - before.0, asked)
            };
            let first = under(&stub, &mut w, &mut run);
            let pushed = stub.model.lock().unwrap().refs["feature"].clone();
            stub.model.lock().unwrap().prs = vec![node("MERGEABLE", json!({"headRefOid": pushed}))];
            let settled = under(&stub, &mut w, &mut run);
            let unchanged = under(&stub, &mut w, &mut run);
            counts.push((files, first, settled, unchanged));
        }
        // (files, (requests, of them the freezing question)) for the pass that pushes, the pass after it and an unchanged one.
        assert_eq!(counts, [(1, (24, 1), (3, 0), (2, 0)), (10, (51, 1), (3, 0), (2, 0)), (50, (171, 1), (3, 0), (2, 0))]);
    }

    #[test]
    fn a_head_branch_a_ruleset_covers_is_not_written_to_and_one_nothing_covers_is() {
        let stub = Stub::start();
        let (_, head, _) = branch_world(&stub, "feature");
        let mut w = writer(&stub);
        let mut off = 0;
        let pr = open_at(&head, "feature");
        assert_eq!(RepoHandle::new(&mut w, &mut off, 0).guarded(&pr).unwrap(), None);
        {
            let mut m = stub.model.lock().unwrap();
            m.rules = json!([{"type": "update", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 5, "parameters": {}}]);
            m.rulesets.insert(5, json!({"id": 5, "name": "all branches", "enforcement": "active", "current_user_can_bypass": "never"}));
        }
        let mut w = writer(&stub);
        let why = RepoHandle::new(&mut w, &mut off, 0).guarded(&pr).unwrap().expect("a ruleset applies");
        assert!(why.contains("ruleset `all branches` applies to it"), "{why}");
        // The base branch's name is never a branch to push to, so asking about it is an error and not an answer.
        assert!(RepoHandle::new(&mut w, &mut off, 0).guarded(&open_at(&head, "main")).is_err());
    }

    #[test]
    fn only_the_comment_the_queue_wrote_is_found_again_as_its_own() {
        let stub = Stub::start();
        {
            let mut m = stub.model.lock().unwrap();
            m.comments.push((1, 7, "mallory".into(), format!("look {KEPT_MARK}")));
            m.comments.push((2, 7, "queue-bot".into(), format!("mine {KEPT_MARK}")));
            m.comments.push((3, 8, "mallory".into(), format!("look {KEPT_MARK}")));
        }
        let mut w = writer(&stub);
        let mut off = 0;
        assert_eq!(RepoHandle::new(&mut w, &mut off, 0).find_kept(7).unwrap(), Found::Ours(2));
        assert_eq!(RepoHandle::new(&mut w, &mut off, 0).find_kept(8).unwrap(), Found::No, "a comment by somebody else is not adopted, and not edited");
    }

    #[test]
    fn the_kept_comment_is_one_per_pull_request_for_a_personal_token_and_for_an_apps_whatever_is_lost() {
        let mut put = |stub: &Stub, me: Option<crate::who::Author>, id: Option<u64>, body: &str| {
            let mut w = writer(stub);
            w.0.me = me;
            let mut off = 0;
            RepoHandle::new(&mut w, &mut off, 0).say(7, &Say::Kept(body.to_string()), id).unwrap()
        };
        crate::gh::stub::one_comment_whatever_the_token(KEPT_MARK, CHECK_NAME, &mut put);
    }

    #[test]
    fn who_the_queue_writes_as_is_kept_with_what_it_remembers_and_known_again_after_a_restart() {
        let stub = Stub::start();
        let file = StateFile::new("who");
        let mut r = runner(&stub, &file.0);
        assert_eq!(r.w.0.me, None);
        // The answer to the first comment it wrote says who wrote it (an App's token cannot ask GET /user).
        r.w.0.learn(&json!({"id": 5, "user": {"login": "ci-pool[bot]", "id": 99, "type": "Bot"}}));
        let mut off = 0;
        RepoHandle::new(&mut r.w, &mut off, 0).saving(&mut r.store).persist(&Memory::default()).unwrap();
        let again = runner(&stub, &file.0);
        assert_eq!(again.w.0.me, Some(crate::who::Author { login: "ci-pool[bot]".into(), id: 99 }));
        assert!(again.run.mem.is_empty(), "it is not something the pass keeps about a pull request");
        let text = std::fs::read_to_string(&file.0).unwrap();
        assert!(text.contains("ci-pool[bot]"), "{text}");
    }

    #[test]
    fn check_runs_are_given_up_for_a_while_only_when_the_token_may_not_write_them() {
        let stub = Stub::start();
        let t = Text { title: "t".into(), summary: "s".into(), conclusion: Some("success"), failed: false };
        let mut w = writer(&stub);
        let mut off = 0;
        // A rate limit is an error of that call: the next call tries check runs again.
        stub.model.lock().unwrap().check_answer = Some((403, json!({"message": "You have exceeded a secondary rate limit. Please wait a few minutes"})));
        assert!(RepoHandle::new(&mut w, &mut off, 100).check("c1", &t, None).is_err());
        assert_eq!(off, 0, "check runs are not off");
        // GitHub said to wait, and the one place that records it holds this reader's next request.
        assert!(RepoHandle::new(&mut w, &mut off, 100).check("c1", &t, None).unwrap_err().contains("not sent"));
        // (the process's one record is cleared: a second program run would start clean)
        let _ = crate::gh::limit::Limits::for_test();
        let mut w = writer(&stub);
        // The token may not write them: the status stands in, for a while.
        stub.model.lock().unwrap().check_answer = Some((403, json!({"message": "Resource not accessible by integration"})));
        assert_eq!(RepoHandle::new(&mut w, &mut off, 100).check("c1", &t, None).unwrap(), None);
        assert_eq!(off, 100 + CHECKS_RETRY);
        let before = stub.log().len();
        RepoHandle::new(&mut w, &mut off, 200).check("c2", &t, None).unwrap();
        assert_eq!(stub.log()[before..], ["POST /repos/o/r/statuses/c2"], "no check run is asked for while they are off");
        // After the wait they are tried again, and written when the token can.
        stub.model.lock().unwrap().check_answer = None;
        assert!(RepoHandle::new(&mut w, &mut off, 100 + CHECKS_RETRY).check("c3", &t, None).unwrap().is_some());
        assert_eq!(*stub.log().last().unwrap(), "POST /repos/o/r/check-runs");
    }

    #[test]
    fn a_conflict_met_again_with_the_same_two_commits_is_not_worked_out_again() {
        let stub = Stub::start();
        let (ours, head) = conflicting(&stub, 2);
        stub.model.lock().unwrap().refs.insert("mq/build".into(), ours.clone());
        let mut w = writer(&stub);
        w.0.conflicts = Shared::new(vec![Resolver { paths: Some(vec!["**/*.md".into()]), strategy: Some(queue_settings::Strategy::Union), ..Resolver::default() }], &Settings::default());
        let p = Pr { number: 7, head_sha: head };
        let once = |w: &mut Writer| {
            let before = stub.log().len();
            let (mut tip, mut merged) = (ours.clone(), Vec::new());
            w.on_conflict("mq/build", &p, &mut tip, &mut merged).unwrap();
            assert_eq!(merged, [7]);
            stub.log()[before..].to_vec()
        };
        let first = once(&mut w);
        assert!(first.iter().filter(|l| l.contains("/git/blobs/")).count() == 6 && first.len() > 10, "{first:?}");
        let second = once(&mut w);
        assert_eq!(second.len(), 2, "the label that opts a pull request out is read again, and the branch is pointed at the commit made: {second:?}");
        assert!(second[0].starts_with("POST /graphql") && second[1].starts_with("PATCH /repos/o/r/git/refs/heads/mq/build"), "{second:?}");
    }

    fn md_rules() -> Vec<Resolver> {
        vec![Resolver { paths: Some(vec!["**/*.md".into()]), strategy: Some(queue_settings::Strategy::Union), ..Resolver::default() }]
    }

    fn runner(stub: &Stub, path: &str) -> Runner {
        let set = Settings { conflict_push: true, ..Settings::default() };
        runner_with(stub, path, &Shared::new(md_rules(), &set))
    }

    fn runner_with(stub: &Stub, path: &str, shared: &Shared) -> Runner {
        let set = Settings { conflict_push: true, ..Settings::default() };
        let mut r = Runner::open(&set, shared, names(), "t", true, path.into(), &labelled::Shared::default()).unwrap();
        aim(&mut r, stub);
        r
    }

    /// A file of the state directory for one test, gone when it ends.
    struct StateFile(String);

    impl StateFile {
        fn new(tag: &str) -> StateFile {
            let p = std::env::temp_dir().join(format!("ci-pool-conflicts-{}-{tag}.json", std::process::id()));
            let _ = std::fs::remove_file(&p);
            StateFile(p.to_string_lossy().into_owned())
        }
    }

    impl Drop for StateFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(format!("{}.tmp", self.0));
        }
    }

    fn pushes(stub: &Stub) -> usize {
        stub.log().iter().filter(|l| l.starts_with("PATCH /repos/o/r/git/refs/heads/feature")).count()
    }

    #[test]
    fn a_restarted_queue_does_not_push_over_a_merge_that_is_still_being_tested() {
        let stub = Stub::start();
        let file = StateFile::new("restart");
        let (_, head) = conflicting(&stub, 2);
        let mut first = runner(&stub, &file.0);
        let pass = first.pass_of(&stub, 1_000);
        assert!(pass.errors.is_empty(), "{:?}", pass.errors);
        assert_eq!(pushes(&stub), 1);
        let pushed = stub.model.lock().unwrap().refs["feature"].clone();
        assert_ne!(pushed, head);
        let on_disk: Memory = serde_json::from_str(&std::fs::read_to_string(&file.0).expect("the memory was written")).unwrap();
        assert_eq!(on_disk.sent[&7].commit, pushed, "what was pushed is on disk, in the queue's state directory");
        // The queue is restarted. The base has moved on and the pull request, at the merge pushed, conflicts again.
        {
            let mut m = stub.model.lock().unwrap();
            let ours = m.refs["main"].clone();
            let files: Vec<(String, String)> = (0..2).map(|i| (format!("docs/n{i}.md"), format!("# n{i}\n\n- one\n- ours\n- later\n"))).collect();
            let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
            let ours2 = m.commit(&refs, &[&ours]);
            m.refs.insert("main".into(), ours2);
            m.prs = vec![node("CONFLICTING", json!({"headRefOid": pushed}))];
        }
        let checks = |stub: &Stub| stub.log().iter().filter(|l| l.starts_with("POST /repos/o/r/check-runs")).count();
        let before = checks(&stub);
        let mut restarted = runner(&stub, &file.0);
        let pass = restarted.pass_of(&stub, 1_100);
        assert!(pass.errors.is_empty(), "{:?}", pass.errors);
        assert_eq!(pushes(&stub), 1, "its checks have not been seen to end: the next merge waits for them");
        assert_eq!(checks(&stub), before + 1, "and says so, in one check");
        // Without what was on disk, the same queue pushes over it at once.
        let other = StateFile::new("restart-lost");
        let mut forgetful = runner(&stub, &other.0);
        forgetful.pass_of(&stub, 1_100);
        assert_eq!(pushes(&stub), 2);
    }

    #[test]
    fn a_file_that_ran_over_its_time_in_a_batch_is_not_settled_again_for_that_head_and_batch_even_after_a_restart() {
        use crate::conflict::guard::with_file_time;
        let stub = Stub::start();
        let (ours, head) = conflicting(&stub, 2);
        stub.model.lock().unwrap().refs.insert("mq/build".into(), ours.clone());
        let mut w = writer(&stub);
        w.0.conflicts = Shared::new(md_rules(), &Settings::default());
        let p = Pr { number: 7, head_sha: head.clone() };
        let (mut tip, mut merged) = (ours.clone(), Vec::new());
        with_file_time(Duration::ZERO, || w.on_conflict("mq/build", &p, &mut tip, &mut merged)).unwrap();
        assert!(merged.is_empty(), "a file that ran over its time is left, and the pull request is not merged in");
        let attempt = w.0.conflicts.attempts.lock().unwrap().last().cloned().unwrap();
        assert!(attempt.files.iter().any(|f| f.left.as_ref().is_some_and(|l| l.code == LeftCode::TooSlow)), "{attempt:?}");
        assert_eq!(w.0.conflicts.slow.lock().unwrap()[&7], Tried { head: head.clone(), onto: ours.clone() });
        // The queue starts again: what it worked out is gone, what it remembered is not.
        let remembered = w.0.conflicts.slow.lock().unwrap().clone();
        w.0.conflicts = Shared::new(md_rules(), &Settings::default());
        *w.0.conflicts.slow.lock().unwrap() = remembered;
        let before = stub.log().len();
        w.on_conflict("mq/build", &p, &mut tip, &mut merged).unwrap();
        let asked = stub.log()[before..].to_vec();
        assert!(merged.is_empty() && asked.iter().all(|l| !l.contains("/git/blobs/") && !l.contains("/git/trees/")), "no file is read again: {asked:?}");
        let again = w.0.conflicts.attempts.lock().unwrap().last().cloned().unwrap();
        assert!(matches!(&again.outcome, Outcome::Failed { reason, needs_person: true } if reason.contains("not tried again until")), "{again:?}");
        // The batch has a new commit under it: it is a new try, and this time the file is settled.
        let files: Vec<(String, String)> = (0..2).map(|i| (format!("docs/n{i}.md"), format!("# n{i}\n\n- one\n- ours\n- later\n"))).collect();
        let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        let ours2 = stub.model.lock().unwrap().commit(&refs, &[&ours]);
        let mut tip2 = ours2.clone();
        stub.model.lock().unwrap().refs.insert("mq/build".into(), ours2);
        w.on_conflict("mq/build", &p, &mut tip2, &mut merged).unwrap();
        assert_eq!(merged, [7], "{:?}", w.0.conflicts.attempts.lock().unwrap().last());
    }

    #[test]
    fn a_batch_asked_for_while_files_cannot_be_settled_is_not_built_and_is_built_again_later() {
        use crate::conflict::guard::Clock;
        let stub = Stub::start();
        let (ours, head) = conflicting(&stub, 2);
        stub.model.lock().unwrap().refs.insert("mq/build".into(), ours.clone());
        let mut w = writer(&stub);
        w.0.conflicts = Shared::new(md_rules(), &Settings::default());
        let clock: std::sync::Arc<Clock> = w.0.conflicts.clock.clone();
        clock.add(clock.limit());
        let p = Pr { number: 7, head_sha: head };
        let (mut tip, mut merged) = (ours.clone(), Vec::new());
        let e = w.on_conflict("mq/build", &p, &mut tip, &mut merged).unwrap_err();
        assert!(e.contains("is spent"), "{e}");
        assert!(w.0.conflicts.attempts.lock().unwrap().is_empty() && w.0.conflicts.settled.lock().unwrap().is_empty(), "nothing is said or cached for it");
        // The runner's pass ends it: the next batch has the time of a new pass.
        let file = StateFile::new("clock");
        let mut r = runner_with(&stub, &file.0, &w.0.conflicts);
        r.pass_of(&stub, 1_000);
        assert!(!clock.over(), "a new pass starts the clock again");
        w.on_conflict("mq/build", &p, &mut tip, &mut merged).unwrap();
        assert_eq!(merged, [7]);
    }

    #[test]
    fn what_the_batches_learned_of_slow_files_is_kept_with_the_rest_and_comes_back_after_a_restart() {
        let stub = Stub::start();
        let file = StateFile::new("slow");
        let (ours, head) = conflicting(&stub, 2);
        let shared = Shared::new(md_rules(), &Settings { conflict_push: true, ..Settings::default() });
        shared.slow.lock().unwrap().insert(7, Tried { head: head.clone(), onto: ours.clone() });
        shared.slow.lock().unwrap().insert(99, Tried { head: "x".into(), onto: "y".into() });
        let mut first = runner_with(&stub, &file.0, &shared);
        first.pass_of(&stub, 1_000);
        let on_disk: Memory = serde_json::from_str(&std::fs::read_to_string(&file.0).unwrap()).unwrap();
        assert_eq!(on_disk.slow.keys().copied().collect::<Vec<_>>(), [7], "kept for the pull request that carries the label, dropped for the one that does not");
        let again = Shared::new(md_rules(), &Settings { conflict_push: true, ..Settings::default() });
        let _second = runner_with(&stub, &file.0, &again);
        assert_eq!(again.slow.lock().unwrap().get(&7), Some(&Tried { head, onto: ours }));
    }

    /// A file of the state directory that does not read, in one of the ways a file can fail to.
    fn unreadable(tag: &str, content: &str) -> StateFile {
        let f = StateFile::new(tag);
        std::fs::write(&f.0, content).unwrap();
        f
    }

    fn aside_of(f: &StateFile) -> Vec<String> {
        unread_files(&f.0)
    }

    impl Drop for Asides {
        fn drop(&mut self) {
            for a in unread_files(&self.0) {
                let _ = std::fs::remove_file(std::path::Path::new(&self.0).with_file_name(a));
            }
        }
    }

    /// Removes what was set aside beside a state file.
    struct Asides(String);

    #[test]
    fn what_the_passes_remembered_and_cannot_be_read_is_set_aside_and_the_queue_goes_on_holding_its_pushes_for_an_hour() {
        let cases = [("corrupt", "{\"tried\": {\"7\": "), ("empty", ""), ("not a memory", "[1, 2, 3]"), ("newer", "{\"version\": 99, \"tried\": {}}")];
        for (what, content) in cases {
            let f = unreadable(&format!("unread-{}", what.replace(' ', "-")), content);
            let _clean = Asides(f.0.clone());
            let (store, mem, note) = Store::open(f.0.clone(), 5_000, true);
            assert!(store.from_nothing(), "{what}");
            let note = note.unwrap_or_else(|| panic!("{what}: nothing was said"));
            assert!(note.contains("could not be read") && note.contains("set aside as") && note.contains("hold their pushes") && note.contains("60 min"), "{what}: {note}");
            assert_eq!(mem.hold_until, 5_000 + HOLD, "{what}: pushes are held for an hour");
            assert!(mem.held(5_000) && mem.held(5_000 + HOLD - 1) && !mem.held(5_000 + HOLD), "{what}");
            assert!(mem.is_empty(), "{what}: from nothing, and the hold alone is not something kept for a pull request");
            // The file is where a person finds it, with what it said.
            let aside = aside_of(&f);
            assert_eq!(aside.len(), 1, "{what}: {aside:?}");
            assert_eq!(std::fs::read_to_string(std::path::Path::new(&f.0).with_file_name(&aside[0])).unwrap(), content);
            // The hold is on disk in the same step as the move, before any pass has ended: a restart
            // at once finds it (and says nothing more), and does not push into anybody.
            let on_disk = parse_memory(&std::fs::read_to_string(&f.0).unwrap_or_else(|e| panic!("{what}: the hold was not written: {e}"))).unwrap();
            assert_eq!(on_disk.hold_until, 5_000 + HOLD, "{what}");
            assert!(!std::path::Path::new(&format!("{}.tmp", f.0)).exists(), "{what}");
            let (again_store, again, quiet) = Store::open(f.0.clone(), 5_100, true);
            assert!(quiet.is_none() && again.hold_until == 5_000 + HOLD && !again_store.from_nothing(), "{what}");
        }
    }

    #[test]
    fn a_dry_run_leaves_what_could_not_be_read_where_it_is_and_a_file_that_is_not_there_is_a_first_start() {
        let f = unreadable("unread-dry", "{ no");
        let (_, mem, note) = Store::open(f.0.clone(), 5_000, false);
        assert!(note.unwrap().contains("a dry run leaves it where it is") && mem.held(5_000));
        assert_eq!(std::fs::read_to_string(&f.0).unwrap(), "{ no");
        assert!(aside_of(&f).is_empty());
        let none = StateFile::new("unread-none");
        let (store, mem, note) = Store::open(none.0.clone(), 5_000, true);
        assert!(note.is_none() && !mem.held(5_000) && mem == Memory::default());
        assert!(store.from_nothing(), "there is nothing to say of what an earlier run left open, so it is looked for");
        assert!(!std::path::Path::new(&none.0).exists(), "a first start writes nothing before it has something");
        let readable = StateFile::new("unread-fine");
        std::fs::write(&readable.0, serde_json::to_string(&Memory::default()).unwrap()).unwrap();
        assert!(!Store::open(readable.0.clone(), 5_000, true).0.from_nothing());
    }

    #[test]
    fn only_the_newest_three_of_what_could_not_be_read_are_kept() {
        let f = StateFile::new("unread-three");
        let _clean = Asides(f.0.clone());
        for (i, now) in [100u64, 200, 300, 400, 500].into_iter().enumerate() {
            std::fs::write(&f.0, format!("not a memory {i}")).unwrap();
            let (_, _, note) = Store::open(f.0.clone(), now, true);
            assert!(note.is_some());
        }
        let kept = aside_of(&f);
        assert_eq!(kept.len(), 3, "{kept:?}");
        assert!(kept[0].ends_with(".500") && kept[2].ends_with(".300"), "newest first: {kept:?}");
        // Two in the same second do not overwrite each other.
        std::fs::write(&f.0, "again").unwrap();
        Store::open(f.0.clone(), 500, true);
        std::fs::write(&f.0, "and again").unwrap();
        Store::open(f.0.clone(), 500, true);
        let texts: Vec<String> = aside_of(&f).iter().map(|a| std::fs::read_to_string(std::path::Path::new(&f.0).with_file_name(a)).unwrap()).collect();
        assert_eq!(texts.len(), 3);
        assert!(texts.contains(&"and again".to_string()) && texts.contains(&"again".to_string()), "{texts:?}");
    }

    #[test]
    fn a_memory_is_written_with_its_version_whole_and_a_failed_write_leaves_the_old_one() {
        let f = StateFile::new("versioned");
        let (mut store, mut mem, _) = Store::open(f.0.clone(), 1, true);
        mem.sent.insert(7, crate::conflict::memory::Sent { commit: "c".into(), at: 9 });
        store.save(&mem).unwrap();
        let text = std::fs::read_to_string(&f.0).unwrap();
        assert!(text.contains(&format!("\"version\":{VERSION}")), "{text}");
        assert!(!std::path::Path::new(&format!("{}.tmp", f.0)).exists(), "no half-written file is left beside it");
        assert_eq!(parse_memory(&text).unwrap(), mem);
        // A file from before there was a version is read as the first.
        assert_eq!(parse_memory("{\"tried\": {}}").unwrap(), Memory::default());
        assert!(parse_memory("{\"version\": 2}").is_err() == (VERSION < 2));
        // The disk refuses (the tmp file's name is taken by a directory): the error says where, and the old file stands.
        std::fs::create_dir(format!("{}.tmp", f.0)).unwrap();
        mem.sent.insert(8, crate::conflict::memory::Sent { commit: "d".into(), at: 9 });
        let e = store.save(&mem).unwrap_err();
        std::fs::remove_dir(format!("{}.tmp", f.0)).unwrap();
        assert!(e.contains("could not be written") && e.contains(&f.0), "{e}");
        assert_eq!(std::fs::read_to_string(&f.0).unwrap(), text, "the old file is whole");
    }

    #[test]
    fn a_restart_that_cannot_read_its_memory_says_so_once_pushes_nothing_for_an_hour_and_then_pushes() {
        let stub = Stub::start();
        let f = unreadable("unread-runner", "{ truncated");
        let _clean = Asides(f.0.clone());
        conflicting(&stub, 2);
        let t = crate::now();
        let mut r = runner(&stub, &f.0);
        let pass = r.pass_of(&stub, t);
        assert!(pass.errors.iter().any(|e| e.contains("could not be read") && e.contains("hold their pushes")), "{:?}", pass.errors);
        assert_eq!(pushes(&stub), 0, "nothing is pushed while it is not known what was pushed last");
        assert!(pass.said.iter().any(|s| s.contains("held for another")), "{:?}", pass.said);
        let later = r.pass_of(&stub, t + 120);
        assert!(!later.errors.iter().any(|e| e.contains("could not be read")), "said once: {:?}", later.errors);
        assert_eq!(pushes(&stub), 0);
        let after = r.pass_of(&stub, t + HOLD + 120);
        assert!(after.errors.is_empty(), "{:?}", after.errors);
        assert_eq!(pushes(&stub), 1, "an hour on, it pushes again");
    }

    #[test]
    fn a_second_start_before_the_first_pass_ended_still_holds_its_pushes() {
        let stub = Stub::start();
        let f = unreadable("unread-twice", "{ truncated");
        let _clean = Asides(f.0.clone());
        conflicting(&stub, 2);
        let t = crate::now();
        // The first start sets the file aside and is stopped before it has run a pass.
        drop(runner(&stub, &f.0));
        let mut second = runner(&stub, &f.0);
        let pass = second.pass_of(&stub, t);
        assert!(!pass.errors.iter().any(|e| e.contains("could not be read")), "the first start said it: {:?}", pass.errors);
        assert!(pass.said.iter().any(|s| s.contains("held for another")), "{:?}", pass.said);
        assert_eq!(pushes(&stub), 0, "nothing is pushed while it is not known what was pushed last");
    }

    /// An own check left in progress on `head`, and others that must stay as they are.
    fn seed_checks(stub: &Stub, head: &str) {
        let mut m = stub.model.lock().unwrap();
        m.checks.insert(9001, (head.into(), "in_progress".into(), None));
        m.checks.insert(9002, (head.into(), "in_progress".into(), None));
        m.check_names.insert(9002, "some other ci".into());
        m.checks.insert(9003, (head.into(), "completed".into(), Some("success".into())));
        m.checks.insert(9004, ("not-a-head".into(), "in_progress".into(), None));
    }

    fn checks_now(stub: &Stub) -> Vec<(u64, String, Option<String>)> {
        stub.model.lock().unwrap().checks.iter().filter(|(id, _)| (9001..=9004).contains(*id)).map(|(id, c)| (*id, c.1.clone(), c.2.clone())).collect()
    }

    #[test]
    fn a_first_start_finishes_the_queues_own_checks_left_in_progress_on_the_labelled_heads_and_nothing_else() {
        let stub = Stub::start();
        let file = StateFile::new("sweep-first");
        let (_, head) = conflicting(&stub, 1);
        seed_checks(&stub, &head);
        let mut r = runner(&stub, &file.0);
        assert!(r.run.sweep);
        let pass = r.pass_of(&stub, crate::now());
        assert!(pass.errors.is_empty(), "{:?}", pass.errors);
        assert_eq!(
            checks_now(&stub),
            [(9001, "completed".into(), Some("neutral".into())), (9002, "in_progress".into(), None), (9003, "completed".into(), Some("success".into())), (9004, "in_progress".into(), None)],
            "the queue's own that was open on a head is finished; another tool's, an ended one and one on no head are not touched"
        );
        let listed = stub.log().iter().filter(|l| l.contains("/commits/") && l.contains("/check-runs")).count();
        assert_eq!(listed, 1, "one list for the one labelled pull request");
        // A later start has a memory: it looks at nothing.
        let before = stub.log().len();
        runner(&stub, &file.0).pass_of(&stub, crate::now() + 1_000);
        assert!(stub.log()[before..].iter().all(|l| !(l.contains("/commits/") && l.contains("/check-runs"))), "{:?}", &stub.log()[before..]);
    }

    #[test]
    fn a_start_that_could_not_read_its_memory_holds_its_pushes_and_still_finishes_what_it_left_open() {
        let stub = Stub::start();
        let f = unreadable("sweep-unread", "{ cut");
        let _clean = Asides(f.0.clone());
        let (_, head) = conflicting(&stub, 1);
        seed_checks(&stub, &head);
        let mut r = runner(&stub, &f.0);
        let pass = r.pass_of(&stub, crate::now());
        assert!(pass.errors.iter().any(|e| e.contains("could not be read")), "{:?}", pass.errors);
        assert_eq!(pushes(&stub), 0);
        assert_eq!(checks_now(&stub)[0], (9001, "completed".into(), Some("neutral".into())));
        assert_eq!(checks_now(&stub)[1].1, "in_progress");
    }

    #[test]
    fn a_dry_run_and_a_queue_that_does_not_push_look_at_no_check() {
        let stub = Stub::start();
        let (_, head) = conflicting(&stub, 1);
        seed_checks(&stub, &head);
        let set = Settings { conflict_push: false, ..Settings::default() };
        let shared = Shared::new(md_rules(), &set);
        let file = StateFile::new("sweep-nopush");
        let mut r = Runner::open(&set, &shared, names(), "t", true, file.0.clone(), &labelled::Shared::default()).unwrap();
        aim(&mut r, &stub);
        assert!(!r.run.sweep);
        r.pass_of(&stub, crate::now());
        let dry = StateFile::new("sweep-dry");
        let mut d = Runner::open(&Settings { conflict_push: true, ..Settings::default() }, &shared, names(), "t", false, dry.0.clone(), &labelled::Shared::default()).unwrap();
        assert!(!d.run.sweep, "a dry run writes nothing");
        aim(&mut d, &stub);
        d.pass_of(&stub, crate::now());
        assert!(checks_now(&stub).iter().filter(|c| c.1 == "in_progress").count() == 3, "{:?}", checks_now(&stub));
    }

    #[test]
    fn a_read_of_the_labelled_set_that_fails_forgets_nothing_and_says_so() {
        let stub = Stub::start();
        let file = StateFile::new("failed-read");
        let mut seeded = Memory::default();
        for n in 1..=3 {
            seeded.tried.insert(n, crate::conflict::eligible::Tried { head: "h".into(), onto: "o".into() });
            seeded.sent.insert(n, crate::conflict::memory::Sent { commit: "c".into(), at: 5 });
        }
        std::fs::write(&file.0, serde_json::to_string(&seeded).unwrap()).unwrap();
        let before = std::fs::read(&file.0).unwrap();
        stub.model.lock().unwrap().refs.insert("main".into(), "c0".into());
        // The pass's shared list could not be read: no list, not a short one.
        let mut r = runner(&stub, &file.0);
        let pass = r.pass(1_000, Err("GitHub said no".into()), None);
        assert!(pass.errors.iter().any(|e| e.contains("could not be read") && e.contains("GitHub said no")), "{:?}", pass.errors);
        assert_eq!(r.run.mem, seeded, "not one of the three that are no longer on the list was forgotten");
        assert_eq!(std::fs::read(&file.0).unwrap(), before, "and nothing was written");
        // The repository's own facts that cannot be read are the same: the scan is not done on a guess.
        stub.model.lock().unwrap().refuse.push(("/repos/o/r".into(), 500, json!({"message": "boom"})));
        let mut broken = runner(&stub, &file.0);
        broken.next_scan = 0;
        let pass = broken.pass_of(&stub, 1_050);
        assert!(pass.errors.iter().any(|e| e.contains("could not be read")), "{:?}", pass.errors);
        assert_eq!(broken.run.mem, seeded);
        // The read works the next time, and the list that is complete is what says who left.
        stub.model.lock().unwrap().refuse.clear();
        stub.model.lock().unwrap().prs = vec![node("MERGEABLE", json!({"number": 2}))];
        let mut again = runner(&stub, &file.0);
        again.next_scan = 0;
        again.pass_of(&stub, 1_100);
        assert_eq!(again.run.mem.tried.keys().copied().collect::<Vec<_>>(), [2]);
    }

    /// A hub that answers only what the conflict pass asks of it: the pass's shared list, and what the
    /// queue's rules say (its pause, its freezes and its merge windows) and of which pull requests.
    struct ListOnly {
        list: Result<std::sync::Arc<Vec<Labelled>>, String>,
        rules: crate::core::Rules,
        /// What the last look before a push reads again (none: nothing newer than `rules`), and how many
        /// of those looks see nothing newer first.
        later: Option<(crate::core::Rules, u64)>,
        later_after: usize,
        looks: usize,
        asked_rules: usize,
        /// Answers the freezing question through a reader of the stub, as every real hub does (none: nobody is frozen).
        asks: Option<Reader>,
    }

    impl ListOnly {
        fn of(list: Result<std::sync::Arc<Vec<Labelled>>, String>) -> ListOnly {
            ListOnly { list, rules: Default::default(), later: None, later_after: 0, looks: 0, asked_rules: 0, asks: None }
        }
    }

    impl crate::core::Hub for ListOnly {
        fn labelled_all(&mut self) -> Result<std::sync::Arc<Vec<Labelled>>, String> {
            self.list.clone()
        }
        fn rules(&mut self) -> Result<crate::core::Rules, String> {
            self.asked_rules += 1;
            Ok(self.rules.clone())
        }
        fn frozen(&mut self) -> Result<Option<String>, String> {
            self.asks.as_mut().map_or(Ok(None), |r| r.frozen())
        }
        fn rules_now(&mut self) -> Result<Option<(crate::core::Rules, u64)>, String> {
            self.looks += 1;
            Ok(if self.looks <= self.later_after { None } else { self.later.clone() })
        }
        fn facts(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, crate::core::Facts>, String> {
            Ok(crate::gh::freeze::facts_in(&self.labelled_all()?, prs))
        }
        fn ready(&mut self) -> Result<Vec<Pr>, String> {
            unreachable!("the conflict pass does not ask which pull requests are ready")
        }
        fn base_branch(&self) -> String {
            "main".into()
        }
        fn queue_label(&self) -> String {
            "ready-to-merge".into()
        }
        fn fresh(&mut self, _: &[u64]) -> Result<Vec<Labelled>, String> {
            unreachable!("the conflict pass reads a pull request again through its own reader")
        }
        fn checks(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
            unreachable!()
        }
        fn runs(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
            unreachable!()
        }
        fn going(&mut self, _: &str) -> Result<bool, String> {
            unreachable!()
        }
        fn base_sha(&mut self) -> Result<String, String> {
            unreachable!()
        }
        fn tree(&mut self, _: &str) -> Result<String, String> {
            unreachable!()
        }
        fn build(&mut self, _: &str, _: &[Pr]) -> Result<(String, Vec<u64>), String> {
            unreachable!()
        }
        fn start_test(&mut self, _: &str, _: usize) -> Result<(), String> {
            unreachable!()
        }
        fn fast_forward(&mut self, _: &str, _: crate::core::MoveToken) -> Result<bool, String> {
            unreachable!()
        }
        fn eject(&mut self, _: u64, _: &str) -> Result<(), String> {
            unreachable!()
        }
        fn retry(&mut self, _: &str) -> Result<bool, String> {
            unreachable!()
        }
        fn call_off(&mut self, _: &str) -> Result<(), String> {
            unreachable!()
        }
    }

    #[test]
    fn a_tick_hands_the_pass_the_hubs_shared_list_and_a_list_that_could_not_be_read_is_said_once_and_skips_the_scan() {
        let stub = Stub::start();
        let file = StateFile::new("tick");
        conflicting(&stub, 2);
        let mut r = runner(&stub, &file.0);
        // The pass's list is the hub's: the runner reads no listing, and pushes into the one it is told of.
        let mut hub = ListOnly::of(Ok(std::sync::Arc::new(listed(&stub))));
        let done = r.tick(&mut hub, "o/r@main", 1_000);
        assert_eq!(pushes(&stub), 1, "{:?}", stub.log());
        assert_eq!(done.len(), 1, "{done:?}");
        assert!(!stub.log().iter().any(|l| l.contains("/pulls") || l.contains("search")), "no listing of its own: {:?}", stub.log());
        // The hub's read failed: nothing is looked at, nothing is forgotten, and it is said once.
        let mut broken = ListOnly::of(Err("GitHub said no".into()));
        r.next_scan = 0;
        let before = stub.log().len();
        assert!(r.tick(&mut broken, "o/r@main", 1_100).is_empty());
        assert!(r.said.contains("GitHub said no") && r.said.contains("could not be read"), "{}", r.said);
        assert!(stub.log()[before..].iter().all(|l| !l.contains("GET /repos/o/r/git/ref/heads/main")), "no scan on no list: {:?}", &stub.log()[before..]);
        let said = r.said.clone();
        r.next_scan = 0;
        r.tick(&mut broken, "o/r@main", 1_200);
        assert_eq!(r.said, said, "the same words again are not said again");
    }

    #[test]
    fn the_queues_pause_a_freeze_and_a_closed_merge_window_hold_a_push_back_and_it_is_made_when_they_lift() {
        use crate::core::rules::{rules_for, Book, PauseRec};
        use crate::schedule::{parse_instant, Zone};
        let rules = |toml: &str| rules_for(&toml::from_str(toml).unwrap(), &Book::default(), "o/r", "main").unwrap();
        let at = |t: &str| parse_instant(t, &Zone::UTC).unwrap();
        let stub = Stub::start();
        let (_, head) = conflicting(&stub, 1);
        stub.model.lock().unwrap().prs = vec![node("CONFLICTING", json!({"headRefOid": head, "labels": {"totalCount": 2, "nodes": [{"name": "ready-to-merge"}, {"name": "release"}]}}))];
        let file = StateFile::new("held");
        let mut r = runner(&stub, &file.0);
        let mut hub = ListOnly::of(Ok(std::sync::Arc::new(listed(&stub))));
        let tick = |r: &mut Runner, hub: &mut ListOnly, t: u64| {
            r.next_scan = 0;
            r.tick(hub, "o/r@main", t)
        };
        let wrote = |stub: &Stub| stub.log().iter().filter(|l| l.starts_with("POST /repos/o/r/git/") || l.starts_with("PATCH /repos/o/r/git/refs")).count();
        // Paused: nothing is read of the files, nothing is written, and the words are the queue's own.
        hub.rules = crate::core::Rules { pause: Some(PauseRec { repo: None, base: None, reason: "incident".into(), since: 1 }), ..Default::default() };
        assert!(tick(&mut r, &mut hub, at("2026-12-19T10:00:00Z")).is_empty());
        assert_eq!((pushes(&stub), wrote(&stub)), (0, 0), "{:?}", stub.log());
        assert!(r.said.contains("the merge queue is paused: incident"), "{}", r.said);
        // A freeze that names the pull request holds it too (it carries the label `release`).
        hub.rules = rules("[[freeze]]\nreason = \"release\"\nlabels = [\"release\"]\n");
        tick(&mut r, &mut hub, at("2026-12-24T19:00:00Z"));
        assert_eq!((pushes(&stub), wrote(&stub)), (0, 0), "{:?}", stub.log());
        assert!(r.said.contains("frozen: release"), "{}", r.said);
        // A merge window that is closed (it is a Saturday) holds it.
        let window = "[[schedule]]\nname = \"weekdays\"\nauthors = [\"alice\"]\ndays = \"Mon-Fri\"\nhours = \"09:00-11:00\"\n";
        hub.rules = rules(window);
        tick(&mut r, &mut hub, at("2026-12-19T10:00:00Z"));
        assert_eq!((pushes(&stub), wrote(&stub)), (0, 0), "{:?}", stub.log());
        assert!(r.said.contains("the merge window of weekdays is closed"), "{}", r.said);
        assert!(r.run.mem.tried.is_empty() && r.run.mem.sent.is_empty(), "a hold is nothing that happened to the pull request: {:?}", r.run.mem);
        // The window opens (a Monday, 09:00), and a freeze that names other pull requests is no hold: it is pushed into.
        hub.rules = rules(&format!("{window}[[freeze]]\nreason = \"other\"\nlabels = [\"hotfix\"]\n"));
        let done = tick(&mut r, &mut hub, at("2026-12-21T09:00:00Z"));
        assert_eq!(pushes(&stub), 1, "{:?}", stub.log());
        assert_eq!(done.len(), 1);
        assert!(hub.asked_rules >= 4, "the rules were asked of the hub at every pass: {}", hub.asked_rules);
    }

    #[test]
    fn a_pause_made_after_the_pass_began_holds_the_push_at_the_last_look_before_anything_is_written() {
        use crate::core::rules::PauseRec;
        let stub = Stub::start();
        conflicting(&stub, 1);
        let file = StateFile::new("last-look");
        let mut r = runner(&stub, &file.0);
        let mut hub = ListOnly::of(Ok(std::sync::Arc::new(listed(&stub))));
        // What the pass read first says nothing stops it; the last look, a moment later, reads a pause.
        hub.later = Some((crate::core::Rules { pause: Some(PauseRec { repo: None, base: None, reason: "deploy".into(), since: 1 }), ..Default::default() }, 1_000));
        assert!(r.tick(&mut hub, "o/r@main", 1_000).is_empty());
        assert_eq!(pushes(&stub), 0, "{:?}", stub.log());
        assert!(!stub.log().iter().any(|l| l.starts_with("POST /repos/o/r/check-runs") || l.starts_with("POST /repos/o/r/git/commits")), "no check was opened and no commit made: {:?}", stub.log());
        assert!(r.said.contains("not pushed now") && r.said.contains("the merge queue is paused: deploy"), "{}", r.said);
        assert!(r.run.mem.tried.is_empty() && r.run.mem.owed.is_empty(), "{:?}", r.run.mem);
        hub.later = None;
        r.next_scan = 0;
        r.tick(&mut hub, "o/r@main", 1_100);
        assert_eq!(pushes(&stub), 1, "{:?}", stub.log());
    }

    #[test]
    fn a_pause_made_between_the_first_look_and_the_branch_update_stops_the_update_and_leaves_the_commit_on_no_branch() {
        use crate::core::rules::PauseRec;
        let stub = Stub::start();
        let (_, head) = conflicting(&stub, 1);
        let file = StateFile::new("second-look");
        let mut r = runner(&stub, &file.0);
        let mut hub = ListOnly::of(Ok(std::sync::Arc::new(listed(&stub))));
        // The first look (before the check is opened) sees nothing; the second, after the commit is made and the pull
        // request read again, sees a pause: four requests went out in between.
        hub.later = Some((crate::core::Rules { pause: Some(PauseRec { repo: None, base: None, reason: "deploy".into(), since: 1 }), ..Default::default() }, 1_000));
        hub.later_after = 1;
        assert!(r.tick(&mut hub, "o/r@main", 1_000).is_empty());
        assert_eq!(hub.looks, 2, "asked before the check was opened and again before the update");
        let log = stub.log();
        assert!(log.iter().any(|l| l.starts_with("POST /repos/o/r/check-runs")), "the first look let it go on: {log:?}");
        assert!(log.iter().any(|l| l.starts_with("POST /repos/o/r/git/commits")), "the commit was made: {log:?}");
        assert_eq!(pushes(&stub), 0, "and the branch was not updated: {log:?}");
        assert!(stub.model.lock().unwrap().refs["feature"] == head, "the branch is where it was");
        assert!(r.said.contains("waits") && r.said.contains("the merge queue is paused: deploy"), "{}", r.said);
        assert!(r.run.mem.tried.is_empty() && r.run.mem.sent.is_empty() && r.run.mem.hour.is_empty() && r.run.mem.owed.is_empty(), "{:?}", r.run.mem);
        let opened = |s: &Stub| s.log().iter().filter(|l| l.starts_with("POST /repos/o/r/check-runs")).count();
        assert_eq!(opened(&stub), 1);
        // The pause is lifted: the next pass settles and pushes it.
        hub.later = None;
        r.next_scan = 0;
        let done = r.tick(&mut hub, "o/r@main", 1_100);
        assert_eq!(pushes(&stub), 1, "{:?}", stub.log());
        assert_eq!(done.len(), 1);
    }

    #[test]
    fn only_a_failure_of_githubs_or_a_request_to_wait_is_taken_for_not_now() {
        for s in [500, 502, 503, 504, 599] {
            assert!(for_now(s, false), "{s}");
        }
        assert!(for_now(429, false) && for_now(403, true));
        for s in [200, 201, 301, 403, 404, 409, 410, 422] {
            assert!(!for_now(s, false), "{s} is about the branch");
        }
        assert!(!for_now(404, true) && !for_now(422, true), "a limit is a 403 or a 429, whatever else the headers say");
    }

    #[test]
    fn the_answers_to_the_update_of_a_branch_are_told_apart_not_now_from_about_the_branch() {
        use crate::conflict::activity::Settled;
        #[derive(Debug, PartialEq)]
        enum Is {
            /// GitHub failed or asked to wait: a failure that may pass, tried again after a wait.
            Again,
            /// An answer about the branch: a failure for a person, until the head or the base moves.
            Refused,
            /// The branch moved on.
            Moved,
        }
        let cases = [
            (500, "Server Error", Is::Again),
            (502, "Bad Gateway", Is::Again),
            (503, "Service Unavailable", Is::Again),
            (504, "Gateway Timeout", Is::Again),
            (429, "Too Many Requests", Is::Again),
            (403, "You have exceeded a secondary rate limit. Please wait a few minutes before you try again.", Is::Again),
            (403, "Resource not accessible by integration", Is::Refused),
            (404, "Not Found", Is::Refused),
            (409, "Reference cannot be updated", Is::Refused),
            (422, "Validation Failed", Is::Refused),
            (422, "Update is not a fast forward", Is::Moved),
        ];
        let stub = Stub::start();
        conflicting(&stub, 1);
        for (n, (status, message, is)) in cases.into_iter().enumerate() {
            stub.model.lock().unwrap().refuse = vec![("/repos/o/r/git/refs/heads/feature".into(), status, json!({"message": message}))];
            // each case is a run of its own: the process's one record of limits starts clean
            let _ = crate::gh::limit::Limits::for_test();
            let file = StateFile::new(&format!("update-{n}"));
            let mut r = runner(&stub, &file.0);
            let pass = r.pass_of(&stub, 1_000);
            let what = format!("{status} {message}");
            assert_eq!(pass.done.len(), 1, "{what}: {pass:?}");
            let mem = &r.run.mem;
            assert!(mem.sent.is_empty() && mem.hour.is_empty(), "{what}: nothing was pushed, so nothing waits to be tested and no push is counted: {mem:?}");
            match is {
                Is::Again => {
                    assert_eq!(pass.done[0].settled, Settled::Failed, "{what}");
                    assert_eq!(mem.failed.get(&7).map(|f| f.tries), Some(1), "{what}: a try with a wait after it: {mem:?}");
                    assert!(!mem.tried.contains_key(&7), "{what}: not given up for this head and base: {mem:?}");
                }
                Is::Refused => {
                    assert_eq!(pass.done[0].settled, Settled::Failed, "{what}");
                    assert!(mem.failed.is_empty() && mem.tried.contains_key(&7), "{what}: left until the head or the base moves: {mem:?}");
                }
                Is::Moved => {
                    assert_eq!(pass.done[0].settled, Settled::MovedOn, "{what}");
                    assert!(mem.failed.is_empty() && mem.tried.is_empty(), "{what}: {mem:?}");
                }
            }
        }
        // The same few tries as a tree or a commit that could not be made, and then a person: bounded.
        stub.model.lock().unwrap().refuse = vec![("/repos/o/r/git/refs/heads/feature".into(), 502, json!({"message": "Bad Gateway"}))];
        let file = StateFile::new("update-bounded");
        let mut r = runner(&stub, &file.0);
        let mut at = 1_000;
        for _ in 0..20 {
            let pass = r.pass_of(&stub, at);
            at += 7_200;
            r.next_scan = 0;
            if pass.done.first().is_some_and(|d| r.run.mem.tried.contains_key(&d.pr)) {
                break;
            }
        }
        assert!(r.run.mem.tried.contains_key(&7) && r.run.mem.failed.is_empty(), "after its tries it is a failure for a person: {:?}", r.run.mem);
    }

    #[test]
    fn a_rate_limit_heard_anywhere_in_the_process_holds_the_pass_and_one_this_pass_meets_is_heard_by_the_rest() {
        use super::super::limit::Decision;
        // Another reader of the process heard GitHub say it limits requests: this pass sends nothing.
        let stub = Stub::start();
        conflicting(&stub, 1);
        let reads = labelled::Shared::default();
        reads.observe("core", Decision { secs: 60, why: "GitHub's rate limit on `core`: held for the test".into(), all: false, fallback: false, note: None }, crate::gh::clock::Mono::now());
        let set = Settings { conflict_push: true, ..Settings::default() };
        let file = StateFile::new("limit-held");
        let mut r = Runner::open(&set, &Shared::new(md_rules(), &set), names(), "t", true, file.0.clone(), &reads).unwrap();
        aim(&mut r, &stub);
        let pass = r.pass_of(&stub, crate::now());
        assert!(stub.log().is_empty(), "nothing was sent while the wait lasts: {:?}", stub.log());
        assert!(pass.errors.iter().any(|e| e.contains("not sent") || e.contains("rate limit")), "{:?}", pass.errors);
        assert_eq!(pushes(&stub), 0);
        // This pass meets the limit itself: the first answer that says so is recorded in the one place, and the
        // requests after it are not sent.
        let stub = Stub::start();
        conflicting(&stub, 1);
        stub.model.lock().unwrap().refuse.push(("/repos/o/r".into(), 429, json!({"message": "You have exceeded a secondary rate limit"})));
        let reads = labelled::Shared::default();
        let file = StateFile::new("limit-met");
        let mut r = Runner::open(&set, &Shared::new(md_rules(), &set), names(), "t", true, file.0.clone(), &reads).unwrap();
        aim(&mut r, &stub);
        let pass = r.pass_of(&stub, crate::now());
        assert!(pass.errors.iter().any(|e| e.contains("could not be read")), "{:?}", pass.errors);
        assert!(reads.blocks("core", crate::gh::clock::Mono::now()).is_some(), "the wait is recorded where every reader looks");
        let sent = stub.log().len();
        r.next_scan = 0;
        r.pass_of(&stub, crate::now() + 10);
        assert_eq!(stub.log().len(), sent, "the next pass sends nothing while the wait lasts: {:?}", stub.log());
        assert_eq!(pushes(&stub), 0);
    }

    #[test]
    fn a_check_a_stopped_queue_left_in_progress_is_closed_by_the_next_and_one_that_ended_is_not_touched() {
        let stub = Stub::start();
        let file = StateFile::new("owed");
        {
            let mut m = stub.model.lock().unwrap();
            m.refs.insert("main".into(), "c0".into());
            m.checks.insert(5, ("h5".into(), "in_progress".into(), None));
            m.checks.insert(6, ("h6".into(), "completed".into(), Some("success".into())));
        }
        let mut seeded = Memory::default();
        for (n, id) in [(5u64, 5u64), (6, 6), (7, 99)] {
            seeded.owed.insert(n, Owed { sha: format!("h{id}"), id });
        }
        std::fs::write(&file.0, serde_json::to_string(&seeded).unwrap()).unwrap();
        let mut r = runner(&stub, &file.0);
        let pass = r.pass_of(&stub, 1_000);
        assert!(pass.errors.is_empty(), "{:?}", pass.errors);
        let m = stub.model.lock().unwrap();
        assert_eq!(m.checks[&5], ("h5".into(), "completed".into(), Some("neutral".into())), "the one left open is finished");
        assert_eq!(m.checks[&6].2.as_deref(), Some("success"), "the one that ended keeps its conclusion");
        assert_eq!(m.log.iter().filter(|l| l.starts_with("PATCH /repos/o/r/check-runs/")).count(), 1);
        drop(m);
        assert!(r.run.mem.owed.is_empty(), "the one that is gone is not owed either");
        let on_disk: Memory = serde_json::from_str(&std::fs::read_to_string(&file.0).unwrap()).unwrap();
        assert!(on_disk.owed.is_empty());
        let before = stub.log().len();
        runner(&stub, &file.0).pass_of(&stub, 2_000);
        assert!(stub.log()[before..].iter().all(|l| !l.contains("check-runs")), "closed once: {:?}", &stub.log()[before..]);
    }

    #[test]
    fn the_label_that_opts_a_pull_request_out_is_the_one_the_settings_name_for_the_scan_too() {
        for (labels, pushed) in [(json!(["ready-to-merge"]), 1), (json!(["ready-to-merge", "no-conflict-resolution"]), 0)] {
            let stub = Stub::start();
            let file = StateFile::new("opt-out");
            let (_, head) = conflicting(&stub, 1);
            let nodes: Vec<Value> = labels.as_array().unwrap().iter().map(|l| json!({"name": l})).collect();
            stub.model.lock().unwrap().prs = vec![node("CONFLICTING", json!({"headRefOid": head, "labels": {"totalCount": nodes.len(), "nodes": nodes}}))];
            let pass = runner(&stub, &file.0).pass_of(&stub, 1_000);
            assert!(pass.errors.is_empty(), "{:?}", pass.errors);
            assert_eq!(pushes(&stub), pushed, "{labels}");
        }
    }

    /// Against real GitHub, by hand: `CI_POOL_LIVE_REPO=owner/name cargo test live_ -- --ignored --nocapture`.
    /// Reads a commit's files and a blob, asks for open pull requests, and (with `CI_POOL_LIVE_WRITE=1`)
    /// makes one tree and one commit that no branch points at, and reads the tree back.
    #[test]
    #[ignore]
    fn live_reads_of_objects_and_the_pull_request_query_and_one_unreferenced_commit() {
        let Ok(repo) = std::env::var("CI_POOL_LIVE_REPO") else { return };
        let token = super::super::token("").unwrap();
        let names = Names { repo: repo.clone(), base: std::env::var("CI_POOL_LIVE_BASE").unwrap_or_else(|_| "main".into()), label: "ready-to-merge".into(), build_branch: "unused".into(), test_branch: "unused".into(), land_branch: "unused".into() };
        let mut w = Writer(Reader::new(names, &token));
        let mut off = 0;
        let mut gh = RepoHandle::new(&mut w, &mut off, 0);
        let head = gh.base_sha().unwrap();
        let files = gh.files(&head).unwrap();
        let (path, entry) = files.iter().find(|(p, e)| e.mode == "100644" && p.ends_with(".md")).expect("a markdown file");
        let blob = gh.blob(&entry.sha).unwrap();
        println!("{} files at {head}; {path} is {} bytes", files.len(), blob.len());
        assert!(String::from_utf8(blob).is_ok());
        let all = gh.w.0.labelled_all().unwrap();
        let open = gh.open_set(&all).unwrap();
        let asked = gh.mergeables(&open.iter().take(5).collect::<Vec<_>>()).unwrap();
        println!("{} open pull requests on the base: {:?}", open.len(), asked);
        let parent = gh.w.0.get(&Path::repo(&repo).then("/commits").seg(&head)).unwrap()["parents"][0]["sha"].as_str().map(str::to_string);
        if let Some(parent) = parent {
            assert_eq!(gh.merge_base(&head, &parent).unwrap(), parent);
        }
        if std::env::var("CI_POOL_LIVE_WRITE").as_deref() == Ok("1") {
            let changes = [Change::Text { path: "w11-probe/new.txt".into(), mode: "100644".into(), text: "probe\n".into() }, Change::Blob { path: "w11-probe/same.md".into(), mode: "100644".into(), sha: entry.sha.clone() }, Change::Delete { path: path.clone() }];
            let tree = gh.tree(&head, &changes).unwrap();
            let commit = gh.commit(&tree, &[head.clone()], "Probe of the conflict settling (no branch points at this commit)").unwrap();
            let made = gh.files(&commit).unwrap();
            assert!(!made.contains_key(path.as_str()) && made["w11-probe/same.md"].sha == entry.sha && made.contains_key("w11-probe/new.txt"));
            assert_eq!(made.len(), files.len() + 1);
            println!("made commit {commit} with tree {tree}: the deleted file is gone, the new and the reused ones are in");
        }
    }

    /// Against real GitHub, by hand (`CI_POOL_LIVE_REPO=owner/name CI_POOL_LIVE_WRITE=1`): two
    /// commits that no branch points at, both adding a line to one changelog, settled by `in_batch`.
    #[test]
    #[ignore]
    fn live_two_commits_adding_to_a_changelog_are_settled_over_real_objects() {
        let (Ok(repo), Ok("1")) = (std::env::var("CI_POOL_LIVE_REPO"), std::env::var("CI_POOL_LIVE_WRITE").as_deref()) else { return };
        let token = super::super::token("").unwrap();
        let names = Names { repo, base: std::env::var("CI_POOL_LIVE_BASE").unwrap_or_else(|_| "main".into()), label: "ready-to-merge".into(), build_branch: "unused".into(), test_branch: "unused".into(), land_branch: "unused".into() };
        let mut w = Writer(Reader::new(names, &token));
        let mut off = 0;
        let mut gh = RepoHandle::new(&mut w, &mut off, 0);
        let head = gh.base_sha().unwrap();
        let start = gh.tree(&head, &[Change::Text { path: "w11-probe/CHANGELOG.md".into(), mode: "100644".into(), text: "# Log\n\n- one\n".into() }]).unwrap();
        let root = gh.commit(&start, &[head.clone()], "probe root").unwrap();
        let mut side = |line: &str| {
            let t = gh.tree(&root, &[Change::Text { path: "w11-probe/CHANGELOG.md".into(), mode: "100644".into(), text: format!("# Log\n\n- one\n{line}\n") }]).unwrap();
            gh.commit(&t, &[root.clone()], "probe side").unwrap()
        };
        let (ours, theirs) = (side("- ours"), side("- theirs"));
        let rules = vec![Resolver { paths: Some(vec!["**/CHANGELOG.md".into()]), strategy: Some(queue_settings::Strategy::Union), ..Resolver::default() }];
        let (a, commit) = in_batch(&mut gh, &rules, Caps { max_files: 50, max_bytes: 1 << 20 }, "main", 1, &theirs, &ours).unwrap();
        println!("{a:?}");
        let commit = commit.expect("settled");
        let sha = gh.files(&commit).unwrap()["w11-probe/CHANGELOG.md"].sha.clone();
        let text = String::from_utf8(gh.blob(&sha).unwrap()).unwrap();
        assert_eq!(text, "# Log\n\n- one\n- ours\n- theirs\n");
        let parents = gh.w.0.get(&Path::repo(&gh.w.0.names.repo).then("/git/commits").seg(&commit)).unwrap()["parents"].clone();
        assert_eq!(parents.as_array().unwrap().iter().filter_map(|p| p["sha"].as_str()).collect::<Vec<_>>(), [ours.as_str(), theirs.as_str()]);
        println!("settled over real objects: {commit}");
    }
}
