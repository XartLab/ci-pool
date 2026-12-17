//! Job units an earlier supervisor left in the distro. A supervisor that ends (or is killed) ends its
//! jobs by closing their input: each slot reads that as "stop" and its unit goes with it. Until it has,
//! a runner may still be finishing in a unit that no supervisor owns, using memory the budget does not
//! know of. At start the units are listed (on a worker: a hung listing is a wait of its own, not of the
//! loop; one that fails is asked again after a growing wait, six times): a unit of the pool's own name
//! (`cp-<digits>.service`) with no runner process in it that is old enough is stopped (a slot that has
//! not started its runner yet is young, and left alone). A unit with a runner is never stopped, it is
//! not this program's to kill: it is shown (`status.json`, `doctor`) and its memory counts against the
//! budget until it ends by itself.

use super::*;
use crate::wsl::JobUnit;

/// A unit with no runner process in it is a slot that did not start one only once it is this old.
pub(super) const ORPHAN_MIN_AGE_SECS: u64 = 120;
/// How often the units that are left are looked at again.
pub(super) const LOOK_EVERY_SECS: u64 = 30;
/// What a unit counts for when the guest does not say how much memory it holds.
pub(super) const UNKNOWN_UNIT_MB: u64 = 1024;
/// A first look that fails is tried again this many times in all, after 30 s, 60 s, 120 s, 240 s and 480 s (the wait is at most
/// 10 minutes), then given up for a while: it is tried again every `GAVE_UP_RETRY_SECS`, and until one comes whole `status.json` says so.
pub(super) const FIRST_LOOK_TRIES: u32 = 6;
/// After the tries are used up, the look is made again this often.
pub(super) const GAVE_UP_RETRY_SECS: u64 = 1800;

/// How long to wait after the `n`-th failed first look.
pub(super) fn first_retry_secs(n: u32) -> u64 {
    (LOOK_EVERY_SECS << n.saturating_sub(1).min(5)).min(600)
}

/// A unit of an earlier supervisor that is still there.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct LeftUnit {
    pub(super) name: String,
    pub(super) mem_mb: u64,
    /// When this supervisor first saw it (monotonic seconds).
    pub(super) first_seen: u64,
    /// Whether a runner lives in it.
    pub(super) runner: bool,
}

/// What to do after a look at the units.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Decision {
    /// To stop now, with why.
    pub(super) stop: Vec<(LeftUnit, &'static str)>,
    /// Still there, and counted.
    pub(super) keep: Vec<LeftUnit>,
}

/// What a look at `listing` at `at` comes to. `known`: the units seen before (the first look has none and takes the units of the
/// listing that were started before this supervisor did: `floor` is the id (a time in ms, times 100) this supervisor's own units begin
/// at; a later look follows only the ones seen, so a unit of a job this supervisor started is never taken for an earlier one). Only a
/// unit of the pool's own name is ever in a decision. Pure.
pub(super) fn judge(listing: &[JobUnit], known: &[LeftUnit], first_look: bool, floor: u64, at: u64) -> Decision {
    let mut d = Decision::default();
    for u in listing.iter().filter(|u| wsl::is_job_unit(&u.name)) {
        let before = known.iter().find(|k| k.name == u.name);
        if before.is_none() && (!first_look || wsl::unit_id(&u.name).is_some_and(|id| id >= floor)) {
            continue;
        }
        let first_seen = before.map(|k| k.first_seen).unwrap_or(at);
        let seen_for = at.saturating_sub(first_seen);
        // The guest's word for how long it has run, or ours for how long it has been here.
        let age = u.age_secs.map(|a| a.max(seen_for)).unwrap_or(seen_for);
        let held = LeftUnit { name: u.name.clone(), mem_mb: u.mem_mb.unwrap_or(UNKNOWN_UNIT_MB), first_seen, runner: u.runner };
        if !u.runner && age >= ORPHAN_MIN_AGE_SECS {
            d.stop.push((held, "no runner in it"));
        } else {
            d.keep.push(held);
        }
    }
    d
}

/// Where the look at start is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum First {
    /// Not looked at yet (or a look failed and waits to be asked again).
    Pending,
    Done,
    GaveUp,
}

/// What runs on a worker.
enum Run {
    Listing { worker: Worker<Result<Vec<JobUnit>, String>>, first: bool },
    /// `names` are being stopped: they stay counted until that is done.
    Stopping { worker: Worker<Result<(), String>>, names: Vec<String>, why: Vec<String> },
}

