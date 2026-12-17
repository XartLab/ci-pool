//! What tracked branches know about each test, kept apart from the per-commit records so pull
//! request traffic cannot push it out: that a test exists (so a red one is not "new") and a
//! rolling window of its runs (so impact does not depend on how many commits are kept).
//!
//! One table for each repository, so a busy repository cannot empty the others' (`Table`), with a
//! cap of its own (`[tests] seen_per_repo`, `SEEN_PER_REPO` by default). A table is a few blocks,
//! one for each (workflow, branch, job), each a sorted run of 16-byte entries: the test's 4-byte
//! hash, the first commit that ran it, the last time, and two counters of its window. A pull
//! request's traffic never writes here; only tracked runs do.
//!
//! At the cap a stable subset stays: the tests whose hash is below a threshold (`cut`), in every
//! block alike, so which tests are held does not depend on the order runs came in. A test at or
//! above the threshold is not held, and asked about it is `Unknown`: neither known nor new, so it
//! is never rerun or called out as new (`doctor` and `ci-pool tests` say the history is full). A
//! table that has room again (old entries expire after `EXPIRE_SECS`) takes everything again.
//!
//! Each table is its own file in the state directory (`seen-<repository>.bin`), written whole and
//! atomically when it changes. A ledger save forces its dirty tables first, even inside the
//! usual `FILE_GAP_SECS`. Jobs and blocks share a byte budget independent of the entry cap.

use super::{short_hash, Ledger};
use std::collections::BTreeMap;

/// Runs counted in a test's window; past it both counts are halved (rounded up). Fits a byte.
pub const WINDOW: u32 = 200;
/// Entries kept per repository when `[tests] seen_per_repo` is not set. An entry is one test as
/// one job of one branch ran it.
pub const SEEN_PER_REPO: usize = crate::config::SEEN_PER_REPO_DEFAULT;
/// Bytes of an entry, in memory and in its file.
pub const ENTRY_BYTES: usize = 16;
/// The least time between background writes of one repository's file.
pub const FILE_GAP_SECS: u64 = 60;
/// An entry nobody ran for this long is dropped when the table is full.
const EXPIRE_SECS: u64 = 90 * 86_400;
/// `cut` of a table that holds every hash.
const NOTHING_CUT: u64 = 1 << 32;
const MAGIC: &[u8; 8] = b"CPSEEN02";
/// The file of before a table knew which jobs it could trust: read, its jobs counted as trusted.
const MAGIC_V1: &[u8; 8] = b"CPSEEN01";
/// After a table lost what it knew (it was full and room came back, its file did not read), a job
/// is trusted again only once tracked runs have gone on this long: the tests it ran and the table
/// no longer holds then have run again, or are not tests of the job any more.
pub const LEARN_SECS: u64 = 7 * 86_400;
const FILE_PREFIX: &str = "seen-";
const FILE_SUFFIX: &str = ".bin";
/// Even at the maximum entry count there must be room for every name the writer admits.
const FILE_MAX: usize = crate::config::SEEN_PER_REPO_MAX * ENTRY_BYTES + (1 << 20);
/// Magic, length-prefixed repository, five u64 fields and two counts.
const HEADER_MAX: usize = MAGIC.len() + 2 + u16::MAX as usize + 5 * 8 + 2 * 4;
pub const METADATA_MAX: usize = FILE_MAX - crate::config::SEEN_PER_REPO_MAX * ENTRY_BYTES - HEADER_MAX;

/// Wire bytes of a block header (three names and a count) or a job (two names and `since`).
fn metadata_bytes(wf: &str, branch: Option<&str>, job: &str) -> usize {
    wf.len() + job.len() + branch.map_or(12, |b| 10 + b.len())
}

fn reserve(used: &mut usize, wf: &str, branch: Option<&str>, job: &str) -> bool {
    let bytes = metadata_bytes(wf, branch, job);
    if *used + bytes > METADATA_MAX || wf.len() > u16::MAX as usize || job.len() > u16::MAX as usize || branch.is_some_and(|b| b.len() > u16::MAX as usize) {
        return false;
    }
    *used += bytes;
    true
}

/// One test as one job on one branch ran it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub h: u32,
    /// Seconds since 1970 of its last run (saturating).
    pub last: u32,
    /// What names the commit that first ran it (`first_of`).
    pub first: [u8; 6],
    pub runs: u8,
    pub red: u8,
}

/// The entries of one (workflow, branch, job), sorted by hash.
#[derive(Clone, Debug, PartialEq)]
struct Block {
    wf: String,
    branch: String,
    job: String,
    entries: Vec<Entry>,
}

/// A job the table has been noted for: since when its tests are all in the table (0: not since
/// the table last lost what it knew).
#[derive(Clone, Debug, PartialEq)]
struct JobState {
    wf: String,
    job: String,
    since: u64,
}

