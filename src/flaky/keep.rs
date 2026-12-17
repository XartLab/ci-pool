//! The ledger's file, `tests.json`. The supervisor loads it once and keeps it (`flaky::kept`),
//! writing it when it changed; every write goes through `write_atomic_keeping`, so the file is
//! whole or the one before, and the version before the last write stays beside it as
//! `tests.json.prev` (itself written through a temp file and a rename).
//!
//! At start a file that was read and does not parse is damaged: it is set aside as
//! `tests.json.bad.<time>` (the newest three are kept) and the ledger is read from
//! `tests.json.prev` instead; with no readable `.prev` the history starts again. Either way it is
//! said in the log, kept in the ledger (`Recovery`) and shown by `doctor`. A file that could not
//! be read at all (another program holds it open, no access) is not damaged: the read is tried a
//! few times, and then `open` gives the reason. The pool does not stop for it (`kept` runs
//! without the file, writes nothing over it and merges what it gathered once it reads, with
//! `Ledger::absorb`), so that newer data is never replaced by older or by none.

use super::{Ledger, MAX_COMMITS_PER_REPO, MAX_HEALTH, MAX_STATE_BYTES, STATE_CAP};
use std::collections::BTreeMap;
use crate::log;
use crate::util::prev_of;
use serde::{Deserialize, Serialize};
use std::io;
use std::time::Duration;

/// The ledger was not read from `tests.json` as it stood.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Recovery {
    pub at: u64,
    /// Read from `tests.json.prev` (the history up to the write before the last); false: no
    /// version could be read and the history started again.
    pub from_prev: bool,
    pub why: String,
}

/// How a ledger came to be loaded.
#[derive(Debug, PartialEq)]
pub enum How {
    /// No file: a new ledger.
    Fresh,
    Read,
    /// `tests.json` did not read, `tests.json.prev` did.
    FromPrev(String),
    /// Neither read.
    Again(String),
}

/// How often and how long a read that failed is tried again: about a second in all.
const READ_PAUSES_MS: [u64; 5] = [100, 200, 200, 250, 250];

/// Reads with `read`, again after each pause while it fails with anything but the file not being
/// there (a sharing violation, access denied: for the moment, or for good).
pub(super) fn read_stable(read: impl FnMut() -> io::Result<Vec<u8>>, pauses: &[Duration]) -> io::Result<Vec<u8>> {
    crate::util::retry_busy(pauses, |e| e.kind() != io::ErrorKind::NotFound, read)
}

fn read_file(path: &str) -> io::Result<Vec<u8>> {
    let pauses: Vec<Duration> = READ_PAUSES_MS.iter().map(|m| Duration::from_millis(*m)).collect();
    read_stable(|| std::fs::read(path), &pauses)
}

/// The ledger the bytes of the file and of the version before it make. Pure: `main` is what
/// reading the file gave and `prev` reads the version before it (asked only when it is needed).
/// Only a file that was read and does not parse is damaged. A read that failed is an error: it
/// says nothing about what is in the file, and starting from the version before it (or from
/// nothing) would drop the newer data the file holds.
pub(super) fn load_from(main: io::Result<Vec<u8>>, prev: impl FnOnce() -> io::Result<Vec<u8>>) -> Result<(Ledger, How), String> {
    let why = match main {
        Ok(bytes) => match serde_json::from_slice::<Ledger>(&bytes) {
            Ok(l) => return Ok((l, How::Read)),
            Err(e) => format!("does not parse: {e}"),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Ledger::default(), How::Fresh)),
        Err(e) => return Err(format!("tests.json cannot be read: {e}")),
    };
    match prev() {
        Ok(bytes) => match serde_json::from_slice::<Ledger>(&bytes) {
            Ok(l) => Ok((l, How::FromPrev(why))),
            Err(e) => Ok((Ledger::default(), How::Again(format!("{why}; tests.json.prev: does not parse: {e}")))),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((Ledger::default(), How::Again(format!("{why}; tests.json.prev: not there")))),
        Err(e) => Err(format!("tests.json {why}, and tests.json.prev cannot be read: {e}")),
    }
}

/// How many `tests.json.bad.<time>` files are kept.
pub const BAD_KEEP: usize = 3;

/// Which of the damaged files named `names` go: all but the newest `keep` (the time is the
/// number at the end; a bare `tests.json.bad` of an older version is the oldest). Names that are
/// not that are never named.
pub fn bad_to_remove(names: &[String], keep: usize) -> Vec<String> {
    let mut bad: Vec<(u64, &String)> = names.iter().filter_map(|n| if n == "tests.json.bad" { Some((0, n)) } else { n.strip_prefix("tests.json.bad.").and_then(|t| t.parse::<u64>().ok()).map(|t| (t, n)) }).collect();
    bad.sort();
    let drop = bad.len().saturating_sub(keep);
    bad.into_iter().take(drop).map(|(_, n)| n.clone()).collect()
}

/// A crash between parking a damaged file and replacing it leaves the recovery record here.
/// A missing main file on its own still means that the history was deliberately removed.
fn interrupted(path: &str) -> Result<(Ledger, How), String> {
    let record = format!("{path}.recovering");
    let recovery: Recovery = match read_file(&record) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{record} does not parse: {e}"))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Ledger::default(), How::Fresh)),
        Err(e) => return Err(format!("{record} cannot be read: {e}")),
    };
    let prev = prev_of(path);
    let bytes = read_file(&prev).map_err(|e| format!("{prev} cannot be read: {e}"))?;
    let mut ledger: Ledger = serde_json::from_slice(&bytes).map_err(|e| format!("{prev} does not parse: {e}"))?;
    let how = How::FromPrev(recovery.why.clone());
    ledger.recovered = Some(recovery);
    Ok((ledger, how))
}

