use super::*;

/// How soon idle slots may be looked at again after a pass that left the drive short.
pub(super) const RECLAIM_EVERY_SECS: u64 = 60;
/// Compacting the distro's image stops the distro and takes minutes, so it is not tried more often (`wsl::may_stop_distro` holds the same gap).
pub(super) const DISTRO_RECLAIM_EVERY_SECS: u64 = wsl::COMPACT_GAP_SECS;

/// The first of these places short of space, as a reason. A job started on a full drive
/// fails in the middle of its build with an error of the tool it ran (measured: two jobs
/// failed at their first link with LNK1318 on a drive with 3.6 GB free, while nothing was
/// watched), so the pool waits and says for what instead.
pub(super) fn short_of(place: Option<&str>, floor_mb: u64, free: &dyn Fn(&str) -> Option<u64>) -> String {
    match place.and_then(|p| free(p).map(|f| (p, f))) {
        Some((p, f)) if f < floor_mb => format!("disk {p} free {f} MB < {floor_mb}"),
        _ => String::new(),
    }
}

/// How much memory the machine has free, as the supervisor asks for it: the one entry to that number. The program reads the
/// machine (`winsys::avail_mem_mb`); in a test build every `Pool` starts with `TEST_HOST_MEM_MB` instead, so a test never depends on what
/// else the machine is doing (the machine that runs the tests runs the pool), and a test that wants another number sets this field.
/// `testrules` fails when test code names the real reading.
pub(super) struct HostMem(pub(super) Box<dyn Fn() -> Option<u64> + Send>);

/// The free memory every `Pool` of a test build sees: well above any floor of the sample config.
#[cfg(test)]
pub(super) const TEST_HOST_MEM_MB: u64 = 64 * 1024;

impl HostMem {
    #[cfg(not(test))]
    fn machine() -> HostMem {
        HostMem(Box::new(winsys::avail_mem_mb))
    }

    #[cfg(test)]
    fn machine() -> HostMem {
        HostMem(Box::new(|| Some(TEST_HOST_MEM_MB)))
    }
}

/// A flag that is set while something runs and is cleared when this goes out of scope, however that happens.
pub(super) struct Clears(pub(super) Arc<AtomicBool>);

impl Drop for Clears {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Reclaiming the distro's drive is looked at again when the timer allows; whether the distro may then be stopped (no job runs on
/// either side, nothing of an earlier supervisor does) is `wsl::may_stop_distro`'s to say.
pub(super) fn distro_reclaim_due(now: u64, not_before: u64) -> bool {
    now >= not_before
}

/// How much to free in the distro: up to the floor with a fifth again above it, as for
/// Windows jobs, so the next job does not hit the line at once.
pub(super) fn distro_reclaim_need(floor_mb: u64, free_mb: u64) -> u64 {
    (floor_mb + floor_mb / 4).saturating_sub(free_mb)
}

/// What the worker does for the distro's drive: removes what idle slots keep, compacts the image, and says what came of it
/// in one line. `closed` is what the pool set before the worker started: the distro is closed to jobs, and the permit to stop it
/// needs the count of commands of someone else in it, which the guest gives here.
fn distro_reclaim_work(cfg: &Config, floor: u64, closed: &wsl::Closed) -> Result<String, String> {
    let fail = |why: String, fix: &str| Err(format!("reclaim distro failed: {why} | {fix}"));
    let Some((dir, _, free)) = crate::upkeep::distro_disk(&cfg.wsl.distro) else {
        return fail(format!("cannot find the disk image of distro {}", cfg.wsl.distro), "check `wsl -l -v`");
    };
    let freed = match wsl::guest_reclaim_disk(cfg, distro_reclaim_need(floor, free)) {
        Ok(f) => f,
        Err(e) => return fail(e, "run `ci-pool doctor`; the guest half may need `ci-pool setup`"),
    };
    let stop = closed.stop(wsl::Sessions::Count(freed.sessions))?;
    let (before, after) = match crate::upkeep::compact_image(cfg, &stop, &|pid| super::distro::note_work(&cfg.state_dir, pid)) {
        Ok(sizes) => sizes,
        Err(e) => return fail(e, "compacting needs ci-pool to run elevated (diskpart); otherwise free space on that drive or move the distro's image to a bigger one"),
    };
    let now = winsys::free_disk_mb(&dir).unwrap_or(0);
    let mut line = format!("reclaim distro freed_mb={} slots={} busy={} image_mb={before} -> {after} drive_free_mb={now} {dir}", freed.freed_mb, freed.slots, freed.busy);
    if !freed.trimmed {
        line.push_str(" (fstrim failed, so less came back than it could have)");
    }
    if now < floor {
        line.push_str(&format!(" | still short of {floor} MB and the pool has nothing left to remove: free space on that drive or move the distro's image to a bigger one"));
    }
    Ok(line)
}

impl Reclaim {
    /// The drive Windows jobs build on is short, so those jobs are held: instead of waiting for
    /// a person, remove what idle slots keep. In the background, because removing a build
    /// directory takes long and the loop must go on.
    pub(super) fn reclaim_win(&mut self, cfg: &Config, floor: u64) {
        if mono() < self.win_at || self.reclaiming.swap(true, Ordering::SeqCst) {
            return;
        }
        self.win_at = mono() + RECLAIM_EVERY_SECS;
        let (dir, busy) = (cfg.win.dir.replace('/', "\\"), Clears(self.reclaiming.clone()));
        std::thread::spawn(move || {
            // Whichever way this ends, a panic included, the next look at the drive is not held off by a look that is over.
            let _busy = busy;
            // Some room above the line jobs are held at, so the next job does not hit it again.
            let goal = floor + floor / 4;
            let lines = crate::winslot::reclaim(crate::winslot::idle_slots(&dir), goal, &|| winsys::free_disk_mb(&dir), &|p| std::fs::remove_dir_all(p));
            for l in lines {
                log!("{l}");
            }
        });
    }