/// What a table says of a test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Known {
    /// A tracked branch ran it before the commit asked about.
    Yes,
    /// Not in the table, and the table holds every test of the job it was asked about: it is
    /// new. Said only for a job that is complete (`Table::complete`), never by default.
    New,
    /// Not in the table, and nobody can say: the table is full, has lost what it knew, has none
    /// for the repository, or has never been noted for that job on a tracked branch.
    Unknown,
}

/// What tracked branches know in one repository.
#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    blocks: Vec<Block>,
    /// Encoded block headers and job states, including states without a remaining block.
    metadata: usize,
    /// Tests with a hash at or above this are not held (`NOTHING_CUT`: all are).
    cut: u64,
    /// Tests (or empty batches) refused or dropped because of a cap, and the last time.
    refused: u64,
    refused_at: u64,
    dirty: bool,
    /// When its file was last written (monotonic seconds; 0: not yet).
    written: u64,
    /// The jobs noted, sorted by (workflow, job).
    jobs: Vec<JobState>,
    /// When the table lost what it knew (0: never): a job counts as complete again only after
    /// `LEARN_SECS` of tracked runs noted since.
    lost_at: u64,
    /// The latest time a tracked run was noted at.
    latest: u64,
}

impl Default for Table {
    fn default() -> Self {
        Table { blocks: Vec::new(), metadata: 0, cut: NOTHING_CUT, refused: 0, refused_at: 0, dirty: false, written: 0, jobs: Vec::new(), lost_at: 0, latest: 0 }
    }
}

/// What names a commit in an entry: six bytes of the hash of the first 12 characters of its sha.
fn first_of(sha: &str) -> [u8; 6] {
    let prefix: String = sha.chars().take(12).collect();
    let h = crate::sha::sha256_hex(prefix.as_bytes());
    let mut out = [0u8; 6];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).unwrap_or(0);
    }
    out
}

/// The 4-byte value of a test's `short_hash` (8 hex digits); `None` for anything else.
fn hash_of(h: &str) -> Option<u32> {
    if h.len() == 8 { u32::from_str_radix(h, 16).ok() } else { None }
}

impl Table {
    /// A table that starts again after what it knew was lost (its file did not read): nothing in it
    /// is trusted until it has learned for `LEARN_SECS`.
    pub fn after_loss(at: u64) -> Table {
        Table { lost_at: at.max(1), ..Table::default() }
    }

    /// Whether the table has lost what it knew and is not done learning (`LEARN_SECS` of tracked runs).
    pub fn learning(&self) -> bool {
        self.lost_at != 0 && self.latest < self.lost_at.saturating_add(LEARN_SECS)
    }

    /// Whether every test `job` of `workflow` ran below the table's cut is in it: the table is not
    /// learning (it has not lost what it knew in the last `LEARN_SECS`) and a tracked run of that job
    /// was noted since it last became trustworthy. A workflow written as "" in a table's job counts for every one; `job`
    /// "" asks about any job of the workflow.
    pub fn complete(&self, workflow: &str, job: &str) -> bool {
        !self.learning() && self.jobs.iter().any(|j| j.since != 0 && j.since >= self.lost_at && (j.wf == workflow || j.wf.is_empty()) && (job.is_empty() || j.job == job))
    }

    fn lose(&mut self, at: u64) {
        self.lost_at = at.max(1);
        for j in &mut self.jobs {
            j.since = 0;
        }
    }

    /// Entries held.
    pub fn entries(&self) -> usize {
        self.blocks.iter().map(|b| b.entries.len()).sum()
    }

    /// Whether the table could not hold everything and says "unknown" for the rest.
    pub fn full(&self) -> bool {
        self.cut < NOTHING_CUT
    }

    /// Tests or empty batches refused for a cap, and when it last happened.
    pub fn refused(&self) -> (u64, u64) {
        (self.refused, self.refused_at)
    }

    fn block_at(&self, wf: &str, branch: &str, job: &str) -> Result<usize, usize> {
        self.blocks.binary_search_by(|b| (b.wf.as_str(), b.branch.as_str(), b.job.as_str()).cmp(&(wf, branch, job)))
    }

    /// What this table says of test `h` in `workflow` (a block made before workflows were told
    /// apart, with no workflow, counts for every one) before the commit named by `first`
    /// (`None`: at all).
    pub fn known(&self, workflow: &str, job: &str, first: Option<[u8; 6]>, h: u32) -> Known {
        let found = self.blocks.iter().filter(|b| b.wf == workflow || b.wf.is_empty()).any(|b| b.entries.binary_search_by_key(&h, |e| e.h).ok().is_some_and(|i| first.is_none_or(|f| b.entries[i].first != f)));
        if found {
            Known::Yes
        } else if (h as u64) >= self.cut || !self.complete(workflow, job) {
            Known::Unknown
        } else {
            Known::New
        }
    }

    /// (red, runs) of test `h` on `branch` in `job`, over its window.
    pub fn window(&self, workflow: &str, h: u32, branch: &str, job: &str) -> (u32, u32) {
        let Ok(b) = self.block_at(workflow, branch, job) else { return (0, 0) };
        let e = &self.blocks[b].entries;
        e.binary_search_by_key(&h, |e| e.h).ok().map(|i| (e[i].red as u32, e[i].runs as u32)).unwrap_or((0, 0))
    }

