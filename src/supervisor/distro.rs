//! When the pool may stop the distro, and what it keeps about it in the state folder.
//!
//! Stopping the distro (`wsl --terminate`) ends every process in it, so it is asked in one place, `wsl::may_stop_distro`, by both paths
//! that stop it (compacting its image, restarting one that does not answer): `close_distro` here is the only way to a permit. Two small
//! files outlive the program, because what the pool does to the distro does:
//! - `distro-stopped.json`: when the pool last issued a stop, written by `wsl::terminate_distro` and read at start, so that a supervisor that
//!   crashes and starts again in a loop does not stop the distro once per start (`wsl::*_GAP_SECS`);
//! - `distro-closed.json`: why the distro is closed to jobs, since when, the supervisor that closed it and the `diskpart` that works on
//!   the image meanwhile. `diskpart` is not ended with the supervisor (its job object does not kill on close), so a supervisor that
//!   starts while it runs finds the file, and the distro stays closed until that program is gone and the guest is synced again.

use super::*;
use serde::{Deserialize, Serialize};

pub(super) const CLOSED_FILE: &str = "distro-closed.json";
use wsl::{STOPPED_FILE, StoppedRecord};

/// A program on this machine, found again by its process id and when it started (a pid goes to another program once it is free).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Proc {
    pub(super) pid: u32,
    /// Seconds since 1970.
    pub(super) started: u64,
    /// Full creation time in Windows ticks. Earlier records have seconds only.
    #[serde(skip_serializing_if = "Option::is_none")]
    created: Option<u64>,
}

impl Proc {
    fn capture(pid: u32) -> Result<Proc, String> {
        let created = winsys::process_created(pid).map_err(|e| format!("cannot read creation time of pid {pid}: {e}"))?;
        Ok(Proc { pid, started: winsys::start_secs(created), created: Some(created) })
    }

    #[cfg(test)]
    fn of(pid: u32) -> Proc {
        Self::capture(pid).unwrap()
    }

    /// It still runs: a program with this pid that started after this one did is another one.
    pub(super) fn runs(&self) -> bool {
        if !winsys::pid_alive(self.pid) {
            return false;
        }
        match winsys::process_created(self.pid) {
            Ok(t) => match self.created {
                Some(created) => t == created,
                None => winsys::start_secs(t) == self.started,
            },
            Err(e) => {
                log!("cannot identify pid {}: {e}; retaining the image hold", self.pid);
                true
            }
        }
    }
}

/// `distro-closed.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct ClosedRecord {
    pub(super) why: wsl::DistroClosed,
    /// Seconds since 1970.
    pub(super) since: u64,
    /// The supervisor that closed the distro.
    pub(super) by: Proc,
    /// The program that works on the image (`diskpart`), once it has started.
    pub(super) work: Option<Proc>,
}

impl ClosedRecord {
    /// What of it still runs.
    pub(super) fn running(&self) -> Option<&Proc> {
        self.work.as_ref().filter(|p| p.pid != std::process::id() && p.runs()).or_else(|| (self.by.pid != std::process::id() && self.by.runs()).then_some(&self.by))
    }

    fn end_unstarted_worker(&self, running: &Proc) -> std::io::Result<bool> {
        if self.why != wsl::DistroClosed::Compacting || self.work.as_ref() != Some(running) || self.by.runs() {
            return Ok(false);
        }
        let Some(created) = running.created else { return Ok(false) };
        winsys::end_unstarted(running.pid, created)
    }
}

fn remove_record(state_dir: &str) -> String {
    match std::fs::remove_file(format!("{state_dir}/{CLOSED_FILE}")) {
        Ok(()) => "its record is removed".to_string(),
        Err(e) => format!("cannot remove {CLOSED_FILE}: {e}"),
    }
}

fn read<T: serde::de::DeserializeOwned>(dir: &str, name: &str) -> Result<Option<T>, String> {
    match std::fs::read(format!("{dir}/{name}")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
        Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|e| format!("does not parse: {e}")),
    }
}

fn write<T: Serialize>(dir: &str, name: &str, v: &T) -> Result<(), String> {
    let text = serde_json::to_vec(v).map_err(|e| e.to_string())?;
    crate::util::write_atomic(format!("{dir}/{name}"), &text).map_err(|e| format!("{name}: {e}"))
}