    /// The drive the distro's image lives on is short, so the jobs in the distro are held and
    /// nothing else would ever free space: remove what idle slots keep, then compact the image so
    /// the space goes back to the drive. Only when `wsl::may_stop_distro` allows (no job runs on either side, nothing an earlier
    /// supervisor left does: `facts`), and on a worker: the loop goes on. Stopping the distro under a job kills it, so before the worker
    /// starts the pool closes the distro to jobs (`DistroHold`): the drive's own reading is not what holds them then, since it clears
    /// as soon as anything frees space while the distro is still to be stopped. The hold is lifted when the work has ended and the
    /// guest is synced again after it (`Pool::sync_guest`).
    pub(super) fn reclaim_distro(&mut self, cfg: &Config, floor: u64, facts: wsl::Facts, linger: &mut Option<Child>) {
        let work_cfg = cfg.clone();
        let image = self.image.clone();
        self.reclaim_distro_with(&cfg.state_dir, facts, linger, cfg.wsl.distro.clone(), move |closed| {
            let _image = image;
            distro_reclaim_work(&work_cfg, floor, &closed)
        })
    }

    /// `reclaim_distro` with the work that is done on the worker named: it takes minutes (the guest removes what idle slots keep, the
    /// distro is stopped, `diskpart` compacts the image: up to `COMPACT_DEADLINE_SECS` from the moment the distro was closed) and must
    /// not hold the loop. The work gets the hold's `Closed`, which only `wsl::may_stop_distro` leads to. When no thread can be had for
    /// the worker nothing is stopped and the distro is open again.
    pub(super) fn reclaim_distro_with(&mut self, state_dir: &str, facts: wsl::Facts, linger: &mut Option<Child>, distro: String, work: impl FnOnce(wsl::Closed) -> Result<String, String> + Send + 'static) {
        self.poll_distro(state_dir);
        if self.distro_run.is_some() || !distro_reclaim_due(mono(), self.distro_at) {
            return;
        }
        let Ok(permit) = self.close_distro(state_dir, wsl::DistroClosed::Compacting, facts) else { return };
        self.distro_at = mono() + DISTRO_RECLAIM_EVERY_SECS;
        match Worker::try_start("compacting the disk image of the distro", move || work(permit)) {
            Ok(w) => {
                self.distro_run = Some(w);
                // The pool's own command that keeps the distro up would count as someone working in it.
                if let Some(mut l) = linger.take() {
                    let _ = l.kill();
                    let _ = l.wait();
                }
                log!("reclaim distro {distro}: started on a worker (the loop goes on; the distro takes no job until its guest is synced again after it)");
            }
            Err(e) => {
                self.undo_close(state_dir);
                log!("reclaim distro {distro}: {e} | the distro stays open to jobs; tried again in {} min", DISTRO_RECLAIM_EVERY_SECS / 60);
            }
        }
    }