fn finish_recovery(path: &str) -> Result<(), String> {
    match std::fs::remove_file(format!("{path}.recovering")) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove {path}.recovering: {e}")),
    }
}

/// Sets the damaged `tests.json` aside as `tests.json.bad.<at>`, and removes the older ones.
fn set_aside(state_dir: &str, at: u64) -> Result<(), String> {
    let path = format!("{state_dir}/tests.json");
    let bad = format!("{path}.bad.{at}");
    let pauses: Vec<Duration> = READ_PAUSES_MS.iter().map(|m| Duration::from_millis(*m)).collect();
    crate::util::retry_busy(&pauses, |e| e.kind() != io::ErrorKind::NotFound, || std::fs::rename(&path, &bad)).map_err(|e| format!("could not set {path} aside as {bad}: {e}"))?;
    let names: Vec<String> = std::fs::read_dir(state_dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    for n in bad_to_remove(&names, BAD_KEEP) {
        let _ = std::fs::remove_file(format!("{state_dir}/{n}"));
    }
    Ok(())
}

impl Ledger {
    pub fn load(state_dir: &str) -> Ledger {
        Ledger::load_checked(state_dir).unwrap_or_default()
    }

    /// A missing file is an empty ledger; a file that does not read or parse is an error, not an empty ledger.
    /// The tables of known tests come from their own files.
    pub fn load_checked(state_dir: &str) -> Result<Ledger, String> {
        let path = format!("{state_dir}/tests.json");
        let mut l: Ledger = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{path} does not parse: {e}"))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => interrupted(&path)?.0,
            Err(e) => return Err(format!("{path} cannot be read: {e}")),
        };
        let (tables, bad) = super::seen::load_dir(state_dir);
        for (file, why) in bad {
            l.note_seen_bad(&file, &why, 0);
        }
        l.adopt_seen(tables);
        Ok(l)
    }

    /// For the supervisor: the ledger, recovered from `tests.json.prev` when the file does not
    /// parse (the file is then set aside as `tests.json.bad.<at>`). An error when the file cannot
    /// be read at all: nothing is replaced, and the caller runs without it.
    pub fn open(state_dir: &str, at: u64) -> Result<(Ledger, How), String> {
        let path = format!("{state_dir}/tests.json");
        let (mut l, mut how) = load_from(read_file(&path), || read_file(&prev_of(&path)))?;
        match &how {
            How::FromPrev(why) | How::Again(why) => {
                let recovery = Recovery { at, from_prev: matches!(how, How::FromPrev(_)), why: why.clone() };
                if recovery.from_prev {
                    let record = serde_json::to_vec(&recovery).map_err(|e| e.to_string())?;
                    crate::util::write_atomic(format!("{path}.recovering"), &record).map_err(|e| format!("cannot record recovery of {path}: {e}"))?;
                }
                if let Err(e) = set_aside(state_dir, at) {
                    log!("{e}: it stays where it is and is written over by the next write");
                }
                l.recovered = Some(recovery);
            }
            How::Fresh => (l, how) = interrupted(&path)?,
            How::Read if l.recovered.is_some() => finish_recovery(&path)?,
            How::Read => {}
        }
        let (tables, bad) = super::seen::load_dir(state_dir);
        for (file, why) in bad {
            // The damaged file is kept aside; the repository's tests read as unknown until its
            // table has learned again, and `doctor` says so until then.
            let why = match super::seen::set_aside(state_dir, &file) {
                Ok(()) => why,
                Err(e) => format!("{why} (not set aside: {e})"),
            };
            log!("tests: {file}: {why}: the known tests of that repository start again and none of its tests reads as new until they are learned");
            l.note_seen_bad(&file, &why, at);
        }
        l.adopt_seen(tables);
        Ok((l, how))
    }

    /// This ledger, read from the file, with what `other` gathered while the file could not be
    /// read merged in. Records of one commit add up (the executions they count are other ones),
    /// results waiting and call-outs are kept together (a call-out once), what is known of a test
    /// is the newer of the two with the runs counted of both, and counters add. Bounded as ever.
    pub fn absorb(mut self, other: Ledger, pending_cap: usize, at: u64) -> Ledger {
        for c in other.commits {
            match self.commits.iter_mut().find(|m| m.repo == c.repo && m.job == c.job && m.workflow == c.workflow && m.sha == c.sha) {
                Some(m) => {
                    for (h, [red, green]) in c.tests {
                        let e = m.tests.entry(h).or_default();
                        e[0] += red;
                        e[1] += green;
                    }
                    m.names.extend(c.names);
                    m.at = m.at.max(c.at);
                    if c.run != 0 {
                        (m.run, m.branch, m.pr) = (c.run, c.branch, c.pr);
                    }
                    m.tracked |= c.tracked;
                    if c.green.is_some() {
                        m.green = c.green;
                    }
                }
                None => self.commits.push(c),
            }
        }
        self.pending.extend(other.pending);
        self.pins.absorb(other.pins);
        self.seen.extend(other.seen);
        self.seen_adopted |= other.seen_adopted;
        for (k, h) in other.health {
            match self.health.get_mut(&k) {
                Some(m) => {
                    let (runs, fails, evidence) = (m.runs + h.runs, m.fails + h.fails, m.evidence + h.evidence);
                    let first = [m.first_seen, h.first_seen].into_iter().filter(|t| *t > 0).min().unwrap_or(0);
                    if h.last_seen >= m.last_seen {
                        *m = h;
                    }
                    (m.runs, m.fails, m.evidence, m.first_seen) = (runs, fails, evidence, first);
                }
                None => {
                    self.health.insert(k, h);
                }
            }
        }
        for (k, at) in other.jobs {
            let e = self.jobs.entry(k).or_insert(0);
            *e = (*e).max(at);
        }
        for c in other.callouts {
            if !self.callouts.iter().any(|x| x.repo == c.repo && x.head_sha == c.head_sha && x.test == c.test) {
                self.callouts.push(c);
            }
        }
        let over = self.callouts.len().saturating_sub(super::MAX_CALLOUTS);
        if over > 0 {
            self.callouts.sort_by_key(|c| c.at);
        }
        self.callouts.drain(..over);
        for n in other.failnotes {
            match self.failnotes.iter_mut().find(|x| x.repo == n.repo && x.test == n.test) {
                Some(x) if x.at < n.at => *x = n,
                Some(_) => {}
                None => self.failnotes.push(n),
            }
        }
        if self.failnotes.len() > super::failnote::MAX_FAILNOTES {
            self.failnotes.sort_by_key(|n| n.at);
            let over = self.failnotes.len() - super::failnote::MAX_FAILNOTES;
            self.failnotes.drain(..over);
        }
        for (repo, m) in other.metrics {
            let e = self.metrics.entry(repo).or_default();
            e.caught += m.caught;
            e.new_tests += m.new_tests;
            e.rerun_secs += m.rerun_secs;
            e.excused += m.excused;
            e.mass += m.mass;
            e.refused += m.refused;
            e.refused_at = e.refused_at.max(m.refused_at);
            e.cut += m.cut;
            e.cut_at = e.cut_at.max(m.cut_at);
            e.unread += m.unread;
            if m.unread > 0 && m.unread_at >= e.unread_at {
                e.unread_at = m.unread_at;
                e.unread_path = m.unread_path;
            }
            for (kind, f) in m.faults {
                let old = e.faults.entry(kind).or_default();
                old.n = old.n.saturating_add(f.n);
                if old.recent.is_empty() && old.at != 0 {
                    old.recent.push(old.at);
                }
                old.recent.extend(f.recent);
                old.recent.sort_unstable();
                old.recent.drain(..old.recent.len().saturating_sub(super::jobtime::FAULT_RECENT));
                if f.at >= old.at {
                    old.at = f.at;
                    old.last = f.last;
                }
            }
            e.trim_faults(at);
            for [day, seconds] in m.job_days {
                match e.job_days.iter_mut().find(|d| d[0] == day) {
                    Some(d) => d[1] += seconds,
                    None => e.job_days.push([day, seconds]),
                }
            }
            e.job_days.sort_unstable();
            e.job_days.drain(..e.job_days.len().saturating_sub(super::jobtime::JOB_DAYS));
            e.spent.extend(m.spent);
            e.spent.sort_unstable();
        }
        let d = &mut self.dropped;
        (d.pr, d.branch, d.expired, d.at) = (d.pr + other.dropped.pr, d.branch + other.dropped.branch, d.expired + other.dropped.expired, d.at.max(other.dropped.at));
        d.history_at = d.history_at.max(other.dropped.history_at);
        self.limit_pending(at, pending_cap);
        self.trim();
        self.trim_health();
        self
    }

    /// Bytes the file would have.
    fn encoded_len(&self) -> usize {
        serde_json::to_vec(self).map(|t| t.len()).unwrap_or(usize::MAX)
    }

    /// Brings what would be written under `STATE_CAP`, by construction and whatever the bounds of
    /// the parts allow together: while it is over, the largest of the parts (results waiting for
    /// GitHub, run counters, call-outs, test health, commit records) gives up its oldest or
    /// least important half. Returns the size afterwards. A ledger of normal size is untouched.
    pub fn fit(&mut self) -> usize {
        self.prune_jobs();
        let mut size = self.encoded_len();
        while size > STATE_CAP {
            self.dropped.history_at = crate::util::now();
            let parts = [
                (serde_json::to_vec(&self.pending).map_or(0, |t| t.len()), 0u8),
                (serde_json::to_vec(&self.metrics).map_or(0, |t| t.len()), 1),
                (serde_json::to_vec(&self.callouts).map_or(0, |t| t.len()), 2),
                (serde_json::to_vec(&self.health).map_or(0, |t| t.len()), 3),
                (serde_json::to_vec(&self.commits).map_or(0, |t| t.len()), 4),
                (serde_json::to_vec(&self.failnotes).map_or(0, |t| t.len()), 5),
            ];
            let Some(&(_, biggest)) = parts.iter().max_by_key(|p| p.0) else { break };
            match biggest {
                0 => self.shed_pending(),
                1 => self.shed_metrics(),
                2 => {
                    self.callouts.sort_by_key(|c| c.at);
                    let n = self.callouts.len();
                    self.callouts.drain(..n.div_ceil(2));
                }
                3 => self.trim_health_to(self.health.len() / 2),
                5 => self.shed_failnotes(),
                _ => self.shed_commits(),
            }
            let now = self.encoded_len();
            if now >= size {
                break;
            }
            size = now;
        }
        size
    }

    /// Writes the file whole (compact), atomically. With `keep_prev` the file being replaced
    /// becomes `tests.json.prev`: only when it is known to be a good one. A ledger over
    /// `STATE_CAP` is not written (`fit` brings it under first).
    pub fn save(&self, state_dir: &str, keep_prev: bool) -> Result<(), String> {
        let text = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        if text.len() > STATE_CAP {
            return Err(format!("{state_dir}/tests.json would be {} bytes, over its cap of {STATE_CAP}", text.len()));
        }
        let dst = format!("{state_dir}/tests.json");
        let wrote = if keep_prev { crate::util::write_atomic_keeping(&dst, &text) } else { crate::util::write_atomic(&dst, &text) };
        wrote.map_err(|e| format!("{dst}: {e}"))?;
        if !keep_prev && self.recovered.is_some() {
            finish_recovery(&dst)?;
        }
        Ok(())
    }
}