/// The `diskpart` that works on the image has a process id: it is written down (before it runs) in the record of the closed distro.
pub(super) fn note_work(state_dir: &str, pid: u32) -> Result<(), String> {
    let mut rec = read::<ClosedRecord>(state_dir, CLOSED_FILE)?.ok_or_else(|| format!("{CLOSED_FILE} is missing"))?;
    rec.work = Some(Proc::capture(pid)?);
    write(state_dir, CLOSED_FILE, &rec)
}

/// The host lock survives loss of the guest's /run during a stop. The separate owner
/// record locates the last worker journal even for an install with another state dir.
pub(crate) struct ImageLock {
    _file: File,
}

impl ImageLock {
    pub(crate) fn acquire(cfg: &Config) -> Result<Result<Self, wsl::Owner>, String> {
        #[cfg(not(test))]
        let dir = crate::upkeep::distro_dir(&winsys::wsl_distros(), &cfg.wsl.distro)
            .ok_or_else(|| format!("cannot locate the image of {}", cfg.wsl.distro))?;
        #[cfg(test)]
        let dir = crate::prog::fake::image_dir(&cfg.state_dir);
        let owner = || read::<wsl::Owner>(&dir, "ci-pool-owner.json");
        let file = match std::fs::OpenOptions::new().write(true).create(true).share_mode(0).open(format!("{dir}/ci-pool-image.lock")) {
            Ok(f) => f,
            Err(e) if run::held_by_another(&e) => return owner()?.map(Err).ok_or_else(|| "the distro image is locked but its owner is unknown".into()),
            Err(e) => return Err(format!("cannot lock the distro image: {e}")),
        };
        let mut me = wsl::Owner::this(cfg);
        me.state_dir = std::path::absolute(&cfg.state_dir).map_err(|e| e.to_string())?.into_os_string().into_string().map_err(|_| "invalid state directory")?;
        if let Some(previous) = owner()? {
            if previous.state_dir != me.state_dir {
                check_image_worker(&previous.state_dir)?;
            }
        }
        check_image_worker(&me.state_dir)?;
        write(&dir, "ci-pool-owner.json", &me)?;
        Ok(Ok(Self { _file: file }))
    }
}

fn check_image_worker(state_dir: &str) -> Result<(), String> {
    if let Some(rec) = read::<ClosedRecord>(state_dir, CLOSED_FILE)? {
        if let Some(p) = rec.running() {
            return Err(format!("the distro image is held by pid {} in {state_dir}", p.pid));
        }
    }
    Ok(())
}

impl Reclaim {
    /// At start: what the earlier run left about stopping the distro. The lines are for the log. A hold whose program still runs is
    /// taken over (the distro stays closed until it is gone and the guest synced); one whose programs are gone is removed.
    pub(super) fn restore(&mut self, state_dir: &str) -> Vec<String> {
        let mut said = Vec::new();
        match read::<StoppedRecord>(state_dir, STOPPED_FILE) {
            Ok(Some(r)) => self.last_stop.set(r.at),
            Ok(None) => {}
            Err(e) => {
                said.push(format!("{STOPPED_FILE} cannot be read ({e}): the pool counts the time since the last stop of the distro from now"));
                self.last_stop.set(now());
            }
        }
        match read::<ClosedRecord>(state_dir, CLOSED_FILE) {
            Ok(None) => {}
            Err(e) => said.push(format!("{CLOSED_FILE} cannot be read ({e}): a program of an earlier run that still works on the distro's image is not known of")),
            Ok(Some(rec)) => {
                let held = now().saturating_sub(rec.since);
                match rec.running().cloned() {
                    Some(p) => {
                        match rec.end_unstarted_worker(&p) {
                            Ok(true) => {
                                said.push(format!("ended the suspended program of an earlier run (pid {}) before it worked on the image, {}", p.pid, remove_record(state_dir)));
                                return said;
                            }
                            Ok(false) => {}
                            Err(e) => said.push(format!("cannot check or end the suspended program of an earlier run (pid {}): {e}", p.pid)),
                        }
                        said.push(format!("an earlier run of the pool closed the distro ({}, {} min ago) and its program (pid {}) still runs: the distro takes no job until it is gone", rec.why.words(), held / 60, p.pid));
                        self.closed = wsl::DistroHold::restored(rec.why, held, mono());
                        self.holder = Some(rec);
                    }
                    None => {
                        said.push(format!("an earlier run of the pool closed the distro ({}, {} min ago) and nothing of it runs any more: {}", rec.why.words(), held / 60, remove_record(state_dir)));
                    }
                }
            }
        }
        said
    }

