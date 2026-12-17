mod last_stop;
pub use last_stop::{LastStop, StoppedRecord, STOPPED_FILE};
mod owner;
pub use owner::{Claim, Owner, claim_distro, owner_alive, owner_file, release_distro};

use crate::config::Config;
use crate::topo::Topo;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const NO_WINDOW: u32 = 0x0800_0000;

pub use crate::util::PROTO;

pub struct SlotSpec {
    pub id: u64,
    pub repo: String,
    pub mem_max_mb: u64,
    pub threads: u32,
    pub targets: u32,
    pub max_secs: u64,
    pub cpus: String,
    pub public: bool,
    /// Keep the real per-slot path and the Docker socket (class `real_paths`).
    pub real_paths: bool,
    /// The job runs code from outside the repository: its slot is one of the outside slots.
    pub outside: bool,
}

pub type Out = crate::util::Ran;

fn base(cfg: &Config) -> Command {
    let mut c = crate::prog::wsl();
    c.args(["-d", cfg.wsl.distro.as_str(), "-u", "root", "--exec"]);
    c.creation_flags(NO_WINDOW);
    c
}

pub fn decode(b: &[u8]) -> String {
    if b.contains(&0) {
        let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&w)
    } else {
        String::from_utf8_lossy(b).into_owned()
    }
}

/// Runs `c` and waits for it at most `limit` (`util::run_limited`), whatever it does.
pub fn run_with(c: Command, input: Option<Vec<u8>>, limit: Duration) -> Result<Out, String> {
    let out = crate::util::run_limited(c, input, limit)?;
    if out.dropped != 0 {
        return Err(format!("incomplete command output: {} bytes dropped", out.dropped));
    }
    Ok(out)
}

/// Why a command to the distro failed: the distro did not take it (it did not answer in time, the program could not start, or WSL
/// itself said so: `Wsl/...`), or it took it and what came back is a refusal or does not read (a protocol that differs, an owner file
/// nobody can read). Only the first is a distro that may need a restart.
#[derive(Clone, Debug, PartialEq)]
pub enum Fail {
    NoAnswer(String),
    Other(String),
}

impl Fail {
    pub fn text(&self) -> &str {
        let (Fail::NoAnswer(e) | Fail::Other(e)) = self;
        e
    }
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(self.text())
    }
}

impl From<Fail> for String {
    fn from(f: Fail) -> String {
        f.text().to_string()
    }
}

/// A command that ended with an error, as what it is: WSL's own words in its output (`Wsl/Service/E_UNEXPECTED`) are the distro not answering.
fn failed(o: &Out, what: String) -> Fail {
    if decode(&o.stdout).contains("Wsl/") || decode(&o.stderr).contains("Wsl/") { Fail::NoAnswer(what) } else { Fail::Other(what) }
}

fn guest(cfg: &Config, sub: &str, input: Option<Vec<u8>>, secs: u64) -> Result<String, Fail> {
    let mut c = base(cfg);
    c.arg(&cfg.wsl.bin).arg(sub);
    let o = run_with(c, input, Duration::from_secs(secs)).map_err(Fail::NoAnswer)?;
    if o.code != Some(0) {
        return Err(failed(&o, format!("{sub} exit {:?}: {}", o.code, decode(&o.stderr).trim())));
    }
    Ok(decode(&o.stdout))
}

pub fn slot_args(cfg: &Config, s: &SlotSpec) -> Vec<String> {
    let w = &cfg.wsl;
    let mut a: Vec<String> = vec![
        "/usr/bin/systemd-run".into(),
        "--collect".into(),
        "--wait".into(),
        "--pipe".into(),
        "--quiet".into(),
        format!("--unit=cp-{}", s.id),
        format!("--slice={}", w.slice),
    ];
    let mut props = vec![
        format!("MemoryMax={}M", s.mem_max_mb),
        "MemorySwapMax=0".to_string(),
        "OOMPolicy=continue".to_string(),
        format!("TasksMax={}", w.tasks_max),
        format!("TimeoutStopSec={}", w.stop_secs),
        "KillSignal=SIGKILL".to_string(),
        format!("RuntimeMaxSec={}", s.max_secs + 10 * cfg.host.kill_grace_secs),
    ];
    if !s.cpus.is_empty() {
        props.push(format!("AllowedCPUs={}", s.cpus));
    }
    for p in props {
        a.push("-p".into());
        a.push(p);
    }
    a.push(w.bin.clone());
    a.push("slot-exec".into());
    for (k, v) in [
        ("--id", s.id.to_string()),
        ("--repo", s.repo.clone()),
        ("--user", if s.outside { w.outside_user.clone() } else { w.user.clone() }),
        ("--slots", if s.outside { w.outside_dir.clone() } else { w.slots_dir.clone() }),
        ("--cache", w.cache_dir.clone()),
        ("--runner", w.runner_dir.clone()),
        ("--hook", w.hook.clone()),
        ("--guest-config", w.guest_config.clone()),
        ("--threads", s.threads.to_string()),
        ("--targets", s.targets.to_string()),
        ("--target-cap-mb", cfg.host.target_cap_mb.to_string()),
        ("--idle-kill", cfg.host.idle_kill_secs.to_string()),
        ("--max-secs", s.max_secs.to_string()),
        ("--max-slots", (cfg.host.max_jobs + 1).to_string()),
        ("--kill-used-mb", cfg.gc.kill_used_mb.to_string()),
    ] {
        a.push(k.into());
        a.push(v);
    }
    // An outside job always gets its own mount view, and with it no Docker socket.
    if !w.job_root.is_empty() && (!s.real_paths || s.outside) {
        a.push("--job-root".into());
        a.push(w.job_root.clone());
    }
    if s.outside {
        a.push("--outside".into());
        let config_dir = w.guest_config.rsplit_once('/').map(|x| x.0).unwrap_or("");
        for h in [w.slots_dir.as_str(), w.cache_dir.as_str(), &format!("{}.pr", w.cache_dir), w.outside_dir.as_str(), config_dir, "/home", "/root"] {
            if !h.is_empty() {
                a.push("--hide".into());
                a.push(h.to_string());
            }
        }
    }
    if s.public {
        a.push("--public".into());
    }
    for (k, v) in &cfg.env {
        a.push("--env".into());
        a.push(format!("{k}={v}"));
    }
    a
}

/// The command that puts a person where the last job of `s.repo` ran: the slot command with
/// the same limits and settings, a terminal instead of pipes, and no runner.
pub fn enter_args(cfg: &Config, s: &SlotSpec, slot: Option<usize>, cmd: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = slot_args(cfg, s)
        .into_iter()
        .map(|x| match x.as_str() {
            "--pipe" if cmd.is_none() => "--pty".to_string(),
            "slot-exec" => "slot-enter".to_string(),
            _ if x.starts_with("--unit=cp-") => format!("--unit=cp-enter-{}", s.id),
            _ => x,
        })
        .collect();
    if let Some(n) = slot {
        a.extend(["--slot".to_string(), n.to_string()]);
    }
    if let Some(c) = cmd {
        a.extend(["--cmd".to_string(), c.to_string()]);
    }
    a
}

