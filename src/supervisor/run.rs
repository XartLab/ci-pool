use super::*;

/// What taking the lock of a state directory came to.
pub(crate) enum Lock {
    Taken(File),
    /// Another supervisor has it: this start is not needed, and it is not a failure.
    Held,
    /// It could not be taken for another reason (no access, no such directory).
    Failed(String),
}

/// The start of the queue loop: checks the config, makes its state directory, and runs the loop
/// on a thread of its own for as long as the supervisor lives.
fn queue_starter(token: String, ask: merge_queue::Held, free: merge_queue::Room) -> QueueStart {
    Box::new(move |qc| {
        let q = merge_queue::check(qc.clone())?;
        let _ = std::fs::create_dir_all(&q.state_dir);
        let live = merge_queue::Live::supervised(q);
        let (l, t, a, r) = (live.clone(), token.clone(), ask.clone(), free.clone());
        std::thread::spawn(move || loop {
            // The queue must outlive its own failures: it has no other owner.
            let _ = catch_unwind(AssertUnwindSafe(|| merge_queue::run_held(&l, &t, true, false, Some(a.clone()), Some(r.clone()))));
            log!("merge queue stopped unexpectedly, starting it again in 60s");
            thread::sleep(Duration::from_secs(60));
        });
        Ok(live)
    })
}

/// An error of opening the lock file that says someone else has it open (Windows: a sharing or lock violation).
pub(super) fn held_by_another(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(32 | 33))
}

/// Whether this program is one of `versions\<name>\ci-pool.exe`, which only the launcher starts.
fn started_by_launcher() -> bool {
    std::env::current_exe().ok().and_then(|e| e.parent().and_then(|d| d.parent()).and_then(|v| v.file_name()).map(|n| n == "versions")).unwrap_or(false)
}

pub(crate) fn take_lock(state_dir: &str) -> Lock {
    match std::fs::OpenOptions::new().write(true).create(true).share_mode(0).open(format!("{state_dir}/ci-pool.lock")) {
        Ok(f) => Lock::Taken(f),
        Err(e) if held_by_another(&e) => Lock::Held,
        Err(e) => Lock::Failed(format!("the lock {state_dir}/ci-pool.lock cannot be taken: {e}")),
    }
}

/// A start that failed: said on stderr and kept in the fatal log beside the program, where `ci-pool` and
/// `doctor` read it (`fatal.rs`: the same failure again is a count, not a line).
pub(super) fn fatal(msg: &str) {
    fatal_in(&crate::attention::record_dir(), msg);
}

/// `fatal` for the fatal log of the directory `dir`.
pub(super) fn fatal_in(dir: &Path, msg: &str) {
    eprintln!("{msg}");
    if let Err(e) = super::fatal::append(dir, msg, now()) {
        eprintln!("the fatal log cannot be written: {e}");
    }
}

/// The log file belongs to the supervisor that holds the lock: `log::init` moves it aside when it is big, and a second
/// program writing to it would put its lines among the running one's. A program that does not hold the lock (`once`
/// without `--spawn`, run beside a supervisor) says what it has to say on stderr only. True when the file is opened.
pub(super) fn open_log(state_dir: &str, holds_the_lock: bool) -> bool {
    if holds_the_lock {
        log::init(&format!("{state_dir}/ci-pool.log"), log::ROTATE_BYTES);
    } else {
        eprintln!("this program does not hold the lock of {state_dir}: what it says goes to stderr, not to the log of the supervisor");
    }
    holds_the_lock
}

