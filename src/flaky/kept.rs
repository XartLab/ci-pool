//! The test ledger as the supervisor keeps it: loaded once, changed in memory, written when it
//! changed (at most once in `FLUSH_GAP_SECS`), on every way out of the program.
//!
//! The pool always starts. When `tests.json` cannot be read (held open by another program, no
//! access) the ledger runs without it: it keeps the history in memory, writes nothing over the
//! file (what is in it is newer than anything this process could write from nothing), reads it
//! again every `READ_AGAIN_SECS` and, once it reads, merges what was gathered meanwhile into it
//! (`Ledger::absorb`) and goes on writing. `unread` says so for `status.json`, the overview and
//! `doctor`. A thread that panicked while it held the ledger leaves it possibly half changed: it
//! is never written from; the ledger goes back to what the file has.

use super::{How, Ledger};
use crate::log;
use crate::util::{mono, now};
use std::sync::{Arc, Mutex};

/// The least time between two writes of `tests.json`. Job ends, settled runs and rerun budgets
/// all change the ledger; each used to load the file (up to 6 MiB), change it and write it whole.
pub const FLUSH_GAP_SECS: u64 = 2;
/// How often a ledger that could not read its file tries again. A try waits about a second on a
/// file that stays held, on the thread that runs the pool.
pub const READ_AGAIN_SECS: u64 = 300;

/// Whether the ledger is written now: it changed, and the last write was `FLUSH_GAP_SECS` ago
/// (`force`: at shutdown, whatever the gap).
pub fn flush_due(dirty: bool, now: u64, last_write: Option<u64>, force: bool) -> bool {
    dirty && (force || last_write.is_none_or(|t| now >= t + FLUSH_GAP_SECS))
}

/// Why the ledger runs without its file.
struct Unreadable {
    cause: String,
    /// Since when (seconds since 1970).
    since: u64,
    /// When it reads the file again (monotonic seconds).
    next_try: u64,
}

/// What the overview, `status.json` and `doctor` say of a ledger that runs without its file.
#[derive(Clone, Debug, PartialEq)]
pub struct Unread {
    pub cause: String,
    pub since: u64,
    /// Seconds until it reads the file again.
    pub retry_in: u64,
}

struct Inner {
    ledger: Ledger,
    pending_cap: usize,
    /// The file cannot be read: `ledger` is only what was gathered since the start, and is never written.
    unreadable: Option<Unreadable>,
    dirty: bool,
    /// `tests.json` on disk is one that read (it was loaded, or written by this process): the
    /// next write may keep it as `tests.json.prev`.
    disk_ok: bool,
    last_write: Option<u64>,
    /// The last write failed with this: said once.
    failed: Option<String>,
    /// How many times the file was written (by this ledger since it opened): what a test counts
    /// instead of reading the file's modification time, which says nothing the code does not know.
    #[cfg_attr(not(test), allow(dead_code))]
    writes: u64,
}

/// The test ledger, loaded once and kept: the supervisor reads and changes this one, and writes it
/// when it changed, at most once in `FLUSH_GAP_SECS` (`flush`, called each pass of the main loop),
/// whole, compact and atomically, with the write before it kept beside it.
pub struct TestLedger {
    dir: String,
    inner: Arc<Mutex<Inner>>,
}

impl TestLedger {
    #[cfg(test)]
    pub fn open(dir: &str) -> TestLedger {
        Self::open_with_pending_cap(dir, crate::config::Tests::default().pending_bytes)
    }

    /// Loads the ledger; the start never stops for it. A file that does not parse is replaced by
    /// the version before it, or the history starts again; either is said here and by `doctor`.
    /// A file that cannot be read at all (`unread`) leaves the ledger without history, in memory
    /// only, and the file as it is. The ledger is also written when a thread panics
    /// (`log::at_panic`), as the last thing.
    pub fn open_with_pending_cap(dir: &str, pending_cap: usize) -> TestLedger {
        let kept = match Ledger::open(dir, now()) {
            Ok((mut ledger, how)) => {
                match &how {
                    How::FromPrev(why) => log!("tests.json {why}: the history was read from tests.json.prev instead (the damaged file is tests.json.bad.<time>)"),
                    How::Again(why) => log!("tests.json {why}: the test history starts again (the damaged file is tests.json.bad.<time>)"),
                    _ => {}
                }
                let dropped = ledger.limit_pending(now(), pending_cap);
                let recovered = dropped || !matches!(how, How::Read | How::Fresh) || ledger.seen_adopted;
                TestLedger::with(dir, pending_cap, ledger, recovered, matches!(how, How::Read), None)
            }
            Err(cause) => {
                log!("{cause}: the pool starts and keeps the test history in memory only; nothing is written over the file, and it is read again every {} minutes", READ_AGAIN_SECS / 60);
                let mut ledger = Ledger::default();
                ledger.adopt_seen(super::seen::load_dir(dir).0);
                TestLedger::with(dir, pending_cap, ledger, false, false, Some(Unreadable { cause, since: now(), next_try: mono() + READ_AGAIN_SECS }))
            }
        };
        let (dir, weak) = (kept.dir.clone(), Arc::downgrade(&kept.inner));
        crate::log::at_panic(move || write_on_panic(&dir, &weak));
        kept
    }

