//! Machines for tests. `Fake` answers from what a test gave it and writes down every call;
//! `Unreachable` fails the test that reaches it; `SelfTest` is the only one that touches WSL, only
//! for a distro named `ci-pool-selftest-...`, under a folder the test names, and only in tests that
//! are `#[ignore]`d. The real machine (`real::Real`) cannot be made here.
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::machine::Machine;
use super::plan::{ConfigError, Probe};
use super::prereq::{Facts, Gh, Wsl};
use crate::config::Config;

pub fn blank_facts() -> Facts {
    Facts { gh: Gh::Missing, wsl: Wsl::Missing, elevated: false, distros: vec![], running: Some(vec![]), drives: vec![], system: 'C', skipped: vec![] }
}

/// The plan of a first run on a machine whose `gh` has no login, made by the real steps over a fake
/// machine: what the recorded JSON example and the skill are checked against.
pub fn first_run_plan() -> super::plan::Plan {
    let mut f = blank_facts();
    f.gh = Gh::LoggedOut("You are not logged into any GitHub hosts".into());
    f.wsl = Wsl::On;
    f.elevated = true;
    f.drives = vec![('C', 900_000), ('E', 300_000)];
    let mut c = super::steps::Ctx::new(super::Opts::default(), Box::new(Fake::new(f))).expect("a fake machine has a first run");
    super::steps::plan(&mut c)
}

/// Whether a command line is one line of words, quoted strings and plain tokens only: what is
/// left outside single quotes has none of the characters PowerShell acts on.
pub fn is_inert(cmd: &str) -> bool {
    let mut outside = String::new();
    let mut in_q = false;
    let b: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if in_q {
            if c == '\'' {
                if b.get(i + 1) == Some(&'\'') {
                    i += 1;
                } else {
                    in_q = false;
                }
            }
        } else if c == '\'' {
            in_q = true;
            outside.push('\'');
        } else {
            outside.push(c);
        }
        i += 1;
    }
    !in_q && !cmd.contains('\n') && !cmd.contains('\r') && outside.chars().all(|c| c.is_ascii_alphanumeric() || " _./:\\-&'".contains(c)) && outside.matches('&').count() <= usize::from(outside.starts_with("& "))
}


/// Values that must never reach a command as code: a quote, `;`, `$()`, a space, a backtick, `&`, a pipe.
pub const HOSTILE: [&str; 9] = ["a'b", "a;b", "$(calc)", "a b", "a`b", "a'|calc|echo'x", "x\" ; rm", "$env:X", "a&b"];

/// The ids of the step table, in order (the skill file and the JSON use these names).
pub fn ids() -> Vec<&'static str> {
    super::steps::table().iter().map(|s| s.id).collect()
}