pub fn run(a: &crate::cmd::supervisor::Run, once: bool, needs: crate::config::Needs) -> i32 {
    let path = a.conf.path(needs);
    let cfg = match load_cfg(&path) {
        Ok(c) => c,
        Err(e) => {
            fatal(&e);
            return crate::exitcode::Exit::Config.code();
        }
    };
    let _ = std::fs::create_dir_all(&cfg.state_dir);
    // The lock comes before anything is written: a supervisor already runs with this state directory is
    // not a failure (the service is started again every few minutes, by design), and `log::init` would
    // move the running one's log away.
    let _lock = if !once || a.spawn {
        match take_lock(&cfg.state_dir) {
            Lock::Taken(f) => Some(f),
            Lock::Held => {
                eprintln!("another ci-pool is running with {}: nothing to do", cfg.state_dir);
                // A launcher that started this program is told so by a code of its own: a start that found the
                // lock held is not a crash of this version. Run by hand or by an older service, it is nothing to do.
                return if started_by_launcher() { crate::exitcode::Exit::LockHeld.code() } else { 0 };
            }
            Lock::Failed(e) => {
                fatal(&e);
                return crate::exitcode::Exit::Startup.code();
            }
        }
    } else {
        None
    };
    let holds_the_lock = _lock.is_some();
    open_log(&cfg.state_dir, holds_the_lock);
    // After the log's own hook: a contained panic says where it was (see `contain.rs`).
    install_hook();
    if _lock.is_some() {
        // Where this supervisor runs, for a reader whose copy of the config does not load.
        if let Err(e) = crate::attention::write_record(&crate::attention::record_dir(), &path, &cfg.state_dir, std::process::id(), now()) {
            log!("cannot write {}: {e}", crate::attention::RUN_RECORD);
        }
    }
    // What a write that was killed left beside the state files: only by the program that holds the lock, for the
    // supervisor that runs may be in the middle of a write that the sweep would take for a killed one.
    for dir in [cfg.state_dir.clone(), format!("{}/queue", cfg.state_dir)].into_iter().filter(|_| holds_the_lock) {
        let n = crate::util::sweep_temp(Path::new(&dir));
        if n > 0 {
            log!("removed {n} temp file(s) a killed write left in {dir}");
        }
    }
    let token = match gh::token(&cfg.host.gh) {
        Ok(t) => t,
        Err(e) => {
            fatal(&e);
            return crate::exitcode::Exit::Startup.code();
        }
    };
    let held: Arc<Mutex<HashSet<(String, u64)>>> = Arc::new(Mutex::new(HashSet::new()));
    // The pool is built after the queue starts; they share how many runners are free.
    let room = Arc::new(AtomicUsize::new(0));
    let (mut queue_live, mut start, mut not_started) = (None, None, None);
    if !once {
        // The queue asks the pool before it reads a failed run as a verdict.
        let set = held.clone();
        let ask: merge_queue::Held = Arc::new(move |repo: &str, run: u64| set.lock().unwrap_or_else(|e| e.into_inner()).contains(&(repo.to_lowercase(), run)));
        let seen = room.clone();
        let free: merge_queue::Room = Arc::new(move || seen.load(Ordering::Relaxed));
        let mut starter = queue_starter(token.clone(), ask, free);
        // The queue loop is always there once its config can be checked: a reloaded config can
        // switch it on or off, and changes everything it works with at its next pass
        // (`Pool::hand_queue_config`). A config that cannot be checked yet starts it when a reload
        // makes it usable.
        match starter(&queue_config(&cfg, &path)) {
            Ok(live) => {
                queue_live = Some(live);
                if cfg.queue.enabled {
                    log!("merge queue started for {:?}", cfg.owners);
                }
            }
            Err(e) => {
                if cfg.queue.enabled {
                    log!("merge queue not started: {e}");
                }
                not_started = Some(e);
            }
        }
        start = Some(starter);
    }
    let program = cfg.host.gh.clone();
    let mut pool = Pool::new(cfg, path, Arc::new(Gh::for_program(token, &program)));
    pool.reruns.held = held;
    pool.queue_live = queue_live;
    pool.queue_start = start;
    pool.queue_not_started = not_started;
    pool.listen.room = room;
    pool.run_to_end(once, a.spawn)
}