/// The doctor's lines about the file and what the ledger says of itself: `(level, what, fix)`.
pub(super) fn file_checks(state_dir: &str, pending_cap: usize, now: u64) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    let mut say = |l: &str, w: String, f: &str| out.push((l.into(), w, f.into()));
    let path = format!("{state_dir}/tests.json");
    let probe = format!("{state_dir}/tests.json.probe");
    match crate::util::write_atomic(&probe, b"x").and_then(|_| std::fs::remove_file(&probe)) {
        Ok(()) => {}
        Err(e) => say("FAIL", format!("test results: {state_dir} is not writable ({e}): no test history is kept"), "give the pool's user write access to the state directory"),
    }
    match Ledger::load_checked(state_dir) {
        Err(e) if e.contains("cannot be read") => say("FAIL", format!("test results: {e}"), "the pool runs without it: the test history is kept in memory only and nothing is written over the file (it would replace newer data with older); the pool reads it again every 5 minutes and merges what it gathered once it can. Close what holds it open (a backup or virus scan, another program) or give the pool's user read access"),
        Err(e) => match std::fs::read(prev_of(&path)).ok().and_then(|b| serde_json::from_slice::<Ledger>(&b).ok()) {
            Some(prev) => say("WARN", format!("test results: {e}; tests.json.prev reads ({} commit records)", prev.commits.len()), "nothing to do: the pool reads the history from tests.json.prev when it starts, sets the damaged file aside as tests.json.bad.<time> and says so here"),
            None => say("FAIL", format!("test results: {e}; tests.json.prev does not read either"), "the pool sets the file aside as tests.json.bad.<time> when it starts and starts the history again; delete the tests.json.bad.* files when done"),
        },
        Ok(l) => {
            let size = std::fs::metadata(&path).map(|m| m.len() as usize).unwrap_or(0);
            let pending = l.pending_bytes();
            if pending > pending_cap {
                say("WARN", format!("test results: tests.json holds {pending} waiting bytes, over [tests] pending_bytes ({pending_cap})"), "the pool drops the oldest pull request results first, then the oldest remaining results");
            }
            if size > STATE_CAP {
                say("WARN", format!("test results: tests.json is {} MB, over its {} MB cap (a file from an older build)", size >> 20, STATE_CAP >> 20), "nothing to do: the next write drops the oldest commit records and the least important health records until it fits; the history is never deleted whole");
            } else if size * 10 > STATE_CAP * 9 {
                say("WARN", format!("test results: tests.json is {} MB of its {} MB cap: the oldest commits are being dropped", size >> 20, STATE_CAP >> 20), "nothing to do; keep fewer tests per job or accept the shorter history");
            } else if pending <= pending_cap {
                say("PASS", format!("test results: {} commit records, {} tests tracked, {} job results waiting for GitHub ({} KB of {} KB)", l.commits.len(), l.health.len(), l.pending.len(), pending / 1024, pending_cap / 1024), "");
            }
            for (repo, m) in &l.metrics {
                if m.refused > 0 && m.refused_at + 7 * 86_400 > now {
                    say("WARN", format!("test results: {} result file(s) of {repo} were refused (not JUnit, over {} MB, cut short or malformed), last {}", m.refused, crate::junit::MAX_FILE / 1_048_576, crate::util::fmt_iso(m.refused_at)), "the job log names each file and why (`slot-exec: test results PATH refused: ...`); until fixed, a failed job with such a file is never excused as flaky");
                }
            }
            let d = l.dropped();
            if d.history_at != 0 && now.saturating_sub(d.history_at) < 7 * 86_400 {
                say("WARN", format!("test results: tests.json exceeded its {} MB cap and dropped the oldest records in the largest categories, last {}", STATE_CAP >> 20, crate::util::fmt_iso(d.history_at)), "reduce the number of results per job or accept a shorter history");
            }
            if d.total() > 0 && d.at + 7 * 86_400 > now {
                say(
                    "WARN",
                    format!("test results: {} job result(s) were dropped before GitHub named their run's branch ({} of pull requests, {} of other runs past the {} KB bound, {} that waited over two days), last {}", d.total(), d.pr, d.branch, pending_cap / 1024, d.expired, crate::util::fmt_iso(d.at)),
                    "raise [tests] pending_bytes if many runs end at once; if results wait for days, check that the GitHub token can read workflow runs (`ci-pool doctor` token check)",
                );
            }
            if let Some(r) = l.recovered.as_ref().filter(|r| r.at + 7 * 86_400 > now) {
                let what = if r.from_prev { "restored from tests.json.prev (the history up to the write before the last)" } else { "started again: neither tests.json nor tests.json.prev could be read" };
                say("WARN", format!("test results: tests.json {} at {}: {what}", r.why, crate::util::fmt_iso(r.at)), "the damaged file is tests.json.bad.<time> (the newest three are kept); look at the disk (`chkdsk`) if it happens again, and delete them when done");
            }
        }
    }
    out
}