/// Runs it on this console and returns the shell's exit code.
pub fn enter(cfg: &Config, s: &SlotSpec, slot: Option<usize>, cmd: Option<&str>) -> std::io::Result<i32> {
    let mut c = crate::prog::wsl();
    c.args(["-d", cfg.wsl.distro.as_str(), "-u", "root", "--exec"]).args(enter_args(cfg, s, slot, cmd));
    Ok(c.status()?.code().unwrap_or(1))
}

pub fn spawn_slot(cfg: &Config, s: &SlotSpec) -> std::io::Result<Child> {
    base(cfg).args(slot_args(cfg, s)).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
}

pub fn vm_running(cfg: &Config) -> Result<bool, String> {
    let mut c = crate::prog::wsl();
    c.args(["-l", "--running", "-q"]).creation_flags(NO_WINDOW);
    let o = run_with(c, None, Duration::from_secs(15))?;
    if o.code != Some(0) {
        return Err(format!("listing running distros: exit {:?}: {}", o.code, decode(&o.stderr).trim()));
    }
    Ok(decode(&o.stdout).to_lowercase().contains(&cfg.wsl.distro.to_lowercase()))
}

/// Stops every job unit of the pool that the distro lists: those by name, never by a pattern that a person's own unit
/// (`cp-enter-*`) or another program's could match. A listing that cannot be read stops nothing.
pub fn stop_units(cfg: &Config) -> bool {
    match list_job_units(cfg) {
        Ok(units) => stop_named_units(cfg, &units.into_iter().map(|u| u.name).collect::<Vec<_>>()).is_ok(),
        Err(_) => false,
    }
}

/// Whether `name` is a job unit of the pool: `cp-`, the digits of the job's id (`slot_args` names the unit `cp-<id>`), `.service`.
/// Nothing else is a unit this program starts or stops: not `cp-enter-5.service`, not a name with a flag or a pattern in it.
pub fn is_job_unit(name: &str) -> bool {
    unit_id(name).is_some()
}

/// The id of the job a unit of the pool belongs to (it is the time it was started at, in ms, times 100, and a counter).
pub fn unit_id(name: &str) -> Option<u64> {
    let id = name.strip_prefix("cp-")?.strip_suffix(".service")?;
    if id.is_empty() || id.len() > 19 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok()
}

/// What the guest says of its job units: the seconds the distro has been up (`up N`), each unit with
/// the monotonic microsecond it started at and the memory it holds now, a line `---`, then the unit
/// and the name of every process in a unit.
const UNITS_LISTING: &str = r#"units=$(systemctl list-units --plain --no-legend --no-pager 'cp-*.service') || exit $?
echo "up $(cut -d. -f1 /proc/uptime)"
while read -r u rest; do
    [ -n "$u" ] || continue
    echo "$u $(systemctl show -p ActiveEnterTimestampMonotonic --value "$u") $(systemctl show -p MemoryCurrent --value "$u")"
done <<EOF
$units
EOF
echo ---
ps -eo unit:80=,comm="#;

/// One job unit of the distro. A job's unit holds its slot and the runner processes
/// (`Runner.Listener`, `Runner.Worker`); one without a runner process is a slot that has not started
/// its runner yet, or one that ended and left its slot. A shell a person opened with `ci-pool enter`
/// (`cp-enter-*`) is not a job's.
#[derive(Clone, Debug, PartialEq)]
pub struct JobUnit {
    pub name: String,
    /// Seconds since the unit started (None: the guest did not say).
    pub age_secs: Option<u64>,
    /// Memory it holds now, in MB (None: not accounted).
    pub mem_mb: Option<u64>,
    /// A runner process lives in it.
    pub runner: bool,
}

/// The job units of `listing` (see `UNITS_LISTING`). A listing without its `---` line did not come whole: which units hold a
/// runner is then not known, and it is not "none do" (that would have them taken for slots that never started one).
pub fn job_units(listing: &str) -> Result<Vec<JobUnit>, String> {
    let lines: Vec<&str> = listing.lines().collect();
    let Some(mark) = lines.iter().position(|l| l.trim() == "---") else {
        return Err("the listing of the job units has no `---` line: it did not come whole, so which units hold a runner is not known".into());
    };
    let (units, procs) = (&lines[..mark], &lines[mark + 1..]);
    let runner_in = |unit: &str| procs.iter().any(|l| l.split_whitespace().next() == Some(unit) && l.split_whitespace().nth(1).is_some_and(|c| c.starts_with("Runner.")));
    let up: Option<u64> = units.iter().find_map(|l| l.strip_prefix("up ")).and_then(|n| n.trim().parse().ok());
    let mut seen = std::collections::HashSet::new();
    Ok(units
        .iter()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let name = w.next().filter(|u| is_job_unit(u) && seen.insert(u.to_string()))?;
            // A start of 0 is a unit that never ran; a memory that is not a number is not accounted ("[not set]", or the all-ones "no limit").
            let started_us: Option<u64> = w.next().and_then(|n| n.parse().ok()).filter(|n| *n > 0);
            let mem_mb = w.next().and_then(|n| n.parse::<u64>().ok()).filter(|n| *n < u64::MAX / 2).map(|b| b / 1_048_576);
            Some(JobUnit { name: name.to_string(), age_secs: up.zip(started_us).map(|(up, us)| up.saturating_sub(us / 1_000_000)), mem_mb, runner: runner_in(name) })
        })
        .collect())
}

/// The job units of the distro now.
pub fn list_job_units(cfg: &Config) -> Result<Vec<JobUnit>, String> {
    let mut c = base(cfg);
    c.args(["/bin/sh", "-c", UNITS_LISTING]);
    let o = run_with(c, None, Duration::from_secs(60))?;
    if o.code != Some(0) {
        return Err(format!("listing the job units: exit {:?}: {}", o.code, decode(&o.stderr).trim()));
    }
    job_units(&decode(&o.stdout))
}

