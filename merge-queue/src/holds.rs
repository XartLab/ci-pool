//! What a person tells the queue by command: a pause, a freeze. Kept in `holds.json` in the
//! queue's state directory, written only here (by `ci-pool queue pause|resume|freeze ...`, and by
//! the queue itself when it heals the file or removes a freeze that has ended) and read by the
//! queue at every step. The configured freezes and merge schedules are read from the config
//! alongside, never copied here.
//!
//! The file is the one thing standing between a pause and a merge, so it is handled as such:
//! - every write goes to a temporary file of its own name, is flushed to disk and renamed over
//!   `holds.json`, then the same text is kept as `holds.json.prev`;
//! - an operating-system lock on `holds.json.lock` (a file that is never deleted, and that the
//!   system lets go of when the process holding it ends) is held around every read-modify-write,
//!   so two commands (or a command and the queue) cannot lose each other's change;
//! - a file that is empty or cannot be understood is an error, never "no holds": the queue reads
//!   `holds.json.prev` instead and says so (log, `doctor`, the overview, every queued pull
//!   request), restores the file from it and keeps the damaged one as `holds.json.unread` for a
//!   day; only when neither can be read does the queue stop, and `ci-pool queue holds --reset`
//!   starts again from nothing.
//!
//! The functions take the time they are to use; the commands pass the clock, the tests a number.
use crate::core::rules::{freeze_of, pause_covers, rules_for, Book, FreezeRec, PauseRec, Rules, Scope};
use crate::events::{Event, Kind};
use crate::schedule::{parse_instant, rfc3339, Zone};
use queue_settings::Settings;
use serde::Serialize;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};

const FILE: &str = "holds.json";
/// How many of the latest changes the file remembers, with their reasons.
const HISTORY: usize = 50;
/// How long a restore is said on every queued pull request, and the damaged file is kept.
const RESTORED_SECS: u64 = 86_400;
/// How the history says the file was restored; `recent_restore` finds it by these words.
const RESTORED: &str = "holds.json could not be read";
/// How long a command waits for the lock.
const LOCK_WAIT_MS: u64 = 3_000;
/// What `freeze create` and `freeze list` say about the limits of a freeze (see `docs/product.md`).
pub const FREEZE_CAUTION: &str = "A freeze holds back this queue's merges only. A pull request merged by hand or by another tool is not stopped by it: only GitHub can stop that (a branch protection or ruleset that lets only the queue merge).";

pub fn path(dir: &str) -> String {
    format!("{dir}/{FILE}")
}

/// The copy of the book as of the last successful save.
pub fn prev_path(dir: &str) -> String {
    format!("{dir}/{FILE}.prev")
}

/// The file as it was when it could not be read, kept for a day after a restore.
pub fn unread_path(dir: &str) -> String {
    format!("{dir}/{FILE}.unread")
}

fn lock_path(dir: &str) -> String {
    format!("{dir}/{FILE}.lock")
}

fn parse_book(p: &str, text: &str) -> Result<Book, String> {
    let t = text.trim_start_matches('\u{feff}');
    if t.trim().is_empty() {
        return Err(format!("{p} is empty"));
    }
    serde_json::from_str(t).map_err(|e| format!("{p} cannot be understood ({e})"))
}

/// None: there is no such file.
fn read_book(p: &str) -> Result<Option<Book>, String> {
    match std::fs::read_to_string(p) {
        Ok(t) => parse_book(p, &t).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{p}: {e}")),
    }
}

/// The file as it is; none yet is an empty book. A file that is empty or cannot be understood is
/// an error, not an empty book (the empty file a power cut leaves must not lift a pause).
pub fn read(dir: &str) -> Result<Book, String> {
    Ok(read_book(&path(dir))?.unwrap_or_default())
}

/// The book as the queue and every report take it: the file, or when the file cannot be read the
/// copy kept at the last save.
#[derive(Clone, Debug)]
pub struct Loaded {
    pub book: Book,
    /// Short enough for the status of a pull request: what is not as it should be, if anything.
    pub notice: Option<String>,
    /// The same at length, for `doctor`, the overview and the log.
    pub detail: Option<String>,
    /// Why the file itself cannot be read now (the book is the copy).
    pub damaged: Option<String>,
}

/// The restore the history last records, when it was less than a day ago: (when, what).
fn recent_restore(book: &Book, now: u64) -> Option<(u64, String)> {
    book.history.iter().rev().find(|(_, h)| h.starts_with(RESTORED)).filter(|(t, _)| now.saturating_sub(*t) < RESTORED_SECS).cloned()
}

pub fn load(dir: &str, now: u64) -> Result<Loaded, String> {
    match read(dir) {
        Ok(book) => {
            let (notice, detail) = match recent_restore(&book, now) {
                Some((t, what)) => (Some(format!("pauses and freezes were restored from a copy of holds.json at {}", rfc3339(t))), Some(what)),
                None => (None, None),
            };
            Ok(Loaded { book, notice, detail, damaged: None })
        }
        Err(why) => match read_book(&prev_path(dir)).ok().flatten() {
            Some(book) => Ok(Loaded { book, notice: Some("holds.json cannot be read: the copy kept at its last save is in force".into()), detail: Some(format!("{why}; the copy kept at the last save ({}) is in force", prev_path(dir))), damaged: Some(why) }),
            None => Err(format!("{why}, and no earlier copy ({}) can be read either: nothing lands until the file is fixed, or `ci-pool queue holds --reset` drops every pause and freeze made by command", prev_path(dir))),
        },
    }
}

static TMP: AtomicU64 = AtomicU64::new(0);

/// Write a file whole or not at all: a temporary file of its own name, flushed to disk, renamed.
fn put(p: &str, text: &str) -> Result<(), String> {
    crate::keep::writable(p)?;
    let tmp = format!("{p}.{}.{}.tmp", std::process::id(), TMP.fetch_add(1, Ordering::Relaxed));
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, p)
    })();
    written.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("write {p}: {e}")
    })
}

fn write(dir: &str, book: &Book) -> Result<(), String> {
    crate::keep::writable(&path(dir))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("create {dir}: {e}"))?;
    let text = serde_json::to_string_pretty(book).map_err(|e| e.to_string())?;
    put(&path(dir), &text)?;
    put(&prev_path(dir), &text).map_err(|e| format!("the change is saved, but its backup copy could not be written ({e})"))
}

/// Held while the file is read, changed and written: an operating-system lock on `holds.json.lock`,
/// which is never deleted. The system releases it when the process that holds it ends, however it
/// ends, so there is no age after which a lock counts as left behind and no takeover to race on.
struct Lock(std::fs::File);

impl Lock {
    fn take(dir: &str) -> Result<Lock, String> {
        Lock::take_waiting(dir, LOCK_WAIT_MS)
    }

