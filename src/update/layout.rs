//! What is on disk in an install's home, and which program that says should run.
//!
//! ```text
//! <home>\ci-pool.exe                          the launcher: what the scheduled task and a person run
//! <home>\current.json                         the only file that changes: which version runs
//! <home>\versions\<version>-<sha8>\ci-pool.exe   one program per folder, written once, never changed
//! <home>\versions\.staging-<pid>\             a download being checked; renamed whole into place
//! ```
//!
//! A program is never renamed, overwritten or removed once it is in its folder (a running image
//! cannot be, on Windows, and a program that is only ever added has nothing to recover): an update
//! adds a folder and changes `current.json`, which is written whole with `util::write_atomic`.
//! Everything here is a pure function over `current.json` and a list of names, so every decision
//! has a test that needs no machine.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Version;

/// The name for the program that is the launcher itself (an install from before versions, or what
/// an install falls back to).
pub const HOME: &str = "@home";
pub const VERSIONS: &str = "versions";
pub const STAGING: &str = ".staging-";
/// What this launcher understands of `current.json` and of how a program is started. A release
/// that needs a newer launcher says so (`update --launcher-protocol`), and the launcher is replaced
/// after that release is proven good.
pub const LAUNCHER_PROTOCOL: u32 = 1;
/// A trial that has been started this many times without being judged ends the launcher or the
/// machine each time: it is rejected.
pub const MAX_ATTEMPTS: u32 = 3;
/// A trial older than this with nobody running the service is reported by `doctor`.
pub const TRIAL_STUCK_SECS: u64 = 600;
/// A version that timed out (not failed) is tried again by the automatic update after this long.
/// A version that was tried and not judged this many times is failed for `auto` (a version that the
/// machine never lets run would otherwise be tried every day for ever).
pub const MAX_NOT_JUDGED: u32 = 3;
pub const RETRY_TIMED_OUT_SECS: u64 = 24 * 3600;

/// What `current.json` records of a program it names, so a program that changed after its install is not run.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Id {
    /// The full SHA-256 of the program, lower-case hex.
    pub sha: String,
    pub size: u64,
    /// Modified time of the file in seconds since 1970, as it was when the folder was placed.
    pub mtime: u64,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Current {
    /// The folder of the program that runs (empty: the launcher itself).
    pub current: String,
    /// The folder `ci-pool update --rollback` goes back to.
    pub previous: String,
    /// The folder being tried: the launcher starts it in place of `current` and judges it.
    pub trying: String,
    pub tried_at: u64,
    /// How many times the launcher started `trying`.
    pub attempts: u32,
    /// The launcher protocol `trying` needs; 0 when this one is enough.
    pub needs_launcher: u32,
    /// Folders that were tried and rejected: `auto` never tries their versions again.
    pub failed: Vec<String>,
    /// Folders in `failed` that did not fail but ran out of time, and when: the automatic update tries
    /// their version once more after `RETRY_TIMED_OUT_SECS`.
    pub timed_out: BTreeMap<String, u64>,
    /// How many times a folder was tried and not judged (ran out of time, or ended with a state of the
    /// machine): at `MAX_NOT_JUDGED` it is failed for `auto` for good.
    pub not_judged: BTreeMap<String, u32>,
    /// The full SHA-256, size and time of every program named above, taken when it was placed.
    pub ids: BTreeMap<String, Id>,
    /// Where the supervisor keeps its files, and the config the service was started with: the launcher
    /// never reads the config file itself (a newer release may have keys it does not know).
    pub state_dir: String,
    pub config: String,
}

#[derive(Debug, PartialEq)]
pub enum Loaded {
    Missing,
    Ok(Current),
    Unreadable(String),
}

impl Current {
    pub fn path(home: &Path) -> PathBuf {
        home.join("current.json")
    }

    fn validate(&self) -> Result<(), String> {
        for name in [&self.current, &self.previous, &self.trying] {
            if !name.is_empty() && !valid_name(name) {
                return Err(format!("invalid version folder {name:?}"));
            }
        }
        Ok(())
    }