/// Stops these units (a slot's unit holds its runner and everything of the job).
pub fn stop_named_units(cfg: &Config, names: &[String]) -> Result<(), String> {
    if names.is_empty() {
        return Ok(());
    }
    // Whatever was asked for, only the pool's own unit names are ever given to `systemctl stop`.
    if let Some(bad) = names.iter().find(|n| !is_job_unit(n)) {
        return Err(format!("{bad:?} is not the name of a job unit of the pool (cp-<digits>.service): nothing was stopped"));
    }
    let mut c = base(cfg);
    c.args(["/usr/bin/systemctl", "stop"]).args(names);
    let o = run_with(c, None, Duration::from_secs(90))?;
    if o.code != Some(0) {
        return Err(format!("systemctl stop: exit {:?}: {}", o.code, decode(&o.stderr).trim()));
    }
    Ok(())
}


/// Why the distro takes no job: it is about to be stopped, or was, and is not served again yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DistroClosed {
    /// Its disk image is being compacted (the distro is stopped for it, for up to hours).
    Compacting,
    /// It did not answer and is being restarted.
    Restarting,
}

impl DistroClosed {
    /// What a waiting job says.
    pub fn words(self) -> &'static str {
        match self {
            DistroClosed::Compacting => "the distro's disk image is being compacted",
            DistroClosed::Restarting => "the distro is being restarted",
        }
    }
}

/// How long the pool lets pass between two stops of the distro: one that stays short of space or does not answer is not stopped in a loop.
pub const RESTART_GAP_SECS: u64 = 600;
pub const COMPACT_GAP_SECS: u64 = 900;

/// What the pool knows of the job units earlier supervisors left in the distro: `Unknown` until the first look at them is back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leftovers {
    Unknown,
    Units(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rival {
    Unknown,
    None,
    Live,
}

/// Everything `may_stop_distro` goes by, as plain values.
#[derive(Clone, Copy, Debug)]
pub struct Facts {
    /// Jobs of this supervisor that the stop would end.
    own_jobs: usize,
    earlier: Leftovers,
    sessions: Sessions,
    rival: Rival,
    /// Other work on the distro runs already (its image is being compacted).
    busy: bool,
    /// Seconds since 1970 now, and when the pool last stopped the distro (None: never).
    now: u64,
    last_stop: Option<u64>,
}

impl Facts {
    /// Compaction counts commands on the worker. A pending restart counts them before closing.
    pub fn from_supervisor(own_jobs: usize, earlier: Leftovers, rival: Rival, busy: bool, now: u64, last_stop: Option<u64>) -> Facts {
        Facts { own_jobs, earlier, sessions: Sessions::Unknown, rival, busy, now, last_stop }
    }

    pub fn with_sessions(self, sessions: Sessions) -> Facts {
        Facts { sessions, ..self }
    }

    pub fn sessions(&self) -> Sessions {
        self.sessions
    }

    /// Setup measures the job units and sessions while it has both locks and the guest claim.
    /// A missing count, even during installation, cannot authorize a stop.
    pub fn after_the_supervisor_left(now: u64, units: Option<usize>, count: Result<usize, String>) -> Result<Facts, String> {
        let earlier = Leftovers::Units(units.ok_or("the job units in the distro cannot be listed: not stopping it")?);
        let sessions = Sessions::Count(count?);
        Ok(Facts { own_jobs: 0, earlier, sessions, rival: Rival::None, busy: false, now, last_stop: None })
    }
}

/// The permit to close the distro for a stop, which only `may_stop_distro` makes: `DistroHold::close` takes it, so the distro cannot be
/// closed (and so not stopped) without the question having been asked.
#[derive(Debug)]
pub struct MayStop(DistroClosed);

/// Whether the pool may stop the distro for `why` (`wsl --terminate`: every process in it ends). The one question both paths (its image
/// compacted, a restart of a distro that does not answer) ask, and nothing else makes the answer. It says no, in words, when: another
/// install serves it; a job of this supervisor runs in it; the units an earlier supervisor left are not known (the first look at them
/// is not back: unknown is no) or some still run; other work on it runs; or it was stopped too recently.
/// Only compaction defers the count to its worker. Both paths need a measured zero at `Closed::stop`.
pub fn may_stop_distro(why: DistroClosed, f: &Facts) -> Result<MayStop, String> {
    check_before_count(why, f)?;
    let no = match f.sessions {
        Sessions::Count(0) => return Ok(MayStop(why)),
        Sessions::Unknown if why == DistroClosed::Compacting => return Ok(MayStop(why)),
        Sessions::Unknown => "commands of someone else in it are not known".to_string(),
        Sessions::Count(_) if why == DistroClosed::Compacting => "commands of someone else run in it".into(),
        Sessions::Count(n) => format!("{n} command(s) of someone else run in the distro"),
    };
    Err(format!("the distro is not stopped ({}): {no}", why.words()))
}

pub fn check_before_count(why: DistroClosed, f: &Facts) -> Result<(), String> {
    let gap = if why == DistroClosed::Compacting { COMPACT_GAP_SECS } else { RESTART_GAP_SECS };
    let no = if f.rival == Rival::Live {
        "another install serves it and its jobs would end".to_string()
    } else if f.own_jobs > 0 {
        "jobs of this supervisor run in it".to_string()
    } else if f.earlier == Leftovers::Unknown {
        "what an earlier supervisor left in it is not known yet (the first look at it is not back)".to_string()
    } else if f.earlier != Leftovers::Units(0) {
        "job units of an earlier supervisor still run in it".to_string()
    } else if f.busy {
        "other work on the distro is running".to_string()
    } else if f.last_stop.is_some_and(|at| at <= f.now && f.now - at < gap) {
        format!("the pool stopped it less than {} minutes ago", gap / 60)
    } else if f.rival == Rival::Unknown {
        "which install serves it is not known yet (the pool has not claimed it)".to_string()
    } else {
        return Ok(());
    };
    Err(format!("the distro is not stopped ({}): {no}", why.words()))
}

/// What the pool holds about the distro being closed: set before anything stops it (`close`), and cleared by `open` only
/// when the work that needed it has ended and the guest was synced again. Admission reads `why`.
#[derive(Debug, Default)]
pub struct DistroHold {
    why: Option<DistroClosed>,
    /// Set by `terminate_distro` when a stop that this hold was closed for went through (read by `took_stop`).
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Monotonic seconds when it was closed (0: not closed), and how long it had been closed before this program started.
    since: u64,
    carried: u64,
}

/// The distro is closed to jobs, for a stop. It is what the one who stops it holds; `held_for` is the clock of the whole work.
#[derive(Debug)]
pub struct Closed {
    why: DistroClosed,
    at: std::time::Instant,
    /// Setup runs after the supervisor has left and keeps no stop history.
    last_stop: Option<LastStop>,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// The permit to stop the distro now, from `Closed::stop`: `terminate_distro` takes nothing else.
#[derive(Debug)]
pub struct Stop<'a>(&'a Closed);

impl Stop<'_> {
    /// How long ago the distro was closed to jobs (`Closed::held_for`).
    pub fn held_for(&self) -> Duration {
        self.0.held_for()
    }
}

