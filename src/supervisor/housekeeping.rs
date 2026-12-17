use super::*;

pub(super) const REAP_EVERY_SECS: u64 = 300;

/// The health check is driven by work, not by a clock: it runs when the pool goes quiet after
/// jobs finished, since only then is there something new to look at. This is the shortest gap
/// between two checks, so a burst of small jobs is looked at once.
pub(super) const HEALTH_GAP_SECS: u64 = 600;
/// A change in what needs a person is posted at most this often.
pub(super) const NEED_GAP_SECS: u64 = 120;

impl Pool {
    /// The chores of the main loop, each under the concern it belongs to (see `contain.rs`): one
    /// that panics is left alone for a while and the others go on.
    pub(super) fn housekeeping(&mut self) {
        self.guard(Concern::Reruns, |p| p.keep_runs());
        self.guard(Concern::Cancel, |p| p.cancel_replaced_due());
        self.guard(Concern::Limits, |p| p.close_jobs_over_their_limits());
        self.guard(Concern::Reclaim, |p| p.poll_distro());
        if self.guest.owned.is_some() {
            self.guard(Concern::Leftovers, |p| p.earlier_units_due());
        }
        self.guard(Concern::Housekeeping, |p| p.chores());
    }

    /// What is waiting to be acted on, and the test history, are written.
    fn keep_runs(&mut self) {
        self.save_carry();
        if self.ledger.flush(false) {
            // The test history file read again: the runs whose results wait in it are new to this run.
            self.reruns.tests.adopt(&self.ledger);
        }
    }

    /// Replaced runs that were put off are looked for now.
    fn cancel_replaced_due(&mut self) {
        let due: Vec<String> = self.listen.replaced.due.iter().filter(|(_, at)| mono() >= **at).map(|(r, _)| r.clone()).collect();
        for repo in due {
            self.listen.cancel_replaced(self.cfg.host.cancel_replaced, self.cfg.host.cancel_replaced_pushes, &self.gh, repo, false);
        }
        let again: Vec<String> = self.listen.replaced.again.iter().filter(|(_, at)| mono() >= **at).map(|(r, _)| r.clone()).collect();
        for repo in again {
            self.listen.replaced.again.remove(&repo);
            self.listen.cancel_replaced(self.cfg.host.cancel_replaced, self.cfg.host.cancel_replaced_pushes, &self.gh, repo, false);
        }
    }

    /// A runner that waited for its job too long is closed; one that ran past its limit is killed. Each job is its
    /// own item: one that cannot be dealt with is set aside (`aside.rs`) and the others are looked at all the same.
    fn close_jobs_over_their_limits(&mut self) {
        let (idle_limit, grace) = (self.cfg.host.idle_kill_secs + 15, self.cfg.host.kill_grace_secs);
        let ids: Vec<u64> = self.jobs.keys().copied().collect();
        for id in ids {
            self.guard_item(Concern::Limits, &format!("job {id}"), |p| p.hold_to_its_limits(id, mono(), idle_limit, grace, &|cfg, j, id| {
                winsys::kill_pid(j.pid);
                wsl::stop_unit(cfg, id)
            }));
        }
    }

    /// One job against its limits. `stop` ends it (the process and its unit; false: it could not be asked now); the job counts as
    /// killed only once that was asked, so a panic in it, or a stop that could not be made, leaves the job to be killed
    /// again, not running for ever as a job that already was.
    pub(super) fn hold_to_its_limits(&mut self, id: u64, at: u64, idle_limit: u64, grace: u64, stop: &dyn Fn(&Config, &Job, u64) -> bool) {
        let Some(j) = self.jobs.get_mut(&id) else { return };
        let age = at.saturating_sub(j.started);
        let busy = j.busy.load(Ordering::Relaxed);
        let now = over_limit(age, busy, j.stdin.is_some(), j.killed, j.max_secs, idle_limit, grace);
        if now.idle_close {
            log!("idle-close runner={} repo={}", j.name, j.repo);
            j.close_reason = Some("idle");
            j.stdin = None;
        }
        if now.kill {
            if j.say_kill() {
                log!("hard-kill runner={} repo={} pid={} age={age}s busy={busy}", j.name, j.repo, j.pid);
            }
            j.killed = stop(&self.cfg, j, id);
        }
    }

