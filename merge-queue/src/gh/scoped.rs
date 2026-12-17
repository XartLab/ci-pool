//! The hub with scopes: wraps the queue's hub on GitHub, adds what a pull request touches (its
//! changed files, what CI uploaded) and tells CI about each batch as a git note on its test
//! commit. Every method of `Hub` that is not about scopes goes to the hub inside: a method added
//! to `Hub` with a default must be passed on here too.
use super::wire::Path;
use super::{Reader, Writer};
use crate::core::{Facts, Hub, Labelled, Pr, Rules as QueueRules, Verdict};
use crate::depends::{Dep, Found};
use crate::scopes::{self, ChangedFile, Meta, PrScopes, Rules};
use queue_settings::Scopes;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// What the scopes half asks of GitHub: reads that say their status, and writes. A fake stands in
/// for it in the tests.
pub trait Api {
    fn get(&mut self, path: &Path) -> (u16, Value);
    fn send(&mut self, method: &str, path: &Path, body: Option<Value>) -> Result<(u16, Value), String>;
}

impl Api for Writer {
    fn get(&mut self, path: &Path) -> (u16, Value) {
        let a = self.0.answer(path);
        (a.status, a.body)
    }
    fn send(&mut self, method: &str, path: &Path, body: Option<Value>) -> Result<(u16, Value), String> {
        Writer::send(self, method, path, body)
    }
}

/// Files of one pull request are read up to this many pages of 100; more is a pull request that
/// counts as touching everything.
const FILE_PAGES: u32 = 5;
/// A read of a pull request that fails this many passes in a row makes it a barrier, not a pull
/// request on hold; it is still asked again, less and less often.
const FAILS_MAX: u32 = 3;
/// The longest wait between two asks about one pull request.
const BACKOFF_MAX: Duration = Duration::from_secs(3600);
/// How many tested commits are remembered at once; older ones are read back from their note.
const TOLD_MAX: usize = 64;
/// How many removals of notes are owed at most.
const OWED_MAX: usize = 64;

/// What was read of a pull request's files.
#[derive(Debug, PartialEq, Eq)]
pub enum FilesRead {
    Full(Vec<ChangedFile>),
    /// As many files as the pages read hold, or more: not listed in full.
    TooMany,
    /// GitHub did not answer; asked again next pass.
    Failed(String),
}

/// The wait before the `n`th ask (1, 2, ...) about one pull request: `base`, doubled each time,
/// at most an hour.
pub fn backoff(base: Duration, n: u32) -> Duration {
    base.saturating_mul(1u32 << n.saturating_sub(1).min(20)).min(BACKOFF_MAX)
}

/// One pull request as last judged, for its head commit and the base it was judged against.
struct Known {
    files: Option<Vec<ChangedFile>>,
    fork: bool,
    scopes: PrScopes,
    /// When it was last asked about.
    at: Instant,
    /// When the wait for its upload began.
    since: Instant,
    /// How often the upload was looked for again.
    polls: u32,
}

/// A pull request that could not be read: what it counts as meanwhile, and when to ask again.
struct Held {
    fails: u32,
    next: Instant,
    last: PrScopes,
}

pub struct Scoped {
    inner: Box<dyn Hub>,
    api: Box<dyn Api>,
    repo: String,
    base: String,
    write: bool,
    rules: Rules,
    cfg: Scopes,
    /// Each pull request at its head commit. Neither its files nor an upload depend on where the
    /// base stands, so a landing (the base moves) costs no read.
    known: HashMap<(u64, String), Known>,
    /// Pull requests (at a head commit) whose files or upload could not be read, and nothing was
    /// remembered of them: only what a successful answer said is kept in `known`.
    held: HashMap<(u64, String), Held>,
    /// Whether each labelled pull request (at a head commit) is from a fork: what the pass's shared
    /// list of labelled pull requests said, replaced at every `ready`. No request of its own.
    forks: HashMap<(u64, String), bool>,
    /// Tips whose note is still to be removed (a removal that GitHub did not answer).
    owed: Vec<String>,
    /// Said once that the list was full.
    owed_said: bool,
    /// How long a pull request waiting for an upload is left alone before the upload is looked for.
    pub recheck: Duration,
    /// What each tested commit was told, and how often its jobs were run again.
    told: HashMap<String, (Meta, u32)>,
    /// What `scopes` found in this pass (it is asked for the pull requests a pass looks at, in
    /// turns), for the dry run to print.
    last: BTreeMap<u64, PrScopes>,
    note: Option<String>,
}