    /// Missing a branch can invalidate even a previously complete job. Retain positive matches
    /// and withhold new-test judgments while the table learns again.
    fn refuse_metadata(&mut self, count: usize) {
        self.refused += count.max(1) as u64;
        self.refused_at = self.latest;
        self.lose(self.latest);
        self.dirty = true;
    }

    /// Files from earlier versions and the old inline table did not budget their names.
    fn bound_import(&mut self) {
        let mut used = 0;
        let mut lost = 0;
        self.blocks.retain(|b| {
            let fits = reserve(&mut used, &b.wf, Some(&b.branch), &b.job);
            if !fits {
                lost += b.entries.len().max(1);
            }
            fits
        });
        let jobs = self.jobs.len();
        self.jobs.retain(|j| reserve(&mut used, &j.wf, None, &j.job));
        self.metadata = used;
        if lost > 0 || self.jobs.len() < jobs {
            self.refuse_metadata(lost);
        }
        if self.entries() > crate::config::SEEN_PER_REPO_MAX {
            self.make_room(crate::config::SEEN_PER_REPO_MAX, self.latest);
            self.dirty = true;
        }
    }

    /// Notes one job's run of tests on a tracked branch: `items` are (hash, red) pairs. Tests the
    /// table cannot hold (`cut`, or past `cap`) are counted and left out.
    #[allow(clippy::too_many_arguments)]
    pub fn note(&mut self, workflow: &str, branch: &str, job: &str, sha: &str, items: &[(u32, bool)], at: u64, cap: usize) {
        let mut items: Vec<(u32, bool)> = items.to_vec();
        items.sort_unstable_by_key(|(h, red)| (*h, !*red));
        items.dedup_by_key(|(h, _)| *h);
        let before = items.len();
        self.latest = self.latest.max(at);
        let state = self.jobs.binary_search_by(|j| (j.wf.as_str(), j.job.as_str()).cmp(&(workflow, job)));
        let block = self.block_at(workflow, branch, job);
        let mut used = self.metadata;
        if (state.is_err() && !reserve(&mut used, workflow, None, job))
            || (block.is_err() && !reserve(&mut used, workflow, Some(branch), job)) {
            self.refuse_metadata(before);
            return;
        }
        self.metadata = used;
        items.retain(|(h, _)| (*h as u64) < self.cut);
        if items.len() < before {
            self.refused += (before - items.len()) as u64;
            self.refused_at = at;
        }
        let (first, last) = (first_of(sha), at.min(u32::MAX as u64) as u32);
        match state {
            Ok(k) => {
                if self.jobs[k].since == 0 || self.jobs[k].since < self.lost_at {
                    self.jobs[k].since = at.max(1);
                }
            }
            Err(k) => self.jobs.insert(k, JobState { wf: workflow.into(), job: job.into(), since: at.max(1) }),
        }
        let i = match block {
            Ok(i) => i,
            Err(i) => {
                self.blocks.insert(i, Block { wf: workflow.into(), branch: branch.into(), job: job.into(), entries: Vec::new() });
                i
            }
        };
        let old = std::mem::take(&mut self.blocks[i].entries);
        let mut merged = Vec::with_capacity(old.len() + items.len());
        let (mut o, mut n) = (old.into_iter().peekable(), items.into_iter().peekable());
        loop {
            let take_old = match (o.peek(), n.peek()) {
                (Some(a), Some(b)) => a.h <= b.0,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            let same = o.peek().zip(n.peek()).is_some_and(|(a, b)| a.h == b.0);
            if same {
                let (mut e, (_, red)) = (o.next().unwrap_or_else(|| unreachable!()), n.next().unwrap_or_else(|| unreachable!()));
                e.last = last;
                e.runs = e.runs.saturating_add(1);
                e.red = e.red.saturating_add(red as u8);
                if e.runs as u32 > WINDOW {
                    e.runs = (e.runs as u32).div_ceil(2) as u8;
                    e.red = (e.red as u32).div_ceil(2) as u8;
                }
                merged.push(e);
            } else if take_old {
                merged.extend(o.next());
            } else if let Some((h, red)) = n.next() {
                merged.push(Entry { h, last, first, runs: 1, red: red as u8 });
            }
        }
        self.blocks[i].entries = merged;
        self.dirty = true;
        if self.full() || self.entries() > cap {
            self.make_room(cap, at);
        }
    }

    fn prune_blocks(&mut self) {
        self.blocks.retain(|b| {
            if b.entries.is_empty() {
                self.metadata -= metadata_bytes(&b.wf, Some(&b.branch), &b.job);
            }
            !b.entries.is_empty()
        });
    }

    /// Over the cap: what nobody ran for `EXPIRE_SECS` goes first; if that is not enough the
    /// hashes from the 49/50th of the cap up are no longer held (`cut` comes down to that hash, in
    /// every block alike). A table with room to spare after the expiry holds everything again.
    fn make_room(&mut self, cap: usize, at: u64) {
        let old = at.saturating_sub(EXPIRE_SECS).min(u32::MAX as u64) as u32;
        let held = self.entries();
        for b in &mut self.blocks {
            b.entries.retain(|e| e.last >= old);
        }
        self.prune_blocks();
        if self.entries() < held {
            // A test nobody ran for 90 days is no longer in the table: it would read as new when it comes back.
            self.lose(at);
        }
        if self.entries() <= cap {
            if self.full() && self.entries() * 10 <= cap * 8 {
                // Room again, but what was refused is gone: nothing noted before is whole.
                self.cut = NOTHING_CUT;
                self.lose(at);
            }
            return;
        }
        let keep = (cap / 50 * 49).min(cap.saturating_sub(1));
        let mut hs: Vec<u32> = self.blocks.iter().flat_map(|b| b.entries.iter().map(|e| e.h)).collect();
        let (_, nth, _) = hs.select_nth_unstable(keep);
        let cut = (*nth as u64).min(self.cut);
        let before = self.entries();
        for b in &mut self.blocks {
            b.entries.retain(|e| (e.h as u64) < cut);
        }
        self.prune_blocks();
        self.cut = cut;
        self.refused += (before - self.entries()) as u64;
        self.refused_at = at;
    }

    /// One state for each (workflow, job) the blocks hold, counted as whole since the beginning
    /// (what a file or a ledger of before the states says).
    fn adopt_jobs_of_blocks(&mut self) {
        for b in &self.blocks {
            if let Err(k) = self.jobs.binary_search_by(|j| (j.wf.as_str(), j.job.as_str()).cmp(&(b.wf.as_str(), b.job.as_str()))) {
                self.jobs.insert(k, JobState { wf: b.wf.clone(), job: b.job.clone(), since: 1 });
            }
        }
    }

    /// A table already read from disk needs another write only if its contents changed.
    fn adopt(&mut self, other: Table) {
        if self.blocks.is_empty() {
            *self = other;
        }
    }

    /// The table as the bytes of its file.
    pub fn encode(&self, repo: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_MAX - u16::MAX as usize + repo.len() + self.metadata + self.entries() * ENTRY_BYTES);
        out.extend_from_slice(MAGIC);
        let s = |out: &mut Vec<u8>, t: &str| {
            out.extend_from_slice(&(t.len() as u16).to_le_bytes());
            out.extend_from_slice(t.as_bytes());
        };
        s(&mut out, repo);
        out.extend_from_slice(&self.cut.to_le_bytes());
        out.extend_from_slice(&self.refused.to_le_bytes());
        out.extend_from_slice(&self.refused_at.to_le_bytes());
        out.extend_from_slice(&(self.blocks.len() as u32).to_le_bytes());
        for b in &self.blocks {
            s(&mut out, &b.wf);
            s(&mut out, &b.branch);
            s(&mut out, &b.job);
            out.extend_from_slice(&(b.entries.len() as u32).to_le_bytes());
            for e in &b.entries {
                out.extend_from_slice(&e.h.to_le_bytes());
                out.extend_from_slice(&e.last.to_le_bytes());
                out.extend_from_slice(&e.first);
                out.push(e.runs);
                out.push(e.red);
            }
        }
        out.extend_from_slice(&(self.jobs.len() as u32).to_le_bytes());
        for j in &self.jobs {
            s(&mut out, &j.wf);
            s(&mut out, &j.job);
            out.extend_from_slice(&j.since.to_le_bytes());
        }
        out.extend_from_slice(&self.lost_at.to_le_bytes());
        out.extend_from_slice(&self.latest.to_le_bytes());
        out
    }

