//! The launcher: what `<home>\ci-pool.exe` does first. It starts the program `current.json` names
//! with the same arguments and hands the exit code back. For `run` (the service) it is also the
//! judge of an update: it starts the version being tried, decides from what the child does whether it
//! is good, and starts `current` again when it is not. Nothing here renames or replaces a program,
//! and nothing calls `schtasks`: the scheduled task never stops.
//!
//! Every decision is a pure function over `current.json` and what the child was seen to do
//! (`judge`, `forward_choice`); `serve` is the loop around them, written against `Host` so that
//! it runs against a fake process table and can be killed at every step (tests below).
use super::layout::{Current, Loaded, HOME, LAUNCHER_PROTOCOL};
use serde::{Deserialize, Serialize};

/// A trial child is good when it has been up this long and has written `status.json` twice itself.
pub const SETTLE_SECS: u64 = 60;
/// A program from before this change writes no pid: a fresh `status.json` and this long up.
pub const LEGACY_SETTLE_SECS: u64 = 90;
/// A trial child that is not good after this long has timed out (it did not fail: it was not seen to work).
pub const LIMIT_SECS: u64 = 600;
/// The supervisor writes `status.json` every cycle (3 to 5 s); its last write is fresh when it is
/// younger than this (a few cycles, one of them slow).
pub const FRESH_SECS: u64 = 30;
/// A running child whose `status.json` is older than this is said once; it is never ended for that, it may hold jobs.
pub const STALE_SECS: u64 = 180;
/// A supervisor whose status.json is this old, with no job in its last status, is ended and started
/// again. Longer than the supervisor's own watchdog (15 minutes, `supervisor/watchdog.rs`), which
/// ends it first; this is for a process the watchdog could not end.
pub const STUCK_IDLE_SECS: u64 = 25 * 60;
/// The same whatever jobs its last status held (a stuck supervisor watches none of them). Longer than
/// the watchdog's hour.
pub const STUCK_SECS: u64 = 75 * 60;
/// The exit code the launcher records for a supervisor it ended because it was stuck (the same as the
/// watchdog's): a crash, not the machine's state.
pub const EXIT_STUCK: i32 = 16;
pub const POLL_SECS: u64 = 2;
/// A bad child gets this long to leave after the drain marker before its job is ended, when it holds no job.
pub const DRAIN_GRACE_SECS: u64 = 20;
/// The program that runs is counted as crashing when it leaves this soon, or with a failure, without being asked to.
pub const MIN_UP_SECS: u64 = 60;
pub const CRASH_MAX: usize = 3;
pub const CRASH_WINDOW_SECS: u64 = 600;
pub const RESTART_WAIT_SECS: u64 = 5;
pub const RESTART_WAIT_MAX_SECS: u64 = 300;

/// What `status.json` said, as the launcher reads it for one child.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum StatusSeen {
    /// Nothing, or the file of another process.
    None,
    /// Written by a program that does not say who wrote it: fresh means written after the child started.
    Legacy { fresh: bool },
    /// Written by this very child (its pid): how many times, how long ago the last one was, how many
    /// jobs it lists and whether it says the distro's guest is in place.
    Own { writes: u64, age: u64, jobs: u32, guest_ok: bool },
}

#[derive(Debug, PartialEq, Clone)]
pub struct Seen {
    pub running: bool,
    pub exit: Option<i32>,
    pub up_secs: u64,
    pub status: StatusSeen,
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Wait,
    Good,
    Bad(String),
    /// Still up, but not seen to work in time: not a failure of the version.
    TimedOut(String),
}

/// What the launcher reads of the distro in a status: that its guest is in place, or that the guest waits
/// for something that is not this version's doing and the supervisor says so by name: the distro is
/// closed for compacting or a restart (`distro_closed`, which an earlier run's `diskpart` can keep for
/// up to two hours across a start), the pool waits to restart it when it is idle (`distro_stop_wait`,
/// `distro_pending_restart_wait`), or another install serves it (`distro_rival`). A supervisor that
/// writes its status and says why its distro is closed is well; one whose guest is not in place and
/// says nothing is not.
pub fn guest_settled(v: &serde_json::Value) -> bool {
    v["guest_ok"].as_bool().unwrap_or(true) || ["distro_closed", "distro_stop_wait", "distro_pending_restart_wait", "distro_rival"].iter().any(|k| !v[*k].is_null() && v.get(*k).is_some())
}

/// Reads `status.json` for the child with `pid`, which started at `child_start` (seconds since 1970);
/// `mtime` is when the file was last written and `now` the time of the read.
pub fn status_seen(text: &str, mtime: u64, now: u64, pid: u32, child_start: u64) -> StatusSeen {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else { return StatusSeen::None };
    match v["pid"].as_u64() {
        Some(p) if p == u64::from(pid) => StatusSeen::Own {
            writes: v["writes"].as_u64().unwrap_or(0),
            age: now.saturating_sub(mtime),
            jobs: v["jobs"].as_array().map_or(0, |j| j.len() as u32),
            guest_ok: guest_settled(&v),
        },
        Some(_) => StatusSeen::None,
        None if v.get("ts").is_some() => StatusSeen::Legacy { fresh: mtime >= child_start },
        None => StatusSeen::None,
    }
}

/// Whether a child that is being tried is good, bad, timed out, or still to be watched. Good is
/// freshness, not a total: two writes of its own pid, the last of them recent, and (when the config
/// has a distro) the guest in place.
pub fn judge(s: &Seen) -> Verdict {
    if !s.running {
        let how = s.exit.map_or("ended without an exit code".to_string(), |c| format!("exited with code {c}"));
        return Verdict::Bad(format!("it {how} after {}s, before it was judged good", s.up_secs));
    }
    match s.status {
        StatusSeen::Own { writes, age, guest_ok, .. } if writes >= 2 && age <= FRESH_SECS && guest_ok && s.up_secs >= SETTLE_SECS => return Verdict::Good,
        StatusSeen::Legacy { fresh: true } if s.up_secs >= LEGACY_SETTLE_SECS => return Verdict::Good,
        _ => {}
    }
    if s.up_secs >= LIMIT_SECS {
        let saw = match s.status {
            StatusSeen::None => "no status.json of its own".to_string(),
            StatusSeen::Own { guest_ok: false, .. } => "status.json saying the distro's guest is not in place yet (jobs wait for it)".to_string(),
            StatusSeen::Own { writes, age, .. } if age > FRESH_SECS => format!("status.json written {writes} time(s), the last {age}s ago"),
            StatusSeen::Own { writes, .. } => format!("status.json written {writes} time(s)"),
            StatusSeen::Legacy { fresh } => format!("a {} status.json without its pid", if fresh { "fresh" } else { "stale" }),
        };
        return Verdict::TimedOut(format!("after {}s it was still up but had only {saw}", s.up_secs));
    }
    Verdict::Wait
}

/// Whether a program that exits on its own was asked to: a clean exit after a real stretch of
/// running (the drain or stop marker, or a person ending the service) is; a failure or a short run is a crash.
pub fn is_crash(code: i32, up_secs: u64) -> bool {
    code != 0 || up_secs < MIN_UP_SECS
}

/// What to do when the program that runs left without being asked to: `crashes` are the times (seconds)
/// of the last exits that were not asked for, this one included.
#[derive(Debug, PartialEq)]
pub enum CrashStep {
    /// Start it again after this many seconds.
    Restart(u64),
    /// Three exits in ten minutes: the previous program is tried in its place if there is one.
    TryPrevious,
}

impl CrashStep {
    /// The wait before the next start.
    pub fn wait(&self) -> u64 {
        match self {
            CrashStep::Restart(w) => *w,
            CrashStep::TryPrevious => 0,
        }
    }
}

pub fn crash_step(times: &[u64], now: u64, streak: u32, has_previous: bool) -> CrashStep {
    let n = times.iter().filter(|t| now.saturating_sub(**t) <= CRASH_WINDOW_SECS).count();
    if n >= CRASH_MAX && has_previous {
        return CrashStep::TryPrevious;
    }
    // Without a previous program it is started again for ever, with a wait that grows to five minutes.
    let wait = if streak as usize >= CRASH_MAX { (RESTART_WAIT_SECS << (streak as usize - CRASH_MAX).min(10)).min(RESTART_WAIT_MAX_SECS) } else { RESTART_WAIT_SECS };
    CrashStep::Restart(wait)
}

/// What a command does when it reaches the launcher.
#[derive(Debug, PartialEq)]
pub enum Forward {
    /// This program is the one to run; the text, if any, is a warning to say.
    RunSelf(Option<String>),
    Run(String),
}

/// Which program a command (not the service) runs. `setup` manages the install and the launcher
/// itself, so it is always the program that was started.
pub fn forward_choice(loaded: &Loaded, exists: &dyn Fn(&str) -> bool, command: Option<&str>) -> Forward {
    if command == Some("setup") {
        return Forward::RunSelf(None);
    }
    let raw = format!("set {}=1 to run the program beside the launcher without it", super::proc::RAW_ENV);
    match loaded {
        Loaded::Missing => Forward::RunSelf(None),
        Loaded::Unreadable(e) => Forward::RunSelf(Some(format!("ci-pool: current.json cannot be read ({e}); running the program beside it ({raw})"))),
        Loaded::Ok(c) => {
            let name = c.running();
            if name == HOME {
                Forward::RunSelf(None)
            } else if !super::layout::valid_name(name) || !exists(name) {
                Forward::RunSelf(Some(format!("ci-pool: current.json names {name}, which is not in versions\\; running the program beside it ({raw})")))
            } else {
                Forward::Run(name.to_string())
            }
        }
    }
}

/// The command word of an argument list (`ci-pool <command> ...`): the first word that is not a
/// flag or the value of `--config`.
pub fn command_of(args: &[String]) -> Option<&str> {
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        if a == "--config" {
            it.next();
        } else if !a.starts_with('-') {
            return Some(a.as_str());
        }
    }
    None
}

/// The value of `--config` in an argument list.
pub fn config_of(args: &[String]) -> Option<String> {
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        if a == "--config" {
            return it.next().cloned();
        }
        if let Some(v) = a.strip_prefix("--config=") {
            return Some(v.to_string());
        }
    }
    None
}

/// Whether the directory a program runs from is an install's home (it holds `current.json` or
/// `versions\`): the program there is the launcher, and `run` is always the launcher loop, with a
/// missing `current.json` meaning "the program beside me".
pub fn is_launcher_home(has_current: bool, has_versions: bool) -> bool {
    has_current || has_versions
}

/// The state folder from the text of the config file, without the config's schema: one key of a TOML
/// document, unknown keys ignored, `state` beside the file when it is absent. The launcher reads
/// nothing else of the config, so a release that adds a key cannot make it fail.
pub fn loose_state_dir(text: &str, config_path: &str) -> String {
    let named = text.parse::<toml::Table>().ok().and_then(|t| t.get("state_dir").and_then(|v| v.as_str().map(str::to_string))).filter(|s| !s.is_empty());
    named.unwrap_or_else(|| {
        let dir = std::path::Path::new(config_path).parent().map(|p| p.to_string_lossy().replace('\\', "/")).filter(|p| !p.is_empty()).unwrap_or_else(|| ".".into());
        format!("{dir}/state")
    })
}