    fn chores(&mut self) {
        if self.admit.peaks_dirty {
            self.admit.peaks.save(&self.state_file("peaks.json"));
            self.admit.peaks_dirty = false;
        }
        if self.listen.times_dirty.swap(false, Ordering::Relaxed) {
            self.listen.times.lock().unwrap_or_else(|e| e.into_inner()).save(&self.state_file("times.json"));
        }
        // The issue is brought up to date when the pool goes quiet after jobs ran, and at once
        // when something starts or stops needing a person.
        let need_keys: Vec<String> = if self.cfg.health_repo.is_some() { crate::health::cmd::needs_now(&self.cfg).into_iter().map(|n| n.key).collect() } else { Vec::new() };
        let quiet = self.upkeep.jobs_since_health > 0 && self.jobs.is_empty() && mono() >= self.upkeep.last_health + HEALTH_GAP_SECS;
        if self.cfg.health_repo.is_some() && (quiet || (need_keys != self.upkeep.need_keys && mono() >= self.upkeep.last_need_post + NEED_GAP_SECS)) {
            if need_keys != self.upkeep.need_keys {
                self.upkeep.last_need_post = mono();
                self.upkeep.need_keys = need_keys;
            }
            self.upkeep.last_health = mono();
            self.upkeep.jobs_since_health = 0;
            // The pool's own client, so what GitHub says is unchanged costs nothing, and a run
            // looked at before costs no request at all (`Memo`).
            let (cfg, gh, memo) = (self.cfg.clone(), self.gh.clone(), self.upkeep.memo.clone());
            std::thread::spawn(move || {
                let _bg = crate::gh::background();
                let mut memo = memo.lock().unwrap_or_else(|e| e.into_inner());
                match crate::health::cmd::refresh(&cfg, &gh, 30, &mut memo) {
                    Ok(note) => log!("health: {note}"),
                    Err(e) => log!("health: {e}"),
                }
            });
        }
        if mono() >= self.upkeep.last_reap + REAP_EVERY_SECS {
            self.upkeep.last_reap = mono();
            self.reap_runners();
        }
    }

    /// A newer runner package is fetched, once no job runs, when GitHub refused the installed one.
    pub(super) fn runner_update_due(&mut self) {
        if self.admit.outdated && self.jobs.is_empty() && mono() >= self.admit.runner_try {
            self.admit.runner_try = mono() + 3600;
            let (cfg, gh) = (self.cfg.clone(), self.gh.clone());
            thread::spawn(move || {
                for step in [crate::upkeep::runner_update(&cfg, &gh, true), crate::winslot::runner_update(&cfg, &gh, true)] {
                    match step {
                        Ok(m) => log!("{m}"),
                        Err(e) => log!("runner update failed, next try in an hour: {e}"),
                    }
                }
            });
        }
    }

    /// `[update] auto`: with no job running, a look for a newer release about once an hour (a look that
    /// finds the last one under a day old does nothing); `update::auto_step` starts `ci-pool update`
    /// when there is one. Folders of versions no longer needed are swept once an hour.
    pub(super) fn update_due(&mut self) {
        if self.cfg.update.auto && self.jobs.is_empty() && mono() >= self.upkeep.update_try {
            self.upkeep.update_try = mono() + 3600;
            let (cfg, path) = (self.cfg.clone(), self.conf.path.clone());
            thread::spawn(move || match crate::update::auto_step(&cfg, &path) {
                Ok(m) if m.is_empty() => {}
                Ok(m) => log!("{m}"),
                Err(e) => log!("update check failed, next try in an hour: {e}"),
            });
        }
        if let Err(e) = crate::update::sweep_hourly(Path::new(&self.conf.path).parent().unwrap_or(Path::new(".")), &self.cfg.state_dir) {
            log!("version cleanup failed: {e}");
        }
    }

    pub(super) fn reap_runners(&self) {
        // Organization scale sets are left out: GitHub removes their offline single-use runners itself.
        for repo in &self.cfg.repos {
            let Ok(rs) = self.gh.runners(repo) else { continue };
            for r in rs.iter().filter(|r| r.name.starts_with(&self.cfg.wsl.name_prefix) && !self.jobs.values().any(|j| j.name == r.name)) {
                match self.gh.delete_runner(repo, r.id) {
                    Ok(()) => log!("reaped runner {} in {repo} status={} busy={}", r.name, r.status, r.busy),
                    Err(e) => log!("reap {} in {repo}: {e}", r.name),
                }
            }
        }
    }

    /// On shutdown only this supervisor's outstanding distro jobs may be stopped. A drain has
    /// none. Even releasing the claim would boot a stopped distro while its image is compacted.
    pub(super) fn release_guest(&mut self) {
        let Some(me) = self.guest.owned.take() else { return };
        if self.distro_reachable().is_err() {
            return;
        }
        let units: Vec<_> = self.jobs.iter()
            .filter(|(_, j)| self.cfg.class.get(j.class).is_some_and(|c| !c.windows))
            .map(|(id, _)| format!("cp-{id}.service"))
            .collect();
        if let Err(e) = wsl::stop_named_units(&self.cfg, &units) {
            log!("stop remaining job units: {e}");
        }
        if let Err(e) = wsl::release_distro(&self.cfg, &me) {
            log!("cannot release the distro: {e}");
        }
    }

