//! The slot lock covers admission through listener exit. Only `prepare` can issue a Clean.
//! A bare pre-upgrade marker may describe a move that never happened. The matching receipt
//! is written after cleanup, and an unfinished intent invalidates both pieces of evidence.

use crate::util::write_atomic;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

const NOTE: &str = "domain-fault";
const INTENT: &str = "domain-intent";
const RECEIPT: &str = "domain-clean";
const TRASH: &str = "_work.trash.pending";
pub const REFUSAL: &str = "CIPOOL_REFUSED ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    Private,
    Fork,
}

impl Domain {
    pub fn for_job(public: bool) -> Self {
        if public { Self::Fork } else { Self::Private }
    }

    fn marker(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Fork => "public",
        }
    }
}

#[derive(Debug)]
pub enum State {
    Private,
    Fork,
    Unknown(String),
}

impl State {
    pub fn matches(&self, want: Domain) -> bool {
        matches!((self, want), (Self::Private, Domain::Private) | (Self::Fork, Domain::Fork))
    }
}

#[derive(Clone, Copy)]
pub enum Job<'a> {
    #[cfg(any(unix, test))]
    Shared(&'a str, Domain),
    #[cfg(unix)]
    Outside(&'a str, u32),
    #[cfg(windows)]
    Windows(&'a str, Domain),
}

impl Job<'_> {
    fn domain(self) -> Domain {
        match self {
            #[cfg(any(unix, test))]
            Self::Shared(_, d) => d,
            #[cfg(unix)]
            Self::Outside(..) => Domain::Fork,
            #[cfg(windows)]
            Self::Windows(_, d) => d,
        }
    }

    fn receipt(self) -> String {
        match self {
            #[cfg(any(unix, test))]
            Self::Shared(_, d) => format!("shared {}", d.marker()),
            #[cfg(unix)]
            Self::Outside(repo, uid) => format!("outside {uid} {repo}"),
            #[cfg(windows)]
            Self::Windows(repo, d) => format!("windows {} {repo}", d.marker()),
        }
    }
}

#[derive(Debug)]
pub struct Clean {
    runner: PathBuf,
    domain: Domain,
}

impl Clean {
    pub fn runner(&self) -> &Path {
        &self.runner
    }

    pub fn spawn(&self, cmd: &mut Command) -> Result<Child, String> {
        cmd.current_dir(&self.runner).spawn().map_err(|e| format!("start {} runner: {e}", self.domain.marker()))
    }
}

fn at<T>(p: &Path, result: io::Result<T>) -> Result<T, String> {
    result.map_err(|e| format!("{}: {e}", p.display()))
}

fn entry(p: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        result => at(p, result).map(Some),
    }
}

fn linked(m: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        m.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(unix)]
    m.is_symlink()
}

fn directory(p: &Path) -> Result<bool, String> {
    match entry(p)? {
        None => Ok(false),
        Some(m) if m.is_dir() && !linked(&m) => Ok(true),
        Some(_) => Err(format!("{}: expected a directory, found a file or link", p.display())),
    }
}

/// Never take a lock or write a marker through a redirected slot.
pub fn slot_dir(p: &Path) -> Result<(), String> {
    if !directory(p)? {
        at(p, fs::create_dir_all(p))?;
    }
    Ok(())
}

fn text(p: &Path) -> Result<Option<String>, String> {
    match entry(p)? {
        None => Ok(None),
        Some(m) if m.is_file() && !linked(&m) => at(p, fs::read_to_string(p)).map(Some),
        Some(_) => Err(format!("{}: expected a regular file", p.display())),
    }
}

