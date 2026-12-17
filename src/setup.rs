//! `ci-pool setup`: everything between "the binary is on this machine" and "jobs can run", in
//! one command that can be run again at any time. Each step says what it did or how to fix it.
use std::path::Path;
use std::time::Duration;

use crate::supervisor;
use crate::wsl;

mod fix;
mod machine;
mod plan;
mod prereq;
mod real;
mod rootfs;
pub mod skill;
mod steps;
#[cfg(test)]
mod contract;
#[cfg(test)]
mod fake;
#[cfg(test)]
mod guard;

use plan::State;
pub(crate) use real::{copy_then_rename, supervisor_files};

/// The machine `run` and `plan_of` work on. Outside tests it is the real one, and nothing else can
/// make that; in a test build it is one that fails the test that reaches it.
#[cfg(not(test))]
fn machine() -> Box<dyn machine::Machine> {
    Box::new(real::Real::new())
}

#[cfg(test)]
fn machine() -> Box<dyn machine::Machine> {
    Box::new(fake::Unreachable)
}

const GUEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/guest.bin"));
const TEMPLATE: &str = include_str!("../deploy/template.toml");
const VOLUME: &str = include_str!("../deploy/volume.sh");
const PROVISION: &str = include_str!("../deploy/provision.sh");
pub const RUNNER: &str = include_str!("../deploy/runner.sh");
const TASK: &str = "ci-pool";

pub fn root(distro: &str, args: &[&str], input: Option<Vec<u8>>, secs: u64) -> Result<String, String> {
    let mut c = crate::prog::wsl();
    c.args(["-d", distro, "-u", "root", "--exec"]).args(args);
    let o = wsl::run_with(c, input, Duration::from_secs(secs))?;
    let text = format!("{}{}", wsl::decode(&o.stdout), wsl::decode(&o.stderr));
    if o.code == Some(0) {
        Ok(text)
    } else {
        Err(format!("exit {:?}: {}", o.code, text.trim().lines().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" / ")))
    }
}

/// How often the task is started again while no supervisor of it runs. `RestartOnFailure` covers a
/// supervisor that exits with an error and gives up after its count; a supervisor that was killed,
/// or whose count is spent, would otherwise stay down until the next boot, with jobs queued.
/// A second instance is never started: `MultipleInstancesPolicy` is `IgnoreNew`.
pub const RESTART_EVERY_MIN: u64 = 5;
/// The longest gap `restart_problem` accepts in a task someone else edited.
const RESTART_GAP_MAX_SECS: u64 = 15 * 60;

/// The supervisor as a task that starts with the machine, restarts if it dies, and is started again
/// every `RESTART_EVERY_MIN` minutes when it is not running.
pub(crate) fn task_xml(exe: &Path, config: &str, home: &Path, sid: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>ci-pool supervisor: single-use GitHub Actions runners on demand</Description></RegistrationInfo>
  <Principals><Principal id="Author"><UserId>{sid}</UserId><LogonType>S4U</LogonType></Principal></Principals>
  <Settings>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <RestartOnFailure><Count>999</Count><Interval>PT1M</Interval></RestartOnFailure>
    <StartWhenAvailable>true</StartWhenAvailable>
  </Settings>
  <Triggers>
    <BootTrigger />
    <TimeTrigger><Repetition><Interval>PT{RESTART_EVERY_MIN}M</Interval><StopAtDurationEnd>false</StopAtDurationEnd></Repetition><StartBoundary>2020-01-01T00:00:00</StartBoundary><Enabled>true</Enabled></TimeTrigger>
  </Triggers>
  <Actions Context="Author"><Exec><Command>{}</Command><Arguments>run --config {config}</Arguments><WorkingDirectory>{}</WorkingDirectory></Exec></Actions>
</Task>
"#,
        exe.display(),
        home.display()
    )
}

/// What is wrong with the registered task's definition (`schtasks /Query /XML`), if anything: no
/// trigger that repeats often enough, or a policy that would end a running supervisor (and its
/// jobs) each time the trigger fires. Pure.
pub fn restart_problem(xml: &str) -> Option<String> {
    let trigger = xml.split_once("<TimeTrigger>").and_then(|(_, rest)| rest.split_once("</TimeTrigger>")).map(|(t, _)| t);
    let Some(t) = trigger else {
        return Some(format!("the task has no repeating trigger: a supervisor that was killed, or gave up after its restarts, stays down until the next boot (it should start again every {RESTART_EVERY_MIN} minutes when not running)"));
    };
    if t.contains("<Enabled>false</Enabled>") {
        return Some("the task's repeating trigger is disabled".into());
    }
    match t.split_once("<Interval>").and_then(|(_, r)| r.split_once("</Interval>")).and_then(|(i, _)| interval_secs(i)) {
        None => return Some("the task's trigger does not repeat".into()),
        Some(g) if g > RESTART_GAP_MAX_SECS => return Some(format!("the task's trigger repeats only every {} minutes (it should be every {RESTART_EVERY_MIN})", g / 60)),
        Some(_) => {}
    }
    let policy = xml.split_once("<MultipleInstancesPolicy>").and_then(|(_, r)| r.split_once("</MultipleInstancesPolicy>")).map(|(p, _)| p.trim());
    (policy != Some("IgnoreNew")).then(|| format!("the task's policy for a second instance is {}: the repeating trigger would end or double a running supervisor (it should be IgnoreNew)", policy.unwrap_or("not set")))
}