    /// The repository and table a file holds; an error says what is wrong with the file.
    pub fn decode(bytes: &[u8]) -> Result<(String, Table), String> {
        struct Rd<'a>(&'a [u8]);
        impl<'a> Rd<'a> {
            fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
                if self.0.len() < n {
                    return Err("cut short".into());
                }
                let (a, b) = self.0.split_at(n);
                self.0 = b;
                Ok(a)
            }
            fn u16(&mut self) -> Result<usize, String> {
                Ok(u16::from_le_bytes(self.take(2)?.try_into().map_err(|_| "cut short")?) as usize)
            }
            fn u32(&mut self) -> Result<u32, String> {
                Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_| "cut short")?))
            }
            fn u64(&mut self) -> Result<u64, String> {
                Ok(u64::from_le_bytes(self.take(8)?.try_into().map_err(|_| "cut short")?))
            }
            fn string(&mut self) -> Result<String, String> {
                let n = self.u16()?;
                String::from_utf8(self.take(n)?.to_vec()).map_err(|_| "a name is not text".to_string())
            }
        }
        let v1 = bytes.starts_with(MAGIC_V1);
        if bytes.len() > FILE_MAX || !(v1 || bytes.starts_with(MAGIC)) {
            return Err("not a table of this version".into());
        }
        let mut r = Rd(&bytes[MAGIC.len()..]);
        let repo = r.string()?;
        let mut t = Table { cut: r.u64()?.min(NOTHING_CUT), refused: r.u64()?, refused_at: r.u64()?, ..Table::default() };
        for _ in 0..r.u32()? {
            let (wf, branch, job) = (r.string()?, r.string()?, r.string()?);
            let n = r.u32()? as usize;
            let raw = r.take(n.checked_mul(ENTRY_BYTES).ok_or("too many entries")?)?;
            let entries: Vec<Entry> = raw.chunks_exact(ENTRY_BYTES).map(|c| Entry { h: u32::from_le_bytes([c[0], c[1], c[2], c[3]]), last: u32::from_le_bytes([c[4], c[5], c[6], c[7]]), first: [c[8], c[9], c[10], c[11], c[12], c[13]], runs: c[14], red: c[15] }).collect();
            if entries.windows(2).any(|w| w[0].h >= w[1].h) {
                return Err("entries are not sorted".into());
            }
            t.blocks.push(Block { wf, branch, job, entries });
        }
        if t.blocks.windows(2).any(|w| (&w[0].wf, &w[0].branch, &w[0].job) >= (&w[1].wf, &w[1].branch, &w[1].job)) {
            return Err("blocks are not sorted".into());
        }
        if v1 {
            t.latest = t.blocks.iter().flat_map(|b| b.entries.iter().map(|e| e.last as u64)).max().unwrap_or(0);
            t.adopt_jobs_of_blocks();
        } else {
            for _ in 0..r.u32()? {
                let (wf, job, since) = (r.string()?, r.string()?, r.u64()?);
                t.jobs.push(JobState { wf, job, since });
            }
            if t.jobs.windows(2).any(|w| (&w[0].wf, &w[0].job) >= (&w[1].wf, &w[1].job)) {
                return Err("jobs are not sorted".into());
            }
            (t.lost_at, t.latest) = (r.u64()?, r.u64()?);
        }
        t.bound_import();
        Ok((repo, t))
    }
}

