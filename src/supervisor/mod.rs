//! The supervisor: the loop that watches GitHub for jobs, starts a slot for each, and keeps what
//! the machine and the runs need in order. `Pool` owns one sub-struct per concern; each lives
//! with its code.

use crate::config::{self, Config};
use crate::flaky::{TestLedger, TestState};
use crate::gh::{self, Gh};
use crate::log;
use crate::note;
use crate::outcome;
use crate::peaks::{self, Peaks};
use crate::scaleset::{self, Stats};
use crate::sched::{self, Ctx, Live, QueuedJob, SetDef, Spawn, Who};
use crate::topo::{self, Topo};
use crate::util::{fmt_iso, mono, mono_ms, now, now_ms, parse_iso};
use crate::settings::{load_cfg, load_full, load_with};
use crate::{winsys, wsl};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

mod add;
mod aside;
mod attend;
mod contain;
mod distro;
mod doctor;
mod green;
mod earlier;
mod fatal;
mod guest;
mod holds;
mod hook;
mod housekeeping;
mod launch;
mod listen;
mod poll;
mod queue;
mod reclaim;
mod refusal;
mod reload;
mod rerun_plan;
mod reruns;
mod run;
mod selftest;
mod statefiles;
mod status;
mod testrun;
mod watch;
mod watchdog;
#[cfg(test)]
mod wiring;
mod worker;

use self::aside::*;
use self::attend::*;
use self::contain::*;
use self::earlier::*;
use self::guest::*;
use self::housekeeping::*;
use self::launch::*;
use self::listen::*;
use self::reclaim::*;
use self::reload::*;
use self::reruns::*;
use self::queue::queue_config;
use self::testrun::*;
use self::watch::*;
use self::worker::*;