/// Also used for affinity, but always read again with the slot held before admission.
pub fn read(slot: &Path, job: Job<'_>) -> State {
    let inspect = || {
        directory(slot)?;
        for name in [INTENT, NOTE] {
            if entry(&slot.join(name))?.is_some() {
                return Err(format!("{name} records an unfinished cleanup"));
            }
        }
        let runner = slot.join("runner");
        directory(&runner)?;
        for name in ["_work", "_keep", "_diag"] {
            directory(&runner.join(name))?;
        }
        let marker = text(&slot.join("domain"))?;
        let receipt = text(&slot.join(RECEIPT))?;
        // Only the original Linux pool had private slots before markers existed.
        #[cfg(any(unix, test))]
        if marker.is_none() && receipt.is_none() && matches!(job, Job::Shared(..)) {
            return Ok(State::Private);
        }
        let domain = match marker.as_deref() {
            Some("private") => Domain::Private,
            Some("public") => Domain::Fork,
            _ => return Err("missing, empty or invalid domain marker".into()),
        };
        let previous = match job {
            #[cfg(any(unix, test))]
            Job::Shared(repo, _) => Job::Shared(repo, domain),
            #[cfg(unix)]
            Job::Outside(repo, uid) => {
                for name in ["cache", "cache.pr"] {
                    directory(&slot.join(name))?;
                }
                if domain != Domain::Fork || text(&slot.join("repo"))?.as_deref() != Some(repo) || text(&slot.join("uid"))? != Some(uid.to_string()) {
                    return Err("outside repository or user changed".into());
                }
                job
            }
            #[cfg(windows)]
            Job::Windows(repo, _) => {
                directory(&slot.join("target"))?;
                Job::Windows(repo, domain)
            }
        };
        if receipt != Some(previous.receipt()) {
            return Err("unverified domain marker".into());
        }
        Ok(match domain { Domain::Private => State::Private, Domain::Fork => State::Fork })
    };
    inspect().unwrap_or_else(State::Unknown)
}

pub fn wipe(p: &Path) -> Result<(), String> {
    if directory(p)? {
        at(p, fs::remove_dir_all(p))?;
    }
    Ok(())
}

fn unlink(p: &Path) -> Result<(), String> {
    match fs::remove_file(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => at(p, result),
    }
}

#[cfg(all(test, unix))]
thread_local! {
    static FULL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn put(p: &Path, value: &str) -> Result<(), String> {
    #[cfg(all(test, unix))]
    if FULL.get() {
        return at(p, Err(io::Error::from_raw_os_error(libc::ENOSPC)));
    }
    at(p, write_atomic(p, value.as_bytes()))
}

fn begin(slot: &Path, runner: &Path, job: Job<'_>) -> Result<(), String> {
    let state = read(slot, job);
    if let State::Unknown(why) = &state {
        eprintln!("slot {}: {why}, cleaning before reuse", slot.display());
    }
    put(&slot.join(INTENT), job.domain().marker())?;
    if !directory(runner)? {
        at(runner, fs::create_dir(runner))?;
    }
    if !state.matches(job.domain()) {
        let work = runner.join("_work");
        if directory(&work)? {
            if let Err(e) = fs::rename(&work, runner.join(TRASH)) {
                at(&work, fs::remove_dir_all(&work)).map_err(|remove| format!("cannot move _work (rename: {e}, remove: {remove})"))?;
                eprintln!("slot {}: rename failed ({e}), removed _work instead", slot.display());
            }
        }
        wipe(&runner.join("_keep"))?;
        wipe(&runner.join("_diag"))?;
        match job {
            #[cfg(any(unix, test))]
            Job::Shared(..) => {}
            #[cfg(unix)]
            Job::Outside(..) => {
                let cache = slot.join("cache");
                crate::door::close(&cache)?;
                wipe(&cache)?;
                wipe(&slot.join("cache.pr"))?;
            }
            #[cfg(windows)]
            Job::Windows(..) => wipe(&slot.join("target"))?,
        }
    }
    Ok(())
}

fn finish(slot: &Path, runner: PathBuf, job: Job<'_>) -> Result<Clean, String> {
    for item in at(&runner, fs::read_dir(&runner))? {
        let item = at(&runner, item)?;
        if item.file_name().to_string_lossy().starts_with("_work.trash.") {
            wipe(&item.path())?;
        }
    }
    put(&slot.join("domain"), job.domain().marker())?;
    let work = runner.join("_work");
    if !directory(&work)? {
        at(&work, fs::create_dir(&work))?;
    }
    match job {
        #[cfg(any(unix, test))]
        Job::Shared(repo, _) => put(&slot.join("repo"), repo)?,
        #[cfg(unix)]
        Job::Outside(repo, uid) => {
            put(&slot.join("uid"), &uid.to_string())?;
            put(&slot.join("repo"), repo)?;
        }
        #[cfg(windows)]
        Job::Windows(..) => {}
    }
    put(&slot.join(RECEIPT), &job.receipt())?;
    unlink(&slot.join(INTENT))?;
    unlink(&slot.join(NOTE))?;
    Ok(Clean { runner, domain: job.domain() })
}

pub fn prepare(slot: &Path, job: Job<'_>) -> Result<Clean, String> {
    directory(slot)?;
    let runner = slot.join("runner");
    begin(slot, &runner, job).and_then(|()| finish(slot, runner, job)).map_err(|why| refuse(slot, &why))
}

pub fn refuse(slot: &Path, why: &str) -> String {
    let mut msg = format!("slot refuses the job: {why} | close files in {} and check permissions and free space before retrying", slot.display());
    if let Err(e) = put(&slot.join(NOTE), &msg) {
        msg.push_str(&format!("; cannot write fault note: {e}"));
    }
    println!("{REFUSAL}{}", msg.replace(['\r', '\n'], " "));
    msg
}

// A full volume can prevent both the intent and the refusal from being recorded.
// Doctor must check the slot's own filesystem without writing a probe into it.
#[cfg(unix)]
fn has_space(slot: &Path) -> io::Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(slot.as_os_str().as_bytes())?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(test)]
    if FULL.get() {
        stat.f_bavail = 0;
    }
    Ok(stat.f_bavail > 0 && (stat.f_files == 0 || stat.f_favail > 0))
}

