//! A supervisor whose main loop stopped moving ends itself, so that whatever starts it starts a
//! working one: the launcher, or the scheduled task's repeating trigger, which starts no second
//! supervisor while the stuck one lives (measured: a supervisor wrote nothing for 27 hours and
//! nothing replaced it). The loop beats once per turn (`beat`); a thread of its own (`start`)
//! looks every `LOOK_SECS` and, past the limit `stuck` gives, writes the fatal log (where `ci-pool`
//! and `doctor` read why the supervisor left) and exits with `EXIT_STUCK`. Ending the process ends
//! its jobs (a slot reads the end of its input as "stop"), so the limit is longer while jobs run.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// No turn of the loop for this long, with no job running: the supervisor is stuck.
pub(super) const STUCK_IDLE_SECS: u64 = 15 * 60;
/// No turn of the loop for this long: stuck, whatever runs (a stuck supervisor starts, watches
/// and ends no job; its jobs end with it).
pub(super) const STUCK_SECS: u64 = 60 * 60;
/// How often the thread looks.
const LOOK_SECS: u64 = 30;
/// How long the thread waits for the fatal log to be written before it exits anyway (what holds
/// the loop may hold the disk too).
const WRITE_WAIT_SECS: u64 = 10;
/// The exit code of a supervisor that ended itself because its loop stopped. Not one of
/// `exitcode::Exit` (the machine's state): a version that hangs counts as one that crashes.
pub(super) const EXIT_STUCK: i32 = 16;

/// Monotonic seconds of the last turn; 0 before the first.
static AT: AtomicU64 = AtomicU64::new(0);
/// Jobs the pool held at the last turn.
static JOBS: AtomicU64 = AtomicU64::new(0);
/// The part of the pass that ran last (`Concern::name`), for the fatal line.
static PART: Mutex<&'static str> = Mutex::new("");

/// One turn of the main loop: called at its top.
pub(super) fn beat(jobs: usize) {
    AT.store(crate::util::mono().max(1), Ordering::Relaxed);
    JOBS.store(jobs as u64, Ordering::Relaxed);
}

/// The part of the pass that starts now.
pub(super) fn part(name: &'static str) {
    if let Ok(mut p) = PART.try_lock() {
        *p = name;
    }
}

/// What to say when the loop has not turned for `still` seconds with `jobs` jobs held, or `None`
/// while that is within the limit.
pub(super) fn stuck(still: u64, jobs: u64, part: &str) -> Option<String> {
    let limit = if jobs == 0 { STUCK_IDLE_SECS } else { STUCK_SECS };
    (still >= limit).then(|| {
        let at = if part.is_empty() { String::new() } else { format!(" (the last part to start was `{part}`)") };
        format!("the supervisor's loop did not move for {} minutes with {jobs} job(s) held{at}: it ended itself so that a working one is started", still / 60)
    })
}

/// Starts the thread that looks at the beat. `dir` is where the fatal log is written.
pub(super) fn start(dir: std::path::PathBuf) {
    // A test binary is no supervisor: a thread that can end the process has no place in it.
    if cfg!(test) {
        return;
    }
    let spawned = std::thread::Builder::new().name("watchdog".into()).spawn(move || loop {
        std::thread::sleep(Duration::from_secs(LOOK_SECS));
        let at = AT.load(Ordering::Relaxed);
        if at == 0 {
            continue;
        }
        let part = PART.try_lock().map(|p| *p).unwrap_or("");
        let Some(msg) = stuck(crate::util::mono().saturating_sub(at), JOBS.load(Ordering::Relaxed), part) else { continue };
        let (tx, rx) = std::sync::mpsc::channel();
        let d = dir.clone();
        let m = msg.clone();
        let _ = std::thread::Builder::new().name("watchdog-write".into()).spawn(move || {
            super::run::fatal_in(&d, &m);
            crate::log!("{m}");
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(Duration::from_secs(WRITE_WAIT_SECS));
        std::process::exit(EXIT_STUCK);
    });
    if let Err(e) = spawned {
        crate::log!("the watchdog could not start ({e}): a supervisor whose loop stops is not ended by itself");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idle_supervisor_is_stuck_after_a_quarter_of_an_hour_and_one_with_jobs_after_an_hour() {
        assert_eq!(stuck(STUCK_IDLE_SECS - 1, 0, ""), None);
        assert!(stuck(STUCK_IDLE_SECS, 0, "").is_some());
        assert_eq!(stuck(STUCK_IDLE_SECS, 3, ""), None, "jobs end with the supervisor: they get longer");
        assert_eq!(stuck(STUCK_SECS - 1, 3, ""), None);
        let said = stuck(STUCK_SECS, 3, "reruns").unwrap();
        assert!(said.contains("60 minutes") && said.contains("3 job(s)") && said.contains("`reruns`"), "{said}");
    }

    #[test]
    fn the_exit_code_is_not_one_the_launcher_reads_as_the_machines_state() {
        assert_eq!(crate::exitcode::Exit::from_code(EXIT_STUCK), None);
        assert_ne!(EXIT_STUCK, 5, "5 is a panic at start");
    }
}