/// The sub-struct of `Pool` for the units of an earlier supervisor.
pub(super) struct Earlier {
    units: Vec<LeftUnit>,
    /// The next look (monotonic seconds).
    look_at: u64,
    first: First,
    first_fails: u32,
    /// What the last failed first look said, and when (seconds since 1970).
    last_err: String,
    last_err_at: u64,
    /// The id this supervisor's own units begin at.
    floor: u64,
    run: Option<Run>,
}

impl Default for Earlier {
    fn default() -> Earlier {
        Earlier { units: Vec::new(), look_at: 0, first: First::Done, first_fails: 0, last_err: String::new(), last_err_at: 0, floor: 0, run: None }
    }
}

impl Earlier {
    pub(super) fn new() -> Earlier {
        Earlier { floor: now_ms() * 100, ..Earlier::default() }
    }

    pub(super) fn count(&self) -> usize {
        self.units.len()
    }

    /// What they hold, in MB.
    pub(super) fn mem_mb(&self) -> u64 {
        self.units.iter().map(|u| u.mem_mb).sum()
    }

    pub(super) fn require_inventory(&mut self) {
        self.first = First::Pending;
        self.look_at = 0;
    }

    /// A look is to be started: the units are looked at again now and then, and the first look until it has been made.
    pub(super) fn due(&self, at: u64) -> bool {
        self.run.is_none() && (!self.units.is_empty() || matches!(self.first, First::Pending | First::GaveUp)) && at >= self.look_at
    }

    /// What `wsl::may_stop_distro` goes by: the units of earlier supervisors are known once the first look at them came whole (or none
    /// was needed: the distro was not running at start, and a stopped distro has no units); until then they are not.
    pub(super) fn leftovers(&self) -> wsl::Leftovers {
        if self.first == First::Done { wsl::Leftovers::Units(self.units.len()) } else { wsl::Leftovers::Unknown }
    }

    /// The first look is on its way: until it is back the units of earlier supervisors are not known, so no job starts in the
    /// distro (`Pool::distro_closed_words`; Windows jobs are not held). A look made again after the tries were used up is not that:
    /// the pool has gone on without it, and it holds nothing.
    pub(super) fn first_in_flight(&self) -> bool {
        self.first == First::Pending && matches!(self.run, Some(Run::Listing { first: true, .. }))
    }

    /// What `status.json` says when the first look could not be made (null: it was, or is still being tried): `doctor` and the
    /// overview say it, since what an earlier supervisor left is then not counted against the budget.
    pub(super) fn look_report(&self, at_mono: u64) -> serde_json::Value {
        if self.first != First::GaveUp {
            return serde_json::Value::Null;
        }
        serde_json::json!({"tries": self.first_fails, "last": self.last_err, "at": fmt_iso(self.last_err_at), "retry_in_secs": self.look_at.saturating_sub(at_mono)})
    }

    /// What they take of the budget, as jobs the scheduler counts: no repository, no class (the
    /// distro's side), the memory they hold.
    pub(super) fn as_live(&self) -> Vec<Live> {
        self.units.iter().map(|u| Live { repo: String::new(), labels: Vec::new(), class: usize::MAX, mem_mb: u.mem_mb, cpu_c: 0, starting: false }).collect()
    }

    /// What `status.json` says: null when none are left.
    pub(super) fn report(&self, at: u64) -> serde_json::Value {
        if self.units.is_empty() {
            return serde_json::Value::Null;
        }
        let oldest = self.units.iter().map(|u| at.saturating_sub(u.first_seen)).max().unwrap_or(0);
        let units: Vec<_> = self.units.iter().map(|u| serde_json::json!({"name": u.name, "seen_for_secs": at.saturating_sub(u.first_seen)})).collect();
        serde_json::json!({"count": self.units.len(), "with_runner": self.units.iter().filter(|u| u.runner).count(), "mem_mb": self.mem_mb(), "seen_for_secs": oldest, "units": units})
    }

    /// What is running for it, for the status.
    pub(super) fn running(&self, at: u64) -> Option<serde_json::Value> {
        match &self.run {
            Some(Run::Listing { worker, .. }) => Some(worker.running(at)),
            Some(Run::Stopping { worker, .. }) => Some(worker.running(at)),
            None => None,
        }
    }
}

#[cfg(test)]
impl Earlier {
    /// Tests: the first look is still to be made (as at the start of a pool whose distro runs).
    pub(super) fn mark_first_look_pending(&mut self) {
        self.first = First::Pending;
    }

