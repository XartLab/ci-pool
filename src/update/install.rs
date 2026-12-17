//! What `setup` does with an install's home so that the service is a launcher over the program that
//! was set up: one home per run (the folder `setup` chose, never the folder the program runs from),
//! and an order that does not leave a plain supervisor running:
//! guard (lock) -> drain the running supervisor if it must be replaced -> copy -> `current.json` ->
//! (setup starts the service) -> read back that a launcher runs the program that was set up.
//!
//! Written against `HomeOps` so that every decision and every step has a test that needs no machine.
use std::path::{Path, PathBuf};

use super::layout::{Current, Loaded};

pub const DRAIN_POLLS_FOR: u64 = crate::setup::REPLACE_POLL_SECS;
pub const READ_BACK_POLLS: u64 = 45;

pub trait HomeOps {
    /// This program already is the home's `ci-pool.exe`.
    fn in_place(&self) -> bool;
    fn supervisor_running(&self) -> bool;
    fn launcher_alive(&self) -> bool;
    /// The version the running supervisor says it is (its status.json).
    fn running_version(&self) -> Option<String>;
    /// The version of the program being set up (the one that will be at the home).
    fn my_version(&self) -> String;
    /// `drain` or `stop`: the marker the supervisor reads. A marker that cannot be written is said at once.
    fn ask(&mut self, what: &str) -> Result<(), String>;
    fn clear_markers(&mut self) -> Result<(), String>;
    fn wait(&mut self);
    /// Copies this program over the home's `ci-pool.exe`; fails while a supervisor holds it.
    fn copy(&mut self) -> Result<(), String>;
    fn load(&mut self) -> Loaded;
    fn write_current(&mut self, c: &Current) -> Result<(), String>;
    fn say(&mut self, m: &str);
}

/// Whether a supervisor that runs must leave before setup goes on. `will_run` is what `current.json`
/// will name after setup (computed before anything is touched): a copy needs the file free, and a
/// supervisor that is not under a launcher, or is not the version that will run, must be replaced. A
/// setup that changes nothing drains nothing.
pub fn needs_drain(in_place: bool, supervisor: bool, launcher: bool, running_version: Option<&str>, will_run: &str) -> bool {
    if !supervisor && !launcher {
        return false;
    }
    if !in_place {
        return true;
    }
    !launcher || running_version != Some(will_run)
}

/// What `current.json` says after a setup: the program beside the launcher runs (`current` empty),
/// what ran before is what a rollback goes back to, and where the state is and which config is told.
/// A home that already runs a version it updated to keeps naming it.
pub fn current_after_setup(loaded: &Loaded, ran_from_home: bool, state_dir: &str, config: &str) -> Current {
    let cur = match loaded {
        Loaded::Ok(c) => c.clone(),
        _ => Current::default(),
    };
    let cur = if ran_from_home { Current { trying: String::new(), attempts: 0, needs_launcher: 0, ..cur } } else { cur.adopt_home() };
    Current { state_dir: state_dir.to_string(), config: config.to_string(), ..cur }
}

/// What setup will do, decided before anything is touched.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// The version that must run after setup: the one `current.json` will name.
    pub will_run: String,
    pub drain: bool,
    pub in_place: bool,
    pub current: Current,
}

/// Reads the machine and says what `place` will do. Changes nothing.
pub fn plan(ops: &mut dyn HomeOps, state_dir: &str, config: &str) -> Plan {
    let in_place = ops.in_place();
    let loaded = ops.load();
    let current = current_after_setup(&loaded, in_place, state_dir, config);
    let will_run = match super::layout::version_of(current.running()) {
        Some(v) if current.running() != super::layout::HOME => v.to_string(),
        _ => ops.my_version(),
    };
    let drain = needs_drain(in_place, ops.supervisor_running(), ops.launcher_alive(), ops.running_version().as_deref(), &will_run);
    Plan { will_run, drain, in_place, current }
}