/// What keeps the ledger inside its bounds: the oldest or least important records go first.
impl Ledger {
    pub(super) fn trim_health(&mut self) {
        self.trim_health_to(MAX_HEALTH);
    }

    /// Keeps `max` health records: the healthy ones and the longest unseen go first.
    pub(super) fn trim_health_to(&mut self, max: usize) {
        if self.health.len() <= max {
            return;
        }
        let mut order: Vec<(bool, u64, String)> = self.health.iter().map(|(k, h)| (h.state != crate::testhealth::State::Healthy, h.last_seen, k.clone())).collect();
        order.sort();
        for (_, _, k) in order.into_iter().take(self.health.len() - max) {
            self.health.remove(&k);
        }
        self.prune_jobs();
    }

    fn prune_jobs(&mut self) {
        let live: std::collections::HashSet<_> = self.health.keys().filter_map(|k| super::workflow::split_hkey(k)).collect();
        self.jobs.retain(|k, _| {
            let mut parts = k.split('\t');
            let (Some(repo), Some(branch), Some(job)) = (parts.next(), parts.next(), parts.next()) else { return false };
            live.contains(&(repo, branch, job, parts.next().unwrap_or("")))
        });
    }

    /// Drops the oldest half of the commit records (at least one).
    pub(super) fn shed_commits(&mut self) {
        let mut order: Vec<(u64, usize)> = self.commits.iter().enumerate().map(|(i, c)| (c.at, i)).collect();
        order.sort_unstable();
        let mut gone = vec![false; self.commits.len()];
        for (_, i) in order.into_iter().take(self.commits.len().div_ceil(2)) {
            gone[i] = true;
        }
        let mut k = 0;
        self.commits.retain(|_| {
            k += 1;
            !gone[k - 1]
        });
    }