/// An ISO 8601 duration of the forms the task scheduler writes (`PT5M`, `PT1H30M`, `PT90S`), in seconds.
fn interval_secs(text: &str) -> Option<u64> {
    let rest = text.trim().strip_prefix("PT")?;
    let (mut total, mut num) = (0u64, String::new());
    for c in rest.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let n: u64 = num.parse().ok()?;
        num.clear();
        total += n * match c {
            'H' => 3600,
            'M' => 60,
            'S' => 1,
            _ => return None,
        };
    }
    (num.is_empty() && total > 0).then_some(total)
}

fn sid() -> Result<String, String> {
    crate::winsys::current_user_sid().ok_or_else(|| "cannot read the current user's SID".into())
}

/// `program: '<path>'`, the path quoted so that it can follow `&` as it is; None when it cannot be put in a command.
pub(crate) fn program_line(path: &str) -> Option<String> {
    fix::quoted(path).ok().map(|q| format!("program: {q}"))
}

/// Starts the registered service (what a setup that made the supervisor leave does for the pool).
pub(crate) fn start_service() -> Result<String, String> {
    let mut c = crate::prog::schtasks();
    c.args(["/Run", "/TN", TASK]);
    let o = wsl::run_with(c, None, Duration::from_secs(30))?;
    if o.code == Some(0) {
        Ok("the service was started again and runs what current.json names".into())
    } else {
        Err(format!("schtasks /Run: {}", String::from_utf8_lossy(&o.stderr).trim()))
    }
}

fn register_task(exe: &Path, config: &str, home: &Path, start: bool) -> Result<String, String> {
    let xml = task_xml(exe, config, home, &sid()?);
    let file = home.join("ci-pool.task.xml");
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
    std::fs::write(&file, bytes).map_err(|e| format!("write {}: {e}", file.display()))?;
    let run = |args: &[&str]| -> Result<(), String> {
        let mut c = crate::prog::schtasks();
        c.args(args);
        let o = wsl::run_with(c, None, Duration::from_secs(30))?;
        if o.code == Some(0) {
            Ok(())
        } else {
            Err(format!("schtasks {}: {}", args[0], String::from_utf8_lossy(&o.stderr).trim()))
        }
    };
    run(&["/Create", "/TN", TASK, "/XML", &file.to_string_lossy(), "/F"])?;
    if start {
        run(&["/Run", "/TN", TASK])?;
        Ok("registered to start with the machine, and started now".into())
    } else {
        Ok("registered to start with the machine; not started now (--no-start)".into())
    }
}

/// The service as the machine answers: the task's key in the Task Scheduler's registry tree (there,
/// not there, or not readable: no text is parsed), and, once it is there, its definition for the account.
fn query_service() -> plan::Probe {
    let key = task_key();
    plan::probe_of(key, || {
        let mut c = crate::prog::schtasks();
        c.args(["/Query", "/TN", TASK, "/XML"]);
        wsl::run_with(c, None, Duration::from_secs(30)).ok().map(|o| (o.code, o.stdout))
    }, restart_problem)
}