/// `seen-<repository>.bin`: the repository in lower case, `/` as `__`, anything but letters,
/// digits, `.` and `-` as `_`.
pub fn file_name(repo: &str) -> String {
    let slug: String = repo.to_ascii_lowercase().replace('/', "__").chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' }).collect();
    format!("{FILE_PREFIX}{slug}{FILE_SUFFIX}")
}

/// A table file that did not read: why, and when it was set aside.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Bad {
    pub why: String,
    pub at: u64,
}

/// What a file set aside is called (one for each table, overwritten by the next).
pub fn bad_name(file: &str) -> String {
    format!("{file}.bad")
}

/// The tables the state directory holds, and what is wrong with the files that do not read
/// (`(file name, why)`).
pub fn load_dir(state_dir: &str) -> (BTreeMap<String, Table>, Vec<(String, String)>) {
    let (mut tables, mut bad) = (BTreeMap::new(), Vec::new());
    let mut names: Vec<String> = std::fs::read_dir(state_dir).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with(FILE_PREFIX) && n.ends_with(FILE_SUFFIX)).collect();
    names.sort();
    for n in names {
        let path = format!("{state_dir}/{n}");
        match crate::util::read_regular(std::path::Path::new(&path), FILE_MAX as u64).and_then(|b| Table::decode(&b)) {
            Ok((repo, mut t)) => {
                t.written = 0;
                tables.insert(repo, t);
            }
            Err(e) => bad.push((n, e)),
        }
    }
    (tables, bad)
}

/// Sets the files that did not read aside as `<file>.bad` (the one before is overwritten), so the
/// next table of that repository is written new and the damaged one stays to be looked at.
pub fn set_aside(state_dir: &str, file: &str) -> Result<(), String> {
    let (from, to) = (format!("{state_dir}/{file}"), format!("{state_dir}/{}", bad_name(file)));
    std::fs::rename(&from, &to).map_err(|e| format!("{from}: {e}"))
}

