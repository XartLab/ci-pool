//! The one way a step of `setup` reaches the machine. A step's `check` and `apply` ask a
//! `Machine` to run a command in the distro, list the distros, read or write a file, download,
//! import, register the service or run the proof; they call nothing else (`guard.rs` fails a test
//! when the step code names anything else). The real one is `real::Real`, which only `setup::run`,
//! `setup::plan_cmd` and the other entry points of `setup.rs` can make and which does not exist in
//! a test build; a test gets `fake::Fake`. This file is the trait and nothing else: a method with
//! a body would be a way round, and `guard.rs` checks there is none.
use std::path::{Path, PathBuf};

use super::plan::{ConfigError, Probe};
use super::prereq::Facts;
use crate::config::Config;

pub trait Machine {
    /// What `gh`, WSL, elevation, the distros and the drives say right now.
    /// What the machine has. `gh` is the full path of the `gh` to run (`--gh`), else the one on `PATH`.
    fn facts(&self, gh: Option<&str>) -> Facts;
    /// The registered service (the task `ci-pool`): none (the query worked and said so), one, or not known.
    fn service(&self) -> Probe;
    /// The SID of an account written as a name, when the machine can say.
    fn resolve_sid(&self, name: &str) -> Option<String>;
    /// Whether a supervisor looks alive in the home's state folder: a fresh `status.json` or a held lock.
    fn supervisor_alive(&self, home: &str) -> bool;
    /// The account running setup.
    fn current_user(&self) -> Option<String>;
    /// The path of this program, as it runs.
    fn current_exe(&self) -> String;
    /// The config beside this program: where an install of this program that has no service looks.
    fn default_config_path(&self) -> String;
    /// A config with what only the machine knows filled in (state directory, memory budget).
    fn settle(&self, cfg: Config, path: &str) -> Result<Config, String>;
    /// Reads a config's text into a `Config`, saying the file's own faults in words.
    fn parse_config(&self, path: &str, text: &str) -> Result<Config, String>;
    fn is_file(&self, path: &str) -> bool;
    /// The folder temporary files go in (a `gh` unpacked there is copied into the home).
    fn temp_dir(&self) -> String;
    /// The path as the file system names it (the long form of an `8.3` short name, no `\\?\` prefix); the
    /// path itself when it cannot be resolved.
    fn canonical(&self, path: &str) -> String;
    /// Copies the file `from` to `to`, making the folders.
    fn copy_file(&self, from: &str, to: &str) -> Result<(), String>;
    fn read_file(&self, path: &str) -> Option<String>;
    /// Which signs of a ci-pool home are on a drive: "config", "program", "state", "distro" (the
    /// folders and files `<L>:/ci-pool/...`). A drive that does not answer in a few seconds has none.
    fn home_signs(&self, letter: char) -> Result<Vec<&'static str>, String>;
    fn free_mb(&self, drive: char) -> Option<u64>;
    /// Whether the running program is the file at `exe`.
    fn is_this_program(&self, exe: &Path) -> bool;
    /// The version of the Windows runner package in `dir`, if one is installed.
    fn win_runner(&self, dir: &str) -> Option<String>;
    /// Runs a command in a distro as root.
    fn root(&self, distro: &str, args: &[&str], input: Option<Vec<u8>>, secs: u64) -> Result<String, String>;
    fn distros(&self) -> Vec<(String, String)>;
    /// The protocol the installed guest answers with.
    fn guest_info(&self, cfg: &Config) -> Result<u32, String>;
    /// The Linux half this program carries (empty in a build that has none).
    fn guest_image(&self) -> Vec<u8>;
    /// Whether jobs run in the distro now: its own count of active job units, and the supervisor's
    /// `status.json` as a second signal; either saying jobs means jobs, and an answer that cannot be
    /// had is taken as jobs (a restart must not cut what may be running).
    fn jobs_in_distro(&self, cfg: &Config) -> bool;
    fn guest_sync(&self, cfg: &Config, text: &[u8]) -> Result<(), String>;
    /// Stops the distro the config names so that `wsl.conf` applies, through the question every stop of the distro asks.
    fn terminate(&self, cfg: &Config) -> Result<(), String>;
    /// Whether a supervisor holds the lock of the config's state folder now: it, not setup, restarts the distro.
    fn supervisor_runs(&self, cfg: &Config) -> bool;
    /// Waits up to `secs` for the supervisor to restart the distro (the marker gone); the error says what it is waiting for.
    fn await_restart(&self, cfg: &Config, secs: u64) -> Result<(), String>;
    /// The restart of the distro that is waiting for it to be idle: (since, why).
    fn restart_pending(&self, cfg: &Config) -> Option<(u64, String)>;
    /// Records that restart (keeping the time of an earlier note); the supervisor does it when no job runs.
    fn note_restart_pending(&self, cfg: &Config, reason: &str) -> Result<(), String>;
    fn clear_restart_pending(&self, cfg: &Config) -> Result<(), String>;
    /// Copies this program to `exe`, asking a running supervisor (by the lock and markers of the
    /// config's `state_dir`) to leave first when `restart` allows it.
    fn place_binary(&self, cfg: &Config, exe: &Path, config: &str, restart: bool, wait_secs: u64) -> Result<String, String>;
    /// Whether the home's `current.json` already says what setup would write (the program that runs after it).
    fn home_current(&self, cfg: &Config, exe: &Path, config: &str) -> bool;
    /// Whether a launcher holds its lock now and the supervisor under it is the version that is to run: the
    /// answer of this moment, no waiting.
    fn launcher_runs(&self, cfg: &Config, exe: &Path, config: &str) -> Result<String, String>;
    /// Starts the service when no launcher runs (a drain left none) and waits until a launcher runs the
    /// version that was to run; the error says what runs instead and the command to run again.
    fn bring_up(&self, cfg: &Config, exe: &Path, config: &str, command: &str) -> Result<String, String>;
    fn write_config(&self, path: &str, text: &str) -> Result<(), String>;
    /// The config with discovered repositories written in, and the text to hand the guest.
    fn load_config(&self, path: &str, gh: Option<&str>) -> Result<(Config, String), ConfigError>;
    fn fetch_rootfs(&self, dir: &Path) -> Result<PathBuf, String>;
    fn import_distro(&self, name: &str, dir: &Path, file: &Path) -> Result<(), String>;
    /// Removes the marker of an import that finished from the image folder of a registered distro,
    /// when it names that distro; says whether it did.
    fn remove_import_marker(&self, dir: &str, distro: &str) -> Result<bool, String>;
    /// Removes a downloaded file and its folder.
    fn discard(&self, file: &Path, dir: &Path);
    fn runner_update(&self, cfg: &Config, gh: Option<&str>) -> Result<String, String>;
    fn register_service(&self, exe: &Path, config: &str, home: &Path, start: bool) -> Result<String, String>;
    fn prove(&self, cfg: &Config, path: &str) -> Result<String, String>;
}
