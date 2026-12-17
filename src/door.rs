//! The one path through which a job reaches the caches, and what is behind it.
//!
//! A job whose code is already on a branch of the repository reads and writes the caches
//! themselves. Any other job (a pull request) gets them through an overlay: it reads everything
//! the caches hold, and what it writes lands in a separate directory, so nothing it leaves is
//! used by a build of a branch or of the merge queue. The idea is vmon's rule that only branch
//! and tag jobs write the shared cache (stencil-hq/vibemon docs/src/operate/ci.md, MIT).
//!
//! Which of the two a job is, is known only when it starts. So the slot starts with nothing
//! behind the door; the job-started hook reports the event, and the slot, which is root outside
//! the job's mount view, mounts the right thing and hides the real directories.

use crate::sched::{trust_of, Trust};
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const ASK: &str = ".trust-ask";
const ANSWER: &str = ".trust-ok";
const EMPTY: &str = "/run/ci-pool/empty";
/// The directory of RUNNER_TOOL_CACHE under the caches.
pub const TOOL: &str = "tool";
/// The slot's answer when the job is not of the kind the slot was started for.
/// What the supervisor tells a rerun job's log (the tests it was run again for): one line.
pub const NOTE: &str = "NOTE";
/// What the note file holds when the supervisor said the job has none.
const NONE: &str = "-";
pub const WRONG: &str = "wrong-slot";
/// How long the hook waits for the slot. The slot looks four times a second.
const ANSWER_WAIT: Duration = Duration::from_secs(20);

pub struct Door {
    /// What the job sees, e.g. /ci/c.
    pub path: PathBuf,
    /// The caches themselves (of this visibility).
    main: PathBuf,
    /// Their top directory, the top directory of everything pull requests wrote, and for a job
    /// from outside the repository everything that belongs to other jobs.
    hide: Vec<PathBuf>,
    merged: PathBuf,
    /// Build directories of pull requests: a build tree is rewritten in place, which an overlay
    /// over a directory that other jobs change does not promise to show correctly.
    pub pr_target: PathBuf,
    empty: PathBuf,
    /// Held shared while the slot lives: the overlay is mounted again only when no slot uses it.
    _lock: File,
}