impl Scoped {
    /// The queue's own hub when nothing here is on: no scope declared and no note to write, so no call is added.
    pub fn wrap(inner: Box<dyn Hub>, reader: Reader, write: bool, cfg: &Scopes) -> Result<Box<dyn Hub>, String> {
        let (repo, base) = (reader.names.repo.clone(), reader.names.base.clone());
        Scoped::with(inner, Box::new(Writer(reader)), repo, base, write, cfg)
    }

    pub fn with(inner: Box<dyn Hub>, api: Box<dyn Api>, repo: String, base: String, write: bool, cfg: &Scopes) -> Result<Box<dyn Hub>, String> {
        let s = Scoped::new(inner, api, repo, base, write, cfg)?;
        if !s.rules.active && cfg.notes_ref.is_empty() {
            return Ok(s.inner);
        }
        Ok(Box::new(s))
    }

    pub fn new(inner: Box<dyn Hub>, api: Box<dyn Api>, repo: String, base: String, write: bool, cfg: &Scopes) -> Result<Scoped, String> {
        let rules = Rules::new(cfg)?;
        Ok(Scoped { inner, api, repo, base, write, rules, cfg: cfg.clone(), known: HashMap::new(), held: HashMap::new(), forks: HashMap::new(), owed: Vec::new(), owed_said: false, recheck: Duration::from_secs(60), told: HashMap::new(), last: BTreeMap::new(), note: None })
    }

    fn notes(&self) -> String {
        scopes::note_ref(&self.cfg.notes_ref, &self.base)
    }

    /// The files of a pull request, read page by page.
    pub fn files(&mut self, n: u64) -> FilesRead {
        use super::paging::{walk, Cut, Step};
        let mut files = Vec::new();
        let read = walk(FILE_PAGES, |page| {
            let (s, v) = self.api.get(&Path::repo(&self.repo).then("/pulls").num(n).then("/files").query("per_page", "100").query_num("page", page as u64));
            let Some(list) = v.as_array().filter(|_| s == 200) else { return Err(FilesRead::Failed(format!("files of #{n}: {s} {}", v["message"].as_str().unwrap_or("")))) };
            files.extend(list.iter().filter_map(|f| Some(ChangedFile { path: f["filename"].as_str()?.to_string(), previous: f["previous_filename"].as_str().map(str::to_string) })));
            Ok(if list.len() < 100 { Step::Done(()) } else { Step::more(list) })
        }, |cut| match cut {
            Cut::Ceiling => FilesRead::TooMany,
            _ => FilesRead::Failed(format!("files of #{n}: GitHub repeated a page")),
        });
        match read {
            Ok(()) => FilesRead::Full(files),
            Err(problem) => problem,
        }
    }

    /// Whether the pull request's branch is in another repository: read from the pass's shared list
    /// of labelled pull requests (`ready`), never from a request. A pull request that list does not
    /// hold is an error, so it waits like one that could not be read.
    fn is_fork(&mut self, p: &Pr) -> Result<bool, String> {
        let key = (p.number, p.head_sha.clone());
        if !self.forks.contains_key(&key) {
            // Asked outside a pass that went through `ready`: the shared list is memoised per pass, so this is no request.
            for l in self.inner.labelled_base()? {
                self.forks.insert((l.number, l.head), l.fork);
            }
        }
        self.forks.get(&key).copied().ok_or_else(|| format!("pull request #{} is not in the pass's list of labelled pull requests", p.number))
    }