fn task_key() -> plan::TaskKey {
    plan::task_key_of(crate::winsys::open_machine_key(&format!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Schedule\\TaskCache\\Tree\\{TASK}")))
}

/// Only a missing registry key establishes that the service is absent.
pub fn registered_xml() -> Result<Option<String>, String> {
    if task_key() == plan::TaskKey::Absent { return Ok(None); }
    query_task_xml().map(Some)
}

pub(crate) fn query_task_xml() -> Result<String, String> {
    let mut c = crate::prog::schtasks();
    c.args(["/Query", "/TN", TASK, "/XML"]);
    let o = wsl::run_with(c, None, Duration::from_secs(30)).map_err(|e| format!("schtasks /Query: {e}"))?;
    if o.code != Some(0) || o.stdout.is_empty() {
        return Err(format!("schtasks /Query did not return the service definition (exit {:?}): {}", o.code, String::from_utf8_lossy(&o.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

const UNIT_COUNT: &str = r#"units=$(systemctl list-units 'cp-*.service' --state=active,activating,deactivating --no-legend --plain --no-pager) || exit $?
printf '%s\n' "$units" | awk '/^cp-/ { n++ } END { print n+0 }'"#;

/// The active transient units of jobs (`cp-<id>.service`) in the distro, counted by one bounded command in it; None when it cannot be asked.
pub(crate) fn job_units(cfg: &crate::config::Config) -> Option<usize> {
    match root(&cfg.wsl.distro, &["/bin/sh", "-c", UNIT_COUNT], None, 30) {
        Ok(text) => plan::units_from_output(&text),
        Err(e) => {
            crate::log!("cannot count job units: {e}");
            None
        }
    }
}

/// Hold the same state and image locks as a supervisor from the claim through the stop.
pub(crate) fn stop_distro(cfg: &crate::config::Config) -> Result<(), String> {
    let _state = match supervisor::take_lock(&cfg.state_dir) {
        supervisor::Lock::Taken(file) => file,
        supervisor::Lock::Held => return Err("a supervisor runs: it must restart the distro".into()),
        supervisor::Lock::Failed(e) => return Err(e),
    };
    let image = supervisor::ImageLock::acquire(cfg)?.map_err(|o| format!("another install holds the distro image (pid {})", o.pid))?;
    let me = wsl::Owner::this(cfg);
    if let wsl::Claim::Rival(o) = wsl::claim_distro(&image, cfg, &me)? {
        return Err(format!("another install serves the distro (pid {})", o.pid));
    }
    let result = (|| -> Result<(), String> {
        let units = job_units(cfg);
        wsl::guest_info(cfg)?;
        let count = wsl::guest_sessions(cfg);
        let now = crate::util::now();
        let facts = wsl::Facts::after_the_supervisor_left(now, units, count)?;
        let may = wsl::may_stop_distro(wsl::DistroClosed::Restarting, &facts)?;
        let closed = wsl::DistroHold::default().close(may, now, None);
        wsl::terminate_distro(cfg, &closed.stop(facts.sessions())?)
    })();
    if let Err(e) = result {
        wsl::release_distro(cfg, &me).map_err(|release| format!("{e}; {release}"))?;
        return Err(e);
    }
    Ok(())
}

pub(crate) const REPLACE_POLL_SECS: u64 = 2;

/// A running supervisor may drain its jobs, but setup never interrupts them.
pub fn replace(copy: &mut dyn FnMut() -> Result<(), String>, ask: &mut dyn FnMut(&str) -> Result<(), String>, wait: &mut dyn FnMut(), drain_polls: u64, may_drain: bool) -> Result<&'static str, String> {
    let mut failure = match copy() {
        Ok(()) => return Ok(""),
        Err(e) => e,
    };
    if !may_drain {
        return Err(failure);
    }
    ask("drain")?;
    for _ in 0..drain_polls {
        wait();
        match copy() {
            Ok(()) => return Ok(" (the running supervisor finished its jobs and left)"),
            Err(e) => failure = e,
        }
    }
    Err(format!("{failure}; the supervisor did not leave within the wait. Jobs were not stopped. Run setup again when idle or increase --wait-secs"))
}

/// What `setup` is told on its command line.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct Opts {
    pub config: Option<String>,
    pub wait_secs: u64,
    pub distro: Option<String>,
    pub rootfs: Option<String>,
    pub distro_dir: Option<String>,
    pub home: Option<String>,
    pub no_task: bool,
    pub no_start: bool,
    pub no_verify: bool,
    /// Run the proof job also on a repair of a pool that is running (a first install always does).
    pub prove: bool,
    /// Only put this program's Linux half into the install's distro and check it answers.
    pub guest_only: bool,
    /// The full path of gh.exe when gh is not on `PATH`.
    pub gh: Option<String>,
}

/// The one step of `--guest-only` for the supervisor, over the real machine (PR 100 calls it at start).
#[allow(dead_code)]
pub fn guest_step_here(cfg: &crate::config::Config) -> Result<String, String> {
    steps::guest_step(&*machine(), cfg)
}

/// `ci-pool setup`: the checks of every step, and what each finds to do.
pub fn run(o: Opts) -> i32 {
    if o.guest_only {
        return run_guest_only(o, machine(), &mut |l| println!("{l}"));
    }
    run_over(o, machine(), &|c| supervisor::doctor(&crate::cli::Conf { config: Some(c.path.clone()) }, crate::config::Needs::Reads), &mut |l| println!("{l}"))
}

/// Whether a step failed to do its work (a proof that fails leaves an install: it is told apart from one that did not finish).
fn problems_of(lines: &[steps::Line]) -> bool {
    lines.iter().any(|l| matches!(l.state, State::Blocked(..)) && !(l.failed && l.id == "proof"))
}

/// A run over a machine, with how the doctor is asked and where each line goes: the same code the real run is, so that every way it
/// ends can be walked in a test.
fn run_over(o: Opts, m: Box<dyn machine::Machine>, doctor: &dyn Fn(&steps::Ctx) -> i32, say: &mut dyn FnMut(&str)) -> i32 {
    let mut c = match context(o, m) {
        Ok(c) => c,
        Err(e) => {
            say(&format!("FAIL config: {e} | {}", config_hint(&e)));
            say(&format!("blocked: config: {e}"));
            return 1;
        }
    };
    for ch in &c.choices {
        say(&format!("     choice {}: {} ({})", ch.what, ch.value, ch.why));
    }
    let lines = steps::walk(&mut c, true, &mut |l, s| match &l.state {
        State::Done(m) => say(&format!("PASS {}: {m}", l.id)),
        State::Blocked(m, f) => say(&format!("FAIL {}: {m} | {}", l.id, f.say())),
        State::Skip(why) => say(&format!("SKIP {}: {why}", l.id)),
        State::Todo(m) => say(&format!("TODO {}: {m} ({})", l.id, s.fix)),
    });
    let problems = problems_of(&lines);
    let program = c.program_line();
    if lines.len() < steps::table().len() {
        drop(c);
        say("nothing was changed: fix the FAIL lines above and run setup again (ci-pool setup --plan says what is still missing)");
        for l in closing_lines(&lines, program, 0) {
            say(&l);
        }
        return 1;
    }
    say("--- doctor");
    let bad = doctor(&c);
    say("---");
    let service = match (lines.iter().any(|l| l.id == "service" && matches!(l.state, State::Done(_))), c.o.no_start) {
        (true, false) => "registered and started",
        (true, true) => "registered, not started (--no-start)",
        _ => "not registered (--no-task)",
    };
    let proof_failed = lines.iter().any(|l| l.id == "proof" && l.failed);
    let proven = lines.iter().any(|l| l.id == "proof" && l.applied && !l.failed);
    let (code, words) = verdict(problems, proof_failed, service, bad != 0, proven, &c.cfg.wsl.scale_set, !c.cfg.repos.is_empty(), &c.cfg.owners);
    // Releasing the machine runs any armed restart guard, including its diagnostic.
    drop(c);
    say(&words);
    for l in closing_lines(&lines, program, bad) {
        say(&l);
    }
    code
}

/// How to fix a run that could not be set up: a bad `--gh` is fixed in `--gh`, anything else by naming the install.
fn config_hint(e: &str) -> &'static str {
    if e.starts_with("--gh") {
        "give --gh the full path of gh.exe (setup --gh <full path>), or leave it out to use the gh on PATH"
    } else {
        "name the install to set up: setup --config <its ci-pool.toml>, or where a new one goes: setup --home DIR"
    }
}

/// What a run is built from: the options are refused here when `--gh` is a relative path (the plan and
/// the run alike), then the machine is read.
fn context(o: Opts, m: Box<dyn machine::Machine>) -> Result<steps::Ctx, String> {
    if let Some(p) = o.gh.as_deref().and_then(crate::config::gh_problem) {
        return Err(p.replace("host.gh =", "--gh ="));
    }
    steps::Ctx::new(o, m)
}

/// How a run ends. `program: '<path>'` means one thing: the program this run was started with is
/// installed (the `binary` step is done: same file), so use that path from now on. It is the LAST line
/// when it is printed, and only then. A step that did not pass puts ONE line `blocked: <step>: <why>`
/// (a reason of several lines is cut to its first) before it; `doctor` finding problems is
/// `blocked: doctor: N problem(s), the FAIL lines above say which`. When this program is not installed
/// (an earlier step blocked, an older install may be in place) the `blocked:` line is the last and the
/// program that ran setup is the one to keep using. A `Ctx::new` failure is `blocked: config: <why>`.
/// Exit 1 of a run (`setup`, and `setup --guest-only`) therefore always has a `blocked:` line.
pub fn closing_lines(lines: &[steps::Line], program: Option<String>, doctor_problems: i32) -> Vec<String> {
    let mut out = Vec::new();
    let first = |m: &str| m.lines().next().unwrap_or("").trim().to_string();
    if let Some((id, why)) = lines.iter().find_map(|l| match &l.state {
        State::Blocked(m, _) => Some((l.id, first(m))),
        _ => None,
    }) {
        out.push(format!("blocked: {id}: {why}"));
    } else if doctor_problems > 0 {
        out.push(format!("blocked: doctor: {doctor_problems} problem(s), the FAIL lines above say which"));
    }
    let installed = lines.iter().any(|l| l.id == "binary" && matches!(l.state, State::Done(_)));
    if installed {
        out.extend(program);
    }
    out
}

/// `ci-pool setup --guest-only`: the Linux half into the distro and the check it answers, and nothing
/// else (no import, no service, no config written, no doctor, no proof).
fn run_guest_only(o: Opts, m: Box<dyn machine::Machine>, say: &mut dyn FnMut(&str)) -> i32 {
    let mut c = match context(o, m) {
        Ok(c) => c,
        Err(e) => {
            say(&format!("FAIL guest-binary: {e} | ci-pool setup --guest-only --config FILE"));
            say(&format!("blocked: guest-binary: {e}"));
            return 1;
        }
    };
    let lines = steps::walk_guest(&mut c, &mut |l, _| match &l.state {
        State::Done(m) => say(&format!("PASS {}: {m}", l.id)),
        State::Blocked(m, f) => say(&format!("FAIL {}: {m} | {}", l.id, f.say())),
        State::Skip(why) => say(&format!("SKIP {}: {why}", l.id)),
        State::Todo(m) => say(&format!("TODO {}: {m}", l.id)),
    });
    let code = i32::from(!lines.iter().all(|l| matches!(l.state, State::Done(_))));
    for l in closing_lines(&lines, None, 0) {
        say(&l);
    }
    code
}

/// What `--plan --json` prints when no plan could be made.
pub fn error_json(e: &str) -> serde_json::Value {
    serde_json::json!({"error": e, "fix": "", "who": "person", "note": "name the install to set up with --config (its ci-pool.toml) or --home"})
}

/// The last words of a real run and its exit code, from how the steps ended: `problems` (a step
/// failed), `proof_failed` (everything passed and only the stand-in job did not), `bad_doctor`.
pub fn verdict(problems: bool, proof_failed: bool, service: &str, bad_doctor: bool, proven: bool, scale_set: &str, repo_named: bool, owners: &[String]) -> (i32, String) {
    if problems {
        return (1, "setup finished with problems: fix the FAIL lines above and run it again (every step is safe to repeat)".into());
    }
    if proof_failed {
        return (4, format!("installed, proof failed: everything above passed and the service is {service}; only the stand-in job failed. `ci-pool doctor` says what is wrong; run `ci-pool setup --prove` to prove it again"));
    }
    if bad_doctor {
        return (1, "setup finished with problems: doctor found some (above); fix them and run setup again".into());
    }
    let join = format!("A repository joins by writing in its workflow:  runs-on: {scale_set}");
    if proven && !repo_named {
        // Nothing was registered with GitHub, so that part of the chain has not been exercised.
        let then = if owners.is_empty() { "name an account or repository (ci-pool add) and the first registration happens then".to_string() } else { format!("it serves {}, and the first registration happens when a repository of it has a workflow that writes the line below", owners.join(", ")) };
        (0, format!("READY (no repository yet: GitHub registration not exercised): the pool runs and a stand-in job has run through it; {then}. {join}"))
    } else if proven {
        (0, format!("READY: the pool is ready, and a stand-in job has run through it. {join}"))
    } else {
        (0, format!("installed, not proven: the proof job was skipped (see the SKIP line). {join}"))
    }
}

pub fn plan_cmd(o: Opts, json: bool) -> i32 {
    match plan_of(o) {
        Ok(p) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&p).unwrap_or_default());
            } else {
                print!("{}", plan_text(&p));
            }
            plan::exit_code(&p)
        }
        Err(e) => {
            if json {
                println!("{}", error_json(&e));
            } else {
                println!("FAIL config: {e} | {}", config_hint(&e));
            }
            1
        }
    }
}