pub fn cleanup(a: &crate::cli::Conf, needs: crate::config::Needs) -> i32 {
    let path = a.path(needs);
    let cfg = match load_cfg(&path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let _ = std::fs::create_dir_all(&cfg.state_dir);
    let _lock = match take_lock(&cfg.state_dir) {
        Lock::Taken(f) => f,
        Lock::Held => {
            eprintln!("another ci-pool holds the lock of {}: stop it first", cfg.state_dir);
            return 4;
        }
        Lock::Failed(e) => {
            eprintln!("{e}");
            return 4;
        }
    };
    let token = match gh::token(&cfg.host.gh) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return 3;
        }
    };
    let program = cfg.host.gh.clone();
    Pool::new(cfg, path, Arc::new(Gh::for_program(token, &program))).cleanup();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cipool-run-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_start_while_another_supervisor_runs_is_not_a_failure_and_writes_nothing() {
        let d = temp("held");
        let state = d.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let state_dir = state.to_string_lossy().replace('\\', "/");
        let config = d.join("ci-pool.toml");
        std::fs::write(&config, crate::config::SAMPLE.replace("state_dir = \"state\"", &format!("state_dir = \"{state_dir}\""))).unwrap();
        let fatal_log = || std::fs::read(crate::attention::record_dir().join(super::super::fatal::FILE)).ok();
        let (fatal_before, record_before) = (fatal_log(), std::fs::read(crate::attention::record_dir().join(crate::attention::RUN_RECORD)).ok());
        let first = match take_lock(&state_dir) {
            Lock::Taken(f) => f,
            _ => panic!("the lock of an empty directory is taken"),
        };
        assert!(matches!(take_lock(&state_dir), Lock::Held), "a second one finds it held");
        // The service starts the program again every few minutes and after each failure: with one running that is nothing to do.
        let a = crate::cmd::supervisor::Run { conf: crate::cli::Conf { config: Some(config.to_string_lossy().into_owned()) }, spawn: false };
        // Before: it logged "another ci-pool holds the lock" to the fatal log, exited 4 (so the service was started again in a minute, for ever) and had moved the running one's log away.
        assert_eq!(run(&a, false, crate::config::Needs::Changes), 0);
        assert!(!state.join("ci-pool.log").exists(), "log::init would rotate the running supervisor's log");
        assert_eq!(fatal_log(), fatal_before, "nothing is written to the fatal log");
        assert_eq!(std::fs::read(crate::attention::record_dir().join(crate::attention::RUN_RECORD)).ok(), record_before, "and the running supervisor's record of where it runs is not replaced");
        drop(first);
        assert!(matches!(take_lock(&state_dir), Lock::Taken(_)), "free again once the holder is gone");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_program_that_does_not_hold_the_lock_does_not_open_or_rotate_the_supervisors_log() {
        let d = temp("nolock");
        let state = d.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let state_dir = state.to_string_lossy().replace('\\', "/");
        // A log over its cap, as a supervisor that ran for a day leaves it: `log::init` would move it to `.1` (while the running
        // supervisor has it open and goes on writing to the moved file).
        let log = state.join("ci-pool.log");
        std::fs::write(&log, vec![b'x'; (log::ROTATE_BYTES + 10) as usize]).unwrap();
        assert!(!open_log(&state_dir, false));
        assert!(log.exists() && !state.join("ci-pool.log.1").exists(), "the log is where the running supervisor has it");
        assert_eq!(std::fs::metadata(&log).unwrap().len(), log::ROTATE_BYTES + 10);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_panic_while_starting_up_is_written_to_the_fatal_log_before_the_program_ends_and_a_start_that_goes_well_says_nothing() {
        install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("startup-panic");
        let beside = dir.join("beside-the-program");
        std::fs::create_dir_all(&beside).unwrap();
        // Before: the panic went up through `main_loop` and the program ended with the log's line only: `ci-pool` and `doctor`
        // read the fatal log and said nothing was wrong.
        assert!(!pool.start_or_say(&beside, |_| panic!("no such topology")));
        let text = std::fs::read_to_string(beside.join(super::super::fatal::FILE)).unwrap();
        assert!(text.contains("panicked while starting up") && text.contains("no such topology") && text.contains(".rs:"), "{text}");
        assert!(super::super::fatal::last_entry(&beside).is_some());
        let quiet = dir.join("quiet");
        std::fs::create_dir_all(&quiet).unwrap();
        let mut ran = false;
        assert!(pool.start_or_say(&quiet, |_| ran = true) && ran);
        assert!(!quiet.join(super::super::fatal::FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lock_that_cannot_be_taken_for_any_other_reason_is_a_failure_with_the_reason() {
        let d = temp("failed");
        let nowhere = d.join("no").join("such").join("dir").to_string_lossy().replace('\\', "/");
        assert!(matches!(take_lock(&nowhere), Lock::Failed(m) if m.contains("cannot be taken") && m.contains("ci-pool.lock")));
        assert!(held_by_another(&std::io::Error::from_raw_os_error(32)) && held_by_another(&std::io::Error::from_raw_os_error(33)));
        assert!(!held_by_another(&std::io::Error::from_raw_os_error(5)) && !held_by_another(&std::io::Error::from_raw_os_error(3)));
        let _ = std::fs::remove_dir_all(&d);
    }
}