impl Ledger {
    /// Notes a tracked run's tests: `failed` and `passed` are hashes of one job's batch. `cap`:
    /// entries the repository's table may hold (0: `SEEN_PER_REPO`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn note_seen(&mut self, repo: &str, workflow: &str, branch: &str, job: &str, sha: &str, failed: &[String], passed: &[String], at: u64, cap: usize) {
        let items: Vec<(u32, bool)> = failed.iter().filter_map(|h| hash_of(h).map(|v| (v, true))).chain(passed.iter().filter(|h| !failed.contains(h)).filter_map(|h| hash_of(h).map(|v| (v, false)))).collect();
        let cap = if cap == 0 { SEEN_PER_REPO } else { cap };
        let lost = self.seen_bad.contains_key(&file_name(repo));
        self.seen.entry(repo.to_string()).or_insert_with(|| if lost { Table::after_loss(at) } else { Table::default() }).note(workflow, branch, job, sha, &items, at, cap);
    }


    /// What the tracked branches' table of `repo` says of test `h` that `job` of `workflow` ran,
    /// before commit `sha` (`""`: at all). `New` only when the table is whole for that job
    /// (`Table::complete`); a repository with no table, a table that did not read, one that lost what
    /// it knew and a job no tracked run was noted for are `Unknown`, never new.
    pub(super) fn seen_state(&self, repo: &str, workflow: &str, job: &str, sha: &str, h: &str) -> Known {
        let Some(hv) = hash_of(h) else { return Known::Unknown };
        match self.seen.get(repo) {
            Some(t) => t.known(workflow, job, (!sha.is_empty()).then(|| first_of(sha)), hv),
            None => Known::Unknown,
        }
    }

    /// (red, runs) of test `h` on `branch` in `job`, over its window.
    pub(super) fn window_of(&self, repo: &str, workflow: &str, h: &str, branch: &str, job: &str) -> (u32, u32) {
        hash_of(h).and_then(|hv| self.seen.get(repo).map(|t| t.window(workflow, hv, branch, job))).unwrap_or((0, 0))
    }

    /// Of the red tests `names` of a run on commit `sha`, those no tracked branch ran before it.
    /// A test the table could not hold is not among them: it is unknown, not new.
    pub fn new_among(&self, repo: &str, workflow: &str, job: &str, sha: &str, names: &[String]) -> Vec<String> {
        names.iter().filter(|n| self.seen_state(repo, workflow, job, sha, &short_hash(n)) == Known::New).cloned().collect()
    }

    /// Files that did not read, including files still in place when checked before startup.
    pub fn seen_bad(&self) -> Vec<(String, Bad)> {
        self.seen_bad.iter().map(|(f, b)| (f.clone(), b.clone())).collect()
    }

    /// Notes that `file` did not read for `why`.
    pub(super) fn note_seen_bad(&mut self, file: &str, why: &str, at: u64) {
        self.seen_bad.insert(file.to_string(), Bad { why: why.chars().filter(|c| !c.is_control()).take(200).collect(), at });
        self.seen_adopted = true;
    }


    /// The repositories whose table could not hold every test: `(repository, entries, refused,
    /// last refused)`.
    pub fn seen_full(&self) -> Vec<(String, usize, u64, u64)> {
        self.seen.iter().filter(|(_, t)| t.full() || (t.learning() && t.refused != 0)).map(|(r, t)| (r.clone(), t.entries(), t.refused().0, t.refused().1)).collect()
    }

    /// Takes the tables read from the state directory, and what the file of before this version
    /// kept in `tests.json` (moved once into tables, for the repositories no file covers).
    pub(super) fn adopt_seen(&mut self, tables: BTreeMap<String, Table>) {
        for (repo, t) in tables {
            self.seen.entry(repo).or_default().adopt(t);
        }
        let legacy = std::mem::take(&mut self.legacy_seen);
        if legacy.is_empty() {
            return;
        }
        let mut by_repo: BTreeMap<String, Vec<(String, String, String, String, u32, u32, u64, String)>> = BTreeMap::new();
        for (key, s) in legacy {
            let f: Vec<&str> = key.split('\t').collect();
            if let [repo, wf, h, branch, job] = f[..] {
                by_repo.entry(repo.to_string()).or_default().push((wf.into(), branch.into(), job.into(), h.into(), s.runs, s.red, s.last, s.first));
            }
        }
        for (repo, entries) in by_repo {
            if self.seen.get(&repo).is_some_and(|t| t.entries() > 0) {
                continue;
            }
            let t = self.seen.entry(repo).or_default();
            let mut blocks: BTreeMap<(String, String, String), Vec<Entry>> = BTreeMap::new();
            for (wf, branch, job, h, runs, red, last, first) in entries {
                if let Some(hv) = hash_of(&h) {
                    blocks.entry((wf, branch, job)).or_default().push(Entry { h: hv, last: last.min(u32::MAX as u64) as u32, first: first_of(&first), runs: runs.min(WINDOW) as u8, red: red.min(WINDOW) as u8 });
                }
            }
            for ((wf, branch, job), mut es) in blocks {
                es.sort_by_key(|e| e.h);
                es.dedup_by_key(|e| e.h);
                t.blocks.push(Block { wf, branch, job, entries: es });
            }
            t.blocks.sort_by(|a, b| (&a.wf, &a.branch, &a.job).cmp(&(&b.wf, &b.branch, &b.job)));
            t.latest = t.blocks.iter().flat_map(|b| b.entries.iter().map(|e| e.last as u64)).max().unwrap_or(0);
            t.adopt_jobs_of_blocks();
            t.bound_import();
            t.dirty = true;
            self.seen_adopted = true;
        }
    }

    /// Background writes observe `FILE_GAP_SECS` (`now` is monotonic seconds). Before saving
    /// `tests.json`, force every changed table and abort the save on any `(repository, why)`
    /// failure, including when migrating the old inline history.
    pub fn write_seen(&mut self, state_dir: &str, now: u64, force: bool) -> Vec<(String, String)> {
        let mut failed = Vec::new();
        for (repo, t) in self.seen.iter_mut().filter(|(_, t)| t.dirty) {
            if !force && t.written != 0 && now < t.written + FILE_GAP_SECS {
                continue;
            }
            t.written = now.max(1);
            if repo.len() > u16::MAX as usize {
                failed.push((repo.clone(), format!("repository name exceeds {} bytes", u16::MAX)));
                continue;
            }
            let path = format!("{state_dir}/{}", file_name(repo));
            match crate::util::write_atomic(&path, &t.encode(repo)) {
                Ok(()) => {
                    t.dirty = false;
                    if t.lost_at != 0 && !t.learning() && t.jobs.iter().any(|j| j.since >= t.lost_at && j.since != 0) {
                        self.seen_bad.remove(&file_name(repo));
                    }
                }
                Err(e) => failed.push((repo.clone(), format!("{path}: {e}"))),
            }
        }
        failed
    }
}