pub fn plan_of(o: Opts) -> Result<plan::Plan, String> {
    let guest_only = o.guest_only;
    let mut c = context(o, machine())?;
    Ok(if guest_only { steps::plan_over(&mut c, &steps::guest_table()) } else { steps::plan(&mut c) })
}

fn plan_text(p: &plan::Plan) -> String {
    let mut s = String::from("plan for this machine (nothing is changed):\n");
    for c in &p.choices {
        s.push_str(&format!("     choice {}: {} ({})\n", c.what, c.value, c.why));
    }
    for r in &p.steps {
        let fix = match (&r.fix, r.who) {
            (Some(f), Some(w)) => format!(" | {}", plan::Fix { command: f.clone(), who: w, note: r.note.clone().unwrap_or_default() }.say()),
            _ => String::new(),
        };
        s.push_str(&format!("{:<8}{}: {}{fix}\n", r.state, r.id, r.detail));
    }
    s.push_str(match p.blocked_by {
        None if p.up_to_date => "up to date: setup would change nothing but refresh what it refreshes every time\n",
        None => "ready: nothing blocks `ci-pool setup`\n",
        Some(plan::Who::Agent) => "blocked: every blocked step has a fix an agent can run\n",
        Some(plan::Who::Person) => "blocked: at least one fix is yours to do (marked above)\n",
    });
    s
}