    fn take_waiting(dir: &str, wait_ms: u64) -> Result<Lock, String> {
        use std::fs::TryLockError;
        crate::keep::writable(&lock_path(dir))?;
        std::fs::create_dir_all(dir).map_err(|e| format!("create {dir}: {e}"))?;
        let p = lock_path(dir);
        let f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&p).map_err(|e| format!("{p}: {e}"))?;
        let mut waited = 0;
        loop {
            match f.try_lock() {
                Ok(()) => return Ok(Lock(f)),
                Err(TryLockError::WouldBlock) => {
                    if waited >= wait_ms {
                        return Err(format!("another command is changing {FILE} (it holds {p}): try again in a moment"));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    waited += 20;
                }
                Err(TryLockError::Error(e)) => return Err(format!("lock {p}: {e}")),
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Read, change and write the book under the lock. A file that cannot be read is replaced by its
/// last good copy first (the damaged one is kept, and the history says so), so a command never
/// writes over what it could not read, and never loses what the copy held.
fn update<T>(dir: &str, now: u64, f: impl FnOnce(&mut Book) -> Result<T, String>) -> Result<T, String> {
    let _lock = Lock::take(dir)?;
    let l = load(dir, now)?;
    let mut book = l.book;
    if let Some(why) = &l.damaged {
        let _ = std::fs::copy(path(dir), unread_path(dir));
        note(&mut book, now, format!("{RESTORED} ({why}); restored from {FILE}.prev, the damaged file is kept as {FILE}.unread for a day"));
    }
    let out = f(&mut book)?;
    write(dir, &book)?;
    Ok(out)
}

/// Drop every pause and freeze made by command: the file, its copy and the damaged one. For when
/// neither the file nor its copy can be read, and for starting over. A file that can be read says
/// what it holds, so dropping it needs a reason; who dropped it and why go to the event log
/// (`holds_log`) and to the history of the new file. A file that cannot be read has nothing to
/// show, and the reason is optional.
pub fn reset(dir: &str, now: u64, who: &str, why: Option<&str>) -> Result<String, String> {
    let _lock = Lock::take(dir)?;
    let held = read(dir);
    let why = why.map(str::trim).filter(|w| !w.is_empty());
    let had = match &held {
        Ok(b) => format!("{} pause(s) and {} freeze(s)", b.pauses.len(), b.freezes.len()),
        Err(_) => "what could not be read".into(),
    };
    if held.is_ok() && why.is_none() {
        return Err(format!("{FILE} can be read and holds {had}: dropping them needs a reason, `--reset --reason \"...\"` (who and why are recorded in the event log); `ci-pool queue holds` shows what they are, and `resume` or `freeze delete` takes one back alone"));
    }
    let said = why.unwrap_or("the file could not be read").to_string();
    let ev = Event { t: now, queue: "all queues".into(), kind: Kind::HoldsReset { who: who.to_string(), why: said.clone(), dropped: had.clone() } };
    // The record comes first: a reset that cannot be recorded does not happen, unless the file is
    // unreadable and the reset is what is needed.
    let recorded = crate::events::append(&crate::events::holds_log(dir), &[ev], now);
    if let (Err(e), true) = (&recorded, held.is_ok()) {
        return Err(format!("the reset could not be recorded in the event log, so it was not done: {e}"));
    }
    for p in [path(dir), prev_path(dir), unread_path(dir)] {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove {p}: {e}")),
        }
    }
    let mut book = Book::default();
    note(&mut book, now, format!("reset by {who}: {had} dropped ({said})"));
    write(dir, &book)?;
    let unrecorded = recorded.err().map(|e| format!(" (it could not be recorded in the event log: {e})")).unwrap_or_default();
    Ok(format!("{FILE} is empty again: {had} dropped by {who} ({said}){unrecorded}. Freezes and schedules written in the config are untouched."))
}

/// What one queue reads at every step: the config's freezes and schedules and the file's book.
/// A source made with `writing` also heals the file and removes freezes that have ended; one made
/// with `new` only reads (a dry run changes nothing).
#[derive(Clone, Debug)]
pub struct Source {
    set: Settings,
    dir: String,
    repo: String,
    base: String,
    /// Where this queue's event log is written: what it removes from the file it records there.
    events: Option<String>,
}

impl Source {
    pub fn new(set: &Settings, dir: &str, repo: &str, base: &str) -> Source {
        Source { set: set.clone(), dir: dir.to_string(), repo: repo.to_string(), base: base.to_string(), events: None }
    }

    pub fn writing(mut self, events_file: String) -> Source {
        self.events = Some(events_file);
        self
    }

    /// The settings it was made from, to tell whether a reloaded config changes them.
    pub fn settings(&self) -> &Settings {
        &self.set
    }

    pub fn rules(&self) -> Result<Rules, String> {
        self.rules_at(crate::now())
    }

    pub fn rules_at(&self, now: u64) -> Result<Rules, String> {
        let mut l = load(&self.dir, now)?;
        let mut trouble = None;
        if self.events.is_some() {
            let ended = l.book.freezes.iter().any(|f| f.ends.is_some_and(|e| e <= now));
            if l.damaged.is_some() || ended {
                match update(&self.dir, now, |book| Ok(drop_ended(book, now))) {
                    Ok(gone) => {
                        self.record(&gone, now);
                        l = load(&self.dir, now)?;
                    }
                    Err(e) => trouble = Some(format!("holds.json could not be restored or tidied: {e}")),
                }
            }
            if l.notice.is_none() {
                let _ = std::fs::remove_file(unread_path(&self.dir));
            }
        }
        let mut rules = rules_for(&self.set, &l.book, &self.repo, &self.base)?;
        rules.notice = l.notice.or(trouble);
        Ok(rules)
    }

    /// The rules as the file and the config say them this moment, and this moment: the pause, the
    /// freezes and the windows, for the last look right before the queue acts. One local read, which
    /// writes nothing even in a source that heals: it is asked in the middle of a step.
    pub fn rules_now(&self) -> Result<(Rules, u64), String> {
        let now = crate::now();
        Source { events: None, ..self.clone() }.rules_at(now).map(|r| (r, now))
    }

    fn record(&self, gone: &[FreezeRec], now: u64) {
        let Some(file) = &self.events else { return };
        let evs: Vec<Event> = gone.iter().map(|f| Event { t: now, queue: format!("{}@{}", self.repo, self.base), kind: Kind::FreezeEnded { id: f.id.clone(), reason: f.reason.clone(), ended: f.ends.unwrap_or(now) } }).collect();
        if !evs.is_empty() {
            let _ = crate::events::append(file, &evs, now);
        }
    }
}

/// The freezes made by command whose end has come leave the file (the history keeps them).
fn drop_ended(book: &mut Book, now: u64) -> Vec<FreezeRec> {
    let (gone, kept): (Vec<FreezeRec>, Vec<FreezeRec>) = std::mem::take(&mut book.freezes).into_iter().partition(|f| f.ends.is_some_and(|e| e <= now));
    book.freezes = kept;
    for f in &gone {
        note(book, now, format!("ended and removed: {}", describe(f)));
    }
    gone
}

/// How a scope is said: `all repositories`, `o/r`, `o/r (main)`, `branch main`.
pub fn scope_text(repo: Option<&str>, base: Option<&str>) -> String {
    match (repo, base) {
        (None, None) => "every repository".into(),
        (Some(r), None) => r.to_string(),
        (Some(r), Some(b)) => format!("{r} ({b})"),
        (None, Some(b)) => format!("base branch {b} in every repository"),
    }
}

fn note(book: &mut Book, now: u64, text: String) {
    book.history.push((now, text));
    let over = book.history.len().saturating_sub(HISTORY);
    book.history.drain(..over);
}

/// The repository is the same whatever the case (GitHub's names are); a base branch is not.
fn same_scope(p: &PauseRec, repo: Option<&str>, base: Option<&str>) -> bool {
    let same_repo = match (&p.repo, repo) {
        (None, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    };
    same_repo && p.base.as_deref() == base
}

/// Pause the queues in this scope. A pause of exactly this scope that is already there is an
/// error that says so (and keeps its reason and its time).
pub fn pause(dir: &str, repo: Option<&str>, base: Option<&str>, reason: &str, now: u64) -> Result<String, String> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("a pause needs a reason (--reason \"...\"): it is what every waiting pull request says".into());
    }
    if let Some(r) = repo {
        if r.matches('/').count() != 1 {
            return Err(format!("`{r}` is not owner/name"));
        }
    }
    if base.is_some() && repo.is_none() {
        return Err("--base names a branch of one repository: give --repo too".into());
    }
    update(dir, now, |book| {
        if let Some(p) = book.pauses.iter().find(|p| same_scope(p, repo, base)) {
            return Err(format!("{} is already paused since {}: {}; `ci-pool queue resume` first, or leave it paused", scope_text(repo, base), rfc3339(p.since), p.reason));
        }
        book.pauses.push(PauseRec { repo: repo.map(str::to_string), base: base.map(str::to_string), reason: reason.to_string(), since: now });
        note(book, now, format!("paused {}: {reason}", scope_text(repo, base)));
        Ok(format!("paused {}: {reason}. Pull requests keep joining the queue and keep their order; nothing is tested or merged until `ci-pool queue resume`.", scope_text(repo, base)))
    })
}

/// Take a pause of exactly this scope away.
pub fn resume(dir: &str, repo: Option<&str>, base: Option<&str>, now: u64) -> Result<String, String> {
    update(dir, now, |book| {
        let Some(i) = book.pauses.iter().position(|p| same_scope(p, repo, base)) else {
            let have: Vec<String> = book.pauses.iter().map(|p| scope_text(p.repo.as_deref(), p.base.as_deref())).collect();
            return Err(if have.is_empty() { "nothing is paused".into() } else { format!("no pause of {}; paused: {}", scope_text(repo, base), have.join(", ")) });
        };
        let p = book.pauses.remove(i);
        note(book, now, format!("resumed {}", scope_text(repo, base)));
        Ok(format!("resumed {} (it had been paused since {}: {}). The queue goes on in its old order.", scope_text(repo, base), rfc3339(p.since), p.reason))
    })
}

/// What a person gives for a freeze; times are written in `timezone` (UTC when left out).
#[derive(Clone, Debug, Default)]
pub struct NewFreeze {
    pub reason: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub timezone: Option<String>,
    pub repos: Vec<String>,
    /// The pull requests it holds back (every field given must hold).
    pub scope: Scope,
    /// The pull requests that go through it.
    pub except: Scope,
}

fn at_least_now(zone: &Zone, text: &Option<String>, key: &str, now: u64) -> Result<Option<u64>, String> {
    let Some(t) = text.as_deref().map(str::trim).filter(|t| !t.is_empty()) else { return Ok(None) };
    let at = parse_instant(t, zone).map_err(|e| format!("--{key}: {e}"))?;
    if at < now {
        return Err(format!("--{key} {t} is in the past ({} now): a freeze can only begin and end from now on", rfc3339(now)));
    }
    Ok(Some(at))
}

fn record(id: String, n: &NewFreeze, old: Option<&FreezeRec>, now: u64) -> Result<FreezeRec, String> {
    let reason = n.reason.as_deref().map(str::trim).filter(|r| !r.is_empty()).ok_or("a freeze needs a reason (--reason \"...\"): it is what every held-back pull request says")?;
    let timezone = n.timezone.clone().unwrap_or_else(|| "UTC".into());
    let zone = Zone::parse(&timezone)?;
    let (starts, ends) = (at_least_now(&zone, &n.start, "start", now)?, at_least_now(&zone, &n.end, "end", now)?);
    if matches!((starts, ends), (Some(a), Some(b)) if b <= a) {
        return Err("--end is not after --start".into());
    }
    if let Some(r) = n.repos.iter().find(|r| r.matches('/').count() != 1) {
        return Err(format!("--repo `{r}` is not owner/name"));
    }
    let rec = FreezeRec { id, reason: reason.to_string(), starts, ends, timezone, repos: n.repos.clone(), scope: n.scope.clone(), except: n.except.clone(), created: old.map(|o| o.created).unwrap_or(now) };
    freeze_of(&rec)?;
    Ok(rec)
}

fn describe(r: &FreezeRec) -> String {
    let from = r.starts.map(|s| format!(" from {}", rfc3339(s))).unwrap_or_else(|| " from now".into());
    let to = r.ends.map(|e| format!(" until {}", rfc3339(e))).unwrap_or_else(|| " until it is deleted".into());
    format!("freeze {}: {}{from}{to}", r.id, r.reason)
}

pub fn freeze_create(dir: &str, n: &NewFreeze, now: u64) -> Result<String, String> {
    update(dir, now, |book| {
        let id = format!("f{}", book.next + 1);
        let rec = record(id, n, None, now)?;
        book.next += 1;
        note(book, now, describe(&rec));
        book.freezes.push(rec.clone());
        Ok(format!("{}\n{FREEZE_CAUTION}", describe(&rec)))
    })
}

/// Change a freeze made by command: what is given replaces what was; what is left out stays. An
/// empty `scope`/`except`/`repos` stays as it was too (delete and create to clear them).
pub fn freeze_update(dir: &str, id: &str, n: &NewFreeze, now: u64) -> Result<String, String> {
    update(dir, now, |book| {
        let Some(i) = book.freezes.iter().position(|f| f.id == id) else {
            return Err(if id.starts_with("config-") { format!("{id} is written in the config file: change it there") } else { format!("no freeze {id}; `ci-pool queue freeze list` shows them") });
        };
        let old = book.freezes[i].clone();
        let keep = |new: &Vec<String>, was: &Vec<String>| if new.is_empty() { was.clone() } else { new.clone() };
        let keep_scope = |new: &Scope, was: &Scope| if new.is_empty() { was.clone() } else { new.clone() };
        // The times given are in the zone given, or else the freeze's own; one left out stays as it was.
        let zone = n.timezone.clone().unwrap_or_else(|| old.timezone.clone());
        let merged = NewFreeze { reason: n.reason.clone().or_else(|| Some(old.reason.clone())), start: n.start.clone(), end: n.end.clone(), timezone: Some(zone), repos: keep(&n.repos, &old.repos), scope: keep_scope(&n.scope, &old.scope), except: keep_scope(&n.except, &old.except) };
        let mut rec = record(id.to_string(), &merged, Some(&old), now)?;
        if n.start.is_none() {
            rec.starts = old.starts;
        }
        if n.end.is_none() {
            rec.ends = old.ends;
        }
        if matches!((rec.starts, rec.ends), (Some(a), Some(b)) if b <= a) {
            return Err("the freeze would end before it starts".into());
        }
        note(book, now, format!("changed {}", describe(&rec)));
        book.freezes[i] = rec.clone();
        Ok(describe(&rec))
    })
}

/// Remove a freeze made by command. One in force needs a reason, which the history keeps.
pub fn freeze_delete(dir: &str, id: &str, reason: Option<&str>, now: u64) -> Result<String, String> {
    update(dir, now, |book| {
        let Some(i) = book.freezes.iter().position(|f| f.id == id) else {
            return Err(if id.starts_with("config-") { format!("{id} is written in the config file: remove it there") } else { format!("no freeze {id}; `ci-pool queue freeze list` shows them") });
        };
        let f = book.freezes[i].clone();
        let active = f.starts.is_none_or(|s| s <= now) && f.ends.is_none_or(|e| now < e);
        let reason = reason.map(str::trim).filter(|r| !r.is_empty());
        if active && reason.is_none() {
            return Err(format!("freeze {id} is in force: say why it is lifted early (--reason \"...\"); the reason is kept in the history"));
        }
        book.freezes.remove(i);
        note(book, now, format!("deleted {}{}", describe(&f), reason.map(|r| format!(" ({r})")).unwrap_or_default()));
        Ok(format!("deleted {}", describe(&f)))
    })
}

/// A freeze as it is listed.
#[derive(Clone, Debug, Serialize)]
pub struct FreezeView {
    pub id: String,
    /// `config` (written in the config file) or `command`.
    pub from: &'static str,
    pub reason: String,
    pub starts: Option<String>,
    pub ends: Option<String>,
    pub timezone: String,
    /// `in force`, `waiting` (it has not begun) or `ended` (a command's freeze is removed from
    /// the file by the queue at its next step; one of the config stays until it is deleted there).
    pub state: &'static str,
    pub active: bool,
    pub repos: Vec<String>,
    /// The pull requests it holds back, one line for each field given.
    pub scope: Vec<String>,
    pub except: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScheduleView {
    pub name: String,
    pub repos: Vec<String>,
    /// The pull requests it governs, one line for each field given (none: all of them).
    pub governs: Vec<String>,
    /// When they may land, one line for each part of the window.
    pub window: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PauseView {
    pub scope: String,
    pub reason: String,
    pub since: String,
}

/// Everything said about stopping the queue: for `ci-pool queue holds`, the overview and MCP.
#[derive(Clone, Debug, Serialize)]
pub struct Overview {
    pub pauses: Vec<PauseView>,
    pub freezes: Vec<FreezeView>,
    pub schedules: Vec<ScheduleView>,
    pub history: Vec<String>,
    /// What is not as it should be with the file, in words: it could not be read and its copy is
    /// in force, or it was restored from the copy lately.
    pub notice: Option<String>,
}

impl Overview {
    /// Whether anything is in force at `now`: a pause or a freeze (a schedule is always on).
    pub fn in_force(&self) -> bool {
        !self.pauses.is_empty() || self.freezes.iter().any(|f| f.active)
    }
}

pub fn overview(set: &Settings, dir: &str, now: u64) -> Result<Overview, String> {
    let l = load(dir, now)?;
    let book = l.book;
    // The config is read the way the queue reads it, so a mistake shows here too.
    let cfg = crate::core::rules::config_records(set)?;
    let mut freezes = Vec::new();
    for (from, r) in cfg.iter().map(|r| ("config", r)).chain(book.freezes.iter().map(|r| ("command", r))) {
        let show = |t: Option<u64>| t.map(rfc3339);
        let (begun, over) = (r.starts.is_none_or(|s| s <= now), r.ends.is_some_and(|e| e <= now));
        let state = if over { "ended" } else if begun { "in force" } else { "waiting" };
        freezes.push(FreezeView { id: r.id.clone(), from, reason: r.reason.clone(), starts: show(r.starts), ends: show(r.ends), timezone: r.timezone.clone(), state, active: begun && !over, repos: r.repos.clone(), scope: r.scope.parts(), except: r.except.parts() });
    }
    let schedules = set
        .schedule
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let given = |k: &str, v: &Option<String>| v.as_deref().filter(|t| !t.trim().is_empty()).map(|t| format!("{k}: {}", t.trim()));
            let days = s.days.as_ref().map(|d| format!("days: {}", d.entries().join(", ")));
            let window = [days, given("hours", &s.hours), given("timezone", &s.timezone), given("starts", &s.starts), given("ends", &s.ends)].into_iter().flatten().collect();
            ScheduleView { name: s.name.clone().unwrap_or_else(|| format!("schedule #{}", i + 1)), repos: s.repos.clone().unwrap_or_default(), governs: Scope::from_select(&s.scope(), "").map(|x| x.parts()).unwrap_or_default(), window }
        })
        .collect();
    let pauses = book.pauses.iter().map(|p| PauseView { scope: scope_text(p.repo.as_deref(), p.base.as_deref()), reason: p.reason.clone(), since: rfc3339(p.since) }).collect();
    Ok(Overview { pauses, freezes, schedules, history: book.history.iter().rev().map(|(t, s)| format!("{} {s}", rfc3339(*t))).collect(), notice: l.detail })
}

/// The pauses of the file that cover this queue, for a one-line answer.
pub fn paused_for(dir: &str, repo: &str, base: &str) -> Result<Option<PauseRec>, String> {
    Ok(load(dir, crate::now())?.book.pauses.into_iter().filter(|p| pause_covers(p, repo, base)).min_by_key(|p| p.since))
}

/// What `ci-pool queue status` and `show` read (`views::read_dir`), with the pause of this file that
/// covers each queue (`paused_for`): the same record the queue itself stops for.
pub fn queue_files(dir: &str) -> (Vec<crate::views::Files>, usize) {
    let (mut files, bad) = crate::views::read_dir(dir);
    for f in &mut files {
        f.paused = f.queue.split_once('@').and_then(|(r, b)| paused_for(dir, r, b).ok().flatten());
    }
    (files, bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("mq-holds-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.to_string_lossy().into_owned()
    }

    /// `ci-pool queue status` says a pause, its reason and how long it has held, read from this
    /// file (the record the queue stops for), and who waits for the resume.
    #[test]
    fn queue_status_says_a_pause_its_reason_and_how_long_from_this_file() {
        let d = dir("status");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(format!("{d}/o_r@main.json"), serde_json::to_string(&crate::core::State::default()).unwrap()).unwrap();
        let ev = crate::events::Event { t: 100, queue: "o/r@main".into(), kind: crate::events::Kind::Entered { pr: 5 } };
        crate::events::append(&crate::events::path(&d, "o_r@main"), &[ev], 100).unwrap();
        pause(&d, Some("o/r"), Some("main"), "CI incident", 1_000).unwrap();
        let (files, bad) = queue_files(&d);
        assert_eq!((files.len(), bad), (1, 0), "holds.json and its log are no queue");
        let b = crate::views::board(&files[0], 4, 4_600);
        let p = b.paused.clone().expect("the pause is read from holds.json");
        assert_eq!((p.reason.as_str(), p.since, p.for_secs), ("CI incident", 1_000, 3_600));
        assert_eq!((b.waiting[0].pr, b.waiting[0].state, b.frozen), (5, "paused", false));
        let text = crate::views::render_status(&[b], 4_600);
        assert!(text.contains(&format!("  paused for {}: CI incident (nothing is tested or lands until `ci-pool queue resume`)\n", crate::stats::dur(3_600.0))), "{text}");
        assert!(text.contains("waits for the queue to be resumed: CI incident"), "{text}");
        resume(&d, Some("o/r"), Some("main"), 5_000).unwrap();
        assert!(crate::views::board(&queue_files(&d).0[0], 4, 5_000).paused.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    fn at(t: &str) -> u64 {
        parse_instant(t, &Zone::UTC).unwrap()
    }

    const NOW: &str = "2026-12-15T10:00:00Z";

    #[test]
    fn a_pause_needs_a_reason_names_its_scope_and_is_not_made_twice() {
        let d = dir("pause");
        let now = at(NOW);
        assert!(pause(&d, None, None, "  ", now).unwrap_err().contains("needs a reason"));
        assert!(pause(&d, None, Some("main"), "x", now).unwrap_err().contains("give --repo too"));
        assert!(pause(&d, Some("norepo"), None, "x", now).unwrap_err().contains("owner/name"));
        assert!(pause(&d, Some("o/r"), None, "CI incident", now).unwrap().starts_with("paused o/r: CI incident"));
        let again = pause(&d, Some("o/r"), None, "other", now + 5).unwrap_err();
        assert!(again.contains("already paused since 2026-12-15T10:00:00Z: CI incident"), "{again}");
        assert!(pause(&d, Some("o/r"), Some("dev"), "dev only", now).is_ok(), "another scope is another pause");
        assert_eq!(paused_for(&d, "o/r", "main").unwrap().unwrap().reason, "CI incident");
        assert_eq!(paused_for(&d, "o/r", "dev").unwrap().unwrap().reason, "CI incident", "the oldest that covers the queue");
        assert!(paused_for(&d, "x/y", "main").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_resume_removes_the_pause_of_that_scope_only_and_says_what_is_paused_when_none_matches() {
        let d = dir("resume");
        let now = at(NOW);
        assert_eq!(resume(&d, None, None, now).unwrap_err(), "nothing is paused");
        pause(&d, Some("o/r"), None, "a", now).unwrap();
        pause(&d, None, None, "b", now).unwrap();
        let e = resume(&d, Some("o/r"), Some("dev"), now).unwrap_err();
        assert!(e.contains("no pause of o/r (dev); paused: o/r, every repository"), "{e}");
        assert!(resume(&d, Some("o/r"), None, now + 60).unwrap().contains("it had been paused since 2026-12-15T10:00:00Z: a"));
        assert_eq!(paused_for(&d, "o/r", "main").unwrap().unwrap().reason, "b");
        resume(&d, None, None, now + 61).unwrap();
        assert!(paused_for(&d, "o/r", "main").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unreadable_file_is_an_error_not_an_empty_book() {
        let d = dir("bad");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(path(&d), "{ not json").unwrap();
        let e = read(&d).unwrap_err();
        assert!(e.contains("cannot be understood") && e.contains("holds.json"), "{e}");
        let e = load(&d, 0).unwrap_err();
        assert!(e.contains("no earlier copy") && e.contains("nothing lands") && e.contains("--reset"), "{e}");
        assert!(Source::new(&Settings::default(), &d, "o/r", "main").rules().is_err());
        assert!(pause(&d, None, None, "x", 0).is_err(), "and nothing is written over it");
        assert_eq!(std::fs::read_to_string(path(&d)).unwrap(), "{ not json");
        std::fs::write(path(&d), "").unwrap();
        assert!(read(&d).is_err(), "an empty file is not an empty book");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_freeze_made_by_command_is_read_by_the_queue_with_its_times_in_its_zone() {
        let d = dir("create");
        let now = at(NOW);
        let n = NewFreeze { reason: Some("release".into()), start: Some("2026-12-24T18:00".into()), end: Some("2026-12-25T06:00".into()), timezone: Some("Europe/Paris".into()), scope: Scope { base: vec!["main".into()], ..Scope::default() }, except: Scope { labels: vec!["hotfix".into()], ..Scope::default() }, ..NewFreeze::default() };
        let said = freeze_create(&d, &n, now).unwrap();
        assert!(said.starts_with("freeze f1: release from 2026-12-24T17:00:00Z until 2026-12-25T05:00:00Z") && said.contains(FREEZE_CAUTION), "{said}");
        let rules = Source::new(&Settings::default(), &d, "o/r", "main").rules().unwrap();
        assert_eq!(rules.freezes.len(), 1);
        assert!(rules.freezes[0].active(at("2026-12-25T00:00:00Z")) && !rules.freezes[0].active(at("2026-12-25T05:00:00Z")));
        let o = overview(&Settings::default(), &d, now).unwrap();
        assert_eq!((o.freezes[0].id.as_str(), o.freezes[0].from, o.freezes[0].active), ("f1", "command", false));
        assert!(!o.in_force());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_freeze_that_is_wrong_is_refused_with_the_flag_to_fix() {
        let d = dir("refuse");
        let now = at(NOW);
        let base = NewFreeze { reason: Some("x".into()), ..NewFreeze::default() };
        let bad = |n: NewFreeze| freeze_create(&d, &n, now).unwrap_err();
        assert!(bad(NewFreeze::default()).contains("needs a reason"));
        assert!(bad(NewFreeze { start: Some("2026-12-14T10:00".into()), ..base.clone() }).contains("--start 2026-12-14T10:00 is in the past"));
        assert!(bad(NewFreeze { end: Some("2026-12-14".into()), ..base.clone() }).contains("--end 2026-12-14 is in the past"));
        assert!(bad(NewFreeze { start: Some("2026-12-20".into()), end: Some("2026-12-19".into()), ..base.clone() }).contains("--end is not after --start"));
        assert!(bad(NewFreeze { start: Some("tomorrow".into()), ..base.clone() }).contains("--start:"));
        assert!(bad(NewFreeze { timezone: Some("Mars/Olympus".into()), ..base.clone() }).contains("unknown time zone"));
        assert!(bad(NewFreeze { scope: Scope { labels: vec![" ".into()], ..Scope::default() }, ..base.clone() }).contains("blank entry"));
        assert!(bad(NewFreeze { repos: vec!["norepo".into()], ..base.clone() }).contains("--repo `norepo` is not owner/name"));
        assert!(!std::path::Path::new(&path(&d)).exists(), "nothing is written for a refused freeze");
        let ok = freeze_create(&d, &NewFreeze { start: Some("2026-12-15T10:00".into()), ..base }, now);
        assert!(ok.is_ok(), "now itself is not the past: {ok:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_freeze_is_updated_in_part_and_one_in_force_is_deleted_only_with_a_reason() {
        let d = dir("update");
        let now = at(NOW);
        let n = NewFreeze { reason: Some("release".into()), end: Some("2026-12-30T00:00".into()), scope: Scope { labels: vec!["release".into()], ..Scope::default() }, ..NewFreeze::default() };
        freeze_create(&d, &n, now).unwrap();
        let said = freeze_update(&d, "f1", &NewFreeze { reason: Some("release 2".into()), ..NewFreeze::default() }, now + 10).unwrap();
        assert_eq!(said, "freeze f1: release 2 from now until 2026-12-30T00:00:00Z", "the end and the scope stay");
        assert_eq!(read(&d).unwrap().freezes[0].scope.labels, vec!["release".to_string()]);
        let e = freeze_update(&d, "f1", &NewFreeze { end: Some("2026-12-15T09:00".into()), ..NewFreeze::default() }, now + 10).unwrap_err();
        assert!(e.contains("is in the past"), "{e}");
        assert!(freeze_update(&d, "config-1", &NewFreeze::default(), now).unwrap_err().contains("written in the config file"));
        assert!(freeze_update(&d, "f9", &NewFreeze::default(), now).unwrap_err().contains("no freeze f9"));
        let e = freeze_delete(&d, "f1", None, now + 20).unwrap_err();
        assert!(e.contains("is in force: say why it is lifted early (--reason"), "{e}");
        assert!(freeze_delete(&d, "f1", Some("shipped early"), now + 20).unwrap().starts_with("deleted freeze f1"));
        assert!(read(&d).unwrap().freezes.is_empty());
        assert!(overview(&Settings::default(), &d, now).unwrap().history[0].contains("deleted freeze f1: release 2") && read(&d).unwrap().history.last().unwrap().1.contains("shipped early"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_freeze_that_has_not_begun_is_deleted_without_a_reason_and_the_history_is_bounded() {
        let d = dir("later");
        let now = at(NOW);
        freeze_create(&d, &NewFreeze { reason: Some("later".into()), start: Some("2026-12-20T00:00".into()), ..NewFreeze::default() }, now).unwrap();
        assert!(freeze_delete(&d, "f1", None, now).is_ok());
        for i in 0..70 {
            pause(&d, None, None, &format!("p{i}"), now + i).unwrap();
            resume(&d, None, None, now + i).unwrap();
        }
        assert_eq!(read(&d).unwrap().history.len(), HISTORY);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_overview_lists_config_freezes_commands_schedules_and_pauses_together() {
        let d = dir("overview");
        let now = at(NOW);
        let set: Settings = toml::from_str("[[freeze]]\nreason = \"audit\"\nlabels = [\"release\"]\n[[schedule]]\nname = \"deps\"\nauthors = [\"bot\"]\ndays = \"Mon-Fri\"\nhours = \"09:00-17:00\"\n").unwrap();
        pause(&d, Some("o/r"), None, "incident", now).unwrap();
        let o = overview(&set, &d, now).unwrap();
        assert_eq!((o.freezes[0].id.as_str(), o.freezes[0].from, o.freezes[0].active), ("config-1", "config", true));
        assert_eq!((o.schedules[0].name.as_str(), o.pauses[0].scope.as_str()), ("deps", "o/r"));
        assert_eq!((o.schedules[0].governs.clone(), o.schedules[0].window.clone()), (vec!["authors: bot".to_string()], vec!["days: Mon-Fri".to_string(), "hours: 09:00-17:00".to_string()]));
        assert_eq!((o.freezes[0].scope.clone(), o.freezes[0].state), (vec!["labels: release".to_string()], "in force"));
        assert!(o.in_force());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_missing_file_is_no_holds_but_an_empty_one_is_an_error() {
        let d = dir("empty");
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(read(&d).unwrap(), Book::default(), "no file yet: nothing is held");
        for text in ["", "  \n\t", "\u{feff}"] {
            std::fs::write(path(&d), text).unwrap();
            let e = read(&d).unwrap_err();
            assert!(e.contains("holds.json"), "{text:?}: {e}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn pause_and_resume_compare_the_repository_without_regard_to_case() {
        let d = dir("case");
        let now = at(NOW);
        pause(&d, Some("Owner/Repo"), None, "first", now).unwrap();
        let again = pause(&d, Some("owner/repo"), None, "second", now + 5).unwrap_err();
        assert!(again.contains("already paused"), "{again}");
        assert_eq!(read(&d).unwrap().pauses.len(), 1);
        assert!(resume(&d, Some("OWNER/REPO"), None, now + 9).unwrap().contains("first"));
        assert!(read(&d).unwrap().pauses.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn every_save_keeps_a_copy_of_the_last_good_book_and_leaves_no_temporary_file() {
        let d = dir("prev");
        let now = at(NOW);
        pause(&d, Some("o/r"), None, "incident", now).unwrap();
        let prev = format!("{}.prev", path(&d));
        let kept: Book = serde_json::from_str(&std::fs::read_to_string(&prev).expect("holds.json.prev is written at each save")).unwrap();
        assert_eq!(kept, read(&d).unwrap());
        resume(&d, Some("o/r"), None, now + 1).unwrap();
        let names: Vec<String> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn writer(d: &str) -> Source {
        Source::new(&Settings::default(), d, "o/r", "main").writing(format!("{d}/events.jsonl"))
    }

    #[test]
    fn a_freeze_made_by_command_that_has_ended_is_taken_out_of_the_file_by_the_queue_and_kept_in_the_log() {
        let d = dir("ended");
        let now = at(NOW);
        freeze_create(&d, &NewFreeze { reason: Some("short".into()), end: Some("2026-12-15T11:00".into()), ..NewFreeze::default() }, now).unwrap();
        freeze_create(&d, &NewFreeze { reason: Some("long".into()), end: Some("2026-12-30T00:00".into()), ..NewFreeze::default() }, now).unwrap();
        let src = writer(&d);
        assert_eq!(src.rules_at(now + 60).unwrap().freezes.len(), 2, "the short one is still in force");
        let rules = src.rules_at(at("2026-12-15T12:00:00Z")).unwrap();
        assert_eq!(rules.freezes.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), vec!["f2"]);
        let book = read(&d).unwrap();
        assert_eq!(book.freezes.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), vec!["f2"], "the file no longer holds it");
        assert!(book.history.iter().any(|(_, h)| h.contains("ended and removed") && h.contains("freeze f1: short")), "{:?}", book.history);
        let (evs, _) = crate::events::read_file(&format!("{d}/events.jsonl"));
        assert!(evs.iter().any(|e| matches!(&e.kind, Kind::FreezeEnded { id, reason, .. } if id == "f1" && reason == "short")), "{evs:?}");
        // A reader that does not write leaves the file alone.
        freeze_create(&d, &NewFreeze { reason: Some("brief".into()), end: Some("2026-12-15T13:00".into()), ..NewFreeze::default() }, now).unwrap();
        let reader = Source::new(&Settings::default(), &d, "o/r", "main");
        assert_eq!(reader.rules_at(at("2026-12-15T14:00:00Z")).unwrap().freezes.iter().filter(|f| f.active(at("2026-12-15T14:00:00Z"))).count(), 1, "the ended one holds nothing");
        assert_eq!(read(&d).unwrap().freezes.len(), 2, "a dry run removes nothing");
        // The overview never shows an ended freeze as one that waits.
        let o = overview(&Settings::default(), &d, at("2026-12-15T14:00:00Z")).unwrap();
        assert_eq!(o.freezes.iter().map(|f| (f.id.as_str(), f.state)).collect::<Vec<_>>(), vec![("f2", "in force"), ("f3", "ended")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_freeze_ending_exactly_at_now_is_removed_by_the_queue() {
        let d = dir("exact");
        let now = at(NOW);
        freeze_create(&d, &NewFreeze { reason: Some("exact".into()), end: Some(NOW.into()), ..NewFreeze::default() }, now).unwrap();
        let src = writer(&d);
        let rules = src.rules_at(now).unwrap();
        assert_eq!(rules.freezes.len(), 0, "ended freeze removed at exact end time");
        let book = read(&d).unwrap();
        assert!(book.freezes.is_empty(), "removed from file too");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_read_error_that_is_not_a_missing_file_is_reported_as_error_not_as_no_holds() {
        let d = dir("ioerr");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::create_dir_all(path(&d)).unwrap();
        assert!(read(&d).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_replaced_by_its_last_good_copy_and_the_queue_says_so() {
        let d = dir("heal");
        let now = at(NOW);
        pause(&d, Some("o/r"), None, "incident", now).unwrap();
        // The power goes out as the file is written: an empty file, or half of one.
        for damage in ["", "{\"pauses\": [{\"re"] {
            std::fs::write(path(&d), damage).unwrap();
            let seen = Source::new(&Settings::default(), &d, "o/r", "main").rules_at(now + 5).unwrap();
            assert_eq!(seen.pause.as_ref().map(|p| p.reason.as_str()), Some("incident"), "the pause holds while the file is damaged");
            assert!(seen.notice.as_deref().unwrap().contains("cannot be read"), "{:?}", seen.notice);
            assert!(read(&d).is_err(), "a reader that does not write does not repair");
            let healed = writer(&d).rules_at(now + 10).unwrap();
            assert_eq!(healed.pause.as_ref().map(|p| p.reason.as_str()), Some("incident"));
            assert!(healed.notice.as_deref().unwrap().contains("restored from a copy of holds.json at 2026-12-15T10:00:10Z"), "{:?}", healed.notice);
            assert_eq!(read(&d).unwrap().pauses.len(), 1, "the file is whole again");
            assert_eq!(std::fs::read_to_string(unread_path(&d)).unwrap(), damage, "the damaged file is kept");
            let o = overview(&Settings::default(), &d, now + 11).unwrap();
            assert!(o.notice.as_deref().unwrap().contains("restored from holds.json.prev"), "{:?}", o.notice);
        }
        // After a day it is said no more and the damaged copy goes.
        let later = writer(&d).rules_at(now + 10 + RESTORED_SECS + 1).unwrap();
        assert!(later.notice.is_none() && later.pause.is_some());
        assert!(!std::path::Path::new(&unread_path(&d)).exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_command_on_a_damaged_file_starts_from_the_copy_and_keeps_the_damaged_file() {
        let d = dir("heal-cmd");
        let now = at(NOW);
        pause(&d, Some("o/r"), None, "incident", now).unwrap();
        std::fs::write(path(&d), "").unwrap();
        pause(&d, Some("o/other"), None, "second", now + 1).unwrap();
        let book = read(&d).unwrap();
        assert_eq!(book.pauses.len(), 2, "the first pause was not lost");
        assert!(book.history.iter().any(|(_, h)| h.starts_with(RESTORED)), "{:?}", book.history);
        assert!(std::path::Path::new(&unread_path(&d)).exists());
        // Neither readable: the queue stops and the command refuses; `reset` starts again.
        std::fs::write(path(&d), "x").unwrap();
        std::fs::write(prev_path(&d), "").unwrap();
        assert!(load(&d, now).unwrap_err().contains("--reset"));
        assert!(pause(&d, None, None, "z", now).is_err());
        let said = reset(&d, now + 5, "tester", None).unwrap();
        assert!(said.contains("is empty again") && said.contains("untouched"), "{said}");
        assert_eq!(read(&d).unwrap().pauses.len(), 0);
        assert!(!std::path::Path::new(&unread_path(&d)).exists());
        assert!(pause(&d, None, None, "after the reset", now + 6).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn two_commands_at_once_do_not_lose_each_others_change() {
        let d = dir("lock");
        let now = at(NOW);
        std::fs::create_dir_all(&d).unwrap();
        let threads: Vec<_> = (0..12)
            .map(|i| {
                let d = d.clone();
                std::thread::spawn(move || pause(&d, Some(&format!("o/r{i}")), None, "x", now + i).map(|_| ()))
            })
            .collect();
        for t in threads {
            t.join().unwrap().unwrap();
        }
        assert_eq!(read(&d).unwrap().pauses.len(), 12);
        let names: Vec<String> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
        assert!(names.iter().any(|n| n == "holds.json.lock"), "the lock file is never deleted: {names:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_lock_held_by_a_command_refuses_the_next_one_and_a_file_left_behind_is_no_lock() {
        let d = dir("stale");
        std::fs::create_dir_all(&d).unwrap();
        let held = Lock::take_waiting(&d, 0).unwrap();
        let e = Lock::take_waiting(&d, 60).map(|_| ()).unwrap_err();
        assert!(e.contains("another command is changing holds.json") && e.contains("holds.json.lock"), "{e}");
        drop(held);
        assert!(Lock::take_waiting(&d, 0).is_ok(), "released: the next one takes it at once");
        // A lock file nobody holds, however old (a command that was killed leaves it), is not waited for.
        std::fs::write(lock_path(&d), "4242").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(lock_path(&d)).unwrap().set_modified(old).unwrap();
        assert!(pause(&d, None, None, "after a crash", at(NOW)).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn threads_that_take_the_lock_are_never_two_at_a_time_even_against_a_file_left_behind() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (mut worst_ever, mut taken) = (0, 0);
        for round in 0..60 {
            let d = dir(&format!("race{round}"));
            std::fs::create_dir_all(&d).unwrap();
            // What a command killed long ago leaves: an old lock file, held by nobody.
            std::fs::write(lock_path(&d), "4242").unwrap();
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
            std::fs::File::options().write(true).open(lock_path(&d)).unwrap().set_modified(old).unwrap();
            let (inside, worst, done) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
            std::thread::scope(|s| {
                for _ in 0..6 {
                    s.spawn(|| {
                        let l = Lock::take_waiting(&d, 20_000).unwrap();
                        let n = inside.fetch_add(1, Ordering::SeqCst) + 1;
                        worst.fetch_max(n, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        inside.fetch_sub(1, Ordering::SeqCst);
                        done.fetch_add(1, Ordering::SeqCst);
                        drop(l);
                    });
                }
            });
            worst_ever = worst_ever.max(worst.load(Ordering::SeqCst));
            taken += done.load(Ordering::SeqCst);
            let _ = std::fs::remove_dir_all(&d);
        }
        assert_eq!((worst_ever, taken), (1, 360), "the lock was held by more than one thread at a time");
    }
    /// Not a test of its own: the other process of `a_holder_that_dies_without_unlocking_releases_the_lock`.
    #[test]
    fn the_holder_in_another_process() {
        let Ok(d) = std::env::var("CI_POOL_TEST_LOCK_DIR") else { return };
        let _held = Lock::take_waiting(&d, 5_000).unwrap();
        println!("LOCKED");
        std::thread::sleep(std::time::Duration::from_secs(120));
    }
    #[test]
    fn a_holder_that_dies_without_unlocking_releases_the_lock() {
        use std::io::BufRead;
        let d = dir("die");
        std::fs::create_dir_all(&d).unwrap();
        let mut child = crate::prog::lock_holder(&d);
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains("LOCKED") {
            line.clear();
            assert!(out.read_line(&mut line).unwrap() > 0, "the other process ended without taking the lock");
        }
        let e = Lock::take_waiting(&d, 100).map(|_| ()).unwrap_err();
        assert!(e.contains("another command is changing"), "held by the other process: {e}");
        // Killed, not asked to let go: the system releases what the process held.
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(Lock::take_waiting(&d, 5_000).is_ok(), "a holder that is gone holds nothing");
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn the_notice_of_a_restore_reaches_every_reader() {
        let d = dir("notice");
        let now = at(NOW);
        pause(&d, Some("o/r"), None, "incident", now).unwrap();
        std::fs::write(path(&d), "").unwrap();
        let o = overview(&Settings::default(), &d, now + 1).unwrap();
        assert!(o.notice.as_deref().unwrap().contains("is empty") && o.pauses.len() == 1, "{:?}", o.notice);
        assert_eq!(paused_for(&d, "o/r", "main").unwrap().map(|p| p.reason), Some("incident".into()));
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn a_pause_or_a_freeze_made_a_moment_ago_is_seen_by_the_source_that_read_the_rules_before_it() {
        let d = dir("now");
        let src = writer(&d);
        let (paused, frozen) = (|| src.rules_now().map(|(r, _)| r.pause.map(|p| p.reason)), || src.rules_now().map(|(r, _)| r.freezes.len()));
        assert_eq!((paused(), frozen()), (Ok(None), Ok(0)));
        pause(&d, None, None, "CI incident", crate::now()).unwrap();
        assert_eq!(paused(), Ok(Some("CI incident".into())), "no second read of anything else is needed");
        // A scope that is not this queue's does not stop it.
        resume(&d, None, None, crate::now()).unwrap();
        pause(&d, Some("x/y"), None, "elsewhere", crate::now()).unwrap();
        assert_eq!(paused(), Ok(None));
        // A freeze made by command is there at once, and the moment it was read at comes with it.
        let before = crate::now();
        freeze_create(&d, &NewFreeze { reason: Some("release".into()), ..NewFreeze::default() }, before).unwrap();
        let (rules, read_at) = src.rules_now().unwrap();
        assert_eq!(rules.freezes.len(), 1);
        assert!(read_at >= before && read_at <= crate::now(), "the clock of this look is the one the judging uses");
        // A file that cannot be read is an error (the queue holds), and the look at it changes nothing.
        std::fs::write(path(&d), "{ nope").unwrap();
        let _ = std::fs::remove_file(prev_path(&d));
        let before = std::fs::read(path(&d)).unwrap();
        assert!(src.rules_now().is_err());
        assert_eq!(std::fs::read(path(&d)).unwrap(), before);
        let _ = std::fs::remove_dir_all(&d);
    }
    #[test]
    fn dropping_what_can_be_read_needs_a_reason_and_records_who_did_it_and_why() {
        let d = dir("reset-reason");
        let now = at(NOW);
        pause(&d, None, None, "CI incident", now).unwrap();
        freeze_create(&d, &NewFreeze { reason: Some("release".into()), ..NewFreeze::default() }, now).unwrap();
        let before = std::fs::read(path(&d)).unwrap();
        for why in [None, Some(""), Some("   ")] {
            let e = reset(&d, now + 5, "alice", why).unwrap_err();
            assert!(e.contains("needs a reason") && e.contains("--reason") && e.contains("1 pause(s) and 1 freeze(s)"), "{e}");
        }
        assert_eq!(std::fs::read(path(&d)).unwrap(), before, "refused: nothing changed");
        assert!(crate::events::read_dir(&d).0.is_empty(), "and nothing was recorded");
        let said = reset(&d, now + 5, "alice", Some("the incident is over and the file is a mess")).unwrap();
        assert!(said.contains("1 pause(s) and 1 freeze(s) dropped by alice (the incident is over and the file is a mess)"), "{said}");
        assert!(read(&d).unwrap().pauses.is_empty());
        let (evs, bad) = crate::events::read_dir(&d);
        assert_eq!(bad, 0);
        assert!(matches!(&evs[..], [Event { t, kind: Kind::HoldsReset { who, why, dropped }, .. }] if *t == now + 5 && who == "alice" && why.starts_with("the incident") && dropped.contains("1 pause(s)")), "{evs:?}");
        assert!(read(&d).unwrap().history.iter().any(|(_, h)| h.contains("reset by alice")), "{:?}", read(&d).unwrap().history);
        // A file that cannot be read has nothing to show: no reason is asked, and it is recorded as such.
        std::fs::write(path(&d), "x").unwrap();
        let _ = std::fs::remove_file(prev_path(&d));
        reset(&d, now + 9, "alice", None).unwrap();
        let (evs, _) = crate::events::read_dir(&d);
        assert!(matches!(&evs[1].kind, Kind::HoldsReset { why, dropped, .. } if why.contains("could not be read") && dropped == "what could not be read"), "{evs:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