/// A machine that is whatever a test says and that does nothing.
pub struct Fake {
    pub facts: Facts,
    pub service: Option<Option<String>>,
    /// The SID the registered task runs as, and the SID of whoever runs setup.
    pub service_user: Option<String>,
    /// The definition of the registered task (`schtasks /Query /XML`), shared with the test: what the service probe faults in it, and what `register_service` writes over it. None: a task whose definition nobody faults.
    pub task_xml: Rc<RefCell<Option<String>>>,
    pub me: Option<String>,
    /// The protocol the guest answers with, when there is one.
    pub guest_proto: Option<u32>,
    /// Files by path: what `is_file` and `read_file` see.
    pub files: RefCell<Vec<(String, String)>>,
    /// What `load_config` answers instead of loading, when a test wants it to fail.
    pub load_error: Option<String>,
    /// (a part of a script, what running it prints in the distro).
    pub root_says: Vec<(String, String)>,
    /// A command in the distro that fails (a part of a script, what it says).
    pub root_fails: Vec<(String, String)>,
    /// The path of the program that runs setup.
    pub exe: String,
    /// What `home_signs` finds per drive.
    pub signs: Vec<(char, Vec<&'static str>)>,
    /// Drives that do not answer when looked at.
    pub silent: Vec<char>,
    /// Whether jobs run in the distro.
    pub jobs: bool,
    /// The Linux half this build carries (empty when a test wants the built-in empty one).
    pub image: Vec<u8>,
    /// What `load_config` answers with when it fails: the error and the sso address.
    pub sso: Option<String>,
    /// Answers of `root` that change from one call to the next: (a part of a script, the answers in turn; the last stays).
    pub root_seq: RefCell<Vec<(String, Vec<String>)>>,
    /// What `terminate` answers.
    pub terminate_error: Option<String>,
    /// Whether a supervisor holds the lock of the state folder, and what waiting for its restart ends with (None: it restarted the distro).
    pub supervisor_runs: bool,
    pub await_error: Option<String>,
    /// What the service query says instead of what `service` and `service_user` build (a failed query, say).
    pub probe: Option<Probe>,
    /// Account names the machine can turn into SIDs.
    pub resolve: Vec<(String, String)>,
    /// Whether a supervisor looks alive in any home.
    pub alive: bool,
    /// The pending distro restart.
    pub pending: RefCell<Option<(u64, String)>>,
    /// Whether `current.json` already names what setup would write, what the check of a launcher says and what bringing it up ends with.
    pub home_current: bool,
    pub launcher: Result<String, String>,
    pub bring_up: Result<String, String>,
    /// A failed placement and the restart that runs when this machine is released.
    pub placement_error: Option<String>,
    pub restart_log: Option<Rc<RefCell<Vec<String>>>>,
    pub calls: Rc<RefCell<Vec<String>>>,
}

impl Fake {
    pub fn new(facts: Facts) -> Fake {
        Fake { facts, service: None, service_user: None, task_xml: Rc::new(RefCell::new(None)), me: Some("S-1-5-21-me".into()), guest_proto: None, files: RefCell::new(vec![]), load_error: None, root_says: vec![], root_fails: vec![], exe: "/prog/ci-pool.exe".into(), signs: vec![], silent: vec![], jobs: false, image: vec![], sso: None, root_seq: RefCell::new(vec![]), terminate_error: None, supervisor_runs: false, await_error: None, probe: None, resolve: vec![], alive: false, pending: RefCell::new(None), home_current: true, launcher: Ok("version runs, under the launcher".into()), bring_up: Ok("version runs, under the launcher".into()), placement_error: None, restart_log: None, calls: Rc::new(RefCell::new(vec![])) }
    }
    fn note(&self, s: String) {
        self.calls.borrow_mut().push(s);
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        if let Some(out) = &self.restart_log {
            crate::update::install::restart_service(
                "a step failed",
                || {
                    out.borrow_mut().push("service restart".into());
                    self.bring_up.clone()
                },
                |line| out.borrow_mut().push(line.to_string()),
            );
        }
    }
}

impl Machine for Fake {
    fn facts(&self, gh: Option<&str>) -> Facts {
        if let Some(g) = gh {
            self.note(format!("facts gh={g}"));
        }
        self.facts.clone()
    }
    fn service(&self) -> Probe {
        if let Some(p) = &self.probe {
            return p.clone();
        }
        match &self.service {
            None => Probe::Absent,
            Some(config) => Probe::Present { config: config.clone(), user: self.service_user.clone(), problem: self.task_xml.borrow().as_deref().and_then(crate::setup::restart_problem) },
        }
    }
    fn resolve_sid(&self, name: &str) -> Option<String> {
        self.resolve.iter().find(|r| r.0.eq_ignore_ascii_case(name)).map(|r| r.1.clone())
    }
    fn supervisor_alive(&self, _: &str) -> bool {
        self.alive
    }
    fn restart_pending(&self, _: &Config) -> Option<(u64, String)> {
        self.pending.borrow().clone()
    }
    fn note_restart_pending(&self, _: &Config, reason: &str) -> Result<(), String> {
        self.note(format!("note_restart_pending {reason}"));
        self.pending.borrow_mut().get_or_insert((1_000, reason.to_string()));
        Ok(())
    }
    fn clear_restart_pending(&self, _: &Config) -> Result<(), String> {
        self.note("clear_restart_pending".into());
        *self.pending.borrow_mut() = None;
        Ok(())
    }
    fn current_user(&self) -> Option<String> {
        self.me.clone()
    }
    fn current_exe(&self) -> String {
        self.exe.clone()
    }
    fn default_config_path(&self) -> String {
        "/beside-the-program/ci-pool.toml".into()
    }
    fn home_signs(&self, letter: char) -> Result<Vec<&'static str>, String> {
        if self.silent.contains(&letter) {
            return Err(format!("the drive {letter}: did not answer within 5 seconds"));
        }
        Ok(self.signs.iter().find(|s| s.0 == letter).map(|s| s.1.clone()).unwrap_or_default())
    }
    fn guest_image(&self) -> Vec<u8> {
        self.image.clone()
    }
    fn jobs_in_distro(&self, _: &Config) -> bool {
        self.jobs
    }
    fn settle(&self, mut cfg: Config, path: &str) -> Result<Config, String> {
        if cfg.state_dir.is_empty() {
            let home = Path::new(path).parent().map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
            cfg.state_dir = format!("{home}/state");
        }
        Ok(cfg)
    }
    fn parse_config(&self, _: &str, text: &str) -> Result<Config, String> {
        crate::config::parse_with(text, crate::config::DEFAULTS)
    }
    fn temp_dir(&self) -> String {
        "//host/scratch/temp".to_string()
    }
    fn canonical(&self, path: &str) -> String {
        // The `8.3` short name of the scratch folder's parent is its long name.
        path.replace("SCRATC~1", "scratch")
    }
    fn copy_file(&self, from: &str, to: &str) -> Result<(), String> {
        self.note(format!("copy_file {from} {to}"));
        let text = self.read_file(from).ok_or_else(|| format!("{from} is not there"))?;
        self.files.borrow_mut().push((to.to_string(), text));
        Ok(())
    }
    fn is_file(&self, p: &str) -> bool {
        self.files.borrow().iter().any(|f| f.0.eq_ignore_ascii_case(p))
    }
    fn read_file(&self, p: &str) -> Option<String> {
        self.files.borrow().iter().find(|f| f.0.eq_ignore_ascii_case(p)).map(|f| f.1.clone())
    }
    fn free_mb(&self, _: char) -> Option<u64> {
        None
    }
    fn is_this_program(&self, _: &Path) -> bool {
        false
    }
    fn win_runner(&self, _: &str) -> Option<String> {
        None
    }
    fn root(&self, distro: &str, args: &[&str], _: Option<Vec<u8>>, _: u64) -> Result<String, String> {
        let line = args.join(" ");
        self.note(format!("root {distro} {line}"));
        if let Some((_, e)) = self.root_fails.iter().find(|(k, _)| line.contains(k.as_str())) {
            return Err(e.clone());
        }
        if let Some((_, answers)) = self.root_seq.borrow_mut().iter_mut().find(|(k, _)| line.contains(k.as_str())) {
            return Ok(if answers.len() > 1 { answers.remove(0) } else { answers.first().cloned().unwrap_or_default() });
        }
        Ok(self.root_says.iter().find(|(k, _)| line.contains(k.as_str())).map(|(_, v)| v.clone()).unwrap_or_default())
    }
    fn distros(&self) -> Vec<(String, String)> {
        self.facts.distros.clone()
    }
    fn guest_info(&self, _: &Config) -> Result<u32, String> {
        self.guest_proto.ok_or_else(|| "no guest in a fake".to_string())
    }
    fn guest_sync(&self, _: &Config, _: &[u8]) -> Result<(), String> {
        self.note("guest_sync".into());
        Ok(())
    }
    fn terminate(&self, cfg: &Config) -> Result<(), String> {
        self.note(format!("terminate {}", cfg.wsl.distro));
        self.terminate_error.clone().map_or(Ok(()), Err)
    }
    fn supervisor_runs(&self, _: &Config) -> bool {
        self.supervisor_runs
    }
    fn await_restart(&self, cfg: &Config, secs: u64) -> Result<(), String> {
        self.note(format!("await_restart {secs}"));
        match &self.await_error {
            Some(e) => Err(e.clone()),
            None => self.clear_restart_pending(cfg),
        }
    }
    fn place_binary(&self, _: &Config, exe: &Path, _: &str, restart: bool, _: u64) -> Result<String, String> {
        self.note(format!("place_binary {} restart={restart}", exe.display()));
        self.placement_error.clone().map_or_else(|| Ok("placed".into()), Err)
    }
    fn home_current(&self, _: &Config, _: &Path, _: &str) -> bool {
        self.home_current
    }
    fn launcher_runs(&self, _: &Config, _: &Path, _: &str) -> Result<String, String> {
        self.launcher.clone()
    }
    fn bring_up(&self, _: &Config, _: &Path, _: &str, command: &str) -> Result<String, String> {
        self.note(format!("bring_up {command}"));
        self.bring_up.clone()
    }
    fn write_config(&self, path: &str, text: &str) -> Result<(), String> {
        self.note(format!("write_config {path}"));
        let mut files = self.files.borrow_mut();
        files.retain(|f| !f.0.eq_ignore_ascii_case(path));
        files.push((path.to_string(), text.to_string()));
        Ok(())
    }
    fn load_config(&self, path: &str, gh: Option<&str>) -> Result<(Config, String), ConfigError> {
        self.note(match gh {
            Some(g) => format!("load_config {path} gh={g}"),
            None => format!("load_config {path}"),
        });
        if let Some(e) = &self.load_error {
            return Err(ConfigError { message: e.clone(), sso: self.sso.clone() });
        }
        let text = self.read_file(path).ok_or_else(|| ConfigError::plain(format!("{path}: no such file in the fake")))?;
        let cfg = self.parse_config(path, &text).map_err(ConfigError::plain)?;
        Ok((self.settle(cfg, path).map_err(ConfigError::plain)?, text))
    }
    fn fetch_rootfs(&self, dir: &Path) -> Result<PathBuf, String> {
        self.note(format!("fetch_rootfs {}", dir.display()));
        Ok(dir.join("rootfs.wsl"))
    }
    fn import_distro(&self, name: &str, dir: &Path, file: &Path) -> Result<(), String> {
        self.note(format!("import_distro {name} {} {}", dir.display(), file.display()));
        Ok(())
    }
    fn remove_import_marker(&self, dir: &str, distro: &str) -> Result<bool, String> {
        let marker = format!("{dir}/{}", super::rootfs::IN_PROGRESS);
        let stale = self.read_file(&marker).is_some_and(|t| super::rootfs::marker_is_stale(&t, distro));
        if stale {
            self.note(format!("remove_import_marker {marker}"));
            self.files.borrow_mut().retain(|f| !f.0.eq_ignore_ascii_case(&marker));
        }
        Ok(stale)
    }
    fn discard(&self, file: &Path, _: &Path) {
        self.note(format!("discard {}", file.display()));
    }
    fn runner_update(&self, _: &Config, _: Option<&str>) -> Result<String, String> {
        self.note("runner_update".into());
        Ok("updated".into())
    }
    fn register_service(&self, exe: &Path, config: &str, home: &Path, start: bool) -> Result<String, String> {
        self.note(format!("register_service {} start={start}", exe.display()));
        self.task_xml.replace(Some(crate::setup::task_xml(exe, config, home, "S-1-5-21-me")));
        Ok("registered".into())
    }
    fn prove(&self, _: &Config, _: &str) -> Result<String, String> {
        self.note("prove".into());
        Ok("proven".into())
    }
}