impl Closed {
    /// How long ago the distro was closed to jobs: the one clock that compacting (its deadline) and the attention entry both go by.
    pub fn held_for(&self) -> Duration {
        self.at.elapsed()
    }

    /// Every stop needs a complete count, including restarts after failed syncs.
    pub fn stop(&self, sessions: Sessions) -> Result<Stop<'_>, String> {
        match sessions {
            Sessions::Count(0) => Ok(Stop(self)),
            Sessions::Count(n) => Err(format!("{n} commands of someone else run in the distro: it is not stopped")),
            Sessions::Unknown => Err("commands of someone else may run in the distro (not known): it is not stopped".into()),
        }
    }
}

impl DistroHold {
    /// The distro is closed to jobs from now on; the permit to stop it goes to the one who does.
    pub fn close(&mut self, may: MayStop, at: u64, last_stop: Option<LastStop>) -> Closed {
        if self.why.is_none() {
            self.since = at.max(1);
            self.carried = 0;
        }
        self.why = Some(may.0);
        self.stopped.store(false, std::sync::atomic::Ordering::SeqCst);
        Closed { why: may.0, at: std::time::Instant::now(), last_stop, stopped: self.stopped.clone() }
    }

    /// A hold of an earlier run of the program, found in the state folder: closed, without a permit to stop anything.
    pub fn restored(why: DistroClosed, held_secs: u64, at: u64) -> DistroHold {
        DistroHold { why: Some(why), since: at.max(1), carried: held_secs, ..DistroHold::default() }
    }

    /// The work has ended and the guest is synced again: jobs may start in the distro.
    pub fn open(&mut self) {
        *self = DistroHold::default();
    }