    /// What CI uploaded for this head commit: the file in the head commit (where patterns give the
    /// scopes too) and the check run (of the configured App when one is set), both counted. It can
    /// only add scopes. A read that fails is an error, never "no upload".
    pub fn upload(&mut self, sha: &str) -> Result<Option<scopes::Upload>, String> {
        let mut texts: Vec<String> = Vec::new();
        if !self.rules.manual_only {
            let (s, v) = self.api.get(&Path::repo(&self.repo).then("/contents").file(&self.cfg.manual_file)?.query("ref", sha));
            match s {
                200 => texts.extend(v["content"].as_str().and_then(unbase64)),
                404 => {}
                _ => return Err(format!("{} of {sha}: {s} {}", self.cfg.manual_file, v["message"].as_str().unwrap_or(""))),
            }
        }
        let (s, v) = self.api.get(&Path::repo(&self.repo).then("/commits").seg(sha).then("/check-runs").query("check_name", &self.cfg.manual_check));
        if s != 200 {
            return Err(format!("check runs of {sha}: {s} {}", v["message"].as_str().unwrap_or("")));
        }
        let app = self.cfg.manual_app_id;
        let runs = v["check_runs"].as_array().into_iter().flatten().filter(|c| app == 0 || c["app"]["id"].as_u64() == Some(app));
        texts.extend(runs.filter_map(|c| c["output"]["summary"].as_str().map(str::to_string)));
        let mut got: Option<scopes::Upload> = None;
        for t in texts {
            match scopes::parse_upload(&t) {
                Ok(u) => {
                    let g = got.get_or_insert_with(Default::default);
                    g.scopes.extend(u.scopes);
                    g.all_scopes |= u.all_scopes;
                }
                Err(e) => self.note = Some(format!("scopes of {sha}: {e}")),
            }
        }
        if let Some(g) = &mut got {
            g.scopes.sort();
            g.scopes.dedup();
        }
        Ok(got)
    }

    /// A pull request seen for the first time at this head commit and base. Nothing is
    /// remembered unless every read it needed was answered.
    fn read_new(&mut self, p: &Pr) -> Result<(Option<Vec<ChangedFile>>, bool, PrScopes), String> {
        let fork = if self.rules.manual { self.is_fork(p)? } else { false };
        // With no patterns the files decide nothing: only the upload does.
        let listed = if self.rules.manual_only { FilesRead::Full(Vec::new()) } else { self.files(p.number) };
        match listed {
            FilesRead::Full(f) => {
                let up = if self.rules.manual && !fork { self.upload(&p.head_sha)? } else { None };
                let s = self.rules.detect(&f, up.as_ref(), fork);
                Ok((Some(f), fork, s))
            }
            FilesRead::TooMany => Ok((None, fork, self.rules.unreadable(&format!("{} files or more, not listed in full", FILE_PAGES * 100)))),
            FilesRead::Failed(e) => Err(e),
        }
    }

    /// A read failed: the pull request waits this pass, and after `FAILS_MAX` in a row counts as
    /// touching everything. It is asked again after a wait that doubles up to an hour.
    fn fail(&mut self, p: &Pr, e: String) -> PrScopes {
        let key = (p.number, p.head_sha.clone());
        let n = self.held.get(&key).map_or(0, |h| h.fails) + 1;
        let s = if n >= FAILS_MAX {
            self.rules.unreadable(&format!("it could not be read {n} passes in a row: {e}"))
        } else {
            PrScopes { waiting: Some(format!("it could not be read, asked again: {e}")), ..Default::default() }
        };
        if n == FAILS_MAX {
            self.inner.show(p.number, "pending", &format!("scopes: counts as touching everything ({})", s.why.as_deref().unwrap_or("")));
        }
        self.held.insert(key, Held { fails: n, next: Instant::now() + backoff(self.recheck, n), last: s.clone() });
        s
    }