    /// What the worker that reclaims the distro's drive has to say, once it has.
    pub(super) fn poll_distro(&mut self, state_dir: &str) {
        self.poll_holder(state_dir);
        let Some(w) = self.distro_run.take() else { return };
        match w.poll() {
            Progress::Running => {
                self.distro_run = Some(w);
                return;
            }
            Progress::Done(Ok(Ok(line))) => {
                self.compact_wait = None;
                log!("{line}");
            }
            Progress::Done(Ok(Err(why))) => self.said_no(wsl::DistroClosed::Compacting, &why),
            Progress::Done(Err(p)) => log!("reclaim distro failed: panicked at {}: {} | the pool tries again in {} min", p.at, p.message, DISTRO_RECLAIM_EVERY_SECS / 60),
            Progress::Lost => log!("reclaim distro failed: the work ended without an answer"),
        }
        self.ended = true;
    }

    /// The work ended since this was last asked: the distro may have been stopped, so what was claimed in it is gone
    /// (`GuestLink::stopped`), and the pool is to sync the guest again before the hold is lifted.
    pub(super) fn take_ended(&mut self) -> bool {
        std::mem::take(&mut self.ended)
    }

    /// What `status.json` says of the distro being closed to jobs: why, and for how long (null: it is open).
    pub(super) fn closed_json(&self, at_mono: u64) -> serde_json::Value {
        match self.closed.why() {
            Some(w) => serde_json::json!({"why": w.words(), "for_secs": self.closed.for_secs(at_mono), "held_by": self.holder.as_ref().and_then(|r| r.running()).map(|p| p.pid)}),
            None => serde_json::Value::Null,
        }
    }

    /// The distro is being worked on (its image compacted, here or by a program of an earlier run that still runs): nothing else may
    /// start it meanwhile.
    pub(super) fn distro_busy(&self) -> bool {
        self.distro_run.is_some() || self.holder.is_some()
    }