/// A pool of the sample config in a folder of its own, and the folder (the test removes it).
#[cfg(test)]
fn test_pool(tag: &str) -> (Pool, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("cipool-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
    std::fs::create_dir_all(&dir).unwrap();
    (test_pool_in(&dir), dir)
}

/// A pool of the sample config on the state folder `dir`: a second start of the program on the folder of a first.
#[cfg(test)]
fn test_pool_in(dir: &std::path::Path) -> Pool {
    let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
    cfg.state_dir = dir.to_string_lossy().into_owned();
    Pool::new(cfg, dir.join("ci-pool.toml").to_string_lossy().into_owned(), Arc::new(Gh::for_program("t".into(), "gh")))
}

pub(crate) use self::distro::ImageLock;
pub(crate) use self::run::{Lock, take_lock};
pub use self::add::add;
pub use self::doctor::{doctor, doctor_checks, Check};
pub use self::holds::{holds_cmd, holds_needs, queue_holds};
pub use self::queue::{queue, queue_plan, queue_stats};
pub use self::run::{cleanup, run};
pub use self::selftest::selftest;
pub use self::status::{glance, health, status, status_value};

const SHUTDOWN_WAIT_SECS: u64 = 40;

enum Event {
    /// A job's slot ended. `failed`: the thread that watched it panicked, so what it ended with is not known.
    Exit { id: u64, code: i32, end: Option<End>, tail: Vec<String>, tests: Option<String>, refusal: Option<String>, failed: Option<Panic> },
    /// A slot says its job is close to its memory limit.
    Need { id: u64, used_mb: u64 },
    Set { idx: usize, stats: Option<Stats>, err: Option<String>, note: String },
    /// GitHub says a job started on a runner (`result` empty) or ended on it.
    /// `size`: which job it is, as its memory is kept.
    /// `event`: what started the run ("pull_request", "push", ...).
    Job { runner: String, repo: String, run_id: u64, result: String, size: String, event: String },
    /// A pull request of this repository has a new run waiting: older runs of it can go.
    Offered { repo: String },
}

struct Pool {
    cfg: Config,
    gh: Arc<Gh>,
    poll_jobs: HashMap<String, u64>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    stop: Arc<AtomicBool>,
    /// A listener reported news: look at the queue now, not at the next poll.
    kick: bool,
    paused: bool,
    drain: bool,
    jobs: HashMap<u64, Job>,
    last_queue: Vec<QueuedJob>,
    /// What the last 24 hours held: jobs started, runs run again (`vitals`), kept in day.json.
    day: crate::vitals::Ledger,
    errors: BTreeMap<String, String>,
    status_writes: status::Writes,
    conf: ConfWatch,
    reruns: Reruns,
    /// The test ledger (`tests.json`), loaded once.
    ledger: TestLedger,
    reclaim: Reclaim,
    guest: GuestLink,
    listen: Listeners,
    upkeep: Upkeep,
    admit: Admission,
    /// The merge queue loop's config, which a reloaded config file is handed to (None: no loop was started).
    queue_live: Option<merge_queue::Live>,
    /// Starts the queue loop for a config. Kept for the whole run: a start that failed (the config
    /// had a mistake) is made again whenever a reload hands over a config that is usable.
    queue_start: Option<QueueStart>,
    /// Why the queue loop is not running although the config asks for it, until it is.
    queue_not_started: Option<String>,
    /// What went wrong in each concern (`contain.rs`).
    contain: Contain,
    /// What needs a person (`attend.rs`).
    attend: Attend,
    /// Job units an earlier supervisor left (`earlier.rs`).
    earlier: Earlier,
    /// Whether this version is on trial (what to tell waiting jobs, and a line to log once): the real
    /// one reads `current.json`, a test sets its own.
    trial: Trial,
}

/// What the trial state is: (the hold, if the version is on trial; a line to log, once, when the hold ran out).
pub struct Trial(pub Box<dyn Fn() -> (Option<String>, Option<String>) + Send>);

/// What admission does while the version is on trial: (no job is planned, what every waiting job says).
/// A reason that already closes every job keeps its words; the trial's words are used when nothing else does.
pub fn admission_with_trial(hold: bool, all: String, on_trial: Option<String>) -> (bool, String) {
    let plan_hold = hold || on_trial.is_some();
    match on_trial {
        Some(m) if all.is_empty() => (plan_hold, m),
        _ => (plan_hold, all),
    }
}

/// Whether the scale sets' caps are zero: paused, draining, the guest not in place for every job, the
/// infrastructure held, or this version still on trial.
pub fn caps_closed(paused: bool, drain: bool, guest_closed: bool, infra: bool, on_trial: bool) -> bool {
    paused || drain || guest_closed || infra || on_trial
}

/// What starts the queue loop: the check of its config, the thread, the `Live` it is handed.
pub(super) type QueueStart = Box<dyn FnMut(&merge_queue::Config) -> Result<merge_queue::Live, String> + Send>;

impl Pool {
    /// Nothing the pool reads from its state directory stops it from starting: a file that
    /// cannot be read or does not parse gives its default (said in the log, and by `doctor`),
    /// and the test history, which is not to be replaced by none, runs in memory until it reads.
    fn new(cfg: Config, cfg_path: String, gh: Arc<Gh>) -> Pool {
        let (tx, rx) = mpsc::channel();
        for (level, what, fix) in statefiles::problems(&cfg.state_dir, now()) {
            log!("{level} {what} | {fix}");
        }
        // What the last whole look found is served at once, until the first look of this run ends.
        let mut conf = ConfWatch::new(cfg_path);
        let cfg = conf.restore(cfg);
        let admit = Admission::new(Peaks::load(&format!("{}/peaks.json", cfg.state_dir)));
        let day = crate::vitals::Ledger::load(&format!("{}/day.json", cfg.state_dir), now());
        let mut reruns = Reruns::new();
        let ledger = TestLedger::open_with_pending_cap(&cfg.state_dir, cfg.tests.pending_bytes);
        reruns.tests = TestState::at_start(&ledger);
        reruns.tests.restore(&cfg.state_dir);
        let attend = Attend::load(&cfg.state_dir);
        let mut reclaim = Reclaim::new();
        for line in reclaim.restore(&cfg.state_dir) {
            log!("{line}");
        }
        Pool {
            listen: Listeners::new(&cfg),
            conf,
            cfg,
            gh,
            tx,
            rx,
            stop: Arc::new(AtomicBool::new(false)),
            kick: false,
            paused: false,
            drain: false,
            jobs: HashMap::new(),
            poll_jobs: HashMap::new(),
            last_queue: Vec::new(),
            day,
            errors: BTreeMap::new(),
            status_writes: status::Writes::default(),
            reruns,
            ledger,
            reclaim,
            guest: GuestLink::new(),
            upkeep: Upkeep::new(),
            admit,
            queue_live: None,
            queue_start: None,
            queue_not_started: None,
            contain: Contain::default(),
            attend,
            earlier: Earlier::new(),
            trial: Trial(Box::new(crate::update::trial_hold)),
        }
    }

    /// Whether the version is on trial now: the scale sets' caps are zero for it.
    pub(super) fn trial_closed(&self) -> bool {
        (self.trial.0)().0.is_some()
    }

    pub(super) fn scale(&self) -> bool {
        self.cfg.host.discovery == "scaleset"
    }

    pub(super) fn state_file(&self, name: &str) -> String {
        self.cfg.marker_path(name)
    }

    /// One pass over everything the loop looks after. Each concern runs under `guard` (see
    /// `contain.rs`): a panic in one ends that concern's pass, not this one.
    pub(super) fn cycle(&mut self) {
        self.guard(Concern::Reload, |p| p.maybe_reload());
        self.guard(Concern::Reruns, |p| p.rerun_due());
        self.guard(Concern::Housekeeping, |p| p.runner_update_due());
        self.guard(Concern::Housekeeping, |p| p.update_due());
        self.guard(Concern::Guest, |p| {
            p.guest_due();
            p.restart_if_pending();
        });
        self.guard(Concern::Token, |p| p.token_follows());
        self.schedule();
        self.report();
        self.settle_pass();
    }

    /// What waits and what may start: the queue, the plan, the launches.
    fn schedule(&mut self) {
        let scale = self.scale();
        // Starting a runner and seeing what waits are calls of the first kind, REST in poll mode:
        // while GitHub holds those nothing is polled, and each waiting job says why. With scale
        // sets a job's runner comes from the scale set's own service, which that quota does not
        // cover: a wait for it never holds a job start there.
        if let Some(why) = start_held(scale, self.gh.waiting()) {
            self.guard(Concern::Launch, |p| p.hold_all(&why));
            return;
        }
        let before: HashSet<u64> = self.jobs.iter().filter(|(_, j)| !j.busy.load(Ordering::Relaxed)).map(|(id, _)| *id).collect();
        // Without the queue nothing is planned: what was seen last stays as it was. What each
        // scale set may take is set all the same: it is its own part, and does not wait for this one.
        let queue = self.guard(Concern::Listen, |p| {
            if scale {
                p.set_queue()
            } else {
                let results = p.poll();
                p.collect(results)
            }
        });
        self.paused = Path::new(&self.state_file("pause")).exists();
        if let Some(queue) = queue {
            self.admit.refusals.retain(|r| queue.iter().any(|q| r.matches(q, &self.listen.waiting, scale)));
            self.last_queue = queue.clone();
            if !self.paused && !self.drain {
                self.guard(Concern::Launch, |p| p.plan_and_launch(&queue, &before, scale));
            }
        }
        if scale {
            self.guard(Concern::Caps, |p| p.update_caps());
        }
    }

    /// Every waiting job says why none can start.
    fn hold_all(&mut self, why: &str) {
        if mono() >= self.reclaim.last_log + 60 {
            self.reclaim.last_log = mono();
            log!("no poll: {why}");
        }
        let last = self.last_queue.clone();
        self.note_waits(&last, last.iter().map(|q| (q.job_id, why.to_string())).collect());
    }

    /// Whether the machine takes a new job. When the look at the drives cannot be made (it panicked,
    /// or its wait is not over) the last answer stands: a part that is down must not hold every job
    /// for ever, nor open the doors that were shut.
    fn disk_ok(&mut self) -> bool {
        match self.guard(Concern::Reclaim, |p| {
            let facts = p.stop_facts(p.jobs.len());
            p.reclaim.resources_ok(&p.cfg, facts, &mut p.guest.linger)
        }) {
            Some(ok) => {
                self.reclaim.last_ok = ok;
                ok
            }
            None => self.reclaim.last_ok,
        }
    }

    /// Why the distro takes no job now by what the pool itself does there (empty: nothing): its image is compacted or it is restarted
    /// (`DistroHold`, set before anything stops it), or what an earlier supervisor left in it is not known until the first look at it
    /// is back (a moment, on a worker). Jobs on Windows are not held by any of them.
    fn distro_closed_words(&self) -> String {
        if let Some(w) = self.reclaim.closed.why() {
            w.words().to_string()
        } else if self.guest.distro_only && !self.guest.ok {
            guest::distro_wait_text(&self.guest.msg)
        } else if self.earlier.first_in_flight() {
            "the pool is looking at what an earlier supervisor left in the distro (a moment)".into()
        } else {
            String::new()
        }
    }

    fn plan_and_launch(&mut self, queue: &[QueuedJob], before: &HashSet<u64>, scale: bool) {
        let ok = self.disk_ok();
        let live = self.live_view(before);
        let hold = self.guest.held();
        let (on_trial, trial_said) = (self.trial.0)();
        if let Some(m) = trial_said {
            log!("{m}");
        }
        let hold_plan = admission_with_trial(hold, String::new(), on_trial.clone()).0;
        // A job that was set aside after a panic of its own is not planned until its wait is over, and says so.
        let aside: Vec<(u64, String)> = queue.iter().filter_map(|q| self.aside_note(Concern::Launch, &job_item(q)).map(|n| (q.job_id, n))).collect();
        let rest: Vec<QueuedJob> = queue.iter().filter(|q| !aside.iter().any(|(id, _)| *id == q.job_id)).cloned().collect();
        let Some((spawns, mut waits)) = self.plan_isolated(&rest, &live, ok, hold_plan) else { return };
        waits.extend(aside);
        // Closed for everyone: each waiting job says so.
        let limited = start_held(scale, self.gh.waiting());
        let all = closed_for_all(limited.as_deref(), ok, &self.reclaim.closed_why, self.guest.ok || self.guest.distro_only, &self.guest.msg, hold);
        let (_, all) = admission_with_trial(hold, all, on_trial);
        if !all.is_empty() {
            waits = queue.iter().map(|q| (q.job_id, all.clone())).collect();
        }
        self.note_waits(queue, waits);
        for s in spawns {
            // A runner's registration is a request: none is made while GitHub asks for fewer.
            if limited.is_some() || mono() < self.guest.infra_until {
                break;
            }
            // One job that cannot be started is set aside; the ones behind it are started.
            let item = queue.iter().find(|q| q.job_id == s.job_id).map(job_item).unwrap_or_else(|| format!("job {}", s.job_id));
            self.guard_item(Concern::Launch, &item, |p| p.launch(s));
        }
    }

    /// The plan for `queue`, by `plan_apart`: the jobs that panic in it on their own, however many, are set aside (counted, named by
    /// what they are, tried again after a wait of their own) and the rest is planned. A panic no job is to blame for is the part's: `None`.
    fn plan_isolated(&mut self, queue: &[QueuedJob], live: &[Live], ok: bool, hold: bool) -> Option<(Vec<Spawn>, Vec<(u64, String)>)> {
        let plan = |me: &Pool, q: &[QueuedJob]| {
            caught(|| {
                let blocked = |r: &str, k: &str| me.admit.blocked(r, k);
                sched::plan_why(&Ctx { cfg: &me.cfg, peaks: &me.admit.peaks, now: now(), cpu_c: me.admit.topo.as_ref().map(|t| t.cpus.len() as u64 * 100).unwrap_or(0), disk_ok: ok, short: [me.reclaim.short[0].as_str(), me.reclaim.short[1].as_str()], closed: [&me.distro_closed_words(), ""], hold, blocked: &blocked }, q, live)
            })
        };
        match plan_apart(queue, |q| plan(self, q)) {
            Planned::Whole(planned) => Some(planned),
            Planned::Apart { value: (spawns, mut waits), bad } => {
                waits.extend(bad.iter().map(|(id, _)| (*id, "set aside after an error of the pool in planning it: tried again after a wait".to_string())));
                for (id, p) in bad {
                    let item = queue.iter().find(|q| q.job_id == id).map(job_item).unwrap_or_else(|| format!("job {id}"));
                    self.fault_item(Concern::Launch, &item, p);
                }
                Some((spawns, waits))
            }
            Planned::Failed(p) => {
                self.fault(Concern::Launch, p);
                None
            }
        }
    }

    /// Writes what the pool says of itself, and what needs a person from it. Should the status part
    /// fail, a short status still says the pool runs, which jobs it has and what failed, so nothing
    /// reads the pool as gone.
    fn report(&mut self) {
        let v = match self.guard(Concern::Status, |p| p.write_status()) {
            Some(v) => v,
            None => match caught(|| self.write_minimal_status()) {
                Ok(v) => v,
                Err(p) => {
                    // Counted and said like any other fault of the part (once, with its count).
                    self.fault(Concern::Status, p);
                    serde_json::Value::Null
                }
            },
        };
        // A part of its own, and not an event: when it keeps failing it waits like any other, instead
        // of logging and writing the ledger in every pass.
        self.guard(Concern::Attention, |p| p.attention_pass(&v));
    }

    fn load_topology(&mut self) {
        match wsl::read_topo(&self.cfg) {
            Ok(t) => {
                self.admit.load.reset(t.l3.iter().map(|d| d.id).max().unwrap_or(0) + 1);
                log!("topo model={:?} cpus={} l3={} target_cpu={} pin_domains={}", t.model, t.cpus.len(), t.l3.len(), t.target_cpu, self.cfg.host.pin_domains && t.l3.len() > 1);
                self.admit.topo = Some(t);
            }
            Err(e) => log!("topo unavailable, pinning disabled: {e}"),
        }
    }

    pub(super) fn startup(&mut self) {
        self.cleanup_orphans();
        self.load_carry();
        self.sync_held();
        // A program of an earlier run still works on the distro's image: nothing starts the distro meanwhile (`guest_due` syncs it when
        // that program is gone).
        if self.reclaim.distro_busy() {
            log!("the distro is held by a program of an earlier run: its guest is synced when that program has ended");
        } else {
            self.sync_guest();
            if self.guest.owned.is_some() {
                self.load_topology();
            }
        }
        self.guest.retry = mono() + GUEST_RETRY_SECS;
        if self.scale() {
            self.start_listeners();
        }
    }

    pub(super) fn shutdown(&mut self) {
        log!("stop requested, closing {} jobs", self.jobs.len());
        self.stop.store(true, Ordering::Relaxed);
        for s in &self.listen.sets {
            s.cap.store(0, Ordering::Relaxed);
        }
        for j in self.jobs.values_mut() {
            j.close_reason = Some("stop");
            j.stdin = None;
        }
        let deadline = mono() + SHUTDOWN_WAIT_SECS;
        while !self.jobs.is_empty() && mono() < deadline {
            if let Ok(ev) = self.rx.recv_timeout(Duration::from_secs(1)) {
                self.on_event(ev);
            }
        }
        for s in &self.listen.sets {
            // A session left open blocks the next start until GitHub expires it.
            let open = s.session.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(sess) = open {
                if let Err(e) = s.client.close_session(s.id.load(Ordering::Relaxed), &sess) {
                    log!("close session {}/{}: {e}", s.def.repo, s.def.name);
                }
            }
        }
        self.save_carry();
        self.ledger.flush(true);
        self.release_guest();
        let _ = std::fs::remove_file(self.state_file("stop"));
        let _ = std::fs::remove_file(self.state_file("drain"));
        if let Some(mut l) = self.guest.linger.take() {
            let _ = l.kill();
        }
        self.admit.peaks.save(&self.state_file("peaks.json"));
    }

    /// `up` (the start: what the pool learns of the machine before it serves), and a panic in it is written where a start
    /// that failed is read (the fatal log in `dir`, `fatal.rs`) before the program ends: there is no part to set aside
    /// and nothing to serve without it. False when `up` panicked.
    pub(super) fn start_or_say(&mut self, dir: &Path, up: impl FnOnce(&mut Pool)) -> bool {
        match caught(|| up(&mut *self)) {
            Ok(()) => true,
            Err(p) => {
                let msg = format!("the supervisor panicked while starting up at {}: {}", if p.at.is_empty() { "?" } else { &p.at }, p.message);
                run::fatal_in(dir, &msg);
                false
            }
        }
    }

    pub(super) fn main_loop(&mut self) -> i32 {
        if !self.start_or_say(&crate::attention::record_dir(), |p| p.startup()) {
            return 5;
        }
        log!("ci-pool started repos={} budget_mb={} max_jobs={}", self.cfg.repos.len(), self.cfg.host.mem_budget_mb, self.cfg.host.max_jobs);
        watchdog::start(crate::attention::record_dir());
        let mut next_poll = 0u64;
        loop {
            watchdog::beat(self.jobs.len());
            // A new pass: a held state file is waited for again (see `util::Holds`).
            crate::util::begin_cycle();
            let wait = next_poll.saturating_sub(mono_ms()).min(1000);
            match self.rx.recv_timeout(Duration::from_millis(wait)) {
                Ok(ev) => self.on_event(ev),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(ev) = self.rx.try_recv() {
                self.on_event(ev);
            }
            if Path::new(&self.state_file("stop")).exists() {
                self.shutdown();
                return 0;
            }
            self.drain = Path::new(&self.state_file("drain")).exists();
            if self.drain && self.jobs.is_empty() {
                log!("drained, exiting");
                self.report();
                self.shutdown();
                return 0;
            }
            self.housekeeping();
            if std::mem::take(&mut self.kick) {
                next_poll = 0;
            }
            if mono_ms() >= next_poll {
                // Every concern of the pass is guarded; this is for what is not (the glue between them).
                if let Err(p) = caught(|| self.cycle()) {
                    log!("contain: the pass panicked outside every part at {}: {} | the pool goes on", p.at, p.message);
                    self.contain.abandon();
                }
                let active = !self.jobs.is_empty() || !self.last_queue.is_empty();
                next_poll = mono_ms() + if active { self.cfg.host.poll_active_ms } else { self.cfg.host.poll_idle_ms };
            }
        }
        0
    }

    /// Runs the pool until it ends, and writes what is still only in memory (the test ledger)
    /// on the way out, whichever way that was.
    pub(super) fn run_to_end(&mut self, once: bool, spawn: bool) -> i32 {
        let code = if once { self.once(spawn) } else { self.main_loop() };
        self.ledger.flush(true);
        code
    }

    pub(super) fn once(&mut self, spawn: bool) -> i32 {
        let results = self.poll();
        for (repo, r) in &results {
            match r {
                Ok(q) => println!("{repo}: {} queued servable-or-not jobs", q.len()),
                Err(e) => println!("{repo}: ERROR {e}"),
            }
        }
        let queue = self.collect(results);
        let t = now();
        for q in &queue {
            println!(
                "queued repo={} job={} age={}s servable={} labels={:?} class={}",
                q.repo,
                q.job_id,
                t.saturating_sub(q.queued_at),
                sched::servable(&self.cfg, &q.labels),
                q.labels,
                sched::pick_class(&self.cfg, &q.repo, &q.labels)
            );
        }
        let facts = self.stop_facts(self.jobs.len());
        let ok = self.reclaim.resources_ok(&self.cfg, facts, &mut self.guest.linger);
        let none = |_: &str, _: &str| false;
        let spawns = sched::plan(&Ctx { cfg: &self.cfg, peaks: &self.admit.peaks, now: t, cpu_c: 0, disk_ok: ok, short: ["", ""], closed: ["", ""], hold: false, blocked: &none }, &queue, &[]);
        for s in &spawns {
            println!("plan spawn repo={} key={} class={} mem_mb={} job={}", s.repo, s.key, s.class, s.mem_mb, s.job_id);
        }
        println!("obsolete_runs={:?}", &*self.gh.stale.lock().unwrap_or_else(|e| e.into_inner()));
        println!(
            "api_remaining={} api_calls={} not_modified={} api_ms={} resources_ok={ok} planned={}",
            self.gh.remaining(),
            self.gh.calls.load(Ordering::Relaxed),
            self.gh.not_modified.load(Ordering::Relaxed),
            self.gh.call_ms.load(Ordering::Relaxed),
            spawns.len()
        );
        if spawn && !spawns.is_empty() {
            if !self.start_or_say(&crate::attention::record_dir(), |p| p.startup()) {
                return 5;
            }
            if !self.guest.ok {
                println!("guest not ready: {}", self.guest.msg);
                self.shutdown();
                return 5;
            }
            for s in spawns {
                self.launch(s);
            }
            let deadline = mono() + 1800;
            while !self.jobs.is_empty() && mono() < deadline {
                if let Ok(ev) = self.rx.recv_timeout(Duration::from_secs(1)) {
                    self.on_event(ev);
                }
                self.housekeeping();
            }
            self.shutdown();
        }
        0
    }
}

#[cfg(test)]
mod trial_tests {
    use super::*;
    use crate::prog::fake::{always, Answer};
    use crate::prog::Prog;

    fn job() -> QueuedJob {
        QueuedJob { repo: "o/a".into(), job_id: 7, name: "build".into(), labels: vec!["self-hosted".into()], queued_at: now(), outside: false, urgent: false, size_key: String::new() }
    }

    /// A pool whose only job class runs on Windows (nothing of the distro is read) with room for it.
    fn pool(tag: &str) -> (Pool, std::path::PathBuf) {
        crate::supervisor::contain::install_hook();
        let (mut p, dir) = test_pool(tag);
        p.guest.ok = true;
        let class = sched::pick_class(&p.cfg, "o/a", &job().labels);
        p.cfg.class[class].windows = true;
        p.cfg.win.mem_budget_mb = 100_000;
        (p, dir)
    }

    #[test]
    fn a_version_on_trial_admits_no_job_says_why_and_closes_the_caps_in_the_pass_the_supervisor_runs() {
        // The start of a job asks GitHub for a runner: nothing of it is reached here.
        let _g = always(Prog::Gh, Answer::fail(1, "no token"));
        let (mut p, dir) = pool("trial-on");
        // The control: not on trial, the job is started (so the assertions below can fail for the trial alone).
        p.trial = Trial(Box::new(|| (None, None)));
        p.plan_and_launch(&[job()], &HashSet::new(), true);
        assert_eq!(p.admit.seq, 1, "the control: its runner was asked for");
        assert!(!p.caps_closed_now());
        // On trial: nothing is planned, the job says so and the caps are closed.
        p.trial = Trial(Box::new(|| (Some("this version is on trial for 100 s more".into()), None)));
        let before = p.admit.seq;
        p.plan_and_launch(&[job()], &HashSet::new(), true);
        assert_eq!(p.admit.seq, before, "no runner is asked for while on trial");
        assert!(p.admit.waits.get(&7).is_some_and(|w| w.contains("on trial")), "the waiting job says why: {:?}", p.admit.waits);
        assert!(p.caps_closed_now(), "the caps are zero while on trial");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_real_trial_source_is_what_closes_the_caps() {
        let (p, dir) = pool("trial-caps");
        // The wiring `Pool::new` made (not a fake of the test): not on trial, nothing closes the caps.
        crate::update::set_trial_for_test(None);
        assert!(!p.caps_closed_now());
        crate::update::set_trial_for_test(Some("this version is on trial for 100 s more"));
        assert!(p.caps_closed_now(), "on trial: no runner may start");
        crate::update::set_trial_for_test(None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