    /// A pull request waiting for its upload: look again, and when the wait is over it counts as
    /// touching everything.
    fn poll(&mut self, p: &Pr, key: (u64, String)) -> PrScopes {
        let Some(k) = self.known.remove(&key) else { return PrScopes::default() };
        let up = self.upload(&p.head_sha);
        let mut s = match up {
            Ok(u) => self.rules.detect(&k.files.clone().unwrap_or_default(), u.as_ref(), k.fork),
            Err(e) => {
                self.note = Some(format!("scopes of #{}: {e}", p.number));
                k.scopes.clone()
            }
        };
        let limit = Duration::from_secs(self.cfg.manual_wait_secs);
        if s.waiting.is_some() && k.since.elapsed() >= limit {
            let what = if self.rules.manual_only { format!("the check run `{}`", self.cfg.manual_check) } else { format!("`{}` or the check run `{}`", self.cfg.manual_file, self.cfg.manual_check) };
            s.waiting = None;
            s.barrier = true;
            s.why = Some(format!("no upload of scopes ({what}) came for its head commit in {}s", limit.as_secs()));
        }
        if let Some(why) = &s.why {
            self.inner.show(p.number, "pending", &format!("scopes: counts as touching everything ({why})"));
        }
        self.known.insert(key, Known { files: k.files, fork: k.fork, scopes: s.clone(), at: Instant::now(), since: k.since, polls: k.polls + 1 });
        s
    }

    fn judge(&mut self, p: &Pr) -> PrScopes {
        let key = (p.number, p.head_sha.clone());
        if let Some(k) = self.known.get(&key) {
            if k.scopes.waiting.is_some() && k.at.elapsed() >= backoff(self.recheck, k.polls + 1) {
                return self.poll(p, key);
            }
            return k.scopes.clone();
        }
        let hold = (p.number, p.head_sha.clone());
        if let Some(h) = self.held.get(&hold).filter(|h| Instant::now() < h.next) {
            return h.last.clone();
        }
        match self.read_new(p) {
            Ok((files, fork, s)) => {
                self.held.remove(&hold);
                if let Some(why) = &s.why {
                    self.inner.show(p.number, "pending", &format!("scopes: counts as touching everything ({why})"));
                } else if s.waiting.is_some() {
                    self.inner.show(p.number, "pending", &format!("scopes: waiting for the upload of its scopes ({}s at most), then it counts as touching everything", self.cfg.manual_wait_secs));
                }
                let now = Instant::now();
                self.known.insert(key, Known { files, fork, scopes: s.clone(), at: now, since: now, polls: 0 });
                s
            }
            Err(e) => self.fail(p, e),
        }
    }

    /// What is remembered follows the pass's shared list of labelled pull requests (those on this
    /// queue's base, drafts included), never one lookup's argument.
    fn prune(&mut self, labelled: &[Labelled]) {
        let live: std::collections::HashSet<(u64, &str)> = labelled.iter().map(|p| (p.number, p.head.as_str())).collect();
        self.known.retain(|k, _| live.contains(&(k.0, k.1.as_str())));
        self.held.retain(|k, _| live.contains(&(k.0, k.1.as_str())));
        self.forks = labelled.iter().map(|p| ((p.number, p.head.clone()), p.fork)).collect();
    }

    /// Read the notes ref: the commit it points at and that commit's tree.
    fn read_ref(&mut self) -> Result<Option<(String, String)>, String> {
        let (s, v) = self.api.get(&Path::repo(&self.repo).then("/git/ref/notes").branch(&self.notes())?);
        match (s, v["object"]["sha"].as_str()) {
            (200, Some(c)) => {
                let (s, t) = self.api.get(&Path::repo(&self.repo).then("/git/commits").seg(c));
                Ok(Some((c.to_string(), t["tree"]["sha"].as_str().filter(|_| s == 200).ok_or(format!("note commit {c}: {s}"))?.to_string())))
            }
            (404, _) => Ok(None),
            (s, _) => Err(format!("notes ref: {s} {}", v["message"].as_str().unwrap_or(""))),
        }
    }

