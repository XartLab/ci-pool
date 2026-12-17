//! Tests whose failure is not the change's fault. An entry names a test (and optionally a
//! repository, job and branch), says why, who put it there and until when. The pool cannot change
//! a job's exit code after the job ended, so quarantine works on what the pool can do: when a job
//! failed and every red test in its results is quarantined (or known flaky), the failure is named
//! so, the run is run again once, and the merge queue is told the batch is in hand.
//!
//! Entries live in `quarantine.json` in the state directory (`ci-pool tests quarantine ...`) and
//! in the config (`[tests] quarantine`). Every change is one line in `quarantine.log`.

use crate::config::Tests;
use crate::flaky::{self, Ledger};
use crate::testhealth::View;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read};

const MAX_ENTRIES: usize = 2000;
const MAX_RELEASES: usize = 500;
const MAX_STORE_BYTES: usize = 4 * 1024 * 1024;
const MAX_LOG: u64 = 256 * 1024;
const MAX_TEXT: usize = 300;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// The test runs, its failure does not make the run red.
    #[default]
    Quarantine,
    /// The test should not run. The pool cannot stop a test from running (only the framework
    /// can), so it is treated as a quarantine and listed apart.
    Skip,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::Quarantine => "quarantined",
            Kind::Skip => "skipped",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub id: u32,
    /// `owner/name`; empty or `*`: every repository.
    pub repo: String,
    pub test: String,
    /// Empty: every job and branch.
    #[serde(default)]
    pub job: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub kind: Kind,
    pub reason: String,
    pub by: String,
    pub at: u64,
    /// 0: never.
    #[serde(default)]
    pub until: u64,
}

/// Someone took a test out of quarantine by hand. The pool does not put it back by itself: its
/// next failure is the change's to answer for, and the verdict applies again after that.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Release {
    pub repo: String,
    pub test: String,
    pub at: u64,
    pub used: bool,
    #[serde(default)]
    used_by: Option<(u64, u64)>,
}

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
pub struct Store {
    next_id: u32,
    pub entries: Vec<Entry>,
    pub releases: Vec<Release>,
    #[serde(default)]
    dropped: u64,
    #[serde(skip)]
    changed: bool,
    #[serde(skip)]
    audit: String,
    #[serde(skip)]
    judging: Option<(u64, u64)>,
}

fn clip(s: &str) -> String {
    s.chars().take(MAX_TEXT).collect()
}

fn same_scope(e: &Entry, repo: &str, test: &str, job: &str, branch: &str) -> bool {
    e.repo == repo && e.test == test && e.job == job && e.branch == branch
}

impl Entry {
    pub fn applies(&self, repo: &str, job: &str, branch: &str, test: &str, now: u64) -> bool {
        (self.until == 0 || self.until > now)
            && self.test == test
            && (self.repo.is_empty() || self.repo == "*" || self.repo == repo)
            && (self.job.is_empty() || self.job == job)
            && (self.branch.is_empty() || self.branch == branch)
    }

    pub fn scope(&self) -> String {
        let repo = if self.repo.is_empty() { "*" } else { &self.repo };
        let mut s = repo.to_string();
        if !self.job.is_empty() {
            s.push_str(&format!(" job {}", self.job));
        }
        if !self.branch.is_empty() {
            s.push_str(&format!(" branch {}", self.branch));
        }
        s
    }
}