/// Where the launcher keeps and finds its files: what `current.json` recorded, else one loose read of
/// the config file (`read` gives its text). This is the launcher's only use of the config.
pub fn resolve_state_dir(loaded: &Loaded, config_path: &str, read: &dyn Fn(&str) -> String) -> String {
    match loaded {
        Loaded::Ok(c) if !c.state_dir.is_empty() => c.state_dir.clone(),
        _ => loose_state_dir(&read(config_path), config_path),
    }
}

/// The first act of every `ci-pool` command that is started from the launcher (`<home>\ci-pool.exe`):
/// `run` becomes the service loop, any other command is handed to the program `current.json` names.
/// `None` means this program is the one to run.
#[cfg(not(test))]
pub fn forward(args: Vec<std::ffi::OsString>) -> Option<i32> {
    use super::{layout, proc};
    if std::env::var_os(proc::RAW_ENV).is_some() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let home = exe.parent()?.to_path_buf();
    if !is_launcher_home(layout::Current::path(&home).exists(), home.join(layout::VERSIONS).is_dir()) {
        return None;
    }
    let loaded = Current::load(&home);
    let strs: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let command = command_of(&strs);
    if command == Some("run") {
        let config = config_of(&strs).unwrap_or_else(crate::config::beside_program);
        return Some(serve(&mut proc::RealHost::new(&home, &config, args)));
    }
    match forward_choice(&loaded, &|n| layout::program(&home, n).is_file(), command) {
        Forward::RunSelf(w) => {
            if let Some(w) = w {
                eprintln!("{w}");
            }
            None
        }
        Forward::Run(name) => {
            if let Err(e) = proc::check_recorded(&home, &name, &loaded) {
                eprintln!("ci-pool: {e}; running the program beside the launcher (set {}=1 to run it without the launcher)", proc::RAW_ENV);
                return None;
            }
            match proc::run_program(&layout::program(&home, &name), &args[1..], false, &|_| {}) {
                Ok(code) => Some(code),
                Err(e) => {
                    eprintln!("ci-pool: {e}; running the program beside the launcher (set {}=1 to run it without the launcher)", proc::RAW_ENV);
                    None
                }
            }
        }
    }
}

/// A test build never starts a program of an install.
#[cfg(test)]
pub fn forward(_: Vec<std::ffi::OsString>) -> Option<i32> {
    None
}

/// Why the supervisor cannot start (a state of the machine, not of a version), since when, after how many tries.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Blocked {
    pub reason: String,
    pub since: u64,
    pub tries: u32,
}

/// The version that waits to be tried and the jobs of the old supervisor it waits for.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Handover {
    pub to: String,
    pub jobs: u32,
}

/// Everything the launcher says about itself, in ONE file (`launcher.json`) written by the one writer
/// on every change and every pass. A state without a field cannot keep it: there is no other file
/// to go stale. Readers believe it only while the launcher lock is held.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct LauncherState {
    /// Filled by the host (the process id of the launcher).
    pub pid: u32,
    pub protocol: u32,
    pub since: u64,
    /// The version folder the child runs, `None` while none does.
    pub running: Option<String>,
    pub child_started: Option<u64>,
    pub blocked: Option<Blocked>,
    pub handover: Option<Handover>,
    /// The folder being tried (from `current.json`), empty when none.
    pub trying: String,
}

/// What the loop needs of the machine.
pub trait Host {
    fn take_lock(&mut self) -> Result<(), super::proc::LockError>;
    /// Whether a drain or stop marker is there: the supervisor was asked to leave.
    fn stop_asked(&mut self) -> bool;
    /// Writes the launcher's one file (atomically); the host adds the process id and protocol.
    fn publish(&mut self, s: &LauncherState);
    /// Another launcher holds the lock: says who runs, to the person (stderr), and writes nothing.
    fn already(&mut self, who: &str);
    fn load(&mut self) -> Loaded;
    fn save(&mut self, c: &Current) -> Result<(), String>;
    /// Whether the program in `folder` is the one `current` recorded for it.
    fn verify(&mut self, folder: &str, cur: &Current) -> Result<(), String>;
    /// Starts the program in `folder` (markers cleared first) as a child, in a job object that ends
    /// with it. A trial child is told so (`CI_POOL_TRIAL`) and admits no job until it is promoted.
    fn start(&mut self, folder: &str, trial: bool) -> Result<(), String>;
    /// What the child is doing now.
    fn poll(&mut self) -> Seen;
    /// Asks the child to leave (the drain marker).
    fn drain_child(&mut self) -> Result<(), String>;
    /// Ends the child and everything it started.
    fn end_child(&mut self);
    fn sleep(&mut self, secs: u64);
    fn now(&self) -> u64;
    /// A line for the person: `ci-pool.log` and the output of the launcher.
    fn say(&mut self, line: &str);
    /// A line that needs a person (the attention list when there is one, else the log).
    fn attention(&mut self, line: &str);
    /// `update.json` records what happened to a version (`ok`: it is now the current program).
    fn record(&mut self, folder: &str, ok: bool, why: &str);
    /// Replaces `<home>\ci-pool.exe` by the program in `folder`, in one call; the old launcher keeps
    /// working if this fails.
    fn upgrade_launcher(&mut self, folder: &str) -> Result<(), String>;
}

enum Ended {
    /// The child left by itself with this code after this many seconds; whether it was asked to leave.
    Exited(i32, u64, bool),
    Rejected(String),
    TimedOut(String),
    /// The trial ended with a state of the machine (no config, no token, lock held): not judged.
    NotJudged(String),
}

fn reload(h: &mut dyn Host) -> Current {
    match h.load() {
        Loaded::Ok(c) => c,
        Loaded::Missing => Current::default(),
        Loaded::Unreadable(e) => {
            h.say(&format!("current.json cannot be read ({e}): the program beside the launcher runs"));
            Current::default()
        }
    }
}

/// Watches one child until it is judged (a trial) and until it exits.
fn watch(h: &mut dyn Host, st: &mut LauncherState, folder: &str, trial: bool, ignore: Option<&str>) -> Ended {
    // A promotion that could not be written: the child keeps running and it is written again each period.
    let mut pending: Option<Current> = None;
    let mut drained = false;
    let mut drain_failed = false;
    let mut stale_said = false;
    // (the count of writes last seen, the child's `up_secs` when a write was last seen) and the age
    // of status.json at the last poll: what tells a stuck child from a wall clock that jumped.
    let mut moved: (u64, u64) = (u64::MAX, 0);
    let mut last_age = u64::MAX;
    if trial {
        loop {
            let seen = h.poll();
            if !seen.running {
                if let Some(x) = seen.exit.and_then(crate::exitcode::Exit::from_code) {
                    return Ended::NotJudged(end_bad(h, format!("the supervisor cannot start: {}", x.why())));
                }
            }
            match judge(&seen) {
                Verdict::Wait => h.sleep(POLL_SECS),
                Verdict::Good => {
                    let cur = reload(h);
                    if cur.trying != folder {
                        break;
                    }
                    let needs = cur.needs_launcher;
                    let next = cur.promote();
                    match h.save(&next) {
                        Ok(()) => promoted(h, folder, needs),
                        Err(e) => {
                            h.say(&format!("{folder} runs well but current.json could not be written ({e}); it stays up and the write is tried again every {POLL_SECS} s"));
                            pending = Some(next);
                        }
                    }
                    break;
                }
                Verdict::Bad(why) => return Ended::Rejected(end_bad(h, why)),
                Verdict::TimedOut(why) => return Ended::TimedOut(end_bad(h, why)),
            }
        }
    }
    let mut asked = false;
    loop {
        let s = h.poll();
        asked |= h.stop_asked();
        if !s.running {
            return Ended::Exited(s.exit.unwrap_or(1), s.up_secs, asked);
        }
        if st.blocked.is_some() && s.up_secs >= MIN_UP_SECS && !drain_failed {
            // It ran: whatever kept it from starting is over, and the one file says so on its next write.
            st.blocked = None;
            h.publish(st);
        }
        if let Some(next) = pending.take() {
            let needs = reload(h).needs_launcher;
            match h.save(&next) {
                Ok(()) => promoted(h, folder, needs),
                Err(_) => pending = Some(next),
            }
        }
        if let StatusSeen::Own { age, jobs, .. } = s.status {
            if age > STALE_SECS && !stale_said {
                stale_said = true;
                h.say(&format!("{folder} is running but its status.json is {age}s old: it is ended when that reaches {} minutes ({} with no job held); `ci-pool doctor` says what it sees", STUCK_SECS / 60, STUCK_IDLE_SECS / 60));
            }
            // How long it has written nothing is measured on the child's own monotonic clock (its
            // `up_secs`), from the last poll that saw a write (a new count of writes, or a file that is
            // younger than at the last poll): a wall clock that jumps is not a hang.
            let (writes, _) = moved;
            if s.up_secs < moved.1 || writes != s_writes(&s.status) || age < last_age {
                moved = (s_writes(&s.status), s.up_secs);
            }
            last_age = age;
            let still = s.up_secs.saturating_sub(moved.1);
            if still >= if jobs == 0 { STUCK_IDLE_SECS } else { STUCK_SECS } {
                h.attention(&format!("{folder} wrote no status.json for {} minutes with {jobs} job(s) held: it was ended and is started again", still / 60));
                h.end_child();
                return Ended::Exited(EXIT_STUCK, s.up_secs, false);
            }
        }
        // An update that arrives while this program runs: the supervisor is asked to leave (the
        // updater's own request can be lost when the supervisor had not started yet).
        if pending.is_none() {
            let cur = reload(h);
            if !drained && !cur.trying.is_empty() && cur.trying != folder && ignore != Some(cur.trying.as_str()) {
                if let Err(e) = h.drain_child() {
                    let reason = format!("cannot write the drain marker: {e}");
                    if !drain_failed { h.say(&reason); }
                    let b = st.blocked.get_or_insert_with(|| Blocked { reason, since: h.now(), tries: 0 });
                    b.tries += 1;
                    drain_failed = true;
                    h.publish(st);
                    h.sleep(POLL_SECS);
                    continue;
                }
                drained = true;
                st.blocked = None;
                st.trying = cur.trying.clone();
                h.say(&format!("{} is to be tried: {folder} is asked to finish its jobs and leave (as long as its jobs run)", cur.trying));
            }
            if drained {
                let jobs = if let StatusSeen::Own { jobs, .. } = s.status { jobs } else { 0 };
                let want = Some(Handover { to: cur.trying.clone(), jobs });
                if st.handover != want {
                    st.handover = want;
                    h.publish(st);
                }
            }
        }
        h.sleep(POLL_SECS);
    }
}