    /// Run counters give up what they can best do without: the windows of reruns and job time
    /// by half, then the notes of faults, then the repositories nothing happened in for longest.
    pub(super) fn shed_metrics(&mut self) {
        if self.metrics.values().any(|m| m.spent.len() > 1 || m.job_days.len() > 1) {
            for m in self.metrics.values_mut() {
                let (a, b) = (m.spent.len() / 2, m.job_days.len() / 2);
                if a > 0 {
                    let sum: u64 = m.spent[..a].iter().map(|s| s[1]).sum();
                    m.spent[a][1] += sum;
                    m.spent.drain(..a);
                }
                m.job_days.drain(..b);
            }
        } else if self.metrics.values().any(|m| !m.faults.is_empty()) {
            let mut ages: Vec<u64> = self.metrics.values().flat_map(|m| m.faults.values().map(|f| f.at)).collect();
            let middle = (ages.len() - 1) / 2;
            let cutoff = *ages.select_nth_unstable(middle).1;
            for m in self.metrics.values_mut() {
                m.faults.retain(|_, f| f.at > cutoff);
            }
        } else {
            let mut order: Vec<(u64, String)> = self.metrics.iter().map(|(r, m)| {
                let spent = m.spent.last().map_or(0, |s| s[0]);
                let jobs = m.job_days.last().map_or(0, |d| d[0] * 86_400);
                (m.refused_at.max(m.cut_at).max(m.unread_at).max(spent).max(jobs), r.clone())
            }).collect();
            order.sort();
            for (_, r) in order.into_iter().take(self.metrics.len().div_ceil(2)) {
                self.metrics.remove(&r);
            }
        }
    }

