//! The real machine. `Real::new` does not exist in a test build, so no test can make one.
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::machine::Machine;
use super::plan::{ConfigError, Probe};
use super::prereq::Facts;
use super::rootfs::ROCKY;
use crate::config::Config;
use crate::wsl;

mod gather;
mod rootfs_io;
pub mod verify;

/// What the real machine holds between steps of one run: the update lock of the home (no update runs
/// beside setup), what setup decided about the program (`binary`) and the guard that starts the service
/// again when setup ends after it made a supervisor leave and before it started one.
pub struct Real(());

#[derive(Default)]
struct Run {
    held: Option<std::fs::File>,
    plan: Option<crate::update::install::Plan>,
    restart: Option<crate::update::install::RestartGuard>,
}

/// The one run of setup in this process (the real machine does not exist in a test build, so no test touches it).
static RUN: std::sync::Mutex<Option<Run>> = std::sync::Mutex::new(None);

fn run<T>(f: impl FnOnce(&mut Run) -> T) -> T {
    let mut g = RUN.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Run::default))
}

impl Drop for Real {
    /// The end of the run lets go of the update lock and, when setup ended before it started the service
    /// after making a supervisor leave, starts it again.
    fn drop(&mut self) {
        let end = RUN.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(end);
    }
}

#[cfg_attr(test, allow(dead_code))]
impl Real {
    /// Only `setup::run`, `setup::plan_cmd` and `setup::plan_of` call this, and only outside tests.
    #[cfg(not(test))]
    pub fn new() -> Real {
        Real(())
    }
}