    pub fn load(home: &Path) -> Loaded {
        match std::fs::read_to_string(Self::path(home)) {
            Ok(t) => match serde_json::from_str::<Self>(&t) {
                Ok(c) => match c.validate() {
                    Ok(()) => Loaded::Ok(c),
                    Err(e) => Loaded::Unreadable(e),
                },
                Err(e) => Loaded::Unreadable(e.to_string()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Loaded::Missing,
            Err(e) => Loaded::Unreadable(e.to_string()),
        }
    }

    pub fn save(&self, home: &Path) -> Result<(), String> {
        self.validate()?;
        // What is remembered of a program that is gone is dropped with every write.
        let kept = self.pruned(&|n| program(home, n).is_file());
        let text = serde_json::to_vec_pretty(&kept).map_err(|e| e.to_string())?;
        if let Loaded::Unreadable(e) = Self::load(home) {
            return Err(format!("{} cannot be read: {e}", Self::path(home).display()));
        }
        crate::util::write_atomic_keeping(Self::path(home), &text).map_err(|e| format!("write {}: {e}", Self::path(home).display()))
    }

    /// The folder that runs when nothing is being tried.
    pub fn running(&self) -> &str {
        if self.current.is_empty() { HOME } else { &self.current }
    }

    pub fn exhausted(&self) -> bool {
        self.attempts >= MAX_ATTEMPTS
    }

    /// `folder` is to be tried. A person's trial of a folder that was rejected is allowed (it is
    /// taken off the list); a trial already under way, or the program that already runs, is not.
    pub fn begin_trial(&self, folder: &str, now: u64, needs_launcher: u32) -> Result<Current, String> {
        if !self.trying.is_empty() {
            return Err(format!("{} is being tried since {}: wait for the service to judge it", self.trying, crate::util::fmt_iso(self.tried_at)));
        }
        if folder == self.running() {
            return Err(format!("{folder} is the program that runs already"));
        }
        let failed = self.failed.iter().filter(|f| *f != folder).cloned().collect();
        Ok(Current { trying: folder.to_string(), tried_at: now, attempts: 0, needs_launcher, failed, ..self.clone() })
    }

    /// No service to judge a trial (an install made with `--no-task`): the program is simply made current.
    pub fn direct(&self, folder: &str) -> Current {
        let failed = self.failed.iter().filter(|f| *f != folder).cloned().collect();
        Current { current: folder.to_string(), previous: self.running().to_string(), trying: String::new(), attempts: 0, needs_launcher: 0, failed, ..self.clone() }
    }

    /// `setup` put a program of its own in the launcher's place: it is what runs, and what ran is what a rollback goes back to.
    pub fn adopt_home(&self) -> Current {
        if self.running() == HOME {
            return Current { current: String::new(), trying: String::new(), attempts: 0, needs_launcher: 0, ..self.clone() };
        }
        Current { current: String::new(), previous: self.running().to_string(), trying: String::new(), attempts: 0, needs_launcher: 0, ..self.clone() }
    }

    /// The trial was judged good.
    pub fn promote(&self) -> Current {
        if self.trying.is_empty() {
            return self.clone();
        }
        let previous = self.running().to_string();
        let previous = if self.failed.contains(&previous) { String::new() } else { previous };
        let mut timed_out = self.timed_out.clone();
        timed_out.remove(&self.trying);
        let mut not_judged = self.not_judged.clone();
        not_judged.remove(&self.trying);
        Current { current: self.trying.clone(), previous, trying: String::new(), attempts: 0, needs_launcher: 0, timed_out, not_judged, ..self.clone() }
    }

    /// The trial ran out of time without being bad: it is listed apart, and retried after a day.
    pub fn reject_timed_out(&self, now: u64) -> Current {
        let mut c = self.reject();
        if !self.trying.is_empty() {
            c.timed_out.insert(self.trying.clone(), now);
            *c.not_judged.entry(self.trying.clone()).or_insert(0) += 1;
        }
        c
    }

    /// The program that runs keeps crashing: `previous` is tried in its place and the crashing one is
    /// listed as failed. `None` when there is no previous program that is not itself failed.
    pub fn fall_back_to_previous(&self, now: u64) -> Option<Current> {
        let prev = self.previous.clone();
        if prev.is_empty() || prev == self.running() || self.failed.contains(&prev) || !self.trying.is_empty() {
            return None;
        }
        let mut failed = self.failed.clone();
        if !failed.iter().any(|f| f == self.running()) {
            failed.push(self.running().to_string());
        }
        Some(Current { trying: prev, tried_at: now, attempts: 0, needs_launcher: 0, failed, ..self.clone() })
    }

    /// `ids` keeps only the programs this file still names or that exist in `versions\\`.
    pub fn pruned(&self, exists: &dyn Fn(&str) -> bool) -> Current {
        let named = |n: &str| n == self.current || n == self.previous || n == self.trying;
        let mut c = self.clone();
        c.ids.retain(|n, _| named(n) || exists(n));
        c.timed_out.retain(|n, _| n == &c.trying || c.failed.contains(n));
        c.not_judged.retain(|n, _| n == &c.trying || c.failed.contains(n));
        c
    }

    /// Records the identity of the program in `folder`.
    pub fn with_id(&self, folder: &str, id: Id) -> Current {
        let mut c = self.clone();
        c.ids.insert(folder.to_string(), id);
        c
    }

    /// The trial was judged bad.
    pub fn reject(&self) -> Current {
        let mut failed = self.failed.clone();
        if !self.trying.is_empty() && !failed.contains(&self.trying) {
            failed.push(self.trying.clone());
        }
        // Judged now: an older timeout of this version no longer says it may be tried again.
        let mut timed_out = self.timed_out.clone();
        timed_out.remove(&self.trying);
        Current { trying: String::new(), attempts: 0, needs_launcher: 0, failed, timed_out, ..self.clone() }
    }

    pub fn bump(&self) -> Current {
        Current { attempts: self.attempts + 1, ..self.clone() }
    }

    /// The versions that were tried and rejected, for the decision whether `auto` may try one.
    /// The one answer to "does this entry of `failed` keep the automatic update from trying that
    /// version now": a failed one always does; one that timed out (or was not judged) stops doing so
    /// after `RETRY_TIMED_OUT_SECS`.
    pub fn blocks_auto(&self, folder: &str, now: u64) -> bool {
        self.failed.iter().any(|f| f == folder) && (self.not_judged.get(folder).copied().unwrap_or(0) >= MAX_NOT_JUDGED || !self.timed_out.get(folder).is_some_and(|at| now.saturating_sub(*at) >= RETRY_TIMED_OUT_SECS))
    }

    /// May the automatic update install `version` now, as far as what was tried and judged says.
    pub fn auto_may_try(&self, version: &str, now: u64) -> bool {
        !self.failed.iter().any(|f| version_of(f) == Some(version) && self.blocks_auto(f, now))
    }
}

/// `<version>-<first 8 hex of the program's SHA-256>`.
pub fn folder_name(version: &str, sha: &str) -> String {
    format!("{version}-{}", sha.get(..8).unwrap_or(sha).to_ascii_lowercase())
}

/// The longer name, with 16 hex digits: used when a folder of the short name holds another program.
pub fn folder_name_long(version: &str, sha: &str) -> String {
    format!("{version}-{}", sha.get(..16).unwrap_or(sha).to_ascii_lowercase())
}

/// A folder name that is safe to join to a path: `HOME` or `<version>-<8 hex>`. `current.json` is
/// read from disk, so what it names is not trusted.
pub fn valid_name(n: &str) -> bool {
    if n == HOME {
        return true;
    }
    let Some((v, h)) = n.rsplit_once('-') else { return false };
    (h.len() == 8 || h.len() == 16) && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) && Version::parse(v).is_some() && n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

pub fn version_of(n: &str) -> Option<&str> {
    n.rsplit_once('-').map(|(v, _)| v).filter(|_| n != HOME)
}

/// Where the program named `name` is.
pub fn program(home: &Path, name: &str) -> PathBuf {
    if name == HOME { home.join("ci-pool.exe") } else { home.join(VERSIONS).join(name).join("ci-pool.exe") }
}

pub fn staging_dir(home: &Path, pid: u32) -> PathBuf {
    home.join(VERSIONS).join(format!("{STAGING}{pid}"))
}

/// Folders of `versions\` the supervisor's upkeep removes (and `ci-pool clean` lists): what is not
/// `current`, `previous` or being tried, except the newest one more; every version that was
/// rejected; the staging folder of a process that is gone.
pub fn removable(cur: &Current, entries: &[String], alive: &dyn Fn(u32) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    let kept = |n: &str| n == cur.current || n == cur.previous || n == cur.trying;
    let mut rest: Vec<&String> = Vec::new();
    for e in entries {
        if let Some(pid) = e.strip_prefix(STAGING) {
            if pid.parse::<u32>().map_or(true, |p| !alive(p)) {
                out.push(e.clone());
            }
        } else if !valid_name(e) {
            continue;
        } else if kept(e) {
        } else if cur.failed.contains(e) {
            out.push(e.clone());
        } else {
            rest.push(e);
        }
    }
    // One more is kept: the highest version, then the highest name.
    rest.sort_by(|a, b| {
        let key = |n: &String| version_of(n).and_then(Version::parse);
        key(b).cmp(&key(a)).then_with(|| b.cmp(a))
    });
    out.extend(rest.into_iter().skip(1).cloned());
    out
}

/// Warn once if promotion takes this long. Only promotion opens admission.
pub const TRIAL_WARN_SECS: u64 = 900;

#[derive(Debug, PartialEq)]
pub enum Hold {
    /// Not a trial, or already promoted: jobs are admitted.
    No,
    /// On trial: no job is admitted yet (what a waiting job says).
    Hold(String),
    /// Still on trial, with a diagnostic for the supervisor log.
    Overdue(String),
}

/// What the supervisor started as the version `folder` (the launcher says so in `CI_POOL_TRIAL`) does
/// about new jobs. The child remains killable until promotion is visible on disk.
pub fn trial_hold(folder: &str, loaded: &Loaded, elapsed: u64) -> Hold {
    if folder.is_empty() || matches!(loaded, Loaded::Ok(c) if c.current == folder) {
        return Hold::No;
    }
    if elapsed >= TRIAL_WARN_SECS {
        return Hold::Overdue(format!("{folder} is still on trial after {elapsed} s (current.json: {}): jobs wait for promotion", match loaded { Loaded::Ok(c) => c.running().to_string(), Loaded::Missing => "missing".into(), Loaded::Unreadable(e) => format!("unreadable: {e}") }));
    }
    Hold::Hold(format!("this version has been on trial for {elapsed} s; jobs wait for promotion"))
}

/// Why `setup` does not run now: the service is trying a version, and replacing the program under
/// it would be judged as that version's failure.
pub fn setup_blocked(loaded: &Loaded) -> Option<String> {
    match loaded {
        Loaded::Ok(c) if !c.trying.is_empty() => Some(format!("the service is trying {} (`ci-pool update --wait` follows it): run setup when it has been judged", c.trying)),
        Loaded::Unreadable(e) => Some(format!("cannot check for a trial: current.json: {e}")),
        _ => None,
    }
}

/// What `ci-pool`, `doctor` and `update --wait` say while the old supervisor finishes the jobs it has
/// before a version is tried: the old one drains for as long as its jobs run (no cap), the version
/// to try admits no job, so ending it never ends one.
pub fn handover_text(version: &str, jobs: u32) -> String {
    format!("version {version} waits for {jobs} job(s) of the old one to end; `ci-pool update --wait` follows it (--stop-jobs only applies when an update starts)")
}

/// One thing `doctor` says: (level, what, fix).
pub type Line = (&'static str, String, String);

/// What `doctor` says about the layout. Reads nothing itself: `exists` says whether a folder has
/// its program, `supervisor` whether a supervisor holds the lock.
pub fn verdicts(loaded: &Loaded, exists: &dyn Fn(&str) -> bool, supervisor: bool, now: u64, last_line: &str) -> Vec<Line> {
    let mut v = Vec::new();
    let cur = match loaded {
        Loaded::Missing => return v,
        Loaded::Unreadable(e) => {
            v.push(("FAIL", format!("current.json cannot be read ({e}): the launcher runs the program beside it, not the version that was installed"), "remove current.json and run `ci-pool update` (the folders under versions\\ are kept)".into()));
            return v;
        }
        Loaded::Ok(c) => c,
    };
    for (what, name) in [("current", cur.current.as_str()), ("previous", cur.previous.as_str())] {
        if !name.is_empty() && name != HOME && (!valid_name(name) || !exists(name)) {
            let (level, fix) = if what == "current" { ("FAIL", "the launcher runs the program beside it instead; `ci-pool update` installs the newest release again") } else { ("WARN", "`ci-pool update --rollback` has nothing to go back to") };
            v.push((level, format!("current.json names {what} program {name}, which is not in versions\\"), fix.into()));
        }
    }
    if !cur.trying.is_empty() && !supervisor && now.saturating_sub(cur.tried_at) > TRIAL_STUCK_SECS {
        v.push(("FAIL", format!("{} was handed to the service {} minutes ago and no launcher is running to try it", cur.trying, now.saturating_sub(cur.tried_at) / 60), "start the service (`schtasks /Run /TN ci-pool`); it tries the version when it starts".into()));
    }
    if !cur.failed.is_empty() {
        let last = if last_line.is_empty() { String::new() } else { format!(" (last: {last_line})") };
        v.push(("WARN", format!("versions tried and rejected: {}{last}", cur.failed.join(", ")), "`ci-pool update` (a person's update may try one again); the automatic update does not".into()));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cur(c: &str, p: &str, t: &str) -> Current {
        Current { current: c.into(), previous: p.into(), trying: t.into(), ..Default::default() }
    }

    const A: &str = "0.1.0-aaaaaaaa";
    const B: &str = "0.2.0-bbbbbbbb";
    const C: &str = "0.3.0-cccccccc";

    #[test]
    fn the_handover_sentence_names_the_version_the_jobs_and_the_way_to_cut_it_short() {
        let t = handover_text("0.2.0", 3);
        assert!(t.contains("version 0.2.0 waits for 3 job(s) of the old one to end") && t.contains("--stop-jobs"), "{t}");
        assert!(!t.contains("being tried"));
    }

    #[test]
    fn what_current_json_remembers_of_programs_that_are_gone_is_dropped_when_it_is_written() {
        let home = std::env::temp_dir().join(format!("ci-pool-update-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (keep, gone, named) = ("0.2.0-bbbbbbbb", "0.1.0-aaaaaaaa", "0.3.0-cccccccc");
        std::fs::create_dir_all(home.join(VERSIONS).join(keep)).unwrap();
        crate::util::write_atomic(program(&home, keep), b"x").unwrap();
        let id = Id { sha: "s".into(), size: 1, mtime: 2 };
        let mut c = Current { current: named.into(), ..Default::default() };
        for n in [keep, gone, named] {
            c.ids.insert(n.to_string(), id.clone());
        }
        c.save(&home).unwrap();
        let Loaded::Ok(back) = Current::load(&home) else { panic!("unreadable") };
        assert_eq!(back.ids.keys().map(String::as_str).collect::<Vec<_>>(), vec![keep, named], "the one that is gone is dropped, the one current.json names is kept");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_version_on_trial_admits_no_job_until_current_json_names_it_even_after_timeout() {
        let on = |c: &str| Loaded::Ok(Current { current: c.into(), trying: "0.2.0-bbbbbbbb".into(), ..Default::default() });
        let b = "0.2.0-bbbbbbbb";
        assert!(matches!(trial_hold(b, &on("0.1.0-aaaaaaaa"), 30), Hold::Hold(m) if m.contains("30 s")));
        assert_eq!(trial_hold(b, &on(b), 30), Hold::No, "promoted");
        assert_eq!(trial_hold("", &on("0.1.0-aaaaaaaa"), 30), Hold::No, "not a trial");
        assert!(matches!(trial_hold(b, &on("0.1.0-aaaaaaaa"), TRIAL_WARN_SECS), Hold::Overdue(m) if m.contains("jobs wait")));
        assert!(matches!(trial_hold(b, &Loaded::Missing, 10), Hold::Hold(_)), "no current.json: held, not admitted blindly");
        assert!(matches!(trial_hold(b, &Loaded::Unreadable("x".into()), TRIAL_WARN_SECS + 1), Hold::Overdue(m) if m.contains("unreadable")));
    }

    #[test]
    fn a_new_trial_records_ids_and_a_crashing_version_falls_back_to_a_previous_that_is_not_failed() {
        let c = Current { current: B.into(), previous: A.into(), ..Default::default() };
        let t = c.fall_back_to_previous(77).unwrap();
        assert_eq!((t.trying.as_str(), t.current.as_str(), t.failed.clone()), (A, B, vec![B.to_string()]));
        // A previous that failed before, none, or a trial already under way: nothing to fall back to.
        assert!(Current { failed: vec![A.into()], ..c.clone() }.fall_back_to_previous(1).is_none());
        assert!(Current { previous: String::new(), ..c.clone() }.fall_back_to_previous(1).is_none());
        assert!(Current { trying: "x".into(), ..c.clone() }.fall_back_to_previous(1).is_none());
        // Once that trial is good the bad version is not what a rollback goes back to.
        assert_eq!(t.promote().previous, "");
        // A timeout is kept apart and is tried again after a day.
        let to = Current { current: A.into(), trying: B.into(), ..Default::default() }.reject_timed_out(500);
        assert!(!to.auto_may_try("0.2.0", 500 + RETRY_TIMED_OUT_SECS - 1));
        assert!(to.auto_may_try("0.2.0", 500 + RETRY_TIMED_OUT_SECS));
        assert!(valid_name("0.2.0-bbbbbbbbcccccccc") && !valid_name("0.2.0-bbbbbbbbc"), "the longer name has 16 hex digits");
    }

    #[test]
    fn names_are_checked_before_they_are_joined_to_a_path() {
        assert!(valid_name(HOME) && valid_name(A) && valid_name("1.2.3-rc.1-0123abcd"));
        for bad in ["", "..", "..\\x-aaaaaaaa", "0.1.0", "0.1.0-AAAAAAAA", "0.1.0-aaaaaaa", "0.1.0-aaaaaaaa\\x", "0.1.0/..-aaaaaaaa", "x-aaaaaaaa", "C:-aaaaaaaa"] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert_eq!(folder_name("0.2.0", "BBBBBBBB99"), B);
        assert_eq!(version_of(B), Some("0.2.0"));
        assert_eq!(version_of("1.2.3-rc.1-0123abcd"), Some("1.2.3-rc.1"));
        assert_eq!(version_of(HOME), None);
    }

    #[test]
    fn a_trial_is_begun_judged_and_promoted_or_rejected() {
        let c = cur(A, "", "");
        let t = c.begin_trial(B, 100, 0).unwrap();
        assert_eq!((t.running(), t.trying.as_str(), t.tried_at), (A, B, 100));
        let good = t.promote();
        assert_eq!((good.current.as_str(), good.previous.as_str(), good.trying.as_str()), (B, A, ""));
        let bad = t.reject();
        assert_eq!((bad.current.as_str(), bad.trying.as_str(), bad.failed.clone()), (A, "", vec![B.to_string()]));
        assert!(!bad.auto_may_try("0.2.0", 0));
        // A person may try it again: it leaves the list.
        assert!(bad.begin_trial(B, 200, 0).unwrap().failed.is_empty());
        // One trial at a time; the running program is not tried.
        assert!(t.begin_trial(C, 150, 0).unwrap_err().contains("is being tried"));
        assert!(c.begin_trial(A, 1, 0).is_err());
        // A fresh install has no current: the launcher itself is what runs, and what the first update goes back to.
        let first = Current::default().begin_trial(A, 1, 0).unwrap().promote();
        assert_eq!((first.current.as_str(), first.previous.as_str()), (A, HOME));
        assert_eq!(Current::default().direct(A).previous, HOME);
    }

    #[test]
    fn a_trial_that_keeps_ending_the_launcher_is_rejected_after_three_starts() {
        let mut c = cur(A, "", B);
        for _ in 0..MAX_ATTEMPTS {
            assert!(!c.exhausted());
            c = c.bump();
        }
        assert!(c.exhausted());
    }

    #[test]
    fn current_json_written_by_a_newer_program_is_read_by_an_older_one() {
        // What the first launcher reads: only `current`. Newer fields are ignored, and its own are all optional.
        #[derive(Deserialize)]
        struct First {
            current: String,
        }
        let newer = r#"{"current":"0.2.0-bbbbbbbb","previous":"x","trying":"","a_field_of_launcher_9":[1,2]}"#;
        assert_eq!(serde_json::from_str::<First>(newer).unwrap().current, B);
        let c: Current = serde_json::from_str(newer).unwrap();
        assert_eq!((c.current.as_str(), c.attempts), (B, 0));
    }

    #[test]
    fn upkeep_keeps_current_previous_the_one_being_tried_and_one_more() {
        let entries: Vec<String> = [A, B, C, "0.0.9-99999999", "0.0.8-88888888", ".staging-4242", ".staging-7"].iter().map(|s| s.to_string()).collect();
        let alive = |p: u32| p == 7;
        let gone = removable(&cur(B, A, ""), &entries, &alive);
        // C is the newest of the rest and stays; the two oldest and the dead staging folder go.
        let mut g = gone.clone();
        g.sort();
        assert_eq!(g, vec![".staging-4242", "0.0.8-88888888", "0.0.9-99999999"]);
        // Rejected versions go even when they are the newest; what runs or is tried never goes.
        let mut c = cur(B, A, C);
        c.failed = vec![C.to_string(), "0.0.9-99999999".to_string()];
        assert_eq!(removable(&c, &entries, &alive).iter().filter(|n| *n == C).count(), 0);
        assert!(removable(&c, &entries, &alive).contains(&"0.0.9-99999999".to_string()));
        // Names that are not ours are never removed.
        assert!(removable(&cur(B, A, ""), &["notes".to_string(), "..".to_string()], &alive).is_empty());
    }

    #[test]
    fn setup_waits_for_a_trial_to_be_judged() {
        assert!(setup_blocked(&Loaded::Ok(cur(A, "", B))).unwrap().contains(B));
        assert_eq!(setup_blocked(&Loaded::Ok(cur(A, "", ""))), None);
        assert_eq!(setup_blocked(&Loaded::Missing), None);
    }

    #[test]
    fn doctor_says_what_is_wrong_with_the_layout() {
        let exists = |n: &str| n != "0.2.0-bbbbbbbb";
        assert!(verdicts(&Loaded::Missing, &exists, false, 0, "").is_empty());
        assert!(verdicts(&Loaded::Unreadable("eof".into()), &exists, false, 0, "")[0].1.contains("cannot be read"));
        let missing = verdicts(&Loaded::Ok(cur(B, A, "")), &exists, false, 0, "");
        assert!(missing.len() == 1 && missing[0].0 == "FAIL" && missing[0].1.contains("not in versions"));
        let mut stuck = cur(A, "", C);
        stuck.tried_at = 1000;
        assert!(verdicts(&Loaded::Ok(stuck.clone()), &exists, false, 1000 + TRIAL_STUCK_SECS + 60, "")[0].1.contains("no launcher is running"));
        // A supervisor that is draining for the update holds the lock: the trial is simply waiting.
        assert!(verdicts(&Loaded::Ok(stuck), &exists, true, 1_000_000, "").is_empty());
        let mut f = cur(A, "", "");
        f.failed = vec![C.to_string()];
        assert!(verdicts(&Loaded::Ok(f), &exists, true, 0, "exited with code 3")[0].1.contains("exited with code 3"));
    }
}