    pub(super) fn trim(&mut self) {
        let mut per: BTreeMap<String, Vec<(u64, usize)>> = BTreeMap::new();
        for (i, c) in self.commits.iter().enumerate() {
            per.entry(c.repo.clone()).or_default().push((c.at, i));
        }
        let mut drop: Vec<usize> = Vec::new();
        for v in per.values_mut() {
            v.sort();
            if v.len() > MAX_COMMITS_PER_REPO {
                drop.extend(v[..v.len() - MAX_COMMITS_PER_REPO].iter().map(|x| x.1));
            }
        }
        drop.sort_unstable();
        for i in drop.into_iter().rev() {
            self.commits.remove(i);
        }
        let sizes: Vec<usize> = self.commits.iter().map(|c| serde_json::to_string(c).map(|t| t.len() + 1).unwrap_or(0)).collect();
        let mut total: usize = sizes.iter().sum();
        if total > MAX_STATE_BYTES {
            let mut order: Vec<usize> = (0..self.commits.len()).collect();
            order.sort_by_key(|&i| self.commits[i].at);
            let mut gone = vec![false; self.commits.len()];
            for i in order {
                if total <= MAX_STATE_BYTES || total == sizes[i] {
                    break;
                }
                total -= sizes[i];
                gone[i] = true;
            }
            let mut k = 0;
            self.commits.retain(|_| {
                k += 1;
                !gone[k - 1]
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flaky::{Batch, Kind};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn trimming_the_last_test_of_a_workflow_drops_just_its_job_clock() {
        let mut l = Ledger::default();
        for (workflow, at) in [("a.yml", 1), ("b.yml", 2), ("b.yml", 3)] {
            let scope = super::super::Scope::new("o/r", "main", workflow, "test");
            l.jobs.insert(scope.job_key(), at);
            l.health.entry(scope.health_key(&at.to_string())).or_default().last_seen = at;
        }
        l.trim_health_to(1);
        assert_eq!(l.jobs, BTreeMap::from([("o/r\tmain\ttest\tb.yml".into(), 3)]));
        l.trim_health_to(0);
        assert!(l.jobs.is_empty());
    }

    fn ledger_with(job: &str) -> Ledger {
        let mut l = Ledger::default();
        l.record("o/r", job, &Batch { sha: SHA.into(), failed: vec!["t::a".into()], failed_hashes: vec![crate::flaky::short_hash("t::a")], ..Batch::default() }, 10);
        l
    }

    fn jobs_of(l: &Ledger) -> Vec<String> {
        l.commits.iter().map(|c| c.job.clone()).collect()
    }

    fn dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cipool-keep-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_file_that_reads_is_the_ledger_a_missing_one_is_new_and_a_damaged_one_is_taken_from_the_version_before() {
        let good = serde_json::to_vec(&ledger_with("good")).unwrap();
        let prev = serde_json::to_vec(&ledger_with("prev")).unwrap();
        let (l, how) = load_from(Ok(good.clone()), || Ok(prev.clone())).unwrap();
        assert_eq!((jobs_of(&l), how), (vec!["good".to_string()], How::Read));
        let (l, how) = load_from(Err(io::ErrorKind::NotFound.into()), || Ok(prev.clone())).unwrap();
        assert_eq!((jobs_of(&l), how), (vec![], How::Fresh), "a file that was deleted on purpose is not brought back from `.prev`");
        let (l, how) = load_from(Ok(b"{\"commits\": [".to_vec()), || Ok(prev.clone())).unwrap();
        assert_eq!(jobs_of(&l), vec!["prev".to_string()]);
        assert!(matches!(&how, How::FromPrev(w) if w.contains("does not parse")), "{how:?}");
        let (l, how) = load_from(Ok(Vec::new()), || Err(io::ErrorKind::NotFound.into())).unwrap();
        assert!(jobs_of(&l).is_empty() && matches!(&how, How::Again(w) if w.contains("tests.json.prev")), "{how:?}");
        let (_, how) = load_from(Ok(b"nope".to_vec()), || Ok(b"{also".to_vec())).unwrap();
        assert!(matches!(how, How::Again(_)));
    }

    #[test]
    fn a_file_that_could_not_be_read_is_not_a_damaged_one_and_nothing_replaces_it() {
        let prev = serde_json::to_vec(&ledger_with("prev")).unwrap();
        // Before: any read error was read as damage, and the older `.prev` (or nothing) took the newer file's place.
        let held = io::Error::from(io::ErrorKind::PermissionDenied);
        let e = load_from(Err(held), || Ok(prev.clone())).err().expect("a read that failed is an error");
        assert!(e.contains("cannot be read"), "{e}");
        // A damaged file whose `.prev` cannot be read either: the same, and it is not "started again".
        let e = load_from(Ok(b"{x".to_vec()), || Err(io::ErrorKind::PermissionDenied.into())).err().unwrap();
        assert!(e.contains("tests.json.prev cannot be read"), "{e}");
        // A read that fails for a moment is tried again.
        let mut calls = 0;
        let ok = read_stable(|| { calls += 1; if calls < 3 { Err(io::ErrorKind::PermissionDenied.into()) } else { Ok(b"fine".to_vec()) } }, &[Duration::from_millis(1); 4]);
        assert_eq!((ok.unwrap(), calls), (b"fine".to_vec(), 3));
        calls = 0;
        let gone = read_stable(|| { calls += 1; Err(io::ErrorKind::NotFound.into()) }, &[Duration::from_millis(1); 4]);
        assert!(gone.is_err() && calls == 1, "a file that is not there is not tried again");
        // On disk: a `tests.json` that cannot be read (here, a directory) gives `open` the reason, and is neither set aside nor replaced.
        let d = dir("unreadable");
        let s = d.to_str().unwrap();
        ledger_with("only").save(s, false).unwrap();
        std::fs::rename(d.join("tests.json"), d.join("tests.json.prev")).unwrap();
        std::fs::create_dir(d.join("tests.json")).unwrap();
        let e = Ledger::open(s, 100).err().expect("the file cannot be read: the caller runs without it");
        assert!(e.contains("cannot be read"), "{e}");
        assert!(d.join("tests.json").is_dir() && !d.join("tests.json.bad.100").exists(), "left as it was");
        let w = file_checks(s, 1 << 20, 200);
        assert!(w.iter().any(|c| c.0 == "FAIL" && c.1.contains("cannot be read") && c.2.contains("kept in memory only") && c.2.contains("merges")), "{w:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn recovery_keeps_the_newest_faults_and_job_days_within_their_windows() {
        use crate::flaky::jobtime::{FAULT_RECENT, JOB_DAYS};
        let (mut disk, mut mine) = (Ledger::default(), Ledger::default());
        let at = 100 * 86_400;
        for i in 0..FAULT_RECENT as u64 {
            disk.fault("o/r", "check-run", "disk", at + 2 * i + 1);
            mine.fault("o/r", "check-run", "mine", at + 2 * i);
        }
        for i in 0..JOB_DAYS as u64 {
            disk.job_time("o/r", 10, at + i * 86_400);
            mine.job_time("o/r", 20, at + (i + 1) * 86_400);
        }
        let merged = disk.absorb(mine, 1000, at + 2 * FAULT_RECENT as u64);
        let m = &merged.metrics["o/r"];
        let f = &m.faults["check-run"];
        assert_eq!(f.last, "disk");
        assert_eq!(f.n as usize, 2 * FAULT_RECENT);
        assert_eq!(f.recent, (FAULT_RECENT as u64..2 * FAULT_RECENT as u64).map(|i| at + i).collect::<Vec<_>>());
        assert_eq!(m.job_days.len(), JOB_DAYS);
        assert_eq!(m.job_days[0], [101, 30]);
        assert_eq!(m.job_days[JOB_DAYS - 1], [100 + JOB_DAYS as u64, 20]);
    }

    #[test]
    fn recovery_reapplies_a_smaller_pending_limit_on_restart() {
        let d = dir("smaller-limit");
        let s = d.to_str().unwrap();
        let mut l = Ledger::default();
        let at = crate::util::now();
        l.add_pending("o/r", "job", 1, Batch::default(), at);
        let one = l.pending_bytes();
        l.add_pending_with("o/r", "job", 2, Batch::default(), at, Kind::PullRequest, one * 2);
        assert_eq!(l.pending_total(), 2);
        l.save(s, false).unwrap();
        let kept = crate::flaky::TestLedger::open_with_pending_cap(s, one);
        assert_eq!(kept.read(Ledger::pending_runs), [("o/r".to_string(), 1)]);
        kept.sync().unwrap();
        assert_eq!(Ledger::load_checked(s).unwrap().dropped().pr, 1);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_doctor_flags_a_pending_set_over_its_configured_cap() {
        let d = dir("pending-cap");
        let s = d.to_str().unwrap();
        let mut l = Ledger::default();
        l.add_pending("o/r", "job", 1, Batch::default(), 100);
        l.save(s, false).unwrap();
        let cap = l.pending_bytes();
        assert!(file_checks(s, cap, 101).iter().any(|c| c.0 == "PASS"));
        let over = file_checks(s, cap - 1, 101);
        assert!(over.iter().any(|c| c.0 == "WARN" && c.1.contains("pending_bytes")), "{over:?}");
        assert!(over.iter().all(|c| c.0 != "PASS"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_doctor_reports_oldest_history_lost_to_the_file_cap() {
        let d = dir("history-cap");
        let s = d.to_str().unwrap();
        let mut l = Ledger::default();
        for at in [2, 1] {
            l.callouts.push(crate::flaky::Callout { repo: "o/r".into(), head_sha: SHA.into(), test: "x".repeat(STATE_CAP / 2), at });
        }
        assert!(l.fit() <= STATE_CAP);
        assert_eq!(l.callouts.len(), 1);
        assert_eq!(l.callouts[0].at, 2);
        l.save(s, false).unwrap();
        let checks = file_checks(s, 1 << 20, crate::util::now());
        assert!(checks.iter().any(|c| c.0 == "WARN" && c.1.contains("oldest") && c.1.contains("tests.json")), "{checks:?}");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn what_was_gathered_while_the_file_could_not_be_read_is_merged_into_what_it_holds() {
        let commit = |red: &str| Batch { sha: SHA.into(), failed: vec![red.into()], failed_hashes: vec![crate::flaky::short_hash(red)], ..Batch::default() };
        let mut disk = Ledger::default();
        disk.record("o/r", "test", &commit("t::a"), 10);
        disk.record("o/r", "other", &commit("t::b"), 11);
        disk.spend("o/r", 60, 5);
        disk.note_refused("o/r", 2, 9);
        disk.add_pending("o/r", "test", 7, commit("t::z"), 12);
        let mut mine = Ledger::default();
        mine.record("o/r", "test", &commit("t::a"), 20);
        mine.record("o/r", "test", &commit("t::c"), 21);
        mine.record("o/n", "test", &commit("t::d"), 22);
        mine.spend("o/r", 30, 6);
        mine.note_refused("o/r", 1, 30);
        mine.add_pending("o/r", "test", 8, commit("t::y"), 23);
        let merged = disk.absorb(mine, 1 << 20, 23);
        assert_eq!(merged.commit_total(), 3, "one more commit record for another repository, the one of the same commit and job added to");
        let a = merged.commits.iter().find(|c| c.repo == "o/r" && c.job == "test").unwrap();
        assert_eq!((a.tests[&crate::flaky::short_hash("t::a")], a.tests.len(), a.at), ([2, 0], 2, 21), "the same test red in two executions");
        assert_eq!(merged.spent_today("o/r", 10), 90);
        assert_eq!((merged.metrics["o/r"].refused, merged.metrics["o/r"].refused_at, merged.metrics["o/r"].excused), (3, 30, 2));
        assert_eq!(merged.pending_runs().len(), 2, "the results that waited in the file and those gathered since");
    }

    #[test]
    fn damaged_files_are_kept_aside_by_time_and_only_the_newest_three_stay() {
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(bad_to_remove(&n(&["tests.json", "tests.json.prev", "tests.json.bad"]), 3), Vec::<String>::new());
        assert_eq!(bad_to_remove(&n(&["tests.json.bad.900", "tests.json.bad", "tests.json.bad.1000", "tests.json.bad.20", "tests.json.bad.700", "tests.json.bad.x", "other.bad.1"]), 3), n(&["tests.json.bad", "tests.json.bad.20"]));
        let d = dir("bad");
        let s = d.to_str().unwrap();
        for at in [100u64, 200, 300, 400, 500] {
            ledger_with("first").save(s, true).unwrap();
            ledger_with("second").save(s, true).unwrap();
            std::fs::write(d.join("tests.json"), format!("{{damaged {at}")).unwrap();
            let (_, how) = Ledger::open(s, at).unwrap();
            assert!(matches!(how, How::FromPrev(_)));
        }
        let mut bad: Vec<String> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("tests.json.bad")).collect();
        bad.sort();
        assert_eq!(bad, n(&["tests.json.bad.300", "tests.json.bad.400", "tests.json.bad.500"]), "the three newest, and none of them overwrote the one before");
        assert_eq!(std::fs::read_to_string(d.join("tests.json.bad.500")).unwrap(), "{damaged 500");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unreadable_ledger_is_recovered_from_the_write_before_and_the_damaged_file_is_kept_aside() {
        let d = dir("recover");
        let s = d.to_str().unwrap();
        ledger_with("first").save(s, true).unwrap();
        ledger_with("second").save(s, true).unwrap();
        assert_eq!(jobs_of(&Ledger::load_checked(s).unwrap()), vec!["second".to_string()]);
        // The disk damages the file: cut short, as a power cut during an unsafe write would leave it.
        let bytes = std::fs::read(d.join("tests.json")).unwrap();
        std::fs::write(d.join("tests.json"), &bytes[..bytes.len() / 2]).unwrap();
        assert!(Ledger::load_checked(s).is_err());
        let (l, how) = Ledger::open(s, 500).unwrap();
        assert_eq!(jobs_of(&l), vec!["first".to_string()], "the history up to the write before the last");
        assert!(matches!(how, How::FromPrev(_)));
        assert_eq!(l.recovered.as_ref().map(|r| (r.at, r.from_prev)), Some((500, true)));
        assert!(d.join("tests.json.bad.500").exists() && !d.join("tests.json").exists());
        // It is written again and says it was recovered, for the doctor.
        l.save(s, false).unwrap();
        let doc = file_checks(s, 1 << 20, 600);
        assert!(doc.iter().any(|c| c.0 == "WARN" && c.1.contains("restored from tests.json.prev") && c.2.contains("tests.json.bad")), "{doc:?}");
        // Both damaged: it starts again, and the doctor says that.
        std::fs::write(d.join("tests.json"), "{x").unwrap();
        std::fs::write(d.join("tests.json.prev"), "{y").unwrap();
        let (l, how) = Ledger::open(s, 700).unwrap();
        assert!(l.commits.is_empty() && matches!(how, How::Again(_)));
        l.save(s, false).unwrap();
        assert!(file_checks(s, 1 << 20, 800).iter().any(|c| c.1.contains("started again")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn recovery_survives_a_second_crash_before_the_first_flush() {
        let d = dir("interrupted");
        let s = d.to_str().unwrap();
        ledger_with("first").save(s, false).unwrap();
        ledger_with("second").save(s, true).unwrap();
        std::fs::write(d.join("tests.json"), "{broken").unwrap();
        assert!(matches!(Ledger::open(s, 500).unwrap().1, How::FromPrev(_)));
        // No flush before the process dies. The only good history was in .prev.
        let kept = crate::flaky::TestLedger::open(s);
        assert_eq!(kept.read(jobs_of), ["first"]);
        kept.flush(true);
        kept.edit(|l| l.spend("o/r", 10, 501));
        kept.flush(true);
        assert_eq!(jobs_of(&Ledger::load_checked(s).unwrap()), ["first"]);
        let prev: Ledger = serde_json::from_slice(&std::fs::read(d.join("tests.json.prev")).unwrap()).unwrap();
        assert_eq!(jobs_of(&prev), ["first"]);
        assert_eq!(std::fs::read_to_string(d.join("tests.json.bad.500")).unwrap(), "{broken");
        std::fs::remove_file(d.join("tests.json")).unwrap();
        assert_eq!(Ledger::open(s, 600).unwrap().1, How::Fresh, "a later deletion is intentional");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn the_doctor_names_a_file_it_cannot_read_and_says_when_the_version_before_does() {
        let d = dir("doctor");
        let s = d.to_str().unwrap();
        ledger_with("a").save(s, true).unwrap();
        ledger_with("b").save(s, true).unwrap();
        std::fs::write(d.join("tests.json"), "{oops").unwrap();
        let w = file_checks(s, 1 << 20, 1000);
        assert!(w.iter().any(|c| c.0 == "WARN" && c.1.contains("tests.json.prev reads (1 commit records)") && c.2.contains("starts")), "{w:?}");
        std::fs::write(d.join("tests.json.prev"), "{oops").unwrap();
        let f = file_checks(s, 1 << 20, 1000);
        assert!(f.iter().any(|c| c.0 == "FAIL" && c.1.contains("tests.json.prev does not read either")), "{f:?}");
        std::fs::write(d.join("tests.json"), vec![b' '; STATE_CAP + 1]).unwrap();
        assert!(file_checks(s, 1 << 20, 1000).iter().any(|c| c.0 == "FAIL"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_doctor_counts_what_was_dropped_while_results_waited() {
        let d = dir("dropped");
        let s = d.to_str().unwrap();
        let mut l = ledger_with("a");
        let b = Batch { sha: SHA.into(), passed: (0..300).map(|i| format!("{i:08x}")).collect(), ..Batch::default() };
        for run in 0..40 {
            l.add_pending_with("o/r", "t", run, b.clone(), 100 + run, Kind::PullRequest, 8 * 1024);
        }
        l.save(s, false).unwrap();
        let said = file_checks(s, 8 * 1024, 200);
        let line = said.iter().find(|c| c.1.contains("were dropped before GitHub named")).unwrap_or_else(|| panic!("{said:?}"));
        assert!(line.0 == "WARN" && line.1.contains("of pull requests") && line.2.contains("pending_bytes"), "{line:?}");
        assert!(said.iter().any(|c| c.0 == "PASS" && c.1.contains("job results waiting for GitHub")), "{said:?}");
        assert!(file_checks(s, 8 * 1024, 100 + 8 * 86_400).iter().all(|c| !c.1.contains("were dropped")), "an old drop is not shown for ever");
        let _ = std::fs::remove_dir_all(&d);
    }
}