    pub(super) fn resources_ok(&mut self, cfg: &Config, facts: wsl::Facts, linger: &mut Option<Child>) -> bool {
        let mut why = String::new();
        if self.watch.is_none() {
            let distro = crate::upkeep::distro_disk(&cfg.wsl.distro).map(|d| d.0);
            let w = [distro, cfg.class.iter().any(|c| c.windows).then(|| cfg.win.dir.replace('/', "\\"))];
            log!("disks watched: {:?} and where jobs write: distro {:?}, Windows {:?}", cfg.disk_watch, w[0], w[1]);
            self.watch = Some(w);
        }
        // The places the pool itself writes to are looked at without being named, each for
        // the jobs that write there.
        let floor = cfg.host.free_floor_mb;
        for side in 0..2 {
            let was = std::mem::take(&mut self.short[side]);
            self.short[side] = short_of(self.watch.as_ref().and_then(|w| w[side].as_deref()), floor, &|p| winsys::free_disk_mb(p));
            if self.short[side] != was && (was.is_empty() || self.short[side].is_empty()) {
                log!("{} jobs: {}", if side == 1 { "Windows" } else { "distro" }, if self.short[side].is_empty() { "the drive has room again" } else { self.short[side].as_str() });
            }
        }
        if !self.short[1].is_empty() {
            self.reclaim_win(cfg, floor);
        }
        if !self.short[0].is_empty() {
            self.reclaim_distro(cfg, floor, facts, linger);
        } else {
            self.compact_wait = None;
        }
        for p in &cfg.disk_watch {
            if let Some(f) = winsys::free_disk_mb(p) {
                if f < cfg.host.free_floor_mb {
                    why = format!("disk {p} free {f} MB < {}", cfg.host.free_floor_mb);
                }
            }
        }
        if let Some(m) = (self.host_mem.0)() {
            if m < cfg.host.host_mem_floor_mb {
                why = format!("host memory available {m} MB < {}", cfg.host.host_mem_floor_mb);
            }
        }
        self.closed_why = why.clone();
        if why.is_empty() {
            return true;
        }
        if mono() >= self.last_log + 60 {
            self.last_log = mono();
            log!("admission closed: {why}");
        }
        false
    }
}

/// What the pool knows about the drives jobs write to, and the background removals that keep
/// them from filling.
pub(super) struct Reclaim {
    pub(super) image: Option<Arc<ImageLock>>,
    /// The places whose free space is looked at before a job starts.
    pub(super) watch: Option<[Option<String>; 2]>,
    /// Why the distro ([0]) or Windows ([1]) takes no job: its drive is short of space.
    pub(super) short: [String; 2],
    /// Idle Windows slots are being emptied in the background.
    pub(super) reclaiming: Arc<AtomicBool>,
    /// The distro's drive is being reclaimed on a worker.
    pub(super) distro_run: Option<Worker<Result<String, String>>>,
    /// Why the last attempt to compact the image could not proceed while the drive is short.
    pub(super) compact_wait: Option<String>,
    /// The distro takes no job: set before anything stops it, lifted when its guest is synced again after the work.
    pub(super) closed: wsl::DistroHold,
    /// The worker ended and the pool has not yet taken it up (`take_ended`).
    pub(super) ended: bool,
    /// An earlier run closed the distro, and what it started for that (`diskpart`) still runs (`distro.rs`).
    pub(super) holder: Option<super::distro::ClosedRecord>,
    /// When the pool last stopped the distro, seconds since 1970 (kept in the state folder, `distro.rs`); None: never.
    pub(super) last_stop: wsl::LastStop,
    /// Last restart refusal logged, independent of the compaction reason.
    pub(super) restart_refusal: Option<String>,
    /// When idle Windows slots may next be emptied.
    pub(super) win_at: u64,
    /// When the distro's disk may next be reclaimed.
    pub(super) distro_at: u64,
    /// Why the machine takes no new job now (disk, memory); empty when it does.
    pub(super) closed_why: String,
    pub(super) last_log: u64,
    /// What the last whole look at the drives said: kept for a pass in which the look cannot be made.
    pub(super) last_ok: bool,
    /// Free memory of the machine (see `HostMem`).
    pub(super) host_mem: HostMem,
}

impl Reclaim {
    pub(super) fn new() -> Reclaim {
        Reclaim { image: None, watch: None, short: [String::new(), String::new()], reclaiming: Arc::new(AtomicBool::new(false)), distro_run: None, compact_wait: None, closed: wsl::DistroHold::default(), ended: false, holder: None, last_stop: wsl::LastStop::default(), restart_refusal: None, win_at: 0, distro_at: 0, closed_why: String::new(), last_log: 0, last_ok: true, host_mem: HostMem::machine() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_compaction_escapes_the_launchers_kill_on_close_job() {
        use crate::prog::{fake::{always, Answer}, Prog};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        // Only a copy of this test process can take a job of its own. The other tests share a process.
        if std::env::var_os("CI_POOL_TEST_COMPACT_JOB").is_none() {
            let dir = std::env::temp_dir().join(format!("cipool-compact-job-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let copy = std::env::temp_dir().join(dir.join("test-program.exe"));
            std::fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
            let out = crate::prog::other(copy)
                .args(["--exact", std::thread::current().name().unwrap(), "--nocapture", "--test-threads=1"])
                .env("CI_POOL_TEST_COMPACT_JOB", "1").output().unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && text.contains("1 passed"), "{text}{}", String::from_utf8_lossy(&out.stderr));
            return;
        }

        // Match update::proc::Job::new. The OS closes the sole handle when this child exits,
        // after the test harness has reported the result. Closing it sooner would kill this test.
        // SAFETY: the job has no name or security attributes, limits is a plain structure of
        // the stated size, and GetCurrentProcess returns a valid pseudo-handle.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            assert!(!job.is_null(), "{}", std::io::Error::last_os_error());
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            let ok = SetInformationJobObject(job, JobObjectExtendedLimitInformation, std::ptr::addr_of!(limits).cast(), std::mem::size_of_val(&limits) as u32);
            assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
            assert_ne!(AssignProcessToJobObject(job, GetCurrentProcess()), 0, "{}", std::io::Error::last_os_error());
        }
        let total_processes = || {
            // SAFETY: null selects our immediate job. The output buffer has the requested type and size.
            unsafe {
                let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
                let ok = QueryInformationJobObject(std::ptr::null_mut(), JobObjectBasicAccountingInformation, std::ptr::addr_of_mut!(info).cast(), std::mem::size_of_val(&info) as u32, std::ptr::null_mut());
                assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
                info.TotalProcesses
            }
        };
        let before = total_processes();
        let limit = Duration::from_secs(10);
        let mut ordinary = crate::prog::other(crate::prog::system_tool("cmd.exe"));
        ordinary.args(["/C", "exit 0"]);
        assert_eq!(crate::util::run_limited(ordinary, None, limit).unwrap().code, Some(0));
        let after = total_processes();
        assert!(after > before, "ordinary children must join the launcher job");
        let _fake = always(Prog::Diskpart, Answer::ok("done"));
        let pid = std::cell::Cell::new(0);
        let result = crate::util::run_compaction("compact.txt", limit, &|id| {
            pid.set(id);
            Ok(())
        }).unwrap();
        assert_eq!(result.code, Some(0));
        assert_ne!(pid.get(), 0);
        assert_eq!(total_processes(), after, "compaction must never join the job that closes on handover");
    }

    #[test]
    fn draining_does_not_boot_the_distro_under_compaction_to_release_a_claim() {
        let (mut pool, dir) = test_pool("drain-compacting");
        pool.cfg.repos.clear();
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let (go, hold) = mpsc::channel::<()>();
        compact(&mut pool, &mut None, move |_| {
            hold.recv().unwrap();
            String::new()
        });
        assert!(pool.reclaim.distro_busy());
        let _w = crate::prog::fake::always(crate::prog::Prog::Wsl, crate::prog::fake::Answer::ok(""));
        pool.drain = true;
        pool.shutdown();
        go.send(()).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(crate::prog::fake::started(crate::prog::Prog::Wsl), 0);
    }

    #[test]
    fn compacting_the_distros_image_runs_on_a_worker_and_the_loop_and_the_status_go_on_meanwhile() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("reclaim-worker");
        let (go, hold) = mpsc::channel::<()>();
        let mut linger = None;
        let t0 = Instant::now();
        // Before: the guest's removal and `diskpart` (up to half an hour) ran on the loop's own thread, and nothing else was done meanwhile.
        compact(&mut pool, &mut linger, move |_closed| {
            let _ = hold.recv();
            "reclaim distro freed_mb=1 slots=0 busy=0 image_mb=5 -> 4 drive_free_mb=9 D:\\x".to_string()
        });
        assert!(t0.elapsed() < Duration::from_secs(3) && pool.reclaim.distro_busy());
        // A second look while it runs starts nothing more, even when its time has come.
        pool.reclaim.distro_at = 0;
        compact(&mut pool, &mut linger, |_| panic!("a second compacting while the first runs"));
        assert!(pool.reclaim.distro_busy());
        // Nothing starts the distro while its image is compacted: the link is not synced (that would reach the distro: no fake is here).
        pool.guest.ok = false;
        pool.guest.retry = 0;
        pool.guest_due();
        assert_eq!(pool.guest.fails, 0);
        // The status is written meanwhile and says what runs.
        let v = pool.write_status();
        assert_eq!(v["running"][0]["what"], "compacting the disk image of the distro");
        go.send(()).unwrap();
        let t1 = Instant::now();
        while pool.reclaim.distro_busy() && t1.elapsed() < Duration::from_secs(20) {
            pool.reclaim.poll_distro(&dir.to_string_lossy());
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!pool.reclaim.distro_busy(), "what the worker said is taken up and the distro is free for the rest again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The compacting of the distro's image, started the way the pool starts it, with `work` on the worker.
    fn compact(pool: &mut Pool, linger: &mut Option<Child>, work: impl FnOnce(wsl::Closed) -> String + Send + 'static) {
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let (dir, facts) = (pool.cfg.state_dir.clone(), pool.stop_facts(0));
        pool.reclaim.reclaim_distro_with(&dir, facts, linger, "d".into(), move |closed| Ok(work(closed)));
    }

    fn queued(id: u64) -> QueuedJob {
        QueuedJob { repo: "o/a".into(), job_id: id, name: "j".into(), labels: vec!["self-hosted".into()], queued_at: now(), outside: false, urgent: false, size_key: String::new() }
    }

    #[test]
    fn jobs_of_the_distro_wait_while_its_image_is_compacted_though_the_drive_shows_room_again() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("reclaim-hold");
        pool.cfg.host.host_mem_floor_mb = 0;
        let (go, hold) = mpsc::channel::<()>();
        let mut linger = None;
        compact(&mut pool, &mut linger, move |_closed| {
            let _ = hold.recv();
            "reclaim distro done".to_string()
        });
        assert!(pool.reclaim.distro_busy());
        // Before: the drive's own reading is what held the jobs, and it clears as soon as anything frees space (the trim in the distro, a
        // person, the Windows reclaim) while the worker still stops the distro: a job that started then was ended by the stop.
        assert!(pool.reclaim.short[0].is_empty());
        pool.guest.ok = true;
        pool.plan_and_launch(&[queued(5)], &HashSet::new(), true);
        let said = pool.admit.waits.get(&5).cloned().unwrap_or_default();
        assert!(said.contains("being compacted"), "the job waits and says why: {said:?}");
        assert_eq!(pool.admit.seq, 0, "no runner was made for it");
        go.send(()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_distro_stays_closed_after_the_worker_stopped_it_until_its_guest_is_synced_and_the_claim_made_again() {
        use crate::prog::fake::{always, started, Answer};
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("reclaim-resync");
        pool.cfg.win.dir = dir.join("win").to_string_lossy().into_owned();
        let _w = always(crate::prog::Prog::Wsl, Answer::ok(&format!("proto={}", wsl::PROTO)));
        pool.guest.ok = true;
        // The owner file lives in /run of the distro: this is what the pool holds of it.
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let cfg = pool.cfg.clone();
        let mut linger = None;
        compact(&mut pool, &mut linger, move |closed| {
            wsl::terminate_distro(&cfg, &closed.stop(wsl::Sessions::Count(0)).unwrap()).unwrap();
            "reclaim distro stopped it".to_string()
        });
        let t = Instant::now();
        while pool.reclaim.distro_busy() && t.elapsed() < Duration::from_secs(20) {
            pool.poll_distro();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!pool.reclaim.distro_busy());
        assert_eq!(started(crate::prog::Prog::Wsl), 1, "the distro was stopped once");
        // Before: the claim stayed in the pool's mind though the distro's /run was emptied by the stop, and a second install could take it.
        assert!(pool.guest.owned.is_none() && !pool.guest.ok, "what was claimed in the distro is gone with it");
        assert_eq!(pool.reclaim.closed.why(), Some(wsl::DistroClosed::Compacting), "not open to jobs before its guest is synced");
        pool.plan_and_launch(&[queued(5)], &HashSet::new(), true);
        assert_eq!(pool.admit.seq, 0);
        // The next pass syncs the guest, makes the claim again, and only then opens the distro.
        pool.guest_due();
        assert!(pool.guest.ok && pool.guest.owned.is_some(), "{}", pool.guest.msg);
        assert_eq!(pool.reclaim.closed.why(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restart_of_the_distro_closes_it_before_the_stop_and_forgets_the_claim() {
        use crate::prog::fake::{queue, Answer};
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("reclaim-restart");
        pool.cfg.win.dir = dir.join("win").to_string_lossy().into_owned();
        // The guest does not answer twice in a row and nothing runs in it: the pool restarts the distro (the restart itself is answered).
        let _w = queue(crate::prog::Prog::Wsl, vec![Answer::fail(1, "Wsl/Service/E_UNEXPECTED"), Answer::ok("guest-sessions sessions=0"), Answer::ok("")]);
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        pool.guest.fails = 1;
        pool.sync_guest();
        assert_eq!(pool.reclaim.closed.why(), Some(wsl::DistroClosed::Restarting));
        assert!(pool.guest.owned.is_none() && !pool.guest.ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_sessions_leave_the_previous_stop_intact_and_do_not_delay_a_restart() {
        let (mut pool, dir) = crate::supervisor::test_pool("reclaim-sessions");
        let file = dir.join("distro-stopped.json");
        std::fs::write(&file, br#"{"at":123}"#).unwrap();
        assert!(pool.reclaim.restore(&pool.cfg.state_dir).is_empty());
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        pool.reclaim.reclaim_distro_with(&pool.cfg.state_dir, pool.stop_facts(0), &mut None, "d".into(), |closed| {
            closed.stop(wsl::Sessions::Count(2)).map(|_| panic!("other sessions must prevent a stop"))
        });
        let start = Instant::now();
        while pool.reclaim.distro_busy() && start.elapsed() < Duration::from_secs(20) {
            pool.poll_distro();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(pool.write_status()["distro_compact_wait"].as_str().unwrap().contains("2 commands"));
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        assert!(wsl::may_stop_distro(wsl::DistroClosed::Restarting, &pool.stop_facts(0).with_sessions(wsl::Sessions::Count(0))).is_ok());
        assert_eq!(std::fs::read(file).unwrap(), br#"{"at":123}"#);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_worker_that_could_not_be_started_leaves_the_distro_open_and_nothing_written_and_is_tried_again_later() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("reclaim-nothread");
        let mut linger = None;
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        // Before: `thread::spawn` panicked, with the hold already set (or the distro stopped for nothing).
        crate::supervisor::worker::NO_THREAD.with(|n| n.set(true));
        compact(&mut pool, &mut linger, move |_| {
            flag.store(true, Ordering::SeqCst);
            String::new()
        });
        crate::supervisor::worker::NO_THREAD.with(|n| n.set(false));
        assert!(!ran.load(Ordering::SeqCst), "the work did not run");
        assert_eq!((pool.reclaim.closed.why(), pool.reclaim.distro_busy()), (None, false), "the distro is open to jobs");
        assert!(!dir.join(crate::supervisor::distro::CLOSED_FILE).exists(), "and what was written for the closing is taken back");
        assert!(!dir.join("distro-stopped.json").exists());
        assert!(wsl::may_stop_distro(wsl::DistroClosed::Restarting, &pool.stop_facts(0).with_sessions(wsl::Sessions::Count(0))).is_ok());
        assert!(pool.reclaim.distro_at > mono(), "it is tried again after its wait, not at every pass");
        // The same for the workers nobody sets anything up for: it reads as one that ended without an answer.
        crate::supervisor::worker::NO_THREAD.with(|n| n.set(true));
        let w = Worker::start("looking", || 1u8);
        crate::supervisor::worker::NO_THREAD.with(|n| n.set(false));
        assert_eq!(w.poll(), Progress::Lost);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_flag_of_a_background_removal_is_cleared_when_it_ends_even_by_a_panic() {
        let flag = Arc::new(AtomicBool::new(false));
        assert!(!flag.swap(true, Ordering::SeqCst));
        let guard = Clears(flag.clone());
        // Before: the thread cleared it as its last line, so a panic in the removal left it set and the drive was never emptied again.
        let t = std::thread::spawn(move || {
            let _busy = guard;
            panic!("a build directory with a name nobody can read");
        });
        assert!(t.join().is_err());
        assert!(!flag.load(Ordering::SeqCst), "cleared by the end of the thread");
        flag.store(true, Ordering::SeqCst);
        drop(Clears(flag.clone()));
        assert!(!flag.load(Ordering::SeqCst), "and by the end of a removal that went well");
    }

    #[test]
    fn a_place_the_pool_writes_to_is_short_below_the_floor() {
        let free = |p: &str| (p != "Z:\\gone").then_some(3620u64);
        assert_eq!(short_of(Some("D:\\w"), 15000, &free), "disk D:\\w free 3620 MB < 15000");
        // Room enough, no such place, or a drive that cannot be read: nothing is held.
        assert_eq!((short_of(Some("D:\\w"), 3000, &free), short_of(None, 15000, &free), short_of(Some("Z:\\gone"), 15000, &free)), (String::new(), String::new(), String::new()));
    }

    #[test]
    fn a_short_distro_drive_is_reclaimed_once_the_timer_allows_and_nothing_runs() {
        // A short distro drive is reclaimed once the timer allows and nothing runs on either side.
        assert_eq!((distro_reclaim_due(900, 900), distro_reclaim_due(899, 900)), (true, false));
        assert_eq!((distro_reclaim_need(15_000, 14_431), distro_reclaim_need(15_000, 18_750), distro_reclaim_need(15_000, 30_000)), (4_319, 0, 0));
    }
}