/// An entry of the table that `tests.json` kept before there was one table for each repository.
#[derive(serde::Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Legacy {
    #[serde(default)]
    pub first: String,
    #[serde(default)]
    pub last: u64,
    #[serde(default)]
    pub runs: u32,
    #[serde(default)]
    pub red: u32,
}

#[cfg(test)]
mod bounds;

#[cfg(test)]
mod tests {
    use super::*;

    fn items(range: std::ops::Range<u32>) -> Vec<(u32, bool)> {
        range.map(|i| (i.wrapping_mul(2_654_435_761), false)).collect()
    }

    #[test]
    fn an_entry_is_sixteen_bytes_in_memory_and_in_its_file() {
        assert_eq!(std::mem::size_of::<Entry>(), ENTRY_BYTES);
        let mut t = Table::default();
        t.note("ci.yml", "main", "test", &"a".repeat(40), &items(0..10_000), 5, SEEN_PER_REPO);
        let bytes = t.encode("o/r");
        let per = bytes.len() as f64 / t.entries() as f64;
        assert!(t.entries() == 10_000 && per < 16.1, "{per} bytes an entry in the file");
    }

    #[test]
    fn a_file_reads_back_the_same_and_a_damaged_one_is_refused_not_trusted() {
        let mut t = Table::default();
        t.note("ci.yml", "main", "test", &"a".repeat(40), &items(0..300), 5, 100);
        assert!(t.full(), "300 entries against a cap of 100");
        t.note("ci.yml", "release", "lint", &"b".repeat(40), &items(0..20), 6, 100);
        let bytes = t.encode("o/r");
        let (repo, back) = Table::decode(&bytes).unwrap();
        assert_eq!((repo.as_str(), back.cut, back.refused, back.entries()), ("o/r", t.cut, t.refused, t.entries()));
        assert_eq!(back.blocks, t.blocks);
        assert!(Table::decode(&bytes[..bytes.len() - 3]).is_err(), "cut short");
        assert!(Table::decode(b"CPSEEN01").is_err());
        assert!(Table::decode(b"not a table at all").is_err());
        let mut lying = bytes.clone();
        let at = lying.len() - 40;
        lying[at..at + 16].copy_from_slice(&[255; 16]);
        assert!(Table::decode(&lying).is_err(), "entries out of order");
    }

    #[test]
    fn at_the_cap_the_tests_below_a_hash_stay_and_the_others_are_unknown_never_new() {
        let mut t = Table::default();
        let all = items(0..2_000);
        t.note("ci.yml", "main", "test", &"a".repeat(40), &all, 10, 1_000);
        assert!(t.full() && t.entries() <= 1_000, "{}", t.entries());
        let (mut yes, mut unknown, mut new) = (0, 0, 0);
        for (h, _) in &all {
            match t.known("ci.yml", "", None, *h) {
                Known::Yes => yes += 1,
                Known::Unknown => unknown += 1,
                Known::New => new += 1,
            }
        }
        assert_eq!(new, 0, "no test the repository ran is called new");
        assert!(yes >= 800 && yes + unknown == 2_000, "{yes} known, {unknown} unknown");
        // A hash below the cut that the table never saw is new; one above it is unknown.
        let below = (0..u32::MAX).step_by(1 << 20).find(|h| ((*h as u64) < t.cut) && t.known("ci.yml", "", None, *h) == Known::New);
        assert!(below.is_some());
        assert_eq!(t.known("ci.yml", "", None, u32::MAX), Known::Unknown);
        // The same tests, noted again in another order of arrival, leave the same subset.
        let mut again = Table::default();
        let mut reversed = all.clone();
        reversed.reverse();
        for chunk in reversed.chunks(250) {
            again.note("ci.yml", "main", "test", &"a".repeat(40), chunk, 10, 1_000);
        }
        assert_eq!(again.known("ci.yml", "", None, all[0].0), t.known("ci.yml", "", None, all[0].0));
        assert!(again.entries() <= 1_000);
    }

