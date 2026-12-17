//! What `setup` reads from the machine before it changes anything, once per run: `gh` and what it
//! is logged in as, WSL, elevation, the distros that exist, the drives. What it means is in
//! `prereq.rs`, which does nothing.
use std::process::Command;
use std::time::Duration;

use super::rootfs_io::system_tool;
use crate::setup::prereq::{classify_gh, classify_wsl, running_distros, split_drives, Facts};
use crate::wsl;

/// Runs `program` and says whether it started, its exit code and everything it printed; None when
/// there is no such program. A program that does not answer in `secs` is an error text.
pub fn run(mut c: Command, args: &[&str], secs: u64) -> Option<(bool, Option<i32>, String)> {
    c.args(args);
    match wsl::run_with(c, None, Duration::from_secs(secs)) {
        Ok(o) => Some((true, o.code, format!("{}{}", wsl::decode(&o.stdout), wsl::decode(&o.stderr)))),
        Err(e) if e.contains("program not found") || e.contains("cannot find") || e.contains("os error 2") => None,
        Err(e) => Some((true, None, e)),
    }
}

/// What the disk query says: `<letter> <bus type>` lines, or None when it failed.
fn bus_types() -> Option<String> {
    let ps = system_tool("WindowsPowerShell/v1.0/powershell.exe");
    let script = "Get-Partition | Where-Object DriveLetter | ForEach-Object { '{0} {1}' -f $_.DriveLetter, (Get-Disk -Number $_.DiskNumber).BusType }";
    run(crate::prog::other(ps), &["-NoProfile", "-NonInteractive", "-Command", script], 20).filter(|r| r.1 == Some(0)).map(|r| r.2)
}

/// How long `gh --version` gets before setup goes on without its answer.
const GH_VERSION_SECS: u64 = 20;

/// Whether `gh` starts at all (a `gh` that hangs for `secs` is there: what it answers is asked next, and also bounded).
fn gh_starts(gh: &str, secs: u64) -> bool {
    run(crate::gh::command(gh), &["--version"], secs).is_some()
}

pub fn gather(gh: &str) -> Facts {
    let gh_installed = gh_starts(gh, GH_VERSION_SECS);
    let api = gh_installed.then(|| run(crate::gh::command(gh), &["api", "-i", "user"], 30)).flatten();
    let gh = classify_gh(gh_installed, api.as_ref().and_then(|(_, c, t)| c.map(|c| (c, t.as_str()))));
    let st = run(crate::prog::wsl(), &["--status"], 30);
    let wsl = classify_wsl(st.is_some(), st.as_ref().and_then(|(_, c, t)| c.map(|c| (c, t.as_str()))));
    let running = running_distros(run(crate::prog::wsl(), &["-l", "--running", "-q"], 30));
    let (kept, skipped) = split_drives(&crate::winsys::fixed_drives(), bus_types().as_deref());
    let drives = kept.into_iter().filter_map(|l| crate::winsys::free_disk_mb(&format!("{l}:\\")).map(|f| (l, f))).collect();
    let system = std::env::var("SystemDrive").ok().and_then(|s| s.chars().next()).map(|c| c.to_ascii_uppercase()).unwrap_or('C');
    Facts { gh, wsl, elevated: crate::winsys::is_elevated(), distros: crate::winsys::wsl_distros(), running, drives, system, skipped }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prog::fake::{always, Answer};
    use crate::prog::Prog;

    #[test]
    fn gh_version_is_asked_with_a_time_limit_and_a_gh_that_hangs_does_not_hold_setup() {
        let _g = always(Prog::Gh, Answer::slow(30, "gh version 2"));
        let t = std::time::Instant::now();
        assert!(gh_starts("gh", 1), "a gh that hangs is installed, and the wait ends");
        assert!(t.elapsed() < Duration::from_secs(20), "waited {:?}", t.elapsed());
        assert!(GH_VERSION_SECS > 0 && GH_VERSION_SECS <= 30);
    }
}