fn s_writes(s: &StatusSeen) -> u64 {
    if let StatusSeen::Own { writes, .. } = s { *writes } else { 0 }
}

fn promoted(h: &mut dyn Host, folder: &str, needs: u32) {
    h.record(folder, true, "");
    h.say(&format!("{folder} is running well and is now the current program"));
    if needs > LAUNCHER_PROTOCOL {
        match h.upgrade_launcher(folder) {
            Ok(()) => h.say("the launcher was replaced by this version's (it takes effect at the next start)"),
            Err(e) => h.say(&format!("the launcher could not be replaced ({e}); the old one keeps working")),
        }
    }
}

/// A trial that is not good: the child is asked to leave and, when it does not within a short grace,
/// its job object is ended. A trial admits no job until it is promoted (`CI_POOL_TRIAL`), so ending
/// it never ends a job. Returns what to say.
fn end_bad(h: &mut dyn Host, why: String) -> String {
    if let Err(e) = h.drain_child() { h.say(&format!("cannot drain the rejected trial: {e}")); }
    let mut waited = 0;
    while waited < DRAIN_GRACE_SECS && h.poll().running {
        h.sleep(POLL_SECS);
        waited += POLL_SECS;
    }
    h.end_child();
    why
}

/// The service. Returns the exit code of the program that ran last when that was asked of it (the
/// drain or stop marker, or a person ending it); a program that leaves otherwise is started again.
pub fn serve(h: &mut dyn Host) -> i32 {
    // One launcher per home, by a lock that dies with its holder: a second one changes nothing.
    match h.take_lock() {
        Ok(()) => {}
        Err(super::proc::LockError::Busy(who)) => { h.already(&who); return 0; }
        Err(super::proc::LockError::Failed(e)) => { h.say(&format!("blocked: launcher: {e}")); return 1; }
    }
    let mut st = LauncherState { protocol: LAUNCHER_PROTOCOL, since: h.now(), ..Default::default() };
    h.publish(&st);
    // Set after a rejection until the current program is running again, so what is said follows what happened.
    let mut rejected: Option<String> = None;
    // Folders not to start in this run of the launcher (their program is gone or changed, or did not start).
    let mut skip: Vec<String> = Vec::new();
    // A trial whose rejection could not be written: it is not tried again by this launcher.
    let mut ignore: Option<String> = None;
    let mut crashes: Vec<u64> = Vec::new();
    let mut streak = 0u32;
    let mut said_stuck = false;
    let mut said_blocked = false;
    loop {
        let cur = reload(h);
        let trial = !cur.trying.is_empty() && ignore.as_deref() != Some(cur.trying.as_str());
        // Every pass writes the one file again, whatever the pass was.
        st.trying = cur.trying.clone();
        h.publish(&st);
        if trial && cur.exhausted() {
            let why = format!("it was started {} times and the launcher never got to judge it (it ended the launcher or the machine)", cur.attempts);
            if !reject(h, &cur.trying.clone(), &why, false, &mut rejected) {
                ignore = Some(cur.trying.clone());
            }
            continue;
        }
        let folder = if trial {
            cur.trying.clone()
        } else {
            let previous = cur.previous.as_str();
            let usable = |name: &&str| !name.is_empty() && !skip.iter().any(|s| s == name) && (*name == cur.running() || !cur.failed.iter().any(|s| s == name));
            let Some(name) = [cur.running(), previous, HOME].into_iter().find(usable) else {
                h.say("blocked: launcher: no usable program remains");
                return 1;
            };
            name.to_string()
        };
        if let Err(e) = h.verify(&folder, &cur) {
            h.say(&format!("{folder} is not started: {e} (set {}=1 to run the program beside the launcher without it)", super::proc::RAW_ENV));
            if trial {
                if !reject(h, &folder, &format!("its file is not what was installed: {e}"), false, &mut rejected) {
                    ignore = Some(folder.clone());
                }
            } else if folder != HOME {
                skip.push(folder);
            } else {
                h.say(&format!("blocked: launcher: {folder} failed verification: {e}"));
                return 1;
            }
            continue;
        }
        if trial {
            if let Err(e) = h.save(&cur.bump()) {
                h.say(&format!("current.json could not be written ({e}): this trial is not started; the program that runs is"));
                ignore = Some(folder.clone());
                continue;
            }
            h.say(&format!("trying {folder}"));
        }
        if let Err(e) = h.start(&folder, trial) {
            if trial {
                if !reject(h, &folder, &format!("it did not start: {e}"), false, &mut rejected) {
                    ignore = Some(folder.clone());
                }
                continue;
            }
            if folder != HOME {
                h.say(&format!("{folder} did not start ({e}): the program beside the launcher runs instead (set {}=1 to run it without the launcher)", super::proc::RAW_ENV));
                skip.push(folder);
                continue;
            }
            h.say(&format!("blocked: launcher: no program could be started: {e}"));
            return 1;
        }
        st.running = Some(folder.clone());
        st.child_started = Some(h.now());
        h.publish(&st);
        if let Some(why) = rejected.take() {
            h.say(&format!("running {folder} again ({why})"));
        }
        let ended = watch(h, &mut st, &folder, trial, ignore.as_deref());
        // The child is gone, so nothing runs and nothing waits for it any more, whatever comes next.
        (st.running, st.child_started, st.handover) = (None, None, None);
        h.publish(&st);
        match ended {
            Ended::Rejected(why) => {
                if !reject(h, &folder, &why, false, &mut rejected) {
                    ignore = Some(folder.clone());
                }
            }
            Ended::TimedOut(why) => {
                if !reject(h, &folder, &why, true, &mut rejected) {
                    ignore = Some(folder.clone());
                }
            }
            Ended::NotJudged(why) => {
                if !reject(h, &folder, &why, true, &mut rejected) {
                    ignore = Some(folder.clone());
                }
            }
            Ended::Exited(code, up, asked) => {
                let after = reload(h);
                // The child left because an update asked it to: what current.json names now runs.
                if code == 0 && !after.trying.is_empty() && ignore.as_deref() != Some(after.trying.as_str()) {
                    continue;
                }
                if !is_crash(code, up) || (asked && code == 0) {
                    return code;
                }
                // The machine is in a state the program cannot start in: that is not a crashing version.
                if let Some(x) = crate::exitcode::Exit::from_code(code) {
                    streak += 1;
                    blocked_wait(h, &mut st, x, streak, &mut said_blocked);
                    continue;
                }
                said_blocked = false;
                st.blocked = None;
                // A program that leaves without being asked, again and again.
                if up >= MIN_UP_SECS {
                    streak = 0;
                }
                streak += 1;
                let now = h.now();
                crashes.push(now);
                crashes.retain(|t| now.saturating_sub(*t) <= CRASH_WINDOW_SECS);
                crash_response(h, &after, &folder, &mut crashes, &mut streak, &mut said_stuck, now);
            }
        }
    }
}

/// A program that left without being asked: the previous one is tried after enough exits, else the same
/// one is started again after a growing wait.
fn crash_response(h: &mut dyn Host, after: &Current, folder: &str, crashes: &mut Vec<u64>, streak: &mut u32, said_stuck: &mut bool, now: u64) {
    let has_previous = after.fall_back_to_previous(now).is_some();
    match crash_step(crashes, now, *streak, has_previous) {
        CrashStep::TryPrevious => {
            if let Some(next) = after.fall_back_to_previous(now) {
                let (bad, prev) = (after.running().to_string(), next.trying.clone());
                match h.save(&next) {
                    Ok(()) => {
                        h.say(&format!("{bad} left {} times in {} minutes without being asked to: {prev} is tried in its place and {bad} is listed as failed", crashes.len(), CRASH_WINDOW_SECS / 60));
                        h.attention(&format!("{bad} keeps crashing: the previous program {prev} was started in its place"));
                        crashes.clear();
                        *streak = 0;
                    }
                    Err(e) => {
                        h.say(&format!("{bad} keeps crashing and current.json could not be written to go back ({e}): it is started again after a wait"));
                        // Not at once: a disk that refuses the write is no place for a start loop.
                        h.sleep(crash_step(crashes, now, *streak, false).wait());
                    }
                }
            }
        }
        CrashStep::Restart(wait) => {
            if *streak as usize >= CRASH_MAX && !*said_stuck {
                *said_stuck = true;
                let n = *streak;
                h.say(&format!("{folder} left {n} times without being asked to and there is no previous program to go back to: it is started again, with a wait that grows to {RESTART_WAIT_MAX_SECS} s"));
                h.attention(&format!("{folder} keeps crashing and there is no previous program"));
            }
            h.sleep(wait);
        }
    }
}

/// The supervisor ended with a state of the machine (no config, no token, lock held): said once (log,
/// attention and `doctor`), then waited for with a growing wait. No version is blamed.
fn blocked_wait(h: &mut dyn Host, st: &mut LauncherState, x: crate::exitcode::Exit, streak: u32, said: &mut bool) {
    let since = st.blocked.as_ref().map_or_else(|| h.now(), |b| b.since);
    st.blocked = Some(Blocked { reason: x.why().to_string(), since, tries: streak });
    h.publish(st);
    if !*said {
        *said = true;
        h.say(&format!("the supervisor cannot start: {}: it is started again with a wait that grows to {RESTART_WAIT_MAX_SECS} s, and no version is blamed", x.why()));
        h.attention(&format!("the supervisor cannot start: {}", x.why()));
    }
    h.sleep(crash_step(&[], 0, streak.max(CRASH_MAX as u32), false).wait());
}

/// Writes the rejection of `folder` (`timed_out`: it ran out of time, which is kept apart from a
/// failure). False when it could not be written: the program that runs is started anyway, and the
/// version is not tried again by this launcher.
fn reject(h: &mut dyn Host, folder: &str, why: &str, timed_out: bool, rejected: &mut Option<String>) -> bool {
    let cur = reload(h);
    let now = h.now();
    let next = if cur.trying != folder { cur } else if timed_out { cur.reject_timed_out(now) } else { cur.reject() };
    if let Err(e) = h.save(&next) {
        h.say(&format!("{folder} was bad ({why}) but current.json could not be written ({e}): the program that runs is started"));
        return false;
    }
    if matches!(h.load(), Loaded::Ok(c) if c.trying == folder) {
        h.say(&format!("{folder} was bad ({why}) but current.json still names it as the version to try: the program that runs is started"));
        return false;
    }
    h.record(folder, false, why);
    let kind = if timed_out { format!("not judged (the automatic update tries it again after a day, and gives up after {} such tries)", super::layout::MAX_NOT_JUDGED) } else { "rejected".to_string() };
    h.say(&format!("{folder} was {kind}: {why}"));
    *rejected = Some(format!("{folder} was {}", if timed_out { "timed out" } else { "rejected" }));
    true
}

#[cfg(test)]
pub(crate) mod fake {
    //! A process table and a folder, with a clock that only `sleep` moves. Every call that changes
    //! something is a step; at `die_at` the launcher dies there (a panic with `Died`, caught by the
    //! test), and what the launcher had started dies with it (its job object).
    use super::*;
    use std::collections::BTreeMap;