impl Store {
    pub fn load(state_dir: &str) -> Result<Store, String> {
        let path = format!("{state_dir}/quarantine.json");
        let f = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Store::default()),
            Err(e) => return Err(format!("{path}: {e}")),
        };
        let mut bytes = Vec::new();
        f.take(MAX_STORE_BYTES as u64 + 1).read_to_end(&mut bytes).map_err(|e| format!("{path}: {e}"))?;
        if bytes.len() > MAX_STORE_BYTES {
            return Err(format!("{path}: over the {MAX_STORE_BYTES} byte cap"));
        }
        serde_json::from_slice(&bytes).map_err(|e| format!("{path}: {e}"))
    }

    /// Lock a stable sibling, since replacing the JSON changes the file a lock on it would cover.
    /// Report success only after both the state and its audit have reached disk.
    pub fn for_attempt<T>(dir: &str, run: u64, attempt: u64, f: impl FnOnce(&mut Store) -> T) -> Result<T, String> {
        Self::transaction(dir, |store| {
            store.judging = Some((run, attempt));
            Ok(f(store))
        })
    }

    pub fn transaction<T>(state_dir: &str, edit: impl FnOnce(&mut Store) -> Result<T, String>) -> Result<T, String> {
        let path = format!("{state_dir}/quarantine.lock");
        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(|e| format!("{path}: {e}"))?;
        lock.lock().map_err(|e| format!("{path}: {e}"))?;
        let mut store = Self::load(state_dir)?;
        let result = edit(&mut store)?;
        if store.changed {
            let log = if store.audit.is_empty() { None } else { Some(prepare_log(state_dir, &store.audit)?) };
            store.persist(state_dir)?;
            if let Some((path, text)) = log {
                crate::util::write_atomic(&path, text.as_bytes()).map_err(|e| format!("quarantine.json was saved but the audit failed: {path}: {e}"))?;
            }
        }
        Ok(result)
    }

    pub fn audit(&mut self, at: u64, who: &str, what: &str) {
        let clean = |s: &str| clip(s).replace(['\r', '\n'], " ");
        use std::fmt::Write;
        writeln!(self.audit, "{} {} {}", crate::util::fmt_iso(at), clean(who), clean(what)).expect("writing to a String cannot fail");
    }

    /// Fixtures can seed the file directly. Production writers go through `transaction`.
    #[cfg(test)]
    pub fn save(&mut self, state_dir: &str) -> Result<(), String> {
        self.persist(state_dir)
    }

    fn persist(&mut self, state_dir: &str) -> Result<(), String> {
        let dst = format!("{state_dir}/quarantine.json");
        if self.entries.len() > MAX_ENTRIES {
            self.entries.sort_by_key(|e| (e.at, e.id));
            self.drop_oldest(self.entries.len() - MAX_ENTRIES, 0);
        }
        if self.releases.len() > MAX_RELEASES {
            self.releases.sort_by_key(|r| r.at);
            self.drop_oldest(0, self.releases.len() - MAX_RELEASES);
        }
        let mut bytes = serde_json::to_vec(&self).map_err(|e| format!("{dst}: {e}"))?;
        if bytes.len() > MAX_STORE_BYTES {
            self.entries.sort_by_key(|e| (e.at, e.id));
            self.releases.sort_by_key(|r| r.at);
            while bytes.len() > MAX_STORE_BYTES {
                self.trim_bytes(&mut bytes).map_err(|e| format!("{dst}: {e}"))?;
                bytes.clear();
                serde_json::to_writer(&mut bytes, &self).map_err(|e| format!("{dst}: {e}"))?;
            }
        }
        crate::util::write_atomic(&dst, &bytes).map_err(|e| format!("{dst}: {e}"))
    }

    fn drop_oldest(&mut self, entries: usize, releases: usize) {
        self.entries.drain(..entries);
        self.releases.drain(..releases);
        self.dropped = self.dropped.saturating_add((entries + releases) as u64);
    }

    // Merge the two age-ordered lists. Count encoded bytes including escapes and commas,
    // then recheck the whole document in case the dropped counter gained another digit.
    fn trim_bytes(&mut self, record: &mut Vec<u8>) -> serde_json::Result<()> {
        let mut over = record.len() - MAX_STORE_BYTES;
        let (mut entries, mut releases) = (0, 0);
        while over > 0 {
            record.clear();
            let comma = match (self.entries.get(entries), self.releases.get(releases)) {
                (Some(e), r) if r.is_none_or(|r| e.at <= r.at) => {
                    serde_json::to_writer(&mut *record, e)?;
                    entries += 1;
                    entries < self.entries.len()
                }
                (_, Some(r)) => {
                    serde_json::to_writer(&mut *record, r)?;
                    releases += 1;
                    releases < self.releases.len()
                }
                _ => break,
            };
            over = over.saturating_sub(record.len() + usize::from(comma));
        }
        self.drop_oldest(entries, releases);
        Ok(())
    }

    /// Adds an entry. A test has one state per scope: the same scope again replaces the entry
    /// (a new reason or expiry), but a test cannot be quarantined and skipped in one scope.
    pub fn add(&mut self, mut e: Entry) -> Result<u32, String> {
        e.test = clip(&e.test);
        e.reason = clip(&e.reason);
        e.by = clip(&e.by);
        if e.test.trim().is_empty() {
            return Err("a test name is needed".into());
        }
        if e.reason.trim().is_empty() {
            return Err("a reason is needed (--reason): the next person has to know why".into());
        }
        if let Some(old) = self.entries.iter().find(|o| same_scope(o, &e.repo, &e.test, &e.job, &e.branch) && o.kind != e.kind) {
            return Err(format!("{} is already {} in this scope: remove that first (a test has one state per scope)", e.test, old.kind.word()));
        }
        self.changed = true;
        self.releases.retain(|r| !(r.test == e.test && (r.repo == e.repo)));
        if let Some(old) = self.entries.iter_mut().find(|o| same_scope(o, &e.repo, &e.test, &e.job, &e.branch)) {
            e.id = old.id;
            let id = e.id;
            *old = e;
            return Ok(id);
        }
        self.next_id += 1;
        e.id = self.next_id;
        self.entries.push(e);
        Ok(self.next_id)
    }

    /// Removes the entries of a test (all scopes, or the one given); remembers that a person
    /// did, so the pool does not quarantine the test again by itself until it fails once more.
    pub fn remove(&mut self, repo: &str, test: &str, job: &str, branch: &str, now: u64) -> Vec<Entry> {
        let (gone, keep): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut self.entries).into_iter().partition(|e| e.test == test && (repo.is_empty() || e.repo == repo) && (job.is_empty() || e.job == job) && (branch.is_empty() || e.branch == branch));
        self.entries = keep;
        self.release(repo, test, now);
        gone
    }

    pub fn remove_id(&mut self, id: u32, now: u64) -> Option<Entry> {
        let at = self.entries.iter().position(|e| e.id == id)?;
        let e = self.entries.remove(at);
        self.release(&e.repo, &e.test, now);
        Some(e)
    }

    fn release(&mut self, repo: &str, test: &str, now: u64) {
        self.releases.retain(|r| !(r.test == test && r.repo == repo));
        self.releases.push(Release { repo: repo.into(), test: test.into(), at: now, used: false, used_by: None });
        self.changed = true;
    }

    /// Entries that no longer apply (expired), and entries whose test `seen` says no run of
    /// the last weeks had (renamed or deleted tests). Returns what was removed.
    pub fn prune(&mut self, now: u64, seen: &dyn Fn(&Entry) -> bool) -> Vec<Entry> {
        let (keep, gone): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut self.entries).into_iter().partition(|e| (e.until == 0 || e.until > now) && (e.kind == Kind::Skip || seen(e)));
        self.entries = keep;
        self.changed |= !gone.is_empty();
        gone
    }

    /// The entries of the store and of the config (ids from 1_000_000), live now.
    pub fn live(&self, cfg: &Tests, now: u64) -> Vec<Entry> {
        let mut v: Vec<Entry> = self.entries.iter().filter(|e| e.until == 0 || e.until > now).cloned().collect();
        v.extend(from_config(&cfg.quarantine).0);
        v.extend(skips_from_config(&cfg.skip).0);
        v
    }
}

/// `owner/name::test name` or `*::test name` (the config's form), one entry each. Lines that do
/// not read are returned with what is wrong (the validator names them too).
pub fn from_config(list: &[String]) -> (Vec<Entry>, Vec<String>) {
    entries_of(list, Kind::Quarantine, 1_000_000, "quarantine", "listed in [tests] quarantine")
}