/// What `setup::run` and `setup::plan_of` get in a test build: any call fails the test.
pub struct Unreachable;

macro_rules! no {
    () => {
        panic!("a test reached the machine: give it a Fake")
    };
}

impl Machine for Unreachable {
    fn facts(&self, _: Option<&str>) -> Facts { no!() }
    fn service(&self) -> Probe { no!() }
    fn resolve_sid(&self, _: &str) -> Option<String> { no!() }
    fn supervisor_alive(&self, _: &str) -> bool { no!() }
    fn restart_pending(&self, _: &Config) -> Option<(u64, String)> { no!() }
    fn note_restart_pending(&self, _: &Config, _: &str) -> Result<(), String> { no!() }
    fn clear_restart_pending(&self, _: &Config) -> Result<(), String> { no!() }
    fn current_user(&self) -> Option<String> { no!() }
    fn current_exe(&self) -> String { no!() }
    fn default_config_path(&self) -> String { no!() }
    fn home_signs(&self, _: char) -> Result<Vec<&'static str>, String> { no!() }
    fn guest_image(&self) -> Vec<u8> { no!() }
    fn jobs_in_distro(&self, _: &Config) -> bool { no!() }
    fn settle(&self, _: Config, _: &str) -> Result<Config, String> { no!() }
    fn parse_config(&self, _: &str, _: &str) -> Result<Config, String> { no!() }
    fn is_file(&self, _: &str) -> bool { no!() }
    fn temp_dir(&self) -> String { no!() }
    fn canonical(&self, p: &str) -> String { p.to_string() }
    fn copy_file(&self, _: &str, _: &str) -> Result<(), String> { no!() }
    fn read_file(&self, _: &str) -> Option<String> { no!() }
    fn free_mb(&self, _: char) -> Option<u64> { no!() }
    fn is_this_program(&self, _: &Path) -> bool { no!() }
    fn win_runner(&self, _: &str) -> Option<String> { no!() }
    fn root(&self, _: &str, _: &[&str], _: Option<Vec<u8>>, _: u64) -> Result<String, String> { no!() }
    fn distros(&self) -> Vec<(String, String)> { no!() }
    fn guest_info(&self, _: &Config) -> Result<u32, String> { no!() }
    fn guest_sync(&self, _: &Config, _: &[u8]) -> Result<(), String> { no!() }
    fn terminate(&self, _: &Config) -> Result<(), String> { no!() }
    fn supervisor_runs(&self, _: &Config) -> bool { no!() }
    fn await_restart(&self, _: &Config, _: u64) -> Result<(), String> { no!() }
    fn place_binary(&self, _: &Config, _: &Path, _: &str, _: bool, _: u64) -> Result<String, String> { no!() }
    fn home_current(&self, _: &Config, _: &Path, _: &str) -> bool { no!() }
    fn launcher_runs(&self, _: &Config, _: &Path, _: &str) -> Result<String, String> { no!() }
    fn bring_up(&self, _: &Config, _: &Path, _: &str, _: &str) -> Result<String, String> { no!() }
    fn write_config(&self, _: &str, _: &str) -> Result<(), String> { no!() }
    fn load_config(&self, _: &str, _: Option<&str>) -> Result<(Config, String), ConfigError> { no!() }
    fn fetch_rootfs(&self, _: &Path) -> Result<PathBuf, String> { no!() }
    fn import_distro(&self, _: &str, _: &Path, _: &Path) -> Result<(), String> { no!() }
    fn remove_import_marker(&self, _: &str, _: &str) -> Result<bool, String> { no!() }
    fn discard(&self, _: &Path, _: &Path) { no!() }
    fn runner_update(&self, _: &Config, _: Option<&str>) -> Result<String, String> { no!() }
    fn register_service(&self, _: &Path, _: &str, _: &Path, _: bool) -> Result<String, String> { no!() }
    fn prove(&self, _: &Config, _: &str) -> Result<String, String> { no!() }
}