    /// Only `ci-pool cleanup` asks for every job unit in the distro and the pool's runners to go.
    pub(super) fn cleanup(&self) {
        match wsl::vm_running(&self.cfg) {
            Err(e) => log!("cannot check for leftover units: {e}"),
            Ok(true) if !wsl::stop_units(&self.cfg) => log!("stop leftover units failed"),
            Ok(_) => {}
        }
        self.reap_runners();
    }

    /// At start: only what is provably left over is stopped, a unit with no runner process in it.
    /// A unit a runner still lives in belongs to a job an earlier supervisor started, which may
    /// still be finishing; it is not this program's to kill (a runner GitHub still calls busy is
    /// not removed either: GitHub refuses). Such a job ends by itself (its slot reads the end of
    /// its input as "stop"), and the unit goes with it.
    pub(super) fn cleanup_orphans(&mut self) {
        self.look_for_earlier_units();
        self.reap_runners();
    }
}

/// What a job's age says to do about it.
#[derive(Debug, PartialEq)]
pub(super) struct OverLimit {
    pub(super) idle_close: bool,
    pub(super) kill: bool,
}

/// A runner that has not got its job after `idle_limit` seconds is closed; one past its time (`max_secs` when it works, else the idle
/// limit) and the grace is killed, once.
pub(super) fn over_limit(age: u64, busy: bool, has_stdin: bool, killed: bool, max_secs: u64, idle_limit: u64, grace: u64) -> OverLimit {
    let limit = if busy { max_secs } else { idle_limit } + grace;
    OverLimit { idle_close: has_stdin && !busy && age > idle_limit, kill: !killed && age > limit }
}

/// When the periodic chores last ran.
pub(super) struct Upkeep {
    pub(super) last_reap: u64,
    pub(super) last_health: u64,
    /// What needed a person when the health issue was last brought up to date.
    pub(super) need_keys: Vec<String>,
    pub(super) last_need_post: u64,
    pub(super) jobs_since_health: u64,
    /// When the supervisor last looked for a newer release (monotonic seconds; 0: not yet).
    pub(super) update_try: u64,
    /// The jobs the health report read of finished runs.
    pub(super) memo: Arc<Mutex<crate::health::cmd::Memo>>,
}