    #[test]
    fn a_table_with_room_again_takes_every_test_again() {
        let mut t = Table::default();
        t.note("ci.yml", "main", "test", &"a".repeat(40), &items(0..2_000), 10, 1_000);
        assert!(t.full());
        // A year later only a few tests still run: the old entries expire and the table opens.
        t.note("ci.yml", "main", "test", &"b".repeat(40), &items(5_000..5_150), 10 + 400 * 86_400, 1_000);
        assert!(!t.full(), "{} entries held", t.entries());
        // What was dropped is gone: nothing reads as new until the table has learned again.
        assert_eq!(t.known("ci.yml", "test", None, u32::MAX), Known::Unknown);
        let later = 10 + 400 * 86_400 + LEARN_SECS + 1;
        t.note("ci.yml", "main", "test", &"c".repeat(40), &items(5_000..5_150), later, 1_000);
        assert_eq!(t.known("ci.yml", "test", None, u32::MAX), Known::New, "learned for a week of tracked runs");
    }

    #[test]
    fn the_window_and_the_first_commit_are_kept_per_job_and_branch() {
        let mut t = Table::default();
        let one = [(0xaaaa_bbbb_u32, true)];
        for i in 0..250u64 {
            t.note("ci.yml", "main", "test", &"1".repeat(40), &one, i, 100);
        }
        let (red, runs) = t.window("ci.yml", 0xaaaa_bbbb, "main", "test");
        assert!(runs <= WINDOW && runs >= WINDOW / 2 && red == runs, "{red} of {runs}");
        assert_eq!(t.window("ci.yml", 0xaaaa_bbbb, "main", "other"), (0, 0));
        assert_eq!(t.known("ci.yml", "", Some(first_of(&"1".repeat(40))), 0xaaaa_bbbb), Known::New, "the commit that first ran it does not make it known");
        assert_eq!(t.known("ci.yml", "", Some(first_of(&"2".repeat(40))), 0xaaaa_bbbb), Known::Yes);
        assert_eq!(t.known("other.yml", "", None, 0xaaaa_bbbb), Known::Unknown, "no tracked job of another workflow was ever noted: nobody can say");
    }

    #[test]
    fn each_repository_has_its_own_file_written_only_when_changed_and_once_a_minute() {
        let dir = std::env::temp_dir().join(format!("cipool-seen-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let mut l = Ledger::default();
        l.note_seen("o/a", "ci.yml", "main", "test", &"1".repeat(40), &[], &["00000001".to_string()], 5, 0);
        l.note_seen("o/b", "ci.yml", "main", "test", &"1".repeat(40), &[], &["00000002".to_string()], 5, 0);
        assert!(l.write_seen(d, 1000, false).is_empty());
        let (a, b) = (dir.join(file_name("o/a")), dir.join(file_name("o/b")));
        assert!(a.exists() && b.exists());
        let stamp = |p: &std::path::Path| std::fs::metadata(p).unwrap().modified().unwrap();
        let (sa, sb) = (stamp(&a), stamp(&b));
        std::thread::sleep(std::time::Duration::from_millis(30));
        // Nothing changed: nothing is written, however long after.
        l.write_seen(d, 9000, false);
        assert_eq!((stamp(&a), stamp(&b)), (sa, sb));
        // `o/a` changed long after its last write: written at once; `o/b` is left alone.
        l.note_seen("o/a", "ci.yml", "main", "test", &"2".repeat(40), &[], &["00000003".to_string()], 6, 0);
        l.write_seen(d, 9000, false);
        let sa2 = stamp(&a);
        assert!(sa2 > sa && stamp(&b) == sb);
        // Changed again inside the minute of that write: not written; after the minute: written.
        std::thread::sleep(std::time::Duration::from_millis(30));
        l.note_seen("o/a", "ci.yml", "main", "test", &"3".repeat(40), &[], &["00000004".to_string()], 7, 0);
        l.write_seen(d, 9030, false);
        assert_eq!(stamp(&a), sa2, "inside the minute");
        l.write_seen(d, 9061, false);
        assert!(stamp(&a) > sa2);
        // A start reads the files back.
        let (tables, bad) = load_dir(d);
        assert!(bad.is_empty() && tables.len() == 2 && tables["o/a"].entries() == 3, "{bad:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_does_not_read_is_named_and_does_not_stop_the_others() {
        let dir = std::env::temp_dir().join(format!("cipool-seenbad-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let mut l = Ledger::default();
        l.note_seen("o/a", "ci.yml", "main", "test", &"1".repeat(40), &[], &["00000001".to_string()], 5, 0);
        l.write_seen(d, 100, true);
        std::fs::write(dir.join(file_name("o/broken")), b"CPSEEN01 and then rubbish").unwrap();
        let (tables, bad) = load_dir(d);
        assert_eq!((tables.len(), bad.len()), (1, 1));
        assert!(bad[0].0 == "seen-o__broken.bin", "{bad:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_repository_name_is_one_safe_file_name() {
        assert_eq!(file_name("O/Repo.rs"), "seen-o__repo.rs.bin");
        assert!(!file_name("o/../x").contains('/') && !file_name("o/a b").contains(' '));
    }
}