/// The prefix of the only distro names a test may touch.
pub const SELFTEST: &str = "ci-pool-selftest-";

/// Whether a path is inside a folder meant for scratch (`tmp` or `temp` among its parts).
pub fn under_scratch(p: &Path) -> bool {
    p.components().any(|c| matches!(c.as_os_str().to_str().map(str::to_ascii_lowercase).as_deref(), Some("tmp" | "temp")))
}

/// For the `#[ignore]`d tests that really import a distro: it lists distros, runs commands in and
/// imports only distros named `ci-pool-selftest-...`, and only under the folder it was made with.
pub struct SelfTest {
    root: PathBuf,
}

impl SelfTest {
    pub fn new(root: PathBuf) -> SelfTest {
        assert!(under_scratch(&root), "{} is not a scratch folder (it has no tmp or temp part)", root.display());
        SelfTest { root }
    }
    fn name_ok(name: &str) -> Result<(), String> {
        if name.starts_with(SELFTEST) { Ok(()) } else { Err(format!("a test may only touch distros named {SELFTEST}..., not {name}")) }
    }
}

impl Machine for SelfTest {
    fn facts(&self, _: Option<&str>) -> Facts { blank_facts() }
    fn service(&self) -> Probe { Probe::Absent }
    fn resolve_sid(&self, _: &str) -> Option<String> { no!() }
    fn supervisor_alive(&self, _: &str) -> bool { no!() }
    fn restart_pending(&self, _: &Config) -> Option<(u64, String)> { no!() }
    fn note_restart_pending(&self, _: &Config, _: &str) -> Result<(), String> { no!() }
    fn clear_restart_pending(&self, _: &Config) -> Result<(), String> { no!() }
    fn current_user(&self) -> Option<String> { no!() }
    fn current_exe(&self) -> String { no!() }
    fn default_config_path(&self) -> String { no!() }
    fn home_signs(&self, _: char) -> Result<Vec<&'static str>, String> { no!() }
    fn guest_image(&self) -> Vec<u8> { no!() }
    fn jobs_in_distro(&self, _: &Config) -> bool { no!() }
    fn settle(&self, _: Config, _: &str) -> Result<Config, String> { no!() }
    fn parse_config(&self, _: &str, _: &str) -> Result<Config, String> { no!() }
    fn is_file(&self, p: &str) -> bool { Path::new(p).is_file() }
    fn temp_dir(&self) -> String { no!() }
    fn canonical(&self, p: &str) -> String { p.to_string() }
    fn copy_file(&self, _: &str, _: &str) -> Result<(), String> { no!() }
    fn read_file(&self, _: &str) -> Option<String> { None }
    fn free_mb(&self, _: char) -> Option<u64> { None }
    fn is_this_program(&self, _: &Path) -> bool { false }
    fn win_runner(&self, _: &str) -> Option<String> { None }
    fn root(&self, distro: &str, args: &[&str], input: Option<Vec<u8>>, secs: u64) -> Result<String, String> {
        Self::name_ok(distro)?;
        super::root(distro, args, input, secs)
    }
    fn distros(&self) -> Vec<(String, String)> { crate::winsys::wsl_distros() }
    fn guest_info(&self, _: &Config) -> Result<u32, String> { no!() }
    fn guest_sync(&self, _: &Config, _: &[u8]) -> Result<(), String> { no!() }
    fn terminate(&self, _: &Config) -> Result<(), String> { no!() }
    fn supervisor_runs(&self, _: &Config) -> bool { no!() }
    fn await_restart(&self, _: &Config, _: u64) -> Result<(), String> { no!() }
    fn place_binary(&self, _: &Config, _: &Path, _: &str, _: bool, _: u64) -> Result<String, String> { no!() }
    fn home_current(&self, _: &Config, _: &Path, _: &str) -> bool { no!() }
    fn launcher_runs(&self, _: &Config, _: &Path, _: &str) -> Result<String, String> { no!() }
    fn bring_up(&self, _: &Config, _: &Path, _: &str, _: &str) -> Result<String, String> { no!() }
    fn write_config(&self, _: &str, _: &str) -> Result<(), String> { no!() }
    fn load_config(&self, _: &str, _: Option<&str>) -> Result<(Config, String), ConfigError> { no!() }
    fn fetch_rootfs(&self, _: &Path) -> Result<PathBuf, String> { no!() }
    fn import_distro(&self, name: &str, dir: &Path, file: &Path) -> Result<(), String> {
        Self::name_ok(name)?;
        if !dir.starts_with(&self.root) {
            return Err(format!("{} is not under {}", dir.display(), self.root.display()));
        }
        super::real::import_for_selftest(name, dir, file)
    }
    fn remove_import_marker(&self, _: &str, _: &str) -> Result<bool, String> { no!() }
    fn discard(&self, _: &Path, _: &Path) {}
    fn runner_update(&self, _: &Config, _: Option<&str>) -> Result<String, String> { no!() }
    fn register_service(&self, _: &Path, _: &str, _: &Path, _: bool) -> Result<String, String> { no!() }
    fn prove(&self, _: &Config, _: &str) -> Result<String, String> { no!() }
}