/// `[tests] skip`: the same form, as entries of kind `Skip` (ids from 2_000_000).
pub fn skips_from_config(list: &[String]) -> (Vec<Entry>, Vec<String>) {
    entries_of(list, Kind::Skip, 2_000_000, "skip", "listed in [tests] skip")
}

fn entries_of(list: &[String], kind: Kind, first_id: u32, key: &str, reason: &str) -> (Vec<Entry>, Vec<String>) {
    let (mut ok, mut bad) = (Vec::new(), Vec::new());
    for (i, line) in list.iter().enumerate() {
        match line.split_once("::") {
            Some((repo, test)) if !test.trim().is_empty() && (repo == "*" || (repo.matches('/').count() == 1 && !repo.contains(' '))) => {
                ok.push(Entry { id: first_id + i as u32, repo: repo.into(), test: test.trim().into(), kind, reason: reason.into(), by: "config".into(), ..Entry::default() });
            }
            _ => bad.push(format!("{key} entry {line:?}: write it as `owner/name::test name` (or `*::test name`)")),
        }
    }
    (ok, bad)
}

pub fn read_log(state_dir: &str) -> Result<String, String> {
    let path = format!("{state_dir}/quarantine.log");
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("{path}: {e}")),
    }
}

/// Check the operator can append before committing the change. Keep complete lines only.
fn prepare_log(state_dir: &str, lines: &str) -> Result<(String, String), String> {
    let path = format!("{state_dir}/quarantine.log");
    OpenOptions::new().create(true).append(true).open(&path).map_err(|e| format!("{path}: {e}"))?;
    let mut text = read_log(state_dir)?;
    text.push_str(lines);
    if text.len() > MAX_LOG as usize {
        let cut = text.len() - MAX_LOG as usize / 2;
        let end = text.as_bytes()[cut..].iter().position(|b| *b == b'\n').map_or(text.len(), |i| cut + i + 1);
        text.drain(..end);
    }
    Ok((path, text))
}

#[cfg(test)]
pub fn log(state_dir: &str, at: u64, who: &str, what: &str) -> Result<(), String> {
    Store::transaction(state_dir, |s| {
        s.audit(at, who, what);
        s.changed = true;
        Ok(())
    })
}

pub fn doctor(state_dir: &str, now: u64) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    match Store::load(state_dir) {
        Err(e) => out.push(("FAIL".into(), format!("quarantine: {e}: no test is quarantined while the file is unreadable"), "fix quarantine.json (`ci-pool tests quarantine list` shows what it reads)".into())),
        Ok(s) => {
            let expired = s.entries.iter().filter(|e| e.until != 0 && e.until <= now).count();
            if expired > 0 {
                out.push(("WARN".into(), format!("quarantine: {expired} entr{} expired", if expired == 1 { "y" } else { "ies" }), "`ci-pool tests quarantine prune --apply`".into()));
            }
            if s.dropped > 0 {
                out.push(("WARN".into(), format!("quarantine.json dropped {} oldest records at its limits ({MAX_STORE_BYTES} bytes, {MAX_ENTRIES} entries, {MAX_RELEASES} releases)", s.dropped), "review `ci-pool tests quarantine list` and restore any missing entries".into()));
            }
        }
    }
    let path = format!("{state_dir}/quarantine.log");
    let check = match OpenOptions::new().read(true).append(true).open(&path) {
        Ok(_) => read_log(state_dir).map(|_| ()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{path}: {e}")),
    };
    if let Err(e) = check {
        out.push(("FAIL".into(), format!("quarantine audit: {e}"), "make quarantine.log readable and writable".into()));
    }
    out
}

/// What the pool concluded about one failed job's red tests.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Verdict {
    /// At least one test is red and every one of them is quarantined or known flaky.
    pub excused: bool,
    pub quarantined: Vec<String>,
    /// Red, and a person (or `[tests] skip`) said the test should not run: excused, and named so
    /// the workflow's test step can leave it out. The pool does not run or skip the test itself.
    pub skipped: Vec<String>,
    pub flaky: Vec<String>,
    /// Red and new (no tracked branch ever ran them, or the pull request changes their file):
    /// run the job again, and red then green on one commit says they are flaky.
    pub new: Vec<String>,
    pub broken: Vec<String>,
    /// Red and neither: the change may be the cause.
    pub other: Vec<String>,
}

impl Verdict {
    pub fn words(&self) -> String {
        let mut parts = Vec::new();
        for (what, v) in [("quarantined", &self.quarantined), ("skipped, still run: leave them out of the workflow's test step", &self.skipped), ("known flaky", &self.flaky), ("new, to see if they pass again", &self.new), ("known broken and quarantined", &self.broken)] {
            if !v.is_empty() {
                parts.push(format!("{what}: {}", list(v)));
            }
        }
        parts.join("; ")
    }
}

fn list(v: &[String]) -> String {
    let mut s: Vec<String> = v.iter().take(5).map(|t| crate::flaky::events::field(t).to_string()).collect();
    if v.len() > 5 {
        s.push(format!("and {} more", v.len() - 5));
    }
    s.join(", ")
}

/// Whether a failed job is the change's fault. `red` are the tests red at the end of the job;
/// `complete` that every result file was read whole; `outside` that the job ran code from
/// outside the repository: such a job is never excused (its results are its own say-so).
/// Marks a manual release used when its test fails again, and says it was not excused this time.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn judge(cfg: &Tests, store: &mut Store, ledger: &Ledger, repo: &str, job: &str, branch: &str, red: &[String], complete: bool, outside: bool, now: u64) -> Verdict {
    judge_in(cfg, store, ledger, repo, job, job, "", branch, red, complete, outside, now, &[])
}