    /// Add the note of `tip` to this queue's notes ref, or (`meta` None) remove it. The ref is
    /// moved only from the commit that was read (not forced): when another writer got there first
    /// the update is refused and the whole read-change-update is done again.
    fn edit_notes(&mut self, tip: &str, meta: Option<&Meta>) -> Result<(), String> {
        let (repo, r) = (self.repo.clone(), self.notes());
        for _ in 0..4 {
            let ours = self.read_ref()?;
            let entry = match meta {
                Some(m) => json!({"path": tip, "mode": "100644", "type": "blob", "content": m.json()}),
                None => json!({"path": tip, "mode": "100644", "type": "blob", "sha": Value::Null}),
            };
            let mut body = json!({"tree": [entry]});
            match &ours {
                Some((_, t)) => body["base_tree"] = json!(t),
                None if meta.is_none() => return Ok(()),
                None => {}
            }
            let (s, v) = self.api.send("POST", &Path::repo(&repo).then("/git/trees"), Some(body))?;
            let tree = v["sha"].as_str().filter(|_| s == 201).ok_or(format!("note tree: {s} {}", v["message"]))?.to_string();
            let parents: Vec<&String> = ours.iter().map(|o| &o.0).collect();
            let what = if meta.is_some() { "metadata for" } else { "metadata of the ended batch" };
            let (s, v) = self.api.send("POST", &Path::repo(&repo).then("/git/commits"), Some(json!({"message": format!("ci-pool batch {what} {tip}"), "tree": tree, "parents": parents})))?;
            let commit = v["sha"].as_str().filter(|_| s == 201).ok_or(format!("note commit: {s} {}", v["message"]))?.to_string();
            let (s, v) = match &ours {
                Some(_) => self.api.send("PATCH", &Path::repo(&repo).then("/git/refs/notes").branch(&r)?, Some(json!({"sha": commit, "force": false})))?,
                None => self.api.send("POST", &Path::repo(&repo).then("/git/refs"), Some(json!({"ref": format!("refs/notes/{r}"), "sha": commit})))?,
            };
            match s {
                200 | 201 => return Ok(()),
                422 => continue,
                _ => return Err(format!("note ref: {s} {}", v["message"])),
            }
        }
        Err("the notes ref kept moving under the queue".into())
    }

    pub fn write_note(&mut self, tip: &str, meta: &Meta) -> Result<(), String> {
        self.edit_notes(tip, Some(meta))
    }

    /// Whether the note of `tip` is there: `None` when GitHub did not say.
    fn has_note(&mut self, tip: &str) -> Option<bool> {
        match self.api.get(&Path::repo(&self.repo).then("/contents").seg(tip).query("ref", &format!("refs/notes/{}", self.notes()))).0 {
            200 => Some(true),
            404 => Some(false),
            _ => None,
        }
    }

    /// Remove the notes of the batches that ended. One whose removal was not answered stays on the
    /// list (at most `OWED_MAX`) and is tried again at the next batch end or start.
    fn settle(&mut self) {
        if !self.write || self.cfg.notes_ref.is_empty() {
            self.owed.clear();
            return;
        }
        for tip in std::mem::take(&mut self.owed) {
            let done = match self.has_note(&tip) {
                Some(false) => true,
                Some(true) => match self.edit_notes(&tip, None) {
                    Ok(()) => true,
                    Err(e) => {
                        self.note = Some(format!("batch metadata of {tip} not removed yet: {e}"));
                        false
                    }
                },
                None => false,
            };
            if !done {
                self.owed.push(tip);
            }
        }
    }

    /// The note of a commit: `Ok(None)` only when there is none (404); any other failure is an error.
    pub fn read_note_checked(&mut self, tip: &str) -> Result<Option<Meta>, String> {
        let (s, v) = self.api.get(&Path::repo(&self.repo).then("/contents").seg(tip).query("ref", &format!("refs/notes/{}", self.notes())));
        match s {
            404 => Ok(None),
            200 => v["content"].as_str().and_then(unbase64).and_then(|t| serde_json::from_str(&t).ok()).map(Some).ok_or(format!("the note of {tip} does not read")),
            _ => Err(format!("note of {tip}: {s} {}", v["message"].as_str().unwrap_or(""))),
        }
    }

    pub fn read_note(&mut self, tip: &str) -> Option<Meta> {
        self.read_note_checked(tip).ok().flatten()
    }

    fn tell(&mut self, tip: &str, meta: &Meta) {
        if self.write && !self.cfg.notes_ref.is_empty() {
            if let Err(e) = self.write_note(tip, meta) {
                self.note = Some(format!("batch metadata not published: {e} | the token needs contents: write"));
            }
        }
    }
}

/// How many trees of default branches are kept.
const TREES_MAX: usize = 8;