    /// Tests: the first look came whole, and `n` units with a runner were left.
    pub(super) fn mark_first_look_done_with(&mut self, n: usize) {
        self.first = First::Done;
        self.units = (0..n).map(|i| LeftUnit { name: format!("cp-{}.service", 100 + i), mem_mb: 1, first_seen: 0, runner: true }).collect();
    }
}

impl Pool {
    /// Only a successful listing can rule out earlier units. Otherwise the worker looks for them.
    pub(super) fn look_for_earlier_units(&mut self) {
        match wsl::vm_running(&self.cfg) {
            Ok(false) => return,
            Ok(true) => {}
            Err(e) => log!("cannot tell whether the distro runs: {e}; checking its job units"),
        }
        self.earlier.require_inventory();
    }

    /// The chore: what a worker has to say is taken up, then the units that are left are looked at (again) when it is time:
    /// the ones that ended are forgotten, the ones that are orphans are stopped. Nothing here waits for the distro.
    pub(super) fn earlier_units_due(&mut self) {
        self.earlier_poll();
        if self.reclaim.distro_busy() || !self.earlier.due(mono()) {
            return;
        }
        let first = matches!(self.earlier.first, First::Pending | First::GaveUp);
        self.earlier.look_at = mono() + LOOK_EVERY_SECS;
        let cfg = self.cfg.clone();
        self.earlier.run = Some(Run::Listing { worker: Worker::start("looking at the job units of the distro", move || wsl::list_job_units(&cfg)), first });
    }

    fn earlier_poll(&mut self) {
        let Some(run) = self.earlier.run.take() else { return };
        match run {
            Run::Listing { worker, first } => match worker.poll() {
                Progress::Running => self.earlier.run = Some(Run::Listing { worker, first }),
                Progress::Done(Ok(Ok(listing))) => self.earlier_listed(listing, first),
                Progress::Done(Ok(Err(e))) => self.earlier_look_failed(e, first),
                Progress::Done(Err(p)) => self.earlier_look_failed(format!("panicked at {}: {}", p.at, p.message), first),
                Progress::Lost => self.earlier_look_failed("the look ended without an answer".into(), first),
            },
            Run::Stopping { worker, names, why } => match worker.poll() {
                Progress::Running => self.earlier.run = Some(Run::Stopping { worker, names, why }),
                Progress::Done(Ok(Ok(()))) => {
                    log!("stopped {} job unit(s) of an earlier supervisor: {}", names.len(), why.join(", "));
                    self.earlier.units.retain(|u| !names.contains(&u.name));
                }
                // Still there, so still counted, and asked again at the next look.
                Progress::Done(Ok(Err(e))) => log!("stop of {names:?} failed: {e}"),
                Progress::Done(Err(p)) => log!("stop of {names:?} panicked at {}: {}", p.at, p.message),
                Progress::Lost => log!("stop of {names:?} ended without an answer"),
            },
        }
    }

    fn earlier_listed(&mut self, listing: Vec<JobUnit>, first: bool) {
        if first {
            if self.earlier.first == First::GaveUp {
                log!("look for leftover units: it came whole after {} failed tries", self.earlier.first_fails);
            }
            self.earlier.first = First::Done;
            self.earlier.first_fails = 0;
            self.earlier.last_err.clear();
        }
        let d = judge(&listing, &self.earlier.units, first, self.earlier.floor, mono());
        self.earlier.units = d.keep.iter().chain(d.stop.iter().map(|(h, _)| h)).cloned().collect();
        if first && !self.earlier.units.is_empty() {
            log!("start: {} job unit(s) of an earlier supervisor are still ending; their {} MB count against the budget until they are gone", self.earlier.count(), self.earlier.mem_mb());
        }
        if !d.stop.is_empty() {
            let names: Vec<String> = d.stop.iter().map(|(h, _)| h.name.clone()).collect();
            let why: Vec<String> = d.stop.iter().map(|(h, why)| format!("{} ({why})", h.name)).collect();
            let (cfg, n) = (self.cfg.clone(), names.clone());
            self.earlier.run = Some(Run::Stopping { worker: Worker::start("stopping job units of an earlier supervisor", move || wsl::stop_named_units(&cfg, &n)), names, why });
        }
    }

