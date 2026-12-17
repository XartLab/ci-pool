//! The config as this machine settles it: what the file leaves open (where state lives, how much
//! memory jobs may use together, how many run at once) is filled in from the machine. A command
//! that only needs the settings reads them here and needs nothing of the supervisor.
use crate::config::{self, Config};
use crate::gh::Gh;
use crate::winsys;

/// Memory the WSL VM may use: `.wslconfig` `memory=` under [wsl2], else WSL's default of half
/// the host.
pub fn vm_mem_mb(wslconfig: Option<&str>, host_total_mb: u64) -> u64 {
    let mut in_wsl2 = false;
    for l in wslconfig.unwrap_or("").lines().map(str::trim) {
        if l.starts_with('[') {
            in_wsl2 = l.eq_ignore_ascii_case("[wsl2]");
            continue;
        }
        let Some(v) = in_wsl2.then(|| l.split_once('=')).flatten().filter(|(k, _)| k.trim().eq_ignore_ascii_case("memory")).map(|(_, v)| v.trim().to_ascii_uppercase()) else { continue };
        let digits: String = v.chars().take_while(|c| c.is_ascii_digit()).collect();
        let Ok(n) = digits.parse::<u64>() else { continue };
        return match v[digits.len()..].trim() {
            "GB" | "G" => n * 1024,
            "MB" | "M" => n,
            "KB" | "K" => n / 1024,
            _ => n / 1_048_576,
        };
    }
    host_total_mb / 2
}

pub fn vm_mem_here(host_total_mb: u64) -> u64 {
    let text = std::env::var("USERPROFILE").ok().and_then(|h| std::fs::read_to_string(format!("{h}/.wslconfig")).ok());
    vm_mem_mb(text.as_deref(), host_total_mb)
}

/// Fill in what depends on this machine rather than on the file: where state lives (next to the
/// config) and how much memory jobs may use together (30% of the host's, the share a WSL VM
/// capped at half the host can give away and stay responsive).
pub fn settle(mut cfg: Config, path: &str) -> Result<Config, String> {
    if cfg.state_dir.is_empty() {
        let home = std::path::Path::new(path).parent().map(|p| p.to_string_lossy().replace('\\', "/")).filter(|p| !p.is_empty()).unwrap_or_else(|| ".".into());
        cfg.state_dir = format!("{home}/state");
    }
    if cfg.host.mem_budget_mb == 0 {
        let host = winsys::total_mem_mb().ok_or("cannot read the machine's memory size: set host.mem_budget_mb")?;
        cfg.host.mem_budget_mb = budget_for(host, vm_mem_here(host));
    }
    if cfg.win.dir.is_empty() {
        cfg.win.dir = format!("{}/win", cfg.state_dir);
    }
    if cfg.win.mem_budget_mb == 0 {
        let host = winsys::total_mem_mb().unwrap_or(0);
        cfg.win.mem_budget_mb = win_budget_for(host, vm_mem_here(host));
    }
    if cfg.host.max_jobs == 0 {
        // No count is set: memory and cores decide how many run. A job needs at least one
        // logical CPU, so that is the most there can ever be.
        cfg.host.max_jobs = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    }
    // A Windows class that does not fit is not an error of the install: such a machine just
    // serves no Windows jobs (doctor says so).
    if let Some(c) = cfg.class.iter().find(|c| !c.windows && c.mem_mb > cfg.host.mem_budget_mb) {
        return Err(format!("class {}{} wants {} MB but jobs may use {} MB together: raise host.mem_budget_mb or lower the class", c.repo, c.label.as_deref().map(|l| format!("/{l}")).unwrap_or_default(), c.mem_mb, cfg.host.mem_budget_mb));
    }
    Ok(cfg)
}

/// 30% of the host, and never more than 80% of what the VM itself is allowed.
pub fn budget_for(host_total_mb: u64, vm_mb: u64) -> u64 {
    (host_total_mb * 3 / 10).min(vm_mb * 8 / 10)
}

/// What jobs on Windows itself may use together: a fifth of the host, and never more than what
/// is left when the VM is full and a quarter of the host stays for Windows and its programs.
pub fn win_budget_for(host_total_mb: u64, vm_mb: u64) -> u64 {
    (host_total_mb / 5).min(host_total_mb.saturating_sub(vm_mb).saturating_sub(host_total_mb / 4))
}

/// The config as written, settled for this machine. No network.
pub fn load_cfg(path: &str) -> Result<Config, String> {
    settle(config::load(path)?, path)
}

/// The config as written plus what an earlier look found (`found`: none yet, none of it), and the
/// complete text to hand the guest. No network: a changed config file is read at once, and the
/// repositories a look found are not forgotten while the next look is on its way.
pub fn load_with(path: &str, found: Option<&crate::discover::Found>) -> Result<(Config, String), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
    let cfg = config::parse_file(path, &text)?;
    let full = match found {
        Some(f) if !cfg.owners.is_empty() => config::with_found(&text, &f.repos, &f.orgs, &f.public)?,
        _ => return Ok((settle(cfg, path)?, text)),
    };
    Ok((settle(config::parse(&full)?, path)?, full))
}

/// The config plus the repositories discovery finds now, and the complete text to hand the guest.
pub fn load_full(path: &str, gh: &Gh) -> Result<(Config, String), String> {
    let (cfg, text, _) = crate::discover::net::effective(path, gh)?;
    Ok((settle(cfg, path)?, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_budget_and_state_directory_come_from_the_machine() {
        // The VM's share: `memory=` under [wsl2], else half the host.
        assert_eq!(vm_mem_mb(Some("[wsl2]\n# memory=24GB\nmemory=12GB\nswap=8GB\n"), 32_000), 12_288);
        assert_eq!(vm_mem_mb(Some("[wsl2]\nMemory = 8192MB\n"), 32_000), 8192);
        assert_eq!(vm_mem_mb(Some("[experimental]\nmemory=4GB\n"), 32_000), 16_000);
        assert_eq!(vm_mem_mb(None, 32_000), 16_000);
        assert_eq!((budget_for(32_474, 12_288), budget_for(32_474, 8_192)), (9_742, 6_553));
        // Windows jobs: a fifth of the host, less when the VM leaves little.
        assert_eq!((win_budget_for(32_474, 12_288), win_budget_for(16_000, 12_000)), (6_494, 0));
        let mut cfg = config::parse(config::SAMPLE).unwrap();
        cfg.state_dir.clear();
        cfg.host.mem_budget_mb = 0;
        let c = settle(cfg.clone(), "D:/x/ci-pool.toml").unwrap();
        assert_eq!(c.state_dir, "D:/x/state");
        assert!(c.host.mem_budget_mb > 0);
        cfg.host.mem_budget_mb = 100;
        assert!(settle(cfg, "D:/x/ci-pool.toml").unwrap_err().contains("MB"));
    }
}
