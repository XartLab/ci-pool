//! `flow::Env` on the real machine. Not constructible in a test build (`RealEnv::new` exists only
//! outside tests), so no test can stage a program, write a marker or touch an install.
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::flow::{Env, FlowErr, Service};
use super::layout::{self, Current, Loaded};
use super::{proc, trust};
use crate::config::Config;

pub struct RealEnv<'a> {
    home: PathBuf,
    cfg: Config,
    config: String,
    release: Option<(&'a crate::gh::Gh, &'a str)>,
    registered: bool,
}

impl<'a> RealEnv<'a> {
    #[cfg(not(test))]
    pub fn new(home: &Path, cfg: &Config, config: &str, registered: bool, release: Option<(&'a crate::gh::Gh, &'a str)>) -> Self {
        Self { home: home.to_path_buf(), cfg: cfg.clone(), config: config.to_string(), registered, release }
    }

    fn staged_exe(&self) -> PathBuf {
        layout::staging_dir(&self.home, std::process::id()).join("ci-pool.exe")
    }
}

impl Env for RealEnv<'_> {
    fn load(&mut self) -> Loaded {
        Current::load(&self.home)
    }

    fn save(&mut self, c: &Current) -> Result<(), String> {
        // The launcher reads where the state is and which config runs from here, never from the config.
        Current { state_dir: self.cfg.state_dir.clone(), config: self.config.clone(), ..c.clone() }.save(&self.home)
    }

    fn prepare(&mut self, bytes: &[u8], version: &str, sha: &str, folder: &str) -> Result<(String, layout::Id, u32), FlowErr> {
        let (gh, repo) = self.release.ok_or_else(|| "no release selected".to_string())?;
        let staging = layout::staging_dir(&self.home, std::process::id());
        if staging.try_exists().map_err(|e| e.to_string())? {
            std::fs::remove_dir_all(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
        }
        std::fs::create_dir_all(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
        // Only the installing user and SYSTEM can write in it while the program is checked and until it is placed.
        super::acl::lock_down(&staging)?;
        let staged = self.staged_exe();
        std::fs::write(&staged, bytes).map_err(|e| format!("write {}: {e}", staged.display()))?;
        let verified = trust::verify(trust::Unverified(staged), sha, &self.cfg.host.gh, repo, version, |path| {
            #[derive(serde::Deserialize)]
            struct Commit { sha: String }
            serde_json::from_slice::<Commit>(gh.fresh(path)?.body()).map(|c| c.sha).map_err(|e| format!("{path}: {e}"))
        }).map_err(FlowErr::Bad)?;
        self.say("the SHA-256 and build attestation are verified");
        let needs = check_in(&verified, version, &self.config, Duration::from_secs(proc::STAGED_CHECK_SECS)).map_err(FlowErr::Bad)?;
        let (name, id) = place(verified, &self.home, folder, sha, &layout::folder_name_long(version, sha))?;
        Ok((name, id, needs))
    }

    fn adopt_home(&mut self) -> Result<(String, layout::Id), String> {
        proc::adopt_home_program(&self.home)
    }
    fn has_folder(&mut self, folder: &str) -> bool {
        layout::program(&self.home, folder).is_file()
    }

    fn service(&mut self) -> Service {
        if proc::live_launcher(&self.cfg.state_dir).is_some() {
            Service::Launcher
        } else if proc::supervisor_running(&self.cfg) {
            Service::Plain
        } else if self.registered {
            Service::Stopped
        } else {
            Service::None
        }
    }

    fn ask_drain(&mut self) -> Result<(), String> {
        crate::util::write_atomic(self.cfg.marker_path("drain"), b"").map_err(|e| e.to_string())
    }

    fn ask_stop(&mut self) -> Result<(), String> {
        crate::util::write_atomic(self.cfg.marker_path("stop"), b"").map_err(|e| e.to_string())
    }

    fn wait_gone(&mut self, secs: u64) -> bool {
        for _ in 0..secs / 2 {
            if !proc::supervisor_running(&self.cfg) {
                return true;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
        !proc::supervisor_running(&self.cfg)
    }

    fn now(&self) -> u64 {
        crate::util::now()
    }

    fn setup_command(&self) -> String {
        format!("ci-pool setup --config \"{}\"", self.config)
    }

    fn say(&mut self, m: &str) {
        println!("{m}");
    }
}

fn place(verified: trust::Verified, home: &Path, folder: &str, sha: &str, long: &str) -> Result<(String, layout::Id), String> {
    let staging = verified.path().parent().unwrap().to_owned();
    drop(verified);
    for candidate in [folder, long] {
        let there = layout::program(home, candidate);
        if !there.try_exists().map_err(|e| e.to_string())? {
            let to = home.join(layout::VERSIONS).join(candidate);
            std::fs::rename(&staging, &to).map_err(|e| format!("rename {} to {}: {e}", staging.display(), to.display()))?;
            let id = proc::file_id(&there)?;
            super::verify(&id.sha, sha)?;
            return Ok((candidate.to_owned(), id));
        }
        let id = proc::file_id(&there)?;
        if id.sha == sha {
            std::fs::remove_dir_all(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
            return Ok((candidate.to_owned(), id));
        }
    }
    Err(format!("{long} holds another program: nothing is placed"))
}

/// Runs the staged program with `args` and ends it at `limit`: its output on success, why not otherwise.
/// A hung program is ended, the install stops ("nothing is changed") and the update lock is let go by
/// the caller returning the error.
fn run_staged(exe: &Path, args: &[&str], limit: Duration) -> Result<(bool, String), String> {
    let mut c = crate::prog::other(exe);
    c.args(args);
    trust::run_limited(c, limit).map_err(|e| format!("the program to install did not answer `{}` within {} s ({e}): it was ended and nothing is changed", args.join(" "), limit.as_secs()))
}

/// `config validate` for this install's config, then which launcher the program needs.
fn check_in(verified: &trust::Verified, version: &str, config: &str, limit: Duration) -> Result<u32, String> {
    let exe = verified.path();
    if proc::exe_version(exe).as_deref() != Some(version) {
        return Err(format!("the downloaded program does not say it is version {version}: not installed"));
    }
    match run_staged(exe, &["config", "validate", config], limit)? {
        (true, _) => {}
        (false, text) => return Err(format!("the program to install cannot read this install's config, nothing is changed: {}", text.trim().chars().take(600).collect::<String>())),
    }
    // A program that does not know the question needs the first launcher; one that hangs on it is an error.
    let proto = match run_staged(exe, &["update", "--launcher-protocol"], limit) {
        Ok((true, text)) => text.trim().parse().ok(),
        Ok(_) => None,
        Err(e) => return Err(e),
    };
    Ok(proto.unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_staged_program_that_hangs_is_ended_at_its_limit_the_update_says_so_and_the_lock_is_let_go() {
        let d = std::env::temp_dir().join(format!("ci-pool-update-hang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let sys = Path::new(&std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into())).join("System32").join("PING.EXE");
        let exe = d.join("ci-pool.exe");
        std::fs::copy(sys, &exe).unwrap();
        let lock = d.join("update.lock").to_string_lossy().into_owned();
        let started = std::time::Instant::now();
        let r = {
            let _held = proc::take_lock(&lock).unwrap();
            // ping with these arguments runs 30 s: it never answers a check.
            run_staged(&exe, &["-n", "30", "127.0.0.1"], Duration::from_millis(700))
        };
        let e = r.unwrap_err();
        assert!(e.contains("did not answer") && e.contains("nothing is changed") && e.contains("was ended"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(10), "it was ended at its limit, not waited for");
        assert!(proc::take_lock(&lock).is_ok(), "the lock is let go when the update returns the error");
        let _ = std::fs::remove_dir_all(&d);
    }
}