/// Keep the last few trees only: a long-running process meets a new commit of each repository all day.
fn remember_tree(cache: &mut Vec<((String, String), Vec<String>)>, key: (String, String), paths: Vec<String>) {
    cache.retain(|(k, _)| *k != key);
    if cache.len() >= TREES_MAX {
        cache.remove(0);
    }
    cache.push((key, paths));
}

/// The paths of every file on the default branch, for `doctor` to say which patterns match none.
/// One tree read for each commit of each repository in a process.
pub fn tree_paths(r: &mut Reader) -> Result<Vec<String>, String> {
    static CACHE: OnceLock<Mutex<Vec<((String, String), Vec<String>)>>> = OnceLock::new();
    let branch = r.default_branch()?;
    let sha = r.branch_sha(&branch)?;
    let key = (r.names.repo.clone(), sha.clone());
    if let Some(p) = CACHE.get_or_init(Default::default).lock().ok().and_then(|c| c.iter().find(|(k, _)| *k == key).map(|(_, p)| p.clone())) {
        return Ok(p);
    }
    let v = r.get(&Path::repo(&r.names.repo).then("/git/trees").seg(&sha).query("recursive", "1"))?;
    if v["truncated"].as_bool() == Some(true) {
        return Err("the file tree is too large to be read in one request, so the patterns were not checked".into());
    }
    let paths: Vec<String> = v["tree"].as_array().into_iter().flatten().filter(|e| e["type"] == "blob").filter_map(|e| e["path"].as_str().map(str::to_string)).collect();
    if let Ok(mut c) = CACHE.get_or_init(Default::default).lock() {
        remember_tree(&mut c, key, paths.clone());
    }
    Ok(paths)
}

/// The text of GitHub's base64 (newlines inside), or None when it is not text.
pub fn unbase64(s: &str) -> Option<String> {
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/".iter().position(|x| *x == c)? as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    String::from_utf8(out).ok()
}