/// `judge` for a job of `workflow` (a workflow file; "": not known, any history of the job counts).
#[allow(clippy::too_many_arguments)]
pub fn judge_in(cfg: &Tests, store: &mut Store, ledger: &Ledger, repo: &str, job: &str, history: &str, workflow: &str, branch: &str, red: &[String], complete: bool, outside: bool, now: u64, unknown: &[String]) -> Verdict {
    let mut v = Verdict::default();
    if red.is_empty() || !complete || outside {
        v.other = red.to_vec();
        return v;
    }
    let entries = store.live(cfg, now);
    for t in red {
        if let Some(e) = entries.iter().find(|e| e.applies(repo, job, branch, t, now)) {
            if e.kind == Kind::Skip {
                v.skipped.push(t.clone());
            } else {
                v.quarantined.push(t.clone());
            }
            continue;
        }
        let rows = flaky::known(ledger, repo, history, workflow, t, now);
        let flaky_now = cfg.auto_quarantine && rows.iter().any(|r| r.health == View::Flaky && r.actionable);
        let broken_now = cfg.quarantine_broken && rows.iter().any(|r| r.health == View::Broken && r.actionable);
        if !(flaky_now || broken_now) {
            // A test already broken (failed more than once, on its own) is not tried again.
            if unknown.contains(t) && !rows.iter().any(|r| r.health == View::Broken && r.fails >= 2) {
                v.new.push(t.clone());
            } else {
                v.other.push(t.clone());
            }
            continue;
        }
        let attempt = store.judging;
        if let Some(r) = store.releases.iter_mut().find(|r| (!r.used || (attempt.is_some() && r.used_by == attempt)) && r.test == *t && (r.repo == repo || r.repo.is_empty() || r.repo == "*")) {
            if !r.used {
                r.used = true;
                r.used_by = attempt;
                store.changed = true;
            }
            v.other.push(t.clone());
            continue;
        }
        if flaky_now {
            v.flaky.push(t.clone());
        } else {
            v.broken.push(t.clone());
        }
    }
    v.excused = v.other.is_empty();
    v
}

/// What one job's test results said when it ended.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct JobResult {
    /// Reported history key, including the matrix pin when supplied.
    pub key: String,
    /// Original GitHub name when a pin replaced it in `key`.
    pub github: Option<String>,
    /// Tests red at the end of the job.
    pub red: Vec<String>,
    pub green: Vec<(String, String)>,
    pub passed: Vec<String>,
    /// Every result file was read whole.
    pub complete: bool,
    /// The job ran code from outside the repository: its results are its own say-so.
    pub outside: bool,
    pub secs: u64,
    /// The `file` of each of `red` ("" when the report gave none).
    pub files: Vec<String>,
    /// Jobs and tests the repository's own file says not to run again for.
    pub optout_jobs: Vec<String>,
    pub optout_tests: Vec<String>,
}

impl JobResult {
    pub fn name(&self) -> &str {
        self.github.as_deref().unwrap_or(&self.key)
    }
}

#[derive(Debug, PartialEq)]
pub enum Excuse {
    /// The change may be to blame: some failed job has a red test no entry or verdict covers,
    /// or left no results.
    No,
    /// A failed job's results were read whole and no test in them is red: the job itself broke
    /// (a build, a setup step, a crash), not a test. Names the job. Never excused.
    Broke(String),
    /// Excused, but the repository's day of reruns is used up.
    Budget(String),
    Yes { words: String, secs: u64 },
}

#[cfg(test)]
pub fn excuse_with(cfg: &Tests, store: &mut Store, ledger: &Ledger, repo: &str, branch: &str, jobs: &[Option<JobResult>], now: u64) -> Excuse {
    let ctx = flaky::RunCtx { branch: branch.into(), ..flaky::RunCtx::default() };
    flaky::excuse_in(cfg, store, ledger, repo, &ctx, jobs, now)
}