#[cfg(windows)]
fn has_space(slot: &Path) -> io::Result<bool> {
    Ok(crate::util::available_bytes(slot)? > 0)
}

fn problem(slot: &Path) -> Result<Option<String>, String> {
    directory(slot)?;
    match text(&slot.join(NOTE))? {
        Some(note) if note.trim().is_empty() => Err(format!("empty {NOTE}")),
        Some(note) => Ok(Some(note)),
        None if entry(&slot.join(INTENT))?.is_some() => Err(format!("{INTENT}: cleanup has not completed")),
        None if !at(slot, has_space(slot))? => Err("no space to record a slot fault or cleanup intent, free space before retrying".into()),
        None => Ok(None),
    }
}

fn scan(root: &Path, mut inspect: impl FnMut(&Path) -> Result<Option<String>, String>) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let mut visit = || {
        if directory(root)? {
            for item in at(root, fs::read_dir(root))? {
                let slot = at(root, item)?.path();
                match inspect(&slot) {
                    Ok(None) => {}
                    Ok(Some(note)) => out.push((slot, note)),
                    Err(e) => out.push((slot, format!("{e} | check the slot files and permissions"))),
                }
            }
        }
        Ok::<_, String>(())
    };
    if let Err(e) = visit() {
        out.push((root.to_owned(), format!("{e} | check access to the slots directory")));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

pub fn faults(slots: &Path) -> Vec<(PathBuf, String)> {
    scan(slots, problem)
}

#[cfg(windows)]
pub fn windows_faults(root: &Path) -> Vec<(PathBuf, String)> {
    let mut all = Vec::new();
    let errors = scan(root, |repo| {
        all.extend(faults(repo));
        Ok(None)
    });
    all.extend(errors);
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("cipool-{name}-{}-{}", std::process::id(), crate::util::now_ms()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn rotate_workdir(slot: &Path, runner: &Path, public: bool) -> Result<Clean, String> {
        assert_eq!(runner, slot.join("runner"));
        prepare(slot, Job::Shared("o/r", Domain::for_job(public)))
    }

    #[cfg(windows)]
    #[test]
    fn a_held_domain_marker_must_be_repaired_before_the_same_domain_runs() {
        use std::os::windows::fs::OpenOptionsExt;
        let _one = crate::util::HOLDING.lock().unwrap_or_else(|e| e.into_inner());
        let slot = tmp("held-marker");
        let job = Job::Windows("o/r", Domain::Private);
        prepare(&slot, job).unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(slot.join("domain")).unwrap();
        assert!(prepare(&slot, job).is_err());
        assert!(slot.join(NOTE).is_file());
        drop(held);
        prepare(&slot, job).unwrap();
        assert!(!slot.join(NOTE).exists());
        fs::remove_dir_all(slot).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_outside_cache_wipe_preserves_the_owner_until_repair() {
        let slot = tmp("outside-repair");
        let first = Job::Outside("o/a", 1001);
        let second = Job::Outside("o/b", 1001);
        prepare(&slot, first).unwrap();
        fs::create_dir_all(slot.join("runner/_work/old")).unwrap();
        fs::write(slot.join("cache"), "cannot be a cache").unwrap();
        assert!(prepare(&slot, second).is_err());
        assert_eq!(fs::read_to_string(slot.join("repo")).unwrap(), "o/a");
        assert!(slot.join(INTENT).is_file() && slot.join(NOTE).is_file());
        fs::remove_file(slot.join("cache")).unwrap();
        prepare(&slot, second).unwrap();
        assert_eq!(fs::read_to_string(slot.join("repo")).unwrap(), "o/b");
        assert!(!slot.join("runner/_work/old").exists());
        assert!(!slot.join(INTENT).exists() && !slot.join(NOTE).exists());
        fs::remove_dir_all(slot).unwrap();
    }

    #[test]
    fn an_old_matching_public_marker_cannot_certify_private_files() {
        let slot = tmp("upgrade");
        let runner = slot.join("runner");
        fs::create_dir_all(runner.join("_work/private")).unwrap();
        fs::write(slot.join("domain"), "public").unwrap();
        rotate_workdir(&slot, &runner, true).unwrap();
        assert!(!runner.join("_work/private").exists());
        fs::remove_dir_all(slot).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_domain_link_is_not_a_legacy_private_slot() {
        let slot = tmp("link-marker");
        let runner = slot.join("runner");
        fs::create_dir_all(runner.join("_work/public")).unwrap();
        std::os::unix::fs::symlink("missing", slot.join("domain")).unwrap();
        rotate_workdir(&slot, &runner, false).unwrap();
        assert!(!runner.join("_work/public").exists());
        fs::remove_dir_all(slot).unwrap();
    }

    #[test]
    fn a_warm_slot_with_a_file_for_work_refuses_and_reports_it() {
        let slot = tmp("warm-file");
        let runner = slot.join("runner");
        fs::create_dir_all(&runner).unwrap();
        rotate_workdir(&slot, &runner, false).unwrap();
        fs::remove_dir(runner.join("_work")).unwrap();
        fs::write(runner.join("_work"), "wrong shape").unwrap();
        assert!(rotate_workdir(&slot, &runner, false).is_err());
        assert!(fs::read_to_string(slot.join(NOTE)).unwrap().contains("_work"));
        fs::remove_dir_all(slot).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_work_link_never_hands_the_job_another_tree() {
        let slot = tmp("work-link");
        let runner = slot.join("runner");
        fs::create_dir_all(&runner).unwrap();
        rotate_workdir(&slot, &runner, false).unwrap();
        fs::remove_dir(runner.join("_work")).unwrap();
        std::os::unix::fs::symlink("../other", runner.join("_work")).unwrap();
        assert!(rotate_workdir(&slot, &runner, false).is_err());
        fs::create_dir_all(slot.join("other/private")).unwrap();
        assert!(rotate_workdir(&slot, &runner, true).is_err());
        assert!(slot.join("other/private").is_dir());
        fs::remove_dir_all(slot).unwrap();
    }

    #[test]
    fn a_switch_leaves_no_old_checkout_in_the_runner_view() {
        let slot = tmp("view");
        let runner = slot.join("runner");
        fs::create_dir_all(runner.join("_work/private")).unwrap();
        fs::create_dir_all(runner.join("_work.trash.17/older")).unwrap();
        rotate_workdir(&slot, &runner, true).unwrap();
        for entry in fs::read_dir(&runner).unwrap() {
            let p = entry.unwrap().path();
            assert!(!p.join("private").exists() && !p.join("older").exists(), "{}", p.display());
        }
        fs::remove_dir_all(slot).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_full_slot_filesystem_cannot_hide_both_failed_writes() {
        let slots = tmp("full");
        let slot = slots.join("0");
        fs::create_dir(&slot).unwrap();
        fs::write(slot.join("fill"), [0; 4096]).unwrap();
        // On a one-page tmpfs the writes fail in the kernel. Elsewhere simulate
        // that same limit on this test thread without filling a shared volume.
        FULL.set(has_space(&slot).unwrap());
        let why = prepare(&slot, Job::Shared("o/r", Domain::Fork)).unwrap_err();
        let enospc = io::Error::from_raw_os_error(libc::ENOSPC).to_string();
        assert!(why.contains(INTENT) && why.contains(NOTE) && why.matches(&enospc).count() == 2, "{why}");
        assert!(!slot.join(INTENT).try_exists().unwrap() && !slot.join(NOTE).try_exists().unwrap());
        let found = faults(&slots);
        FULL.set(false);
        assert!(found.iter().any(|(dir, note)| dir == &slot && note.contains("space")), "guest would print PASS: {found:?}");
        fs::remove_file(slot.join("fill")).unwrap();
        assert!(faults(&slots).is_empty());
        fs::remove_dir_all(slots).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn failed_parked_state_or_diagnostic_cleanup_blocks_publication() {
        // Linux capabilities belong to the calling thread. Drop them only on
        // this short-lived thread so even root exercises the real permission error.
        std::thread::spawn(check_cleanup_without_privileges).join().unwrap();
    }

    #[cfg(unix)]
    fn check_cleanup_without_privileges() {
        #[cfg(target_os = "linux")]
        {
            // Linux capability ABI v3, current thread, two empty sets of
            // (effective, permitted, inheritable) bits.
            let header = [0x20080522u32, 0];
            let data = [0u32; 6];
            let rc = unsafe { libc::syscall(libc::SYS_capset, header.as_ptr(), data.as_ptr()) };
            assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        }
        use std::os::unix::fs::PermissionsExt;
        for name in ["_keep", "_diag"] {
            let slot = tmp(name);
            let runner = slot.join("runner");
            let kept = runner.join(name);
            fs::create_dir_all(kept.join("r/r/node_modules")).unwrap();
            fs::create_dir_all(runner.join("_work/r")).unwrap();
            rotate_workdir(&slot, &runner, false).unwrap();
            fs::set_permissions(&kept, fs::Permissions::from_mode(0o500)).unwrap();
            let switch = rotate_workdir(&slot, &runner, true);
            fs::set_permissions(&kept, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(switch.is_err(), "{name} survived");
            assert_eq!(fs::read_to_string(slot.join("domain")).unwrap(), "private");
            assert!(fs::read_to_string(slot.join(NOTE)).unwrap().contains(name));
            rotate_workdir(&slot, &runner, true).unwrap();
            assert!(!kept.exists());
            fs::remove_dir_all(slot).unwrap();
        }
    }

    #[test]
    fn an_interrupted_switch_cannot_reuse_the_published_domain() {
        let slot = tmp("intent");
        let runner = slot.join("runner");
        fs::create_dir_all(&runner).unwrap();
        rotate_workdir(&slot, &runner, true).unwrap();
        fs::create_dir_all(runner.join("_work/stale")).unwrap();
        fs::write(slot.join("domain-intent"), "public").unwrap();
        fs::write(slot.join(NOTE), "interrupted | retry").unwrap();
        rotate_workdir(&slot, &runner, true).unwrap();
        assert!(!runner.join("_work/stale").exists());
        assert!(!slot.join("domain-intent").exists() && !slot.join(NOTE).exists());
        fs::remove_dir_all(slot).unwrap();
    }

    #[test]
    fn intent_alone_forces_cleanup_before_reuse_and_is_visible_to_doctor() {
        let slots = tmp("only-intent");
        let slot = slots.join("0");
        fs::create_dir_all(&slot).unwrap();
        let job = Job::Shared("o/r", Domain::Private);
        let clean = prepare(&slot, job).unwrap();
        fs::create_dir_all(clean.runner().join("_work/stale")).unwrap();
        fs::write(slot.join(INTENT), "public").unwrap();
        assert!(faults(&slots).iter().any(|(dir, note)| dir == &slot && note.contains(INTENT)));
        let retry = prepare(&slot, job).unwrap();
        assert!(!retry.runner().join("_work/stale").exists());
        assert!(faults(&slots).is_empty());
        fs::remove_dir_all(slots).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_held_windows_checkout_refuses_the_switch_until_the_old_tree_is_gone() {
        use std::os::windows::fs::OpenOptionsExt;
        let slots = tmp("held-work");
        let slot = slots.join("o_r/0");
        fs::create_dir_all(&slot).unwrap();
        let private = Job::Windows("o/r", Domain::Private);
        let public = Job::Windows("o/r", Domain::Fork);
        let clean = prepare(&slot, private).unwrap();
        let file = clean.runner().join("_work/private");
        fs::write(&file, "old contents").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
        let err = prepare(&slot, public).unwrap_err();
        assert!(err.contains("_work"), "{err}");
        assert!(windows_faults(&slots).iter().any(|(p, note)| p == &slot && note == &err));
        assert!(prepare(&slot, private).is_err(), "no job can reuse a half-cleaned slot");
        drop(held);
        let repaired = prepare(&slot, public).unwrap();
        assert!(!repaired.runner().join(TRASH).exists() && !file.exists());
        assert!(windows_faults(&slots).is_empty());
        fs::remove_dir_all(slots).unwrap();
    }

    #[test]
    fn a_same_domain_repair_clears_the_fault_only_after_cleaning() {
        let slot = tmp("repair");
        let runner = slot.join("runner");
        fs::create_dir_all(&runner).unwrap();
        rotate_workdir(&slot, &runner, false).unwrap();
        fs::create_dir_all(runner.join("_work/stale")).unwrap();
        fs::write(slot.join(NOTE), "marker replacement failed | fix permissions").unwrap();
        rotate_workdir(&slot, &runner, false).unwrap();
        assert!(!slot.join(NOTE).exists());
        assert!(!runner.join("_work/stale").exists());
        fs::remove_dir_all(slot).unwrap();
    }

    #[test]
    fn unreadable_faults_and_scan_errors_never_give_a_clean_report() {
        let slots = tmp("scan");
        let slot = slots.join("0");
        fs::create_dir_all(slot.join("domain")).unwrap();
        fs::create_dir_all(slot.join(NOTE)).unwrap();
        let err = rotate_workdir(&slot, &slot.join("runner"), true).unwrap_err();
        assert!(err.contains(NOTE), "{err}");
        assert!(faults(&slots).iter().any(|(p, msg)| p == &slot && msg.contains(NOTE)));
        fs::write(slots.join("file"), "x").unwrap();
        assert!(!faults(&slots.join("file")).is_empty());
        fs::remove_dir_all(slots).unwrap();
    }

    #[test]
    fn workdir_moves_aside_when_trust_domain_changes() {
        let slot = tmp("rotate");
        let rdir = slot.join("runner");
        fs::create_dir_all(rdir.join("_work/repo")).unwrap();
        fs::create_dir_all(rdir.join("_diag")).unwrap();
        rotate_workdir(&slot, &rdir, false).unwrap();
        assert!(rdir.join("_work/repo").exists());
        assert_eq!(fs::read_to_string(slot.join("domain")).unwrap(), "private");
        let job = Job::Shared("o/r", Domain::Fork);
        begin(&slot, &rdir, job).unwrap();
        assert!(slot.join(INTENT).is_file());
        assert!(!rdir.join("_work").exists());
        assert!(!rdir.join("_diag").exists());
        let trash: Vec<_> = fs::read_dir(&rdir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("_work.trash.")).collect();
        assert_eq!(trash.len(), 1);
        assert!(trash[0].path().join("repo").exists());
        finish(&slot, rdir.clone(), job).unwrap();
        assert!(!trash[0].path().exists());
        assert_eq!(fs::read_to_string(slot.join("domain")).unwrap(), "public");
        fs::create_dir_all(rdir.join("_work/again")).unwrap();
        rotate_workdir(&slot, &rdir, true).unwrap();
        assert!(rdir.join("_work/again").exists());
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn a_domain_marker_that_is_empty_or_cannot_be_read_is_not_trusted_and_the_workdir_is_wiped() {
        // A kill in the middle of a plain write left an empty marker, which read as `private`: a job of the
        // private domain then went on in the work directory a public one had left.
        let slot = tmp("empty-marker");
        let rdir = slot.join("runner");
        fs::create_dir_all(rdir.join("_work/repo")).unwrap();
        fs::write(slot.join("domain"), "").unwrap();
        let job = Job::Shared("o/r", Domain::Private);
        begin(&slot, &rdir, job).unwrap();
        assert!(!rdir.join("_work").exists(), "unknown is not private");
        finish(&slot, rdir.clone(), job).unwrap();
        assert_eq!(fs::read_to_string(slot.join("domain")).unwrap(), "private");
        // Not text at all, and a marker that is a directory (cannot be read).
        fs::create_dir_all(rdir.join("_work/repo")).unwrap();
        fs::write(slot.join("domain"), [0xff, 0xfe]).unwrap();
        begin(&slot, &rdir, job).unwrap();
        assert!(!rdir.join("_work").exists(), "unreadable text is unknown too");
        finish(&slot, rdir.clone(), job).unwrap();
        fs::create_dir_all(rdir.join("_work/repo")).unwrap();
        fs::remove_file(slot.join("domain")).unwrap();
        fs::create_dir_all(slot.join("domain")).unwrap();
        assert!(rotate_workdir(&slot, &rdir, false).is_err(), "a marker that cannot be written is refused");
        assert!(!rdir.join("_work").exists(), "a marker that cannot be opened is unknown");
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn legacy_slot_without_marker_counts_as_private() {
        let slot = tmp("legacy");
        let rdir = slot.join("runner");
        fs::create_dir_all(rdir.join("_work")).unwrap();
        rotate_workdir(&slot, &rdir, false).unwrap();
        assert!(rdir.join("_work").exists());
        let job = Job::Shared("o/r", Domain::Fork);
        begin(&slot, &rdir, job).unwrap();
        assert!(!rdir.join("_work").exists());
        finish(&slot, rdir.clone(), job).unwrap();
        let _ = fs::remove_dir_all(&slot);
    }

    fn block_all_trash_names(rdir: &Path) {
        fs::create_dir_all(rdir.join(TRASH).join("kept")).unwrap();
    }

    #[test]
    fn a_rename_that_cannot_move_the_workdir_aside_but_can_delete_it_still_runs_the_job() {
        let slot = tmp("rename-delete");
        let rdir = slot.join("runner");
        fs::create_dir_all(rdir.join("_work/repo")).unwrap();
        fs::write(slot.join("domain"), "private").unwrap();
        block_all_trash_names(&rdir);
        let job = Job::Shared("o/r", Domain::Fork);
        begin(&slot, &rdir, job).unwrap();
        assert!(!rdir.join("_work").exists(), "the old work directory was removed, not carried into the new domain");
        assert!(rdir.join(TRASH).join("kept").is_dir());
        finish(&slot, rdir.clone(), job).unwrap();
        assert_eq!(fs::read_to_string(slot.join("domain")).unwrap(), "public");
        assert!(!slot.join(NOTE).exists(), "a recovered move is not a fault");
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn a_rename_that_cannot_move_or_delete_the_workdir_refuses_the_job_and_keeps_the_marker() {
        let slot = tmp("rename-refuse");
        let rdir = slot.join("runner");
        // A file where the work directory belongs: the rename fails (the trash is a directory) and so does the delete.
        fs::create_dir_all(&rdir).unwrap();
        fs::write(rdir.join("_work"), "left here").unwrap();
        fs::write(slot.join("domain"), "private").unwrap();
        block_all_trash_names(&rdir);
        assert!(rotate_workdir(&slot, &rdir, true).is_err(), "the slot refuses the job rather than run it on what the previous domain left");
        assert_eq!(fs::read_to_string(slot.join("domain")).unwrap(), "private", "no job of the new domain may be accepted");
        assert_eq!(fs::read_to_string(rdir.join("_work")).unwrap(), "left here", "the refusal touches nothing");
        let note = fs::read_to_string(slot.join(NOTE)).unwrap();
        assert!(note.contains(" | "), "{note}");
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn a_marker_that_cannot_be_written_or_emptied_refuses_the_job_and_keeps_a_fault_note() {
        let slot = tmp("marker-refuse");
        let rdir = slot.join("runner");
        fs::create_dir_all(rdir.join("_work/repo")).unwrap();
        fs::create_dir_all(slot.join("domain")).unwrap(); // a directory: no write can land
        assert!(rotate_workdir(&slot, &rdir, false).is_err(), "the slot refuses the job rather than run it on a marker it cannot set");
        assert!(slot.join("domain").is_dir(), "the marker was not overwritten");
        assert!(!rdir.join("_work").exists(), "the work directory moved aside before the refusal");
        let note = fs::read_to_string(slot.join(NOTE)).unwrap();
        assert!(note.contains(" | "), "{note}");
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn faults_lists_the_slots_that_keep_a_fault_note() {
        let slots = tmp("faults");
        assert!(faults(&slots).is_empty(), "no slots dir, no faults");
        fs::create_dir_all(slots.join("s1")).unwrap();
        fs::create_dir_all(slots.join("s2")).unwrap();
        assert!(faults(&slots).is_empty());
        write_atomic(&slots.join("s2/domain-fault"), b"the work directory could not be moved | fix it").unwrap();
        write_atomic(&slots.join("s1/domain-fault"), b"earlier | fix it").unwrap();
        let found = faults(&slots);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].0, slots.join("s1"), "slots come in order");
        assert_eq!(found[0].1, "earlier | fix it");
        assert_eq!(found[1].1, "the work directory could not be moved | fix it");
        let _ = fs::remove_dir_all(&slots);
    }
}