    fn with(dir: &str, pending_cap: usize, ledger: Ledger, dirty: bool, disk_ok: bool, unreadable: Option<Unreadable>) -> TestLedger {
        TestLedger { dir: dir.to_string(), inner: Arc::new(Mutex::new(Inner { ledger, pending_cap, unreadable, dirty, disk_ok, last_write: None, failed: None, writes: 0 })) }
    }

    /// The ledger, locked. A lock a panic left poisoned is cleared and the ledger put back to
    /// what the file has (`heal`): what a thread was changing when it panicked is never used.
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(p) => {
                let mut g = p.into_inner();
                self.inner.clear_poison();
                heal(&self.dir, &mut g);
                g
            }
        }
    }

    /// Why the ledger runs without its file, if it does.
    pub fn unread(&self) -> Option<Unread> {
        self.lock().unreadable.as_ref().map(|u| Unread { cause: u.cause.clone(), since: u.since, retry_in: u.next_try.saturating_sub(mono()) })
    }

    pub fn read<R>(&self, f: impl FnOnce(&Ledger) -> R) -> R {
        f(&self.lock().ledger)
    }

    /// Changes the ledger; it is written at the next `flush`.
    pub fn edit<R>(&self, f: impl FnOnce(&mut Ledger) -> R) -> R {
        let mut g = self.lock();
        g.dirty = true;
        f(&mut g.ledger)
    }

    /// Persist a decision before acting on it. Only `flush` resumes an unreadable ledger,
    /// so its caller still learns about the runs found on disk.
    pub fn sync(&self) -> Result<(), String> {
        let mut g = self.lock();
        if let Some(u) = &g.unreadable {
            return Err(u.cause.clone());
        }
        write_if_due(&self.dir, &mut g, true);
        match &g.failed {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    /// Writes the ledger if it changed and the gap has passed (or `force`). Every way out of the
    /// supervisor ends with `flush(true)`: the stop and drain paths (`shutdown`), the end of
    /// the loop (`Pool::run_to_end`), and a panic (`log::at_panic`). A ledger without its file
    /// writes nothing; it reads the file again when it is time (and on the way out, once more),
    /// and returns true when that worked: what was gathered is merged into what the file held,
    /// and the runs whose results wait in the file are new to the caller.
    pub fn flush(&self, force: bool) -> bool {
        let mut g = self.lock();
        if read_again(&self.dir, &mut g, force) {
            return true;
        }
        write_if_due(&self.dir, &mut g, force);
        false
    }

    #[cfg(test)]
    pub fn dirty(&self) -> bool {
        self.lock().dirty
    }

    /// How many times the file was written.
    #[cfg(test)]
    pub fn writes(&self) -> u64 {
        self.lock().writes
    }

    /// What the panic hook does for this ledger, and only for it. A test calls this, not
    /// `log::last_words`: that one runs the hook of every ledger alive in the process, including
    /// those of tests running at the same time, and writes their files under them.
    #[cfg(test)]
    pub fn on_panic(&self) {
        write_on_panic(&self.dir, &Arc::downgrade(&self.inner));
    }
}

/// The last thing a panic does for the ledger: writes it, if that is safe. Nothing is written from a
/// ledger that cannot be trusted to be whole: the panicking thread may hold the lock (released only
/// when the stack unwinds, after this), and one that panicked before left it poisoned with what it
/// was changing half done. The file and `.prev` stand.
fn write_on_panic(dir: &str, weak: &std::sync::Weak<Mutex<Inner>>) {
    let Some(inner) = weak.upgrade() else { return };
    let Ok(mut g) = inner.try_lock() else { return };
    write_if_due(dir, &mut g, true);
}

/// A thread panicked while it held the ledger: what is in memory may be half changed and is
/// never written. The ledger goes back to what the file has, which is the last whole write; what
/// changed since is lost, as it is by a kill.
fn heal(dir: &str, g: &mut Inner) {
    log!("a thread panicked while the test history was being changed: what changed in memory since the last write is dropped, and the file is read again");
    match Ledger::open(dir, now()) {
        Ok((l, how)) => {
            g.ledger = l;
            g.dirty = g.ledger.limit_pending(now(), g.pending_cap) || !matches!(how, How::Read | How::Fresh) || g.ledger.seen_adopted;
            g.failed = None;
            g.disk_ok = matches!(how, How::Read);
            g.unreadable = None;
        }
        Err(cause) => {
            g.ledger = Ledger::default();
            g.dirty = false;
            g.disk_ok = false;
            g.unreadable = Some(Unreadable { cause, since: now(), next_try: mono() + READ_AGAIN_SECS });
        }
    }
}

/// Tries the file of a ledger that runs without it; true when it read and was merged.
fn read_again(dir: &str, g: &mut Inner, force: bool) -> bool {
    let Some(u) = g.unreadable.as_ref() else { return false };
    if !force && mono() < u.next_try {
        return false;
    }
    match Ledger::open(dir, now()) {
        Err(cause) => {
            if let Some(u) = g.unreadable.as_mut() {
                if u.cause != cause {
                    log!("{cause}: the test history stays in memory only");
                }
                u.cause = cause;
                u.next_try = mono() + READ_AGAIN_SECS;
            }
            false
        }
        Ok((disk, how)) => {
            let mine = std::mem::take(&mut g.ledger);
            let (had, gathered) = (disk.commit_total(), mine.commit_total());
            g.ledger = disk.absorb(mine, g.pending_cap, now());
            g.unreadable = None;
            g.dirty = true;
            g.disk_ok = matches!(how, How::Read);
            g.failed = None;
            log!("tests.json reads again ({had} commit records): what was gathered meanwhile ({gathered} commit records) is merged into it, and it is written again");
            write_if_due(dir, g, true);
            true
        }
    }
}

/// A saved ledger must never consume a batch or remove inline history before the
/// corresponding table is durable. While the ledger is unreadable, tables still flush.
fn write_if_due(dir: &str, g: &mut Inner, force: bool) {
    let due = g.unreadable.is_none() && flush_due(g.dirty, mono(), g.last_write, force);
    if !due && g.unreadable.is_none() {
        return;
    }
    let bad = g.ledger.seen_bad.len();
    let failed = g.ledger.write_seen(dir, mono(), due || force);
    // A file set aside that is forgotten (its table learned again) changes `tests.json`.
    g.dirty |= g.ledger.seen_bad.len() != bad;
    for (repo, why) in &failed {
        g.ledger.fault(repo, "seen-file", why, now());
        g.dirty = true;
    }
    if !due {
        for (repo, why) in failed {
            log!("tests: the known tests of {repo} could not be written: {why}");
        }
        return;
    }
    g.last_write = Some(mono());
    let written = if failed.is_empty() {
        g.ledger.fit();
        g.ledger.save(dir, g.disk_ok)
    } else {
        Err(failed.into_iter().map(|(repo, why)| format!("cannot save known tests of {repo}: {why}")).collect::<Vec<_>>().join("; "))
    };
    match written {
        Ok(()) => {
            g.dirty = false;
            g.disk_ok = true;
            g.failed = None;
            g.writes += 1;
        }
        Err(e) => {
            if g.failed.as_deref() != Some(e.as_str()) {
                log!("{e}: the test history stays in memory and is written again");
            }
            g.failed = Some(e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flaky::{Batch, Kind};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn dir(tag: &str) -> String {
        let d = std::env::temp_dir().join(format!("cipool-kept-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d.to_string_lossy().into_owned()
    }

    fn line() -> String {
        serde_json::to_string(&Batch { sha: SHA.into(), failed: vec!["t::a".into()], failed_hashes: vec![crate::flaky::short_hash("t::a")], ..Batch::default() }).unwrap()
    }

    #[test]
    fn the_ledger_is_written_when_it_changed_and_not_oftener_than_the_gap() {
        assert!(!flush_due(false, 100, None, false), "nothing changed");
        assert!(!flush_due(false, 100, Some(0), true), "nothing changed, not even at shutdown");
        assert!(flush_due(true, 0, None, false), "never written: written at once, whatever the clock says");
        assert!(!flush_due(true, 101, Some(100), false), "written a second ago");
        assert!(flush_due(true, 102, Some(100), false));
        assert!(flush_due(true, 100, Some(100), true), "at shutdown the gap does not hold it back");
    }

    #[test]
    fn a_hundred_job_ends_in_one_pass_are_one_write_of_the_file() {
        let d = dir("burst");
        let kept = TestLedger::open(&d);
        assert!(!kept.dirty());
        let path = std::path::Path::new(&d).join("tests.json");
        for i in 0..100 {
            kept.edit(|l| crate::flaky::hand_over(l, "o/r", "test", 0, false, &line().replace("t::a", &format!("t::{i}")), 10 + i, Kind::Branch, 1 << 20).unwrap());
        }
        // Before: each of these loaded the file, changed it and wrote it whole: 100 writes. Counted by the ledger, not by the
        // file's modification time (a clock the code does not control) nor by whether the file exists (another test's panic hook
        // once wrote this ledger under it).
        assert_eq!(kept.writes(), 0, "the file was not touched while the pass went on");
        assert!(!path.exists(), "nothing written yet");
        kept.flush(false);
        assert!(path.exists() && !kept.dirty());
        assert_eq!(kept.writes(), 1, "the pass is one write");
        kept.flush(false);
        kept.flush(true);
        assert_eq!(kept.writes(), 1, "unchanged: not written again");
        assert_eq!(Ledger::load_checked(&d).unwrap().commit_total(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_ledger_that_was_written_is_read_back_by_the_next_start_and_the_write_before_is_kept() {
        let d = dir("restart");
        let kept = TestLedger::open(&d);
        kept.edit(|l| l.spend("o/r", 60, 5));
        kept.flush(true);
        kept.edit(|l| l.spend("o/r", 30, 6));
        kept.flush(true);
        assert!(std::path::Path::new(&d).join("tests.json.prev").exists(), "the first write is kept beside the second");
        let again = TestLedger::open(&d);
        assert_eq!(again.read(|l| l.spent_today("o/r", 10)), 90);
        // The disk damaged the file between two runs of the pool: it comes back from `.prev`, says so, and writes itself again.
        std::fs::write(std::path::Path::new(&d).join("tests.json"), "{broken").unwrap();
        let recovered = TestLedger::open(&d);
        assert_eq!(recovered.read(|l| l.spent_today("o/r", 10)), 60, "the history up to the write before the last");
        assert!(recovered.dirty(), "written again at the first flush");
        recovered.flush(true);
        assert_eq!(Ledger::load_checked(&d).unwrap().spent_today("o/r", 10), 60, "and the file reads again");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn recovery_sync_bypasses_the_gap_and_returns_a_failed_write() {
        let d = dir("sync");
        let kept = TestLedger::open(&d);
        kept.edit(|l| l.spend("o/r", 10, 1));
        kept.sync().unwrap();
        kept.edit(|l| l.spend("o/r", 20, 2));
        hold(&d);
        assert!(kept.sync().unwrap_err().contains("tests.json"));
        assert!(kept.dirty());
        release(&d);
        kept.sync().unwrap();
        assert_eq!(Ledger::load_checked(&d).unwrap().spent_today("o/r", 3), 30);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_never_saves_a_settled_run_ahead_of_its_known_tests() {
        let d = dir("seen-gap");
        let kept = TestLedger::open(&d);
        for (run, names) in [(1, vec!["old"]), (2, vec!["old", "added"])] {
            let sha = format!("{run:040x}");
            let batch = Batch { sha: sha.clone(), passed: names.into_iter().map(crate::flaky::short_hash).collect(), files: 1, ..Batch::default() };
            let info = crate::flaky::RunInfo { branch: "main".into(), head_sha: sha, tracked: true, workflow: "ci.yml".into(), ..crate::flaky::RunInfo::default() };
            kept.edit(|l| {
                l.add_pending_with("o/r", "job", run, batch, run, Kind::Branch, 1 << 20);
                l.settle_run("o/r", run, &info, 20);
            });
            // The two-second ledger gap has elapsed, the table's minute has not.
            kept.lock().last_write = None;
            kept.flush(false);
        }
        assert_eq!(kept.writes(), 2);
        let again = TestLedger::open(&d);
        assert_eq!(again.read(|l| l.new_among("o/r", "ci.yml", "job", SHA, &["added".into(), "new".into()])), ["new"]);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_keeps_inline_history_until_the_table_write_succeeds() {
        let d = dir("seen-failed");
        let path = std::path::Path::new(&d).join("tests.json");
        let h = crate::flaky::short_hash("legacy");
        let old = format!(r#"{{"commits":[],"seen":{{"o/r\tci.yml\t{h}\tmain\tjob":{{"runs":3,"red":1,"last":10}}}}}}"#);
        std::fs::write(&path, &old).unwrap();
        let kept = TestLedger::open(&d);
        let blocked = std::path::Path::new(&d).join(crate::flaky::seen::file_name("o/r"));
        std::fs::create_dir(&blocked).unwrap();
        for at in [11, 12] {
            kept.edit(|l| l.spend("o/r", 5, at));
            kept.flush(true);
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old);
        assert!(kept.dirty());
        std::fs::remove_dir(blocked).unwrap();
        kept.flush(true);
        assert!(!kept.dirty());
        let again = Ledger::load_checked(&d).unwrap();
        assert_eq!(again.window_of("o/r", "ci.yml", &h, "main", "job"), (1, 3));
        assert_eq!(again.spent_today("o/r", 13), 10);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_panic_writes_the_ledger_first() {
        let d = dir("panic");
        let kept = TestLedger::open(&d);
        kept.edit(|l| l.spend("o/r", 45, 5));
        kept.flush(true);
        // Changed since the last write, and the gap has not passed: only the panic hook writes it.
        kept.edit(|l| l.spend("o/r", 15, 6));
        kept.flush(false);
        assert!(kept.dirty());
        assert_eq!(Ledger::load_checked(&d).unwrap().spent_today("o/r", 10), 45, "the file does not have the last change yet");
        kept.on_panic(); // what the panic hook runs after it has logged
        assert!(!kept.dirty());
        assert_eq!(Ledger::load_checked(&d).unwrap().spent_today("o/r", 10), 60, "the change reached the disk");
        // A hook that finds the lock held by the panicking thread leaves it alone and does not wait for it.
        kept.edit(|l| l.spend("o/r", 1, 7));
        let guard = kept.lock();
        kept.on_panic();
        drop(guard);
        assert!(kept.dirty());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `tests.json` is unreadable (a directory stands in its place), the good file is kept aside by hand.
    fn hold(d: &str) {
        let p = std::path::Path::new(d);
        std::fs::rename(p.join("tests.json"), p.join("tests.json.held")).unwrap();
        std::fs::create_dir(p.join("tests.json")).unwrap();
    }

    fn release(d: &str) {
        let p = std::path::Path::new(d);
        std::fs::remove_dir(p.join("tests.json")).unwrap();
        std::fs::rename(p.join("tests.json.held"), p.join("tests.json")).unwrap();
    }

    #[test]
    fn a_test_history_file_that_cannot_be_read_does_not_stop_the_pool_and_is_merged_in_when_it_reads() {
        let d = dir("unreadable");
        let mut old = Ledger::default();
        old.spend("o/r", 60, 5);
        old.save(&d, false).unwrap();
        hold(&d);
        // Before: this stopped the start with exit code 5, and every job with it.
        let kept = TestLedger::open(&d);
        let u = kept.unread().expect("it runs without the file, and says so");
        assert!(u.cause.contains("cannot be read") && u.retry_in > 0 && u.retry_in <= READ_AGAIN_SECS, "{u:?}");
        kept.edit(|l| l.spend("o/r", 30, 6));
        assert!(kept.sync().unwrap_err().contains("cannot be read"));
        assert!(!kept.flush(false) && !kept.flush(true), "still unreadable: nothing happens");
        // Not even on the way out of a panic: what is in memory is only what was gathered since the start.
        std::fs::remove_dir(std::path::Path::new(&d).join("tests.json")).unwrap();
        write_if_due(&d, &mut kept.lock(), true);
        assert!(!std::path::Path::new(&d).join("tests.json").exists(), "nothing was written over the file's place");
        std::fs::create_dir(std::path::Path::new(&d).join("tests.json")).unwrap();
        let p = std::path::Path::new(&d);
        assert!(p.join("tests.json").is_dir(), "nothing was written over it");
        let left: Vec<String> = std::fs::read_dir(p).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(left.iter().all(|n| !n.contains(".tmp") && !n.contains(".bad.")), "{left:?}");
        assert_eq!(kept.read(|l| l.spent_today("o/r", 10)), 30, "the history so far is what was gathered");
        // The file is readable again, but it is not time yet.
        release(&d);
        assert!(!kept.flush(false) && kept.unread().is_some(), "it looks again every few minutes, not at every pass");
        // Time (or the way out): it reads, merges what was gathered into it and writes it whole.
        assert!(kept.flush(true), "the caller is told: the runs waiting in the file are new to it");
        assert!(kept.unread().is_none() && !kept.dirty());
        assert_eq!(kept.read(|l| l.spent_today("o/r", 10)), 90, "what the file held and what was gathered");
        assert_eq!(Ledger::load_checked(&d).unwrap().spent_today("o/r", 10), 90, "and the file has both");
        assert!(!kept.flush(false), "reading is over");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn recovery_merges_warnings_and_daily_job_time_after_a_read_failure() {
        let d = dir("merge-warnings");
        let at = now();
        let mut old = Ledger::default();
        old.job_time("o/r", 300, at);
        old.fault("o/r", "check-run", "first", at - 1);
        old.note_cut_and_unread("o/r", true, Some(&"first.xml".into()), at - 1);
        old.save(&d, false).unwrap();
        hold(&d);
        let kept = TestLedger::open(&d);
        kept.edit(|l| {
            l.job_time("o/r", 600, at);
            l.fault("o/r", "check-run", "last", at);
            l.note_cut_and_unread("o/r", true, Some(&"last.xml".into()), at);
        });
        release(&d);
        assert!(kept.flush(true));
        let back = Ledger::load_checked(&d).unwrap();
        let m = &back.bound_notes()[0].1;
        assert_eq!((m.cut, m.cut_at, m.unread, m.unread_at, m.unread_path.as_str()), (2, at, 2, at, "last.xml"));
        let f = &m.faults["check-run"];
        assert_eq!((f.n, f.at, f.last.as_str(), f.in_last(at, 60)), (2, at, "last", 2));
        assert_eq!(back.percent_cap_secs("o/r", 20, at), 180);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_enforces_the_pending_byte_bound_and_reports_the_oldest_drop() {
        let d = dir("merge-pending");
        let cfg = crate::config::Tests::default();
        let at = now();
        let batch = || Batch { sha: SHA.into(), passed: vec!["01234567".to_string(); 65_000], files: 1, ..Batch::default() };
        let mut old = Ledger::default();
        old.add_pending_with("o/r", "job", 1, batch(), at, Kind::Branch, cfg.pending_bytes);
        old.save(&d, false).unwrap();
        hold(&d);
        let kept = TestLedger::open(&d);
        kept.edit(|l| l.add_pending_with("o/r", "job", 2, batch(), at - 1, Kind::Branch, cfg.pending_bytes));
        release(&d);
        assert!(kept.flush(true));
        let back = Ledger::load_checked(&d).unwrap();
        assert!(back.pending_bytes() <= cfg.pending_bytes, "{} bytes", back.pending_bytes());
        assert_eq!(back.pending_runs(), [("o/r".to_string(), 1)]);
        assert_eq!(back.dropped().branch, 1);
        assert!(crate::flaky::doctor(&d, &cfg, at).iter().any(|c| c.0 == "WARN" && c.1.contains("1 of other runs")));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_ledger_a_panic_left_poisoned_is_never_written_and_goes_back_to_what_the_file_has() {
        let d = dir("poison");
        let kept = TestLedger::open(&d);
        kept.edit(|l| l.spend("o/r", 45, 5));
        kept.flush(true);
        // A thread panics half way through a change.
        std::thread::scope(|s| {
            let _ = s.spawn(|| {
                kept.edit(|l| {
                    l.spend("o/r", 5, 6);
                    panic!("half done");
                })
            })
            .join();
        });
        kept.on_panic(); // the panic hook of a later panic: it must not write what the earlier one left
        assert_eq!(Ledger::load_checked(&d).unwrap().spent_today("o/r", 10), 45, "before: the half changed ledger was written here");
        // The next use puts the ledger back to the file's, and the lock is good again.
        assert_eq!(kept.read(|l| l.spent_today("o/r", 10)), 45);
        assert!(!kept.dirty() && kept.unread().is_none());
        kept.edit(|l| l.spend("o/r", 1, 7));
        kept.flush(true);
        assert_eq!(Ledger::load_checked(&d).unwrap().spent_today("o/r", 10), 46);
        let _ = std::fs::remove_dir_all(&d);
    }
}