fn q(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

/// What runs inside the job's mount view once its event is known.
pub fn switch_script(t: Trust, d: &Door) -> String {
    let mut s = String::from("set -e\n");
    match t {
        Trust::Main => s.push_str(&format!("mount --bind {} {}\n", q(&d.main), q(&d.path))),
        Trust::Pr => {
            s.push_str(&format!("mount --bind {} {}\n", q(&d.merged), q(&d.path)));
            s.push_str(&format!("if [ -d {t} ]; then mount --bind {} {t}; fi\n", q(&d.pr_target), t = q(&d.path.join("target"))));
        }
    }
    for h in &d.hide {
        s.push_str(&format!("if [ -d {h} ]; then mount --bind {} {h}; fi\n", q(&d.empty), h = q(h)));
    }
    s
}

fn mounted(at: &Path) -> bool {
    let at = at.display().to_string();
    fs::read_to_string("/proc/self/mountinfo").unwrap_or_default().lines().any(|l| l.split(' ').nth(4) == Some(at.as_str()))
}

fn run(cmd: &mut Command) -> Result<(), String> {
    let out = cmd.output().map_err(|e| format!("{cmd:?}: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("{cmd:?}: {}", String::from_utf8_lossy(&out.stderr).trim())) }
}

fn flock(f: &File, how: libc::c_int) -> bool {
    // SAFETY: the descriptor is open for the whole call.
    unsafe { libc::flock(f.as_raw_fd(), how) == 0 }
}

/// Prepares the door for one slot. `base` is the configured cache directory, `main` the caches
/// of this job's visibility (`base` or `base/public`), `job_root` where the job sees its runner.
pub fn open(base: &Path, main: &Path, job_root: &Path, own: &dyn Fn(&Path), also_hide: &[PathBuf]) -> Result<Door, String> {
    let pr_base = PathBuf::from(format!("{}.pr", base.display()));
    let pr = match main.strip_prefix(base) {
        Ok(rel) if !rel.as_os_str().is_empty() => pr_base.join(rel),
        _ => pr_base.clone(),
    };
    // The empty directory shown in place of each hidden one lies under none of them.
    let (upper, work, merged, pr_target, empty) = (pr.join("upper"), pr.join("work"), pr.join("merged"), pr.join("target"), PathBuf::from(EMPTY));
    let path = job_root.with_file_name("c");
    for d in [&upper, &work, &merged, &pr_target, &empty, &path] {
        fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    // The runner makes its tool directory when a job arrives, before the hook has said what
    // the job is (measured on a real job: "Access to the path '/ci/c/tool' is denied", and the
    // job failed in three seconds). So the directory is there from the start, empty and not
    // writable; the caches cover it once they are attached.
    fs::create_dir_all(path.join(TOOL)).map_err(|e| format!("{}: {e}", path.display()))?;
    own(&upper);
    own(&pr_target);
    let lock = OpenOptions::new().create(true).truncate(false).write(true).open(pr.join("lock")).map_err(|e| format!("{}: {e}", pr.display()))?;
    if flock(&lock, libc::LOCK_EX | libc::LOCK_NB) {
        // No slot uses the overlay: mount it again, so it holds nothing remembered about a
        // lower directory that jobs have changed since.
        if mounted(&merged) {
            run(crate::prog::other("/usr/bin/umount").arg(&merged))?;
        }
        let opts = format!("lowerdir={},upperdir={},workdir={}", main.display(), upper.display(), work.display());
        run(crate::prog::other("/usr/bin/mount").args(["-t", "overlay", "overlay", "-o", &opts]).arg(&merged)).map_err(|e| format!("{e} | the kernel needs overlayfs (modprobe overlay), and the cache path must not contain , or :"))?;
    }
    if !flock(&lock, libc::LOCK_SH) || !mounted(&merged) {
        return Err(format!("the pull request view of the caches is not mounted at {}", merged.display()));
    }
    let mut hide = vec![base.to_path_buf(), pr_base];
    hide.extend(also_hide.iter().cloned());
    Ok(Door { path, main: main.to_path_buf(), hide, merged, pr_target, empty, _lock: lock })
}

/// Every overlay mounted for the pull requests of the caches at `base`.
pub fn mounts_of(base: &Path) -> Result<Vec<PathBuf>, String> {
    let under = format!("{}.pr/", base.display());
    let info = fs::read_to_string("/proc/self/mountinfo").map_err(|e| format!("read mounted overlays: {e}"))?;
    Ok(info.lines().filter_map(|l| l.split(' ').nth(4)).filter(|at| at.starts_with(&under)).map(PathBuf::from).collect())
}

/// Unmounts them, so the directories can be removed. The caller holds the slot or knows no job
/// runs.
pub fn close(base: &Path) -> Result<(), String> {
    for m in mounts_of(base)? {
        run(crate::prog::other("/usr/bin/umount").arg(&m))?;
    }
    Ok(())
}

/// What the last job in this runner directory was given, from the answer it left; a pull
/// request's view when there is none.
pub fn last_trust(rdir: &Path) -> Trust {
    match fs::read_to_string(rdir.join(ANSWER)).as_deref() {
        Ok("main") => Trust::Main,
        _ => Trust::Pr,
    }
}

/// Attaches the caches in the mount view of process `pid`, without a question from a hook: for
/// a person who enters the slot after a job.
pub fn attach(d: &Door, pid: u32, t: Trust) -> Result<(), String> {
    run(crate::prog::other("/usr/bin/nsenter").args(["-t", &pid.to_string(), "-m", "--", "/bin/sh", "-c", &switch_script(t, d)]))
}

/// Removes what an earlier job left of the question and its answer.
pub fn reset(rdir: &Path) {
    let _ = fs::remove_file(rdir.join(ASK));
    let _ = fs::remove_file(rdir.join(ANSWER));
    let _ = fs::remove_file(rdir.join(NOTE));
}

/// Called by the slot on every pass until it returns true: answers the hook's question once.
/// Only the first question counts. The hook runs before any step of the job, so the job's own
/// code cannot ask first.
///
/// The question is the event and, on a second line, `outside` when the job is code from
/// outside the repository. Returns `Some(false)` when the job is not of the kind this slot was
/// started for: then nothing is attached, and the hook stops the runner.
pub fn answer(d: &Door, rdir: &Path, runner_pid: u32, slot_outside: bool) -> Option<bool> {
    let text = fs::read_to_string(rdir.join(ASK)).ok()?;
    // The hook writes the file in one call, but a read can still fall between create and write.
    if !text.ends_with('\n') {
        return None;
    }
    let mut lines = text.lines();
    let (event, job_outside) = (lines.next().unwrap_or(""), lines.next() == Some("outside"));
    if job_outside != slot_outside {
        let _ = fs::write(rdir.join(ANSWER), WRONG);
        return Some(false);
    }
    let t = trust_of(event.trim());
    let done = attach(d, runner_pid, t);
    let text = match (&done, t) {
        (Ok(()), Trust::Main) => "main".to_string(),
        (Ok(()), Trust::Pr) => "pr".to_string(),
        (Err(e), _) => format!("failed: {e}"),
    };
    if let Err(e) = &done {
        eprintln!("slot-exec: caches not attached: {e}");
    }
    let _ = fs::write(rdir.join(ANSWER), text);
    Some(true)
}

/// Called by the slot when the supervisor sent a note for the job in it.
fn put_note(rdir: &Path, text: &str) -> Result<(), String> {
    crate::util::write_atomic(rdir.join(NOTE), text.as_bytes()).map_err(|e| format!("write {NOTE}: {e}"))
}

/// What the supervisor wrote to the slot: a note for the job's log is put where the start hook
/// reads it. A failed marker write does not discard memory limits in the same chunk.
pub fn from_supervisor(rdir: &Path, bytes: &[u8]) -> (Vec<u64>, Result<(), String>) {
    let text = String::from_utf8_lossy(bytes);
    let note = match text.lines().find_map(crate::sched::note_line) {
        Some(n) => put_note(rdir, &n),
        None if text.lines().any(|l| l.trim() == "nonote") => put_note(rdir, NONE),
        None => Ok(()),
    };
    (text.lines().filter_map(crate::sched::limit_line).collect(), note)
}

/// Called by the hook of a job that is not the first attempt of its run: the note the supervisor
/// sent for it, taken (the file is removed, so no later job of the slot reads it). The supervisor
/// says "no note" for a job that has none, which ends the wait at once; it is waited for (up to
/// `wait`) only until the supervisor has said anything, since it speaks when the job is assigned,
/// which can be a moment after the hook runs.
pub fn wait_note(ask: &Path, wait: Duration) -> Result<Option<String>, String> {
    let path = ask.with_file_name(NOTE);
    let t0 = Instant::now();
    loop {
        match fs::read_to_string(&path) {
            Ok(t) => {
                fs::remove_file(&path).map_err(|e| format!("remove {NOTE}: {e}"))?;
                return match t.trim() {
                    NONE => Ok(None),
                    "" => Err(format!("empty {NOTE}")),
                    text => Ok(Some(text.to_string())),
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("read {NOTE}: {e}")),
        }
        if t0.elapsed() >= wait {
            return Err(format!("timed out waiting for {NOTE} after {wait:?}"));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Called by the hook: reports the job's event to the slot and waits until the caches are
/// attached. `ask` is the path the slot gave in CI_POOL_ASK.
pub fn ask(ask: &Path, event: &str, outside: bool) -> Result<Trust, String> {
    fs::write(ask, format!("{event}\n{}\n", if outside { "outside" } else { "own" })).map_err(|e| format!("{}: {e}", ask.display()))?;
    let answer = ask.with_file_name(ANSWER);
    let t0 = Instant::now();
    while t0.elapsed() < ANSWER_WAIT {
        match fs::read_to_string(&answer).as_deref() {
            Ok("main") => return Ok(Trust::Main),
            Ok("pr") => return Ok(Trust::Pr),
            Ok(WRONG) => return Err(WRONG.into()),
            Ok(other) if !other.is_empty() => return Err(format!("the slot could not attach the caches: {other}")),
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    Err("the slot did not attach the caches in time".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn door() -> Door {
        Door { path: "/ci/c".into(), main: "/v/cache".into(), hide: vec!["/v/cache".into(), "/v/cache.pr".into()], merged: "/v/cache.pr/merged".into(), pr_target: "/v/cache.pr/target".into(), empty: "/run/e".into(), _lock: File::open("/dev/null").unwrap() }
    }

    #[test]
    fn a_refused_note_marker_is_reported_even_after_the_supervisor_sent_the_whole_line() {
        let d = std::env::temp_dir().join(format!("cipool-refused-note-{}", std::process::id()));
        fs::create_dir_all(d.join(NOTE)).unwrap();
        let sent = b"note known flaky: a::t\nlimit 4096\n";
        let (limits, refused) = from_supervisor(&d, sent);
        fs::remove_dir(d.join(NOTE)).unwrap();
        let (_, delivered) = from_supervisor(&d, sent);
        fs::remove_dir_all(&d).unwrap();
        assert_eq!(limits, [4096]);
        assert!(refused.unwrap_err().contains("write NOTE"));
        delivered.unwrap();
    }

    #[test]
    fn a_missing_note_times_out_instead_of_saying_the_supervisor_sent_nonote() {
        let d = std::env::temp_dir().join(format!("cipool-missing-note-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let missing = wait_note(&d.join(ASK), Duration::ZERO);
        from_supervisor(&d, crate::sched::NO_NOTE.as_bytes()).1.unwrap();
        let none = wait_note(&d.join(ASK), Duration::ZERO);
        fs::remove_dir_all(&d).unwrap();
        assert!(missing.unwrap_err().contains("timed out"));
        assert_eq!(none.unwrap(), None);
    }

    #[test]
    fn a_note_the_supervisor_sends_reaches_the_hook_and_the_limits_in_the_same_chunk_are_kept() {
        let d = std::env::temp_dir().join(format!("cipool-note-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (limits, note) = from_supervisor(&d, b"note known flaky: a::t\nlimit 4096\n");
        note.unwrap();
        assert_eq!(limits, vec![4096]);
        let got = wait_note(&d.join(ASK), std::time::Duration::from_millis(300)).unwrap();
        assert_eq!(got.as_deref(), Some("known flaky: a::t"));
        assert!(!d.join(NOTE).exists());
        assert!(wait_note(&d.join(ASK), std::time::Duration::from_millis(150)).unwrap_err().contains("timed out"));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_job_the_supervisor_has_no_note_for_does_not_wait_and_a_note_is_taken_once() {
        let d = std::env::temp_dir().join(format!("cipool-nonote-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        from_supervisor(&d, crate::sched::NO_NOTE.as_bytes()).1.unwrap();
        let t0 = Instant::now();
        assert_eq!(wait_note(&d.join(ASK), std::time::Duration::from_secs(5)).unwrap(), None);
        assert!(t0.elapsed() < std::time::Duration::from_secs(1), "no 5 s wait for a job with no note");
        from_supervisor(&d, crate::sched::note_for("known flaky: a::t").as_bytes()).1.unwrap();
        assert!(wait_note(&d.join(ASK), std::time::Duration::from_millis(300)).unwrap().is_some());
        assert!(wait_note(&d.join(ASK), std::time::Duration::from_millis(150)).unwrap_err().contains("timed out"), "a note already printed is not printed for a later attempt");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_longest_note_is_one_read_whole_and_its_limit_line_beside_it_is_kept() {
        let words = "x".repeat(600);
        let line = crate::sched::note_for(&words);
        assert!(line.len() > 256 && line.len() <= 406, "{}", line.len());
        assert!(line.len() + "limit 4096\n".len() <= crate::sched::SUPERVISOR_READ);
        let d = std::env::temp_dir().join(format!("cipool-longnote-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (limits, note) = from_supervisor(&d, format!("{line}limit 4096\n").as_bytes());
        note.unwrap();
        assert_eq!(limits, vec![4096]);
        assert_eq!(wait_note(&d.join(ASK), std::time::Duration::from_millis(300)).unwrap().unwrap().len(), 400);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_branch_job_gets_the_caches_and_a_pull_request_the_overlay() {
        let main = switch_script(Trust::Main, &door());
        assert!(main.contains("mount --bind '/v/cache' '/ci/c'\n"));
        assert!(!main.contains("merged"));
        let pr = switch_script(Trust::Pr, &door());
        assert!(pr.contains("mount --bind '/v/cache.pr/merged' '/ci/c'\n"));
        assert!(pr.contains("mount --bind '/v/cache.pr/target' '/ci/c/target'"));
        assert!(!pr.contains("mount --bind '/v/cache' '/ci/c'"));
    }

    #[test]
    fn a_job_of_the_wrong_kind_for_its_slot_gets_no_caches() {
        let d = std::env::temp_dir().join(format!("cipool-door-{}-{}", std::process::id(), crate::util::now_ms()));
        fs::create_dir_all(&d).unwrap();
        // Nothing asked yet, and a question still being written, are not answered.
        assert_eq!(answer(&door(), &d, 1, false), None);
        fs::write(d.join(ASK), "pull_request").unwrap();
        assert_eq!(answer(&door(), &d, 1, false), None);
        // A fork's job in a slot of the repository's own jobs, and the other way round.
        fs::write(d.join(ASK), "pull_request\noutside\n").unwrap();
        assert_eq!(answer(&door(), &d, 1, false), Some(false));
        assert_eq!(fs::read_to_string(d.join(ANSWER)).unwrap(), WRONG);
        fs::write(d.join(ASK), "push\nown\n").unwrap();
        assert_eq!(answer(&door(), &d, 1, true), Some(false));
        reset(&d);
        assert!(!d.join(ASK).exists() && !d.join(ANSWER).exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_outside_job_has_more_hidden_from_it() {
        let mut d = door();
        d.hide.push("/v/slots".into());
        let s = switch_script(Trust::Pr, &d);
        assert!(s.contains("if [ -d '/v/slots' ]; then mount --bind '/run/e' '/v/slots'; fi"));
    }

    #[test]
    fn the_real_directories_are_hidden_from_every_job_after_the_door_is_set() {
        for t in [Trust::Main, Trust::Pr] {
            let s = switch_script(t, &door());
            let (door_at, hide_at) = (s.find("'/ci/c'").unwrap(), s.find("mount --bind '/run/e' '/v/cache';").unwrap());
            assert!(door_at < hide_at, "sources are bound before they are hidden");
            assert!(s.contains("mount --bind '/run/e' '/v/cache.pr';"));
        }
    }
}