impl Hub for Scoped {
    fn scopes(&mut self, prs: &[Pr]) -> Result<scopes::Picture, String> {
        if !self.rules.active {
            return Ok(Default::default());
        }
        let mut by_pr = BTreeMap::new();
        for p in prs {
            let s = self.judge(p);
            by_pr.insert(p.number, s);
        }
        self.last.extend(by_pr.clone());
        Ok(scopes::Picture { by_pr })
    }
    /// What each touches is what its scopes say: asked of this hub, not of the one inside, which knows none.
    fn shape(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, crate::core::Shape>, String> {
        Ok(crate::core::shape::of_picture(&self.scopes(prs)?))
    }
    fn described(&mut self) -> Vec<String> {
        scopes::describe(&self.last)
    }
    fn publish(&mut self, tip: &str, meta: &Meta) {
        self.settle();
        if self.told.len() >= TOLD_MAX {
            self.told.clear();
        }
        self.told.insert(tip.to_string(), (meta.clone(), 0));
        self.tell(tip, meta);
    }
    fn retry(&mut self, sha: &str) -> Result<bool, String> {
        let again = self.inner.retry(sha)?;
        if again && !self.told.contains_key(sha) {
            // After a restart what was told is read back from the note.
            let read = self.read_note_checked(sha);
            if let Err(e) = &read {
                // Not knowing is not "none": the count is not started again from nothing.
                self.note = Some(format!("scopes: {e}"));
            }
            if let Ok(Some(m)) = read {
                let n = m.previous_check_retries.len() as u32;
                if self.told.len() >= TOLD_MAX {
                    self.told.clear();
                }
                self.told.insert(sha.to_string(), (m, n));
            }
        }
        if let Some((m, n)) = self.told.get_mut(sha).filter(|_| again) {
            *n += 1;
            let m = m.retried(*n);
            self.tell(sha, &m);
        }
        Ok(again)
    }
    fn tidy(&mut self) -> Result<(), String> {
        self.inner.tidy()?;
        self.told.clear();
        self.owed.clear();
        if self.write && !self.cfg.notes_ref.is_empty() {
            let (repo, r) = (self.repo.clone(), self.notes());
            let (s, v) = self.api.send("DELETE", &Path::repo(&repo).then("/git/refs/notes").branch(&r)?, None)?;
            if !matches!(s, 204 | 404 | 422) {
                return Err(format!("delete notes {r}: {s} {}", v["message"]));
            }
        }
        Ok(())
    }
    fn note(&mut self) -> Option<String> {
        self.note.take().or_else(|| self.inner.note())
    }
    fn ready(&mut self) -> Result<Vec<Pr>, String> {
        self.last.clear();
        let r = self.inner.ready()?;
        if self.rules.active {
            let labelled = self.inner.labelled_base()?;
            self.prune(&labelled);
        }
        Ok(r)
    }
    fn labelled_all(&mut self) -> Result<std::sync::Arc<Vec<Labelled>>, String> {
        self.inner.labelled_all()
    }
    fn labelled_base(&mut self) -> Result<Vec<Labelled>, String> {
        self.inner.labelled_base()
    }
    fn base_branch(&self) -> String {
        self.inner.base_branch()
    }
    fn queue_label(&self) -> String {
        self.inner.queue_label()
    }
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<Labelled>, String> {
        self.inner.fresh(numbers)
    }
    fn label_gone(&mut self) -> bool {
        self.inner.label_gone()
    }
    fn landed(&mut self, members: &[Pr], tip: &str) {
        self.inner.landed(members, tip)
    }
    fn rebased(&mut self) -> Vec<(u64, crate::core::Rebase)> {
        self.inner.rebased()
    }
    fn left_out(&mut self) -> Vec<(u64, String)> {
        self.inner.left_out()
    }
    fn test_tip(&mut self, slot: usize) -> Result<Option<String>, String> {
        self.inner.test_tip(slot)
    }
    fn owes(&mut self, members: &[Pr], tip: &str) -> Result<Vec<(u64, String)>, String> {
        self.inner.owes(members, tip)
    }
    fn contains(&mut self, tip: &str, commit: &str) -> Result<bool, String> {
        self.inner.contains(tip, commit)
    }
    fn finish(&mut self, pr: &Pr, commit: &str) -> Result<(), String> {
        self.inner.finish(pr, commit)
    }
    fn in_flight(&mut self, numbers: &[u64]) {
        self.inner.in_flight(numbers)
    }
    fn repo_lost(&mut self) -> bool {
        self.inner.repo_lost()
    }
    fn cause(&mut self) -> Option<crate::core::failing::Cause> {
        self.inner.cause()
    }
    fn checks(&mut self, sha: &str) -> Result<Verdict, String> {
        self.inner.checks(sha)
    }
    fn runs(&mut self, sha: &str) -> Result<Verdict, String> {
        self.inner.runs(sha)
    }
    fn going(&mut self, sha: &str) -> Result<bool, String> {
        self.inner.going(sha)
    }
    fn base_sha(&mut self) -> Result<String, String> {
        self.inner.base_sha()
    }
    fn tree(&mut self, sha: &str) -> Result<String, String> {
        self.inner.tree(sha)
    }
    fn build(&mut self, base_sha: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String> {
        self.inner.build(base_sha, prs)
    }
    fn start_test(&mut self, sha: &str, slot: usize) -> Result<(), String> {
        self.inner.start_test(sha, slot)
    }
    fn fast_forward(&mut self, sha: &str, token: crate::core::MoveToken) -> Result<bool, String> {
        self.inner.fast_forward(sha, token)
    }
    fn merge_commit(&mut self, base_sha: &str, tip: &str, members: &[u64]) -> Result<Option<String>, String> {
        self.inner.merge_commit(base_sha, tip, members)
    }
    fn land_ref(&mut self) -> Result<Option<crate::core::LandRef>, String> {
        self.inner.land_ref()
    }
    fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Result<bool, String> {
        self.inner.is_ancestor(ancestor, descendant)
    }
    fn release_merge(&mut self) -> Result<(), String> {
        self.inner.release_merge()
    }
    fn failures(&mut self, sha: &str) -> Result<Vec<String>, String> {
        self.inner.failures(sha)
    }
    fn ended(&mut self, tip: &str) {
        self.inner.ended(tip);
        self.told.remove(tip);
        if self.write && !self.cfg.notes_ref.is_empty() {
            if self.owed.len() >= OWED_MAX {
                // What is owed is tried first: the oldest is dropped only when GitHub still does not answer.
                self.settle();
            }
            if !self.owed.iter().any(|o| o == tip) {
                if self.owed.len() >= OWED_MAX {
                    self.owed.remove(0);
                    if !std::mem::replace(&mut self.owed_said, true) {
                        self.note = Some(format!("batch metadata: {OWED_MAX} removals are owed and GitHub does not answer: the oldest are dropped, and `tidy` removes what is left"));
                    }
                }
                self.owed.push(tip.to_string());
            }
            self.settle();
        }
    }
    fn owing(&self) -> Vec<String> {
        self.owed.clone()
    }
    fn owe(&mut self, tips: &[String]) {
        let before = self.owed.len();
        for t in tips {
            if self.owed.len() < OWED_MAX && !self.owed.contains(t) {
                self.owed.push(t.clone());
            }
        }
        if self.owed.len() > before {
            self.settle();
        }
    }
    fn conflicts_with_base(&mut self, base_sha: &str, pr: &Pr) -> Result<bool, String> {
        self.inner.conflicts_with_base(base_sha, pr)
    }
    fn writes(&self) -> bool {
        self.inner.writes()
    }
    fn eject(&mut self, pr: u64, why: &str) -> Result<(), String> {
        self.inner.eject(pr, why)
    }
    fn call_off(&mut self, sha: &str) -> Result<(), String> {
        self.inner.call_off(sha)
    }
    fn merge_holds(&mut self, prs: &[Pr], tested: Option<&str>) -> Result<Vec<crate::core::Hold>, String> {
        self.inner.merge_holds(prs, tested)
    }
    fn sync_unread(&mut self, state: &mut crate::core::State, ready: Option<&[Pr]>, now: u64) {
        self.inner.sync_unread(state, ready, now)
    }
    fn stepping(&mut self, now: u64) {
        self.inner.stepping(now)
    }
    fn clocks_forward(&mut self, by: u64) {
        self.inner.clocks_forward(by)
    }
    fn stopped(&self) -> Option<String> {
        self.inner.stopped()
    }
    fn skip_test_hold(&mut self, p: &Pr) -> Result<Option<String>, String> {
        self.inner.skip_test_hold(p)
    }
    fn protections(&mut self, state: &mut crate::core::State, ready: &[Pr]) -> Vec<String> {
        self.inner.protections(state, ready)
    }
    fn protections_on(&self) -> bool {
        self.inner.protections_on()
    }
    fn holds(&mut self, prs: &[Pr]) -> Result<Vec<(u64, String)>, String> {
        self.inner.holds(prs)
    }
    fn depends(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Vec<(Dep, Found)>>, String> {
        self.inner.depends(prs)
    }
    fn frozen(&mut self) -> Result<Option<String>, String> {
        self.inner.frozen()
    }
    fn show_ok(&mut self, pr: u64, state: &str, text: &str) -> crate::core::Wrote {
        self.inner.show_ok(pr, state, text)
    }
    fn rules(&mut self) -> Result<QueueRules, String> {
        self.inner.rules()
    }
    fn rules_now(&mut self) -> Result<Option<(QueueRules, u64)>, String> {
        self.inner.rules_now()
    }
    fn facts(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Facts>, String> {
        self.inner.facts(prs)
    }
    fn show(&mut self, pr: u64, state: &str, text: &str) {
        self.inner.show(pr, state, text)
    }
    fn checkpoint(&mut self, state: &crate::core::State) -> Result<(), String> {
        self.inner.checkpoint(state)
    }
    fn carries_label(&mut self, pr: u64) -> Result<bool, String> {
        self.inner.carries_label(pr)
    }
    fn layout(&mut self, prs: &[Pr]) -> Result<crate::core::Layout, String> {
        self.inner.layout(prs)
    }
    fn retarget(&mut self, pr: u64, mv: &crate::core::Move) -> Result<crate::core::Retarget, String> {
        self.inner.retarget(pr, mv)
    }
    fn needs(&self) -> Vec<crate::core::stack::Need> {
        self.inner.needs()
    }
}

#[cfg(test)]
mod tests;