    /// Record the hold before any worker starts. Only the eventual terminate command starts the gap between stops.
    pub(super) fn close_distro(&mut self, state_dir: &str, why: wsl::DistroClosed, facts: wsl::Facts) -> Result<wsl::Closed, String> {
        let may = wsl::may_stop_distro(why, &facts).inspect_err(|e| self.said_no(why, e))?;
        let by = Proc::capture(std::process::id()).inspect_err(|e| self.said_no(why, e))?;
        let rec = ClosedRecord { why, since: now(), by, work: None };
        write(state_dir, CLOSED_FILE, &rec).map_err(|e| format!("the distro is not stopped ({}): {e} could not be written", why.words())).inspect_err(|e| self.said_no(why, e))?;
        if why == wsl::DistroClosed::Restarting {
            self.restart_refusal = None;
        }
        Ok(self.closed.close(may, mono(), Some(self.last_stop.clone())))
    }

    fn refusal(&mut self, why: wsl::DistroClosed) -> &mut Option<String> {
        match why {
            wsl::DistroClosed::Compacting => &mut self.compact_wait,
            wsl::DistroClosed::Restarting => &mut self.restart_refusal,
        }
    }

    pub(super) fn said_no(&mut self, why: wsl::DistroClosed, e: &str) {
        if self.new_refusal(why, e) {
            log!("{e}");
        }
    }

    fn new_refusal(&mut self, why: wsl::DistroClosed, e: &str) -> bool {
        let last = self.refusal(why);
        if last.as_deref() == Some(e) {
            return false;
        }
        *last = Some(e.to_string());
        true
    }

    /// The closing was for a worker that could not be started: nothing is stopped, so the distro is open again.
    pub(super) fn undo_close(&mut self, state_dir: &str) {
        self.closed.open();
        if let Err(e) = std::fs::remove_file(format!("{state_dir}/{CLOSED_FILE}")) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log!("could not remove {CLOSED_FILE}: {e}");
            }
        }
    }

    /// The distro opens to jobs again, if nothing works on it: what closed it is over and the guest is synced (the caller says so).
    /// What it was closed for, or None when it was not closed or something still works on it.
    pub(super) fn lift(&mut self, state_dir: &str) -> Option<wsl::DistroClosed> {
        if self.distro_busy() {
            return None;
        }
        let why = self.closed.why()?;
        self.undo_close(state_dir);
        Some(why)
    }

    /// An earlier run's program that held the distro is gone: what it held is over (`take_ended`), and the file goes with it.
    pub(super) fn poll_holder(&mut self, state_dir: &str) {
        let Some(rec) = &self.holder else { return };
        if let Some(p) = rec.running() {
            match rec.end_unstarted_worker(p) {
                Ok(false) => return,
                Ok(true) => log!("ended the suspended worker of an earlier run (pid {})", p.pid),
                Err(e) => {
                    log!("cannot check or end the suspended worker (pid {}): {e}", p.pid);
                    return;
                }
            }
        }
        log!("the program of an earlier run that worked on the distro's image has ended, {}: the distro is synced again before it takes a job", remove_record(state_dir));
        self.holder = None;
        self.ended = true;
    }
}