/// Puts the program in place (draining a supervisor that has to leave), then writes `current.json`.
/// Only a setup that will restart the service may ask it to drain.
pub fn place(ops: &mut dyn HomeOps, plan: &Plan, wait_secs: u64, may_drain: bool) -> Result<String, String> {
    if plan.drain && !may_drain {
        return Err("the program is in use and this command was told not to start a supervisor".into());
    }
    let placed = if plan.in_place && !plan.drain {
        Ok("")
    } else {
        leave(ops, wait_secs, plan.drain, !plan.in_place)
    };
    let how = match (placed, ops.clear_markers()) {
        (Ok(how), Ok(())) => how,
        (Err(e), Err(cleanup)) => return Err(format!("{e}; {cleanup}")),
        (Err(e), _) | (_, Err(e)) => return Err(e),
    };
    // The update lock protects the selection made by plan through this write.
    ops.write_current(&plan.current)?;
    Ok(if plan.in_place && how.is_empty() { "already in place".into() } else { format!("in place{how}") })
}

/// `setup::replace` over the home: `copy` puts the program in place (`true`) or only waits for the
/// supervisor and its launcher to be gone (`false`).
fn leave(ops: &mut dyn HomeOps, wait_secs: u64, may_drain: bool, copy: bool) -> Result<&'static str, String> {
    let cell = std::cell::RefCell::new(ops);
    crate::setup::replace(
        &mut || {
            let mut o = cell.borrow_mut();
            if copy {
                o.copy()
            } else if !o.supervisor_running() && !o.launcher_alive() {
                Ok(())
            } else {
                Err("a supervisor is running".into())
            }
        },
        &mut |file| {
            let mut o = cell.borrow_mut();
            o.say(&format!("a supervisor is running; it finishes its jobs and takes no new ones, then it is replaced. It gets {wait_secs} s (--wait-secs N gives it longer); after that setup exits without stopping jobs"));
            o.ask(file)
        },
        &mut || cell.borrow_mut().wait(),
        wait_secs / DRAIN_POLLS_FOR,
        may_drain,
    )
}

/// After the service was started: a launcher holds its lock and the supervisor it runs is the version
/// that was to run (`will_run`, computed before anything was touched). The PASS line says which runs.
/// It looks `polls` more times, a wait apart, before it says what is wrong. Only the supervisor's own
/// answer (its lock, its status naming its version) is read: a distro that is closed for compacting is
/// not a supervisor that failed to start.
pub fn read_back(ops: &mut dyn HomeOps, will_run: &str, command: &str, polls: u64) -> Result<String, String> {
    for i in 0..=polls {
        if ops.launcher_alive() && ops.supervisor_running() && ops.running_version().as_deref() == Some(will_run) {
            return Ok(format!("version {will_run} runs, under the launcher"));
        }
        if i < polls {
            ops.wait();
        }
    }
    let what = match (ops.launcher_alive(), ops.supervisor_running(), ops.running_version()) {
        (false, true, _) => "a supervisor runs with no launcher above it".to_string(),
        (_, false, _) => "no supervisor runs".to_string(),
        (true, true, v) => format!("the supervisor runs {} and not {will_run}", v.unwrap_or_else(|| "an unknown version".into())),
    };
    Err(format!("{what} | run `{command}` again, or start the service (schtasks /Run /TN ci-pool)"))
}

/// From the drain on, setup holds this: when it ends in any way but the service started (a return, a
/// panic, Ctrl-C), the service is started again, with whatever `current.json` names, and that is said.
/// A kill of the process itself is not covered.
pub struct RestartGuard;

static RESTART: std::sync::Mutex<Option<fn() -> Result<String, String>>> = std::sync::Mutex::new(None);

fn restart_now(why: &str) {
    let start = RESTART.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(start) = start {
        restart_service(why, start, |line| println!("{line}"));
    }
}