    pub struct Died;

    #[derive(Clone, Copy, Debug)]
    pub enum Behaviour {
        /// Writes status.json 5s after it starts and every 10s after, until told to leave.
        Healthy,
        ExitsAtOnce(i32),
        /// Exits with this code at once when it was started before this time, and is healthy after it (the machine was mended).
        ExitsUntil(i32, u64),
        NeverWrites,
        WritesTwiceThenDies,
        /// Writes once and then nothing, forever.
        Hangs,
        /// Like `Hangs`, and lists two jobs that end at `Fake::jobs_until`.
        HangsWithJobs,
        /// Writes three times and then nothing, forever; alive.
        Stale,
        /// Writes every 10 s like `Healthy`, but the wall clock jumped two hours ahead of the file's time.
        ClockJumped,
        /// Healthy, but the guest is not in place.
        GuestWaits,
        /// Healthy until this many seconds, then leaves with 0 on its own (a person ended it).
        LeavesAfter(u64),
        /// Healthy, but a program from before the pid and counter were written.
        Legacy,
        /// Never starts.
        NoProgram,
    }

    pub struct Child {
        pub folder: String,
        pub started: u64,
        pub pid: u32,
        pub drained_at: Option<u64>,
    }

    pub struct Fake {
        pub files: String,
        pub exists_current: bool,
        pub programs: BTreeMap<String, Behaviour>,
        pub child: Option<Child>,
        pub clock: u64,
        pub steps: usize,
        pub die_at: Option<usize>,
        pub end_at: u64,
        pub log: Vec<String>,
        pub pid_seq: u32,
        pub save_fails: bool,
        /// The n-th call of `save` (from 1) fails.
        pub fail_saves: Vec<usize>,
        pub saves: usize,
        pub recorded: Vec<(String, bool)>,
        pub launcher_replaced: Option<String>,
        pub stopped_at_end: bool,
        /// current.json is rewritten like this when the clock reaches the time (an update arriving).
        pub at: Vec<(u64, Current)>,
        /// Jobs listed by a child until this time; a draining child leaves only after it.
        pub jobs_until: u64,
        pub bad_hash: Vec<String>,
        pub announced: bool,
        pub attention: Vec<String>,
        /// (folder, trial, clock) of every start.
        pub starts: Vec<(String, bool, u64)>,
        /// The clock when the child's job object was ended.
        pub ended_at: Vec<u64>,
        /// Where this host writes its log (the state folder it was given), and what it wrote there.
        pub state_dir: String,
        pub logged: Vec<(String, String)>,
        /// Who holds the launcher lock (another launcher), if anyone.
        pub lock_held: Option<String>,
        pub fail_next_drain: bool,
        /// The drain or stop marker is there from this time on.
        pub stop_marker_from: Option<u64>,
        /// Every state the launcher wrote, in order.
        pub published: Vec<LauncherState>,
        pub already_said: Vec<String>,
        pub recorded_why: Vec<String>,
    }

    pub struct Finished;

    impl Fake {
        pub fn new(cur: &Current) -> Fake {
            Fake { files: serde_json::to_string(cur).unwrap(), exists_current: true, programs: BTreeMap::new(), child: None, clock: 1000, steps: 0, die_at: None, end_at: 1000 + 1500, log: vec![], pid_seq: 100, save_fails: false, fail_saves: vec![], saves: 0, recorded: vec![], launcher_replaced: None, stopped_at_end: false, at: vec![], jobs_until: 0, bad_hash: vec![], announced: false, attention: vec![], starts: vec![], ended_at: vec![], state_dir: String::new(), logged: vec![], lock_held: None, fail_next_drain: false, stop_marker_from: None, published: vec![], already_said: vec![], recorded_why: vec![] }
        }

        fn step(&mut self, what: &str) {
            self.steps += 1;
            if self.die_at == Some(self.steps) {
                self.log.push(format!("{}: DIED before {what}", self.steps));
                self.child = None;
                std::panic::resume_unwind(Box::new(Died));
            }
            self.log.push(format!("{}: {what}", self.steps));
        }

        pub fn cur(&self) -> Current {
            serde_json::from_str(&self.files).unwrap()
        }

        pub fn running_folder(&self) -> Option<&str> {
            self.child.as_ref().map(|c| c.folder.as_str())
        }

        pub fn started(&self, folder: &str) -> usize {
            self.starts.iter().filter(|s| s.0 == folder).count()
        }

        fn writes(&self, b: Behaviour, up: u64) -> StatusSeen {
            let jobs = if self.clock < self.jobs_until { 2 } else { 0 };
            let own = |writes, age, jobs, guest_ok| StatusSeen::Own { writes, age, jobs, guest_ok };
            match b {
                Behaviour::Healthy | Behaviour::LeavesAfter(_) | Behaviour::ExitsUntil(..) => if up >= 5 { own((up - 5) / 10 + 1, (up - 5) % 10, jobs, true) } else { StatusSeen::None },
                Behaviour::GuestWaits => if up >= 5 { own((up - 5) / 10 + 1, (up - 5) % 10, 0, false) } else { StatusSeen::None },
                Behaviour::WritesTwiceThenDies => if up >= 15 { own(2, up - 15, 0, true) } else if up >= 5 { own(1, up - 5, 0, true) } else { StatusSeen::None },
                Behaviour::Hangs => if up >= 5 { own(1, up - 5, 0, true) } else { StatusSeen::None },
                Behaviour::HangsWithJobs => if up >= 5 { own(1, up - 5, jobs, true) } else { StatusSeen::None },
                Behaviour::ClockJumped => if up >= 5 { own((up - 5) / 10 + 1, (up - 5) % 10 + 7200, 0, true) } else { StatusSeen::None },
                Behaviour::Stale => if up >= 25 { own(3, up - 25, 0, true) } else if up >= 5 { own((up - 5) / 10 + 1, (up - 5) % 10, 0, true) } else { StatusSeen::None },
                Behaviour::Legacy => if up >= 5 { StatusSeen::Legacy { fresh: true } } else { StatusSeen::None },
                _ => StatusSeen::None,
            }
        }
    }

    impl Host for Fake {
        fn take_lock(&mut self) -> Result<(), super::super::proc::LockError> {
            self.lock_held.clone().map_or(Ok(()), |who| Err(super::super::proc::LockError::Busy(who)))
        }

        fn stop_asked(&mut self) -> bool {
            self.stop_marker_from.is_some_and(|t| self.clock >= t)
        }

        fn publish(&mut self, s: &LauncherState) {
            self.announced = true;
            self.published.push(s.clone());
        }

        fn already(&mut self, who: &str) {
            self.already_said.push(who.to_string());
        }

        fn load(&mut self) -> Loaded {
            if self.exists_current { Loaded::Ok(self.cur()) } else { Loaded::Missing }
        }

        fn save(&mut self, c: &Current) -> Result<(), String> {
            self.step(&format!("write current.json (current={}, trying={}, attempts={})", c.current, c.trying, c.attempts));
            self.saves += 1;
            if self.save_fails || self.fail_saves.contains(&self.saves) {
                return Err("disk full".into());
            }
            self.exists_current = true;
            self.files = serde_json::to_string(c).unwrap();
            Ok(())
        }

        fn verify(&mut self, folder: &str, _: &Current) -> Result<(), String> {
            if self.bad_hash.iter().any(|f| f == folder) { Err("its SHA-256 is not the one current.json recorded".into()) } else { Ok(()) }
        }

        fn start(&mut self, folder: &str, trial: bool) -> Result<(), String> {
            self.step(&format!("start {folder}{}", if trial { " (trial)" } else { "" }));
            match self.programs.get(folder) {
                Some(Behaviour::NoProgram) | None => Err("the program is not there".into()),
                Some(_) => {
                    self.pid_seq += 1;
                    self.starts.push((folder.to_string(), trial, self.clock));
                    self.child = Some(Child { folder: folder.to_string(), started: self.clock, pid: self.pid_seq, drained_at: None });
                    Ok(())
                }
            }
        }

        fn poll(&mut self) -> Seen {
            if self.clock >= self.end_at {
                self.stopped_at_end = true;
                std::panic::resume_unwind(Box::new(Finished));
            }
            let Some(c) = &self.child else { return Seen { running: false, exit: Some(1), up_secs: 0, status: StatusSeen::None } };
            let b = self.programs[&c.folder];
            let up = self.clock - c.started;
            let mut seen = Seen { running: true, exit: None, up_secs: up, status: self.writes(b, up) };
            match b {
                Behaviour::ExitsAtOnce(code) if up >= 1 => (seen.running, seen.exit) = (false, Some(code)),
                Behaviour::ExitsUntil(code, t) if up >= 1 && c.started < t => (seen.running, seen.exit) = (false, Some(code)),
                Behaviour::WritesTwiceThenDies if up >= 40 => (seen.running, seen.exit) = (false, Some(70)),
                Behaviour::LeavesAfter(s) if up >= s => (seen.running, seen.exit) = (false, Some(0)),
                Behaviour::Healthy | Behaviour::Legacy | Behaviour::GuestWaits | Behaviour::LeavesAfter(_) | Behaviour::HangsWithJobs | Behaviour::ExitsUntil(..) => {
                    if c.drained_at.is_some_and(|d| self.clock >= d + 3) && self.clock >= self.jobs_until {
                        (seen.running, seen.exit) = (false, Some(0));
                    }
                }
                _ => {}
            }
            seen
        }

        fn drain_child(&mut self) -> Result<(), String> {
            self.step("ask the child to leave (drain marker)");
            if std::mem::take(&mut self.fail_next_drain) { return Err("disk full".into()); }
            let now = self.clock;
            if let Some(c) = &mut self.child {
                c.drained_at = Some(now);
            }
            Ok(())
        }

        fn end_child(&mut self) {
            self.step("end the child's job");
            self.ended_at.push(self.clock);
            self.child = None;
        }

        fn sleep(&mut self, secs: u64) {
            self.clock += secs;
            let now = self.clock;
            let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.at).into_iter().partition(|(t, _)| *t <= now);
            self.at = later;
            for (_, c) in due {
                self.files = serde_json::to_string(&c).unwrap();
            }
        }

        fn now(&self) -> u64 {
            self.clock
        }

        fn say(&mut self, line: &str) {
            self.log.push(format!("say: {line}"));
            self.logged.push((self.state_dir.clone(), line.to_string()));
        }

        fn attention(&mut self, line: &str) {
            self.attention.push(line.to_string());
        }

        fn record(&mut self, folder: &str, ok: bool, why: &str) {
            self.step(&format!("record {folder} {}", if ok { "good" } else { "rejected" }));
            self.recorded_why.push(why.to_string());
            self.recorded.push((folder.to_string(), ok));
        }