impl Machine for Real {
    fn facts(&self, gh: Option<&str>) -> Facts {
        gather::gather(gh.unwrap_or("gh"))
    }
    fn service(&self) -> Probe {
        super::query_service()
    }
    fn resolve_sid(&self, name: &str) -> Option<String> {
        let ps = rootfs_io::system_tool("WindowsPowerShell/v1.0/powershell.exe");
        let mut c = crate::prog::other(ps);
        // The name goes in by the environment, never into the script.
        c.env("CI_POOL_ACCOUNT", name).args(["-NoProfile", "-NonInteractive", "-Command", "(New-Object System.Security.Principal.NTAccount($env:CI_POOL_ACCOUNT)).Translate([System.Security.Principal.SecurityIdentifier]).Value"]);
        let o = wsl::run_with(c, None, Duration::from_secs(20)).ok()?;
        let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
        (o.code == Some(0) && out.to_ascii_uppercase().starts_with("S-1-") && !out.contains(char::is_whitespace)).then_some(out)
    }
    fn supervisor_alive(&self, home: &str) -> bool {
        crate::winsys::supervisor_alive(&format!("{}/state", home.trim_end_matches(['/', '\\'])))
    }
    fn current_user(&self) -> Option<String> {
        crate::winsys::current_user_sid()
    }
    fn current_exe(&self) -> String {
        std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default()
    }
    fn default_config_path(&self) -> String {
        crate::config::beside_program()
    }
    fn settle(&self, cfg: Config, path: &str) -> Result<Config, String> {
        crate::settings::settle(cfg, path)
    }
    fn parse_config(&self, path: &str, text: &str) -> Result<Config, String> {
        crate::config::parse_file(path, text)
    }
    fn is_file(&self, path: &str) -> bool {
        Path::new(path).is_file()
    }
    fn home_signs(&self, letter: char) -> Result<Vec<&'static str>, String> {
        crate::winsys::home_signs(letter)
    }
    fn read_file(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
    fn free_mb(&self, drive: char) -> Option<u64> {
        crate::winsys::free_disk_mb(&format!("{drive}:\\"))
    }
    fn is_this_program(&self, exe: &Path) -> bool {
        std::env::current_exe().ok().and_then(|m| m.canonicalize().ok()) == exe.canonicalize().ok()
    }
    fn win_runner(&self, dir: &str) -> Option<String> {
        crate::winslot::installed(dir)
    }
    fn root(&self, distro: &str, args: &[&str], input: Option<Vec<u8>>, secs: u64) -> Result<String, String> {
        super::root(distro, args, input, secs)
    }
    fn distros(&self) -> Vec<(String, String)> {
        crate::winsys::wsl_distros()
    }
    fn guest_image(&self) -> Vec<u8> {
        super::GUEST.to_vec()
    }
    fn jobs_in_distro(&self, cfg: &Config) -> bool {
        // One bounded command in the distro: the active transient units of jobs (`cp-<id>.service`).
        let units = super::job_units(cfg);
        let path = format!("{}/status.json", cfg.state_dir);
        let fresh = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age < Duration::from_secs(300));
        super::plan::jobs_running(units, std::fs::read_to_string(&path).ok().as_deref(), fresh)
    }
    fn guest_info(&self, cfg: &Config) -> Result<u32, String> {
        wsl::guest_info(cfg).map_err(String::from)
    }
    fn guest_sync(&self, cfg: &Config, text: &[u8]) -> Result<(), String> {
        wsl::guest_sync(cfg, text).map_err(String::from)
    }
    fn terminate(&self, cfg: &Config) -> Result<(), String> {
        super::stop_distro(cfg)
    }
    fn supervisor_runs(&self, cfg: &Config) -> bool {
        crate::winsys::supervisor_alive(&cfg.state_dir)
    }
    fn await_restart(&self, cfg: &Config, secs: u64) -> Result<(), String> {
        for _ in 0..=secs / super::REPLACE_POLL_SECS {
            if wsl::restart_pending(cfg).is_none() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_secs(super::REPLACE_POLL_SECS));
        }
        let status = std::fs::read_to_string(format!("{}/status.json", cfg.state_dir)).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
        let said = status.as_ref().and_then(|v| v["distro_pending_restart_wait"].as_str().map(str::to_string));
        let marker = wsl::restart_pending(cfg).map(|p| p.1);
        Err(format!("the restart is pending: {}", said.or(marker).unwrap_or_else(|| "the supervisor has not said what it waits for".into())))
    }
    fn restart_pending(&self, cfg: &Config) -> Option<(u64, String)> {
        wsl::restart_pending(cfg)
    }
    fn note_restart_pending(&self, cfg: &Config, reason: &str) -> Result<(), String> {
        if wsl::restart_pending(cfg).is_some() {
            return Ok(());
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        std::fs::create_dir_all(&cfg.state_dir).map_err(|e| format!("{}: {e}", cfg.state_dir))?;
        crate::util::write_atomic(wsl::restart_marker(cfg), wsl::pending_text(now, reason).as_bytes()).map_err(|e| e.to_string())
    }
    fn clear_restart_pending(&self, cfg: &Config) -> Result<(), String> {
        match std::fs::remove_file(wsl::restart_marker(cfg)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("{}: {e}", wsl::restart_marker(cfg))),
        }
    }
    fn temp_dir(&self) -> String {
        std::env::temp_dir().display().to_string()
    }
    fn canonical(&self, path: &str) -> String {
        std::fs::canonicalize(path).map(|p| super::plan::strip_verbatim(&p.display().to_string()).to_string()).unwrap_or_else(|_| path.to_string())
    }
    fn copy_file(&self, from: &str, to: &str) -> Result<(), String> {
        if let Some(dir) = Path::new(to).parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        std::fs::copy(from, to).map(|_| ()).map_err(|e| format!("copy {from} to {to}: {e}"))
    }
    fn place_binary(&self, cfg: &Config, exe: &Path, config: &str, restart: bool, wait_secs: u64) -> Result<String, String> {
        use crate::update::install as home;
        let me = std::env::current_exe().map_err(|e| e.to_string())?;
        // What can fail without changing the machine comes first: this program answers, and no update
        // runs beside this one or is being tried by the service.
        home::program_runs(&me)?;
        let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
        let lock = home::guard(&dir, &cfg.state_dir)?;
        let mut ops = home::RealHome::new(&dir, cfg)?;
        let plan = home::plan(&mut ops, &cfg.state_dir, config);
        // From the drain on, a setup that ends before the service is started starts it again.
        if plan.drain && restart && matches!(self.service(), Probe::Present { .. }) {
            run(|r| r.restart = Some(home::RestartGuard::arm(super::start_service)));
        }
        let how = home::place(&mut ops, &plan, wait_secs, restart)?;
        run(|r| {
            r.held = Some(lock);
            r.plan = Some(plan);
        });
        Ok(format!("{} ({how})", exe.display()))
    }
    fn home_current(&self, cfg: &Config, exe: &Path, config: &str) -> bool {
        use crate::update::{install as home, layout::Loaded};
        let Some(dir) = exe.parent() else { return false };
        let Ok(mut ops) = home::RealHome::new(dir, cfg) else { return false };
        let plan = home::plan(&mut ops, &cfg.state_dir, config);
        matches!(crate::update::layout::Current::load(dir), Loaded::Ok(c) if c == plan.current)
    }
    fn launcher_runs(&self, cfg: &Config, exe: &Path, config: &str) -> Result<String, String> {
        use crate::update::install as home;
        let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut ops = home::RealHome::new(&dir, cfg)?;
        let will = run(|r| r.plan.as_ref().map(|p| p.will_run.clone())).unwrap_or_else(|| home::plan(&mut ops, &cfg.state_dir, config).will_run);
        home::read_back(&mut ops, &will, "", 0)
    }
    fn bring_up(&self, cfg: &Config, exe: &Path, config: &str, command: &str) -> Result<String, String> {
        use crate::update::install as home;
        let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut ops = home::RealHome::new(&dir, cfg)?;
        let will = run(|r| r.plan.as_ref().map(|p| p.will_run.clone())).unwrap_or_else(|| home::plan(&mut ops, &cfg.state_dir, config).will_run);
        // The service is started whether or not a supervisor left for it (it is the one thing that is not
        // there after a drain); a service that already runs ignores a second start.
        if let Some(g) = run(|r| r.restart.take()) {
            g.disarm();
            drop(g);
        }
        if !home::HomeOps::launcher_alive(&ops) {
            super::start_service()?;
        }
        home::read_back(&mut ops, &will, command, home::READ_BACK_POLLS)
    }
    fn write_config(&self, path: &str, text: &str) -> Result<(), String> {
        if let Some(dir) = Path::new(path).parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        crate::util::write_atomic(path, text.as_bytes()).map_err(|e| e.to_string())
    }
    fn load_config(&self, path: &str, gh: Option<&str>) -> Result<(Config, String), ConfigError> {
        let program = gh.unwrap_or("");
        let token = crate::gh::token(program).map_err(|e| ConfigError::plain(format!("{e} (run: gh auth login)")))?;
        let gh = crate::gh::Gh::for_program(token, program);
        crate::settings::load_full(path, &gh).map_err(|message| ConfigError { message, sso: gh.sso_address() })
    }
    fn fetch_rootfs(&self, dir: &Path) -> Result<PathBuf, String> {
        rootfs_io::fetch(&ROCKY, dir)
    }
    fn import_distro(&self, name: &str, dir: &Path, file: &Path) -> Result<(), String> {
        rootfs_io::import(name, dir, file)
    }
    fn remove_import_marker(&self, dir: &str, distro: &str) -> Result<bool, String> {
        let marker = Path::new(dir).join(super::rootfs::IN_PROGRESS);
        match std::fs::read_to_string(&marker) {
            Ok(t) if super::rootfs::marker_is_stale(&t, distro) => std::fs::remove_file(&marker).map(|_| true).map_err(|e| format!("{}: {e}", marker.display())),
            _ => Ok(false),
        }
    }
    fn discard(&self, file: &Path, dir: &Path) {
        let _ = std::fs::remove_file(file);
        let _ = std::fs::remove_dir(dir);
    }
    fn runner_update(&self, cfg: &Config, gh: Option<&str>) -> Result<String, String> {
        let program = gh.unwrap_or(&cfg.host.gh);
        let t = crate::gh::token(program).map_err(|e| format!("{e} (run: gh auth login)"))?;
        crate::winslot::runner_update(cfg, &crate::gh::Gh::for_program(t, program), true)
    }
    fn register_service(&self, exe: &Path, config: &str, home: &Path, start: bool) -> Result<String, String> {
        super::register_task(exe, config, home, start)
    }
    fn prove(&self, cfg: &Config, path: &str) -> Result<String, String> {
        verify::prove(cfg, path)
    }
}