#[cfg(test)]
mod tests {
    #[test]
    fn review_setup_does_not_mask_a_failed_list_as_zero() {
        let run = |code| crate::prog::other(crate::prog::program_files().join("Git/bin/sh.exe")).args(["-c", &format!("systemctl() {{ return {code}; }}; {}", super::UNIT_COUNT)]).output().unwrap();
        assert!(!run(7).status.success());
        let empty = run(0);
        assert!(empty.status.success());
        assert_eq!(super::plan::units_from_output(&String::from_utf8(empty.stdout).unwrap()), Some(0));
    }

    #[test]
    fn review_setup_does_not_treat_an_unreadable_guest_as_absent() {
        use crate::prog::{Prog, fake::{queue, Answer}};
        let dir = std::env::temp_dir().join(format!("cp-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.state_dir = dir.to_string_lossy().into_owned();
        let super::supervisor::Lock::Taken(lock) = super::supervisor::take_lock(&cfg.state_dir) else { panic!("state lock") };
        assert!(super::stop_distro(&cfg).unwrap_err().contains("a supervisor runs"));
        drop(lock);
        let mut rival = crate::prog::other(crate::prog::system_tool("ping.exe")).args(["-n", "60", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let other = super::wsl::Owner { state_dir: "other".into(), pid: rival.id(), since: crate::util::now() };
        let _other = queue(Prog::Wsl, vec![Answer::fail(1, "exists"), Answer::ok(&serde_json::to_string(&other).unwrap())]);
        let refused = super::stop_distro(&cfg);
        rival.kill().unwrap();
        rival.wait().unwrap();
        assert!(refused.unwrap_err().contains("another install"));
        assert_eq!(crate::prog::fake::started(Prog::Wsl), 2);
        let _w = queue(Prog::Wsl, vec![Answer::ok(""), Answer::ok("0"), Answer::ok("broken"), Answer::ok("")]);
        assert!(super::stop_distro(&cfg).unwrap_err().contains("guest-info"));
        let _zero = queue(Prog::Wsl, vec![Answer::ok(""), Answer::ok("0"), Answer::ok("proto=2"), Answer::ok("guest-sessions sessions=0"), Answer::ok("")]);
        super::stop_distro(&cfg).unwrap();
        assert_eq!(crate::prog::fake::started(Prog::Wsl), 11);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_fix_of_a_bad_gh_names_gh() {
        assert!(super::config_hint("--gh = \"rel\" is a relative path").contains("--gh") && !super::config_hint("--gh = x").contains("--home"));
        assert!(super::config_hint("no config").contains("--config"));
    }

    #[test]
    fn a_relative_gh_is_refused_by_the_plan_and_the_run_alike() {
        let e = super::context(super::Opts { gh: Some("rel\\gh.exe".into()), ..super::Opts::default() }, super::machine()).err().expect("refused before anything is read");
        assert!(e.contains("--gh") && e.contains("relative"), "{e}");
    }

    #[test]
    fn a_run_ends_with_the_program_only_when_this_program_is_installed_and_a_blocked_line_comes_before_it() {
        use super::plan::{Fix, State};
        use super::steps::Line;
        let line = |id, state| Line { id, state, applied: false, failed: false };
        let prog = Some("program: 'p'".to_string());
        let ok = vec![line("gh", State::Done("ok".into())), line("binary", State::Done("ok".into()))];
        let early = vec![line("gh", State::Done("ok".into())), line("wsl", State::Blocked("WSL is off".into(), Fix::by_hand("x")))];
        let proof = vec![line("binary", State::Done("ok".into())), line("proof", State::Blocked("the job failed".into(), Fix::by_hand("x")))];
        let binary = vec![line("binary", State::Blocked("copy failed".into(), Fix::by_hand("x")))];
        // Nothing blocked: the program is the last line. Nothing installed and nothing blocked: no line.
        assert_eq!(super::closing_lines(&ok, prog.clone(), 0), vec!["program: 'p'".to_string()]);
        assert!(super::closing_lines(&ok[..1], prog.clone(), 0).is_empty());
        // An early step blocked with an older program in place: only the blocked line (this program is not installed).
        assert_eq!(super::closing_lines(&early, prog.clone(), 0), vec!["blocked: wsl: WSL is off".to_string()]);
        assert_eq!(super::closing_lines(&binary, prog.clone(), 0), vec!["blocked: binary: copy failed".to_string()]);
        // A failed proof (or service) after the binary step: blocked, then this program, last.
        assert_eq!(super::closing_lines(&proof, prog.clone(), 0), vec!["blocked: proof: the job failed".to_string(), "program: 'p'".to_string()]);
        // Doctor found problems with nothing else blocked: a blocked line, then the program.
        assert_eq!(super::closing_lines(&ok, prog, 2), vec!["blocked: doctor: 2 problem(s), the FAIL lines above say which".to_string(), "program: 'p'".to_string()]);
        // One line: a reason of several lines is cut to its first.
        let many = vec![line("wsl", State::Blocked("first\nsecond".into(), Fix::by_hand("x")))];
        assert_eq!(super::closing_lines(&many, None, 0), vec!["blocked: wsl: first".to_string()]);
    }

    use super::plan::choose_config;
    use crate::config::registered_config;
    use super::*;

    #[test]
    fn an_install_the_service_runs_with_is_the_one_set_up_again() {
        let xml = r#"<Actions Context="Author"><Exec><Command>/pool\ci-pool.exe</Command><Arguments>run --config /pool/ci-pool.toml</Arguments></Exec></Actions>"#;
        assert_eq!(registered_config(xml).as_deref(), Some("/pool/ci-pool.toml"));
        assert_eq!(registered_config(r#"<Arguments>run --config "\my pool\c.toml"</Arguments>"#).as_deref(), Some("/my pool/c.toml"));
        assert_eq!((registered_config("<Arguments>run</Arguments>"), registered_config("ERROR: The system cannot find the file specified."), registered_config("<Arguments>run --config </Arguments>")), (None, None, None));
        // The task this program writes is read back.
        assert_eq!(registered_config(&task_xml(Path::new("/p/ci-pool.exe"), "/p/ci-pool.toml", Path::new("/p"), "S-1-5-21")).as_deref(), Some("/p/ci-pool.toml"));

        let there = |_: &str| true;
        let beside = "/build/release/ci-pool.toml";
        let pool = Some(Some("/pool/ci-pool.toml"));
        // Run from a build folder on a machine that has an install: the install, not a new empty one.
        assert_eq!(choose_config(None, beside, pool, &there), Ok(("/pool/ci-pool.toml".to_string(), true)));
        // A first install and a repair in place: beside the program.
        assert_eq!(choose_config(None, beside, None, &there), Ok((beside.to_string(), false)));
        assert_eq!(choose_config(None, beside, Some(Some(r"\build\release\ci-pool.toml")), &|_| false), Ok((beside.to_string(), false)));
        // A service whose config is not found (gone, or its path misread) or not readable: stop.
        assert!(choose_config(None, beside, pool, &|_| false).is_err_and(|e| e.contains("/pool/ci-pool.toml")));
        assert!(choose_config(None, beside, Some(Some("/\u{fffd}\u{fffd}/ci-pool.toml")), &|_| false).is_err());
        assert!(choose_config(None, beside, Some(None), &there).is_err());
        // A config named on the command line is taken as said, whatever is registered.
        assert_eq!(choose_config(Some(r"\x\c.toml"), beside, pool, &|_| false), Ok(("/x/c.toml".to_string(), false)));
    }

    #[test]
    fn the_task_starts_the_supervisor_again_every_five_minutes_and_never_a_second_one() {
        let xml = task_xml(Path::new("/p/ci-pool.exe"), "/p/ci-pool.toml", Path::new("/p"), "S-1-5-21");
        // Before: only a boot trigger and RestartOnFailure, so a killed supervisor stayed down until the next boot.
        assert!(xml.contains("<BootTrigger />") && xml.contains("<TimeTrigger>") && xml.contains("<Interval>PT5M</Interval>"), "{xml}");
        assert!(xml.contains("<StopAtDurationEnd>false</StopAtDurationEnd>") && !xml.contains("<Duration>"), "it repeats for ever");
        assert!(xml.contains("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>") && xml.contains("<RestartOnFailure>"));
        assert_eq!(restart_problem(&xml), None, "what setup writes passes what doctor checks");
        // What the task scheduler prints back for a task of an older setup.
        let old = xml.replace(&xml[xml.find("<TimeTrigger>").unwrap()..xml.find("</TimeTrigger>").unwrap() + "</TimeTrigger>".len()], "");
        assert!(restart_problem(&old).is_some_and(|p| p.contains("no repeating trigger") && p.contains("5 minutes")), "{:?}", restart_problem(&old));
        assert!(restart_problem(&xml.replace("PT5M", "PT1H")).is_some_and(|p| p.contains("every 60 minutes")));
        assert!(restart_problem(&xml.replace("PT5M", "PT1H30M")).is_some_and(|p| p.contains("every 90 minutes")));
        assert!(restart_problem(&xml.replace("<Enabled>true</Enabled>", "<Enabled>false</Enabled>")).is_some_and(|p| p.contains("disabled")));
        assert!(restart_problem(&xml.replace("<Interval>PT5M</Interval>", "")).is_some_and(|p| p.contains("does not repeat")));
        // A policy that ends or doubles the running supervisor is worse than no trigger.
        assert!(restart_problem(&xml.replace("IgnoreNew", "StopExisting")).is_some_and(|p| p.contains("StopExisting") && p.contains("IgnoreNew")));
        assert!(restart_problem(&xml.replace("<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>", "")).is_some_and(|p| p.contains("not set")));
        // The task's config is still read back from the new definition.
        assert_eq!(registered_config(&xml).as_deref(), Some("/p/ci-pool.toml"));
        assert_eq!((interval_secs("PT5M"), interval_secs("PT1H30M"), interval_secs("PT90S"), interval_secs("P1D"), interval_secs("PT"), interval_secs("PT5")), (Some(300), Some(5400), Some(90), None, None, None));
    }

    #[test]
    fn a_running_supervisor_is_asked_to_leave_before_it_is_replaced() {
        // (copies that fail before one works, may drain) -> (result, what was asked)
        let run = |fails: u64, may_drain: bool| {
            let (mut left, mut asked) = (fails, Vec::new());
            let r = replace(
                &mut || if left == 0 { Ok(()) } else { left -= 1; Err("in use".to_string()) },
                &mut |f| {
                    asked.push(f.to_string());
                    Ok(())
                },
                &mut || {},
                3,
                may_drain,
            );
            (r.map(str::to_string), asked)
        };
        assert_eq!(run(0, true), (Ok(String::new()), vec![]));
        assert_eq!(run(2, true).1, ["drain"]);
        assert!(run(2, true).0.unwrap().contains("finished its jobs"));
        // A copy that would succeed only after the deadline must not cost a live job.
        let (r, asked) = run(5, true);
        assert_eq!(asked, ["drain"]);
        assert!(r.unwrap_err().contains("Jobs were not stopped"));
        assert!(run(99, true).0.unwrap_err().contains("did not leave"));
        // Told not to start one: a running supervisor is not touched.
        assert_eq!(run(1, false), (Err("in use".to_string()), vec![]));
    }

    #[test]
    fn a_marker_that_asks_the_supervisor_to_leave_and_cannot_be_written_is_said_at_once_and_nothing_is_waited_for() {
        let (mut waits, mut asked) = (0, 0);
        let r = replace(
            &mut || Err("in use".to_string()),
            &mut |_| {
                asked += 1;
                Err("the marker could not be written: Access is denied".to_string())
            },
            &mut || waits += 1,
            3,
            true,
        );
        assert_eq!((r, asked, waits), (Err("the marker could not be written: Access is denied".to_string()), 1, 0));
    }


    #[test]
    fn a_run_ends_in_a_code_that_tells_a_failed_step_from_a_failed_proof() {
        let (code, words) = verdict(false, false, "registered and started", false, true, "cp", true, &[]);
        assert_eq!(code, 0);
        assert!(words.starts_with("READY:") && words.contains("runs-on: cp"));
        // Proven but with no repository named, GitHub's registration was never tried: it says so.
        let (code, words) = verdict(false, false, "registered and started", false, true, "cp", false, &[]);
        assert!(code == 0 && words.starts_with("READY (no repository yet: GitHub registration not exercised)") && words.contains("ci-pool add"), "{words}");
        // With an owner already written it does not tell the person to name one.
        let (_, words) = verdict(false, false, "registered and started", false, true, "cp", false, &["acme".to_string()]);
        assert!(words.contains("it serves acme") && !words.contains("ci-pool add"), "{words}");
        assert_eq!(verdict(false, false, "x", false, false, "cp", true, &[]), (0, words_of("installed, not proven", false)));
        // A step that failed is 1, with or without a proof that also failed.
        assert_eq!(verdict(true, false, "x", false, false, "cp", true, &[]).0, 1);
        assert_eq!(verdict(true, true, "x", false, false, "cp", true, &[]).0, 1);
        // Only the proof failed: 4, and the words say what is left.
        let (code, words) = verdict(false, true, "registered and started", false, false, "cp", true, &[]);
        assert_eq!(code, 4);
        assert!(words.starts_with("installed, proof failed") && words.contains("registered and started") && words.contains("ci-pool setup --prove"), "{words}");
        // The doctor's findings alone are a 1.
        assert_eq!(verdict(false, false, "x", true, true, "cp", true, &[]).0, 1);
    }

    fn words_of(start: &str, _: bool) -> String {
        verdict(false, false, "x", false, false, "cp", true, &[]).1.split(" (").next().map(|_| format!("{start}: the proof job was skipped (see the SKIP line). A repository joins by writing in its workflow:  runs-on: cp")).unwrap()
    }

    #[test]
    fn a_plan_that_could_not_be_made_is_json_too_with_the_same_keys_as_a_step() {
        let v = error_json("more than one ci-pool home is on this machine: a, b");
        assert_eq!(v["error"], "more than one ci-pool home is on this machine: a, b");
        assert_eq!((v["fix"].as_str(), v["who"].as_str()), (Some(""), Some("person")));
        assert!(v["note"].as_str().unwrap().contains("--config"));
    }
}