        fn upgrade_launcher(&mut self, folder: &str) -> Result<(), String> {
            self.step(&format!("replace the launcher by {folder}"));
            self.launcher_replaced = Some(folder.to_string());
            Ok(())
        }
    }

    /// Runs `serve` until it returns, dies or the clock reaches its end.
    pub fn run(f: &mut Fake) -> Result<i32, &'static str> {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve(f)));
        match r {
            Ok(code) => Ok(code),
            Err(p) if p.is::<Died>() => Err("died"),
            Err(p) if p.is::<Finished>() => Err("finished"),
            Err(p) => std::panic::resume_unwind(p),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::layout::RETRY_TIMED_OUT_SECS;
    use super::fake::*;
    use super::*;

    const A: &str = "0.1.0-aaaaaaaa";
    const B: &str = "0.2.0-bbbbbbbb";

    fn quiet<R>(f: impl FnOnce() -> R) -> R {
        // The fake kills the launcher with a panic payload; keep the default hook from printing it.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let old = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |i| {
                if i.payload().is::<Died>() || i.payload().is::<Finished>() {
                    return;
                }
                old(i)
            }));
        });
        f()
    }

    fn trial_of(current: &str, trying: &str) -> Current {
        Current { current: current.into(), trying: trying.into(), tried_at: 1000, ..Default::default() }
    }

    fn machine(trying: Behaviour) -> Fake {
        let mut f = Fake::new(&trial_of(A, B));
        f.programs.insert(A.into(), Behaviour::Healthy);
        f.programs.insert(B.into(), trying);
        f
    }

    #[test]
    fn a_promoted_child_drains_for_the_next_trial_when_the_updater_dies() {
        quiet(|| {
            let mut f = machine(Behaviour::Healthy);
            f.at.push((1200, trial_of(B, A)));
            assert_eq!(run(&mut f), Err("finished"));
            assert_eq!(f.cur().running(), A);
            assert_eq!(f.recorded, [(B.into(), true), (A.into(), true)]);
        });
    }

    #[test]
    fn a_failed_drain_is_reported_then_retried_before_claiming_handover() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: A.into(), ..Default::default() });
            for n in [A, B] { f.programs.insert(n.into(), Behaviour::Healthy); }
            f.fail_next_drain = true;
            f.at.push((1100, trial_of(A, B)));
            assert_eq!(run(&mut f), Err("finished"));
            assert_eq!(f.cur().running(), B);
            assert!(f.published.iter().any(|s| s.blocked.as_ref().is_some_and(|b| b.reason.contains("disk full")) && s.handover.is_none()));
            assert!(f.published.last().unwrap().blocked.is_none());
        });
    }

    #[test]
    fn two_bad_versions_try_previous_once_then_wait_longer_and_say_why() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: B.into(), previous: A.into(), ..Default::default() });
            for n in [A, B] { f.programs.insert(n.into(), Behaviour::ExitsAtOnce(70)); }
            assert_eq!(run(&mut f), Err("finished"));
            assert_eq!(f.starts.iter().filter(|(n,_,_)| n == A).count(), 1);
            assert!(f.starts.windows(3).any(|w| w[2].2 - w[1].2 > w[1].2 - w[0].2));
            assert!(f.log.iter().any(|l| l.contains("wait that grows")));
        });
    }

    #[test]
    fn an_unstartable_home_exits_with_a_blocker() {
        let mut f = Fake::new(&Current::default());
        assert_eq!(run(&mut f), Ok(1));
        assert!(f.log.iter().any(|l| l.contains("blocked: launcher:")));
    }

    fn own(writes: u64, age: u64) -> StatusSeen {
        StatusSeen::Own { writes, age, jobs: 0, guest_ok: true }
    }

    #[test]
    fn what_a_child_did_is_judged() {
        let s = |running, exit, up, status| Seen { running, exit, up_secs: up, status };
        assert_eq!(judge(&s(true, None, 10, StatusSeen::None)), Verdict::Wait);
        assert_eq!(judge(&s(true, None, 70, own(1, 1))), Verdict::Wait, "written once is not two cycles");
        assert_eq!(judge(&s(true, None, 30, own(5, 1))), Verdict::Wait, "two cycles but not up long enough to be sure");
        assert_eq!(judge(&s(true, None, 60, own(2, 1))), Verdict::Good);
        assert_eq!(judge(&s(true, None, 500, own(900, FRESH_SECS))), Verdict::Good, "a long run is good by its last write, not by a count");
        assert_eq!(judge(&s(true, None, 300, own(900, FRESH_SECS + 1))), Verdict::Wait, "many writes long ago are not a sign of life now");
        assert!(matches!(judge(&s(false, Some(0), 40, own(2, 1))), Verdict::Bad(w) if w.contains("exited with code 0")), "dying before the settle time is bad");
        assert!(matches!(judge(&s(false, None, 1, StatusSeen::None)), Verdict::Bad(_)));
        // Still up and not seen to work: timed out, which is not the same as failed.
        assert!(matches!(judge(&s(true, None, LIMIT_SECS, StatusSeen::None)), Verdict::TimedOut(w) if w.contains("no status.json")));
        assert!(matches!(judge(&s(true, None, LIMIT_SECS, own(1, 1))), Verdict::TimedOut(w) if w.contains("1 time")));
        assert!(matches!(judge(&s(true, None, LIMIT_SECS, own(9, 100))), Verdict::TimedOut(w) if w.contains("100s ago")));
        // Good also needs the guest in place; or it says why it waits.
        let waits = StatusSeen::Own { writes: 9, age: 1, jobs: 0, guest_ok: false };
        assert_eq!(judge(&s(true, None, 100, waits)), Verdict::Wait);
        assert!(matches!(judge(&s(true, None, LIMIT_SECS, waits)), Verdict::TimedOut(w) if w.contains("guest")));
        // A program from before the pid was written: fresh file and 90 s.
        let legacy = |fresh| StatusSeen::Legacy { fresh };
        assert_eq!(judge(&s(true, None, 89, legacy(true))), Verdict::Wait);
        assert_eq!(judge(&s(true, None, 90, legacy(true))), Verdict::Good);
        assert!(matches!(judge(&s(true, None, LIMIT_SECS, legacy(false))), Verdict::TimedOut(_)), "a stale file of the program that ran before is not a sign of life");
    }

    #[test]
    fn status_json_is_read_for_the_child_that_was_started_and_no_other() {
        let mine = r#"{"ts":"x","version":"0.2.0","pid":77,"started":5,"writes":3,"jobs":[1,2],"guest_ok":false}"#;
        assert_eq!(status_seen(mine, 90, 100, 77, 100), StatusSeen::Own { writes: 3, age: 10, jobs: 2, guest_ok: false });
        assert_eq!(status_seen(mine, 0, 100, 78, 100), StatusSeen::None, "another process's file");
        // The distro closed for compacting (what an earlier run's diskpart keeps for up to two hours) is not a start that failed.
        let closed = r#"{"ts":"x","version":"0.2.0","pid":77,"started":5,"writes":3,"jobs":[],"guest_ok":false,"distro_closed":{"why":"its image is being compacted","for_secs":30,"held_by":9}}"#;
        assert_eq!(status_seen(closed, 90, 100, 77, 100), StatusSeen::Own { writes: 3, age: 10, jobs: 0, guest_ok: true });
        for k in ["distro_stop_wait", "distro_pending_restart_wait", "distro_rival"] {
            let t = format!(r#"{{"pid":77,"writes":3,"guest_ok":false,"{k}":"x"}}"#);
            assert!(matches!(status_seen(&t, 90, 100, 77, 100), StatusSeen::Own { guest_ok: true, .. }), "{k}");
        }
        let nulls = r#"{"pid":77,"writes":3,"guest_ok":false,"distro_closed":null,"distro_rival":null}"#;
        assert!(matches!(status_seen(nulls, 90, 100, 77, 100), StatusSeen::Own { guest_ok: false, .. }), "a null says nothing is wrong with the hold");
        assert_eq!(status_seen(r#"{"ts":"x"}"#, 150, 160, 78, 100), StatusSeen::Legacy { fresh: true });
        assert_eq!(status_seen(r#"{"ts":"x"}"#, 99, 160, 78, 100), StatusSeen::Legacy { fresh: false });
        assert_eq!(status_seen("not json", 150, 160, 78, 100), StatusSeen::None);
    }

    #[test]
    fn a_command_runs_the_program_current_json_names_and_setup_always_runs_itself() {
        let here = |n: &str| n == A;
        let cur = |c: &str| Loaded::Ok(Current { current: c.into(), ..Default::default() });
        assert_eq!(forward_choice(&cur(A), &here, Some("doctor")), Forward::Run(A.into()));
        assert_eq!(forward_choice(&cur(A), &here, Some("setup")), Forward::RunSelf(None));
        assert_eq!(forward_choice(&Loaded::Missing, &here, Some("doctor")), Forward::RunSelf(None));
        assert_eq!(forward_choice(&cur(""), &here, None), Forward::RunSelf(None));
        assert_eq!(forward_choice(&cur(HOME), &here, None), Forward::RunSelf(None));
        // Every message that falls back names the escape.
        assert!(matches!(forward_choice(&cur(B), &here, None), Forward::RunSelf(Some(w)) if w.contains("not in versions") && w.contains("CI_POOL_RAW=1")));
        assert!(matches!(forward_choice(&cur("..\\evil"), &here, None), Forward::RunSelf(Some(_))));
        assert!(matches!(forward_choice(&Loaded::Unreadable("x".into()), &here, None), Forward::RunSelf(Some(w)) if w.contains("CI_POOL_RAW=1")));
        // What a trial names is never what a command runs.
        let trial = Loaded::Ok(trial_of(A, B));
        assert_eq!(forward_choice(&trial, &|_| true, Some("status")), Forward::Run(A.into()));
        let args: Vec<String> = ["ci-pool.exe", "--config", "x", "run"].iter().map(|s| s.to_string()).collect();
        assert_eq!(command_of(&args), Some("run"), "the value of --config is not the command");
        assert_eq!(config_of(&args).as_deref(), Some("x"));
        assert_eq!(config_of(&["a".into(), "--config=y".into()]).as_deref(), Some("y"));
        assert_eq!(command_of(&["a".into(), "--version".into()]), None);
        assert_eq!(command_of(&["ci-pool.exe".into(), "run".into()]), Some("run"));
    }

    #[test]
    fn a_home_is_a_launcher_home_with_or_without_current_json() {
        assert!(is_launcher_home(true, false) && is_launcher_home(false, true) && is_launcher_home(true, true));
        assert!(!is_launcher_home(false, false), "a build run from a folder of its own is a plain program");
    }

    #[test]
    fn the_launcher_reads_one_key_of_the_config_and_no_schema() {
        // A key this build does not know, a table it does not know, a bad value elsewhere: none of it matters.
        let text = "state_dir = \"E:/pool/state\"\nsome_new_key = 7\n[brand_new]\nx = [1, 2]\n[host]\nmax_jobs = \"not a number\"\n";
        assert_eq!(loose_state_dir(text, "E:/pool/ci-pool.toml"), "E:/pool/state");
        assert_eq!(loose_state_dir("owners = []\n", "E:/pool/ci-pool.toml"), "E:/pool/state", "absent: the folder `state` beside the file");
        assert_eq!(loose_state_dir("this is not toml [", "ci-pool.toml"), "./state");
        assert_eq!(loose_state_dir("state_dir = \"\"\n", "D:\\x\\c.toml"), "D:/x/state");
    }

    #[test]
    fn a_config_the_launchers_own_schema_refuses_does_not_stop_a_trial_from_being_judged_good() {
        quiet(|| {
            // A release added a key and a table; this build's schema would refuse the file.
            let text = "state_dir = \"E:/pool/state\"\nowners = []\na_key_of_the_next_release = 1\n[a_table_of_the_next_release]\nx = 2\n";
            assert!(crate::config::parse(text).is_err(), "the schema of this build refuses it");
            // current.json knows nothing yet (an install from before): the loose read gives the folder.
            let dir = resolve_state_dir(&Loaded::Missing, "E:/pool/ci-pool.toml", &|_| text.to_string());
            assert_eq!(dir, "E:/pool/state");
            // And once `update` has written it, the file is not read at all.
            let known = Loaded::Ok(Current { state_dir: "E:/else/state".into(), ..Default::default() });
            assert_eq!(resolve_state_dir(&known, "x.toml", &|_| panic!("the config is not read")), "E:/else/state");
            let mut f = machine(Behaviour::Healthy);
            f.state_dir = dir;
            assert_eq!(run(&mut f), Err("finished"));
            assert_eq!(f.cur().current, B, "the trial was judged good");
            assert!(f.logged.iter().any(|(d, l)| d == "E:/pool/state" && l.contains("is running well")), "the log line is written in the state folder: {:?}", f.logged);
            // A bad one says why, in the same place.
            let mut g = machine(Behaviour::ExitsAtOnce(70));
            g.state_dir = "E:/pool/state".into();
            let _ = run(&mut g);
            assert!(g.logged.iter().any(|(d, l)| d == "E:/pool/state" && l.contains("was rejected") && l.contains("exited with code 70")), "{:?}", g.logged);
        });
    }

    #[test]
    fn the_launcher_and_its_host_never_load_the_config_with_the_schema() {
        let src = include_str!("proc.rs").replace("\r\n", "\n");
        let code = src.split("\n#[cfg(test)]\nmod tests").next().unwrap();
        for bad in ["load_cfg", "config::load(", "parse_file", "settings::"] {
            assert!(!code.contains(bad), "proc.rs reads the config with its schema ({bad}): a release that adds a key would make every later trial fail with no reason");
        }
    }

    #[test]
    fn a_good_trial_becomes_current_and_keeps_running() {
        quiet(|| {
            let mut f = machine(Behaviour::Healthy);
            assert_eq!(run(&mut f), Err("finished"));
            let c = f.cur();
            assert_eq!((c.current.as_str(), c.previous.as_str(), c.trying.as_str()), (B, A, ""));
            assert_eq!(f.running_folder(), Some(B));
            assert_eq!(f.recorded, vec![(B.to_string(), true)]);
            assert_eq!(f.launcher_replaced, None, "this release needs no newer launcher");
            assert_eq!(f.starts[0], (B.to_string(), true, 1000), "the trial is started as a trial: it admits no job until it is current");
            // "running well" is said after current.json says so.
            let log = f.log.join("\n");
            assert!(log.find("write current.json (current=0.2.0-bbbbbbbb, trying=").unwrap() < log.find("say: 0.2.0-bbbbbbbb is running well").unwrap(), "{log}");
        });
    }

    #[test]
    fn a_trial_that_fails_is_rejected_and_one_that_runs_out_of_time_is_kept_apart() {
        quiet(|| {
            for b in [Behaviour::ExitsAtOnce(70), Behaviour::WritesTwiceThenDies, Behaviour::NoProgram, Behaviour::NeverWrites, Behaviour::Hangs, Behaviour::GuestWaits] {
                let timed_out = matches!(b, Behaviour::NeverWrites | Behaviour::Hangs | Behaviour::GuestWaits);
                let mut f = machine(b);
                assert_eq!(run(&mut f), Err("finished"), "{b:?}");
                let c = f.cur();
                assert_eq!((c.current.as_str(), c.trying.as_str(), c.failed.clone()), (A, "", vec![B.to_string()]), "{b:?}\n{}", f.log.join("\n"));
                assert_eq!(f.running_folder(), Some(A), "{b:?}");
                assert_eq!(c.timed_out.contains_key(B), timed_out, "{b:?}: a timeout is recorded apart from a failure");
                assert!(!c.auto_may_try("0.2.0", 1100), "auto reads this");
                let a_day_on = 2000 + RETRY_TIMED_OUT_SECS;
                assert_eq!(c.auto_may_try("0.2.0", a_day_on), timed_out, "{b:?}: only a timeout is tried once more after 24 h");
                assert_eq!(f.recorded, vec![(B.to_string(), false)], "{b:?}");
                // Said in the order it happened: rejected after the write, running again after the start.
                let log = f.log.join("\n");
                let (w, s, r) = (log.find("write current.json (current=0.1.0-aaaaaaaa, trying=,"), log.find("start 0.1.0-aaaaaaaa"), log.find("running 0.1.0-aaaaaaaa again"));
                assert!(w < s && s < r && r.is_some(), "{b:?}\n{log}");
            }
        });
    }

    #[test]
    fn a_hung_child_is_asked_to_leave_and_then_ended() {
        quiet(|| {
            let mut f = machine(Behaviour::Hangs);
            let _ = run(&mut f);
            let log = f.log.join("\n");
            assert!(log.find("drain marker").unwrap() < log.find("end the child's job").unwrap(), "{log}");
        });
    }

    #[test]
    fn the_program_that_runs_is_asked_to_leave_and_the_trial_starts_only_after_it_has_gone() {
        quiet(|| {
            // Jobs of the supervisor that runs: the drain waits for them, and only then is the trial started.
            let mut f = Fake::new(&Current { current: A.into(), ..Default::default() });
            f.programs.insert(A.into(), Behaviour::Healthy);
            f.programs.insert(B.into(), Behaviour::Healthy);
            f.jobs_until = 1000 + 400;
            f.at.push((1100, Current { current: A.into(), trying: B.into(), tried_at: 1100, ..Default::default() }));
            assert_eq!(run(&mut f), Err("finished"));
            let b = f.starts.iter().find(|s| s.0 == B).expect("the trial was started");
            assert!(b.2 >= f.jobs_until, "the trial started at {} while jobs ran until {}", b.2, f.jobs_until);
            assert!(f.log.iter().any(|l| l.contains("is asked to finish its jobs and leave")), "the launcher asks for the drain itself");
            // While the old one drains, what it still holds is said; once the trial starts nothing waits.
            assert!(f.published.iter().any(|p| matches!(&p.handover, Some(h) if h.to == B && h.jobs == 2)), "{:?}", f.published);
            assert_eq!(f.published.last().unwrap().handover, None);
            // No cap: the old supervisor was waited for as long as its jobs ran (here 400 s, well past the old 20 s grace).
            assert!(b.2 - 1100 >= 300);
            assert_eq!(f.cur().current, B);
        });
    }

    #[test]
    fn a_version_that_exits_with_a_state_of_the_machine_is_never_counted_as_crashing() {
        quiet(|| {
            for code in [12, 13, 14] {
                let mut f = Fake::new(&Current { current: B.into(), previous: A.into(), ..Default::default() });
                f.programs.insert(A.into(), Behaviour::Healthy);
                f.programs.insert(B.into(), Behaviour::ExitsAtOnce(code));
                f.end_at = 1000 + 3000;
                assert_eq!(run(&mut f), Err("finished"));
                let c = f.cur();
                assert_eq!((c.current.as_str(), c.previous.as_str(), c.failed.len()), (B, A, 0), "code {code}: nothing is blamed and previous is not tried");
                assert_eq!(f.started(A), 0);
                assert!(f.started(B) > 3);
                assert_eq!(f.log.iter().filter(|l| l.contains("the supervisor cannot start")).count(), 1, "said once");
                assert_eq!(f.attention.len(), 1);
                assert!(f.published.iter().any(|p| p.blocked.as_ref().is_some_and(|b| b.tries >= 1 && !b.reason.is_empty())), "doctor can say why");
            }
            // The same code during a trial: not judged, recorded like a timeout, never failed for good, previous untouched.
            let mut g = machine(Behaviour::ExitsAtOnce(14));
            assert_eq!(run(&mut g), Err("finished"));
            let c = g.cur();
            assert!(c.timed_out.contains_key(B) && c.failed == vec![B.to_string()] && c.current == A && c.previous.is_empty());
            assert!(!c.auto_may_try("0.2", 2000) || !c.auto_may_try("0.2.0", 2000), "held for now");
            assert!(c.auto_may_try("0.2.0", 2000 + RETRY_TIMED_OUT_SECS), "tried again after a day");
        });
    }

    #[test]
    fn a_mended_machine_clears_blocked_in_the_next_pass_and_no_state_keeps_it() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: B.into(), ..Default::default() });
            f.programs.insert(B.into(), Behaviour::ExitsUntil(12, 1000 + 400));
            f.end_at = 1000 + 900;
            assert_eq!(run(&mut f), Err("finished"));
            let first = f.published.iter().position(|p| p.blocked.is_some()).expect("it was blocked");
            let tries = f.published.iter().filter_map(|p| p.blocked.as_ref()).map(|b| b.tries).max().unwrap();
            assert!(tries >= 2, "the tries are counted");
            let last = f.published.last().unwrap();
            assert!(last.blocked.is_none() && last.running.as_deref() == Some(B), "fixed: the next write says nothing is blocked: {last:?}");
            assert!(f.published[first..].iter().rev().take_while(|p| p.running.is_some()).all(|p| p.blocked.is_none()) || last.blocked.is_none());
            // The since of a block is kept while it lasts.
            let sinces: std::collections::BTreeSet<u64> = f.published.iter().filter_map(|p| p.blocked.as_ref()).map(|b| b.since).collect();
            assert_eq!(sinces.len(), 1);
        });
    }

    #[test]
    fn a_refused_trial_leaves_no_handover_in_the_file_on_any_of_the_four_paths() {
        quiet(|| {
            // Each: the old supervisor drains for the update (handover is written), then the trial is refused.
            for path in ["verify", "save", "start", "exhausted"] {
                let mut f = Fake::new(&Current { current: A.into(), ..Default::default() });
                f.programs.insert(A.into(), Behaviour::Healthy);
                if path != "start" {
                    f.programs.insert(B.into(), Behaviour::Healthy);
                }
                f.jobs_until = 1000 + 100;
                let mut trying = Current { current: A.into(), trying: B.into(), tried_at: 1020, ..Default::default() };
                if path == "exhausted" {
                    trying.attempts = 99;
                }
                f.at.push((1020, trying));
                match path {
                    "verify" => f.bad_hash.push(B.into()),
                    "save" => f.fail_saves = (2..40).collect(),
                    _ => {}
                }
                f.end_at = 1000 + 600;
                assert_eq!(run(&mut f), Err("finished"), "{path}");
                assert!(f.published.iter().any(|p| p.handover.is_some()), "{path}: it was waiting for the old one");
                let after = f.published.iter().rposition(|p| p.handover.is_some()).unwrap();
                assert!(f.published[after + 1..].iter().all(|p| p.handover.is_none()) && f.published.last().unwrap().handover.is_none(), "{path}: {:?}", f.published.last());
            }
        });
    }

    /// What `ci-pool update.json` shows after the launcher's own records (what the real host writes).
    fn shown(f: &Fake) -> crate::update::State {
        let mut st = crate::update::State::default();
        for (i, (folder, ok)) in f.recorded.iter().enumerate() {
            if !ok {
                st = st.failure(f.clock, crate::update::layout::version_of(folder).unwrap(), &f.recorded_why[i]);
            }
        }
        st
    }

    #[test]
    fn auto_follows_what_the_launcher_itself_records_a_timeout_after_a_day_a_failure_never_and_three_timeouts_never() {
        quiet(|| {
            let day = RETRY_TIMED_OUT_SECS;
            let ask = |st: &crate::update::State, c: &Current, at: u64| crate::update::should_auto_install(st, c, "0.1.0", "0.2.0", at);
            // A timeout, through the launcher's own `reject` path: no at +23 h, yes at +25 h.
            let mut f = machine(Behaviour::Hangs);
            f.end_at = 1000 + 900;
            assert_eq!(run(&mut f), Err("finished"));
            let (c, st) = (f.cur(), shown(&f));
            assert!(st.failed.is_some(), "the launcher wrote the display record that used to gate auto");
            let at = c.timed_out[B];
            assert!(!ask(&st, &c, at + 23 * 3600) && ask(&st, &c, at + 25 * 3600) && day == 24 * 3600);
            // A truly failed one stays no.
            let mut g = machine(Behaviour::ExitsAtOnce(70));
            assert_eq!(run(&mut g), Err("finished"));
            let (c, st) = (g.cur(), shown(&g));
            assert!(c.timed_out.is_empty() && !ask(&st, &c, 1000 + 30 * day));
            // Not judged three times: failed for auto for good.
            let mut cur = c_after_timeouts(1);
            for _ in 1..crate::update::layout::MAX_NOT_JUDGED {
                let mut h = Fake::new(&Current { trying: B.into(), failed: vec![], ..cur.clone() });
                h.programs.insert(A.into(), Behaviour::Healthy);
                h.programs.insert(B.into(), Behaviour::Hangs);
                h.end_at = 1000 + 900;
                assert_eq!(run(&mut h), Err("finished"));
                cur = h.cur();
            }
            assert_eq!(cur.not_judged[B], crate::update::layout::MAX_NOT_JUDGED);
            assert!(!ask(&crate::update::State::default(), &cur, cur.timed_out[B] + 30 * day), "never again after three");
            let once = c_after_timeouts(1);
            assert!(ask(&crate::update::State::default(), &once, once.timed_out[B] + 25 * 3600));
        });
    }

    fn c_after_timeouts(n: u32) -> Current {
        let mut f = machine(Behaviour::Hangs);
        f.end_at = 1000 + 900;
        assert_eq!(run(&mut f), Err("finished"));
        assert_eq!(f.cur().not_judged[B], n);
        f.cur()
    }

    #[test]
    fn a_clean_exit_with_a_stop_marker_is_a_stop_not_a_crash() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: A.into(), ..Default::default() });
            f.programs.insert(A.into(), Behaviour::LeavesAfter(30));
            f.stop_marker_from = Some(1010);
            assert_eq!(run(&mut f), Ok(0), "asked to stop: the launcher ends too, it does not start it again");
            assert_eq!(f.started(A), 1);
            // The same exit with no marker is a crash and is started again.
            let mut g = Fake::new(&Current { current: A.into(), ..Default::default() });
            g.programs.insert(A.into(), Behaviour::LeavesAfter(30));
            assert_eq!(run(&mut g), Err("finished"));
            assert!(g.started(A) > 1);
        });
    }

    #[test]
    fn a_second_launcher_in_the_same_home_changes_nothing() {
        quiet(|| {
            let mut f = machine(Behaviour::Healthy);
            f.lock_held = Some("pid 77".into());
            let before = f.files.clone();
            assert_eq!(run(&mut f), Ok(0));
            assert!(!f.announced && f.published.is_empty() && f.starts.is_empty() && f.files == before && f.saves == 0, "{:?}", f.log);
            assert!(f.log.is_empty() && f.logged.is_empty(), "no log line either: {:?}", f.log);
            assert_eq!(f.already_said, vec!["pid 77".to_string()], "who runs is said to the person");
        });
    }

    #[test]
    fn a_program_from_before_the_pid_was_written_is_good_by_a_fresh_file_and_staying_up() {
        quiet(|| {
            let mut f = machine(Behaviour::Legacy);
            let _ = run(&mut f);
            assert_eq!(f.cur().current, B);
        });
    }

    #[test]
    fn an_install_without_current_json_runs_the_home_program_under_the_launcher_and_says_it_is_alive() {
        quiet(|| {
            let mut f = Fake::new(&Current::default());
            f.exists_current = false;
            f.programs.insert(HOME.into(), Behaviour::Healthy);
            f.programs.insert(B.into(), Behaviour::Healthy);
            assert_eq!(run(&mut f), Err("finished"));
            assert!(f.announced, "an update checks that a launcher is there before it hands anything over");
            assert_eq!(f.published[0].protocol, LAUNCHER_PROTOCOL);
            assert_eq!(f.running_folder(), Some(HOME));
            // The first update arrives: the supervisor leaves for it and the launcher starts the new one.
            let mut g = Fake::new(&Current::default());
            g.exists_current = false;
            g.programs.insert(HOME.into(), Behaviour::Healthy);
            g.programs.insert(B.into(), Behaviour::Healthy);
            g.at.push((1100, Current { trying: B.into(), tried_at: 1100, ..Default::default() }));
            g.exists_current = true;
            g.files = serde_json::to_string(&Current::default()).unwrap();
            assert_eq!(run(&mut g), Err("finished"));
            let c = g.cur();
            assert_eq!((c.current.as_str(), c.previous.as_str(), g.running_folder()), (B, HOME, Some(B)), "{}", g.log.join("\n"));
        });
    }

    #[test]
    fn the_service_that_asked_to_leave_for_an_update_is_followed_by_what_current_json_names() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: A.into(), ..Default::default() });
            f.programs.insert(A.into(), Behaviour::Healthy);
            f.programs.insert(B.into(), Behaviour::Healthy);
            f.end_at = 1000 + 300;
            f.at.push((1100, Current { current: A.into(), trying: B.into(), tried_at: 1100, ..Default::default() }));
            assert_eq!(run(&mut f), Err("finished"));
            let c = f.cur();
            assert_eq!((c.current.as_str(), c.previous.as_str()), (B, A), "{}", f.log.join("\n"));
        });
    }

    #[test]
    fn a_child_that_leaves_on_purpose_ends_the_launcher_and_one_that_crashes_is_started_again() {
        quiet(|| {
            let mut g = Fake::new(&Current { current: A.into(), ..Default::default() });
            g.programs.insert(A.into(), Behaviour::LeavesAfter(120));
            assert_eq!(run(&mut g), Ok(0), "a clean exit after a real run: it was asked to, and the task leaves it");
            let mut f = Fake::new(&Current { current: A.into(), ..Default::default() });
            f.programs.insert(A.into(), Behaviour::ExitsAtOnce(5));
            assert_eq!(run(&mut f), Err("finished"), "a failure is not the end of the service");
            assert!(f.started(A) > 3);
        });
    }

    #[test]
    fn a_promoted_version_that_crashes_three_times_in_ten_minutes_gives_way_to_the_previous_one() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: B.into(), previous: A.into(), ..Default::default() });
            f.programs.insert(A.into(), Behaviour::Healthy);
            f.programs.insert(B.into(), Behaviour::ExitsAtOnce(70));
            assert_eq!(run(&mut f), Err("finished"));
            let c = f.cur();
            assert_eq!((c.current.as_str(), c.previous.as_str(), c.trying.as_str(), c.failed.clone()), (A, "", "", vec![B.to_string()]), "{}", f.log.join("\n"));
            assert_eq!(f.started(B), 3, "three exits, then no more");
            assert!(f.starts.iter().any(|s| s.0 == A && s.1), "the previous program is tried like any trial");
            assert_eq!(f.attention.len(), 1, "{:?}", f.attention);
            // Less than three exits in ten minutes are only restarted.
            assert_eq!(crash_step(&[100, 200], 200, 2, true), CrashStep::Restart(RESTART_WAIT_SECS));
            assert_eq!(crash_step(&[100, 200, 900], 900, 3, true), CrashStep::Restart(RESTART_WAIT_SECS), "the first is out of the window");
            assert_eq!(crash_step(&[100, 200, 300], 300, 3, true), CrashStep::TryPrevious);
        });
    }

    #[test]
    fn when_current_json_cannot_be_written_to_go_back_the_start_waits_before_the_next() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: B.into(), previous: A.into(), ..Default::default() });
            f.programs.insert(A.into(), Behaviour::Healthy);
            f.programs.insert(B.into(), Behaviour::ExitsAtOnce(70));
            f.save_fails = true;
            f.end_at = 1000 + 600;
            assert_eq!(run(&mut f), Err("finished"));
            let gaps: Vec<u64> = f.starts.windows(2).map(|w| w[1].2 - w[0].2).collect();
            assert!(!gaps.is_empty() && gaps.iter().all(|g| *g >= RESTART_WAIT_SECS), "every restart after the failed write waits: {gaps:?}");
            assert_eq!(f.cur().current, B, "nothing was changed");
        });
    }

    #[test]
    fn a_crashing_version_with_no_previous_is_started_again_for_ever_with_a_growing_wait_and_said_once() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: B.into(), ..Default::default() });
            f.programs.insert(B.into(), Behaviour::ExitsAtOnce(70));
            f.end_at = 1000 + 7200;
            assert_eq!(run(&mut f), Err("finished"));
            assert_eq!(f.log.iter().filter(|l| l.contains("no previous program to go back to")).count(), 1);
            let gaps: Vec<u64> = f.starts.windows(2).map(|w| w[1].2 - w[0].2).collect();
            assert!(gaps.windows(2).all(|g| g[0] <= g[1]) && *gaps.last().unwrap() == RESTART_WAIT_MAX_SECS + POLL_SECS, "{gaps:?}");
            assert_eq!(f.cur().current, B);
            assert_eq!(RESTART_WAIT_SECS << 3, 40);
            assert_eq!(crash_step(&[], 0, 30, false), CrashStep::Restart(RESTART_WAIT_MAX_SECS));
        });
    }

    #[test]
    fn a_child_whose_status_stays_stale_past_the_limit_is_ended_said_and_started_again() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: A.into(), ..Default::default() });
            f.programs.insert(A.into(), Behaviour::Stale);
            f.end_at = 1000 + STUCK_IDLE_SECS + 120;
            assert_eq!(run(&mut f), Err("finished"));
            assert_eq!(f.ended_at.len(), 1, "ended once: {:?}", f.ended_at);
            assert!(f.attention.iter().any(|l| l.contains("wrote no status.json for 25 minutes with 0 job(s)")), "{:?}", f.attention);
            assert_eq!(f.running_folder(), Some(A), "started again");
        });
    }

    #[test]
    fn a_wall_clock_that_jumps_is_not_a_stuck_child_while_it_keeps_writing() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: A.into(), ..Default::default() });
            f.programs.insert(A.into(), Behaviour::ClockJumped);
            f.end_at = 1000 + STUCK_SECS + 600;
            assert_eq!(run(&mut f), Err("finished"));
            assert!(f.ended_at.is_empty(), "never ended: {:?} {:?}", f.ended_at, f.attention);
        });
    }

    #[test]
    fn a_child_that_is_alive_with_a_stale_status_is_not_ended_before_the_limit() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: A.into(), ..Default::default() });
            f.programs.insert(A.into(), Behaviour::Stale);
            f.end_at = 1000 + 900;
            assert_eq!(run(&mut f), Err("finished"));
            assert!(f.ended_at.is_empty() && f.running_folder() == Some(A));
            assert_eq!(f.log.iter().filter(|l| l.contains("it is ended when that reaches")).count(), 1, "said once");
        });
    }

    #[test]
    fn a_program_whose_file_is_not_what_was_installed_is_not_started() {
        quiet(|| {
            // A trial whose hash differs is rejected with the reason; the current program runs.
            let mut f = machine(Behaviour::Healthy);
            f.bad_hash.push(B.into());
            assert_eq!(run(&mut f), Err("finished"));
            assert_eq!(f.started(B), 0);
            assert_eq!((f.cur().current.as_str(), f.cur().failed.clone()), (A, vec![B.to_string()]));
            assert!(f.log.iter().any(|l| l.contains("is not started") && l.contains("CI_POOL_RAW=1")), "{:?}", f.log);
            // The current program that changed: the previous one runs; both changed: the program beside the launcher.
            let mut g = Fake::new(&Current { current: B.into(), previous: A.into(), ..Default::default() });
            for p in [A, B, HOME] {
                g.programs.insert(p.into(), Behaviour::Healthy);
            }
            g.bad_hash.push(B.into());
            let _ = run(&mut g);
            assert_eq!(g.running_folder(), Some(A));
            let mut h = Fake::new(&Current { current: B.into(), previous: A.into(), ..Default::default() });
            for p in [A, B, HOME] {
                h.programs.insert(p.into(), Behaviour::Healthy);
            }
            h.bad_hash.extend([A.to_string(), B.to_string()]);
            let _ = run(&mut h);
            assert_eq!(h.running_folder(), Some(HOME));
        });
    }

    #[test]
    fn a_promotion_that_cannot_be_written_keeps_the_version_up_and_is_written_again() {
        quiet(|| {
            let mut f = machine(Behaviour::Healthy);
            // Save 1 is the attempt count; 2 and 3 are the promotion, which fails.
            f.fail_saves = vec![2, 3];
            assert_eq!(run(&mut f), Err("finished"));
            assert_eq!(f.started(B), 1, "it was never stopped and started again for it");
            assert_eq!(f.cur().current, B, "{}", f.log.join("\n"));
            assert_eq!(f.cur().attempts, 0, "attempts are not held against a version that is up");
        });
    }

    #[test]
    fn a_rejection_that_cannot_be_written_still_starts_the_current_program_and_does_not_loop() {
        quiet(|| {
            let mut f = machine(Behaviour::ExitsAtOnce(70));
            f.fail_saves = (2..40).collect();
            assert_eq!(run(&mut f), Err("finished"), "{}", f.log.join("\n"));
            assert_eq!(f.running_folder(), Some(A));
            assert_eq!(f.started(B), 1, "the trial that was rejected is not tried again by this launcher");
        });
    }

    #[test]
    fn a_trial_started_three_times_without_being_judged_is_rejected() {
        quiet(|| {
            let mut f = machine(Behaviour::Healthy);
            f.files = serde_json::to_string(&Current { attempts: 3, ..trial_of(A, B) }).unwrap();
            let _ = run(&mut f);
            let c = f.cur();
            assert_eq!((c.current.as_str(), c.failed.clone()), (A, vec![B.to_string()]));
        });
    }

    #[test]
    fn a_current_program_that_is_gone_falls_back_to_the_program_beside_the_launcher() {
        quiet(|| {
            let mut f = Fake::new(&Current { current: A.into(), ..Default::default() });
            f.programs.insert(HOME.into(), Behaviour::Healthy);
            let _ = run(&mut f);
            assert_eq!(f.running_folder(), Some(HOME), "{}", f.log.join("\n"));
            assert!(f.log.iter().any(|l| l.contains("did not start") && l.contains("CI_POOL_RAW=1")));
        });
    }

    #[test]
    fn a_trial_that_ends_the_launcher_every_time_is_rejected_at_the_fourth_start() {
        quiet(|| {
            let mut f = machine(Behaviour::Healthy);
            // The launcher dies right after counting each start (a version that takes the machine down with it).
            for round in 1..=3 {
                f.steps = 0;
                f.die_at = Some(2);
                assert_eq!(run(&mut f), Err("died"), "round {round}");
                assert_eq!(f.cur().attempts, round, "each start is counted before the program starts");
            }
            f.steps = 0;
            f.die_at = None;
            f.end_at = f.clock + 1500;
            assert_eq!(run(&mut f), Err("finished"));
            let c = f.cur();
            assert_eq!((c.current.as_str(), c.trying.as_str(), c.failed.clone()), (A, "", vec![B.to_string()]));
        });
    }

    #[test]
    fn a_release_that_needs_a_newer_launcher_replaces_it_only_after_it_is_good() {
        quiet(|| {
            let mut f = machine(Behaviour::Healthy);
            f.files = serde_json::to_string(&Current { needs_launcher: LAUNCHER_PROTOCOL + 1, ..trial_of(A, B) }).unwrap();
            let _ = run(&mut f);
            assert_eq!(f.launcher_replaced.as_deref(), Some(B));
            let log = f.log.join("\n");
            assert!(log.find("write current.json (current=0.2.0-bbbbbbbb").unwrap() < log.find("replace the launcher").unwrap());
            let mut g = machine(Behaviour::NeverWrites);
            g.files = serde_json::to_string(&Current { needs_launcher: LAUNCHER_PROTOCOL + 1, ..trial_of(A, B) }).unwrap();
            let _ = run(&mut g);
            assert_eq!(g.launcher_replaced, None, "a rejected release leaves the launcher alone");
        });
    }

    #[test]
    fn rollback_to_a_program_that_writes_no_version_passes() {
        quiet(|| {
            // previous is a program from before the pid and counter; `rollback` made it `trying`.
            let mut f = Fake::new(&Current { current: B.into(), previous: A.into(), trying: A.into(), tried_at: 1000, ..Default::default() });
            f.programs.insert(A.into(), Behaviour::Legacy);
            f.programs.insert(B.into(), Behaviour::Healthy);
            let _ = run(&mut f);
            let c = f.cur();
            assert_eq!((c.current.as_str(), c.previous.as_str(), c.failed.len()), (A, B, 0), "{}", f.log.join("\n"));
        });
    }

    /// The launcher dies at every step, once per run, and the scheduled task starts it again.
    /// `end` says what has to be true afterwards.
    fn sweep(title: &str, make: &dyn Fn() -> Fake, end: &dyn Fn(&Fake, &Current, &str) -> bool) -> Vec<String> {
        let mut table = vec![format!("{title}\n  n | died before                                                    | after the restart: running, current, trying, failed")];
        let mut whole = make();
        let _ = run(&mut whole);
        let total = whole.steps;
        assert!(total >= 4, "{title}: {total}");
        for n in 1..=total {
            let mut f = make();
            f.die_at = Some(n);
            assert_eq!(run(&mut f), Err("died"), "{title} {n}");
            let died = f.log.iter().rev().find(|l| l.contains("DIED")).cloned().unwrap_or_default();
            // The task starts the launcher again: a new process, the same disk.
            f.die_at = None;
            f.child = None;
            f.clock += 5;
            f.end_at = f.clock + 1500;
            f.stopped_at_end = false;
            assert_eq!(run(&mut f), Err("finished"), "{title} {n}\n{}", f.log.join("\n"));
            let c = f.cur();
            let running = f.running_folder().unwrap_or("-").to_string();
            assert!(end(&f, &c, &running), "{title}: died before step {n}: running {running}, current.json {c:?}\n{}", f.log.join("\n"));
            table.push(format!("{n:>3} | {:<62} | {running}, {}, {:?}, {}", died.split("DIED before ").nth(1).unwrap_or("-").chars().take(62).collect::<String>(), c.current, c.trying, c.failed.len()));
        }
        table
    }

    #[test]
    fn the_launcher_dying_at_any_step_leaves_a_good_program_running_after_the_next_start() {
        quiet(|| {
            let mut table = Vec::new();
            for b in [Behaviour::Healthy, Behaviour::ExitsAtOnce(70), Behaviour::NeverWrites] {
                table.extend(sweep(&format!("trial {b:?}"), &|| machine(b), &|_, c, running| {
                    running == c.current && c.trying.is_empty() && if matches!(b, Behaviour::Healthy) { c.current == B } else { c.current == A }
                }));
            }
            // The old supervisor still has jobs when the update arrives: it drains for as long as they run
            // and the trial starts after it; the launcher dies at each step of that.
            table.extend(sweep("old supervisor drains its jobs for an update", &|| {
                let mut f = Fake::new(&Current { current: A.into(), ..Default::default() });
                f.programs.insert(A.into(), Behaviour::Healthy);
                f.programs.insert(B.into(), Behaviour::Healthy);
                f.jobs_until = 1000 + 400;
                f.at.push((1100, Current { current: A.into(), trying: B.into(), tried_at: 1100, ..Default::default() }));
                f
            }, &|_, c, running| running == B && c.current == B && c.trying.is_empty()));
            // A promoted version that crashes: the launcher dies at each step of going back.
            table.extend(sweep("promoted version that crashes", &|| {
                let mut f = Fake::new(&Current { current: B.into(), previous: A.into(), ..Default::default() });
                f.programs.insert(A.into(), Behaviour::Healthy);
                f.programs.insert(B.into(), Behaviour::ExitsAtOnce(70));
                f
            }, &|_, c, running| running == A && c.current == A && c.trying.is_empty() && c.failed == vec![B.to_string()]));
            eprintln!("{}", table.join("\n"));
        });
    }
}