/// For the self-test machine's import (ignored tests only): the real import.
#[cfg(test)]
pub fn import_for_selftest(name: &str, dir: &Path, file: &Path) -> Result<(), String> {
    rootfs_io::import(name, dir, file)
}

/// The lock a running supervisor holds and the two marker files that ask it to leave: where the
/// supervisor looks, which is its `state_dir`, wherever that is.
pub fn supervisor_files(cfg: &Config) -> (String, [String; 2]) {
    (cfg.lock_path(), [cfg.marker_path("drain"), cfg.marker_path("stop")])
}

/// Copies `from` to a temporary name beside `to` and renames it over `to`: a disk that fills up while copying
/// leaves the temporary file (removed here), never a truncated program under the real name. A running
/// program cannot be renamed over, which fails like the copy did and is waited out the same way.
pub(crate) fn copy_then_rename(from: &Path, to: &Path) -> Result<(), String> {
    let tmp = to.with_extension("exe.new");
    let fail = |what: &str, e: std::io::Error| {
        let _ = std::fs::remove_file(&tmp);
        format!("{what} {}: {e}", to.display())
    };
    std::fs::copy(from, &tmp).map_err(|e| fail("copy to", e))?;
    std::fs::rename(&tmp, to).map_err(|e| fail("replace", e))
}

#[cfg(test)]
mod tests {
    use super::copy_then_rename;

    #[test]
    fn first_install_publishes_only_a_complete_program() {
        let dir = std::env::temp_dir().join(format!("ci-pool-first-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("build.exe"), dir.join("ci-pool.exe"));
        let tmp = to.with_extension("exe.new");
        std::fs::write(&from, b"complete program").unwrap();
        std::fs::create_dir(&tmp).unwrap();
        assert!(copy_then_rename(&from, &to).is_err());
        assert!(!to.exists());
        std::fs::remove_dir(&tmp).unwrap();
        copy_then_rename(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"complete program");
        assert!(!tmp.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_program_is_copied_beside_and_renamed_over_and_a_failed_rename_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("ci-pool-place-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("new.exe"), dir.join("ci-pool.exe"));
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"old").unwrap();
        copy_then_rename(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert!(!to.with_extension("exe.new").exists());
        // The target cannot be replaced (a folder is there): an error, the temporary copy removed, nothing truncated.
        let blocked = dir.join("blocked.exe");
        std::fs::create_dir_all(blocked.join("x")).unwrap();
        assert!(copy_then_rename(&from, &blocked).is_err());
        assert!(!blocked.with_extension("exe.new").exists() && blocked.is_dir());
        // A source that is not there leaves no temporary file either.
        assert!(copy_then_rename(&dir.join("none.exe"), &to).is_err() && !to.with_extension("exe.new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