/// Entries (made by hand or listed in the config's own store) whose test every tracked branch
/// reads healthy now: with `[tests] unquarantine_when_healthy` they are removed. A dormant test
/// is not healthy, and a test with no record at all is left alone.
pub fn healthy_ids(store: &Store, ledger: &Ledger, now: u64) -> Vec<u32> {
    let rows = flaky::rows(ledger, now);
    store
        .entries
        .iter()
        .filter(|e| {
            if e.kind == Kind::Skip {
                return false;
            }
            let mine: Vec<&flaky::Row> = rows.iter().filter(|r| r.test == e.test && (e.repo.is_empty() || e.repo == "*" || r.repo == e.repo)).collect();
            !mine.is_empty() && mine.iter().all(|r| r.health == View::Healthy)
        })
        .map(|e| e.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flaky::{Batch, RunInfo};

    fn entry(repo: &str, test: &str, job: &str) -> Entry {
        Entry { repo: repo.into(), test: test.into(), job: job.into(), reason: "slow network".into(), by: "me".into(), at: 100, ..Entry::default() }
    }

    fn red(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn an_entry_needs_a_reason_one_state_per_scope_and_replaces_itself() {
        let mut s = Store::default();
        let mut bare = entry("o/r", "a::t", "");
        bare.reason = " ".into();
        assert!(s.add(bare).unwrap_err().contains("reason"));
        let id = s.add(entry("o/r", "a::t", "")).unwrap();
        let mut skip = entry("o/r", "a::t", "");
        skip.kind = Kind::Skip;
        assert!(s.add(skip.clone()).unwrap_err().contains("one state per scope"));
        skip.job = "linux".into();
        assert!(s.add(skip).is_ok(), "another scope may hold the other state");
        let mut again = entry("o/r", "a::t", "");
        again.reason = "new reason".into();
        assert_eq!(s.add(again).unwrap(), id, "the same scope is updated, not duplicated");
        assert_eq!(s.entries.len(), 2);
    }

    #[test]
    fn scope_and_expiry_decide_whether_an_entry_applies() {
        let mut e = entry("o/r", "a::t", "linux");
        e.until = 500;
        assert!(e.applies("o/r", "linux", "main", "a::t", 499));
        assert!(!e.applies("o/r", "linux", "main", "a::t", 500), "expired");
        assert!(!e.applies("o/r", "windows", "main", "a::t", 1), "another job");
        assert!(!e.applies("o/other", "linux", "main", "a::t", 1), "another repository");
        assert!(entry("*", "a::t", "").applies("x/y", "any", "any", "a::t", 1));
        let mut b = entry("o/r", "a::t", "");
        b.branch = "main".into();
        assert!(b.applies("o/r", "j", "main", "a::t", 1) && !b.applies("o/r", "j", "feature", "a::t", 1));
    }

    #[test]
    fn the_config_lists_entries_and_names_the_ones_it_cannot_read() {
        let (ok, bad) = from_config(&["o/r::a::t".into(), "*::b".into(), "no-separator".into(), "bad repo::x".into()]);
        assert_eq!(ok.len(), 2);
        assert_eq!((ok[0].repo.as_str(), ok[0].test.as_str(), ok[0].by.as_str()), ("o/r", "a::t", "config"));
        assert_eq!(bad.len(), 2, "{bad:?}");
    }

    #[test]
    fn a_red_skipped_test_is_excused_and_named_apart_from_a_quarantined_one() {
        let cfg = Tests { skip: vec!["o/r::s::t".into()], ..Tests::default() };
        let mut store = Store::default();
        store.add(entry("o/r", "a::t", "")).unwrap();
        let ledger = Ledger::default();
        let v = judge(&cfg, &mut store, &ledger, "o/r", "j", "main", &red(&["s::t", "a::t"]), true, false, 1000);
        assert!(v.excused && v.skipped == red(&["s::t"]) && v.quarantined == red(&["a::t"]), "{v:?}");
        assert!(v.words().contains("skipped, still run: leave them out of the workflow's test step: s::t"), "{}", v.words());
        let skip = Entry { kind: Kind::Skip, ..entry("o/r", "k::t", "") };
        store.add(skip).unwrap();
        let v = judge(&cfg, &mut store, &ledger, "o/r", "j", "main", &red(&["k::t"]), true, false, 1000);
        assert_eq!((v.excused, v.skipped), (true, red(&["k::t"])), "an entry added by hand as skip says the same");
    }

    #[test]
    fn tests_skip_config_is_live_as_kind_skip_and_a_bad_line_is_refused() {
        let (ok, bad) = skips_from_config(&["o/r::a::t".into(), "no-separator".into()]);
        assert_eq!((ok.len(), ok[0].kind, ok[0].reason.as_str()), (1, Kind::Skip, "listed in [tests] skip"));
        assert!(bad.len() == 1 && bad[0].starts_with("skip entry"), "{bad:?}");
        let cfg = Tests { skip: vec!["o/r::a::t".into()], quarantine: vec!["o/r::b::t".into()], ..Tests::default() };
        let live = Store::default().live(&cfg, 10);
        assert_eq!(live.iter().map(|e| (e.test.as_str(), e.kind)).collect::<Vec<_>>(), [("b::t", Kind::Quarantine), ("a::t", Kind::Skip)]);
        let err = crate::config::parse_with("[tests]\nskip = [\"x\"]\n", crate::config::DEFAULTS).unwrap_err();
        assert!(err.contains("tests.skip has an entry that does not read"), "{err}");
    }

    #[test]
    fn healthy_ids_and_unseen_prune_keep_a_skip_while_until_still_expires_it() {
        let mut store = Store::default();
        let skip = Entry { kind: Kind::Skip, ..entry("o/r", "k::t", "") };
        let mut timed = Entry { kind: Kind::Skip, until: 50, ..entry("o/r", "e::t", "") };
        store.add(skip).unwrap();
        store.add(entry("o/r", "q::t", "")).unwrap();
        timed.test = "e::t".into();
        store.add(timed).unwrap();
        let gone = store.prune(10, &|_| false);
        assert_eq!(gone.iter().map(|e| e.test.as_str()).collect::<Vec<_>>(), ["q::t"], "unseen: only the quarantine goes");
        let gone = store.prune(60, &|_| true);
        assert_eq!(gone.iter().map(|e| e.test.as_str()).collect::<Vec<_>>(), ["e::t"], "until still expires a skip");
    }

    #[test]
    fn a_job_is_excused_only_when_every_red_test_is_quarantined_or_known_flaky() {
        let cfg = Tests::default();
        let mut store = Store::default();
        store.add(entry("o/r", "a::t", "")).unwrap();
        let ledger = Ledger::default();
        let v = judge(&cfg, &mut store, &ledger, "o/r", "j", "main", &red(&["a::t"]), true, false, 1000);
        assert!(v.excused && v.quarantined == red(&["a::t"]), "{v:?}");
        let v = judge(&cfg, &mut store, &ledger, "o/r", "j", "main", &red(&["a::t", "b::u"]), true, false, 1000);
        assert!(!v.excused && v.other == red(&["b::u"]), "one real failure keeps the run red");
        let v = judge(&cfg, &mut store, &ledger, "o/r", "j", "main", &[], true, false, 1000);
        assert!(!v.excused, "a job that failed with no red test failed for another reason");
        let v = judge(&cfg, &mut store, &ledger, "o/r", "j", "main", &red(&["a::t"]), false, false, 1000);
        assert!(!v.excused, "a refused or cut result file may hide a red test");
        let v = judge(&cfg, &mut store, &ledger, "o/r", "j", "main", &red(&["a::t"]), true, true, 1000);
        assert!(!v.excused, "a job of outside code is never excused");
    }

    fn flaky_ledger() -> Ledger {
        let mut l = Ledger::default();
        let pending = |sha: &str, failed: &[&str], passed: &[&str], at: u64| (Batch { sha: sha.into(), failed: failed.iter().map(|s| s.to_string()).collect(), passed: passed.iter().map(|s| flaky::short_hash(s)).collect(), ..Batch::default() }, at);
        let info = RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, ..RunInfo::default() };
        // Red then green on one commit: flaky evidence on a tracked branch.
        for (i, (b, at)) in [pending(SHA, &["a::t"], &[], 1000), pending(SHA, &[], &["a::t"], 1100)].into_iter().enumerate() {
            l.add_pending("o/r", "j", 10 + i as u64, b, at);
            l.settle_run("o/r", 10 + i as u64, &info, 20);
        }
        l
    }

    #[test]
    fn a_known_flaky_test_is_excused_after_the_hour_and_not_before() {
        let l = flaky_ledger();
        let (mut store, cfg) = (Store::default(), Tests::default());
        let soon = judge(&cfg, &mut store, &l, "o/r", "j", "feature", &red(&["a::t"]), true, false, 1000 + 60);
        assert!(!soon.excused, "the verdict has not stood for an hour");
        let later = judge(&cfg, &mut store, &l, "o/r", "j", "feature", &red(&["a::t"]), true, false, 1000 + 3700);
        assert!(later.excused && later.flaky == red(&["a::t"]), "{later:?}");
        let off = Tests { auto_quarantine: false, ..Tests::default() };
        assert!(!judge(&off, &mut store, &l, "o/r", "j", "feature", &red(&["a::t"]), true, false, 1000 + 3700).excused, "auto_quarantine = false");
        assert!(!judge(&cfg, &mut store, &l, "o/r", "other-job", "feature", &red(&["a::t"]), true, false, 1000 + 3700).excused, "history is per job");
    }

    #[test]
    fn a_test_a_person_released_is_not_excused_again_until_it_has_failed_once_more() {
        let l = flaky_ledger();
        let (mut store, cfg) = (Store::default(), Tests::default());
        store.add(entry("o/r", "a::t", "")).unwrap();
        let gone = store.remove("o/r", "a::t", "", "", 5000);
        assert_eq!(gone.len(), 1);
        let first = judge(&cfg, &mut store, &l, "o/r", "j", "main", &red(&["a::t"]), true, false, 9000);
        assert!(!first.excused, "the first failure after a release is the change's to answer for");
        let second = judge(&cfg, &mut store, &l, "o/r", "j", "main", &red(&["a::t"]), true, false, 9100);
        assert!(second.excused, "then the verdict applies again");
    }

    #[test]
    fn a_dormant_test_is_never_excused_by_a_verdict() {
        let mut l = flaky_ledger();
        let info = RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, ..RunInfo::default() };
        // The job ran on for more than a week and the test was not in it.
        let later = 1000 + 8 * 86_400;
        l.add_pending("o/r", "j", 50, Batch { sha: "4".repeat(40), failed: red(&["other::t"]), ..Batch::default() }, later);
        l.settle_run("o/r", 50, &info, 20);
        let mut store = Store::default();
        let v = judge(&Tests::default(), &mut store, &l, "o/r", "j", "main", &red(&["a::t"]), true, false, later + 10);
        assert!(!v.excused, "{v:?}");
    }

    #[test]
    fn a_test_with_no_history_and_one_of_another_workflow_are_never_excused() {
        let l = flaky_ledger();
        let mut store = Store::default();
        let cfg = Tests::default();
        let later = 1000 + 3700;
        assert!(judge(&cfg, &mut store, &l, "o/r", "j", "main", &red(&["a::t"]), true, false, later).excused, "known flaky: excused");
        let v = judge(&cfg, &mut store, &l, "o/r", "j", "main", &red(&["brand::new"]), true, false, later);
        assert!(!v.excused && v.other == red(&["brand::new"]), "a test no tracked branch has seen has no history to excuse it: {v:?}");
        // The history of `a::t` was made by a workflow file; the same job name in another one is another test.
        let mut l2 = Ledger::default();
        let info = RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, workflow: "a.yml".into(), ..RunInfo::default() };
        for (i, sha) in [SHA, "1123456789abcdef0123456789abcdef01234567"].iter().enumerate() {
            let b = Batch { sha: (*sha).into(), failed: red(&["a::t"]), passed: vec![crate::flaky::short_hash("a::t")], ..Batch::default() };
            l2.add_pending("o/r", "j", 70 + i as u64, b, 1000 + i as u64);
            l2.settle_run("o/r", 70 + i as u64, &RunInfo { head_sha: (*sha).into(), ..info.clone() }, 20);
        }
        assert!(judge_in(&cfg, &mut store, &l2, "o/r", "j", "j", "a.yml", "main", &red(&["a::t"]), true, false, later, &[]).excused);
        assert!(!judge_in(&cfg, &mut store, &l2, "o/r", "j", "j", "b.yml", "main", &red(&["a::t"]), true, false, later, &[]).excused);
    }

    #[test]
    fn a_job_of_one_name_in_two_workflows_on_one_commit_does_not_excuse_the_failing_one() {
        let mut l = Ledger::default();
        let run = |l: &mut Ledger, id: u64, wf: &str, sha: &str, b: Batch, at: u64| {
            let info = RunInfo { branch: "main".into(), head_sha: sha.into(), tracked: true, workflow: wf.into(), ..RunInfo::default() };
            l.add_pending("o/r", "j", id, Batch { sha: sha.into(), ..b }, at);
            l.settle_run("o/r", id, &info, 20);
        };
        let pass = || Batch { passed: vec![crate::flaky::short_hash("a::t")], ..Batch::default() };
        let fail = || Batch { failed: red(&["a::t"]), ..Batch::default() };
        for (i, sha) in [SHA, "1123456789abcdef0123456789abcdef01234567"].iter().enumerate() {
            run(&mut l, 80 + 2 * i as u64, "a.yml", sha, pass(), 1000 + i as u64);
            run(&mut l, 81 + 2 * i as u64, "b.yml", sha, fail(), 1000 + i as u64);
        }
        let cfg = Tests { quarantine_broken: true, ..Tests::default() };
        let mut store = Store::default();
        let later = 1000 + 3700;
        let v = judge_in(&cfg, &mut store, &l, "o/r", "j", "j", "b.yml", "main", &red(&["a::t"]), true, false, later, &[]);
        assert!(v.flaky.is_empty(), "a.yml's passes are not b.yml's: {v:?}");
    }

    #[test]
    fn broken_tests_are_excused_only_when_asked_to() {
        let mut l = Ledger::default();
        let info = RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, ..RunInfo::default() };
        for (i, sha) in [SHA, "1123456789abcdef0123456789abcdef01234567"].iter().enumerate() {
            l.add_pending("o/r", "j", 20 + i as u64, Batch { sha: (*sha).into(), failed: red(&["b::t"]), ..Batch::default() }, 1000 + i as u64);
            l.settle_run("o/r", 20 + i as u64, &RunInfo { head_sha: (*sha).into(), ..info.clone() }, 20);
        }
        let mut store = Store::default();
        let now = 1000 + 7200;
        assert!(!judge(&Tests::default(), &mut store, &l, "o/r", "j", "main", &red(&["b::t"]), true, false, now).excused);
        let on = Tests { quarantine_broken: true, ..Tests::default() };
        let v = judge(&on, &mut store, &l, "o/r", "j", "main", &red(&["b::t"]), true, false, now);
        assert!(v.excused && v.broken == red(&["b::t"]), "{v:?}");
    }

    #[test]
    fn a_run_is_excused_only_when_every_failed_job_is_and_the_days_budget_holds() {
        let l = flaky_ledger();
        let mut store = Store::default();
        store.add(entry("o/r", "q::t", "")).unwrap();
        let job = |key: &str, red_names: &[&str], secs: u64| Some(JobResult { key: key.into(), red: red(red_names), complete: true, outside: false, secs, files: Vec::new(), ..Default::default() });
        let cfg = Tests::default();
        let now = 1000 + 7200;
        let yes = excuse_with(&cfg, &mut store, &l, "o/r", "main", &[job("j", &["a::t"], 60), job("k", &["q::t"], 30)], now);
        assert!(matches!(&yes, Excuse::Yes { secs: 90, words } if words.contains("known flaky: a::t") && words.contains("quarantined: q::t")), "{yes:?}");
        let old_only = Tests { rerun_new_tests: false, ..Tests::default() };
        assert_eq!(excuse_with(&old_only, &mut store, &l, "o/r", "main", &[job("j", &["a::t"], 1), job("k", &["real::t"], 1)], now), Excuse::No, "one real failure, new tests not run again");
        assert!(matches!(excuse_with(&cfg, &mut store, &l, "o/r", "main", &[job("j", &["a::t"], 1), job("k", &["real::t"], 1)], now), Excuse::Yes { words, .. } if words.contains("new, to see if they pass again: real::t")), "a test with no history is run again once");
        assert_eq!(excuse_with(&cfg, &mut store, &l, "o/r", "main", &[job("j", &["a::t"], 1), None], now), Excuse::No, "a failed job with no results");
        assert_eq!(excuse_with(&cfg, &mut store, &l, "o/r", "main", &[], now), Excuse::No);
        let small = Tests { rerun_budget_mins: 1, ..Tests::default() };
        assert!(matches!(excuse_with(&small, &mut store, &l, "o/r", "main", &[job("j", &["a::t"], 61)], now), Excuse::Budget(_)));
        let mut spent = flaky_ledger();
        spent.spend("o/r", 100, now - 10);
        let capped = Tests { rerun_budget_mins: 2, ..Tests::default() };
        assert!(matches!(excuse_with(&capped, &mut store, &spent, "o/r", "main", &[job("j", &["a::t"], 30)], now), Excuse::Budget(_)), "100 + 30 s is over 2 minutes");
        assert!(matches!(excuse_with(&capped, &mut store, &spent, "o/r", "main", &[job("j", &["a::t"], 30)], now + 90_000), Excuse::Yes { .. }), "a day later the budget is fresh");
        let none = Tests { rerun_budget_mins: 0, ..Tests::default() };
        assert!(matches!(excuse_with(&none, &mut store, &spent, "o/r", "main", &[job("j", &["a::t"], 1)], now), Excuse::Budget(_)), "0 minutes and 0 percent is no budget, not an unlimited one");
    }

    #[test]
    fn a_job_that_failed_with_clean_results_is_told_apart_from_a_test_failure_and_a_job_that_asked_is_not_run_again() {
        let l = flaky_ledger();
        let mut store = Store::default();
        store.add(entry("o/r", "q::t", "")).unwrap();
        let (cfg, now) = (Tests::default(), 1000 + 7200);
        let job = |key: &str, red_names: &[&str], complete: bool, no_rerun: bool| Some(JobResult { key: key.into(), red: red(red_names), complete, secs: 5, optout_jobs: if no_rerun { vec!["*".into()] } else { Vec::new() }, ..Default::default() });
        let said = |jobs: &[Option<JobResult>], store: &mut Store| excuse_with(&cfg, store, &l, "o/r", "main", jobs, now);
        assert_eq!(said(&[job("build", &[], true, false)], &mut store), Excuse::Broke("build".into()), "failed, results read whole, nothing red: the job broke");
        assert_eq!(said(&[job("j", &["a::t"], true, false), job("build", &[], true, false)], &mut store), Excuse::Broke("build".into()), "one flaky job does not hide a broken one");
        assert_eq!(said(&[job("build", &[], false, false)], &mut store), Excuse::No, "a result file that did not read whole proves nothing");
        assert_eq!(said(&[None], &mut store), Excuse::No, "no results at all");
        let known_only = Tests { rerun_new_tests: false, ..Tests::default() };
        assert_eq!(excuse_with(&known_only, &mut store, &l, "o/r", "main", &[job("j", &["real::t"], true, false)], now), Excuse::No, "a red test the change may own is not a broken job");
        assert!(matches!(said(&[job("j", &["a::t"], true, false)], &mut store), Excuse::Yes { .. }));
        assert_eq!(said(&[job("j", &["a::t"], true, true), job("k", &["q::t"], true, true)], &mut store), Excuse::No, "excused tests, but the jobs asked for no rerun (`rerun = off` of the job note)");
        assert_eq!(excuse_with(&known_only, &mut store, &l, "o/r", "main", &[job("j", &["real::t"], true, true)], now), Excuse::No, "the switch only matters when the run would have been run again");
    }

    #[test]
    fn an_entry_goes_when_its_test_is_healthy_on_every_tracked_branch() {
        let mut l = flaky_ledger();
        let mut store = Store::default();
        store.add(entry("o/r", "a::t", "")).unwrap();
        assert!(healthy_ids(&store, &l, 2000).is_empty(), "flaky: it stays");
        let info = RunInfo { branch: "main".into(), head_sha: SHA.into(), tracked: true, ..RunInfo::default() };
        for i in 0..10u64 {
            let sha = format!("{:040x}", i + 7);
            l.add_pending("o/r", "j", 100 + i, Batch { sha, passed: vec![flaky::short_hash("a::t")], ..Batch::default() }, 1200 + i * 86_400);
            l.settle_run("o/r", 100 + i, &RunInfo { head_sha: format!("{:040x}", i + 7), ..info.clone() }, 20);
        }
        assert_eq!(healthy_ids(&store, &l, 1200 + 10 * 86_400), vec![1]);
        let mut skipped = Store::default();
        skipped.add(Entry { kind: Kind::Skip, ..entry("o/r", "a::t", "") }).unwrap();
        assert!(healthy_ids(&skipped, &l, 1200 + 10 * 86_400).is_empty(), "a skip is a person's decision about a test that is healthy: it stays");
        let other = Store { entries: vec![Entry { id: 9, ..entry("o/r", "never::seen", "") }], ..Store::default() };
        assert!(healthy_ids(&other, &l, 2000).is_empty(), "no record: left alone");
    }

    #[test]
    fn prune_drops_the_expired_and_the_ones_nobody_runs() {
        let mut s = Store::default();
        let mut old = entry("o/r", "old::t", "");
        old.until = 50;
        s.add(old).unwrap();
        s.add(entry("o/r", "live::t", "")).unwrap();
        s.add(entry("o/r", "gone::t", "")).unwrap();
        let gone = s.prune(100, &|e| e.test != "gone::t");
        assert_eq!(gone.len(), 2);
        assert_eq!(s.entries.len(), 1);
    }

    #[test]
    fn quarantine_byte_cap_drops_the_oldest_by_time_and_remembers_it() {
        let d = state_dir();
        let dir = d.to_str().unwrap();
        let mut s = Store::default();
        for (name, at) in [("recent", 30), ("old", 20)] {
            s.add(Entry { branch: "x".repeat(MAX_STORE_BYTES / 2), at, ..entry("o/r", name, "") }).unwrap();
        }
        s.remove("o/r", "released", "", "", 10);
        s.save(dir).unwrap();
        assert!(d.join("quarantine.json").metadata().unwrap().len() <= MAX_STORE_BYTES as u64);
        let kept = Store::load(dir).unwrap();
        assert!(kept.releases.is_empty());
        assert_eq!(kept.entries.len(), 1);
        assert_eq!(kept.entries[0].test, "recent");
        assert!(doctor(dir, 100).iter().any(|(level, msg, _)| level == "WARN" && msg.contains("quarantine.json dropped 2 oldest")));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn quarantine_count_caps_keep_the_newest_entries_and_releases() {
        let d = state_dir();
        let dir = d.to_str().unwrap();
        let mut s = Store::default();
        for i in 0..=MAX_ENTRIES {
            s.add(Entry { at: (MAX_ENTRIES - i) as u64, ..entry("o/r", &format!("test-{i}"), "") }).unwrap();
        }
        for i in 0..=MAX_RELEASES {
            s.release("o/r", &format!("released-{i}"), (MAX_RELEASES - i) as u64);
        }
        s.save(dir).unwrap();
        let kept = Store::load(dir).unwrap();
        assert_eq!(kept.entries.len(), MAX_ENTRIES);
        assert_eq!(kept.releases.len(), MAX_RELEASES);
        assert!(kept.entries.iter().all(|e| e.at > 0));
        assert!(kept.releases.iter().all(|r| r.at > 0));
        assert_eq!(kept.dropped, 2);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn quarantine_noop_and_failed_save_publish_no_removal() {
        let d = state_dir();
        let dir = d.to_str().unwrap();
        Store::transaction(dir, |s| Ok(assert!(s.remove_id(7, 1).is_none()))).unwrap();
        let path = d.join("quarantine.json");
        assert!(!path.exists());
        Store::transaction(dir, |s| s.add(entry("o/r", "old", ""))).unwrap();
        let err = Store::transaction(dir, |s| {
            s.remove_id(1, 2).unwrap();
            s.audit(2, "ci-pool", "removed old");
            std::fs::rename(&path, d.join("original")).unwrap();
            std::fs::create_dir(&path).unwrap();
            Ok(())
        }).unwrap_err();
        assert!(err.contains("quarantine.json"), "{err}");
        assert!(read_log(dir).unwrap().is_empty());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn quarantine_reads_at_the_byte_cap_and_rejects_one_more_byte() {
        let d = state_dir();
        let dir = d.to_str().unwrap();
        let path = d.join("quarantine.json");
        let mut bytes = br#"{"next_id":0,"entries":[],"releases":[]}"#.to_vec();
        bytes.resize(MAX_STORE_BYTES, b' ');
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(Store::load(dir).unwrap().dropped, 0);
        bytes.push(b' ');
        std::fs::write(&path, bytes).unwrap();
        assert!(Store::load(dir).unwrap_err().contains("byte cap"));
        assert!(doctor(dir, 1).iter().any(|(level, msg, _)| level == "FAIL" && msg.contains("byte cap")));
        std::fs::remove_dir_all(d).unwrap();
    }

    fn state_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cipool-quar-{}-{}-{:?}", std::process::id(), crate::util::now_ms(), std::thread::current().id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_store_and_its_log_survive_a_restart_and_a_bad_file_is_an_error() {
        let d = state_dir();
        let dir = d.to_str().unwrap();
        assert!(Store::load(dir).unwrap().entries.is_empty());
        let mut s = Store::default();
        s.add(entry("o/r", "a::t", "")).unwrap();
        s.save(dir).unwrap();
        assert_eq!(Store::load(dir).unwrap().entries.len(), 1);
        log(dir, 1, "me", "quarantined a::t").unwrap();
        assert!(std::fs::read_to_string(d.join("quarantine.log")).unwrap().contains("me quarantined a::t"));
        std::fs::write(d.join("quarantine.json"), "{nope").unwrap();
        assert!(Store::load(dir).unwrap_err().contains("quarantine.json"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