pub(crate) fn restart_service(why: &str, start: impl FnOnce() -> Result<String, String>, say: impl FnOnce(std::fmt::Arguments<'_>)) {
    match start() {
        Ok(m) => say(format_args!("     setup ended before the service was started ({why}): {m}")),
        Err(e) => say(format_args!("FAIL service: setup ended before the service was started ({why}) and starting it failed: {e} | start it: schtasks /Run /TN ci-pool")),
    }
}

#[cfg(windows)]
unsafe extern "system" fn on_break(_: u32) -> i32 {
    restart_now("interrupted");
    0
}

impl RestartGuard {
    /// `start` starts the service; it is called once, by `Drop` or by Ctrl-C/Break/close, unless `disarm` came first.
    pub fn arm(start: fn() -> Result<String, String>) -> RestartGuard {
        *RESTART.lock().unwrap_or_else(|e| e.into_inner()) = Some(start);
        #[cfg(all(windows, not(test)))]
        // SAFETY: the handler is a plain function; it only starts the service and says so.
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_break), 1);
        }
        RestartGuard
    }

    /// The service was started by setup itself: nothing to start again.
    pub fn disarm(&self) {
        RESTART.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

impl Drop for RestartGuard {
    fn drop(&mut self) {
        restart_now(if std::thread::panicking() { "panic" } else { "a step failed" });
    }
}

/// The program at `path` runs (`--version`): what setup is about to put in place is not a broken file.
pub fn program_runs(path: &Path) -> Result<String, String> {
    super::proc::exe_version(path).map(|v| format!("{} runs (version {v})", path.display())).ok_or_else(|| format!("{} did not answer `--version`", path.display()))
}

/// What `setup` holds while it runs: the update lock of the chosen home's state directory, so no
/// update runs beside it. Refused while the service is trying a version.
pub fn guard(home: &Path, state_dir: &str) -> Result<std::fs::File, String> {
    guard_with(home, state_dir, super::proc::take_lock)
}

fn guard_with(home: &Path, state_dir: &str, take: impl FnOnce(&str) -> Result<std::fs::File, String>) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(state_dir).map_err(|e| format!("{state_dir}: {e}"))?;
    let lock = take(&format!("{state_dir}/update.lock"))?;
    if let Some(why) = super::layout::setup_blocked(&Current::load(home)) {
        return Err(why);
    }
    Ok(lock)
}

/// The real machine: files of a home, its state directory and the processes that hold its locks.
pub struct RealHome {
    pub home: PathBuf,
    pub state_dir: String,
    pub me: PathBuf,
    /// The lock of the supervisor and the two markers that ask it to leave (`setup::real::supervisor_files`).
    lock: String,
    markers: [String; 2],
}

impl RealHome {
    pub fn new(home: &Path, cfg: &crate::config::Config) -> Result<RealHome, String> {
        // A test never makes the handle of a real install (the fake `HomeOps` is the test's machine).
        assert!(!cfg!(test), "tests do not touch a real install");
        let (lock, markers) = crate::setup::supervisor_files(cfg);
        Ok(RealHome { home: home.to_path_buf(), state_dir: cfg.state_dir.clone(), me: std::env::current_exe().map_err(|e| e.to_string())?, lock, markers })
    }

    fn exe(&self) -> PathBuf {
        self.home.join("ci-pool.exe")
    }
}