impl Upkeep {
    pub(super) fn new() -> Upkeep {
        Upkeep { last_reap: mono(), last_health: 0, need_keys: Vec::new(), last_need_post: 0, jobs_since_health: 0, update_try: 0, memo: Arc::new(Mutex::new(crate::health::cmd::Memo::new(crate::health::cmd::MEMO_RUNS))) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prog::{fake::{queue, started, Answer}, Prog};

    fn busy_distro(pool: &Pool) -> crate::prog::fake::Faked {
        queue(Prog::Wsl, vec![Answer::ok(&pool.cfg.wsl.distro), Answer::ok("up 500\ncp-42.service 1000000 0\n---\ncp-42.service Runner.Worker\n"), Answer::ok("")])
    }

    #[test]
    fn draining_leaves_a_rivals_busy_unit_to_its_supervisor() {
        let (mut pool, dir) = test_pool("drain-rival");
        pool.cfg.repos.clear();
        pool.guest.rival = Some(wsl::Owner { state_dir: "other-state".into(), pid: std::process::id(), since: now() });
        pool.drain = true;
        let _w = busy_distro(&pool);
        pool.shutdown();
        let calls = started(Prog::Wsl);
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(calls, 0, "a supervisor with no claim must not list or stop the other supervisor's jobs");
    }

    #[test]
    fn draining_an_owned_distro_only_releases_its_claim() {
        let (mut pool, dir) = test_pool("drain-owner");
        pool.cfg.repos.clear();
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        pool.drain = true;
        let _w = crate::prog::fake::always(Prog::Wsl, Answer::ok(""));
        pool.shutdown();
        std::fs::remove_dir_all(dir).unwrap();
        assert!(pool.guest.owned.is_none());
        assert_eq!(started(Prog::Wsl), 1, "release the claim without sweeping earlier jobs");
    }

    #[test]
    fn a_forced_stop_only_requests_units_for_its_own_distro_jobs() {
        let (mut pool, dir) = test_pool("stop-owned");
        let _w = crate::prog::fake::always(Prog::Wsl, Answer::ok(""));
        pool.cfg.class[0].windows = false;
        pool.jobs.insert(7, Job::for_test("cp-7", 7, Arc::new(AtomicBool::new(true))));
        pool.jobs.get_mut(&7).unwrap().class = 0;
        pool.release_guest();
        assert_eq!(started(Prog::Wsl), 0, "no claim");
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        pool.release_guest();
        assert_eq!(started(Prog::Wsl), 2, "stop our unit and release our claim");
        pool.cfg.class[0].windows = true;
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        pool.release_guest();
        assert_eq!(started(Prog::Wsl), 3, "a Windows job has no distro unit");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_cleanup_still_stops_the_listed_job_units() {
        let (mut pool, dir) = test_pool("cleanup-explicit");
        pool.cfg.repos.clear();
        let _w = busy_distro(&pool);
        pool.cleanup();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(started(Prog::Wsl), 3, "check the distro, list units and stop the job unit");
    }

    #[test]
    fn a_runner_with_no_job_is_closed_after_its_wait_and_one_over_its_time_is_killed_once() {
        // idle: 100 s of waiting, 30 s of grace
        assert_eq!(over_limit(100, false, true, false, 900, 100, 30), OverLimit { idle_close: false, kill: false });
        assert_eq!(over_limit(101, false, true, false, 900, 100, 30), OverLimit { idle_close: true, kill: false });
        assert_eq!(over_limit(131, false, false, false, 900, 100, 30), OverLimit { idle_close: false, kill: true }, "closed already (no stdin), and past the grace");
        // working: its own time, plus the grace
        assert_eq!(over_limit(930, true, true, false, 900, 100, 30), OverLimit { idle_close: false, kill: false });
        assert_eq!(over_limit(931, true, true, false, 900, 100, 30), OverLimit { idle_close: false, kill: true });
        assert!(!over_limit(5000, true, true, true, 900, 100, 30).kill, "once");
    }

    #[test]
    fn a_job_counts_as_killed_only_after_the_stop_was_asked_and_one_that_cannot_be_stopped_does_not_hold_the_others_back() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("limits");
        let busy = Arc::new(AtomicBool::new(true));
        for id in [1u64, 2, 3] {
            let mut j = Job::for_test(&format!("cp-{id}"), 4_000_000 + id as u32, busy.clone());
            j.max_secs = 10;
            j.started = 0;
            pool.jobs.insert(id, j);
        }
        let stopped = std::cell::RefCell::new(Vec::new());
        // Before: `killed` was set first, so a stop that panicked left a job marked killed that nobody had stopped, and it ran for ever.
        let ids: Vec<u64> = vec![1, 2, 3];
        for id in ids {
            pool.guard_item(Concern::Limits, &format!("job {id}"), |p| {
                p.hold_to_its_limits(id, 10_000, 105, 30, &|_, _, id| {
                    if id == 2 {
                        panic!("the unit is gone")
                    }
                    stopped.borrow_mut().push(id);
                    true
                })
            });
        }
        assert_eq!(*stopped.borrow(), vec![1, 3], "the jobs after the one that could not be stopped were looked at");
        assert_eq!((pool.jobs[&1].killed, pool.jobs[&2].killed, pool.jobs[&3].killed), (true, false, true));
        let f = pool.contain.of(Concern::Limits);
        assert_eq!((f.failures, f.due(mono())), (0, true), "the part is not failed");
        assert!(!pool.contain.items.due(Concern::Limits, "job 2", mono()), "that job waits on its own");
        // Its wait over, it is stopped.
        pool.contain.items.expire(Concern::Limits, "job 2");
        pool.guard_item(Concern::Limits, "job 2", |p| p.hold_to_its_limits(2, 10_000, 105, 30, &|_, _, id| {
            stopped.borrow_mut().push(id);
            true
        }));
        assert_eq!((stopped.borrow().clone(), pool.jobs[&2].killed), (vec![1, 3, 2], true));
        // A stop that could not be made (too many are under way) is not a job that was killed: it is asked again at the next pass.
        pool.jobs.get_mut(&1).unwrap().killed = false;
        pool.guard_item(Concern::Limits, "job 1", |p| p.hold_to_its_limits(1, 10_000, 105, 30, &|_, _, _| false));
        assert!(!pool.jobs[&1].killed);
        // And it is said once: the next passes ask again and the log does not repeat it.
        let j = pool.jobs.get_mut(&1).unwrap();
        j.kill_said = false;
        assert!(j.say_kill() && !j.say_kill() && !j.say_kill());
        pool.jobs.get_mut(&1).unwrap().kill_said = false;
        let asked = std::cell::Cell::new(0);
        for _ in 0..3 {
            pool.guard_item(Concern::Limits, "job 1", |p| p.hold_to_its_limits(1, 10_000, 105, 30, &|_, _, _| {
                asked.set(asked.get() + 1);
                false
            }));
        }
        assert_eq!((asked.get(), pool.jobs[&1].kill_said, pool.jobs[&1].killed), (3, true, false), "asked at every pass, said once");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