    fn earlier_look_failed(&mut self, e: String, first: bool) {
        if !first {
            return log!("look at the units of an earlier supervisor failed: {e}");
        }
        self.earlier.first_fails += 1;
        self.earlier.last_err = e.clone();
        self.earlier.last_err_at = now();
        if self.earlier.first == First::GaveUp || self.earlier.first_fails >= FIRST_LOOK_TRIES {
            let again = self.earlier.first == First::GaveUp;
            self.earlier.first = First::GaveUp;
            self.earlier.look_at = mono() + GAVE_UP_RETRY_SECS;
            // Said when it is given up, and not at each look after: they come every half hour.
            if !again {
                log!("look for leftover units failed {} times: {e} | units an earlier supervisor left are not counted against the budget; it is tried again every {} min and `ci-pool doctor` says so meanwhile", self.earlier.first_fails, GAVE_UP_RETRY_SECS / 60);
            }
            return;
        }
        let wait = first_retry_secs(self.earlier.first_fails);
        self.earlier.look_at = mono() + wait;
        log!("look for leftover units failed (try {} of {FIRST_LOOK_TRIES}), again in {wait}s: {e}", self.earlier.first_fails);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prog::fake::{always, queue, started, Answer};
    use crate::prog::Prog;

    fn unit(name: &str, age: Option<u64>, mem: Option<u64>, runner: bool) -> JobUnit {
        JobUnit { name: name.into(), age_secs: age, mem_mb: mem, runner }
    }

    /// Ids above this are this supervisor's own.
    const FLOOR: u64 = 1_000_000;

    #[test]
    fn at_start_a_unit_with_no_runner_is_stopped_only_when_it_is_old_enough_and_one_with_a_runner_is_counted() {
        let listing = [unit("cp-1.service", Some(900), Some(3000), true), unit("cp-2.service", Some(400), None, false), unit("cp-3.service", Some(15), None, false), unit("cp-4.service", None, None, false)];
        let d = judge(&listing, &[], true, FLOOR, 1000);
        // Before: every unit with no runner process was stopped at once, a slot that had not started its runner yet too.
        assert_eq!(d.stop.iter().map(|(h, _)| h.name.as_str()).collect::<Vec<_>>(), vec!["cp-2.service"]);
        assert_eq!(d.keep.iter().map(|h| (h.name.as_str(), h.mem_mb)).collect::<Vec<_>>(), vec![("cp-1.service", 3000), ("cp-3.service", UNKNOWN_UNIT_MB), ("cp-4.service", UNKNOWN_UNIT_MB)]);
        // The young one and the one of no known age are looked at again, and are orphans once they have been here long enough.
        let later = judge(&listing, &d.keep, false, FLOOR, 1000 + ORPHAN_MIN_AGE_SECS);
        assert_eq!(later.stop.iter().map(|(h, _)| h.name.as_str()).collect::<Vec<_>>(), vec!["cp-3.service", "cp-4.service"]);
        assert_eq!(later.keep.iter().map(|h| h.name.as_str()).collect::<Vec<_>>(), vec!["cp-1.service"]);
    }

    #[test]
    fn a_unit_with_a_runner_is_never_stopped_by_its_age_and_one_of_this_supervisor_is_never_taken_for_an_earlier_one() {
        let first = [unit("cp-1.service", Some(100), Some(2048), true)];
        let held = judge(&first, &[], true, FLOOR, 1000).keep;
        assert_eq!(held.len(), 1);
        // Before: it was stopped five minutes after it was first seen. It is a job an earlier supervisor started, which may still be
        // finishing, and it is not this program's to kill: it is counted for as long as it is there.
        for later in [1000 + 300, 1000 + 3600, 1000 + 86_400] {
            let d = judge(&first, &held, false, FLOOR, later);
            assert_eq!((d.stop.len(), d.keep.len()), (0, 1), "at {later}");
        }
        // A unit that is in the listing but was not at the look at start belongs to a job started since.
        let mine = [unit("cp-1.service", Some(100), Some(2048), true), unit("cp-9.service", Some(1), None, false)];
        let d = judge(&mine, &held, false, FLOOR, 1100);
        assert_eq!((d.stop.len(), d.keep.iter().map(|h| h.name.as_str()).collect::<Vec<_>>()), (0, vec!["cp-1.service"]));
        // One that is gone from the listing is forgotten.
        assert_eq!(judge(&[], &held, false, FLOOR, 1100), Decision::default());
        // A first look that comes late (the first one failed and was asked again) does not take the units of jobs started since for
        // leftovers: their id is not below the one this supervisor began at.
        let late = [unit("cp-999999.service", Some(900), None, false), unit("cp-1000000.service", Some(900), None, false), unit("cp-1000007.service", Some(900), None, false)];
        let d = judge(&late, &[], true, FLOOR, 5000);
        assert_eq!(d.stop.iter().map(|(h, _)| h.name.as_str()).collect::<Vec<_>>(), vec!["cp-999999.service"], "only what is older than this supervisor");
    }

    #[test]
    fn only_a_unit_of_the_pools_own_name_is_ever_in_a_decision() {
        let listing = [unit("cp-enter-5.service", Some(900), None, false), unit("sshd.service", Some(900), None, false), unit("cp-*.service", Some(900), None, false), unit("--all", Some(900), None, false), unit("cp-7.service", Some(900), None, false)];
        let d = judge(&listing, &[], true, FLOOR, 1000);
        assert_eq!(d.stop.iter().map(|(h, _)| h.name.as_str()).collect::<Vec<_>>(), vec!["cp-7.service"]);
        assert!(d.keep.is_empty());
    }

    #[test]
    fn what_they_hold_counts_against_the_budget_and_is_said_in_the_status() {
        let mut e = Earlier::default();
        assert!(!e.due(0) && e.report(10).is_null() && e.as_live().is_empty());
        e.units = vec![LeftUnit { name: "cp-1.service".into(), mem_mb: 3000, first_seen: 100, runner: true }, LeftUnit { name: "cp-2.service".into(), mem_mb: 1024, first_seen: 160, runner: false }];
        e.look_at = 500;
        assert!(!e.due(499) && e.due(500));
        // The scheduler counts them as jobs on the distro's side: no repository, no class.
        let live = e.as_live();
        assert_eq!((live.len(), live.iter().map(|l| l.mem_mb).sum::<u64>(), live[0].class), (2, 4024, usize::MAX));
        let r = e.report(400);
        assert_eq!((r["count"].as_u64(), r["with_runner"].as_u64(), r["mem_mb"].as_u64(), r["seen_for_secs"].as_u64()), (Some(2), Some(1), Some(4024), Some(300)));
    }

    #[test]
    fn a_first_look_that_fails_is_asked_again_after_a_growing_wait_a_bounded_number_of_times() {
        assert_eq!((1..=7).map(first_retry_secs).collect::<Vec<_>>(), vec![30, 60, 120, 240, 480, 600, 600]);
    }

    /// What the look has to say, taken up (the worker is waited for).
    fn pump(pool: &mut Pool) {
        let t0 = Instant::now();
        loop {
            pool.earlier_poll();
            if pool.earlier.run.is_none() || t0.elapsed() > Duration::from_secs(30) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    const LISTING: &str = "up 5000\ncp-100.service 4000000000 2147483648\ncp-200.service 4000000000 1048576\n---\ncp-100.service  Runner.Listener\ncp-200.service  ci-pool\n";

    #[test]
    fn a_failed_running_list_keeps_earlier_units_unknown_until_the_worker_answers() {
        let (mut pool, dir) = crate::supervisor::test_pool("earlier-running-list");
        let _w = queue(Prog::Wsl, vec![Answer::fail(1, "Wsl/Service/E_UNEXPECTED"), Answer::ok(LISTING)]);
        pool.look_for_earlier_units();
        assert_eq!(pool.earlier.first, First::Pending);
        assert_eq!(pool.earlier.leftovers(), wsl::Leftovers::Unknown);
        assert!(wsl::may_stop_distro(wsl::DistroClosed::Restarting, &pool.stop_facts(0)).is_err());
        pool.earlier_units_due();
        pump(&mut pool);
        assert_eq!(pool.earlier.leftovers(), wsl::Leftovers::Units(2));
        assert_eq!(started(Prog::Wsl), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_first_look_that_fails_is_tried_again_and_a_listing_that_never_comes_whole_is_given_up_after_six() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("earlier-retry");
        // The look at the first start fails (the distro does not answer): before, nothing ever asked again.
        let _w = always(Prog::Wsl, Answer::fail(1, "Wsl/Service/E_UNEXPECTED"));
        pool.earlier.first = First::Pending;
        for n in 1..=FIRST_LOOK_TRIES {
            pool.earlier.look_at = 0;
            assert!(pool.earlier.due(mono()), "try {n}");
            pool.earlier_units_due();
            assert!(pool.earlier.run.is_some(), "the look is on a worker");
            pump(&mut pool);
            assert_eq!(pool.earlier.first_fails, n);
            if n < FIRST_LOOK_TRIES {
                assert_eq!(pool.earlier.first, First::Pending);
                let wait = pool.earlier.look_at.saturating_sub(mono());
                assert!(wait <= first_retry_secs(n) && wait + 3 >= first_retry_secs(n), "try {n}: asked again in {wait}s");
                assert!(!pool.earlier.due(mono()), "not before its wait is over");
            }
        }
        assert_eq!(pool.earlier.first, First::GaveUp);
        assert_eq!(started(Prog::Wsl), FIRST_LOOK_TRIES as usize);
        // Before: given up for good with nothing but a log line, and `doctor` read a null from the status. Now the status says so.
        let said = pool.earlier.look_report(mono());
        assert_eq!((said["tries"].as_u64(), said["last"].as_str().map(|l| l.contains("E_UNEXPECTED"))), (Some(6), Some(true)), "{said}");
        assert!(said["retry_in_secs"].as_u64().unwrap() > GAVE_UP_RETRY_SECS - 10, "{said}");
        assert_eq!(pool.write_status()["leftover_look"]["tries"], 6);
        // It is tried again every half hour, and the one that comes whole is taken like a first look: the units of the earlier
        // supervisor are found and counted, and the status stops saying it gave up.
        assert!(!pool.earlier.due(pool.earlier.look_at - 1) && pool.earlier.due(pool.earlier.look_at));
        let _w2 = always(Prog::Wsl, Answer::ok(LISTING));
        pool.earlier.look_at = 0;
        pool.earlier_units_due();
        assert!(pool.earlier.run.is_some() && !pool.earlier.first_in_flight(), "a look made after giving up holds no job");
        pump(&mut pool);
        assert_eq!((pool.earlier.first, pool.earlier.count()), (First::Done, 1), "cp-100 has a runner and stays counted; cp-200 has none and is old: stopped");
        assert!(pool.earlier.look_report(mono()).is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_retry_that_fails_again_after_giving_up_is_tried_again_in_half_an_hour_and_not_said_each_time() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("earlier-gaveup");
        let _w = always(Prog::Wsl, Answer::fail(1, "Wsl/Service/E_UNEXPECTED"));
        pool.earlier.first = First::GaveUp;
        pool.earlier.first_fails = FIRST_LOOK_TRIES;
        pool.earlier.look_at = 0;
        pool.earlier_units_due();
        pump(&mut pool);
        assert_eq!(pool.earlier.first, First::GaveUp);
        let wait = pool.earlier.look_at.saturating_sub(mono());
        assert!(wait <= GAVE_UP_RETRY_SECS && wait + 3 >= GAVE_UP_RETRY_SECS, "{wait}");
        assert_eq!(pool.earlier.first_fails, FIRST_LOOK_TRIES + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_first_look_holds_the_jobs_of_the_distro_and_not_the_jobs_on_windows() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("earlier-win");
        pool.cfg.host.host_mem_floor_mb = 0;
        let _w = always(Prog::Wsl, Answer::slow(6, LISTING));
        // The start of the job asks GitHub for a runner: nothing of it is reached here.
        let _g = always(Prog::Gh, Answer::fail(1, "no token"));
        pool.earlier.first = First::Pending;
        pool.earlier_units_due();
        assert!(pool.earlier.first_in_flight());
        pool.guest.ok = true;
        let labels = vec!["self-hosted".to_string()];
        let class = sched::pick_class(&pool.cfg, "o/a", &labels);
        pool.cfg.class[class].windows = true;
        pool.cfg.win.mem_budget_mb = 100_000;
        // Before: the first look held every job, a job on Windows too, though the distro has nothing to do with it.
        let queue = vec![QueuedJob { repo: "o/a".into(), job_id: 5, name: "j".into(), labels, queued_at: now(), outside: false, urgent: false, size_key: String::new() }];
        pool.plan_and_launch(&queue, &HashSet::new(), true);
        assert!(!pool.admit.waits.get(&5).is_some_and(|w| w.contains("earlier supervisor")), "{:?}", pool.admit.waits);
        assert_eq!(pool.admit.seq, 1, "its runner was asked for");
        pool.cfg.class[class].windows = false;
        pool.plan_and_launch(&queue, &HashSet::new(), true);
        assert!(pool.admit.waits[&5].contains("looking at what an earlier supervisor left"), "{:?}", pool.admit.waits);
        pump(&mut pool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_an_earlier_supervisor_left_is_unknown_until_the_first_look_came_whole() {
        use crate::wsl::Leftovers;
        let mut e = Earlier::new();
        assert_eq!(e.leftovers(), Leftovers::Units(0), "no look was needed (the distro was not running at start: it has no units)");
        e.first = First::Pending;
        assert_eq!(e.leftovers(), Leftovers::Unknown);
        e.first = First::GaveUp;
        assert_eq!(e.leftovers(), Leftovers::Unknown, "a look that could not be made is no answer");
        e.mark_first_look_done_with(2);
        assert_eq!(e.leftovers(), Leftovers::Units(2));
    }

    #[test]
    fn a_pool_that_starts_while_a_unit_of_an_earlier_one_runs_a_job_does_not_stop_the_distro_for_its_image_until_the_unit_is_gone() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("earlier-compact");
        // The distro's drive is under the floor, no job of this supervisor runs, and the time to look has come: what the old check
        // asked (`jobs.len() == 0`) said yes here, and the worker stopped the distro under the job that the earlier supervisor left.
        pool.cfg.host.free_floor_mb = u64::MAX / 4;
        pool.cfg.wsl.distro = "no-such-distro-for-this-test".into();
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        pool.reclaim.watch = Some([Some(dir.to_string_lossy().into_owned()), None]);
        let _w = always(Prog::Wsl, Answer::ok(LISTING));
        pool.earlier.mark_first_look_pending();
        let sd = dir.join(crate::supervisor::distro::CLOSED_FILE);
        // 1. The first look is not back yet.
        pool.disk_ok();
        assert!(!pool.reclaim.short[0].is_empty());
        assert_eq!((pool.reclaim.closed.why(), pool.reclaim.distro_busy(), sd.exists(), started(Prog::Wsl)), (None, false, false, 0), "nothing was closed or stopped before the look");
        assert!(pool.write_status()["distro_compact_wait"].as_str().unwrap().contains("not known yet"));
        // 2. It is back: the unit has a runner and is counted, and the distro is still not stopped.
        pool.earlier_units_due();
        pump(&mut pool);
        assert_eq!(pool.earlier.count(), 1);
        pool.disk_ok();
        assert_eq!((pool.reclaim.closed.why(), pool.reclaim.distro_busy(), sd.exists()), (None, false, false));
        assert!(pool.write_status()["distro_compact_wait"].as_str().unwrap().contains("units of an earlier supervisor still run"));
        // 3. The unit ends (its job did): at the next look it is gone, and only then the distro is closed for the work.
        let _w = always(Prog::Wsl, Answer::ok("up 5000\n---\n"));
        pool.earlier.look_at = 0;
        pool.earlier_units_due();
        pump(&mut pool);
        assert_eq!(pool.earlier.count(), 0);
        pool.reclaim.distro_at = 0;
        pool.disk_ok();
        assert_eq!(pool.reclaim.closed.why(), Some(wsl::DistroClosed::Compacting));
        assert!(sd.exists(), "and it was written down");
        let t = Instant::now();
        while pool.reclaim.distro_busy() && t.elapsed() < Duration::from_secs(30) {
            pool.poll_distro();
            thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_listing_without_its_marker_is_could_not_read_and_stops_nothing_and_a_later_try_that_comes_whole_is_taken() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("earlier-cut");
        // Cut before `---`: it must not read as "no unit holds a runner" (cp-100 has one: it would be stopped as an orphan).
        let cut = "up 5000\ncp-100.service 4000000000 2147483648\ncp-200.service 4000000000 1048576\n";
        let _w = queue(Prog::Wsl, vec![Answer::ok(cut), Answer::ok(LISTING)]);
        pool.earlier.first = First::Pending;
        pool.earlier_units_due();
        pump(&mut pool);
        assert_eq!((pool.earlier.first, pool.earlier.first_fails, pool.earlier.count()), (First::Pending, 1, 0));
        assert_eq!(started(Prog::Wsl), 1, "nothing was stopped: the one start was the listing");
        // The next try comes whole: cp-100 holds a runner, cp-200 is young by the guest's word and no runner: both kept.
        pool.earlier.look_at = 0;
        pool.earlier_units_due();
        pump(&mut pool);
        assert_eq!((pool.earlier.first, pool.earlier.count()), (First::Done, 2));
        assert_eq!(started(Prog::Wsl), 2);
        assert_eq!(pool.earlier.report(mono())["with_runner"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn each_earlier_unit_needs_attention_after_six_hours_until_it_ends() {
        let (mut pool, dir) = crate::supervisor::test_pool("earlier-attention");
        pool.cfg.wsl.distro = "pool-test".into();
        pool.earlier.mark_first_look_done_with(2);
        pool.earlier.units[1].first_seen = 1;
        let mut v = pool.write_status();
        v["earlier_units"] = pool.earlier.report(21_599);
        pool.attention_pass(&v);
        assert!(crate::attention::load(&pool.cfg.state_dir).0.is_empty());
        v["earlier_units"] = pool.earlier.report(21_600);
        pool.attention_pass(&v);
        let entries = crate::attention::load(&pool.cfg.state_dir).0;
        assert_eq!(entries.len(), 1);
        assert!(entries[0].message.contains("cp-100.service"));
        assert!(entries[0].fix.contains("wsl -d \"pool-test\" -u root -- systemctl stop cp-100.service"));
        pool.earlier.units.remove(0);
        v["earlier_units"] = pool.earlier.report(21_601);
        pool.attention_pass(&v);
        let entries = crate::attention::load(&pool.cfg.state_dir).0;
        assert_eq!(entries.len(), 1);
        assert!(entries[0].message.contains("cp-101.service"));
        pool.earlier.units.clear();
        pool.attention_pass(&pool.status_value());
        assert!(crate::attention::load(&pool.cfg.state_dir).0.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_orphan_is_stopped_on_a_worker_and_a_unit_with_a_runner_is_never_stopped_however_long_it_stays() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("earlier-stop");
        // cp-100: a runner, cp-200: no runner and old (the guest says it started long ago).
        let listing = "up 5000\ncp-100.service 1000000 2147483648\ncp-200.service 1000000 1048576\n---\ncp-100.service  Runner.Listener\ncp-200.service  ci-pool\n";
        let _w = queue(Prog::Wsl, vec![Answer::ok(listing), Answer::ok("")]);
        pool.earlier.first = First::Pending;
        pool.earlier_units_due();
        let t0 = Instant::now();
        while matches!(pool.earlier.run, Some(Run::Listing { .. })) && t0.elapsed() < Duration::from_secs(30) {
            pool.earlier_poll();
            thread::sleep(Duration::from_millis(20));
        }
        // The look came back and the stop was started on a worker: both are still counted until it says it is done.
        assert!(matches!(pool.earlier.run, Some(Run::Stopping { .. })));
        assert_eq!(pool.earlier.count(), 2);
        pump(&mut pool);
        assert_eq!(started(Prog::Wsl), 2, "one listing, one stop");
        assert_eq!(pool.earlier.units.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(), vec!["cp-100.service"], "the orphan is gone, the one with a runner stays");
        // A long time later the unit with the runner is still not stopped (and no start of anything is made for it).
        let _w = always(Prog::Wsl, Answer::ok(listing));
        for _ in 0..3 {
            pool.earlier.look_at = 0;
            if let Some(u) = pool.earlier.units.first_mut() {
                u.first_seen = 0;
            }
            pool.earlier_units_due();
            pump(&mut pool);
        }
        assert_eq!(started(Prog::Wsl), 2 + 3, "three looks more and no stop (cp-200 in the listing is not a unit that was seen at the first look)");
        assert_eq!(pool.earlier.count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_listing_that_hangs_holds_neither_the_loop_nor_the_status_which_says_what_is_running() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("earlier-hang");
        // The distro takes 6 s to answer (in life: up to a minute, and a stop up to a minute and a half).
        let _w = always(Prog::Wsl, Answer::slow(6, LISTING));
        pool.earlier.first = First::Pending;
        let t0 = Instant::now();
        pool.earlier_units_due();
        assert!(t0.elapsed() < Duration::from_secs(3), "the pass returned at once; before, it waited for the whole look: {:?}", t0.elapsed());
        assert!(pool.earlier.first_in_flight());
        // The loop goes on: the status is written now, with the time of now, and says what it waits for.
        let t1 = Instant::now();
        let v = pool.write_status();
        assert!(t1.elapsed() < Duration::from_secs(3), "{:?}", t1.elapsed());
        assert_eq!(v["running"].as_array().map(|r| r.len()), Some(1), "{v}");
        assert_eq!(v["running"][0]["what"], "looking at the job units of the distro");
        let on_disk: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(pool.state_file("status.json")).unwrap()).unwrap();
        assert_eq!(on_disk["ts"], v["ts"]);
        // No job is started meanwhile, and each waiting job says why.
        pool.guest.ok = true;
        let queue = vec![QueuedJob { repo: "o/a".into(), job_id: 5, name: "j".into(), labels: vec!["self-hosted".into()], queued_at: now(), outside: false, urgent: false, size_key: String::new() }];
        pool.plan_and_launch(&queue, &HashSet::new(), true);
        assert!(pool.admit.waits[&5].contains("looking at what an earlier supervisor left"), "{:?}", pool.admit.waits);
        pump(&mut pool);
        assert!(!pool.earlier.first_in_flight() && pool.earlier.first == First::Done);
        assert_eq!(pool.write_status()["running"].as_array().map(|r| r.len()), Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