impl Pool {
    /// The jobs a stop would end and the state of the distro before counting other commands.
    pub(super) fn stop_facts(&self, own_jobs: usize) -> wsl::Facts {
        let rival = if self.guest.live_rival().is_some() {
            wsl::Rival::Live
        } else if self.guest.owned.is_some() {
            wsl::Rival::None
        } else {
            wsl::Rival::Unknown
        };
        wsl::Facts::from_supervisor(own_jobs, self.earlier.leftovers(), rival, self.reclaim.distro_busy(), now(), self.reclaim.last_stop.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prog::fake::{always, Answer};
    use crate::prog::Prog;

    #[test]
    fn review_setup_checks_a_surviving_worker_from_another_state_folder() {
        use crate::prog::fake::{queue, started};
        let (mut a, dir) = crate::supervisor::test_pool("setup-worker");
        crate::prog::fake::register_image(&a.cfg.state_dir);
        let second = dir.join("second");
        std::fs::create_dir(&second).unwrap();
        let b = crate::supervisor::test_pool_in(&second);
        let _w = queue(Prog::Wsl, vec![Answer::ok(""), Answer::ok("proto=999"), Answer::ok("0"), Answer::ok("proto=1"), Answer::ok("guest-sessions sessions=0"), Answer::ok("")]);
        a.sync_guest();
        assert!(a.guest.owned.is_some());
        assert!(crate::setup::stop_distro(&b.cfg).unwrap_err().contains("another install"));
        assert_eq!(started(Prog::Wsl), 2);
        let mut worker = child();
        left_by_an_earlier_run(&dir, Some(Proc::of(worker.id())), 60);
        drop(a);
        let stop = crate::setup::stop_distro(&b.cfg);
        worker.kill().unwrap();
        worker.wait().unwrap();
        assert!(stop.unwrap_err().contains("image"));
        assert_eq!(started(Prog::Wsl), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn alternating_restart_refusals_do_not_repeat_or_replace_the_compaction_reason() {
        use wsl::DistroClosed::{Compacting, Restarting};
        let (mut pool, dir) = crate::supervisor::test_pool("alternating-refusals");
        pool.earlier.mark_first_look_pending();
        let facts = pool.stop_facts(0);
        for _ in 0..3 {
            let compact = pool.reclaim.close_distro(&pool.cfg.state_dir, Compacting, facts).unwrap_err();
            let restart = pool.reclaim.close_distro(&pool.cfg.state_dir, Restarting, facts).unwrap_err();
            assert_ne!(compact, restart);
            assert_eq!(pool.write_status()["distro_compact_wait"], compact);
            assert!(!pool.reclaim.new_refusal(Compacting, &compact));
            assert!(!pool.reclaim.new_refusal(Restarting, &restart));
        }
        assert!(pool.reclaim.new_refusal(Restarting, "a different reason"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A program that runs for a minute and is ended by the test.
    fn child() -> std::process::Child {
        crate::prog::other(crate::prog::system_tool("ping.exe")).args(["-n", "60", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap()
    }

    /// The distro closed for compacting by an earlier run of the pool, as that run wrote it down.
    fn left_by_an_earlier_run(dir: &std::path::Path, work: Option<Proc>, since_ago: u64) {
        let rec = ClosedRecord { why: wsl::DistroClosed::Compacting, since: now() - since_ago, by: Proc { pid: 4_000_000_000, started: 1, created: None }, work };
        crate::util::write_atomic(dir.join(CLOSED_FILE), &serde_json::to_vec(&rec).unwrap()).unwrap();
    }

    fn queued(id: u64) -> QueuedJob {
        QueuedJob { repo: "o/a".into(), job_id: id, name: "j".into(), labels: vec!["self-hosted".into()], queued_at: now(), outside: false, urgent: false, size_key: String::new() }
    }

    #[test]
    fn the_time_of_a_stop_and_what_closes_the_distro_are_written_down_before_the_stop_and_read_by_the_next_start() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("distro-written");
        let sd = pool.cfg.state_dir.clone();
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let before = now();
        let facts = pool.stop_facts(0);
        let closed = pool.reclaim.close_distro(&sd, wsl::DistroClosed::Compacting, facts).unwrap();
        assert!(!dir.join(STOPPED_FILE).exists());
        let rec: ClosedRecord = read(&sd, CLOSED_FILE).unwrap().unwrap();
        assert_eq!((rec.why, rec.by.pid, rec.work.is_none()), (wsl::DistroClosed::Compacting, std::process::id(), true));
        let _w = always(Prog::Wsl, Answer::ok(""));
        wsl::terminate_distro(&pool.cfg, &closed.stop(wsl::Sessions::Count(0)).unwrap()).unwrap();
        let stopped: StoppedRecord = read(&sd, STOPPED_FILE).unwrap().unwrap();
        assert!(stopped.at >= before && Some(stopped.at) == pool.reclaim.last_stop.get());
        // The next time it is asked the stop is too recent (and says so once), though nothing is closed any more than it was.
        let e = pool.reclaim.close_distro(&sd, wsl::DistroClosed::Compacting, pool.stop_facts(0)).unwrap_err();
        assert!(e.contains("less than 15 minutes ago"), "{e}");
        // A start that comes after finds when it was (a supervisor that crashes and starts again in a loop counts from this).
        let mut next = Reclaim::new();
        let said = next.restore(&sd);
        assert_eq!(next.last_stop.get(), pool.reclaim.last_stop.get());
        assert!(said.len() == 1 && said[0].contains("nothing of it runs any more"), "the program that closed it is this one, and not an earlier run: {said:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_repeated_worker_refusal_survives_the_next_close() {
        use wsl::DistroClosed::Compacting;
        let (mut pool, dir) = crate::supervisor::test_pool("repeated-session");
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let sd = &pool.cfg.state_dir;
        pool.reclaim.reclaim_distro_with(sd, pool.stop_facts(0), &mut None, "d".into(), |closed| {
            closed.stop(wsl::Sessions::Count(1)).map(|_| panic!("session must refuse"))
        });
        let start = Instant::now();
        while pool.reclaim.distro_busy() && start.elapsed().as_secs() < 10 {
            pool.reclaim.poll_distro(sd);
            thread::yield_now();
        }
        let first = pool.reclaim.compact_wait.clone().unwrap();
        pool.reclaim.lift(sd);
        let closed = pool.reclaim.close_distro(sd, Compacting, pool.stop_facts(0)).unwrap();
        let again = closed.stop(wsl::Sessions::Count(1)).unwrap_err();
        assert_eq!(again, first);
        assert!(!pool.reclaim.new_refusal(Compacting, &again));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stop_whose_records_cannot_be_written_is_not_made() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("distro-unwritable");
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let facts = pool.stop_facts(0).with_sessions(wsl::Sessions::Count(0));
        // A folder that is not there: nothing can be written in it.
        let gone = dir.join("no").join("such").to_string_lossy().into_owned();
        let e = pool.reclaim.close_distro(&gone, wsl::DistroClosed::Restarting, facts).unwrap_err();
        assert!(e.contains("could not be written") && e.contains("being restarted"), "{e}");
        assert_eq!((pool.reclaim.closed.why(), pool.reclaim.last_stop.get()), (None, None), "nothing is closed, and no stop is on record");
        std::fs::create_dir(dir.join(STOPPED_FILE)).unwrap();
        let closed = pool.reclaim.close_distro(&pool.cfg.state_dir, wsl::DistroClosed::Restarting, facts).unwrap();
        let stop = closed.stop(wsl::Sessions::Count(0)).unwrap();
        assert!(wsl::terminate_distro(&pool.cfg, &stop).unwrap_err().contains(STOPPED_FILE));
        assert!(pool.reclaim.last_stop.get().is_none());
        assert_eq!(crate::prog::fake::started(Prog::Wsl), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_poll_recovers_the_suspended_child_after_the_parent_exits() {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
        let (mut pool, dir) = crate::supervisor::test_pool("poll-parent");
        let mut parent = child();
        let mut held = crate::prog::other(crate::prog::system_tool("ping.exe")).args(["-n", "60", "127.0.0.1"]).creation_flags(CREATE_SUSPENDED).spawn().unwrap();
        let sd = &pool.cfg.state_dir;
        let rec = ClosedRecord { why: wsl::DistroClosed::Compacting, since: now(), by: Proc::of(parent.id()), work: None };
        write(sd, CLOSED_FILE, &rec).unwrap();
        note_work(sd, held.id()).unwrap();
        pool.reclaim.restore(sd);
        assert!(pool.reclaim.distro_busy());
        parent.kill().unwrap();
        parent.wait().unwrap();
        pool.reclaim.poll_holder(sd);
        let ended = held.try_wait().unwrap().is_some();
        if !ended { held.kill().unwrap(); held.wait().unwrap(); }
        assert!(ended && !pool.reclaim.distro_busy() && !dir.join(CLOSED_FILE).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_reused_worker_pid_cannot_hold_the_new_supervisor() {
        let (mut pool, dir) = crate::supervisor::test_pool("reused-worker");
        let mut worker = Proc::of(std::process::id());
        worker.created = Some(winsys::process_created(worker.pid).unwrap() - 1);
        left_by_an_earlier_run(&dir, Some(worker), 120);
        pool.reclaim.restore(&pool.cfg.state_dir);
        assert!(!pool.reclaim.distro_busy() && !dir.join(CLOSED_FILE).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_legacy_seconds_cannot_authorize_killing_a_suspended_process() {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
        let (mut pool, dir) = crate::supervisor::test_pool("legacy-worker");
        let mut held = crate::prog::other(crate::prog::system_tool("ping.exe")).args(["-n", "60", "127.0.0.1"]).creation_flags(CREATE_SUSPENDED).spawn().unwrap();
        let mut legacy = Proc::of(held.id());
        legacy.created = None;
        left_by_an_earlier_run(&dir, Some(legacy), 120);
        pool.reclaim.restore(&pool.cfg.state_dir);
        let alive = held.try_wait().unwrap().is_none();
        if alive { held.kill().unwrap(); held.wait().unwrap(); }
        assert!(alive && pool.reclaim.distro_busy());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_unrecordable_worker_never_runs() {
        let (mut pool, dir) = crate::supervisor::test_pool("unrecordable");
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let sd = &pool.cfg.state_dir;
        pool.reclaim.close_distro(sd, wsl::DistroClosed::Compacting, pool.stop_facts(0)).unwrap();
        let mut c = crate::prog::other(crate::prog::system_tool("cmd.exe"));
        c.current_dir(&dir).args(["/C", "echo ran>resumed"]);
        let result = crate::util::run_limited_noting(c, None, std::time::Duration::from_secs(10), &|_| note_work(sd, 4_000_000_000));
        assert!(!dir.join("resumed").exists());
        assert!(result.unwrap_err().contains("creation time"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_suspended_worker_is_ended_once_only_after_its_supervisor_is_gone() {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
        let (mut pool, dir) = crate::supervisor::test_pool("distro-suspended");
        let sd = &pool.cfg.state_dir;
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        pool.reclaim.close_distro(sd, wsl::DistroClosed::Compacting, pool.stop_facts(0)).unwrap();
        let mut c = crate::prog::other(crate::prog::system_tool("ping.exe")).args(["-n", "60", "127.0.0.1"]).creation_flags(CREATE_SUSPENDED).spawn().unwrap();
        note_work(sd, c.id()).unwrap();
        let mut live = Reclaim::new();
        live.restore(sd);
        let kept = live.distro_busy() && c.try_wait().unwrap().is_none();
        let rec: ClosedRecord = read(sd, CLOSED_FILE).unwrap().unwrap();
        let mut reused = rec.work.clone().unwrap();
        reused.created = Some(reused.created.unwrap() + 1);
        left_by_an_earlier_run(&dir, Some(reused), 120);
        let mut mismatch = Reclaim::new();
        mismatch.restore(sd);
        let spared = c.try_wait().unwrap().is_none() && !mismatch.distro_busy() && !dir.join(CLOSED_FILE).exists();
        left_by_an_earlier_run(&dir, rec.work, 120);
        let mut next = Reclaim::new();
        let said = next.restore(sd);
        let ended = c.try_wait().unwrap().is_some();
        if !ended {
            c.kill().unwrap();
            c.wait().unwrap();
        }
        assert!(kept, "the supervisor can still resume its worker");
        assert!(spared, "a different creation time must prevent termination");
        assert!(ended, "{said:?}");
        assert!(!dir.join(CLOSED_FILE).exists() && !next.distro_busy() && next.closed.why().is_none());
        assert!(said.len() == 1 && said[0].contains("suspended") && said[0].contains(&c.id().to_string()), "{said:?}");
        assert!(Reclaim::new().restore(sd).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_program_of_an_earlier_run_that_still_works_on_the_image_holds_the_distro_closed_until_it_is_gone_and_the_guest_is_synced() {
        crate::supervisor::contain::install_hook();
        let (pool0, dir) = crate::supervisor::test_pool("distro-held");
        let mut diskpart = child();
        left_by_an_earlier_run(&dir, Some(Proc::of(diskpart.id())), 600);
        // The next start: the earlier run is gone (it was ended), its `diskpart` is not.
        let mut pool = crate::supervisor::test_pool_in(&dir);
        pool.cfg.win.dir = dir.join("win").to_string_lossy().into_owned();
        assert_eq!(pool.reclaim.closed.why(), Some(wsl::DistroClosed::Compacting), "closed from the first moment, with the reason it was closed for");
        assert!(pool.reclaim.distro_busy());
        let v = pool.write_status();
        assert_eq!((v["distro_closed"]["held_by"].as_u64(), v["distro_closed"]["for_secs"].as_u64().unwrap() >= 600), (Some(diskpart.id() as u64), true), "{}", v["distro_closed"]);
        // Its jobs wait and say why; nothing starts the distro meanwhile (no program is faked here: reaching one fails the test).
        pool.guest.ok = true;
        pool.plan_and_launch(&[queued(5)], &HashSet::new(), true);
        assert!(pool.admit.waits.get(&5).is_some_and(|w| w.contains("being compacted")), "{:?}", pool.admit.waits);
        pool.guest.ok = false;
        pool.guest.retry = 0;
        pool.guest_due();
        assert_eq!(pool.guest.fails, 0);
        // While the program runs, passes change nothing, and nothing opens the distro (a sync that succeeded would).
        pool.poll_distro();
        assert!(pool.reclaim.distro_busy() && pool.reclaim.closed.why().is_some());
        assert_eq!(pool.reclaim.lift(&pool.cfg.state_dir.clone()), None);
        assert!(pool.reclaim.closed.why().is_some() && dir.join(CLOSED_FILE).exists());
        // The program ends: what it held is over, the file goes, and the distro takes no job until its guest is synced again.
        let _ = diskpart.kill();
        let _ = diskpart.wait();
        pool.poll_distro();
        assert!(!pool.reclaim.distro_busy() && !dir.join(CLOSED_FILE).exists());
        assert_eq!((pool.reclaim.closed.why(), pool.guest.ok), (Some(wsl::DistroClosed::Compacting), false), "still closed: the guest is not synced");
        let _w = always(Prog::Wsl, Answer::ok(&format!("proto={}", wsl::PROTO)));
        pool.guest_due();
        assert!(pool.guest.ok, "{}", pool.guest.msg);
        assert_eq!(pool.reclaim.closed.why(), None);
        drop(pool0);
        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_record_of_a_program_that_is_gone_or_that_its_pid_was_given_to_another_is_removed_and_said_once() {
        let (pool0, dir) = crate::supervisor::test_pool("distro-gone");
        let sd = pool0.cfg.state_dir.clone();
        // Gone: it ended.
        let mut ended = crate::prog::other(crate::prog::system_tool("ping.exe")).args(["-n", "1", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let gone = Proc::of(ended.id());
        let _ = ended.wait();
        left_by_an_earlier_run(&dir, Some(gone), 120);
        let mut r = Reclaim::new();
        let said = r.restore(&sd);
        assert!(said.len() == 1 && said[0].contains("nothing of it runs any more") && said[0].contains("2 min ago"), "{said:?}");
        assert!(!dir.join(CLOSED_FILE).exists() && r.closed.why().is_none() && !r.distro_busy());
        assert!(r.restore(&sd).is_empty(), "said once: the file is gone");
        // Given to another: a program runs with that pid, and it started after the one that was written down.
        let mut other = child();
        left_by_an_earlier_run(&dir, Some(Proc { pid: other.id(), started: 1_000, created: None }), 120);
        let mut r = Reclaim::new();
        let said = r.restore(&sd);
        assert!(said.len() == 1 && said[0].contains("nothing of it runs any more"), "a pid another program took is not the program: {said:?}");
        assert!(r.closed.why().is_none());
        let _ = other.kill();
        let _ = other.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compacting_and_restarting_require_a_current_claim() {
        let (mut pool, dir) = crate::supervisor::test_pool("distro-no-claim");
        let compact = |p: &Pool| wsl::may_stop_distro(wsl::DistroClosed::Compacting, &p.stop_facts(0));
        assert!(compact(&pool).unwrap_err().contains("not claimed"));
        assert!(wsl::may_stop_distro(wsl::DistroClosed::Restarting, &pool.stop_facts(0)).unwrap_err().contains("not claimed"));
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        assert!(compact(&pool).is_ok());
        assert!(wsl::may_stop_distro(wsl::DistroClosed::Restarting, &pool.stop_facts(0).with_sessions(wsl::Sessions::Count(0))).is_ok());
        pool.guest.stopped();
        assert!(compact(&pool).unwrap_err().contains("not claimed"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_install_that_serves_the_distro_and_runs_is_a_fact_that_forbids_the_stop_and_one_that_is_gone_is_not() {
        let (mut pool, dir) = crate::supervisor::test_pool("distro-rival");
        let mut other = child();
        pool.guest.rival = Some(wsl::Owner { state_dir: "D:/other".into(), pid: other.id(), since: now() + 10 });
        let facts = pool.stop_facts(0);
        assert!(wsl::may_stop_distro(wsl::DistroClosed::Compacting, &facts).unwrap_err().contains("another install serves it"));
        let e = wsl::may_stop_distro(wsl::DistroClosed::Restarting, &facts).unwrap_err();
        assert!(e.contains("another install serves it"), "{e}");
        // Death clears the rival, but only a fresh claim permits a restart.
        let _ = other.kill();
        let _ = other.wait();
        assert!(wsl::may_stop_distro(wsl::DistroClosed::Restarting, &pool.stop_facts(0)).unwrap_err().contains("not claimed"));
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        assert!(wsl::may_stop_distro(wsl::DistroClosed::Restarting, &pool.stop_facts(0).with_sessions(wsl::Sessions::Count(0))).is_ok());
        assert!(pool.guest.rival_json("d").is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn records_that_do_not_read_are_said_and_the_start_goes_on_without_them() {
        let (pool0, dir) = crate::supervisor::test_pool("distro-garbage");
        let sd = pool0.cfg.state_dir.clone();
        crate::util::write_atomic(dir.join(CLOSED_FILE), b"{half").unwrap();
        crate::util::write_atomic(dir.join(STOPPED_FILE), b"nothing").unwrap();
        let mut r = Reclaim::new();
        let said = r.restore(&sd);
        assert!(said.iter().any(|l| l.contains(CLOSED_FILE)) && said.iter().any(|l| l.contains(STOPPED_FILE)), "{said:?}");
        assert!(r.closed.why().is_none() && r.last_stop.get().is_some(), "the gap counts from now when the time of the last stop cannot be read");
        let p = super::super::statefiles::problems(&sd, now());
        assert!(p.iter().any(|(_, what, _)| what.contains(CLOSED_FILE)) && p.iter().any(|(_, what, _)| what.contains(STOPPED_FILE)), "doctor says them too: {p:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_startup_does_not_enter_a_held_distro() {
        let (_, dir) = crate::supervisor::test_pool("startup-held");
        let mut worker = child();
        left_by_an_earlier_run(&dir, Some(Proc::of(worker.id())), 60);
        let mut pool = crate::supervisor::test_pool_in(&dir);
        pool.cfg.repos.clear();
        pool.cfg.host.discovery = "poll".into();
        let _w = always(Prog::Wsl, Answer::ok(""));
        pool.startup();
        worker.kill().unwrap();
        worker.wait().unwrap();
        assert!(pool.reclaim.distro_busy());
        assert_eq!(crate::prog::fake::started(Prog::Wsl), 1, "only the host running list, never topo");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_program_that_works_on_the_image_is_written_down_in_the_record_of_the_closed_distro() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("distro-note");
        let sd = pool.cfg.state_dir.clone();
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let facts = pool.stop_facts(0);
        let _closed = pool.reclaim.close_distro(&sd, wsl::DistroClosed::Compacting, facts).unwrap();
        let mut c = child();
        note_work(&sd, c.id()).unwrap();
        let rec: ClosedRecord = read(&sd, CLOSED_FILE).unwrap().unwrap();
        let created = winsys::process_created(c.id()).unwrap();
        assert_eq!(rec.work, Some(Proc { pid: c.id(), started: winsys::start_secs(created), created: Some(created) }));
        assert!(rec.work.unwrap().runs() && rec.by.pid == std::process::id(), "it is the program that is found again, and the supervisor that closed it is kept");
        let _ = c.kill();
        let _ = c.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