    /// Whether a stop went through since the distro was closed (asked once: it is reset by the answer). Any path that stops the distro
    /// (a restart, compacting its image) sets it in `terminate_distro`, so what a stop makes true (a restart that was waiting) can follow it.
    pub fn took_stop(&self) -> bool {
        self.stopped.swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    pub fn why(&self) -> Option<DistroClosed> {
        self.why
    }

    /// How long it has been closed, in seconds (0: not closed).
    pub fn for_secs(&self, at: u64) -> u64 {
        if self.why.is_some() { self.carried + at.saturating_sub(self.since) } else { 0 }
    }
}

/// Stops the distro (not the VM): every process in it ends, and the next command starts it. The one place `wsl --terminate` is
/// run; what is in `/run` there is gone after it, the owner file with it (`claim_distro` again).
pub fn terminate_distro(cfg: &Config, stop: &Stop) -> Result<(), String> {
    if let Some(last) = &stop.0.last_stop {
        last.record(&cfg.state_dir)?;
    }
    crate::log!("stopping the distro {} ({})", cfg.wsl.distro, stop.0.why.words());
    let mut c = crate::prog::wsl();
    c.args(["--terminate", cfg.wsl.distro.as_str()]).creation_flags(NO_WINDOW);
    let done = run_with(c, None, Duration::from_secs(60)).and_then(|o| if o.code == Some(0) { Ok(()) } else { Err(format!("wsl --terminate {}: {}", cfg.wsl.distro, decode(&o.stderr).trim())) });
    if done.is_ok() {
        stop.0.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    done
}

mod pending;
pub use pending::{pending_text, restart_marker, restart_pending};

/// The most the end of one unit may take (`systemctl kill` asks systemd and comes back; a distro that is stuck does not).
pub const STOP_UNIT_SECS: u64 = 20;
/// How many of them run at once; a job that finds them all busy is asked again at the next pass.
pub const STOPS_AT_ONCE: usize = 8;

/// How many `stop_unit` commands are under way: owned by the one who counts them (the program has one, `STOP_GAUGE`; a test makes
/// its own, so what one test counts is never what another sees).
#[derive(Clone, Default)]
pub struct StopGauge(std::sync::Arc<std::sync::atomic::AtomicUsize>);

/// Gives its place back when the command ends, however it ends.
struct Place(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl StopGauge {
    /// A place for one more, if `STOPS_AT_ONCE` are not under way.
    fn take(&self) -> Option<Place> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.0.fetch_add(1, SeqCst) >= STOPS_AT_ONCE {
            self.0.fetch_sub(1, SeqCst);
            return None;
        }
        Some(Place(self.0.clone()))
    }

    #[cfg(test)]
    pub fn under_way(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Tests: every place is taken.
    #[cfg(test)]
    pub fn fill(&self) {
        self.0.store(STOPS_AT_ONCE, std::sync::atomic::Ordering::SeqCst);
    }
}

static STOP_GAUGE: std::sync::OnceLock<StopGauge> = std::sync::OnceLock::new();

/// Ends the unit of job `id` (SIGKILL), counted by the program's own gauge: see `stop_unit_counted`.
pub fn stop_unit(cfg: &Config, id: u64) -> bool {
    stop_unit_counted(STOP_GAUGE.get_or_init(StopGauge::default), cfg, id)
}

/// Ends the unit of job `id` (SIGKILL). The command runs on a thread of its own, with a limit (`STOP_UNIT_SECS`) and its end
/// waited for there, so that a distro that does not answer holds neither the loop nor, for ever, a process nobody reaps. True when
/// the command was started (false: `STOPS_AT_ONCE` are under way, or no thread could be had: ask again).
pub fn stop_unit_counted(gauge: &StopGauge, cfg: &Config, id: u64) -> bool {
    let Some(place) = gauge.take() else { return false };
    let cfg = cfg.clone();
    let started = std::thread::Builder::new().name(format!("stop-unit-{id}")).spawn(crate::prog::inherit(move || {
        let _place = place;
        let mut c = base(&cfg);
        c.args(["/usr/bin/systemctl", "kill", "--signal=SIGKILL", &format!("cp-{id}.service")]);
        match run_with(c, None, Duration::from_secs(STOP_UNIT_SECS)) {
            Ok(_) => {}
            Err(e) => crate::log!("stop unit cp-{id}: {e}"),
        }
    }));
    started.is_ok()
}

/// The longest the distro is held up between jobs (`[host] linger_secs` is cut to it): the command is a `sleep` of that
/// long, so a setting of "a year" would be a process that stays that long.
pub const LINGER_MAX_SECS: u64 = 86_400;

/// How long the distro is held up for a setting of `secs`.
pub fn linger_secs(secs: u64) -> u64 {
    secs.min(LINGER_MAX_SECS)
}

/// A command in the distro that keeps it up for `[host] linger_secs` (at most `LINGER_MAX_SECS`): it ends by itself, and the
/// supervisor ends it before it starts another (`refresh_linger`) and at its own end.
pub fn linger(cfg: &Config) -> std::io::Result<Child> {
    base(cfg)
        .args(["/usr/bin/sleep", &linger_secs(cfg.host.linger_secs).to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

pub fn read_topo(cfg: &Config) -> Result<Topo, String> {
    let text = guest(cfg, "topo", None, 30)?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

pub fn parse_proto(text: &str) -> Option<u32> {
    text.split_whitespace().find_map(|kv| kv.strip_prefix("proto=")).and_then(|v| v.parse().ok())
}

pub fn guest_info(cfg: &Config) -> Result<u32, Fail> {
    let text = guest_info_text(cfg)?;
    parse_proto(&text).ok_or_else(|| Fail::Other(format!("guest-info unreadable: {}", text.trim())))
}

/// What `guest-info` printed (`proto=N version=X`).
pub fn guest_info_text(cfg: &Config) -> Result<String, Fail> {
    guest(cfg, "guest-info", None, 30)
}

pub fn guest_reclaim(cfg: &Config) -> Result<String, String> {
    let mut c = base(cfg);
    c.arg(&cfg.wsl.bin).args(["reclaim", "--slice", cfg.wsl.slice.as_str()]);
    let o = run_with(c, None, Duration::from_secs(60))?;
    if o.code != Some(0) {
        return Err(format!("reclaim exit {:?}: {}", o.code, decode(&o.stderr).trim()));
    }
    Ok(decode(&o.stdout).trim().to_string())
}

/// What the pool keeps in the distro, one line each; removes leftovers (`apply`) or all of it.
pub fn guest_clean(cfg: &Config, apply: bool, all: bool) -> Result<String, String> {
    let mut c = base(cfg);
    c.arg(&cfg.wsl.bin).args(["guest-clean", "--config", cfg.wsl.guest_config.as_str()]);
    if apply {
        c.arg("--apply");
    }
    if all {
        c.arg("--all");
    }
    let o = run_with(c, None, Duration::from_secs(1800))?;
    if o.code != Some(0) {
        return Err(format!("guest-clean exit {:?}: {}", o.code, decode(&o.stderr).trim()));
    }
    Ok(decode(&o.stdout))
}

/// (slots emptied, slots left because a job holds them) from the line `guest-forget` prints.
pub fn parse_forgotten(line: &str) -> Option<(usize, usize)> {
    let num = |k: &str| line.split_whitespace().find_map(|w| w.strip_prefix(k)?.parse::<usize>().ok());
    Some((num("emptied=")?, num("busy=")?))
}

/// Removes what idle slots keep of one repository. The answer is what the guest says it did,
/// as (slots emptied, slots left because a job holds them).
pub fn guest_forget(cfg: &Config, repo: &str) -> Result<(usize, usize), String> {
    let mut c = base(cfg);
    c.arg(&cfg.wsl.bin).args(["guest-forget", "--config", cfg.wsl.guest_config.as_str(), "--", repo]);
    let o = run_with(c, None, Duration::from_secs(600))?;
    if o.code != Some(0) {
        return Err(format!("guest-forget exit {:?}: {}", o.code, decode(&o.stderr).trim()));
    }
    let text = decode(&o.stdout);
    parse_forgotten(&text).ok_or_else(|| format!("guest-forget unreadable: {}", text.trim()))
}

mod reclaim;
pub use reclaim::guest_reclaim_disk;

mod sessions;
pub use sessions::{guest_sessions, Sessions, GUEST_TOO_OLD};

pub fn guest_check(cfg: &Config) -> Result<String, String> {
    Ok(guest(cfg, "guest-check", None, 30)?)
}

/// The distro gets the config without where notifications go (`config::guest_copy`).
pub fn guest_sync(cfg: &Config, config_text: &[u8]) -> Result<(), Fail> {
    let copy = crate::config::guest_copy(&String::from_utf8_lossy(config_text)).map_err(Fail::Other)?;
    guest(cfg, "guest-config", Some(copy.into_bytes()), 30)?;
    guest(cfg, "guest-install", None, 30)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use crate::config::{parse, SAMPLE};

    #[test]
    fn ending_a_unit_runs_on_a_thread_with_a_limit_so_a_distro_that_hangs_holds_neither_the_loop_nor_a_process_nobody_reaps() {
        use crate::prog::fake::{always, started, Answer};
        let cfg = parse(SAMPLE).unwrap();
        let _w = always(crate::prog::Prog::Wsl, Answer::slow(3, ""));
        // Its own gauge: a count another test makes is not what this one sees (it was one static for all of them).
        let gauge = StopGauge::default();
        let t0 = Instant::now();
        assert!(stop_unit_counted(&gauge, &cfg, 7));
        assert!(t0.elapsed() < Duration::from_secs(2), "before, the call returned at once too, and the process was never waited for: {:?}", t0.elapsed());
        // It is under way (counted), and a place is given back when it ends.
        assert_eq!(gauge.under_way(), 1);
        let t1 = Instant::now();
        while gauge.under_way() > 0 && t1.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!((gauge.under_way(), started(crate::prog::Prog::Wsl)), (0, 1));
        // With every place taken the stop is refused (not started), and the caller is told so.
        gauge.fill();
        assert!(!stop_unit_counted(&gauge, &cfg, 8));
        assert_eq!(started(crate::prog::Prog::Wsl), 1, "nothing was started for it");
        // Another gauge is not that one.
        assert_eq!(StopGauge::default().under_way(), 0);
    }

    #[test]
    fn what_one_gauge_counts_is_not_seen_by_another_so_tests_that_stop_units_do_not_disturb_each_other() {
        let (a, b) = (StopGauge::default(), StopGauge::default());
        let places: Vec<Place> = (0..STOPS_AT_ONCE).filter_map(|_| a.take()).collect();
        assert_eq!((places.len(), a.take().is_none(), b.take().is_some()), (STOPS_AT_ONCE, true, true));
        drop(places);
        assert!(a.take().is_some(), "the places came back");
    }

    #[test]
    fn the_distro_is_held_up_for_the_setting_and_never_longer_than_a_day() {
        assert_eq!((linger_secs(0), linger_secs(300), linger_secs(86_400), linger_secs(u64::MAX)), (0, 300, 86_400, 86_400));
    }

    fn spec(id: u64, mem: u64, cpus: &str) -> SlotSpec {
        SlotSpec { id, repo: "o/a".into(), mem_max_mb: mem, threads: 4, targets: 2, max_secs: 28800, cpus: cpus.into(), public: false, real_paths: false, outside: false }
    }

    #[test]
    fn what_the_guest_says_it_removed_is_read_back() {
        assert_eq!(parse_forgotten("guest-forget repo=acme/app emptied=2 busy=1\n"), Some((2, 1)));
        assert_eq!(parse_forgotten("guest-forget: acme/app is not owner/name"), None);
    }

    #[test]
    fn entering_a_slot_keeps_the_jobs_limits_and_starts_no_runner() {
        let cfg = crate::config::parse_with("", crate::config::DEFAULTS).unwrap();
        let s = SlotSpec { id: 7, repo: "o/r".into(), mem_max_mb: 2000, threads: 2, targets: 1, max_secs: 600, cpus: String::new(), public: false, real_paths: false, outside: false };
        let (job, shell, one) = (slot_args(&cfg, &s), enter_args(&cfg, &s, Some(3), None), enter_args(&cfg, &s, None, Some("ls")));
        assert!(shell.contains(&"MemoryMax=2000M".to_string()) && shell.contains(&"--pty".to_string()) && !shell.contains(&"--pipe".to_string()));
        assert!(shell.contains(&"slot-enter".to_string()) && !shell.contains(&"slot-exec".to_string()));
        assert!(shell.windows(2).any(|w| w[0] == "--slot" && w[1] == "3"));
        // A command instead of a shell keeps the pipes, so its output can be read.
        assert!(one.contains(&"--pipe".to_string()) && one.windows(2).any(|w| w[0] == "--cmd" && w[1] == "ls"));
        // Everything else is what the job was given.
        let same = |a: &[String]| a.iter().filter(|x| !x.starts_with("--unit=") && !["--pipe", "--pty", "slot-exec", "slot-enter", "--slot", "3"].contains(&x.as_str())).cloned().collect::<Vec<_>>();
        assert_eq!(same(&job), same(&shell));
    }

    #[test]
    fn slot_args_carry_limits_and_env() {
        let cfg = parse(SAMPLE).unwrap();
        let a = slot_args(&cfg, &spec(7, 2000, "0-3"));
        assert_eq!(a[0], "/usr/bin/systemd-run");
        assert!(a.contains(&"--unit=cp-7".to_string()));
        assert!(a.contains(&"MemoryMax=2000M".to_string()));
        assert!(a.contains(&"OOMPolicy=continue".to_string()));
        assert!(a.iter().all(|x| !x.starts_with("MemoryHigh")));
        assert!(a.contains(&"AllowedCPUs=0-3".to_string()));
        assert!(a.contains(&"TimeoutStopSec=15".to_string()));
        assert!(a.contains(&"KillSignal=SIGKILL".to_string()));
        assert!(a.contains(&"RuntimeMaxSec=29400".to_string()));
        assert!(a.windows(2).any(|w| w[0] == "--env" && w[1] == "CARGO_PROFILE_DEV_DEBUG=0"));
        assert!(a.windows(2).any(|w| w[0] == "--hook" && w[1] == "/opt/ci/bin/hook-start.sh"));
        assert!(a.windows(2).any(|w| w[0] == "--guest-config" && w[1] == "/etc/ci-pool/ci-pool.toml"));
        assert!(a.windows(2).any(|w| w[0] == "--kill-used-mb" && w[1] == "90000"));
        assert!(!a.contains(&"--public".to_string()));
        assert!(a.windows(2).any(|w| w[0] == "--job-root" && w[1] == "/ci/w"));
        let real = SlotSpec { real_paths: true, ..spec(7, 2000, "0-3") };
        assert!(!slot_args(&cfg, &real).contains(&"--job-root".to_string()));
        assert!(a.iter().all(|x| !x.chars().any(char::is_whitespace)));
        let i = a.iter().position(|x| x == "slot-exec").unwrap();
        assert_eq!(a[i - 1], "/opt/ci/bin/ci-pool");
    }

    #[test]
    fn public_repos_get_the_public_flag() {
        let cfg = parse(SAMPLE).unwrap();
        let mut s = spec(1, 100, "");
        s.public = true;
        assert!(slot_args(&cfg, &s).contains(&"--public".to_string()));
    }

    #[test]
    fn an_outside_job_gets_the_outside_slots_its_own_view_and_everything_else_hidden() {
        let cfg = parse(SAMPLE).unwrap();
        let a = slot_args(&cfg, &SlotSpec { outside: true, real_paths: true, ..spec(7, 2000, "") });
        let has = |k: &str, v: &str| a.windows(2).any(|w| w[0] == k && w[1] == v);
        assert!(has("--user", "cp-out") && has("--slots", "/var/ci/outside") && a.contains(&"--outside".to_string()));
        assert!(has("--job-root", "/ci/w"), "even a class that keeps real paths: an outside job never reaches Docker");
        for h in ["/var/ci/slots", "/var/ci/cache", "/var/ci/cache.pr", "/var/ci/outside", "/etc/ci-pool", "/home"] {
            assert!(has("--hide", h), "{h}");
        }
        let own = slot_args(&cfg, &spec(7, 2000, ""));
        assert!(!own.contains(&"--outside".to_string()) && !own.contains(&"--hide".to_string()));
    }

    #[test]
    fn review_failed_unit_list_cannot_be_hidden_by_successful_ps() {
        let script = format!("systemctl() {{ return 7; }}; ps() {{ echo 'cp-1.service Runner.Worker'; }}; {UNITS_LISTING}");
        let out = crate::prog::other(crate::prog::program_files().join("Git/bin/sh.exe")).args(["-c", &script]).output().unwrap();
        let answer = crate::prog::fake::Answer { code: out.status.code().unwrap(), stdout: decode(&out.stdout), stderr: decode(&out.stderr), delay_secs: 0 };
        let _w = crate::prog::fake::always(crate::prog::Prog::Wsl, answer);
        assert!(list_job_units(&parse(SAMPLE).unwrap()).is_err());
    }

    #[test]
    fn the_job_units_are_read_with_their_age_their_memory_and_whether_a_runner_lives_in_them() {
        let listing = "up 5000\ncp-17001.service 4000000000 2147483648\ncp-17002.service 4990000000 [not set]\ncp-enter-5.service 1 1\ncp-17003.service 0 18446744073709551615\nunrelated.service\n---\n\
            cp-17001.service  ci-pool\ncp-17001.service  Runner.Listener\ncp-17001.service  Runner.Worker\n\
            cp-17002.service  ci-pool\ncp-enter-5.service  bash\ncp-17003.service  ci-pool\ncp-17003.service  sleep\n-  sshd\n";
        let u = job_units(listing).unwrap();
        // Before: `systemctl stop cp-*.service` stopped all of them, a job with its runner and a person's shell too; and nothing said how old a unit was.
        assert_eq!(u.iter().map(|u| (u.name.as_str(), u.runner)).collect::<Vec<_>>(), vec![("cp-17001.service", true), ("cp-17002.service", false), ("cp-17003.service", false)]);
        assert_eq!((u[0].age_secs, u[0].mem_mb), (Some(1000), Some(2048)));
        assert_eq!((u[1].age_secs, u[1].mem_mb), (Some(10), None), "a unit that started 10 s ago, memory not accounted");
        assert_eq!((u[2].age_secs, u[2].mem_mb), (None, None), "never started and no limit: nothing known");
        // Nothing listed: nothing. One of an older guest has no ages.
        assert!(job_units("---\n").unwrap().is_empty() && job_units("up 5\n---\nunit comm\n").unwrap().is_empty());
        assert_eq!(job_units("cp-1.service\n---\ncp-1.service  Runner.Listener\n").unwrap(), vec![JobUnit { name: "cp-1.service".into(), age_secs: None, mem_mb: None, runner: true }]);
    }

    #[test]
    fn a_listing_that_did_not_come_whole_is_not_read_as_no_unit_holding_a_runner() {
        // Cut before the `---` line: every unit would look like one with no runner, and be stopped as an orphan.
        let cut = "up 5000\ncp-17001.service 4000000000 2147483648\ncp-17002.service 4990000000 1\n";
        let e = job_units(cut).unwrap_err();
        assert!(e.contains("no `---` line") && e.contains("did not come whole"), "{e}");
        assert!(job_units("").is_err() && job_units("cp-1.service\nps: error").is_err());
        // The marker is a line of its own, not any line that contains it.
        assert!(job_units("up 5\ncp-1.service 1 2 ---\n").is_err());
        // A unit twice in the listing is one unit.
        assert_eq!(job_units("up 5\ncp-1.service 1 2\ncp-1.service 1 2\n---\n").unwrap().len(), 1);
    }

    #[test]
    fn only_the_pools_own_unit_names_are_ever_a_job_unit_and_nothing_else_is_stopped() {
        for ok in ["cp-1.service", "cp-17001.service", "cp-1789000000000123.service"] {
            assert!(is_job_unit(ok), "{ok}");
        }
        for not in ["cp-enter-5.service", "cp-.service", "cp-1.scope", "cp-1", "xcp-1.service", "cp-1.service.d", "cp-*.service", "cp-1 .service", "cp--1.service", "cp-1a.service", "cp-99999999999999999999999.service", "-cp-1.service", "cp-１.service"] {
            assert!(!is_job_unit(not), "{not}");
        }
        assert_eq!((unit_id("cp-17001.service"), unit_id("cp-x.service")), (Some(17001), None));
        // Asked to stop anything else, nothing is started (no fake is installed: a start would panic in the test).
        let cfg = parse(SAMPLE).unwrap();
        for bad in ["--all", "cp-*.service", "cp-enter-5.service", "sshd.service"] {
            let e = stop_named_units(&cfg, &["cp-1.service".to_string(), bad.to_string()]).unwrap_err();
            assert!(e.contains("not the name of a job unit") && e.contains("nothing was stopped"), "{bad}: {e}");
        }
    }

    fn stop_facts(now: u64) -> Facts {
        Facts::after_the_supervisor_left(now, Some(0), Ok(0)).expect("nothing in the way")
    }

    #[test]
    fn setup_stops_the_distro_itself_only_on_what_it_measured_and_every_refusal_says_in_words_what_is_in_the_way() {
        let now = 1_800_000_000;
        let said = |units, count| Facts::after_the_supervisor_left(now, units, count).and_then(|f| may_stop_distro(DistroClosed::Restarting, &f).map(|_| ()));
        assert!(said(Some(0), Err("not known".into())).unwrap_err().contains("not known"), "a missing count cannot authorize a first install");
        assert!(said(Some(0), Ok(0)).is_ok(), "the guest is in and nobody is in the distro");
        assert!(said(None, Ok(0)).unwrap_err().contains("cannot be listed"));
        assert!(said(Some(2), Ok(0)).unwrap_err().contains("units of an earlier supervisor still run"));
        assert!(said(Some(0), Ok(3)).unwrap_err().contains("3 command(s) of someone else run in the distro"));
        assert_eq!(said(Some(0), Err(GUEST_TOO_OLD.into())).unwrap_err(), GUEST_TOO_OLD, "a guest that is in and cannot count is a no, in its own words");
    }

    /// Every row of what `may_stop_distro` goes by: what is true, for which path, and what it says (None: it may).
    #[test]
    fn the_distro_may_be_stopped_only_when_nothing_is_known_to_run_in_it_every_row_of_what_decides() {
        let now = 1_800_000_000;
        let base = stop_facts(now);
        let (c, r) = (DistroClosed::Compacting, DistroClosed::Restarting);
        let rows: Vec<(&str, DistroClosed, Facts, Option<&str>)> = vec![
            ("nothing is known to run: compacting", c, base, None),
            ("nothing is known to run: restart", r, base, None),
            ("another install serves it: compacting", c, Facts { rival: Rival::Live, ..base }, Some("another install serves it")),
            ("another install serves it: restart", r, Facts { rival: Rival::Live, ..base }, Some("another install serves it")),
            ("a job of this supervisor: compacting", c, Facts { own_jobs: 1, ..base }, Some("jobs of this supervisor run in it")),
            ("a job of this supervisor: restart", r, Facts { own_jobs: 3, ..base }, Some("jobs of this supervisor run in it")),
            ("the first look at what an earlier supervisor left is not back: compacting", c, Facts { earlier: Leftovers::Unknown, ..base }, Some("not known yet")),
            ("the first look at what an earlier supervisor left is not back: restart", r, Facts { earlier: Leftovers::Unknown, ..base }, Some("not known yet")),
            ("units of an earlier supervisor: compacting", c, Facts { earlier: Leftovers::Units(1), ..base }, Some("units of an earlier supervisor still run")),
            ("units of an earlier supervisor: restart", r, Facts { earlier: Leftovers::Units(4), ..base }, Some("units of an earlier supervisor still run")),
            ("other work on the distro: compacting", c, Facts { busy: true, ..base }, Some("other work on the distro is running")),
            ("other work on the distro: restart", r, Facts { busy: true, ..base }, Some("other work on the distro is running")),
            ("stopped a minute ago: compacting", c, Facts { last_stop: Some(now - 60), ..base }, Some("less than 15 minutes ago")),
            ("stopped a minute ago: restart", r, Facts { last_stop: Some(now - 60), ..base }, Some("less than 10 minutes ago")),
            ("stopped 12 minutes ago: a restart may, compacting may not", r, Facts { last_stop: Some(now - 720), ..base }, None),
            ("stopped 12 minutes ago: compacting", c, Facts { last_stop: Some(now - 720), ..base }, Some("less than 15 minutes ago")),
            ("stopped just a gap ago: compacting", c, Facts { last_stop: Some(now - COMPACT_GAP_SECS), ..base }, None),
            ("stopped just under a gap ago: restart", r, Facts { last_stop: Some(now - RESTART_GAP_SECS + 1), ..base }, Some("less than 10 minutes ago")),
            ("a stop in the future (the clock was set back) is no record", c, Facts { last_stop: Some(now + 86_400), ..base }, None),
            ("commands of someone else, counted: compacting", c, Facts { sessions: Sessions::Count(2), ..base }, Some("commands of someone else run in it")),
            ("commands of someone else, counted: a restart waits for them", r, Facts { sessions: Sessions::Count(2), ..base }, Some("2 command(s) of someone else run in the distro")),
            ("commands of someone else not known: a restart waits", r, Facts { sessions: Sessions::Unknown, ..base }, Some("not known")),
            ("none counted: restart", r, Facts { sessions: Sessions::Count(0), ..base }, None),
            ("commands of someone else not known: the count is asked of the permit", c, Facts { sessions: Sessions::Unknown, ..base }, None),
            ("none counted: compacting", c, Facts { sessions: Sessions::Count(0), ..base }, None),
        ];
        for (name, why, facts, says) in rows {
            let got = may_stop_distro(why, &facts);
            match says {
                None => assert!(got.is_ok(), "{name}: {got:?}"),
                Some(words) => {
                    let e = got.expect_err(name);
                    assert!(e.starts_with(&format!("the distro is not stopped ({})", why.words())) && e.contains(words), "{name}: {e}");
                }
            }
        }
        // The order of the reasons: a rival first, then own jobs, then what an earlier supervisor left.
        let all = Facts { rival: Rival::Live, own_jobs: 1, earlier: Leftovers::Unknown, busy: true, last_stop: Some(now), sessions: Sessions::Count(1), ..base };
        assert!(may_stop_distro(c, &all).unwrap_err().contains("another install"));
        assert!(may_stop_distro(c, &Facts { rival: Rival::None, ..all }).unwrap_err().contains("jobs of this supervisor"));
        assert!(may_stop_distro(c, &Facts { rival: Rival::None, own_jobs: 0, ..all }).unwrap_err().contains("not known yet"));
    }

    #[test]
    fn the_permit_to_stop_needs_zero_sessions_for_compacting_and_restarting() {
        let may = |why| may_stop_distro(why, &stop_facts(1_800_000_000)).unwrap();
        let (mut hold, mut other) = (DistroHold::default(), DistroHold::default());
        let compacting = hold.close(may(DistroClosed::Compacting), 10, None);
        assert!(compacting.stop(Sessions::Count(0)).is_ok());
        assert!(compacting.stop(Sessions::Count(2)).unwrap_err().contains("2 commands of someone else"));
        assert!(compacting.stop(Sessions::Unknown).unwrap_err().contains("not known"));
        let restarting = other.close(may(DistroClosed::Restarting), 10, None);
        assert!(restarting.stop(Sessions::Unknown).unwrap_err().contains("not known"));
        assert!(restarting.stop(Sessions::Count(5)).unwrap_err().contains("5 commands"));
        assert!(restarting.stop(Sessions::Count(0)).is_ok());
    }

    #[test]
    fn the_time_compacting_is_given_counts_from_the_closing_of_the_distro_and_not_from_a_later_step() {
        let mut hold = DistroHold::default();
        let closed = hold.close(may_stop_distro(DistroClosed::Compacting, &stop_facts(1_800_000_000)).unwrap(), 5, None);
        assert!(closed.held_for() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1100));
        // The clock is the permit's own, set when the distro was closed: what the worker does afterwards (the guest's removals, the stop)
        // is inside it, and `diskpart` is given what is left (`upkeep::diskpart_limit_secs`).
        let stop = closed.stop(Sessions::Count(0)).unwrap();
        assert!(closed.held_for() >= Duration::from_millis(1100) && stop.held_for() >= Duration::from_millis(1100));
    }

    #[test]
    fn a_hold_says_why_and_for_how_long_it_is_closed_also_when_an_earlier_run_closed_it() {
        let mut hold = DistroHold::default();
        assert_eq!((hold.why(), hold.for_secs(500)), (None, 0));
        let _ = hold.close(may_stop_distro(DistroClosed::Compacting, &stop_facts(1_800_000_000)).unwrap(), 100, None);
        assert_eq!((hold.why(), hold.for_secs(160)), (Some(DistroClosed::Compacting), 60));
        hold.open();
        assert_eq!((hold.why(), hold.for_secs(160)), (None, 0));
        // Found in the state folder: closed for as long as it was, and for the time since this program started.
        let found = DistroHold::restored(DistroClosed::Compacting, 3000, 5);
        assert_eq!((found.why(), found.for_secs(5), found.for_secs(65)), (Some(DistroClosed::Compacting), 3000, 3060));
    }

    #[test]
    fn empty_cpus_omits_property() {
        let cfg = parse(SAMPLE).unwrap();
        assert!(slot_args(&cfg, &spec(1, 2, "")).iter().all(|x| !x.starts_with("AllowedCPUs")));
    }

    #[test]
    fn decode_handles_both_encodings() {
        let utf16: Vec<u8> = "rocky10\r\n".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert!(decode(&utf16).contains("rocky10"));
        assert!(decode(b"rocky10\n").contains("rocky10"));
    }

    #[test]
    fn proto_is_parsed_from_guest_info() {
        assert_eq!(parse_proto("proto=2 version=0.1.0\n"), Some(2));
        assert_eq!(parse_proto("version=0.1.0 proto=17"), Some(17));
        assert_eq!(parse_proto("nonsense"), None);
        assert_eq!(parse_proto("proto=x"), None);
    }

    #[test]
    fn run_with_captures_output_and_exit_code() {
        let mut c = crate::prog::other("cmd.exe");
        c.args(["/C", "echo hello & exit 3"]).creation_flags(NO_WINDOW);
        let o = run_with(c, None, Duration::from_secs(20)).unwrap();
        assert_eq!(o.code, Some(3));
        assert!(decode(&o.stdout).contains("hello"));
    }

    #[test]
    fn run_with_feeds_stdin() {
        let mut c = crate::prog::other("findstr.exe");
        c.arg("x*").creation_flags(NO_WINDOW);
        let o = run_with(c, Some(b"abc\r\n".to_vec()), Duration::from_secs(20)).unwrap();
        assert!(decode(&o.stdout).contains("abc"));
    }

    #[test]
    fn run_with_kills_on_timeout() {
        let mut c = crate::prog::other("ping.exe");
        c.args(["-n", "30", "127.0.0.1"]).creation_flags(NO_WINDOW);
        let t0 = Instant::now();
        let r = run_with(c, None, Duration::from_millis(400));
        assert!(r.is_err());
        assert!(t0.elapsed() < Duration::from_secs(10));
    }
}