pub(super) fn remove_markers(markers: &[String; 2]) -> Result<(), String> {
    let mut errors = Vec::new();
    for path in markers {
        if let Err(e) = std::fs::remove_file(path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                errors.push(format!("remove {path}: {e}"));
            }
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

impl HomeOps for RealHome {
    fn in_place(&self) -> bool {
        self.me.canonicalize().ok().is_some_and(|m| Some(m) == self.exe().canonicalize().ok())
    }

    fn supervisor_running(&self) -> bool {
        super::proc::lock_held(&self.lock)
    }

    fn launcher_alive(&self) -> bool {
        super::proc::launcher_alive(&self.state_dir)
    }

    fn running_version(&self) -> Option<String> {
        let t = std::fs::read_to_string(format!("{}/status.json", self.state_dir)).ok()?;
        serde_json::from_str::<serde_json::Value>(&t).ok()?["version"].as_str().map(str::to_string)
    }

    fn my_version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }

    fn ask(&mut self, what: &str) -> Result<(), String> {
        let marker = &self.markers[usize::from(what == "stop")];
        crate::util::write_atomic(marker, b"").map_err(|e| format!("the supervisor could not be asked to leave: {marker} could not be written: {e}"))
    }

    fn clear_markers(&mut self) -> Result<(), String> {
        remove_markers(&self.markers)
    }

    fn wait(&mut self) {
        std::thread::sleep(std::time::Duration::from_secs(DRAIN_POLLS_FOR));
    }

    fn copy(&mut self) -> Result<(), String> {
        crate::setup::copy_then_rename(&self.me, &self.exe())
    }

    fn load(&mut self) -> Loaded {
        Current::load(&self.home)
    }

    fn write_current(&mut self, c: &Current) -> Result<(), String> {
        c.save(&self.home)
    }

    fn say(&mut self, m: &str) {
        println!("     binary: {m}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        in_place: bool,
        supervisor: bool,
        launcher: bool,
        version: Option<String>,
        /// Polls until a drained supervisor is gone.
        gone_after: u32,
        polls: u32,
        asked: Vec<String>,
        copied: bool,
        current: Option<Current>,
        log: Vec<String>,
        /// What a started service runs (read_back): (launcher, supervisor, version).
        after_start: Option<(bool, bool, Option<String>)>,
        mine: String,
        /// The markers cannot be written.
        unwritable: bool,
        cleanup_error: Option<String>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake { in_place: false, supervisor: false, launcher: false, version: None, gone_after: 3, polls: 0, asked: vec![], copied: false, current: None, log: vec![], after_start: None, mine: "0.2.0".into(), unwritable: false, cleanup_error: None }
        }
    }

    impl HomeOps for Fake {
        fn in_place(&self) -> bool {
            self.in_place
        }
        fn supervisor_running(&self) -> bool {
            self.supervisor
        }
        fn launcher_alive(&self) -> bool {
            self.launcher
        }
        fn running_version(&self) -> Option<String> {
            self.version.clone()
        }
        fn my_version(&self) -> String {
            self.mine.clone()
        }
        fn ask(&mut self, what: &str) -> Result<(), String> {
            if self.unwritable {
                return Err(format!("the supervisor could not be asked to leave: {what} could not be written"));
            }
            self.asked.push(what.into());
            Ok(())
        }
        fn clear_markers(&mut self) -> Result<(), String> {
            self.log.push("clear markers".into());
            self.cleanup_error.clone().map_or(Ok(()), Err)
        }
        fn wait(&mut self) {
            self.polls += 1;
            if !self.asked.is_empty() && self.polls >= self.gone_after {
                (self.supervisor, self.launcher) = (false, false);
            }
            if let Some((l, s, v)) = self.after_start.clone() {
                if self.polls >= 2 {
                    (self.launcher, self.supervisor, self.version) = (l, s, v);
                }
            }
        }
        fn copy(&mut self) -> Result<(), String> {
            if self.supervisor || self.launcher {
                return Err("in use".into());
            }
            self.copied = true;
            self.log.push("copy".into());
            Ok(())
        }
        fn load(&mut self) -> Loaded {
            self.current.clone().map_or(Loaded::Missing, Loaded::Ok)
        }
        fn write_current(&mut self, c: &Current) -> Result<(), String> {
            self.log.push("write current.json".into());
            self.current = Some(c.clone());
            Ok(())
        }
        fn say(&mut self, m: &str) {
            self.log.push(format!("say: {m}"));
        }
    }

    fn go(f: &mut Fake, wait: u64, may_drain: bool) -> Result<String, String> {
        let p = plan(f, "D:/pool/state", "D:/pool/ci-pool.toml");
        place(f, &p, wait, may_drain)
    }

    fn named(c: &str) -> Current {
        Current { current: c.into(), ..Default::default() }
    }

    #[test]
    fn who_must_leave_is_the_table_of_what_runs_against_what_will_run_after_setup() {
        // (what runs: supervisor, launcher, version) x (in place, current.json names, my version) -> (drain, will_run)
        struct Row(&'static str, bool, bool, bool, Option<&'static str>, Option<&'static str>, &'static str, bool, &'static str);
        let rows = [
            // name, in_place, supervisor, launcher, running version, current names, my version, drain?, will run
            Row("nothing runs", true, false, false, None, None, "0.2.0", false, "0.2.0"),
            Row("a plain supervisor of this program", true, true, false, Some("0.2.0"), None, "0.2.0", true, "0.2.0"),
            Row("a launcher, same program, same current", true, true, true, Some("0.2.0"), None, "0.2.0", false, "0.2.0"),
            Row("a launcher with a newer current (the updated install)", true, true, true, Some("0.3.0"), Some("0.3.0-cccccccc"), "0.2.0", false, "0.3.0"),
            Row("an updated install whose supervisor is not the newer current", true, true, true, Some("0.2.0"), Some("0.3.0-cccccccc"), "0.2.0", true, "0.3.0"),
            Row("a newer build over an older launcher (a copy)", false, true, true, Some("0.2.0"), None, "0.4.0", true, "0.4.0"),
            Row("a newer build, nothing runs", false, false, false, None, None, "0.4.0", false, "0.4.0"),
        ];
        for Row(name, in_place, sup, launcher, running, current, mine, drain, will) in rows {
            let mut f = Fake::new();
            f.in_place = in_place;
            (f.supervisor, f.launcher, f.version) = (sup, launcher, running.map(str::to_string));
            f.mine = mine.into();
            f.current = current.map(named);
            let p = plan(&mut f, "s", "c");
            assert_eq!((p.drain, p.will_run.as_str()), (drain, will), "{name}");
            assert!(f.asked.is_empty() && !f.copied && f.log.is_empty(), "{name}: planning touches nothing");
        }
    }

    #[test]
    fn setup_from_the_home_program_on_an_updated_install_drains_nothing_and_reads_back_the_newer_current() {
        let mut f = Fake::new();
        f.in_place = true;
        f.mine = "0.2.0".into();
        f.current = Some(named("0.3.0-cccccccc"));
        (f.supervisor, f.launcher, f.version) = (true, true, Some("0.3.0".into()));
        f.after_start = Some((true, true, Some("0.3.0".into())));
        let p = plan(&mut f, "s", "c");
        assert!(!p.drain);
        assert_eq!(place(&mut f, &p, 60, true).unwrap(), "already in place");
        assert!(f.asked.is_empty() && !f.copied, "a healthy pool is not drained");
        assert_eq!(f.current.as_ref().unwrap().current, "0.3.0-cccccccc", "the newer current is kept");
        assert_eq!(read_back(&mut f, &p.will_run, "cmd", READ_BACK_POLLS).unwrap(), "version 0.3.0 runs, under the launcher");
    }

    #[test]
    fn setup_over_a_plain_supervisor_in_place_still_drains_it_then_writes_current_json() {
        let mut f = Fake::new();
        f.in_place = true;
        (f.supervisor, f.version) = (true, Some("0.2.0".into()));
        let r = go(&mut f, 60, true).unwrap();
        assert!(r.contains("finished its jobs and left"), "{r}");
        assert_eq!(f.asked, vec!["drain"]);
        let log = f.log.join("\n");
        assert!(log.find("clear markers").unwrap() < log.find("write current.json").unwrap());
        assert!(log.contains("It gets 60 s (--wait-secs N gives it longer)"), "the first message names the limit and how to lengthen it: {log}");
        let c = f.current.unwrap();
        assert_eq!((c.current.as_str(), c.state_dir.as_str(), c.config.as_str()), ("", "D:/pool/state", "D:/pool/ci-pool.toml"), "an install has a current.json");
    }

    #[test]
    fn already_in_place_with_the_right_launcher_running_touches_nothing_but_current_json() {
        let mut f = Fake::new();
        f.in_place = true;
        (f.supervisor, f.launcher, f.version) = (true, true, Some("0.2.0".into()));
        assert_eq!(go(&mut f, 60, true).unwrap(), "already in place");
        assert!(f.asked.is_empty() && !f.copied);
    }

    #[test]
    fn a_copy_over_a_running_launcher_drains_then_stops_and_the_order_is_drain_copy_current_json() {
        let mut f = Fake::new();
        (f.supervisor, f.launcher, f.version) = (true, true, Some("0.1.0".into()));
        let r = go(&mut f, 60, true).unwrap();
        assert!(r.contains("finished its jobs"), "{r}");
        let log = f.log.join("\n");
        assert!(log.find("copy").unwrap() < log.find("write current.json").unwrap());
        // It does not go on when it may not end the supervisor.
        let mut g = Fake::new();
        (g.supervisor, g.launcher) = (true, true);
        assert!(go(&mut g, 60, false).is_err_and(|e| e.contains("in use")));
        assert!(g.current.is_none());
        assert!(g.asked.is_empty() && g.log.is_empty(), "a setup that may not drain leaves the supervisor's markers alone");
        // A supervisor that never leaves keeps its jobs and setup withdraws the drain.
        let mut h = Fake::new();
        h.gone_after = 100_000;
        (h.supervisor, h.launcher) = (true, true);
        assert!(go(&mut h, 4, true).is_err_and(|e| e.contains("did not leave")));
        assert_eq!(h.asked, vec!["drain"]);
        assert_eq!(h.log.last().unwrap(), "clear markers");
        assert!(h.supervisor && h.launcher && !h.copied);
        assert!(h.current.is_none(), "nothing is written when the program could not be put in place");
    }

    #[test]
    fn setup_from_a_build_folder_writes_only_under_the_home_it_chose() {
        let root = std::env::temp_dir().join(format!("ci-pool-update-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (build, pool) = (root.join("build"), root.join("pool"));
        std::fs::create_dir_all(&build).unwrap();
        std::fs::create_dir_all(&pool).unwrap();
        // The service is registered at the pool; setup runs from the build folder: the chosen config is the pool's.
        let chosen = pool.join("ci-pool.toml").to_string_lossy().replace('\\', "/");
        let home = Path::new(&chosen).parent().unwrap().to_path_buf();
        assert_eq!(home, pool);
        let c = current_after_setup(&Loaded::Missing, false, "s", &chosen);
        c.save(&home).unwrap();
        assert!(Current::path(&pool).is_file() && !Current::path(&build).exists() && std::fs::read_dir(&build).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_guard_takes_the_update_lock_of_the_chosen_home_and_is_refused_while_a_version_is_tried() {
        let root = std::env::temp_dir().join(format!("ci-pool-update-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let state = root.join("state").to_string_lossy().replace('\\', "/");
        let first = guard(&root, &state).unwrap();
        assert!(root.join("state").join("update.lock").is_file(), "the lock is under the chosen home");
        assert!(guard(&root, &state).unwrap_err().contains("another ci-pool update is running"));
        drop(first);
        assert!(guard(&root, &state).is_ok());
        Current { current: "0.1.0-aaaaaaaa".into(), trying: "0.2.0-bbbbbbbb".into(), ..Default::default() }.save(&root).unwrap();
        assert!(guard(&root, &state).unwrap_err().contains("is trying 0.2.0-bbbbbbbb"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn setup_refuses_the_trial_published_by_an_update_that_wins_the_lock() {
        let root = std::env::temp_dir().join(format!("ci-pool-setup-race-{}", std::process::id()));
        let state = root.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let a = named("0.1.0-aaaaaaaa");
        a.save(&root).unwrap();
        let trial = a.begin_trial("0.2.0-bbbbbbbb", 42, 0).unwrap();
        let drain = state.join("drain");
        let result = guard_with(&root, state.to_str().unwrap(), |path| {
            let update = super::super::proc::take_lock(path).unwrap();
            trial.save(&root).unwrap();
            crate::util::write_atomic(&drain, b"").unwrap();
            drop(update);
            super::super::proc::take_lock(path)
        });
        let refusal = result.unwrap_err();
        assert!(refusal.contains("is trying 0.2.0-bbbbbbbb"), "{refusal}");
        assert_eq!(Current::load(&root), Loaded::Ok(trial));
        assert!(drain.is_file());
        // A refusal releases the lock for the next updater.
        drop(super::super::proc::take_lock(state.join("update.lock").to_str().unwrap()).unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    static STARTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    fn counting_start() -> Result<String, String> {
        STARTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok("the service was started again".into())
    }

    #[test]
    fn setup_that_ends_early_starts_the_service_again_on_every_path_and_not_after_its_own_start() {
        use std::sync::atomic::Ordering::SeqCst;
        // (one test: the guard is process-wide) a return, a panic and a disarm.
        STARTS.store(0, SeqCst);
        drop(RestartGuard::arm(counting_start));
        assert_eq!(STARTS.load(SeqCst), 1, "a failed step: the guard dropped");
        let r = std::panic::catch_unwind(|| {
            let _g = RestartGuard::arm(counting_start);
            panic!("a step panicked");
        });
        assert!(r.is_err());
        assert_eq!(STARTS.load(SeqCst), 2, "a panic");
        let g = RestartGuard::arm(counting_start);
        g.disarm();
        drop(g);
        assert_eq!(STARTS.load(SeqCst), 2, "setup started the service itself: nothing again");
    }

    #[test]
    fn setup_times_out_without_stopping_a_job_longer_than_the_default_wait() {
        for in_place in [false, true] {
            let mut f = Fake::new();
            f.in_place = in_place;
            (f.supervisor, f.launcher, f.version) = (true, true, Some("0.1.0".into()));
            f.gone_after = 451;
            let error = go(&mut f, 900, true).unwrap_err();
            assert!(error.contains("did not leave") && error.contains("--wait-secs"), "{error}");
            assert_eq!(f.asked, ["drain"]);
            assert_eq!(f.polls, 450);
            assert!(f.supervisor && f.launcher && !f.copied && f.current.is_none());
            assert_eq!(f.log.last().unwrap(), "clear markers");
        }
    }

    #[test]
    fn setup_cleans_markers_after_failed_drain_or_marker_write() {
        for unwritable in [false, true] {
            let mut f = Fake::new();
            (f.supervisor, f.launcher, f.unwritable) = (true, true, unwritable);
            f.gone_after = 100_000;
            let error = go(&mut f, 4, true).unwrap_err();
            assert!(error.contains(if unwritable { "could not be written" } else { "did not leave" }), "{error}");
            assert_eq!(f.log.last().unwrap(), "clear markers", "{error}");
            assert!(!f.copied && f.current.is_none());
        }
    }

    #[test]
    fn setup_reports_marker_removal_failure_alongside_any_placement_error() {
        for unwritable in [false, true] {
            let mut f = Fake::new();
            (f.supervisor, f.launcher, f.unwritable) = (true, true, unwritable);
            f.cleanup_error = Some("remove drain: access denied".into());
            let error = go(&mut f, 60, true).unwrap_err();
            assert!(error.contains("remove drain: access denied"), "{error}");
            assert_eq!(error.contains("drain could not be written"), unwritable, "{error}");
            assert_eq!(f.copied, !unwritable);
            assert!(f.current.is_none());
        }
    }

    #[test]
    fn cleanup_attempts_both_markers_and_reports_every_removal_failure() {
        let root = std::env::temp_dir().join(format!("ci-pool-marker-errors-{}", std::process::id()));
        let paths = ["drain", "stop"].map(|m| root.join(m).display().to_string());
        std::fs::create_dir_all(&paths[0]).unwrap();
        crate::util::write_atomic(&paths[1], b"").unwrap();
        assert!(remove_markers(&paths).unwrap_err().contains(&paths[0]));
        assert!(!Path::new(&paths[1]).exists());
        std::fs::create_dir(&paths[1]).unwrap();
        let e = remove_markers(&paths).unwrap_err();
        assert!(paths.iter().all(|p| e.contains(p)), "{e}");
        std::fs::remove_dir_all(root).unwrap();
        remove_markers(&paths).unwrap();
    }

    #[test]
    fn a_marker_that_cannot_be_written_is_said_at_once_and_nothing_is_replaced() {
        let mut f = Fake::new();
        (f.supervisor, f.launcher, f.unwritable) = (true, true, true);
        let e = go(&mut f, 4, true).unwrap_err();
        assert!(e.contains("could not be asked to leave") && e.contains("drain"), "{e}");
        assert_eq!(f.polls, 0, "it did not wait for a supervisor that was never asked");
        assert!(!f.copied && f.current.is_none());
    }

    #[test]
    fn the_read_back_says_which_version_runs_and_otherwise_the_one_command() {
        let mut f = Fake::new();
        f.after_start = Some((true, true, Some("0.2.0".into())));
        assert_eq!(read_back(&mut f, "0.2.0", "ci-pool setup --config c", READ_BACK_POLLS).unwrap(), "version 0.2.0 runs, under the launcher");
        // A plain supervisor after the start: FAIL with the command.
        let mut g = Fake::new();
        g.after_start = Some((false, true, Some("0.2.0".into())));
        let e = read_back(&mut g, "0.2.0", "ci-pool setup --config c", READ_BACK_POLLS).unwrap_err();
        assert!(e.contains("no launcher above it") && e.contains("`ci-pool setup --config c`"), "{e}");
        // Another version running: said.
        let mut h = Fake::new();
        h.after_start = Some((true, true, Some("0.1.0".into())));
        assert!(read_back(&mut h, "0.2.0", "x", READ_BACK_POLLS).unwrap_err().contains("runs 0.1.0 and not 0.2.0"));
        // Nothing runs.
        assert!(read_back(&mut Fake::new(), "0.2.0", "x", READ_BACK_POLLS).unwrap_err().contains("no supervisor runs"));
    }
}