/// Unregisters one throw-away distro, and refuses any other.
pub fn unregister_selftest(name: &str) {
    assert!(name.starts_with(SELFTEST), "refusing to unregister {name}");
    let mut c = crate::prog::wsl();
    c.args(["--unregister", name]);
    let _ = crate::wsl::run_with(c, None, std::time::Duration::from_secs(120));
}

#[test]
fn a_selftest_machine_refuses_what_is_not_a_throw_away_distro_or_not_scratch() {
    assert!(SelfTest::name_ok("ci-pool-selftest-1").is_ok());
    for n in ["ci-pool", "rocky10", "archlinux", "docker-desktop", "ci-pool-selftest"] {
        assert!(SelfTest::name_ok(n).is_err(), "{n}");
    }
    assert!(under_scratch(Path::new("/x/tmp/y")) && under_scratch(Path::new("/x/Temp/y")));
    assert!(!under_scratch(Path::new("/x/ci-pool/distro")));
    let m = SelfTest::new(PathBuf::from("/x/tmp/y"));
    assert!(m.import_distro("ci-pool", Path::new("/x/tmp/y/a"), Path::new("f")).is_err());
    assert!(m.import_distro("ci-pool-selftest-1", Path::new("/x/ci-pool/distro"), Path::new("f")).unwrap_err().contains("not under"));
    assert!(m.root("rocky10", &["/bin/true"], None, 1).is_err());
}

#[test]
#[should_panic(expected = "reached the machine")]
fn an_unreachable_machine_fails_the_test_that_reaches_it() {
    Unreachable.facts(None);
}
